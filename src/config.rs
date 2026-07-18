use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_config_version")]
    pub config_version: u32,
    #[serde(default)]
    pub instance: InstanceConfig,
    pub qbittorrent: QbittorrentConfig,
    pub paths: PathsConfig,
    #[serde(default)]
    pub libraries: LibrariesConfig,
    #[serde(default)]
    pub safety: SafetyConfig,
    #[serde(default)]
    pub archive: ArchiveConfig,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub organizer: OrganizerConfig,
    #[serde(default)]
    pub media: MediaConfig,
    pub rules: RulesConfig,
    #[serde(default, alias = "daemon")]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub dead_torrent: DeadTorrentConfig,
    #[serde(default, rename = "notifications", alias = "notify")]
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
#[serde(deny_unknown_fields)]
pub struct QbittorrentConfig {
    pub endpoint: String,
    /// Plain HTTP is refused for non-loopback endpoints unless the operator explicitly accepts
    /// that credentials and control traffic are not transport encrypted.
    #[serde(default)]
    pub allow_insecure_remote_http: bool,
    #[serde(default)]
    pub auth: QbAuthConfig,
    /// Legacy inline credential. New configurations must use auth.api_key_file.
    #[serde(default)]
    pub api_key: String,
    /// Legacy username/password fields.
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// Central daemon request scheduling. Defaults apply to existing configurations unchanged.
    #[serde(default)]
    pub broker: QbBrokerConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QbBrokerConfig {
    #[serde(default = "default_qb_broker_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_qb_request_min_interval_ms")]
    pub request_min_interval_ms: u64,
    #[serde(default = "default_qb_write_min_interval_ms")]
    pub write_min_interval_ms: u64,
    #[serde(default = "default_qb_retry_cooldown_ms")]
    pub retry_cooldown_ms: u64,
}

impl Default for QbBrokerConfig {
    fn default() -> Self {
        Self {
            queue_capacity: default_qb_broker_queue_capacity(),
            request_min_interval_ms: default_qb_request_min_interval_ms(),
            write_min_interval_ms: default_qb_write_min_interval_ms(),
            retry_cooldown_ms: default_qb_retry_cooldown_ms(),
        }
    }
}

fn default_qb_broker_queue_capacity() -> usize {
    32
}

fn default_qb_request_min_interval_ms() -> u64 {
    25
}

fn default_qb_write_min_interval_ms() -> u64 {
    250
}

fn default_qb_retry_cooldown_ms() -> u64 {
    1_000
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QbAuthConfig {
    #[serde(default)]
    pub api_key_file: PathBuf,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password_file: PathBuf,
    /// qBittorrent's localhost authentication bypass is an explicit trust decision.
    #[serde(default)]
    pub allow_unauthenticated_localhost: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathsConfig {
    pub download_dir: PathBuf,
    /// Legacy v1 single-library destination. Version 2 configurations use
    /// `libraries.catalog_file`; this field remains readable for migration.
    #[serde(default)]
    pub dest_dir: PathBuf,
    /// Map container path prefix -> host path prefix.
    /// Example: /downloads -> /opt/qbittorrent/downloads
    #[serde(default)]
    pub path_map: Vec<PathMapEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibrariesConfig {
    #[serde(default = "default_library_catalog")]
    pub catalog_file: PathBuf,
}

impl Default for LibrariesConfig {
    fn default() -> Self {
        Self {
            catalog_file: default_library_catalog(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathMapEntry {
    pub from: PathBuf,
    pub to: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default = "default_sync_interval")]
    pub sync_interval_secs: u64,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// Legacy/config-level observe switch. safety.mode is the authoritative gate.
    #[serde(default)]
    pub dry_run: bool,
    /// Persistent jobs and archive journals.
    #[serde(default = "default_job_dir")]
    pub job_dir: PathBuf,
    #[serde(default = "default_state_db")]
    pub state_db: PathBuf,
    #[serde(default = "default_storage_profile")]
    pub storage_profile: String,
    #[serde(default = "default_disk_io_concurrency")]
    pub disk_io_concurrency: usize,
    /// Maximum concurrent ffprobe processes.
    #[serde(default = "default_probe_concurrency")]
    pub probe_concurrency: usize,
    /// Maximum concurrent ffmpeg remux processes.
    #[serde(default = "default_remux_concurrency")]
    pub remux_concurrency: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            sync_interval_secs: default_sync_interval(),
            poll_interval_secs: default_poll_interval(),
            dry_run: false,
            job_dir: default_job_dir(),
            state_db: default_state_db(),
            storage_profile: default_storage_profile(),
            disk_io_concurrency: default_disk_io_concurrency(),
            probe_concurrency: default_probe_concurrency(),
            remux_concurrency: default_remux_concurrency(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    #[serde(default = "default_instance_name")]
    pub name: String,
}

impl Default for InstanceConfig {
    fn default() -> Self {
        Self {
            name: default_instance_name(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyMode {
    #[default]
    Observe,
    Active,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetyConfig {
    #[serde(default)]
    pub mode: SafetyMode,
    #[serde(default = "default_required_tags")]
    pub required_tags: Vec<String>,
    /// Automatically attach every required tag to torrents added after this feature is enabled.
    #[serde(default)]
    pub auto_tag_new_torrents: bool,
    /// Return completed managed torrents from Force Start to qBittorrent auto-management.
    #[serde(default)]
    pub clear_force_start_on_download_complete: bool,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            mode: SafetyMode::Observe,
            required_tags: default_required_tags(),
            auto_tag_new_torrents: false,
            clear_force_start_on_download_complete: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Fail,
    Suffix,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HooksConfig {
    #[serde(default)]
    pub finished: FinishedHookConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinishedHookConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_hook_inbox")]
    pub inbox_dir: PathBuf,
    #[serde(default = "default_hook_max_attempts")]
    pub max_attempts: u32,
    #[serde(default)]
    pub access: FinishedHookAccess,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishedHookAccess {
    #[default]
    Private,
    SharedGroup,
}

impl Default for FinishedHookConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            inbox_dir: default_hook_inbox(),
            max_attempts: default_hook_max_attempts(),
            access: FinishedHookAccess::Private,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganizerStrategy {
    #[default]
    OriginalName,
    MediaCode,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrganizerConfig {
    #[serde(default)]
    pub strategy: OrganizerStrategy,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaPreset {
    #[default]
    None,
    JellyfinEdge,
    Custom,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaConfig {
    #[serde(default)]
    pub preset: MediaPreset,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeadTorrentConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub action: DeadTorrentAction,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadTorrentAction {
    Report,
    #[default]
    TelegramConfirm,
    AutoDelete,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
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

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub bot_token_file: PathBuf,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default = "default_telegram_language")]
    pub language: String,
    #[serde(default)]
    pub allowed_user_ids: Vec<i64>,
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    #[serde(default)]
    pub notify_startup: bool,
    #[serde(default)]
    pub update_mode: TelegramUpdateMode,
    #[serde(default)]
    pub webhook: TelegramWebhookConfig,
    #[serde(default)]
    pub management: TelegramManagementConfig,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramUpdateMode {
    #[default]
    Polling,
    Webhook,
}

impl TelegramUpdateMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Polling => "polling",
            Self::Webhook => "webhook",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramWebhookConfig {
    #[serde(default)]
    pub public_url: String,
    #[serde(default = "default_telegram_webhook_listen")]
    pub listen_addr: String,
    #[serde(default)]
    pub secret_token_file: PathBuf,
    /// Resolved at startup from `secret_token_file`; never serialized or accepted inline.
    #[serde(skip)]
    pub secret_token: String,
}

impl Default for TelegramWebhookConfig {
    fn default() -> Self {
        Self {
            public_url: String::new(),
            listen_addr: default_telegram_webhook_listen(),
            secret_token_file: PathBuf::new(),
            secret_token: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramManagementConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The sole administrator. When omitted, a positive private notification chat_id is used for
    /// backwards-compatible migration.
    #[serde(default)]
    pub admin_user_id: i64,
    #[serde(default = "default_proposal_ttl_secs")]
    pub proposal_ttl_secs: u64,
}

impl Default for TelegramManagementConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            admin_user_id: 0,
            proposal_ttl_secs: default_proposal_ttl_secs(),
        }
    }
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            bot_token: String::new(),
            bot_token_file: PathBuf::new(),
            chat_id: String::new(),
            language: default_telegram_language(),
            allowed_user_ids: Vec::new(),
            message_thread_id: None,
            notify_startup: false,
            update_mode: TelegramUpdateMode::Polling,
            webhook: TelegramWebhookConfig::default(),
            management: TelegramManagementConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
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
    #[serde(default = "default_true")]
    pub library_health: bool,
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
            library_health: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodecCheckConfig {
    #[serde(default)]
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
    /// Hard deadline for a single ffprobe invocation.
    #[serde(default = "default_probe_timeout_secs")]
    pub timeout_secs: u64,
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
            enabled: false,
            allowed_video_codecs: default_allowed_video(),
            allowed_audio_codecs: default_allowed_audio(),
            allowed_containers: default_allowed_containers(),
            require_audio: true,
            ffprobe_path: default_ffprobe_path(),
            timeout_secs: default_probe_timeout_secs(),
            state_file: default_codec_state_file(),
            scan_completed_in_daemon: true,
            queue_file: default_codec_queue_file(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DupCheckConfig {
    #[serde(default)]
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
            enabled: false,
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
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkipSmallFilesConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// Copy-remux MP4 for Edge Direct Play: moov front, primary A/V map, optional ts fix.
/// Only safe after torrent is removed from qB (not while seeding).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaststartConfig {
    #[serde(default)]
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
    /// Hard deadline for the metadata probe before a remux.
    #[serde(default = "default_probe_timeout_secs")]
    pub probe_timeout_secs: u64,
    /// Hard deadline for one copy-remux. The HDD-oriented default is six hours.
    #[serde(default = "default_remux_timeout_secs")]
    pub remux_timeout_secs: u64,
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
            enabled: false,
            on_archive: true,
            only_if_needed: true,
            map_primary_av_only: true,
            fix_timestamps_if_needed: true,
            ffmpeg_path: default_ffmpeg_path(),
            probe_timeout_secs: default_probe_timeout_secs(),
            remux_timeout_secs: default_remux_timeout_secs(),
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

fn default_config_version() -> u32 {
    1
}

fn default_library_catalog() -> PathBuf {
    PathBuf::from("/var/lib/qb-manager/libraries.yaml")
}

fn default_instance_name() -> String {
    "qb-manager".to_string()
}

fn default_required_tags() -> Vec<String> {
    vec!["qb-manager".to_string()]
}

fn default_sync_interval() -> u64 {
    15
}

const fn default_proposal_ttl_secs() -> u64 {
    3600
}

fn default_state_db() -> PathBuf {
    PathBuf::from("/var/lib/qb-manager/state.db")
}

fn default_storage_profile() -> String {
    "hdd".to_string()
}

fn default_disk_io_concurrency() -> usize {
    1
}

fn default_hook_inbox() -> PathBuf {
    PathBuf::from(".qb-manager/inbox")
}

fn default_hook_max_attempts() -> u32 {
    12
}

fn default_telegram_language() -> String {
    "en".to_string()
}

fn default_telegram_webhook_listen() -> String {
    "127.0.0.1:8090".to_string()
}

fn telegram_webhook_listener_is_private(address: std::net::SocketAddr) -> bool {
    match address.ip() {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        std::net::IpAddr::V6(ip) => {
            ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
        }
    }
}

pub(crate) fn telegram_webhook_path_is_static(path: &str) -> bool {
    path.starts_with('/')
        && path.len() > 1
        && path.split('/').skip(1).all(|segment| {
            !segment.is_empty()
                && segment.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
                })
        })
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
    1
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

fn default_probe_timeout_secs() -> u64 {
    120
}

fn default_remux_timeout_secs() -> u64 {
    6 * 60 * 60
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
            enabled: false,
            action: DeadTorrentAction::TelegramConfirm,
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
        if cfg.libraries.catalog_file.is_relative() {
            cfg.libraries.catalog_file = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&cfg.libraries.catalog_file);
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// Apply one explicitly supported runtime override. The allow-list is deliberately narrow:
    /// fields whose clients, paths, queues, or worker lifetimes are fixed at startup must not
    /// pretend to be hot-reloadable.
    pub fn apply_runtime_setting(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "safety.mode" => {
                self.safety.mode = match value {
                    "observe" => SafetyMode::Observe,
                    "active" => SafetyMode::Active,
                    _ => bail!("safety.mode must be observe or active"),
                };
            }
            "safety.required_tags" => {
                self.safety.required_tags = serde_yaml::from_str::<Vec<String>>(value)
                    .context("safety.required_tags must be a YAML/JSON string array")?;
            }
            "safety.auto_tag_new_torrents" => {
                self.safety.auto_tag_new_torrents = parse_runtime_bool(key, value)?;
            }
            "safety.clear_force_start_on_download_complete" => {
                self.safety.clear_force_start_on_download_complete =
                    parse_runtime_bool(key, value)?;
            }
            "archive.enabled" => self.archive.enabled = parse_runtime_bool(key, value)?,
            "skip_small_files.enabled" => {
                self.skip_small_files.enabled = parse_runtime_bool(key, value)?;
            }
            "runtime.dry_run" => self.runtime.dry_run = parse_runtime_bool(key, value)?,
            _ => bail!("{key} requires editing config.yaml and restarting qb-manager"),
        }
        self.normalize()?;
        self.validate()
    }

    pub fn runtime_setting_value(&self, key: &str) -> Option<String> {
        match key {
            "safety.mode" => Some(
                match self.safety.mode {
                    SafetyMode::Observe => "observe",
                    SafetyMode::Active => "active",
                }
                .to_string(),
            ),
            "safety.required_tags" => serde_json::to_string(&self.safety.required_tags).ok(),
            "safety.auto_tag_new_torrents" => Some(self.safety.auto_tag_new_torrents.to_string()),
            "safety.clear_force_start_on_download_complete" => Some(
                self.safety
                    .clear_force_start_on_download_complete
                    .to_string(),
            ),
            "archive.enabled" => Some(self.archive.enabled.to_string()),
            "skip_small_files.enabled" => Some(self.skip_small_files.enabled.to_string()),
            "runtime.dry_run" => Some(self.runtime.dry_run.to_string()),
            _ => None,
        }
    }

    fn normalize(&mut self) -> Result<()> {
        self.apply_media_preset();
        self.qbittorrent.endpoint = self.qbittorrent.endpoint.trim_end_matches('/').to_string();
        self.instance.name = self.instance.name.trim().to_string();
        self.paths.download_dir = normalize_path(&self.paths.download_dir);
        self.paths.dest_dir = normalize_path(&self.paths.dest_dir);
        self.libraries.catalog_file = normalize_path(&self.libraries.catalog_file);
        self.runtime.job_dir = normalize_path(&self.runtime.job_dir);
        self.runtime.state_db = normalize_path(&self.runtime.state_db);
        self.runtime.storage_profile = self.runtime.storage_profile.trim().to_ascii_lowercase();
        self.hooks.finished.inbox_dir = normalize_path(&self.hooks.finished.inbox_dir);
        if self.hooks.finished.inbox_dir.is_relative() {
            self.hooks.finished.inbox_dir =
                self.paths.download_dir.join(&self.hooks.finished.inbox_dir);
        }
        self.resolve_credentials()?;
        self.safety.required_tags = self
            .safety
            .required_tags
            .iter()
            .map(|tag| tag.trim().to_string())
            .filter(|tag| !tag.is_empty())
            .collect();
        self.safety.required_tags.sort();
        self.safety.required_tags.dedup();
        self.notify.telegram.language = self.notify.telegram.language.trim().to_ascii_lowercase();
        self.notify.telegram.webhook.public_url =
            self.notify.telegram.webhook.public_url.trim().to_string();
        self.notify.telegram.webhook.listen_addr =
            self.notify.telegram.webhook.listen_addr.trim().to_string();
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

    fn apply_media_preset(&mut self) {
        if self.media.preset != MediaPreset::JellyfinEdge {
            return;
        }
        self.codec_check.allowed_video_codecs =
            ["h264", "hevc"].into_iter().map(str::to_string).collect();
        self.codec_check.allowed_audio_codecs = ["aac", "mp3", "ac3", "eac3", "opus", "flac"]
            .into_iter()
            .map(str::to_string)
            .collect();
        self.codec_check.allowed_containers = ["mp4", "m4v", "mov", "mkv"]
            .into_iter()
            .map(str::to_string)
            .collect();
        self.codec_check.require_audio = true;
        self.faststart.exts = [".mp4", ".m4v", ".mov"]
            .into_iter()
            .map(str::to_string)
            .collect();
    }

    fn resolve_credentials(&mut self) -> Result<()> {
        if !self.qbittorrent.auth.username.trim().is_empty() {
            self.qbittorrent.username = self.qbittorrent.auth.username.trim().to_string();
        }
        if let Some(value) = non_empty_env("QB_MANAGER_QB_API_KEY") {
            self.qbittorrent.api_key = value;
        } else if !self.qbittorrent.auth.api_key_file.as_os_str().is_empty() {
            self.qbittorrent.api_key = read_secret(&self.qbittorrent.auth.api_key_file)?;
        }
        if let Some(value) = non_empty_env("QB_MANAGER_QB_PASSWORD") {
            self.qbittorrent.password = value;
        } else if !self.qbittorrent.auth.password_file.as_os_str().is_empty() {
            self.qbittorrent.password = read_secret(&self.qbittorrent.auth.password_file)?;
        }
        if !self.notify.enabled {
            return Ok(());
        }
        if let Some(value) = non_empty_env("QB_MANAGER_TELEGRAM_BOT_TOKEN") {
            self.notify.telegram.bot_token = value;
        } else if !self.notify.telegram.bot_token_file.as_os_str().is_empty() {
            self.notify.telegram.bot_token = read_secret(&self.notify.telegram.bot_token_file)?;
        }
        if self.notify.telegram.update_mode == TelegramUpdateMode::Webhook
            && !self
                .notify
                .telegram
                .webhook
                .secret_token_file
                .as_os_str()
                .is_empty()
        {
            self.notify.telegram.webhook.secret_token =
                read_secret(&self.notify.telegram.webhook.secret_token_file)?;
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

    /// Resolve a destructive-action path and prove it is a strict descendant of download_dir.
    pub fn validate_download_path(&self, path: &Path) -> Result<PathBuf> {
        if path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            bail!("managed path must not contain '..'");
        }
        let mapped = self.map_to_host(path);
        let root = std::fs::canonicalize(&self.paths.download_dir).with_context(|| {
            format!(
                "canonicalize download_dir {}",
                self.paths.download_dir.display()
            )
        })?;
        let resolved = std::fs::canonicalize(&mapped)
            .with_context(|| format!("canonicalize managed path {}", mapped.display()))?;
        if resolved == root || !resolved.starts_with(&root) {
            bail!(
                "managed path {} is not a strict descendant of {}",
                resolved.display(),
                root.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if std::fs::metadata(&root)?.dev() != std::fs::metadata(&resolved)?.dev() {
                bail!(
                    "managed path {} crosses into a nested mount or another device under {}",
                    resolved.display(),
                    root.display()
                );
            }
        }
        Ok(resolved)
    }

    fn validate(&self) -> Result<()> {
        if !matches!(self.config_version, 1 | 2) {
            bail!(
                "unsupported config_version {}; expected 1 or 2",
                self.config_version
            );
        }
        if self.config_version == 1 && self.paths.dest_dir.as_os_str().is_empty() {
            bail!("paths.dest_dir is required by config_version 1");
        }
        if self.config_version == 2 && self.libraries.catalog_file.as_os_str().is_empty() {
            bail!("libraries.catalog_file is required by config_version 2");
        }
        if self.instance.name.is_empty() {
            bail!("instance.name is required");
        }
        if self.qbittorrent.endpoint.is_empty() {
            bail!("qbittorrent.endpoint is required");
        }
        if !(1..=1_024).contains(&self.qbittorrent.broker.queue_capacity) {
            bail!("qbittorrent.broker.queue_capacity must be between 1 and 1024");
        }
        if self.qbittorrent.broker.write_min_interval_ms > 60_000 {
            bail!("qbittorrent.broker.write_min_interval_ms must not exceed 60000");
        }
        if self.qbittorrent.broker.request_min_interval_ms > 10_000 {
            bail!("qbittorrent.broker.request_min_interval_ms must not exceed 10000");
        }
        if !(100..=60_000).contains(&self.qbittorrent.broker.retry_cooldown_ms) {
            bail!("qbittorrent.broker.retry_cooldown_ms must be between 100 and 60000");
        }
        let endpoint = reqwest::Url::parse(&self.qbittorrent.endpoint)
            .context("qbittorrent.endpoint must be an absolute HTTP(S) URL")?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            bail!(
                "qbittorrent.endpoint must be an absolute HTTP(S) URL without userinfo, query, or fragment"
            );
        }
        let loopback = endpoint.host_str().is_some_and(is_loopback_host);
        if endpoint.scheme() == "http" && !loopback && !self.qbittorrent.allow_insecure_remote_http
        {
            bail!(
                "plain HTTP to a non-loopback qbittorrent.endpoint requires qbittorrent.allow_insecure_remote_http=true"
            );
        }
        let has_api_key = !self.qbittorrent.api_key.trim().is_empty();
        let has_username = !self.qbittorrent.username.trim().is_empty();
        let has_password = !self.qbittorrent.password.trim().is_empty();
        if has_username != has_password {
            bail!("qBittorrent username and password must be configured together");
        }
        if !(has_api_key
            || has_username
            || loopback && self.qbittorrent.auth.allow_unauthenticated_localhost)
        {
            bail!(
                "unauthenticated qBittorrent access requires a loopback endpoint and qbittorrent.auth.allow_unauthenticated_localhost=true"
            );
        }
        if self.runtime.sync_interval_secs == 0 {
            bail!("runtime.sync_interval_secs must be >= 1");
        }
        if self.runtime.poll_interval_secs == 0 {
            bail!("runtime.poll_interval_secs must be >= 1");
        }
        if self.runtime.job_dir.as_os_str().is_empty() {
            bail!("runtime.job_dir is required");
        }
        if self.runtime.state_db.as_os_str().is_empty() {
            bail!("runtime.state_db is required");
        }
        if self.runtime.disk_io_concurrency == 0
            || self.runtime.probe_concurrency == 0
            || self.runtime.remux_concurrency == 0
        {
            bail!("runtime disk/probe/remux concurrency must be >= 1");
        }
        if !matches!(self.runtime.storage_profile.as_str(), "hdd" | "ssd") {
            bail!("runtime.storage_profile must be hdd or ssd");
        }
        if self.safety.mode == SafetyMode::Active && self.safety.required_tags.is_empty() {
            bail!("safety.required_tags must not be empty in active mode");
        }
        if self.safety.auto_tag_new_torrents
            && self
                .safety
                .required_tags
                .iter()
                .any(|tag| tag.contains(','))
        {
            bail!("safety.required_tags must not contain commas when automatic tagging is enabled");
        }
        if self.notify.telegram.management.enabled {
            if !self.notify.enabled {
                bail!(
                    "notifications.telegram.management.enabled requires notifications.enabled=true"
                );
            }
            let admin = self.telegram_admin_user_id();
            if admin <= 0 {
                bail!("notifications.telegram.management requires one positive admin_user_id or private chat_id");
            }
            if self.notify.telegram.management.proposal_ttl_secs != 3600 {
                bail!("notifications.telegram.management.proposal_ttl_secs must be 3600");
            }
        }
        for pattern in &self.rules.code_strip_patterns {
            regex::Regex::new(pattern)
                .with_context(|| format!("invalid rules.code_strip_patterns regex: {pattern}"))?;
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
        if self.dead_torrent.enabled
            && self.dead_torrent.action == DeadTorrentAction::TelegramConfirm
            && (!self.notify.enabled || !self.notify.events.dead_torrent)
        {
            bail!(
                "dead_torrent.action=telegram_confirm requires notifications and the dead_torrent event"
            );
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
            if !matches!(self.notify.telegram.language.as_str(), "en" | "zh-cn") {
                bail!("notify.telegram.language must be en or zh-CN");
            }
            if self.notify.telegram.update_mode == TelegramUpdateMode::Webhook {
                let webhook = &self.notify.telegram.webhook;
                let url = reqwest::Url::parse(&webhook.public_url)
                    .context("notifications.telegram.webhook.public_url must be an HTTPS URL")?;
                if url.scheme() != "https"
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || !telegram_webhook_path_is_static(url.path())
                {
                    bail!("notifications.telegram.webhook.public_url must be HTTPS with a static safe ASCII path and no userinfo, query, or fragment");
                }
                let listen_addr = webhook
                    .listen_addr
                    .parse::<std::net::SocketAddr>()
                    .context(
                        "notifications.telegram.webhook.listen_addr must be an IP socket address",
                    )?;
                if !telegram_webhook_listener_is_private(listen_addr) {
                    bail!(
                        "notifications.telegram.webhook.listen_addr must use a loopback or private IP address"
                    );
                }
                if webhook.secret_token_file.as_os_str().is_empty() {
                    bail!("notifications.telegram.webhook.secret_token_file is required");
                }
                let secret = webhook.secret_token.as_str();
                if !(32..=256).contains(&secret.len())
                    || !secret
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                {
                    bail!("Telegram webhook secret must contain 32-256 ASCII letters, digits, '_' or '-'");
                }
            }
            let has_destructive_buttons = self.notify.events.codec_incompatible
                || self.notify.events.duplicate
                || self.dead_torrent.action == DeadTorrentAction::TelegramConfirm;
            if self.actions_enabled()
                && has_destructive_buttons
                && self.notify.telegram.allowed_user_ids.is_empty()
            {
                bail!("notify.telegram.allowed_user_ids is required for destructive actions");
            }
        }
        if self.codec_check.enabled {
            if self.codec_check.allowed_video_codecs.is_empty() {
                bail!("codec_check.allowed_video_codecs must not be empty");
            }
            if self.codec_check.ffprobe_path.is_empty() {
                bail!("codec_check.ffprobe_path is required");
            }
            if self.codec_check.timeout_secs == 0 {
                bail!("codec_check.timeout_secs must be >= 1");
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
            if self.faststart.probe_timeout_secs == 0 || self.faststart.remux_timeout_secs == 0 {
                bail!("faststart probe/remux timeouts must be >= 1");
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

    pub fn telegram_admin_user_id(&self) -> i64 {
        if self.notify.telegram.management.admin_user_id > 0 {
            self.notify.telegram.management.admin_user_id
        } else {
            self.notify
                .telegram
                .chat_id
                .parse::<i64>()
                .unwrap_or_default()
        }
    }

    pub fn is_observe(&self) -> bool {
        self.runtime.dry_run || self.safety.mode == SafetyMode::Observe
    }

    pub fn actions_enabled(&self) -> bool {
        !self.is_observe()
    }

    pub fn is_strict_dry_run(&self) -> bool {
        self.runtime.dry_run
    }

    /// The single policy gate for every qBittorrent mutation, regardless of whether it was
    /// requested by the daemon, CLI, or Telegram.
    pub fn require_mutation(&self, operation: &str) -> Result<()> {
        if self.is_observe() {
            bail!(
                "{operation} is disabled by the mutation gate while safety.mode=observe or runtime.dry_run=true"
            );
        }
        Ok(())
    }

    pub fn tags_are_managed(&self, tags: &str) -> bool {
        let actual: std::collections::HashSet<&str> = tags
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .collect();
        self.safety
            .required_tags
            .iter()
            .all(|required| actual.contains(required.as_str()))
    }

    pub fn min_file_size_bytes(&self) -> u64 {
        self.rules.min_file_size_mb.saturating_mul(1024 * 1024)
    }

    pub fn uses_library_catalog(&self) -> bool {
        self.config_version >= 2
    }

    pub fn probe_batch_limit(&self) -> usize {
        if self.runtime.storage_profile == "ssd" {
            128
        } else {
            32
        }
    }

    pub fn api_key_preview(&self) -> String {
        if self.qbittorrent.api_key.trim().is_empty() {
            return "(empty)".to_string();
        }
        "(configured)".to_string()
    }
}

fn parse_runtime_bool(key: &str, value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("{key} must be true or false"),
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().trim())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn read_secret(path: &Path) -> Result<String> {
    validate_secret_file(path)?;
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read credential file {}", path.display()))?;
    let value = raw.trim().to_string();
    if value.is_empty() {
        bail!("credential file is empty: {}", path.display());
    }
    Ok(value)
}

fn validate_secret_file(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspect credential file {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        bail!(
            "credential path must be a non-symlink regular file: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = metadata.permissions().mode() & 0o777;
        // SAFETY: geteuid/getegid have no preconditions and do not mutate process state.
        let effective_uid = unsafe { libc::geteuid() };
        let effective_gid = unsafe { libc::getegid() };
        let service_owned = metadata.uid() == effective_uid && mode == 0o600;
        let root_group_readable =
            metadata.uid() == 0 && metadata.gid() == effective_gid && mode == 0o640;
        if !service_owned && !root_group_readable {
            bail!(
                "credential file {} must be service-owned 0600 or root:service-group 0640",
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    allow_unauthenticated_localhost: true
paths:
  download_dir: /srv/downloads
  dest_dir: /srv/library
rules: {}
"#;

    fn parse(raw: &str) -> Result<Config> {
        let mut config: Config = serde_yaml::from_str(raw)?;
        config.normalize()?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn minimal_config_has_safe_defaults() {
        let config = parse(MINIMAL).unwrap();
        assert_eq!(config.safety.mode, SafetyMode::Observe);
        assert_eq!(config.safety.required_tags, ["qb-manager"]);
        assert!(!config.safety.auto_tag_new_torrents);
        assert!(!config.safety.clear_force_start_on_download_complete);
        assert_eq!(config.qbittorrent.broker.queue_capacity, 32);
        assert_eq!(config.qbittorrent.broker.request_min_interval_ms, 25);
        assert_eq!(config.qbittorrent.broker.write_min_interval_ms, 250);
        assert_eq!(config.qbittorrent.broker.retry_cooldown_ms, 1_000);
        assert!(!config.archive.enabled);
        assert!(!config.dead_torrent.enabled);
        assert!(!config.codec_check.enabled);
        assert!(!config.dup_check.enabled);
        assert!(!config.skip_small_files.enabled);
        assert!(!config.faststart.enabled);
        assert!(config.is_observe());
        assert_eq!(config.runtime.disk_io_concurrency, 1);
        assert_eq!(
            config.notify.telegram.update_mode,
            TelegramUpdateMode::Polling
        );
    }

    #[test]
    fn automatic_tagging_rejects_comma_tags() {
        let raw = MINIMAL.replace(
            "rules: {}",
            "rules: {}\nsafety:\n  auto_tag_new_torrents: true\n  required_tags: ['bad,tag']",
        );
        let error = parse(&raw).unwrap_err();
        assert!(error.to_string().contains("commas"));
    }

    #[test]
    fn telegram_management_requires_one_private_admin_and_fixed_ttl() {
        let enabled = MINIMAL.replace(
            "rules: {}",
            "rules: {}\nnotifications:\n  enabled: true\n  telegram:\n    bot_token: test-token\n    chat_id: '42'\n    management:\n      enabled: true\n      admin_user_id: 42\n      proposal_ttl_secs: 3600",
        );
        assert_eq!(parse(&enabled).unwrap().telegram_admin_user_id(), 42);
        let missing = enabled
            .replace("admin_user_id: 42", "admin_user_id: 0")
            .replace("chat_id: '42'", "chat_id: '-10042'");
        assert!(parse(&missing)
            .unwrap_err()
            .to_string()
            .contains("admin_user_id"));
        let wrong_ttl = enabled.replace("proposal_ttl_secs: 3600", "proposal_ttl_secs: 60");
        assert!(parse(&wrong_ttl).unwrap_err().to_string().contains("3600"));
    }

    #[test]
    fn version_two_resolves_relative_catalog_beside_config() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        std::fs::write(
            &path,
            MINIMAL
                .replace("qbittorrent:", "config_version: 2\nqbittorrent:")
                .replace("  dest_dir: /srv/library\n", "")
                .replace(
                    "rules: {}",
                    "libraries:\n  catalog_file: libraries.yaml\nrules: {}",
                ),
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(
            config.libraries.catalog_file,
            root.path().join("libraries.yaml")
        );
    }

    #[test]
    fn disabled_telegram_does_not_read_optional_missing_token() {
        let raw = MINIMAL.replace(
            "rules: {}",
            "rules: {}\nnotifications:\n  enabled: false\n  telegram:\n    bot_token_file: /definitely/missing/token",
        );
        assert!(parse(&raw).is_ok());
    }

    #[test]
    fn webhook_requires_https_private_listener_and_a_strong_file_secret() {
        let root = tempfile::tempdir().unwrap();
        let secret = root.path().join("webhook-secret");
        std::fs::write(&secret, "0123456789abcdef0123456789abcdef\n").unwrap(); // gitleaks:allow
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let telegram = format!(
            "rules: {{}}\nnotifications:\n  enabled: true\n  telegram:\n    bot_token: test-token\n    chat_id: '42'\n    update_mode: webhook\n    webhook:\n      public_url: https://qb.example.test/telegram/webhook\n      listen_addr: 127.0.0.1:8090\n      secret_token_file: {}",
            secret.display()
        );
        let valid = MINIMAL.replace("rules: {}", &telegram);
        let config = parse(&valid).unwrap();
        assert_eq!(
            config.notify.telegram.update_mode,
            TelegramUpdateMode::Webhook
        );
        assert_eq!(
            config.notify.telegram.webhook.secret_token,
            "0123456789abcdef0123456789abcdef"
        );
        let insecure = valid.replace("https://", "http://");
        assert!(parse(&insecure).unwrap_err().to_string().contains("HTTPS"));
        let public_listener = valid.replace("127.0.0.1:8090", "0.0.0.0:8090");
        assert!(parse(&public_listener)
            .unwrap_err()
            .to_string()
            .contains("loopback or private"));
        for unsafe_path in [
            "https://qb.example.test/telegram/{token}",
            "https://qb.example.test/telegram/*hook",
            "https://qb.example.test/telegram//hook",
            "https://qb.example.test/telegram/%2Fhook",
        ] {
            let unsafe_url = valid.replace("https://qb.example.test/telegram/webhook", unsafe_path);
            assert!(parse(&unsafe_url)
                .unwrap_err()
                .to_string()
                .contains("static safe ASCII"));
        }
    }

    #[test]
    fn rejects_unknown_fields() {
        let raw = MINIMAL.replace("rules: {}", "rules: {}\nunsafe_delete_all: true");
        let error = serde_yaml::from_str::<Config>(&raw).unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn active_mode_requires_a_tag_boundary() {
        let raw = MINIMAL.replace(
            "rules: {}",
            "rules: {}\nsafety:\n  mode: active\n  required_tags: []",
        );
        let error = parse(&raw).unwrap_err();
        assert!(error.to_string().contains("required_tags"));
    }

    #[test]
    fn qbittorrent_endpoint_rejects_embedded_credentials_and_non_http_schemes() {
        for endpoint in [
            "http://user:password@127.0.0.1:8080",
            "file:///run/qbittorrent.sock",
            "http://127.0.0.1:8080?token=secret",
            "http://127.0.0.1:8080/#credentials",
        ] {
            let raw = MINIMAL.replace("http://127.0.0.1:8080", endpoint);
            let error = parse(&raw).unwrap_err();
            assert!(error.to_string().contains("qbittorrent.endpoint"));
            assert!(!error.to_string().contains("password"));
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn qbittorrent_transport_and_localhost_bypass_require_explicit_opt_in() {
        let no_local_bypass = MINIMAL.replace("    allow_unauthenticated_localhost: true\n", "");
        let error = parse(&no_local_bypass).unwrap_err();
        assert!(error
            .to_string()
            .contains("allow_unauthenticated_localhost=true"));

        let remote = MINIMAL
            .replace("http://127.0.0.1:8080", "http://qbittorrent:8080")
            .replace(
                "  endpoint: http://qbittorrent:8080",
                "  endpoint: http://qbittorrent:8080\n  api_key: synthetic-test-key",
            );
        let error = parse(&remote).unwrap_err();
        assert!(error
            .to_string()
            .contains("allow_insecure_remote_http=true"));
        let explicitly_allowed = remote.replace(
            "  api_key: synthetic-test-key",
            "  api_key: synthetic-test-key\n  allow_insecure_remote_http: true",
        );
        assert!(parse(&explicitly_allowed).is_ok());

        let remote_tls = explicitly_allowed
            .replace("http://qbittorrent:8080", "https://qbittorrent.example")
            .replace("  allow_insecure_remote_http: true\n", "");
        assert!(parse(&remote_tls).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn credential_files_reject_symlinks_and_unsafe_modes_and_empty_env_uses_file() {
        use std::ffi::OsString;
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::Mutex;

        static ENV_LOCK: Mutex<()> = Mutex::new(());
        struct RestoreEnv(Option<OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                if let Some(value) = self.0.take() {
                    std::env::set_var("QB_MANAGER_QB_API_KEY", value);
                } else {
                    std::env::remove_var("QB_MANAGER_QB_API_KEY");
                }
            }
        }

        let _guard = ENV_LOCK.lock().unwrap();
        let _restore = RestoreEnv(std::env::var_os("QB_MANAGER_QB_API_KEY"));
        std::env::set_var("QB_MANAGER_QB_API_KEY", "");

        let root = tempfile::tempdir().unwrap();
        let secret = root.path().join("api-key");
        std::fs::write(&secret, "file-secret\n").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config_path = root.path().join("config.yaml");
        let raw = MINIMAL
            .replace("    allow_unauthenticated_localhost: true\n", "")
            .replace(
                "  auth:\n",
                &format!("  auth:\n    api_key_file: {}\n", secret.display()),
            );
        std::fs::write(&config_path, &raw).unwrap();
        let loaded = Config::load(&config_path).unwrap();
        assert_eq!(loaded.qbittorrent.api_key, "file-secret");

        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = Config::load(&config_path).unwrap_err();
        assert!(error.to_string().contains("service-owned 0600"));

        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let linked = root.path().join("linked-key");
        symlink(&secret, &linked).unwrap();
        let linked_raw = raw.replace(&secret.display().to_string(), &linked.display().to_string());
        std::fs::write(&config_path, linked_raw).unwrap();
        let error = Config::load(&config_path).unwrap_err();
        assert!(error.to_string().contains("non-symlink regular file"));
    }

    #[test]
    fn tags_must_include_every_required_value() {
        let mut config = parse(MINIMAL).unwrap();
        config.safety.required_tags = vec!["qb-manager".into(), "archive".into()];
        assert!(config.tags_are_managed("movies, archive, qb-manager"));
        assert!(!config.tags_are_managed("movies, qb-manager"));
    }

    #[test]
    fn jellyfin_edge_preset_applies_known_media_profile() {
        let raw = MINIMAL.replace(
            "rules: {}",
            "rules: {}\nmedia:\n  preset: jellyfin_edge\ncodec_check:\n  allowed_video_codecs: [vp9]",
        );
        let config = parse(&raw).unwrap();
        assert_eq!(config.codec_check.allowed_video_codecs, ["h264", "hevc"]);
        assert!(config
            .codec_check
            .allowed_audio_codecs
            .contains(&"eac3".to_string()));
        assert_eq!(config.faststart.exts, [".mp4", ".m4v", ".mov"]);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_path_check_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let download = root.path().join("downloads");
        std::fs::create_dir(&download).unwrap();
        symlink(outside.path(), download.join("escape")).unwrap();
        let mut config = parse(MINIMAL).unwrap();
        config.paths.download_dir = download.clone();
        let error = config
            .validate_download_path(&download.join("escape"))
            .unwrap_err();
        assert!(error.to_string().contains("not a strict descendant"));

        let error = config
            .validate_download_path(&download.join("safe/../escape"))
            .unwrap_err();
        assert!(error.to_string().contains("must not contain '..'"));
    }
}
