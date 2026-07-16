use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub qbittorrent: QbittorrentConfig,
    pub paths: PathsConfig,
    pub rules: RulesConfig,
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub dead_torrent: DeadTorrentConfig,
    #[serde(default)]
    pub notify: NotifyConfig,
    #[serde(default)]
    pub codec_check: CodecCheckConfig,
    #[serde(default)]
    pub dup_check: DupCheckConfig,
    #[serde(default)]
    pub skip_small_files: SkipSmallFilesConfig,
    #[serde(default)]
    pub faststart: FaststartConfig,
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
    /// Persistent jobs and archive journals.
    #[serde(default = "default_job_dir")]
    pub job_dir: PathBuf,
    /// Maximum concurrent ffprobe processes.
    #[serde(default = "default_probe_concurrency")]
    pub probe_concurrency: usize,
    /// Maximum concurrent ffmpeg remux processes.
    #[serde(default = "default_remux_concurrency")]
    pub remux_concurrency: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeadTorrentConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Incomplete download stalled this long → dead.
    #[serde(default = "default_download_dead_days")]
    pub download_dead_after_days: u64,
    /// Magnet without metadata this long → dead.
    #[serde(default = "default_meta_dead_hours")]
    pub meta_dead_after_hours: u64,
    /// Delete incomplete files from disk when removing dead torrents.
    #[serde(default = "default_true")]
    pub delete_files: bool,
    #[serde(default = "default_dead_audit_log")]
    pub audit_log: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NotifyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub events: NotifyEvents,
    #[serde(default = "default_true")]
    pub batch_dead_per_poll: bool,
    #[serde(default = "default_poll_error_threshold")]
    pub poll_error_threshold: u32,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TelegramConfig {
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub chat_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NotifyEvents {
    #[serde(default = "default_true")]
    pub dead_torrent: bool,
    #[serde(default = "default_true")]
    pub archive_error: bool,
    #[serde(default = "default_true")]
    pub poll_error: bool,
    #[serde(default)]
    pub archive_success: bool,
    #[serde(default = "default_true")]
    pub codec_incompatible: bool,
    #[serde(default = "default_true")]
    pub duplicate: bool,
}

impl Default for NotifyEvents {
    fn default() -> Self {
        Self {
            dead_torrent: true,
            archive_error: true,
            poll_error: true,
            archive_success: false,
            codec_incompatible: true,
            duplicate: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CodecCheckConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Edge Chromium Direct Play video codecs (Jellyfin browserDeviceProfile).
    #[serde(default = "default_allowed_video")]
    pub allowed_video_codecs: Vec<String>,
    /// Edge Chromium Direct Play audio codecs (beside video).
    #[serde(default = "default_allowed_audio")]
    pub allowed_audio_codecs: Vec<String>,
    /// Containers Edge can Direct Play without remux (mp4/mkv family).
    #[serde(default = "default_allowed_containers")]
    pub allowed_containers: Vec<String>,
    #[serde(default = "default_true")]
    pub require_audio: bool,
    #[serde(default = "default_ffprobe_path")]
    pub ffprobe_path: String,
    #[serde(default = "default_codec_state_file")]
    pub state_file: PathBuf,
    #[serde(default = "default_true")]
    pub scan_completed_in_daemon: bool,
    /// Host path of queue file written by qB container external program.
    /// Container writes hashes into /downloads/.codec-check-queue (mapped to download_dir).
    #[serde(default = "default_codec_queue_file")]
    pub queue_file: PathBuf,
}

impl Default for CodecCheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_video_codecs: default_allowed_video(),
            allowed_audio_codecs: default_allowed_audio(),
            allowed_containers: default_allowed_containers(),
            require_audio: true,
            ffprobe_path: default_ffprobe_path(),
            state_file: default_codec_state_file(),
            scan_completed_in_daemon: true,
            queue_file: default_codec_queue_file(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DupCheckConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_dup_state_file")]
    pub state_file: PathBuf,
    #[serde(default = "default_dup_queue_file")]
    pub queue_file: PathBuf,
    /// Detect newly added torrents in the daemon poll loop.
    #[serde(default = "default_true")]
    pub scan_new_in_daemon: bool,
    /// Scan interval for new torrents (seconds). Default aligns with archive poll (5 min).
    #[serde(default = "default_dup_scan_secs")]
    pub new_torrent_scan_secs: u64,
    #[serde(default = "default_true")]
    pub check_library: bool,
    #[serde(default = "default_true")]
    pub check_qb: bool,
}

impl Default for DupCheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            state_file: default_dup_state_file(),
            queue_file: default_dup_queue_file(),
            scan_new_in_daemon: true,
            new_torrent_scan_secs: default_dup_scan_secs(),
            check_library: true,
            check_qb: true,
        }
    }
}

/// While downloading: set priority=0 for files smaller than min_file_size_mb.
/// Archive-time delete_small_files is separate and remains enabled.
#[derive(Debug, Clone, Deserialize)]
pub struct SkipSmallFilesConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for SkipSmallFilesConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Copy-remux MP4 for Edge Direct Play: moov front, primary A/V map, optional ts fix.
/// Only safe after torrent is removed from qB (not while seeding).
#[derive(Debug, Clone, Deserialize)]
pub struct FaststartConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Run during archive after qB delete, before move to dest_dir.
    #[serde(default = "default_true")]
    pub on_archive: bool,
    /// Skip when moov already in head and no map/ts work needed.
    #[serde(default = "default_true")]
    pub only_if_needed: bool,
    /// `-map 0:v:0 -map 0:a:0` (drop cover/extra tracks).
    #[serde(default = "default_true")]
    pub map_primary_av_only: bool,
    /// Apply timestamp fixes only when start_time looks wrong.
    #[serde(default = "default_true")]
    pub fix_timestamps_if_needed: bool,
    #[serde(default = "default_ffmpeg_path")]
    pub ffmpeg_path: String,
    /// Bytes to scan from file head for `moov`.
    #[serde(default = "default_probe_bytes")]
    pub probe_bytes: u64,
    #[serde(default = "default_faststart_exts")]
    pub exts: Vec<String>,
    /// If remux fails, still continue archive when false.
    #[serde(default)]
    pub fail_archive_on_error: bool,
}

impl Default for FaststartConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            on_archive: true,
            only_if_needed: true,
            map_primary_av_only: true,
            fix_timestamps_if_needed: true,
            ffmpeg_path: default_ffmpeg_path(),
            probe_bytes: default_probe_bytes(),
            exts: default_faststart_exts(),
            fail_archive_on_error: false,
        }
    }
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            telegram: TelegramConfig::default(),
            events: NotifyEvents::default(),
            batch_dead_per_poll: true,
            poll_error_threshold: default_poll_error_threshold(),
        }
    }
}

fn default_poll_error_threshold() -> u32 {
    3
}

fn default_api_key() -> String {
    String::new()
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

fn default_job_dir() -> PathBuf {
    PathBuf::from("/var/lib/qb-manager/jobs")
}

fn default_probe_concurrency() -> usize {
    2
}

fn default_remux_concurrency() -> usize {
    1
}

fn default_true() -> bool {
    true
}

fn default_download_dead_days() -> u64 {
    3
}

fn default_meta_dead_hours() -> u64 {
    12
}

fn default_dead_audit_log() -> PathBuf {
    PathBuf::from("/var/log/qb-manager/dead-torrents.jsonl")
}

fn default_allowed_video() -> Vec<String> {
    ["h264", "avc", "hevc", "h265"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_allowed_audio() -> Vec<String> {
    ["aac", "mp3", "ac3", "eac3", "opus", "flac"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_allowed_containers() -> Vec<String> {
    ["mp4", "m4v", "mov", "mkv"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_ffprobe_path() -> String {
    "ffprobe".to_string()
}

fn default_ffmpeg_path() -> String {
    "ffmpeg".to_string()
}

fn default_probe_bytes() -> u64 {
    2 * 1024 * 1024
}

fn default_faststart_exts() -> Vec<String> {
    [".mp4", ".m4v", ".mov"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_codec_state_file() -> PathBuf {
    PathBuf::from("/var/lib/qb-manager/codec-alerts.json")
}

fn default_codec_queue_file() -> PathBuf {
    PathBuf::from("/opt/qbittorrent/downloads/.codec-check-queue")
}

fn default_dup_state_file() -> PathBuf {
    PathBuf::from("/var/lib/qb-manager/dup-alerts.json")
}

fn default_dup_queue_file() -> PathBuf {
    PathBuf::from("/opt/qbittorrent/downloads/.dup-check-queue")
}

fn default_dup_scan_secs() -> u64 {
    300
}

impl Default for DeadTorrentConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            download_dead_after_days: default_download_dead_days(),
            meta_dead_after_hours: default_meta_dead_hours(),
            delete_files: true,
            audit_log: default_dead_audit_log(),
        }
    }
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
        self.daemon.job_dir = normalize_path(&self.daemon.job_dir);
        for m in &mut self.paths.path_map {
            m.from = normalize_path(&m.from);
            m.to = normalize_path(&m.to);
        }
        // Prefer longer prefixes first.
        self.paths
            .path_map
            .sort_by_key(|entry| std::cmp::Reverse(entry.from.as_os_str().len()));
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
        self.codec_check.allowed_video_codecs = self
            .codec_check
            .allowed_video_codecs
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        self.codec_check.allowed_audio_codecs = self
            .codec_check
            .allowed_audio_codecs
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        self.codec_check.allowed_containers = self
            .codec_check
            .allowed_containers
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        self.codec_check.ffprobe_path = self.codec_check.ffprobe_path.trim().to_string();
        self.faststart.ffmpeg_path = self.faststart.ffmpeg_path.trim().to_string();
        self.faststart.exts = self
            .faststart
            .exts
            .iter()
            .map(|e| {
                let e = e.trim().to_ascii_lowercase();
                if e.starts_with('.') {
                    e
                } else {
                    format!(".{e}")
                }
            })
            .filter(|s| !s.is_empty())
            .collect();
        if self.faststart.probe_bytes == 0 {
            self.faststart.probe_bytes = default_probe_bytes();
        }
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
        if self.daemon.poll_interval_secs == 0 {
            bail!("daemon.poll_interval_secs must be >= 1");
        }
        if self.daemon.job_dir.as_os_str().is_empty() {
            bail!("daemon.job_dir is required");
        }
        if self.daemon.probe_concurrency == 0 || self.daemon.remux_concurrency == 0 {
            bail!("daemon probe/remux concurrency must be >= 1");
        }
        if self.dead_torrent.download_dead_after_days == 0 {
            bail!("dead_torrent.download_dead_after_days must be >= 1");
        }
        if self.dead_torrent.meta_dead_after_hours == 0 {
            bail!("dead_torrent.meta_dead_after_hours must be >= 1");
        }
        if self.dead_torrent.audit_log.as_os_str().is_empty() {
            bail!("dead_torrent.audit_log is required");
        }
        if self.notify.enabled {
            if self.notify.telegram.bot_token.trim().is_empty() {
                bail!("notify.enabled but telegram.bot_token is empty");
            }
            if self.notify.telegram.chat_id.trim().is_empty() {
                bail!("notify.enabled but telegram.chat_id is empty");
            }
            if self.notify.poll_error_threshold == 0 {
                bail!("notify.poll_error_threshold must be >= 1");
            }
        }
        if self.codec_check.enabled {
            if self.codec_check.allowed_video_codecs.is_empty() {
                bail!("codec_check.allowed_video_codecs must not be empty");
            }
            if self.codec_check.ffprobe_path.is_empty() {
                bail!("codec_check.ffprobe_path is required");
            }
            if self.codec_check.state_file.as_os_str().is_empty() {
                bail!("codec_check.state_file is required");
            }
        }
        if self.faststart.enabled {
            if self.faststart.ffmpeg_path.is_empty() {
                bail!("faststart.ffmpeg_path is required");
            }
            if self.faststart.exts.is_empty() {
                bail!("faststart.exts must not be empty");
            }
        }
        if self.dup_check.enabled {
            if self.dup_check.state_file.as_os_str().is_empty() {
                bail!("dup_check.state_file is required");
            }
            if self.dup_check.new_torrent_scan_secs == 0 {
                bail!("dup_check.new_torrent_scan_secs must be >= 1");
            }
        }
        Ok(())
    }

    pub fn notify_ready(&self) -> bool {
        self.notify.enabled
            && !self.notify.telegram.bot_token.trim().is_empty()
            && !self.notify.telegram.chat_id.trim().is_empty()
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
