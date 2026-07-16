use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::state::StateStore;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEnvelope {
    pub version: u32,
    pub event: String,
    pub hash: String,
    pub created_at: i64,
}

pub struct HookWatcher {
    _watcher: RecommendedWatcher,
}

impl HookWatcher {
    pub fn start(inbox: &Path, wake: tokio::sync::mpsc::Sender<()>) -> notify::Result<Self> {
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_ok() {
                    let _ = wake.try_send(());
                }
            })?;
        watcher.watch(inbox, RecursiveMode::NonRecursive)?;
        Ok(Self { _watcher: watcher })
    }
}

pub fn ensure_inbox(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("create hook inbox {}", path.display()))?;
    set_private_dir_permissions(path)?;
    Ok(())
}

pub fn import_inbox(inbox: &Path, state: &StateStore) -> Result<usize> {
    if !inbox.is_dir() {
        return Ok(0);
    }
    let mut imported = 0;
    for entry in fs::read_dir(inbox).with_context(|| format!("read inbox {}", inbox.display()))? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn!(error = %error, "read hook inbox entry failed");
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("job") {
            continue;
        }
        match import_one(&path, state) {
            Ok(was_new) => {
                fs::remove_file(&path)
                    .with_context(|| format!("remove imported event {}", path.display()))?;
                imported += usize::from(was_new);
            }
            Err(error) => {
                warn!(path = %path.display(), error = %format!("{error:#}"), "quarantine invalid hook event");
                quarantine(&path)?;
            }
        }
    }
    if imported > 0 {
        info!(imported, "hook events imported into durable state");
    }
    Ok(imported)
}

pub fn import_legacy_inbox(download_dir: &Path, state: &StateStore) -> Result<usize> {
    let legacy = download_dir.join(".qb-manager-queue");
    if !legacy.is_dir() {
        return Ok(0);
    }
    let mut imported = 0;
    for entry in fs::read_dir(&legacy)? {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(_) => continue,
        };
        if path.extension().and_then(|value| value.to_str()) != Some("job") {
            continue;
        }
        let raw = fs::read_to_string(&path).unwrap_or_default();
        let hash = raw.lines().next().unwrap_or("").trim().to_ascii_lowercase();
        if !valid_hash(&hash) {
            quarantine(&path)?;
            continue;
        }
        let id = format!(
            "legacy:{}",
            path.file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(&hash)
        );
        if state.enqueue_hook_event(&id, "torrent_finished", &hash)? {
            imported += 1;
        }
        fs::remove_file(path)?;
    }
    Ok(imported)
}

fn import_one(path: &Path, state: &StateStore) -> Result<bool> {
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let envelope: HookEnvelope = serde_json::from_str(&raw).context("parse hook JSON")?;
    if envelope.version != 1 {
        anyhow::bail!("unsupported hook version {}", envelope.version);
    }
    if envelope.event != "torrent_finished" {
        anyhow::bail!("unsupported hook event {}", envelope.event);
    }
    let hash = envelope.hash.to_ascii_lowercase();
    if !valid_hash(&hash) {
        anyhow::bail!("invalid torrent hash");
    }
    let id = path
        .file_stem()
        .and_then(|value| value.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    state.enqueue_hook_event(&id, &envelope.event, &hash)
}

pub fn valid_hash(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn quarantine(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let dir = parent.join("quarantine");
    fs::create_dir_all(&dir)?;
    set_private_dir_permissions(&dir)?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("invalid.job");
    let destination = dir.join(format!(
        "{}.{}.invalid",
        name,
        uuid::Uuid::new_v4().simple()
    ));
    fs::rename(path, &destination)?;
    Ok(destination)
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_v1_and_v2_hash_lengths() {
        assert!(valid_hash(&"a".repeat(40)));
        assert!(valid_hash(&"0".repeat(64)));
        assert!(!valid_hash("../../etc/passwd"));
        assert!(!valid_hash(&"g".repeat(40)));
    }

    #[test]
    fn imports_then_removes_event() {
        let temp = tempfile::tempdir().unwrap();
        let inbox = temp.path().join("inbox");
        ensure_inbox(&inbox).unwrap();
        let state = StateStore::open(&temp.path().join("state.db")).unwrap();
        let hash = "a".repeat(40);
        let envelope = HookEnvelope {
            version: 1,
            event: "torrent_finished".to_string(),
            hash,
            created_at: 1,
        };
        let path = inbox.join("test.job");
        fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        assert_eq!(import_inbox(&inbox, &state).unwrap(), 1);
        assert!(!path.exists());
        assert_eq!(state.pending_hook_events(10).unwrap().len(), 1);
    }
}
