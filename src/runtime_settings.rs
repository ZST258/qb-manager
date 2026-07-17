use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::config::Config;

pub const HOT_KEYS: &[&str] = &[
    "archive.enabled",
    "runtime.dry_run",
    "safety.auto_tag_new_torrents",
    "safety.clear_force_start_on_download_complete",
    "safety.mode",
    "safety.required_tags",
    "skip_small_files.enabled",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSettings {
    #[serde(default = "settings_version")]
    pub settings_version: u32,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub overrides: BTreeMap<String, String>,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            settings_version: settings_version(),
            revision: 0,
            overrides: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingRow {
    pub key: String,
    pub value: String,
    pub source: String,
    pub value_type: String,
    pub apply: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsFingerprint {
    exists: bool,
    inode: u64,
    size: u64,
    modified_ns: u128,
}

pub fn fingerprint(path: &Path) -> Result<SettingsFingerprint> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SettingsFingerprint {
                exists: false,
                inode: 0,
                size: 0,
                modified_ns: 0,
            })
        }
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    };
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        metadata.ino()
    };
    #[cfg(not(unix))]
    let inode = 0;
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    Ok(SettingsFingerprint {
        exists: true,
        inode,
        size: metadata.len(),
        modified_ns,
    })
}

fn settings_version() -> u32 {
    1
}

pub fn path_for(cfg: &Config) -> PathBuf {
    cfg.runtime
        .state_db
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("runtime-settings.yaml")
}

pub fn load(path: &Path) -> Result<RuntimeSettings> {
    if !path.exists() {
        return Ok(RuntimeSettings::default());
    }
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let settings: RuntimeSettings =
        serde_yaml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    if settings.settings_version != settings_version() {
        bail!(
            "unsupported runtime settings version {}",
            settings.settings_version
        );
    }
    Ok(settings)
}

pub fn apply(base: &Config, settings: &RuntimeSettings) -> Result<Config> {
    let mut candidate = base.clone();
    for (key, value) in &settings.overrides {
        candidate.apply_runtime_setting(key, value)?;
    }
    Ok(candidate)
}

pub fn load_effective(base: &Config) -> Result<(Config, RuntimeSettings)> {
    let settings = load(&path_for(base))?;
    let effective = apply(base, &settings)?;
    Ok((effective, settings))
}

pub fn update(base: &Config, key: &str, value: Option<&str>) -> Result<RuntimeSettings> {
    if !HOT_KEYS.contains(&key) {
        bail!("{key} requires editing config.yaml and restarting qb-manager");
    }
    let path = path_for(base);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let lock_path = path.with_extension("yaml.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    lock.lock_exclusive()?;
    let mut settings = load(&path)?;
    match value {
        Some(value) => {
            settings
                .overrides
                .insert(key.to_string(), value.to_string());
        }
        None => {
            settings.overrides.remove(key);
        }
    }
    settings.revision = settings.revision.saturating_add(1);
    // Validate the complete candidate before any durable replacement.
    let _ = apply(base, &settings)?;
    save_atomic(&path, &settings)?;
    FileExt::unlock(&lock)?;
    Ok(settings)
}

pub fn rows(
    config_path: &Path,
    _base: &Config,
    effective: &Config,
    settings: &RuntimeSettings,
) -> Result<Vec<SettingRow>> {
    let raw = fs::read_to_string(config_path)
        .with_context(|| format!("read {}", config_path.display()))?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&raw).context("parse config for listing")?;
    let mut leaves = BTreeMap::new();
    flatten_yaml("", &yaml, &mut leaves);
    let hot: BTreeSet<&str> = HOT_KEYS.iter().copied().collect();
    let mut keys: BTreeSet<String> = leaves.keys().cloned().collect();
    keys.extend(HOT_KEYS.iter().map(|key| key.to_string()));
    let mut rows = Vec::with_capacity(keys.len());
    for key in keys {
        let secret = is_secret_key(&key);
        let is_hot = hot.contains(key.as_str());
        let (value, source) = if secret {
            ("<redacted>".to_string(), "secret".to_string())
        } else if let Some(value) = effective.runtime_setting_value(&key) {
            let source = if settings.overrides.contains_key(&key) {
                "override"
            } else if leaves.contains_key(&key) {
                "base"
            } else {
                "default"
            };
            (value, source.to_string())
        } else {
            (
                leaves.get(&key).cloned().unwrap_or_default(),
                "base".to_string(),
            )
        };
        let value_type = if secret {
            "secret"
        } else if is_hot && key == "safety.required_tags" {
            "string[]"
        } else if is_hot && key == "safety.mode" {
            "observe|active"
        } else if is_hot {
            "bool"
        } else {
            "config"
        };
        rows.push(SettingRow {
            key,
            value,
            source,
            value_type: value_type.to_string(),
            apply: if secret {
                "secret"
            } else if is_hot {
                "hot"
            } else {
                "restart"
            }
            .to_string(),
        });
    }
    Ok(rows)
}

fn flatten_yaml(prefix: &str, value: &serde_yaml::Value, out: &mut BTreeMap<String, String>) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, value) in map {
                let Some(key) = key.as_str() else { continue };
                let next = if prefix.is_empty() {
                    key.to_string()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_yaml(&next, value, out);
            }
        }
        serde_yaml::Value::Sequence(_) => {
            out.insert(
                prefix.to_string(),
                serde_json::to_string(value).unwrap_or_else(|_| "[]".to_string()),
            );
        }
        _ => {
            let rendered = match value {
                serde_yaml::Value::Null => "null".to_string(),
                serde_yaml::Value::Bool(v) => v.to_string(),
                serde_yaml::Value::Number(v) => v.to_string(),
                serde_yaml::Value::String(v) => v.clone(),
                _ => String::new(),
            };
            out.insert(prefix.to_string(), rendered);
        }
    }
}

fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.ends_with("password") || key.ends_with("api_key") || key.ends_with("bot_token")
}

fn save_atomic(path: &Path, settings: &RuntimeSettings) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("runtime-settings.yaml");
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let bytes = serde_yaml::to_string(settings)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes.as_bytes())?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_are_redacted() {
        assert!(is_secret_key("notifications.telegram.bot_token"));
        assert!(is_secret_key("qbittorrent.password"));
        assert!(!is_secret_key("notifications.telegram.bot_token_file"));
    }

    #[test]
    fn override_round_trip_and_reset_are_atomic() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        let state_db = root.path().join("state.db");
        fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: /srv/downloads\n  dest_dir: /srv/library\nrules: {{}}\nruntime:\n  state_db: {}\n",
                state_db.display()
            ),
        )
        .unwrap();
        let base = Config::load(&config_path).unwrap();
        let stored = update(&base, "archive.enabled", Some("true")).unwrap();
        assert_eq!(stored.revision, 1);
        let (effective, loaded) = load_effective(&base).unwrap();
        assert!(effective.archive.enabled);
        assert_eq!(
            loaded.overrides.get("archive.enabled").map(String::as_str),
            Some("true")
        );

        let stored = update(&base, "archive.enabled", None).unwrap();
        assert_eq!(stored.revision, 2);
        assert!(!load_effective(&base).unwrap().0.archive.enabled);
        assert!(update(&base, "runtime.state_db", Some("/tmp/other.db")).is_err());
    }
}
