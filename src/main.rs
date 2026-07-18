use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use anstyle::{AnsiColor, Effects, Style};
use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use qb_manager::cli_ui::{
    Alignment, ColorPolicy, OutputTarget, Table, TableCell, TerminalStyle, Tone,
};
use qb_manager::codec::{
    bad_summary, check_path, format_report, format_telegram_alert, log_report, torrent_check_key,
    CheckReport, CheckStatus, CodecState,
};
use qb_manager::config::{Config, DeadTorrentAction, TelegramUpdateMode};
use qb_manager::dead::{
    append_audit, authorize_live_dead_delete, build_record, classify_dead_signal,
    max_observation_gap_secs, now_unix, path_ok_for_dead,
};
use qb_manager::dup::{
    build_library_index, build_qb_index, build_targeted_cached_library_index,
    check_duplicate_indexed, duplicate_candidate_code, format_report as format_dup_report,
    format_telegram_alert_localized as format_dup_telegram, log_report as log_dup_report,
    match_summary, DupState, DupStatus, LibraryIndex, LibraryIndexCache,
};
use qb_manager::faststart::{faststart_tree, FaststartAction};
use qb_manager::library::{
    is_incomplete_archive_name, library_tag_route, require_rclone_config_writable, CatalogStore,
    Library, LibraryBackend, LibraryCatalog, LibraryKind, CATALOG_VERSION,
    DEFAULT_LOCAL_INDEX_INTERVAL_SECS, DEFAULT_RCLONE_CHECKERS, DEFAULT_RCLONE_INDEX_INTERVAL_SECS,
    DEFAULT_RCLONE_MULTI_THREAD_STREAMS, DEFAULT_RCLONE_TRANSFERS,
};
use qb_manager::notify::{CallbackAction, Notifier};
use qb_manager::qb::{is_archive_state, is_download_complete, is_eligible, QbClient};
use qb_manager::skip_small::{skip_small_files_in_active, SkipSmallState};
use qb_manager::status_tui::{
    ActivityState, ArchiveActivityView, ArchivePipelineView, ConnectionView, HealthState,
    IssueLevel, IssueView, JobSummaryView, LibraryView, ProgressView, StatusTuiConfig,
    StatusViewModel, TorrentSummaryView, TransportView,
};

fn cli_help_styles() -> clap::builder::Styles {
    clap::builder::Styles::styled()
        .header(
            Style::new()
                .fg_color(Some(AnsiColor::BrightCyan.into()))
                .effects(Effects::BOLD),
        )
        .usage(
            Style::new()
                .fg_color(Some(AnsiColor::BrightMagenta.into()))
                .effects(Effects::BOLD),
        )
        .literal(
            Style::new()
                .fg_color(Some(AnsiColor::BrightBlue.into()))
                .effects(Effects::BOLD),
        )
        .placeholder(Style::new().fg_color(Some(AnsiColor::BrightCyan.into())))
        .valid(Style::new().fg_color(Some(AnsiColor::BrightGreen.into())))
        .invalid(
            Style::new()
                .fg_color(Some(AnsiColor::BrightRed.into()))
                .effects(Effects::BOLD),
        )
        .error(
            Style::new()
                .fg_color(Some(AnsiColor::BrightRed.into()))
                .effects(Effects::BOLD),
        )
}

#[derive(Debug, Parser)]
#[command(
    name = "qb-manager",
    about = "Safe, durable qBittorrent archive manager (also installed as `qb`)",
    version,
    styles = cli_help_styles(),
    after_help = "Start safely:\n  qb doctor\n  qb status\n  qb status --json\n\nHuman output is styled only on capable terminals. JSON remains stable and ANSI-free.",
    long_version = concat!(
        env!("CARGO_PKG_VERSION"),
        "\ncommit ",
        env!("QB_MANAGER_GIT_COMMIT"),
        "\ntarget ",
        env!("QB_MANAGER_BUILD_TARGET"),
        "\nprofile ",
        env!("QB_MANAGER_BUILD_PROFILE")
    )
)]
struct Cli {
    /// Path to config.yaml (default: $QB_MANAGER_CONFIG, else /etc/qb-manager/config.yaml, else ./config.yaml)
    #[arg(short, long, global = true, default_value_os_t = default_config_path())]
    config: PathBuf,

    /// ANSI color policy for human-readable output.
    #[arg(long, global = true, value_enum, default_value_t = ColorPolicy::Auto)]
    color: ColorPolicy,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Create a safe starter configuration without overwriting existing files.
    Init {
        /// Destination path; defaults to the global --config path.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Companion media-library catalog path.
        #[arg(long)]
        catalog_output: Option<PathBuf>,
        /// Telegram message language written into the starter configuration.
        #[arg(long, value_enum, default_value_t = UiLanguage::En)]
        language: UiLanguage,
    },
    /// Run the manager daemon or one reconciliation pass.
    Run {
        /// Run one full pass and exit; it may mutate when active unless --dry-run is also set.
        #[arg(long)]
        once: bool,
        /// Print a pure read-only plan with zero qB, SQLite, filesystem, hook, or Telegram writes.
        #[arg(long, requires = "once")]
        dry_run: bool,
    },
    /// Show qBittorrent and durable job status.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Render one human-readable snapshot even on an interactive terminal.
        #[arg(long)]
        once: bool,
        /// Interactive refresh interval in seconds.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=60), default_value_t = 1)]
        interval: u64,
    },
    /// Find torrents or library entries.
    Find {
        query: String,
        #[arg(long, value_enum, default_value_t = SearchSource::All)]
        source: SearchSource,
        #[arg(short = 'q', long)]
        quiet: bool,
    },
    /// Check a path, torrent hash, or name.
    Check {
        target: String,
        #[arg(long, value_enum)]
        only: Option<CheckKind>,
        #[arg(long)]
        notify: bool,
    },
    /// Optimize MP4/MOV files for fast playback.
    Optimize {
        path: PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
    /// Validate configuration and external dependencies.
    Doctor {
        /// Emit machine-readable JSON; failures still return a non-zero exit code.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or recover durable jobs.
    Jobs {
        #[command(subcommand)]
        command: JobsCommand,
    },
    /// Manage local and rclone-mounted media libraries.
    #[command(alias = "library")]
    Lib {
        #[command(subcommand)]
        command: LibCommand,
    },
    /// Inspect or hot-update runtime settings.
    Set {
        /// `ls`, `reset <property>`, or `<property> <value>`.
        #[arg(num_args = 1..=2)]
        args: Vec<String>,
        /// Emit machine-readable JSON with `qb set ls`.
        #[arg(long)]
        json: bool,
    },
    /// Manage qBittorrent tasks inside the required-tag boundary.
    #[command(alias = "task")]
    Torrent {
        #[command(subcommand)]
        command: TorrentCliCommand,
    },
    /// Uninstall qb-manager from a Linux/systemd host without touching media.
    Uninstall {
        /// Preview every action without stopping services or deleting files.
        #[arg(long)]
        dry_run: bool,
        /// Emit one machine-readable report without ANSI styling.
        #[arg(long)]
        json: bool,
        /// Also remove fixed internal config, state, log, and backup roots.
        #[arg(long)]
        purge: bool,
        /// Required confirmation for --purge.
        #[arg(long, requires = "purge")]
        yes: bool,
    },
    /// Run archive / dead / codec / dup daemon (default)
    #[command(hide = true)]
    Daemon,
    /// Search library + qB by code / prefix / name (like grep)
    #[command(hide = true)]
    Grep {
        /// Query: SSIS, SSIS-522, abp984, 人名片段…
        query: String,
        /// Only search dest_dir library
        #[arg(long)]
        lib_only: bool,
        /// Only search qBittorrent list
        #[arg(long)]
        qb_only: bool,
        /// Quiet: path or hash+name only
        #[arg(short = 'q', long)]
        quiet: bool,
    },
    /// Short alias for check-dup by name (duplicate check)
    #[command(hide = true)]
    Dup {
        /// Code or free-form name
        query: String,
        /// Force Telegram alert even if already alerted
        #[arg(long)]
        force_notify: bool,
    },
    /// Check whether a torrent/path is Direct Play compatible (H.264+AAC/MP3)
    #[command(hide = true)]
    CheckFormat {
        /// Torrent hash (preferred for qB external programs: %I)
        #[arg(long)]
        hash: Option<String>,
        /// Host path or qB content path (mapped via path_map)
        #[arg(long)]
        path: Option<PathBuf>,
        /// Optional display name
        #[arg(long)]
        name: Option<String>,
        /// Force Telegram alert even if already alerted
        #[arg(long)]
        force_notify: bool,
    },
    /// Check whether a torrent/name is a duplicate of qB list or library
    #[command(hide = true)]
    CheckDup {
        /// Torrent hash
        #[arg(long)]
        hash: Option<String>,
        /// Free-form name (optional if --hash given)
        #[arg(long)]
        name: Option<String>,
        /// Force Telegram alert even if already alerted
        #[arg(long)]
        force_notify: bool,
    },
    /// Copy-remux MP4 for Direct Play: moov faststart, primary A/V map, optional ts fix
    #[command(hide = true)]
    Faststart {
        /// File or directory (e.g. /emby/pikpak or a single .mp4)
        #[arg(long)]
        path: PathBuf,
        /// List actions only; do not write files
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SearchSource {
    All,
    Library,
    Qb,
}

#[derive(Debug, Subcommand)]
enum TorrentCliCommand {
    List {
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Show {
        torrent: String,
        #[arg(long)]
        json: bool,
    },
    Add {
        #[arg(required=true, num_args=1.., value_name="MAGNET")]
        magnets: Vec<String>,
        #[arg(long)]
        paused: bool,
    },
    Start {
        torrents: Vec<String>,
    },
    Stop {
        torrents: Vec<String>,
    },
    Recheck {
        torrents: Vec<String>,
    },
    Reannounce {
        torrents: Vec<String>,
    },
    ForceStart {
        torrent: String,
    },
    ForceStop {
        torrent: String,
    },
    Manage {
        hash: String,
    },
    Unmanage {
        torrent: String,
    },
    Delete {
        torrent: String,
        #[arg(long)]
        delete_files: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CheckKind {
    Format,
    Duplicate,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum UiLanguage {
    En,
    ZhCn,
}

#[derive(Debug, Subcommand)]
enum JobsCommand {
    /// List pending and failed jobs.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Retry an unresolved hook or notification by durable id.
    Retry {
        /// Hook or notification id shown by `qb jobs list`.
        id: String,
    },
    /// Cancel an archive job by torrent hash.
    Cancel {
        /// Full torrent hash; no qBittorrent or filesystem data is changed.
        hash: String,
    },
    /// Replace cancelled pre-detach full-hash jobs with new sampled-fingerprint job identities.
    RebuildPlanned {
        /// Exact full torrent hash; repeat --hash for an all-or-nothing batch.
        #[arg(long = "hash", required = true, action = clap::ArgAction::Append)]
        hashes: Vec<String>,
        /// The only supported replacement fingerprint protocol.
        #[arg(long, default_value = "sampled_sha256_100x1m_v1")]
        fingerprint: String,
        /// Confirm the offline durable-job replacement.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum LibCommand {
    /// List configured libraries and their current role.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one library.
    Show {
        /// Library ID from `qb lib list`.
        id: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a local or rclone-mounted library.
    Add {
        #[command(subcommand)]
        command: LibAddCommand,
    },
    /// Edit mutable fields of a library; IDs and kinds never change.
    Edit {
        /// Library ID from `qb lib list`.
        id: String,
        /// Human-readable display name.
        #[arg(long)]
        name: Option<String>,
        /// Local archive root or host-managed rclone mount path.
        #[arg(long)]
        path: Option<PathBuf>,
        /// External local workspace used before the final media-library publish.
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Rclone archive destination in `remote:path` form.
        #[arg(long)]
        remote: Option<String>,
        /// Legacy remote workspace retained for compatibility with existing catalogs.
        #[arg(long = "remote-workspace")]
        remote_workspace: Option<String>,
        /// Rclone configuration file readable by qb-manager.
        #[arg(long = "rclone-config")]
        rclone_config: Option<PathBuf>,
        /// Rclone executable path.
        #[arg(long)]
        binary: Option<PathBuf>,
        /// Number of parallel rclone file transfers.
        #[arg(long)]
        transfers: Option<u32>,
        /// Number of parallel rclone metadata checkers.
        #[arg(long)]
        checkers: Option<u32>,
        /// Number of streams per large rclone file transfer.
        #[arg(long = "multi-thread-streams")]
        multi_thread_streams: Option<u32>,
        /// Seconds between automatic cached-index refreshes.
        #[arg(long)]
        index_interval_secs: Option<u64>,
        /// Allow or prevent new archives targeting this library.
        #[arg(long)]
        archive_enabled: Option<bool>,
    },
    /// Allow a library to participate in routing and indexing.
    Enable {
        /// Library ID from `qb lib list`.
        id: String,
    },
    /// Disable an unused library.
    Disable {
        /// Library ID from `qb lib list`.
        id: String,
    },
    /// Remove only the catalog entry; media files are never deleted.
    #[command(alias = "remove")]
    Delete {
        /// Library ID from `qb lib list`.
        id: String,
    },
    /// Select the default destination for non-overridden live and future torrents.
    Use {
        /// Enabled, archive-enabled library ID.
        id: String,
        /// Also invalidate every existing per-torrent assignment.
        #[arg(long)]
        all: bool,
    },
    /// Assign one or more live torrents to a specific future archive library.
    Assign {
        /// Enabled, archive-enabled library ID.
        id: String,
        /// Full torrent hashes or unique hash prefixes.
        #[arg(required = true, num_args = 1..)]
        torrents: Vec<String>,
    },
    /// Remove per-torrent assignments so the default archive library applies.
    Unassign {
        /// Full torrent hashes or unique hash prefixes.
        #[arg(required = true, num_args = 1..)]
        torrents: Vec<String>,
    },
    /// List active per-torrent assignments.
    Assignments {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Validate catalog entries and runtime connectivity.
    Check {
        /// Check only this library ID; omit to check all libraries.
        id: Option<String>,
        /// Create and delete a probe at the archive destination.
        #[arg(long)]
        write_test: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Refresh one or all cached top-level indexes.
    Refresh {
        /// Refresh only this library ID; omit to refresh all enabled libraries.
        id: Option<String>,
    },
    /// Convert a v1 paths.dest_dir configuration to a v2 catalog.
    Migrate {
        /// Print a summary and catalog without writing files or config contents.
        #[arg(long)]
        dry_run: bool,
    },
    /// Upgrade a catalog v1 file to v2 external local archive workspaces.
    MigrateCatalog {
        /// Print the complete v2 catalog without changing files.
        #[arg(long)]
        dry_run: bool,
        /// Per-library local workspace mapping in `id=/absolute/path` form.
        #[arg(long = "workspace", value_name = "ID=PATH")]
        workspaces: Vec<String>,
        /// Optional legacy remote workspace mapping in `id=remote:path` form.
        #[arg(long = "remote-workspace", value_name = "ID=REMOTE:PATH")]
        remote_workspaces: Vec<String>,
        /// Disable archive writes for a browse/index-only library during migration.
        #[arg(long = "disable-archive", value_name = "ID")]
        disable_archive: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum LibAddCommand {
    /// Add a local filesystem media library.
    Local {
        /// Stable slug used by routing commands.
        id: String,
        /// Absolute local archive root.
        #[arg(long)]
        path: PathBuf,
        /// External workspace on the same filesystem as the media root.
        #[arg(long)]
        workspace: PathBuf,
        /// Human-readable display name; defaults to the ID.
        #[arg(long)]
        name: Option<String>,
        /// Make this the default for non-overridden live and future torrents.
        #[arg(long = "use")]
        use_now: bool,
    },
    /// Add an rclone-mounted media library with direct rclone archive writes.
    Rclone {
        /// Stable slug used by routing commands.
        id: String,
        /// Absolute path of the existing host-managed rclone mount.
        #[arg(long)]
        mount: PathBuf,
        /// Rclone archive destination in `remote:path` form.
        #[arg(long)]
        remote: String,
        /// External local workspace used for cleanup and Faststart.
        #[arg(long)]
        workspace: PathBuf,
        /// Legacy remote workspace retained in the catalog but unused by new archives.
        #[arg(long = "remote-workspace")]
        remote_workspace: Option<String>,
        /// Rclone configuration file readable by qb-manager.
        #[arg(long = "rclone-config")]
        rclone_config: PathBuf,
        /// Rclone executable path.
        #[arg(long, default_value = "/usr/bin/rclone")]
        binary: PathBuf,
        /// Human-readable display name; defaults to the ID.
        #[arg(long)]
        name: Option<String>,
        /// Make this the default for non-overridden live and future torrents.
        #[arg(long = "use")]
        use_now: bool,
    },
}

// The binary remains one Rust module so command visibility and execution order
// cannot change; same-scope includes only separate operator-facing concerns.
include!("main_parts/entry.rs");
include!("main_parts/status.rs");
include!("main_parts/libraries.rs");
include!("main_parts/daemon.rs");
include!("main_parts/workers.rs");
include!("main_parts/poll.rs");

#[cfg(test)]
include!("main_tests.rs");
