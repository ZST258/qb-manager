use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub qbittorrent: QbittorrentConfig,
    pub paths: PathsConfig,
    pub rules: RulesConfig,
    pub daemon: DaemonConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QbittorrentConfig {
    pub endpoint: String,
    #[serde(default = "default_api_key")]
    pub api_key: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PathsConfig {
    pub download_dir: PathBuf,
    pub dest_dir: PathBuf,
    /// Map container path prefix -> host path prefix.
    /// Example: /downloads -> /opt/qbittorrent/downloads
    #[serde(default)]
    pub path_map: Vec<PathMapEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PathMapEntry {
    pub from: PathBuf,
    pub to: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RulesConfig {
    #[serde(default = "default_min_ratio")]
    pub min_ratio: f64,
    #[serde(default = "default_min_file_size_mb")]
    pub min_file_size_mb: u64,
    #[serde(default = "default_video_exts")]
    pub video_exts: Vec<String>,
    /// Extra regex patterns stripped before code extraction (optional).
    #[serde(default)]
    pub code_strip_patterns: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DaemonConfig {
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default)]
    pub dry_run: bool,
}

fn default_api_key() -> String {
    "".to_string()
}

fn default_min_ratio() -> f64 {
    1.0
}

fn default_min_file_size_mb() -> u64 {
    128
}

fn default_video_exts() -> Vec<String> {
    [".mp4", ".mkv", ".avi", ".wmv", ".ts"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_poll_interval() -> u64 {
    300
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        let mut cfg: Self = serde_yaml::from_str(&raw).context("parse config.yaml")?;
        cfg.normalize()?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn normalize(&mut self) -> Result<()> {
        self.qbittorrent.endpoint = self.qbittorrent.endpoint.trim_end_matches('/').to_string();
        self.paths.download_dir = normalize_path(&self.paths.download_dir);
        self.paths.dest_dir = normalize_path(&self.paths.dest_dir);
        for m in &mut self.paths.path_map {
            m.from = normalize_path(&m.from);
            m.to = normalize_path(&m.to);
        }
        // Prefer longer prefixes first.
        self.paths
            .path_map
            .sort_by(|a, b| b.from.as_os_str().len().cmp(&a.from.as_os_str().len()));
        self.rules.video_exts = self
            .rules
            .video_exts
            .iter()
            .map(|e| {
                let e = e.trim().to_ascii_lowercase();
                if e.starts_with('.') {
                    e
                } else {
                    format!(".{e}")
                }
            })
            .collect();
        Ok(())
    }

    /// Translate qB container path to host path using path_map.
    pub fn map_to_host(&self, path: &Path) -> PathBuf {
        let s = path.to_string_lossy().replace('\\', "/");
        for m in &self.paths.path_map {
            let from = m.from.to_string_lossy().replace('\\', "/");
            let from = from.trim_end_matches('/');
            if s == from {
                return m.to.clone();
            }
            let prefix = format!("{from}/");
            if let Some(rest) = s.strip_prefix(&prefix) {
                return m.to.join(rest);
            }
        }
        PathBuf::from(s)
    }

    fn validate(&self) -> Result<()> {
        if self.qbittorrent.endpoint.is_empty() {
            bail!("qbittorrent.endpoint is required");
        }
        if self.rules.min_ratio < 0.0 {
            bail!("rules.min_ratio must be >= 0");
        }
        if self.daemon.poll_interval_secs == 0 {
            bail!("daemon.poll_interval_secs must be >= 1");
        }
        Ok(())
    }

    pub fn min_file_size_bytes(&self) -> u64 {
        self.rules.min_file_size_mb.saturating_mul(1024 * 1024)
    }

    pub fn api_key_preview(&self) -> String {
        let key = self.qbittorrent.api_key.trim();
        if key.is_empty() {
            return "(empty)".to_string();
        }
        if key.len() <= 10 {
            return format!("{}***", &key[..key.len().min(4)]);
        }
        format!("{}...{}", &key[..4], &key[key.len() - 4..])
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().trim())
}
