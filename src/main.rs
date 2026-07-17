use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use qb_manager::codec::{
    bad_summary, check_path, format_report, format_telegram_alert, log_report, torrent_check_key,
    CheckReport, CheckStatus, CodecState,
};
use qb_manager::config::{Config, DeadTorrentAction};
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
use qb_manager::faststart::{
    faststart_tree, format_summary as format_faststart_summary, FaststartAction,
};
use qb_manager::library::{
    CatalogStore, Library, LibraryBackend, LibraryCatalog, LibraryKind, CATALOG_VERSION,
    DEFAULT_LOCAL_INDEX_INTERVAL_SECS, DEFAULT_RCLONE_CHECKERS, DEFAULT_RCLONE_INDEX_INTERVAL_SECS,
    DEFAULT_RCLONE_MULTI_THREAD_STREAMS, DEFAULT_RCLONE_TRANSFERS,
};
use qb_manager::notify::{CallbackAction, Notifier};
use qb_manager::qb::{is_archive_state, is_download_complete, is_eligible, QbClient};
use qb_manager::search::{format_hit, search_cached_libraries, search_library, search_qb};
use qb_manager::skip_small::{skip_small_files_in_active, SkipSmallState};

#[derive(Debug, Parser)]
#[command(
    name = "qb-manager",
    about = "Safe, durable qBittorrent archive manager (also installed as `qb`)",
    version,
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
        /// Rclone archive destination in `remote:path` form.
        #[arg(long)]
        remote: Option<String>,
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
    /// Remove per-torrent assignments so the global destination applies.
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

fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("QB_MANAGER_CONFIG") {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let etc = PathBuf::from("/etc/qb-manager/config.yaml");
    if etc.is_file() {
        return etc;
    }
    PathBuf::from("config.yaml")
}

fn load_library_catalog(cfg: &Config) -> Result<LibraryCatalog> {
    let catalog = if cfg.uses_library_catalog() {
        CatalogStore::new(&cfg.libraries.catalog_file).load(&cfg.paths.download_dir)?
    } else {
        if cfg.paths.dest_dir.as_os_str().is_empty() {
            bail!("legacy configuration has no paths.dest_dir; run `qb lib migrate`");
        }
        LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 0,
            assignment_epoch: 0,
            active_library: "legacy-local".to_string(),
            libraries: vec![Library {
                id: "legacy-local".to_string(),
                name: "Legacy local library".to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                backend: LibraryBackend::Local {
                    root: cfg.paths.dest_dir.clone(),
                },
            }],
        }
    };
    catalog.validate(&cfg.paths.download_dir)?;
    let cache = CATALOG_CACHE.get_or_init(|| RwLock::new(std::collections::HashMap::new()));
    if let Ok(mut cache) = cache.write() {
        cache.insert(cfg.libraries.catalog_file.clone(), catalog.clone());
    }
    Ok(catalog)
}

/// Load routing for commands that promise zero filesystem writes. Catalog writers use atomic
/// rename, so reading the complete file without touching the advisory lock is coherent.
fn load_library_catalog_read_only(cfg: &Config) -> Result<LibraryCatalog> {
    let catalog = if cfg.uses_library_catalog() {
        CatalogStore::new(&cfg.libraries.catalog_file).load_read_only(&cfg.paths.download_dir)?
    } else {
        if cfg.paths.dest_dir.as_os_str().is_empty() {
            bail!("legacy configuration has no paths.dest_dir; run `qb lib migrate`");
        }
        LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 0,
            assignment_epoch: 0,
            active_library: "legacy-local".to_string(),
            libraries: vec![Library {
                id: "legacy-local".to_string(),
                name: "Legacy local library".to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                backend: LibraryBackend::Local {
                    root: cfg.paths.dest_dir.clone(),
                },
            }],
        }
    };
    catalog.validate(&cfg.paths.download_dir)?;
    Ok(catalog)
}

static CATALOG_CACHE: OnceLock<RwLock<std::collections::HashMap<PathBuf, LibraryCatalog>>> =
    OnceLock::new();

fn load_runtime_library_catalog(cfg: &Config) -> Result<LibraryCatalog> {
    match load_library_catalog(cfg) {
        Ok(catalog) => Ok(catalog),
        Err(error) => {
            let cached = CATALOG_CACHE
                .get()
                .and_then(|cache| cache.read().ok())
                .and_then(|cache| cache.get(&cfg.libraries.catalog_file).cloned());
            if let Some(catalog) = cached {
                warn!(
                    path = %cfg.libraries.catalog_file.display(),
                    error = %format!("{error:#}"),
                    revision = catalog.revision,
                    "invalid library catalog update; keeping last-known-good snapshot"
                );
                Ok(catalog)
            } else {
                Err(error)
            }
        }
    }
}

fn catalog_digest(catalog: &LibraryCatalog) -> Result<String> {
    let bytes = serde_yaml::to_string(catalog).context("serialize library catalog digest")?;
    Ok(format!("{:x}", Sha256::digest(bytes.as_bytes())))
}

fn library_kind_name(kind: LibraryKind) -> &'static str {
    match kind {
        LibraryKind::Local => "local",
        LibraryKind::RcloneMount => "rclone_mount",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryHealthNotification {
    None,
    Waiting,
    Recovered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryMutationGuard {
    None,
    NoUnfinishedJobs,
    Unreferenced,
}

fn library_health_notification(previous: Option<&str>, current: &str) -> LibraryHealthNotification {
    match (previous, current) {
        (Some("offline"), "healthy") => LibraryHealthNotification::Recovered,
        (Some("offline"), "offline") => LibraryHealthNotification::None,
        (_, "offline") => LibraryHealthNotification::Waiting,
        _ => LibraryHealthNotification::None,
    }
}

fn resolve_archive_route(
    cfg: &Config,
    state: &qb_manager::state::StateStore,
    torrent_hash: &str,
) -> Result<(LibraryCatalog, Library, String, String)> {
    let catalog = load_runtime_library_catalog(cfg)?;
    let digest = catalog_digest(&catalog)?;
    if let Some(assignment) =
        state.torrent_library_assignment_at_epoch(torrent_hash, catalog.assignment_epoch)?
    {
        let library = catalog.find(&assignment.library_id).with_context(|| {
            format!(
                "torrent is assigned to missing library {}",
                assignment.library_id
            )
        })?;
        if !library.enabled || !library.archive_enabled {
            bail!(
                "torrent is assigned to library {} which is not enabled for archives",
                library.id
            );
        }
        return Ok((
            catalog.clone(),
            library.clone(),
            "assignment".to_string(),
            digest,
        ));
    }
    let library = catalog
        .active()
        .context("library catalog has no active archive library")?
        .clone();
    let route_source = if cfg.uses_library_catalog() {
        "global"
    } else {
        "legacy"
    };
    Ok((catalog, library, route_source.to_string(), digest))
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let is_daemon = matches!(
        &cli.command,
        Some(Commands::Run { once: false, .. } | Commands::Daemon)
    );
    let default_filter = if is_daemon { "info" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter)),
        )
        .with_target(false)
        .init();

    let Some(command) = cli.command else {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };
    if let Commands::Init {
        output,
        catalog_output,
        language,
    } = command
    {
        return run_init(
            output.as_deref().unwrap_or(&cli.config),
            catalog_output.as_deref(),
            language,
        );
    }
    let base_cfg = Config::load(&cli.config)
        .with_context(|| format!("load config {}", cli.config.display()))?;
    if let Commands::Set { args, json } = &command {
        return run_set(&cli.config, &base_cfg, args, *json);
    }
    let daemon_command = matches!(
        &command,
        Commands::Run { once: false, .. } | Commands::Daemon
    );
    let mut cfg = if daemon_command {
        base_cfg
    } else {
        qb_manager::runtime_settings::load_effective(&base_cfg)?.0
    };

    match command {
        Commands::Init { .. } => unreachable!("handled before config loading"),
        Commands::Run { once, dry_run } => {
            if once && (dry_run || cfg.is_strict_dry_run()) {
                return run_once_dry(&cfg).await;
            }
            if dry_run {
                cfg.runtime.dry_run = true;
            }
            if once {
                run_once(&cfg).await
            } else {
                if cfg.is_strict_dry_run() {
                    bail!(
                        "runtime.dry_run requires `run --once --dry-run`; refusing to start a daemon that would create durable runtime state"
                    );
                }
                run_daemon(cfg).await
            }
        }
        Commands::Status { json } => run_status(&cfg, json).await,
        Commands::Find {
            query,
            source,
            quiet,
        } => {
            let code = run_grep(
                &cfg,
                &query,
                matches!(source, SearchSource::Library),
                matches!(source, SearchSource::Qb),
                quiet,
            )
            .await?;
            std::process::exit(code);
        }
        Commands::Check {
            target,
            only,
            notify,
        } => {
            let code = run_check_target(&cfg, &target, only, notify).await?;
            std::process::exit(code);
        }
        Commands::Optimize { path, dry_run } => {
            let code = run_faststart(&cfg, &path, dry_run)?;
            std::process::exit(code);
        }
        Commands::Doctor { json } => run_doctor(&cfg, json).await,
        Commands::Jobs { command } => run_jobs(&cfg, command),
        Commands::Lib { command } => run_lib(&cli.config, &cfg, command).await,
        Commands::Set { .. } => unreachable!("handled before effective config loading"),
        Commands::Torrent { command } => run_torrent_cli(&cfg, command).await,
        Commands::Daemon => {
            eprintln!("warning: `daemon` is deprecated; use `run`");
            run_daemon(cfg).await
        }
        Commands::Grep {
            query,
            lib_only,
            qb_only,
            quiet,
        } => {
            eprintln!("warning: `grep` is deprecated; use `find`");
            let code = run_grep(&cfg, &query, lib_only, qb_only, quiet).await?;
            std::process::exit(code);
        }
        Commands::Dup {
            query,
            force_notify,
        } => {
            eprintln!("warning: `dup` is deprecated; use `check`");
            let code = run_check_dup(&cfg, None, Some(query), force_notify).await?;
            std::process::exit(code);
        }
        Commands::CheckFormat {
            hash,
            path,
            name,
            force_notify,
        } => {
            eprintln!("warning: `check-format` is deprecated; use `check --only format`");
            let code = run_check_format(&cfg, hash, path, name, force_notify).await?;
            std::process::exit(code);
        }
        Commands::CheckDup {
            hash,
            name,
            force_notify,
        } => {
            eprintln!("warning: `check-dup` is deprecated; use `check --only duplicate`");
            let code = run_check_dup(&cfg, hash, name, force_notify).await?;
            std::process::exit(code);
        }
        Commands::Faststart { path, dry_run } => {
            eprintln!("warning: `faststart` is deprecated; use `optimize`");
            let code = run_faststart(&cfg, &path, dry_run)?;
            std::process::exit(code);
        }
    }
}

async fn run_torrent_cli(cfg: &Config, command: TorrentCliCommand) -> Result<()> {
    use qb_manager::torrent_control::{managed_torrents, resolve_managed};
    let mut client = QbClient::new(cfg)?;
    match command {
        TorrentCliCommand::List {
            state: wanted,
            query,
            json,
        } => {
            let mut torrents = managed_torrents(cfg, client.list_torrents().await?);
            if let Some(wanted) = wanted {
                torrents.retain(|torrent| torrent.state.eq_ignore_ascii_case(&wanted));
            }
            if let Some(query) = query {
                let query = query.to_ascii_lowercase();
                torrents.retain(|torrent| torrent.name.to_ascii_lowercase().contains(&query));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&torrents)?);
            } else {
                for torrent in torrents {
                    println!(
                        "{}\t{:.1}%\t{}\t{}",
                        qb_manager::qb::short_hash(&torrent.hash),
                        torrent.progress * 100.0,
                        torrent.state,
                        torrent.name
                    );
                }
            }
        }
        TorrentCliCommand::Show { torrent, json } => {
            let listed = client.list_torrents().await?;
            let torrent = resolve_managed(cfg, &listed, &torrent)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&torrent)?);
            } else {
                println!(
                    "{}\n{}\nstate={} progress={:.2}% ratio={:.2} tags={}",
                    torrent.hash,
                    torrent.name,
                    torrent.state,
                    torrent.progress * 100.0,
                    torrent.ratio,
                    torrent.tags
                );
            }
        }
        mutation => {
            cfg.require_mutation("CLI torrent mutation")?;
            let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)
                .context(
                    "torrent mutation refused while another qb-manager instance is running; stop only qb-manager before retrying",
                )?;
            let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
            run_torrent_mutation(cfg, &mut client, &state, mutation).await?;
        }
    }
    Ok(())
}

async fn run_torrent_mutation(
    cfg: &Config,
    client: &mut QbClient,
    state: &qb_manager::state::StateStore,
    command: TorrentCliCommand,
) -> Result<()> {
    use qb_manager::torrent_control::{execute, TorrentCommand};
    match command {
        TorrentCliCommand::Add { magnets, paused } => {
            if magnets.len() > 20 {
                bail!("at most 20 magnets may be added at once");
            }
            for magnet in magnets {
                client
                    .add_magnet(&magnet, &cfg.safety.required_tags, paused)
                    .await?;
                println!("added magnet with required tags");
            }
        }
        TorrentCliCommand::Delete {
            torrent,
            delete_files,
            yes,
        } => {
            if !yes {
                bail!("deletion requires --yes; deleting data also requires --delete-files");
            }
            let result = execute(
                cfg,
                client,
                state,
                &torrent,
                TorrentCommand::Delete { delete_files },
            )
            .await?;
            println!("{}\t{}", result.action, result.name);
        }
        other => {
            let (selectors, action) = match other {
                TorrentCliCommand::Start { torrents } => (torrents, TorrentCommand::Start),
                TorrentCliCommand::Stop { torrents } => (torrents, TorrentCommand::Stop),
                TorrentCliCommand::Recheck { torrents } => (torrents, TorrentCommand::Recheck),
                TorrentCliCommand::Reannounce { torrents } => {
                    (torrents, TorrentCommand::Reannounce)
                }
                TorrentCliCommand::ForceStart { torrent } => {
                    (vec![torrent], TorrentCommand::ForceStart(true))
                }
                TorrentCliCommand::ForceStop { torrent } => {
                    (vec![torrent], TorrentCommand::ForceStart(false))
                }
                TorrentCliCommand::Manage { hash } => (vec![hash], TorrentCommand::Manage),
                TorrentCliCommand::Unmanage { torrent } => {
                    (vec![torrent], TorrentCommand::Unmanage)
                }
                _ => unreachable!(),
            };
            if selectors.is_empty() {
                bail!("provide at least one torrent");
            }
            for selector in selectors {
                let result = execute(cfg, client, state, &selector, action.clone()).await?;
                println!(
                    "{}\t{}\t{}",
                    result.action,
                    qb_manager::qb::short_hash(&result.hash),
                    result.name
                );
            }
        }
    }
    Ok(())
}

fn run_set(config_path: &Path, base: &Config, args: &[String], json: bool) -> Result<()> {
    let path = qb_manager::runtime_settings::path_for(base);
    match args {
        [command] if command == "ls" => {
            let (effective, settings) = qb_manager::runtime_settings::load_effective(base)?;
            let rows =
                qb_manager::runtime_settings::rows(config_path, base, &effective, &settings)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "revision": settings.revision,
                        "path": path,
                        "settings": rows,
                    }))?
                );
            } else {
                println!("REVISION\t{}", settings.revision);
                println!("KEY\tVALUE\tSOURCE\tTYPE\tAPPLY");
                for row in rows {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        row.key, row.value, row.source, row.value_type, row.apply
                    );
                }
            }
            Ok(())
        }
        [command, key] if command == "reset" => {
            let settings = qb_manager::runtime_settings::update(base, key, None)?;
            let (effective, _) = qb_manager::runtime_settings::load_effective(base)?;
            println!(
                "reset {}={} revision={} (daemon applies at the next safe boundary)",
                key,
                effective.runtime_setting_value(key).unwrap_or_default(),
                settings.revision
            );
            Ok(())
        }
        [key, value] => {
            let settings = qb_manager::runtime_settings::update(base, key, Some(value))?;
            let (effective, _) = qb_manager::runtime_settings::load_effective(base)?;
            println!(
                "set {}={} revision={} (daemon applies at the next safe boundary)",
                key,
                effective.runtime_setting_value(key).unwrap_or_default(),
                settings.revision
            );
            if key == "skip_small_files.enabled" && value == "false" {
                eprintln!(
                    "warning: files previously assigned priority 0 are not automatically restored"
                );
            }
            Ok(())
        }
        _ => {
            bail!("usage: qb set ls [--json] | qb set <property> <value> | qb set reset <property>")
        }
    }
}

/// Exit: 0 = all ok/skip, 2 = some failures, 1 = hard error (via Result)
fn run_faststart(cfg: &Config, path: &Path, dry_run: bool) -> Result<i32> {
    if !path.exists() {
        bail!("path does not exist: {}", path.display());
    }
    let dry = dry_run || cfg.is_observe();
    if dry {
        info!(path = %path.display(), "faststart dry_run");
    }
    let summary = faststart_tree(cfg, path, dry)?;
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    for r in &summary.results {
        let tag = match r.action {
            FaststartAction::Skipped => "skip",
            FaststartAction::Remuxed => {
                if dry {
                    "would"
                } else {
                    "ok"
                }
            }
            FaststartAction::Failed => "fail",
        };
        let _ = writeln!(out, "{tag}\t{}\t{}", r.path.display(), r.detail);
        let _ = out.flush();
    }
    let _ = writeln!(out, "{}", format_faststart_summary(&summary));
    let _ = out.flush();
    Ok(summary.exit_code())
}

async fn run_check_target(
    cfg: &Config,
    target: &str,
    only: Option<CheckKind>,
    notify: bool,
) -> Result<i32> {
    let path = PathBuf::from(target);
    if path.exists() {
        if matches!(only, Some(CheckKind::Duplicate)) {
            bail!("an existing path cannot be checked as a duplicate; pass a name/code instead");
        }
        return run_check_format(cfg, None, Some(path), None, notify).await;
    }

    let mut client = QbClient::new(cfg)?;
    let torrents = client.list_torrents().await?;
    let mut matching = torrents
        .iter()
        .filter(|t| t.hash.eq_ignore_ascii_case(target) || t.hash.starts_with(target));
    let first = matching.next();
    let hash = match (first, matching.next()) {
        (Some(t), None) => Some(t.hash.clone()),
        _ => None,
    };
    if let Some(hash) = hash {
        return match only {
            Some(CheckKind::Format) => run_check_format(cfg, Some(hash), None, None, notify).await,
            Some(CheckKind::Duplicate) => run_check_dup(cfg, Some(hash), None, notify).await,
            None => {
                let format = run_check_format(cfg, Some(hash.clone()), None, None, notify).await?;
                let duplicate = run_check_dup(cfg, Some(hash), None, notify).await?;
                Ok(combine_check_codes(format, duplicate))
            }
        };
    }
    if matches!(only, Some(CheckKind::Format)) {
        bail!("format check target is neither an existing path nor a unique torrent hash");
    }
    run_check_dup(cfg, None, Some(target.to_string()), notify).await
}

fn combine_check_codes(a: i32, b: i32) -> i32 {
    if a == 1 || b == 1 {
        1
    } else if a == 2 || b == 2 {
        2
    } else if a == 3 && b == 3 {
        3
    } else {
        0
    }
}

fn run_init(output: &Path, catalog_output: Option<&Path>, language: UiLanguage) -> Result<()> {
    use std::io::Write;

    let catalog_path = catalog_output.map(Path::to_path_buf).unwrap_or_else(|| {
        if output.starts_with("/etc/qb-manager") {
            PathBuf::from("/var/lib/qb-manager/libraries.yaml")
        } else {
            output
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("libraries.yaml")
        }
    });
    let catalog_path = if catalog_path.is_absolute() {
        catalog_path
    } else {
        std::env::current_dir()
            .context("resolve current directory for catalog path")?
            .join(catalog_path)
    };
    if output.exists() {
        bail!("{} already exists; refusing to overwrite", output.display());
    }
    if catalog_path.exists() {
        bail!(
            "{} already exists; refusing to overwrite",
            catalog_path.display()
        );
    }
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create configuration directory {}", parent.display()))?;
    let catalog =
        LibraryCatalog::legacy_local("local-main", "Local media library", "/srv/media/library");
    let store = CatalogStore::new(&catalog_path);
    store.create(&catalog, Path::new("/srv/qbittorrent/downloads"))?;

    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(output) {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_file(&catalog_path);
            let _ = std::fs::remove_file(store.lock_path());
            return Err(error)
                .with_context(|| format!("create {} (refusing to overwrite)", output.display()));
        }
    };
    let mut template = include_str!("../config.example.yaml").to_string();
    template = template.replace(
        "/var/lib/qb-manager/libraries.yaml",
        &catalog_path.display().to_string(),
    );
    if matches!(language, UiLanguage::ZhCn) {
        template = template.replace(
            "language: \"en\" # en | zh-CN",
            "language: \"zh-CN\" # en | zh-CN",
        );
    }
    file.write_all(template.as_bytes())?;
    file.sync_all()?;
    println!("created {}", output.display());
    println!("created {}", catalog_path.display());
    println!(
        "next: edit paths and credentials, then run `qb-manager --config {} doctor`",
        output.display()
    );
    println!("safety: observe mode is enabled; no destructive action can run");
    Ok(())
}

/// Build a plan without creating state, importing hooks, probing media, sending Telegram, or
/// calling a mutating qBittorrent endpoint.
async fn run_once_dry(cfg: &Config) -> Result<()> {
    let mut client = QbClient::new(cfg)?;
    let version = client.version().await?;
    let torrents = client.list_torrents().await?;
    let catalog = load_library_catalog_read_only(cfg)?;
    let read_only_state = if cfg.runtime.state_db.is_file() {
        Some(qb_manager::state::StateStore::open_read_only(
            &cfg.runtime.state_db,
        )?)
    } else {
        None
    };
    let mut managed = 0usize;
    let mut archive = 0usize;
    let mut dead = 0usize;
    let mut codec = 0usize;
    let mut duplicate = 0usize;
    let mut small_files = 0usize;

    println!("mode\tread_only");
    println!("qbittorrent\t{}", cli_field(&version));
    for torrent in &torrents {
        if !cfg.tags_are_managed(&torrent.tags) {
            continue;
        }
        managed += 1;
        let short_hash = qb_manager::qb::short_hash(&torrent.hash);
        let name = cli_field(&torrent.name);
        let host = cfg.map_to_host(Path::new(&torrent.content_path));
        if cfg.archive.enabled && is_eligible(torrent, &cfg.paths.download_dir, &host) {
            archive += 1;
            let (library_id, route) = if let Some(assignment) = read_only_state
                .as_ref()
                .map(|state| {
                    state.torrent_library_assignment_at_epoch(
                        &torrent.hash,
                        catalog.assignment_epoch,
                    )
                })
                .transpose()?
                .flatten()
            {
                (assignment.library_id, "assignment")
            } else {
                (catalog.active_library.clone(), "global")
            };
            println!(
                "plan\tarchive\t{short_hash}\tlibrary={}\troute={}\t{name}",
                cli_field(&library_id),
                route
            );
            continue;
        }
        if let Some(signal) = classify_dead_signal(torrent, &cfg.dead_torrent) {
            dead += 1;
            println!(
                "plan\tobserve_dead:{}\t{short_hash}\t{name}",
                signal.reason.as_str()
            );
        }
        if cfg.codec_check.enabled
            && cfg.codec_check.scan_completed_in_daemon
            && torrent.progress >= 1.0
            && !torrent.content_path.is_empty()
        {
            codec += 1;
            println!("plan\tcheck_codec\t{short_hash}\t{name}");
        }
        if cfg.dup_check.enabled && cfg.dup_check.scan_new_in_daemon {
            duplicate += 1;
            println!("plan\tcheck_duplicate\t{short_hash}\t{name}");
        }
        if cfg.skip_small_files.enabled && torrent.progress < 1.0 {
            small_files += 1;
            println!("plan\tinspect_small_files\t{short_hash}\t{name}");
        }
    }
    println!(
        "summary\ttorrents={} managed={} archive={} dead_signals={} codec={} duplicate={} small_files={}",
        torrents.len(), managed, archive, dead, codec, duplicate, small_files
    );
    println!("side_effects\tnone");
    Ok(())
}

async fn run_once(cfg: &Config) -> Result<()> {
    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let state = Arc::new(qb_manager::state::StateStore::open(&cfg.runtime.state_db)?);
    let (interrupted, expired) = state.recover_actions()?;
    if interrupted > 0 || expired > 0 {
        warn!(interrupted, expired, "recovered Telegram action state");
    }
    let pruned = state.prune_history()?;
    if pruned > 0 {
        info!(pruned, "pruned old durable history");
    }
    if cfg.actions_enabled() {
        qb_manager::archive::reconcile_pending_async(cfg, &cfg.runtime.state_db).await?;
    }

    let qb_http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .context("build qBittorrent http client")?;
    let telegram_http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .context("build Telegram http client")?;
    let mut client = QbClient::with_client(cfg, qb_http)?;
    let mut snapshot = qb_manager::snapshot::TorrentSnapshot::initialize(&mut client).await?;
    let notifier = Notifier::with_client_and_state(cfg, telegram_http, state.clone());
    let mut codec_state = CodecState::load(&cfg.codec_check.state_file);
    let mut dup_state = DupState::load(&cfg.dup_check.state_file);
    let skip_state_path = cfg.runtime.job_dir.join("skip-small-state.json");
    let mut skip_state = SkipSmallState::load(&skip_state_path);
    let mut library_cache = LibraryIndexCache::default();
    let mut secs_since_dup_scan = cfg.dup_check.new_torrent_scan_secs;
    let disk_io = Arc::new(tokio::sync::Semaphore::new(cfg.runtime.disk_io_concurrency));
    let automation_state_path = cfg.runtime.job_dir.join("torrent-automation-state.json");
    let mut automation_state =
        match qb_manager::automation::TorrentAutomationState::load(&automation_state_path) {
            Ok(state) => state,
            Err(error) => {
                warn!(
                    error = %format!("{error:#}"),
                    "automation state is invalid; creating a fail-closed baseline"
                );
                let state = qb_manager::automation::TorrentAutomationState::fail_closed_baseline(
                    &snapshot.to_vec(),
                );
                state.save(&automation_state_path)?;
                state
            }
        };
    if cfg.safety.auto_tag_new_torrents
        && automation_state.prepare_enabled_baseline(&snapshot.to_vec(), &automation_state_path)?
    {
        info!("automatic tagging startup baseline created");
    }

    poll_once(
        cfg,
        &mut client,
        &notifier,
        &mut codec_state,
        &mut dup_state,
        &mut skip_state,
        &mut secs_since_dup_scan,
        &mut snapshot,
        &mut automation_state,
        &automation_state_path,
        &state,
        &disk_io,
        None,
        &mut library_cache,
        None,
        true,
    )
    .await?;
    notifier.flush_outbox().await;
    println!("completed one reconciliation pass");
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TorrentLifecycle {
    Downloading,
    Seeding,
    ArchiveReady,
}

fn torrent_lifecycle(progress: f64, amount_left: i64, state: &str) -> TorrentLifecycle {
    if progress < 1.0 || amount_left > 0 {
        TorrentLifecycle::Downloading
    } else if is_archive_state(state) {
        TorrentLifecycle::ArchiveReady
    } else {
        TorrentLifecycle::Seeding
    }
}

async fn run_status(cfg: &Config, json: bool) -> Result<()> {
    let mut client = QbClient::new(cfg)?;
    let version = client.version().await?;
    let torrents = client.list_torrents().await?;
    let managed = torrents
        .iter()
        .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        .count();
    let download_speed: i64 = torrents.iter().map(|torrent| torrent.dlspeed.max(0)).sum();
    let upload_speed: i64 = torrents.iter().map(|torrent| torrent.upspeed.max(0)).sum();
    let completed = torrents
        .iter()
        .filter(|torrent| is_download_complete(torrent))
        .count();
    let force_started = torrents
        .iter()
        .filter(|torrent| torrent.force_start)
        .count();
    let errors = torrents
        .iter()
        .filter(|torrent| torrent.state.contains("error") || torrent.state.contains("missing"))
        .count();
    let (downloading, seeding, archive_ready) = torrents.iter().fold(
        (0_usize, 0_usize, 0_usize),
        |(downloading, seeding, archive_ready), torrent| match torrent_lifecycle(
            torrent.progress,
            torrent.amount_left,
            &torrent.state,
        ) {
            TorrentLifecycle::Downloading => (downloading + 1, seeding, archive_ready),
            TorrentLifecycle::Seeding => (downloading, seeding + 1, archive_ready),
            TorrentLifecycle::ArchiveReady => (downloading, seeding, archive_ready + 1),
        },
    );
    let state_initialized = cfg.runtime.state_db.is_file();
    let state = if state_initialized {
        Some(qb_manager::state::StateStore::open_read_only(
            &cfg.runtime.state_db,
        )?)
    } else {
        None
    };
    let (hooks, archives, notifications) = if let Some(state) = &state {
        state.counts()?
    } else {
        (0, 0, 0)
    };
    let archive_phases = state
        .as_ref()
        .map(|state| state.archive_phase_counts())
        .transpose()?
        .unwrap_or_default();
    let executing_actions = state
        .as_ref()
        .map(|state| state.executing_action_count())
        .transpose()?
        .unwrap_or_default();
    let legacy_needs_attention =
        qb_manager::jobs::count_legacy_archive_journals(&cfg.runtime.job_dir)?;
    let quiescent =
        hooks == 0 && archives == 0 && executing_actions == 0 && legacy_needs_attention == 0;
    let catalog = load_library_catalog(cfg)?;
    let statuses = state
        .as_ref()
        .map(|state| state.list_library_snapshot_statuses())
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .map(|status| (status.library_id.clone(), status))
        .collect::<std::collections::HashMap<_, _>>();
    let assignment_count = state
        .as_ref()
        .and_then(|state| {
            state
                .list_torrent_library_assignments_at_epoch(catalog.assignment_epoch)
                .ok()
        })
        .map_or(0, |assignments| assignments.len());
    let library_rows = catalog
        .libraries
        .iter()
        .map(|library| {
            let status = statuses.get(&library.id);
            let total_bytes = fs2::total_space(library.root()).ok();
            let available_bytes = fs2::available_space(library.root()).ok();
            let used_bytes = total_bytes.zip(available_bytes).map(|(total, available)| total.saturating_sub(available));
            serde_json::json!({
                "id": library.id,
                "name": library.name,
                "kind": library_kind_name(library.kind()),
                "path": library.root(),
                "active": library.id == catalog.active_library,
                "enabled": library.enabled,
                "archive_enabled": library.archive_enabled,
                "health": status.map_or("unknown", |status| status.health_state.as_str()),
                "health_message": status.and_then(|status| status.health_message.as_deref()),
                "index": status.map_or("never", |status| status.index_state.as_str()),
                "indexed_at": status.and_then(|status| status.indexed_at),
                "entries": status.map_or(0, |status| status.entry_count),
                "capacity": {
                    "total_bytes": total_bytes,
                    "used_bytes": used_bytes,
                    "available_bytes": available_bytes,
                    "used_percent": total_bytes.zip(used_bytes).and_then(|(total, used)| (total > 0).then_some(used as f64 * 100.0 / total as f64))
                }
            })
        })
        .collect::<Vec<_>>();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "instance": cfg.instance.name,
                "mode": if cfg.is_observe() { "observe" } else { "active" },
                "qbittorrent": { "version": version, "connected": true },
                "torrents": {
                    "total": torrents.len(),
                    "managed": managed,
                    "downloading": downloading,
                    "seeding": seeding,
                    "archive_ready": archive_ready
                    ,"completed": completed,
                    "errors": errors,
                    "force_started": force_started,
                    "download_speed_bytes_sec": download_speed,
                    "upload_speed_bytes_sec": upload_speed
                },
                "jobs": {
                    "hooks": hooks,
                    "archives": archives,
                    "notifications": notifications,
                    "archive_phases": archive_phases,
                    "executing_actions": executing_actions,
                    "legacy_needs_attention": legacy_needs_attention
                },
                "quiescent": quiescent,
                "libraries": {
                    "active": catalog.active_library,
                    "revision": catalog.revision,
                    "assignment_epoch": catalog.assignment_epoch,
                    "per_torrent_assignments": assignment_count,
                    "items": library_rows
                },
                "state": {
                    "initialized": state_initialized,
                    "path": cfg.runtime.state_db
                }
            }))?
        );
    } else {
        status_heading("QB-MANAGER");
        println!("  Instance       {}", cfg.instance.name);
        println!(
            "  Mode           {}",
            if cfg.is_observe() {
                "OBSERVE"
            } else {
                "ACTIVE"
            }
        );
        println!(
            "  Automation     tag-new={}  clear-force={}",
            cfg.safety.auto_tag_new_torrents, cfg.safety.clear_force_start_on_download_complete
        );
        println!();
        status_heading("QBITTORRENT");
        println!("  Version        {version}");
        println!("  Tasks          {managed} managed / {} total  ·  {completed} complete  ·  {errors} error", torrents.len());
        println!("  Lifecycle      {downloading} downloading  ·  {seeding} seeding  ·  {archive_ready} archive ready");
        println!(
            "  Transfer       ↓ {}/s  ·  ↑ {}/s",
            human_bytes(download_speed.max(0) as u64),
            human_bytes(upload_speed.max(0) as u64)
        );
        println!("  Force Start    {force_started}");
        println!();
        status_heading("JOBS");
        println!("  Hooks          {hooks}");
        println!("  Archives       {archives}");
        println!("  Phases         {archive_phases:?}");
        println!("  Executing      {executing_actions}");
        println!("  Legacy review  {legacy_needs_attention}");
        println!("  Notifications  {notifications}");
        println!("  Quiescent      {quiescent}");
        println!();
        status_heading("LIBRARIES");
        println!(
            "  Route          {}  ·  revision {}  ·  {} assignment(s)",
            catalog.active_library, catalog.revision, assignment_count
        );
        for library in &library_rows {
            let active = if library["active"].as_bool() == Some(true) {
                " · ACTIVE"
            } else {
                ""
            };
            println!(
                "\n  ● {}  [{}{}]",
                library["id"].as_str().unwrap_or("?"),
                library["kind"].as_str().unwrap_or("?").to_ascii_uppercase(),
                active
            );
            println!(
                "    Path         {}",
                library["path"].as_str().unwrap_or("")
            );
            println!(
                "    State        health={}  index={}  entries={}",
                library["health"].as_str().unwrap_or("unknown"),
                library["index"].as_str().unwrap_or("never"),
                library["entries"].as_u64().unwrap_or(0)
            );
            if let (Some(total), Some(used), Some(available)) = (
                library
                    .pointer("/capacity/total_bytes")
                    .and_then(|v| v.as_u64()),
                library
                    .pointer("/capacity/used_bytes")
                    .and_then(|v| v.as_u64()),
                library
                    .pointer("/capacity/available_bytes")
                    .and_then(|v| v.as_u64()),
            ) {
                let percent = if total > 0 {
                    used as f64 * 100.0 / total as f64
                } else {
                    0.0
                };
                println!(
                    "    Capacity     {} used / {} total  ({percent:.1}%)  ·  {} free",
                    human_bytes(used),
                    human_bytes(total),
                    human_bytes(available)
                );
            } else {
                println!("    Capacity     unavailable");
            }
        }
        println!();
        status_heading("DATABASE");
        println!(
            "  State          {}",
            if state_initialized {
                "READY"
            } else {
                "NOT INITIALIZED"
            }
        );
        println!("  Path           {}", cfg.runtime.state_db.display());
    }
    Ok(())
}

fn status_heading(title: &str) {
    println!(
        "{title} {}",
        "─".repeat(58_usize.saturating_sub(title.len()))
    );
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DoctorLevel {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
struct DoctorCheck {
    level: DoctorLevel,
    name: String,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

fn doctor_check(
    checks: &mut Vec<DoctorCheck>,
    level: DoctorLevel,
    name: impl Into<String>,
    detail: impl Into<String>,
    fix: Option<impl Into<String>>,
) {
    checks.push(DoctorCheck {
        level,
        name: name.into(),
        detail: detail.into(),
        fix: fix.map(Into::into),
    });
}

async fn check_binary(bin: &str) -> Result<()> {
    let mut command = tokio::process::Command::new(bin);
    qb_manager::command::harden_tokio_environment(&mut command);
    command.arg("-version").kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .with_context(|| format!("{bin} timed out after 10s"))??;
    if !output.status.success() {
        bail!("exit {}", output.status);
    }
    Ok(())
}

async fn run_doctor(cfg: &Config, json: bool) -> Result<()> {
    let mut checks = Vec::new();
    let mut client = QbClient::new(cfg)?;
    match client.version().await {
        Ok(version) => doctor_check(
            &mut checks,
            DoctorLevel::Pass,
            "qbittorrent",
            format!("connected to {version}"),
            None::<String>,
        ),
        Err(error) => {
            doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                "qbittorrent",
                format!("{error:#}"),
                Some("check qbittorrent.endpoint, credentials, and container networking"),
            );
        }
    }
    if cfg.safety.clear_force_start_on_download_complete {
        match client.share_limit_action_is_stop().await {
            Ok(true) => doctor_check(
                &mut checks,
                DoctorLevel::Pass,
                "qb_share_limit_action",
                "Stop (safe for archive handoff)",
                None::<String>,
            ),
            Ok(false) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                "qb_share_limit_action",
                "not Stop; qBittorrent may remove torrents or payloads at the share limit",
                Some("set qBittorrent share ratio limiting action to Stop"),
            ),
            Err(error) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                "qb_share_limit_action",
                format!("{error:#}"),
                Some("verify qBittorrent preferences API access"),
            ),
        }
    }
    if cfg.paths.download_dir.is_dir() {
        doctor_check(
            &mut checks,
            DoctorLevel::Pass,
            "download_dir",
            cfg.paths.download_dir.display().to_string(),
            None::<String>,
        );
    } else {
        doctor_check(
            &mut checks,
            DoctorLevel::Fail,
            "download_dir",
            format!("{} is not a directory", cfg.paths.download_dir.display()),
            Some(format!(
                "create {} and grant the service user access",
                cfg.paths.download_dir.display()
            )),
        );
    }
    match load_library_catalog(cfg) {
        Ok(catalog) => {
            let index_statuses = if cfg.runtime.state_db.is_file() {
                qb_manager::state::StateStore::open_read_only(&cfg.runtime.state_db)
                    .and_then(|state| state.list_library_snapshot_statuses())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|status| (status.library_id.clone(), status))
                    .collect::<std::collections::HashMap<_, _>>()
            } else {
                std::collections::HashMap::new()
            };
            doctor_check(
                &mut checks,
                DoctorLevel::Pass,
                "library_catalog",
                format!(
                    "{} libraries; active={} revision={}",
                    catalog.libraries.len(),
                    catalog.active_library,
                    catalog.revision
                ),
                None::<String>,
            );
            for library in &catalog.libraries {
                let check_name = format!("library.{}", library.id);
                if !library.enabled {
                    doctor_check(
                        &mut checks,
                        DoctorLevel::Pass,
                        check_name,
                        "disabled; live health and index checks skipped",
                        None::<String>,
                    );
                    continue;
                }
                match check_one_library(library, false) {
                    Ok(detail) => doctor_check(
                        &mut checks,
                        DoctorLevel::Pass,
                        check_name.clone(),
                        detail,
                        None::<String>,
                    ),
                    Err(error) => {
                        let required = cfg.archive.enabled
                            && library.id == catalog.active_library
                            && library.archive_enabled;
                        doctor_check(
                            &mut checks,
                            if required {
                                DoctorLevel::Fail
                            } else {
                                DoctorLevel::Warn
                            },
                            check_name.clone(),
                            format!("{error:#}"),
                            Some(if library.kind() == LibraryKind::RcloneMount {
                                "restore the fuse.rclone mount and verify the remote/config"
                            } else {
                                "create the directory and grant the service user access"
                            }),
                        );
                    }
                }
                let index_name = format!("library_index.{}", library.id);
                if let Some(status) = index_statuses.get(&library.id) {
                    let expired = status.indexed_at.is_none_or(|indexed_at| {
                        now_unix().saturating_sub(indexed_at)
                            >= i64::try_from(library.index_interval_secs).unwrap_or(i64::MAX)
                    });
                    let fresh = status.index_state == "fresh" && !expired;
                    doctor_check(
                        &mut checks,
                        if fresh {
                            DoctorLevel::Pass
                        } else {
                            DoctorLevel::Warn
                        },
                        index_name,
                        format!(
                            "state={} entries={} indexed_at={}",
                            if expired {
                                "stale"
                            } else {
                                &status.index_state
                            },
                            status.entry_count,
                            status
                                .indexed_at
                                .map(|value| value.to_string())
                                .unwrap_or_else(|| "never".to_string())
                        ),
                        (!fresh).then_some("run `qb lib refresh` and inspect library health"),
                    );
                } else {
                    doctor_check(
                        &mut checks,
                        DoctorLevel::Warn,
                        index_name,
                        "index has never been built",
                        Some("run `qb lib refresh`"),
                    );
                }
            }
            if cfg.uses_library_catalog() && !cfg.libraries.catalog_file.is_file() {
                doctor_check(
                    &mut checks,
                    DoctorLevel::Fail,
                    "library_catalog_file",
                    format!("{} is not a file", cfg.libraries.catalog_file.display()),
                    Some("run `qb lib migrate` or install libraries.example.yaml"),
                );
            }
        }
        Err(error) => doctor_check(
            &mut checks,
            DoctorLevel::Fail,
            "library_catalog",
            format!("{error:#}"),
            Some("fix the catalog or run `qb lib migrate --dry-run`"),
        ),
    }
    let state_parent = cfg
        .runtime
        .state_db
        .parent()
        .unwrap_or_else(|| Path::new("."));
    doctor_check(
        &mut checks,
        if state_parent.is_dir() {
            DoctorLevel::Pass
        } else {
            DoctorLevel::Fail
        },
        "state_dir",
        state_parent.display().to_string(),
        (!state_parent.is_dir())
            .then(|| format!("create {} for durable state", state_parent.display())),
    );

    for (enabled, name, bin) in [
        (
            cfg.codec_check.enabled,
            "ffprobe",
            cfg.codec_check.ffprobe_path.as_str(),
        ),
        (
            cfg.faststart.enabled,
            "ffmpeg",
            cfg.faststart.ffmpeg_path.as_str(),
        ),
    ] {
        if !enabled {
            continue;
        }
        match check_binary(bin).await {
            Ok(()) => doctor_check(&mut checks, DoctorLevel::Pass, name, bin, None::<String>),
            Err(error) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                name,
                format!("{error:#}"),
                Some(format!("install {name} or update its configured path")),
            ),
        }
    }

    doctor_check(
        &mut checks,
        if cfg.is_observe() {
            DoctorLevel::Warn
        } else {
            DoctorLevel::Pass
        },
        "safety_mode",
        if cfg.is_observe() {
            "observe mode: mutations are disabled"
        } else {
            "active mode with required tag scope"
        },
        cfg.is_observe()
            .then_some("after dry-run review, set safety.mode to active when ready"),
    );
    if !cfg.qbittorrent.api_key.is_empty()
        && cfg.qbittorrent.auth.api_key_file.as_os_str().is_empty()
    {
        doctor_check(
            &mut checks,
            DoctorLevel::Warn,
            "qb_credentials",
            "an inline API key is configured",
            Some("move it to qbittorrent.auth.api_key_file with mode 0600"),
        );
    }
    for (name, path) in [
        ("qb_api_key_file", &cfg.qbittorrent.auth.api_key_file),
        ("telegram_token_file", &cfg.notify.telegram.bot_token_file),
    ] {
        if path.as_os_str().is_empty() {
            continue;
        }
        match secret_permissions(path) {
            Ok(true) => doctor_check(
                &mut checks,
                DoctorLevel::Pass,
                name,
                format!("{} has private permissions", path.display()),
                None::<String>,
            ),
            Ok(false) => doctor_check(
                &mut checks,
                DoctorLevel::Warn,
                name,
                format!("{} is readable by group or others", path.display()),
                Some(format!("chmod 600 {}", path.display())),
            ),
            Err(error) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                name,
                format!("{error:#}"),
                Some("create the credential file and grant only the service user access"),
            ),
        }
    }

    if let Ok(torrents) = client.list_torrents().await {
        let managed = torrents
            .iter()
            .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
            .count();
        doctor_check(
            &mut checks,
            if managed == 0 {
                DoctorLevel::Warn
            } else {
                DoctorLevel::Pass
            },
            "managed_scope",
            format!(
                "{managed}/{} torrents have all required tags",
                torrents.len()
            ),
            (managed == 0).then_some("tag intended torrents with every safety.required_tags value"),
        );
    }

    let failed = checks.iter().any(|check| check.level == DoctorLevel::Fail);
    let warnings = checks
        .iter()
        .filter(|check| check.level == DoctorLevel::Warn)
        .count();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": !failed,
                "warnings": warnings,
                "checks": checks
            }))?
        );
    } else {
        for check in &checks {
            let level = match check.level {
                DoctorLevel::Pass => "PASS",
                DoctorLevel::Warn => "WARN",
                DoctorLevel::Fail => "FAIL",
            };
            println!("{level}\t{}\t{}", check.name, check.detail);
            if let Some(fix) = &check.fix {
                println!("FIX\t{}\t{fix}", check.name);
            }
        }
    }
    if failed {
        bail!("doctor found one or more problems")
    }
    Ok(())
}

#[cfg(unix)]
fn secret_permissions(path: &Path) -> Result<bool> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("read credential metadata {}", path.display()))?;
    let mode = metadata.permissions().mode() & 0o777;
    // SAFETY: geteuid/getegid have no preconditions and do not mutate process state.
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    Ok(!metadata.file_type().is_symlink()
        && metadata.is_file()
        && ((metadata.uid() == uid && mode == 0o600)
            || (metadata.uid() == 0 && metadata.gid() == gid && mode == 0o640)))
}

#[cfg(not(unix))]
fn secret_permissions(path: &Path) -> Result<bool> {
    Ok(std::fs::metadata(path)?.is_file())
}

fn run_jobs(cfg: &Config, command: JobsCommand) -> Result<()> {
    if !cfg.runtime.state_db.is_file() {
        bail!(
            "state database does not exist: {}",
            cfg.runtime.state_db.display()
        );
    }
    if !matches!(&command, JobsCommand::List { .. }) {
        cfg.require_mutation("CLI durable job mutation")?;
    }
    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    match command {
        JobsCommand::List { json } => {
            let hooks = state.unresolved_hook_events(1_000)?;
            let archives = state.pending_archive_jobs()?;
            let notifications = state.unresolved_notifications(1_000)?;
            let legacy_needs_attention =
                qb_manager::jobs::count_legacy_archive_journals(&cfg.runtime.job_dir)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "hooks": hooks,
                        "archives": archives,
                        "notifications": notifications,
                        "legacy_needs_attention": legacy_needs_attention
                    }))?
                );
            } else if hooks.is_empty()
                && archives.is_empty()
                && notifications.is_empty()
                && legacy_needs_attention == 0
            {
                println!("no pending jobs");
            } else {
                if legacy_needs_attention > 0 {
                    println!(
                        "legacy_archive\tneeds_attention\tcount={legacy_needs_attention}\t{}",
                        cfg.runtime.job_dir.display()
                    );
                }
                for event in hooks {
                    println!(
                        "hook\t{}\t{}\t{}\tattempts={}\t{}",
                        event.id,
                        event.state,
                        event.hash,
                        event.attempts,
                        event.last_error.as_deref().unwrap_or("")
                    );
                }
                for job in archives {
                    println!(
                        "archive\t{}\t{}\t{}\t{}",
                        job.hash,
                        job.state,
                        job.destination,
                        job.last_error.as_deref().unwrap_or("")
                    );
                }
                for item in notifications {
                    println!(
                        "notification\t{}\t{}\t{}\tattempts={}\t{}",
                        item.id,
                        item.state,
                        item.kind,
                        item.attempts,
                        item.last_error.as_deref().unwrap_or("")
                    );
                }
            }
        }
        JobsCommand::Retry { id } => {
            if state.requeue_hook_event(&id)? {
                println!("requeued hook event {id}");
            } else if state.requeue_notification(&id)? {
                println!("requeued Telegram notification {id}");
            } else {
                bail!("unresolved hook or notification not found: {id}");
            }
        }
        JobsCommand::Cancel { hash } => {
            let Some(job) = state.archive_job(&hash)? else {
                bail!("archive job not found: {hash}");
            };
            if !state.cancel_archive_job(&hash)? {
                bail!(
                    "archive job {hash} in state {} cannot be cancelled safely",
                    job.state
                );
            }
            println!("cancelled automatic recovery for {hash}");
            println!("source\t{}", job.source);
            println!("staging\t{}", job.staging);
            println!("destination\t{}", job.destination);
            println!("no qBittorrent or filesystem data was changed");
        }
    }
    Ok(())
}

async fn run_lib(config_path: &Path, cfg: &Config, command: LibCommand) -> Result<()> {
    if matches!(&command, LibCommand::Migrate { .. }) {
        let LibCommand::Migrate { dry_run } = command else {
            unreachable!();
        };
        return migrate_library_config(config_path, cfg, dry_run);
    }
    if !cfg.uses_library_catalog() {
        bail!(
            "media-library changes require config_version 2; run `qb lib migrate --dry-run` first"
        );
    }

    let store = CatalogStore::new(&cfg.libraries.catalog_file);
    match command {
        LibCommand::List { json } => {
            let catalog = store.load(&cfg.paths.download_dir)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&catalog)?);
            } else {
                println!(
                    "active\t{}\trevision={}\tassignment_epoch={}",
                    catalog.active_library, catalog.revision, catalog.assignment_epoch
                );
                for library in &catalog.libraries {
                    println!(
                        "{}\t{}\t{}\t{}\tenabled={}\tarchive={}\t{}",
                        if library.id == catalog.active_library {
                            "*"
                        } else {
                            "-"
                        },
                        library.id,
                        library_kind_name(library.kind()),
                        library.name,
                        library.enabled,
                        library.archive_enabled,
                        library.root().display()
                    );
                }
            }
        }
        LibCommand::Show { id, json } => {
            let catalog = store.load(&cfg.paths.download_dir)?;
            let library = catalog
                .find(&id)
                .with_context(|| format!("library not found: {id}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(library)?);
            } else {
                println!("id\t{}", library.id);
                println!("name\t{}", library.name);
                println!("kind\t{}", library_kind_name(library.kind()));
                println!("path\t{}", library.root().display());
                println!("enabled\t{}", library.enabled);
                println!("archive_enabled\t{}", library.archive_enabled);
                println!("active\t{}", library.id == catalog.active_library);
                println!("index_interval_secs\t{}", library.index_interval_secs);
                if let LibraryBackend::RcloneMount {
                    remote_root,
                    rclone_config,
                    rclone_binary,
                    transfers,
                    checkers,
                    multi_thread_streams,
                    ..
                } = &library.backend
                {
                    println!("remote\t{remote_root}");
                    println!("rclone_config\t{}", rclone_config.display());
                    println!("rclone_binary\t{}", rclone_binary.display());
                    println!("transfers\t{transfers}");
                    println!("checkers\t{checkers}");
                    println!("multi_thread_streams\t{multi_thread_streams}");
                }
            }
        }
        LibCommand::Add { command } => {
            let (library, use_now) = match command {
                LibAddCommand::Local {
                    id,
                    path,
                    name,
                    use_now,
                } => (
                    Library {
                        name: name.unwrap_or_else(|| id.clone()),
                        id,
                        enabled: true,
                        archive_enabled: true,
                        index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                        backend: LibraryBackend::Local { root: path },
                    },
                    use_now,
                ),
                LibAddCommand::Rclone {
                    id,
                    mount,
                    remote,
                    rclone_config,
                    binary,
                    name,
                    use_now,
                } => (
                    Library {
                        name: name.unwrap_or_else(|| id.clone()),
                        id,
                        enabled: true,
                        archive_enabled: true,
                        index_interval_secs: DEFAULT_RCLONE_INDEX_INTERVAL_SECS,
                        backend: LibraryBackend::RcloneMount {
                            mount_path: mount,
                            remote_root: remote,
                            rclone_config,
                            rclone_binary: binary,
                            transfers: DEFAULT_RCLONE_TRANSFERS,
                            checkers: DEFAULT_RCLONE_CHECKERS,
                            multi_thread_streams: DEFAULT_RCLONE_MULTI_THREAD_STREAMS,
                        },
                    },
                    use_now,
                ),
            };
            let id = library.id.clone();
            let catalog = if store.path().exists() {
                let update_id = id.clone();
                store.update(&cfg.paths.download_dir, move |catalog| {
                    if catalog.find(&update_id).is_some() {
                        bail!("library already exists: {update_id}");
                    }
                    catalog.libraries.push(library);
                    if use_now {
                        catalog.active_library = update_id.clone();
                    }
                    Ok(())
                })?
            } else {
                let catalog = LibraryCatalog {
                    catalog_version: CATALOG_VERSION,
                    revision: 1,
                    assignment_epoch: 0,
                    active_library: id.clone(),
                    libraries: vec![library],
                };
                store.create(&catalog, &cfg.paths.download_dir)?
            };
            println!("added library {id}");
            println!("active\t{}", catalog.active_library);
            println!("revision\t{}", catalog.revision);
        }
        LibCommand::Edit {
            id,
            name,
            path,
            remote,
            rclone_config,
            binary,
            transfers,
            checkers,
            multi_thread_streams,
            index_interval_secs,
            archive_enabled,
        } => {
            let guard = if path.is_some() || remote.is_some() || rclone_config.is_some() {
                LibraryMutationGuard::NoUnfinishedJobs
            } else {
                LibraryMutationGuard::None
            };
            let catalog = guarded_library_update(cfg, &store, &id, guard, |catalog| {
                let library = catalog
                    .libraries
                    .iter_mut()
                    .find(|library| library.id == id)
                    .with_context(|| format!("library not found: {id}"))?;
                if let Some(name) = &name {
                    library.name = name.clone();
                }
                if let Some(interval) = index_interval_secs {
                    library.index_interval_secs = interval;
                }
                if let Some(value) = archive_enabled {
                    library.archive_enabled = value;
                }
                match &mut library.backend {
                    LibraryBackend::Local { root } => {
                        if remote.is_some()
                            || rclone_config.is_some()
                            || binary.is_some()
                            || transfers.is_some()
                            || checkers.is_some()
                            || multi_thread_streams.is_some()
                        {
                            bail!("rclone options apply only to rclone libraries");
                        }
                        if let Some(path) = &path {
                            *root = path.clone();
                        }
                    }
                    LibraryBackend::RcloneMount {
                        mount_path,
                        remote_root,
                        rclone_config: config,
                        rclone_binary,
                        transfers: current_transfers,
                        checkers: current_checkers,
                        multi_thread_streams: current_streams,
                    } => {
                        if let Some(path) = &path {
                            *mount_path = path.clone();
                        }
                        if let Some(remote) = &remote {
                            *remote_root = remote.clone();
                        }
                        if let Some(value) = &rclone_config {
                            *config = value.clone();
                        }
                        if let Some(value) = &binary {
                            *rclone_binary = value.clone();
                        }
                        if let Some(value) = transfers {
                            *current_transfers = value;
                        }
                        if let Some(value) = checkers {
                            *current_checkers = value;
                        }
                        if let Some(value) = multi_thread_streams {
                            *current_streams = value;
                        }
                    }
                }
                Ok(())
            })?;
            println!("updated library {id}\trevision={}", catalog.revision);
        }
        LibCommand::Enable { id } => {
            let catalog = store.update(&cfg.paths.download_dir, |catalog| {
                let library = catalog
                    .libraries
                    .iter_mut()
                    .find(|library| library.id == id)
                    .with_context(|| format!("library not found: {id}"))?;
                library.enabled = true;
                Ok(())
            })?;
            println!("enabled library {id}\trevision={}", catalog.revision);
        }
        LibCommand::Disable { id } => {
            let catalog = guarded_library_update(
                cfg,
                &store,
                &id,
                LibraryMutationGuard::Unreferenced,
                |catalog| {
                    if catalog.active_library == id {
                        bail!("active library cannot be disabled; use another library first");
                    }
                    let library = catalog
                        .libraries
                        .iter_mut()
                        .find(|library| library.id == id)
                        .with_context(|| format!("library not found: {id}"))?;
                    library.enabled = false;
                    Ok(())
                },
            )?;
            println!("disabled library {id}\trevision={}", catalog.revision);
        }
        LibCommand::Delete { id } => {
            let catalog = guarded_library_update(
                cfg,
                &store,
                &id,
                LibraryMutationGuard::Unreferenced,
                |catalog| {
                    if catalog.active_library == id {
                        bail!("active library cannot be deleted; use another library first");
                    }
                    let old_len = catalog.libraries.len();
                    catalog.libraries.retain(|library| library.id != id);
                    if catalog.libraries.len() == old_len {
                        bail!("library not found: {id}");
                    }
                    Ok(())
                },
            )?;
            if let Some(state) = open_state_if_initialized(cfg)? {
                state.remove_library_cached_state(&id)?;
            }
            println!("deleted catalog entry {id}\trevision={}", catalog.revision);
            println!("media files were not changed");
        }
        LibCommand::Use { id, all } => {
            let catalog = store.update(&cfg.paths.download_dir, |catalog| {
                let library = catalog
                    .find(&id)
                    .with_context(|| format!("library not found: {id}"))?;
                if !library.enabled || !library.archive_enabled {
                    bail!("library {id} is not enabled for archives");
                }
                catalog.active_library = id.clone();
                if all {
                    catalog.assignment_epoch = catalog
                        .assignment_epoch
                        .checked_add(1)
                        .context("assignment epoch overflow")?;
                }
                Ok(())
            })?;
            if all {
                if let Some(state) = open_state_if_initialized(cfg)? {
                    state.prune_torrent_library_assignments_before(catalog.assignment_epoch)?;
                }
            }
            println!("active library\t{id}");
            println!("revision\t{}", catalog.revision);
            println!("assignment_epoch\t{}", catalog.assignment_epoch);
            if all {
                println!("existing per-torrent assignments were invalidated");
            } else {
                println!("existing per-torrent assignments were preserved");
            }
            println!("current download and seeding paths were not moved");
        }
        LibCommand::Assign { id, torrents } => {
            assign_torrents(cfg, &store, &id, &torrents).await?;
        }
        LibCommand::Unassign { torrents } => {
            unassign_torrents(cfg, &torrents).await?;
        }
        LibCommand::Assignments { json } => list_assignments(cfg, json)?,
        LibCommand::Check {
            id,
            write_test,
            json,
        } => check_libraries(cfg, &store, id.as_deref(), write_test, json)?,
        LibCommand::Refresh { id } => refresh_library_indexes(cfg, &store, id.as_deref())?,
        LibCommand::Migrate { .. } => unreachable!("handled before catalog check"),
    }
    Ok(())
}

fn migrate_library_config(config_path: &Path, cfg: &Config, dry_run: bool) -> Result<()> {
    if cfg.config_version != 1 {
        bail!(
            "configuration is already version {}; migration expects version 1",
            cfg.config_version
        );
    }
    let catalog = LibraryCatalog::legacy_local(
        "local-main",
        "Local media library",
        cfg.paths.dest_dir.clone(),
    );
    catalog.validate(&cfg.paths.download_dir)?;
    let catalog_path = &cfg.libraries.catalog_file;

    let raw = std::fs::read_to_string(config_path)
        .with_context(|| format!("read config {}", config_path.display()))?;
    let mut value: serde_yaml::Value =
        serde_yaml::from_str(&raw).context("parse raw v1 configuration for migration")?;
    let root = value
        .as_mapping_mut()
        .context("configuration root must be a YAML mapping")?;
    root.insert(
        serde_yaml::Value::String("config_version".to_string()),
        serde_yaml::Value::Number(2_u64.into()),
    );
    let paths_key = serde_yaml::Value::String("paths".to_string());
    let paths = root
        .get_mut(&paths_key)
        .and_then(serde_yaml::Value::as_mapping_mut)
        .context("paths must be a YAML mapping")?;
    paths.remove(serde_yaml::Value::String("dest_dir".to_string()));
    let mut libraries = serde_yaml::Mapping::new();
    libraries.insert(
        serde_yaml::Value::String("catalog_file".to_string()),
        serde_yaml::Value::String(catalog_path.display().to_string()),
    );
    root.insert(
        serde_yaml::Value::String("libraries".to_string()),
        serde_yaml::Value::Mapping(libraries),
    );
    if dry_run {
        println!("config\t{}\tversion 1 -> 2", config_path.display());
        println!("catalog\t{}", catalog_path.display());
        println!("config_body\tomitted (may contain credentials)");
        println!("--- libraries.yaml");
        print!("{}", serde_yaml::to_string(&catalog)?);
        println!("side_effects\tnone");
        return Ok(());
    }

    let migrated = serde_yaml::to_string(&value).context("serialize v2 configuration")?;

    let store = CatalogStore::new(catalog_path);
    if catalog_path.exists() {
        let existing = store.load(&cfg.paths.download_dir)?;
        if existing != catalog {
            bail!(
                "library catalog {} already exists with different content",
                catalog_path.display()
            );
        }
    } else {
        store.create(&catalog, &cfg.paths.download_dir)?;
    }

    let mut backup_os = config_path.as_os_str().to_os_string();
    backup_os.push(".v1.bak");
    let backup = PathBuf::from(backup_os);
    if !backup.exists() {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&backup)
            .with_context(|| format!("create migration backup {}", backup.display()))?;
        std::io::Write::write_all(&mut file, raw.as_bytes())?;
        file.sync_all()?;
    }
    write_config_atomic(config_path, migrated.as_bytes())?;
    println!("created catalog\t{}", catalog_path.display());
    println!("backed up v1 config\t{}", backup.display());
    println!("migrated config\t{}", config_path.display());
    println!("active library\tlocal-main");
    Ok(())
}

fn write_config_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config.yaml"),
        uuid::Uuid::new_v4().simple()
    ));
    let prior = std::fs::metadata(path).ok();
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = prior
                .as_ref()
                .map(|metadata| metadata.permissions().mode() & 0o777)
                .unwrap_or(0o600);
            options.mode(mode);
        }
        let mut file = options
            .open(&temp)
            .with_context(|| format!("create temporary config {}", temp.display()))?;
        #[cfg(unix)]
        if let Some(metadata) = &prior {
            use std::os::unix::fs::MetadataExt;
            match std::os::unix::fs::chown(&temp, Some(metadata.uid()), Some(metadata.gid())) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(error) => return Err(error).context("preserve config ownership"),
            }
        }
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
            .with_context(|| format!("atomically replace config {}", path.display()))?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn open_state_if_initialized(cfg: &Config) -> Result<Option<qb_manager::state::StateStore>> {
    if cfg.runtime.state_db.is_file() {
        Ok(Some(qb_manager::state::StateStore::open(
            &cfg.runtime.state_db,
        )?))
    } else {
        Ok(None)
    }
}

fn guarded_library_update<F>(
    cfg: &Config,
    store: &CatalogStore,
    library_id: &str,
    guard: LibraryMutationGuard,
    update: F,
) -> Result<LibraryCatalog>
where
    F: FnOnce(&mut LibraryCatalog) -> Result<()>,
{
    // Opening/migrating SQLite happens before the catalog lock. All operations that hold both
    // resources then follow the same order as assignment and detach: catalog -> SQLite.
    let state = if guard == LibraryMutationGuard::None {
        None
    } else {
        open_state_if_initialized(cfg)?
    };
    store.update(&cfg.paths.download_dir, |catalog| {
        match guard {
            LibraryMutationGuard::None => {}
            LibraryMutationGuard::NoUnfinishedJobs => {
                if library_has_unfinished_jobs(state.as_ref(), library_id)? {
                    bail!(
                        "library {library_id} has unfinished archive jobs; its target cannot be changed"
                    );
                }
            }
            LibraryMutationGuard::Unreferenced => {
                ensure_library_unreferenced(catalog, state.as_ref(), library_id)?;
            }
        }
        update(catalog)
    })
}

fn library_has_unfinished_jobs(
    state: Option<&qb_manager::state::StateStore>,
    library_id: &str,
) -> Result<bool> {
    let Some(state) = state else {
        return Ok(false);
    };
    Ok(state
        .pending_archive_jobs()?
        .iter()
        .any(|job| job.library_id == library_id))
}

fn ensure_library_unreferenced(
    catalog: &LibraryCatalog,
    state: Option<&qb_manager::state::StateStore>,
    library_id: &str,
) -> Result<()> {
    let Some(state) = state else {
        return Ok(());
    };
    if state
        .pending_archive_jobs()?
        .iter()
        .any(|job| job.library_id == library_id)
    {
        bail!("library {library_id} has unfinished archive jobs");
    }
    if state
        .list_torrent_library_assignments_at_epoch(catalog.assignment_epoch)?
        .iter()
        .any(|assignment| assignment.library_id == library_id)
    {
        bail!("library {library_id} is referenced by per-torrent assignments");
    }
    Ok(())
}

fn resolve_live_torrent_selectors<'a>(
    torrents: &'a [qb_manager::qb::Torrent],
    selectors: &[String],
) -> Result<Vec<&'a qb_manager::qb::Torrent>> {
    let mut resolved = Vec::with_capacity(selectors.len());
    let mut seen = std::collections::HashSet::new();
    for selector in selectors {
        let selector = selector.trim().to_ascii_lowercase();
        if selector.is_empty() {
            bail!("torrent selector cannot be empty");
        }
        let mut matches = torrents.iter().filter(|torrent| {
            let hash = torrent.hash.to_ascii_lowercase();
            hash == selector || hash.starts_with(&selector)
        });
        let first = matches.next();
        let second = matches.next();
        let torrent = match (first, second) {
            (Some(torrent), None) => torrent,
            (None, _) => bail!("live torrent not found for selector {selector}"),
            (Some(_), Some(_)) => bail!("torrent selector is ambiguous: {selector}"),
        };
        if seen.insert(torrent.hash.to_ascii_lowercase()) {
            resolved.push(torrent);
        }
    }
    Ok(resolved)
}

async fn assign_torrents(
    cfg: &Config,
    store: &CatalogStore,
    library_id: &str,
    selectors: &[String],
) -> Result<()> {
    let mut client = QbClient::new(cfg)?;
    let torrents = client.list_torrents().await?;
    let selected = resolve_live_torrent_selectors(&torrents, selectors)?;
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    store.with_locked_catalog(&cfg.paths.download_dir, |catalog| {
        let library = catalog
            .find(library_id)
            .with_context(|| format!("library not found: {library_id}"))?;
        if !library.enabled || !library.archive_enabled {
            bail!("library {library_id} is not enabled for archives");
        }
        let assignments = selected
            .iter()
            .map(
                |torrent| qb_manager::state::TorrentLibraryAssignmentUpsert {
                    hash: torrent.hash.clone(),
                    library_id: library_id.to_string(),
                    assignment_epoch: catalog.assignment_epoch,
                    name_snapshot: Some(torrent.name.clone()),
                },
            )
            .collect::<Vec<_>>();
        state.set_torrent_library_assignments(&assignments)?;
        Ok(())
    })?;
    for torrent in selected {
        println!(
            "assigned\t{}\t{}\t{}",
            torrent.hash,
            library_id,
            cli_field(&torrent.name)
        );
    }
    println!("current download and seeding paths were not moved");
    Ok(())
}

async fn unassign_torrents(cfg: &Config, selectors: &[String]) -> Result<()> {
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    let assignments = state.list_torrent_library_assignments()?;
    let mut client = QbClient::new(cfg)?;
    let live = client.list_torrents().await?;
    let mut candidate_hashes = live
        .iter()
        .map(|torrent| torrent.hash.to_ascii_lowercase())
        .collect::<Vec<_>>();
    candidate_hashes.extend(
        assignments
            .iter()
            .map(|assignment| assignment.hash.to_ascii_lowercase()),
    );
    candidate_hashes.sort();
    candidate_hashes.dedup();

    let mut resolved = Vec::new();
    for selector in selectors {
        let selector = selector.trim().to_ascii_lowercase();
        let matches = candidate_hashes
            .iter()
            .filter(|hash| **hash == selector || hash.starts_with(&selector))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [hash] => resolved.push((*hash).clone()),
            [] => bail!("torrent assignment not found for selector {selector}"),
            _ => bail!("torrent selector is ambiguous: {selector}"),
        }
    }
    resolved.sort();
    resolved.dedup();
    let removed = state.remove_torrent_library_assignments(&resolved)?;
    if removed != resolved.len() {
        bail!("one or more torrents have no assignment; no partial route change was committed");
    }
    for hash in resolved {
        println!("unassigned\t{hash}");
    }
    println!("the current global library now applies");
    Ok(())
}

fn list_assignments(cfg: &Config, json: bool) -> Result<()> {
    let catalog = load_library_catalog(cfg)?;
    let assignments = if let Some(state) = open_state_if_initialized(cfg)? {
        state.list_torrent_library_assignments_at_epoch(catalog.assignment_epoch)?
    } else {
        Vec::new()
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&assignments)?);
    } else if assignments.is_empty() {
        println!("no active per-torrent assignments");
    } else {
        for assignment in assignments {
            println!(
                "{}\t{}\tepoch={}\t{}",
                assignment.hash,
                assignment.library_id,
                assignment.assignment_epoch,
                assignment.name_snapshot.as_deref().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn check_libraries(
    cfg: &Config,
    store: &CatalogStore,
    selected_id: Option<&str>,
    write_test: bool,
    json: bool,
) -> Result<()> {
    let catalog = store.load(&cfg.paths.download_dir)?;
    if let Some(id) = selected_id {
        catalog
            .find(id)
            .with_context(|| format!("library not found: {id}"))?;
    }
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    let mut rows = Vec::new();
    let mut failures = 0usize;
    for library in catalog
        .libraries
        .iter()
        .filter(|library| selected_id.is_none_or(|id| library.id == id))
    {
        let result = check_one_library(library, write_test);
        let (health, detail) = match &result {
            Ok(detail) => ("healthy", detail.clone()),
            Err(error) => {
                failures += 1;
                ("offline", format!("{error:#}"))
            }
        };
        state.set_library_health_status(&library.id, health, Some(&detail))?;
        rows.push(serde_json::json!({
            "id": library.id,
            "name": library.name,
            "kind": library_kind_name(library.kind()),
            "health": health,
            "detail": detail,
            "write_test": write_test
        }));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": failures == 0,
                "libraries": rows
            }))?
        );
    } else {
        for row in &rows {
            println!(
                "{}\t{}\t{}\t{}",
                if row["health"] == "healthy" {
                    "PASS"
                } else {
                    "FAIL"
                },
                row["id"].as_str().unwrap_or("?"),
                row["kind"].as_str().unwrap_or("?"),
                cli_field(row["detail"].as_str().unwrap_or(""))
            );
        }
    }
    if failures > 0 {
        bail!("{failures} media library check(s) failed");
    }
    Ok(())
}

fn check_one_library(library: &Library, write_test: bool) -> Result<String> {
    match &library.backend {
        LibraryBackend::Local { root } => {
            let metadata = std::fs::symlink_metadata(root)
                .with_context(|| format!("inspect local library {}", root.display()))?;
            if metadata.file_type().is_symlink() {
                bail!(
                    "local library root must not be a symlink: {}",
                    root.display()
                );
            }
            if !metadata.is_dir() {
                bail!("{} is not a directory", root.display());
            }
            let canonical = std::fs::canonicalize(root)
                .with_context(|| format!("canonicalize local library {}", root.display()))?;
            if canonical != *root {
                bail!(
                    "local library root must already be canonical: configured {}, resolved {}",
                    root.display(),
                    canonical.display()
                );
            }
            std::fs::read_dir(root)
                .with_context(|| format!("read local library {}", root.display()))?;
            if write_test && library.archive_enabled {
                write_probe_local(root)?;
            }
            Ok(format!(
                "local path {} is readable{}",
                root.display(),
                if write_test && library.archive_enabled {
                    " and writable"
                } else {
                    ""
                }
            ))
        }
        LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            rclone_config,
            rclone_binary,
            ..
        } => {
            let verified = qb_manager::archive_backend::verify_live_rclone_mount(mount_path)?;
            if !rclone_config.is_file() {
                bail!(
                    "rclone config is not a regular file: {}",
                    rclone_config.display()
                );
            }
            if !rclone_binary.is_file() {
                bail!(
                    "rclone binary is not a regular file: {}",
                    rclone_binary.display()
                );
            }
            require_rclone_success(
                library,
                &["lsjson", remote_root, "--stat"],
                "probe rclone remote root",
            )?;
            if write_test && library.archive_enabled {
                let probe = remote_child(
                    remote_root,
                    &format!(".qb-manager-write-test-{}", uuid::Uuid::new_v4().simple()),
                );
                require_rclone_success(library, &["touch", &probe], "create rclone write probe")?;
                let cleanup = require_rclone_success(
                    library,
                    &["deletefile", &probe],
                    "remove rclone write probe",
                );
                cleanup?;
            }
            Ok(format!(
                "{} is mounted at {} and remote {} is reachable{}",
                verified.fs_type,
                verified.mount_point.display(),
                remote_root,
                if write_test && library.archive_enabled {
                    " and writable"
                } else {
                    ""
                }
            ))
        }
    }
}

fn write_probe_local(root: &Path) -> Result<()> {
    let path = root.join(format!(
        ".qb-manager-write-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        std::io::Write::write_all(&mut file, b"qb-manager write probe\n")?;
        file.sync_all()?;
        std::fs::remove_file(&path)?;
        std::fs::File::open(root)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    result.with_context(|| format!("write probe in {}", root.display()))
}

fn remote_child(parent: &str, child: &str) -> String {
    if parent.ends_with(':') || parent.ends_with('/') {
        format!("{parent}{child}")
    } else {
        format!("{parent}/{child}")
    }
}

fn rclone_output(library: &Library, args: &[&str]) -> Result<std::process::Output> {
    let LibraryBackend::RcloneMount {
        rclone_config,
        rclone_binary,
        ..
    } = &library.backend
    else {
        bail!("library {} is not an rclone library", library.id);
    };
    let mut command = std::process::Command::new(rclone_binary);
    command.args(args);
    command
        .arg("--config")
        .arg(rclone_config)
        .arg("--log-level")
        .arg("ERROR")
        .arg("--stats")
        .arg("0")
        .env_remove("RCLONE_CONFIG");
    qb_manager::command::output_with_timeout(&mut command, Duration::from_secs(120))
        .with_context(|| format!("run rclone for library {}", library.id))
}

fn require_rclone_success(library: &Library, args: &[&str], operation: &str) -> Result<Vec<u8>> {
    let output = rclone_output(library, args)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = qb_manager::security::redact_diagnostic(
        detail.trim(),
        &[rclone_config_value(library), library_remote_value(library)],
    );
    bail!(
        "{operation} failed for {} (exit {:?}): {}",
        library.id,
        output.status.code(),
        truncate(&detail, 1000)
    )
}

fn rclone_config_value(library: &Library) -> &str {
    match &library.backend {
        LibraryBackend::RcloneMount { rclone_config, .. } => {
            rclone_config.to_str().unwrap_or_default()
        }
        LibraryBackend::Local { .. } => "",
    }
}

fn library_remote_value(library: &Library) -> &str {
    match &library.backend {
        LibraryBackend::RcloneMount { remote_root, .. } => remote_root,
        LibraryBackend::Local { .. } => "",
    }
}

fn refresh_library_indexes(
    cfg: &Config,
    store: &CatalogStore,
    selected_id: Option<&str>,
) -> Result<()> {
    let catalog = store.load(&cfg.paths.download_dir)?;
    if let Some(id) = selected_id {
        catalog
            .find(id)
            .with_context(|| format!("library not found: {id}"))?;
    }
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    let mut failed = Vec::new();
    for library in catalog.libraries.iter().filter(|library| {
        library.enabled && selected_id.is_none_or(|selected| selected == library.id)
    }) {
        match scan_library_index(cfg, library) {
            Ok(entries) => {
                let status = state.replace_library_index(&library.id, &entries)?;
                state.set_library_health_status(&library.id, "healthy", None)?;
                println!(
                    "refreshed\t{}\tentries={}\trevision={}",
                    library.id, status.entry_count, status.snapshot_revision
                );
            }
            Err(error) => {
                let detail = format!("{error:#}");
                state.set_library_index_status(&library.id, "stale", Some(&detail))?;
                state.set_library_health_status(&library.id, "offline", Some(&detail))?;
                eprintln!("failed\t{}\t{}", library.id, cli_field(&detail));
                failed.push(library.id.clone());
            }
        }
    }
    if !failed.is_empty() {
        bail!("library index refresh failed: {}", failed.join(", "));
    }
    Ok(())
}

async fn refresh_due_library_indexes(cfg: &Config) -> Result<()> {
    if !cfg.uses_library_catalog() {
        return Ok(());
    }
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        let catalog = load_runtime_library_catalog(&cfg)?;
        let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
        let statuses = state
            .list_library_snapshot_statuses()?
            .into_iter()
            .map(|status| (status.library_id.clone(), status))
            .collect::<std::collections::HashMap<_, _>>();
        let now = now_unix();
        for library in catalog.libraries.iter().filter(|library| library.enabled) {
            let due = statuses.get(&library.id).is_none_or(|status| {
                status.indexed_at.is_none_or(|indexed_at| {
                    now.saturating_sub(indexed_at)
                        >= i64::try_from(library.index_interval_secs).unwrap_or(i64::MAX)
                })
            });
            if !due {
                continue;
            }
            match scan_library_index(&cfg, library) {
                Ok(entries) => {
                    let status = state.replace_library_index(&library.id, &entries)?;
                    state.set_library_health_status(&library.id, "healthy", None)?;
                    info!(
                        library = %library.id,
                        entries = status.entry_count,
                        revision = status.snapshot_revision,
                        "library index refreshed"
                    );
                }
                Err(error) => {
                    let detail = format!("{error:#}");
                    state.set_library_index_status(&library.id, "stale", Some(&detail))?;
                    state.set_library_health_status(&library.id, "offline", Some(&detail))?;
                    warn!(library = %library.id, error = %detail, "library index refresh failed; keeping last snapshot");
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("library index worker panicked")??;
    Ok(())
}

fn scan_library_index(
    cfg: &Config,
    library: &Library,
) -> Result<Vec<qb_manager::state::LibraryIndexEntry>> {
    match &library.backend {
        LibraryBackend::Local { root } => scan_local_library_index(cfg, &library.id, root),
        LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            ..
        } => {
            qb_manager::archive_backend::verify_live_rclone_mount(mount_path)?;
            let stdout = require_rclone_success(
                library,
                &["lsjson", remote_root, "--no-mimetype"],
                "list rclone library",
            )?;
            let values: Vec<serde_json::Value> =
                serde_json::from_slice(&stdout).context("parse rclone lsjson response")?;
            let mut entries = Vec::new();
            for value in values {
                let name = value
                    .get("Name")
                    .or_else(|| value.get("Path"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if name.is_empty() || name.starts_with('.') || name.contains('/') {
                    continue;
                }
                entries.push(make_library_index_entry(
                    cfg,
                    &library.id,
                    name,
                    name,
                    if value
                        .get("IsDir")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                    {
                        "directory"
                    } else {
                        "file"
                    },
                    value.get("Size").and_then(serde_json::Value::as_i64),
                ));
            }
            Ok(entries)
        }
    }
}

fn scan_local_library_index(
    cfg: &Config,
    library_id: &str,
    root: &Path,
) -> Result<Vec<qb_manager::state::LibraryIndexEntry>> {
    let mut entries = Vec::new();
    for entry in
        std::fs::read_dir(root).with_context(|| format!("read library root {}", root.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let file_type = entry.file_type()?;
        if !file_type.is_dir() && !file_type.is_file() {
            continue;
        }
        let metadata = entry.metadata()?;
        entries.push(make_library_index_entry(
            cfg,
            library_id,
            &name,
            &name,
            if file_type.is_dir() {
                "directory"
            } else {
                "file"
            },
            file_type
                .is_file()
                .then(|| i64::try_from(metadata.len()).unwrap_or(i64::MAX)),
        ));
    }
    Ok(entries)
}

fn make_library_index_entry(
    cfg: &Config,
    library_id: &str,
    name: &str,
    relative_path: &str,
    entry_kind: &str,
    size_bytes: Option<i64>,
) -> qb_manager::state::LibraryIndexEntry {
    qb_manager::state::LibraryIndexEntry {
        library_id: library_id.to_string(),
        normalized_code: qb_manager::code::extract_normalized_code_with_strip(
            name,
            &cfg.rules.code_strip_patterns,
        )
        .unwrap_or_default(),
        name: name.to_string(),
        relative_path: relative_path.to_string(),
        entry_kind: entry_kind.to_string(),
        size_bytes,
        modified_at: None,
        indexed_at: 0,
    }
}

fn cli_field(value: &str) -> String {
    value.replace(['\t', '\r', '\n'], " ")
}

/// Exit: 0 = hits, 1 = no match, 2 = error (via Result)
async fn run_grep(
    cfg: &Config,
    query: &str,
    lib_only: bool,
    qb_only: bool,
    quiet: bool,
) -> Result<i32> {
    if query.trim().is_empty() {
        bail!("empty query");
    }
    if lib_only && qb_only {
        bail!("--lib-only and --qb-only are mutually exclusive");
    }

    let mut hits = Vec::new();
    if !qb_only {
        if cfg.uses_library_catalog() {
            let catalog = load_library_catalog(cfg)?;
            if !cfg.runtime.state_db.is_file() {
                bail!("library index is not initialized; run `qb lib refresh` before searching");
            }
            let state = qb_manager::state::StateStore::open_read_only(&cfg.runtime.state_db)?;
            hits.extend(search_cached_libraries(cfg, &catalog, &state, query)?);
        } else {
            hits.extend(search_library(cfg, query)?);
        }
    }
    if !lib_only {
        let mut client = QbClient::new(cfg)?;
        let torrents = client.list_torrents().await?;
        hits.extend(search_qb(cfg, &torrents, query));
    }

    if hits.is_empty() {
        if !quiet {
            eprintln!("no matches for `{query}`");
        }
        return Ok(1);
    }

    for h in &hits {
        println!("{}", format_hit(h, quiet));
    }
    if !quiet {
        eprintln!("# {} hit(s)", hits.len());
    }
    let _ = Path::new("."); // silence unused if any
    Ok(0)
}

async fn run_daemon(base_cfg: Config) -> Result<()> {
    let (mut cfg, mut applied_settings) = qb_manager::runtime_settings::load_effective(&base_cfg)?;
    let startup_catalog = load_library_catalog(&cfg)?;
    info!("qb-manager starting");
    info!(endpoint = %cfg.qbittorrent.endpoint, "qBittorrent");
    info!(api_key = %cfg.api_key_preview(), "auth");
    info!(download_dir = %cfg.paths.download_dir.display(), "download_dir");
    info!(
        active_library = %startup_catalog.active_library,
        libraries = startup_catalog.libraries.len(),
        catalog_revision = startup_catalog.revision,
        "media libraries"
    );
    for library in &startup_catalog.libraries {
        info!(
            library = %library.id,
            kind = library_kind_name(library.kind()),
            path = %library.root().display(),
            active = library.id == startup_catalog.active_library,
            "media library"
        );
    }
    info!(
        min_file_size_mb = cfg.rules.min_file_size_mb,
        archive_states = "stoppedUP|pausedUP",
        "rules"
    );
    info!(
        enabled = cfg.dead_torrent.enabled,
        download_dead_after_days = cfg.dead_torrent.download_dead_after_days,
        meta_dead_after_hours = cfg.dead_torrent.meta_dead_after_hours,
        delete_files = cfg.dead_torrent.delete_files,
        audit_log = %cfg.dead_torrent.audit_log.display(),
        "dead_torrent"
    );
    info!(
        enabled = cfg.notify.enabled,
        chat_id = %cfg.notify.telegram.chat_id,
        dead = cfg.notify.events.dead_torrent,
        archive_error = cfg.notify.events.archive_error,
        poll_error = cfg.notify.events.poll_error,
        codec = cfg.notify.events.codec_incompatible,
        "notify"
    );
    info!(
        enabled = cfg.codec_check.enabled,
        scan = cfg.codec_check.scan_completed_in_daemon,
        video = ?cfg.codec_check.allowed_video_codecs,
        audio = ?cfg.codec_check.allowed_audio_codecs,
        state = %cfg.codec_check.state_file.display(),
        "codec_check"
    );
    info!(
        enabled = cfg.faststart.enabled,
        on_archive = cfg.faststart.on_archive,
        only_if_needed = cfg.faststart.only_if_needed,
        map_av = cfg.faststart.map_primary_av_only,
        fix_ts = cfg.faststart.fix_timestamps_if_needed,
        "faststart"
    );
    info!(
        enabled = cfg.dup_check.enabled,
        scan_new = cfg.dup_check.scan_new_in_daemon,
        scan_secs = cfg.dup_check.new_torrent_scan_secs,
        check_library = cfg.dup_check.check_library,
        check_qb = cfg.dup_check.check_qb,
        state = %cfg.dup_check.state_file.display(),
        "dup_check"
    );
    info!(
        enabled = cfg.skip_small_files.enabled,
        min_file_size_mb = cfg.rules.min_file_size_mb,
        "skip_small_files (download-time priority=0; archive delete kept)"
    );
    info!(
        poll_interval_secs = cfg.runtime.poll_interval_secs,
        dry_run = cfg.is_observe(),
        "daemon"
    );

    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let state = Arc::new(qb_manager::state::StateStore::open(&cfg.runtime.state_db)?);
    let (interrupted, expired) = state.recover_actions()?;
    if interrupted > 0 || expired > 0 {
        warn!(interrupted, expired, "recovered Telegram action state");
    }
    let pruned = state.prune_history()?;
    if pruned > 0 {
        info!(pruned, "pruned old durable history");
    }
    let disk_io = Arc::new(tokio::sync::Semaphore::new(cfg.runtime.disk_io_concurrency));
    let runtime_cfg = Arc::new(RwLock::new(cfg.clone()));
    info!(
        state_db = %state.path().display(),
        lock = %_instance_lock.path().display(),
        "durable state ready"
    );
    let running = Arc::new(AtomicBool::new(true));
    {
        let flag = running.clone();
        ctrlc::set_handler(move || {
            flag.store(false, Ordering::SeqCst);
        })
        .context("install signal handler")?;
    }

    let qb_http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .context("build qBittorrent http client")?;
    let telegram_http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .context("build Telegram http client")?;
    let mut notifier = Notifier::with_client_and_state(&cfg, telegram_http, state.clone());

    let mut client = QbClient::with_client(&cfg, qb_http.clone())?;
    let connected = match client.version().await {
        Ok(version) => {
            info!(%version, "connected to qBittorrent");
            true
        }
        Err(error) => {
            warn!(error = %error, "failed to query app/version; runtime will retry");
            false
        }
    };
    if connected && notifier.is_enabled() {
        if let Err(error) = notifier.sync_management_commands().await {
            warn!(error = %format!("{error:#}"), "register Telegram command menu failed");
        }
        notifier.notify_startup().await;
    }

    let mut codec_state = CodecState::load(&cfg.codec_check.state_file);
    let mut dup_state = DupState::load(&cfg.dup_check.state_file);
    let mut library_cache = LibraryIndexCache::default();
    let mut codec_probes = CodecProbeCoordinator::new(&cfg, disk_io.clone());
    let skip_state_path = cfg.runtime.job_dir.join("skip-small-state.json");
    let mut skip_small_state = SkipSmallState::load(&skip_state_path);
    let mut secs_since_dup_scan: u64 = cfg.dup_check.new_torrent_scan_secs; // scan on first loop
    let mut snapshot = if connected {
        match qb_manager::snapshot::TorrentSnapshot::initialize(&mut client).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                warn!(
                    error = %format!("{error:#}"),
                    "initial torrent snapshot is not authoritative; mutation planning remains disabled"
                );
                qb_manager::snapshot::TorrentSnapshot::default()
            }
        }
    } else {
        qb_manager::snapshot::TorrentSnapshot::default()
    };
    let automation_state_path = cfg.runtime.job_dir.join("torrent-automation-state.json");
    let mut automation_state = match qb_manager::automation::TorrentAutomationState::load(
        &automation_state_path,
    ) {
        Ok(state) => state,
        Err(error) => {
            warn!(
                path = %automation_state_path.display(),
                error = %format!("{error:#}"),
                "automation state is invalid; creating a fail-closed baseline"
            );
            if snapshot.is_authoritative() {
                let state = qb_manager::automation::TorrentAutomationState::fail_closed_baseline(
                    &snapshot.to_vec(),
                );
                state.save(&automation_state_path)?;
                state
            } else {
                warn!(
                        "automation baseline was not written because the first qBittorrent snapshot failed"
                    );
                qb_manager::automation::TorrentAutomationState::uninitialized()
            }
        }
    };
    if snapshot.is_authoritative()
        && cfg.safety.auto_tag_new_torrents
        && automation_state.prepare_enabled_baseline(&snapshot.to_vec(), &automation_state_path)?
    {
        info!("automatic tagging startup baseline created");
    }
    if snapshot.is_authoritative() && cfg.actions_enabled() {
        let live_hashes = snapshot
            .values()
            .map(|torrent| torrent.hash.clone())
            .collect();
        let resumed = qb_manager::jobs::resume_archives(&cfg, &live_hashes)?;
        if resumed > 0 {
            info!(resumed, "recovered legacy archive jobs");
        }
    }

    if cfg.hooks.finished.enabled && !cfg.is_strict_dry_run() {
        qb_manager::hooks::ensure_inbox_with_access(
            &cfg.hooks.finished.inbox_dir,
            cfg.hooks.finished.access,
        )?;
    }
    let (hook_wake_tx, mut hook_wake_rx) = tokio::sync::mpsc::channel(1);
    let _hook_watcher = if cfg.hooks.finished.enabled {
        match qb_manager::hooks::HookWatcher::start(&cfg.hooks.finished.inbox_dir, hook_wake_tx) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                warn!(error = %error, "hook file watcher unavailable; timer fallback remains active");
                None
            }
        }
    } else {
        None
    };

    let (archive_wake_tx, mut archive_wake_rx) = tokio::sync::mpsc::channel(1);
    let archive_worker = {
        let worker_cfg = runtime_cfg.clone();
        let worker_running = running.clone();
        let worker_state_path = cfg.runtime.state_db.clone();
        let worker_disk_io = disk_io.clone();
        let worker_notifier = notifier.clone();
        tokio::spawn(async move {
            let mut fallback = tokio::time::interval(Duration::from_secs(30));
            fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while worker_running.load(Ordering::SeqCst) {
                tokio::select! {
                    _ = fallback.tick() => {}
                    message = archive_wake_rx.recv() => {
                        if message.is_none() {
                            break;
                        }
                    }
                }
                while worker_running.load(Ordering::SeqCst) {
                    let current_cfg = worker_cfg
                        .read()
                        .map(|cfg| cfg.clone())
                        .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
                    if !current_cfg.actions_enabled() {
                        break;
                    }
                    let permit = match worker_disk_io.clone().acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => return,
                    };
                    let started = tokio::time::Instant::now();
                    let result = qb_manager::archive::process_next_archive_job(
                        &current_cfg,
                        &worker_state_path,
                    )
                    .await;
                    drop(permit);
                    match result {
                        Ok(qb_manager::archive::ArchiveWorkerStep::Completed(outcome)) => {
                            info!(
                                hash = %outcome.hash,
                                worker_ms = started.elapsed().as_millis() as u64,
                                destination = %outcome.destination.display(),
                                "single archive worker completed a transaction"
                            );
                            worker_notifier
                                .notify_archive_success_in_library(
                                    &outcome.hash,
                                    &outcome.name,
                                    &outcome.destination.display().to_string(),
                                    &format!("{} ({})", outcome.library.name, outcome.library.id),
                                    library_kind_name(outcome.library.kind()),
                                    if outcome.library.kind() == LibraryKind::RcloneMount {
                                        "remote marker + size manifest"
                                    } else {
                                        "filesystem commit + layout"
                                    },
                                )
                                .await;
                        }
                        Ok(qb_manager::archive::ArchiveWorkerStep::Advanced { hash, phase }) => {
                            info!(%hash, %phase, "archive worker reached a durable phase boundary");
                        }
                        Ok(qb_manager::archive::ArchiveWorkerStep::Idle) => {
                            if !worker_running.load(Ordering::SeqCst) {
                                break;
                            }
                            let permit = match worker_disk_io.clone().acquire_owned().await {
                                Ok(permit) => permit,
                                Err(_) => return,
                            };
                            if let Err(error) = refresh_due_library_indexes(&current_cfg).await {
                                warn!(error = %format!("{error:#}"), "background library index refresh failed");
                            }
                            drop(permit);
                            break;
                        }
                        Err(error) => {
                            warn!(
                                error = %format!("{error:#}"),
                                worker_ms = started.elapsed().as_millis() as u64,
                                "single archive worker stopped at a durable phase boundary"
                            );
                            break;
                        }
                    }
                }
            }
        })
    };

    let callback_cfg = runtime_cfg.clone();
    let (callback_tx, mut callback_rx) =
        tokio::sync::mpsc::channel::<(tokio::time::Instant, CallbackAction)>(64);
    let callback_task = if notifier.is_enabled() {
        let executor_notifier = notifier.clone();
        let executor_state = state.clone();
        let executor_cfg = callback_cfg.clone();
        let executor_http = qb_http.clone();
        Some(tokio::spawn(async move {
            let initial = executor_cfg
                .read()
                .map(|cfg| cfg.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
            let mut executor_codec_state = CodecState::load(&initial.codec_check.state_file);
            let mut executor_dup_state = DupState::load(&initial.dup_check.state_file);
            while let Some((enqueued_at, action)) = callback_rx.recv().await {
                let current_cfg = executor_cfg
                    .read()
                    .map(|cfg| cfg.clone())
                    .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
                let mut executor_client = match QbClient::with_client(
                    &current_cfg,
                    executor_http.clone(),
                ) {
                    Ok(client) => client,
                    Err(error) => {
                        warn!(error = %format!("{error:#}"), "create qBittorrent client for Telegram executor failed");
                        continue;
                    }
                };
                info!(
                    callback_queue_ms = enqueued_at.elapsed().as_millis() as u64,
                    callback = %action.data,
                    "Telegram callback executor started"
                );
                handle_telegram_action(
                    &current_cfg,
                    &mut executor_client,
                    &executor_notifier,
                    &mut executor_codec_state,
                    &mut executor_dup_state,
                    &executor_state,
                    action,
                )
                .await;
            }
        }))
    } else {
        None
    };
    let telegram_task = if notifier.is_enabled() {
        let poller = notifier.clone();
        let state = state.clone();
        let running = running.clone();
        let poller_cfg = callback_cfg.clone();
        Some(tokio::spawn(async move {
            let mut offset = state.telegram_offset().unwrap_or(0);
            let mut retry_delay_secs = 1_u64;
            while running.load(Ordering::SeqCst) {
                let previous_offset = offset;
                let actions = match poller.try_poll_callbacks(&mut offset).await {
                    Ok(actions) => {
                        retry_delay_secs = 1;
                        actions
                    }
                    Err(error) => {
                        warn!(
                            error = %format!("{error:#}"),
                            retry_delay_secs,
                            "telegram getUpdates failed; backing off"
                        );
                        tokio::time::sleep(Duration::from_secs(retry_delay_secs)).await;
                        retry_delay_secs = retry_delay_secs.saturating_mul(2).min(60);
                        continue;
                    }
                };
                for action in actions {
                    let callback_id = action.id.clone();
                    let is_message = action.is_message;
                    let chat_id = action.chat_id.parse::<i64>().unwrap_or_default();
                    match callback_tx.try_send((tokio::time::Instant::now(), action)) {
                        Ok(()) => {
                            if !is_message {
                                let zh = poller_cfg
                                    .read()
                                    .map(|cfg| cfg.notify.telegram.language == "zh-cn")
                                    .unwrap_or(false);
                                let text = if zh {
                                    "已收到，正在核验"
                                } else {
                                    "Received; verifying"
                                };
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(1),
                                    poller.answer_callback(&callback_id, Some(text)),
                                )
                                .await;
                            }
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(action)) => {
                            let zh = poller_cfg
                                .read()
                                .map(|cfg| cfg.notify.telegram.language == "zh-cn")
                                .unwrap_or(false);
                            let busy = if zh {
                                "繁忙，请重试"
                            } else {
                                "Busy; please retry"
                            };
                            if action.1.is_message {
                                let html = format!(
                                    "<b>QB / BUSY</b>\n<code>× QUEUE FULL</code>\n\n{busy}"
                                );
                                let _ = poller.send_management_html(chat_id, &html, None).await;
                            } else {
                                let _ = poller.answer_callback(&callback_id, Some(busy)).await;
                            }
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
                if offset != previous_offset {
                    if let Err(error) = state.set_telegram_offset(offset) {
                        warn!(error = %error, "persist Telegram offset failed");
                    }
                }
            }
        }))
    } else {
        None
    };
    let outbox_task = if notifier.is_enabled() {
        let outbox = notifier.clone();
        let running = running.clone();
        Some(tokio::spawn(async move {
            while running.load(Ordering::SeqCst) {
                outbox.flush_outbox().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }))
    } else {
        None
    };

    let start = tokio::time::Instant::now();
    let mut sync_tick = tokio::time::interval_at(
        start + Duration::from_secs(cfg.runtime.sync_interval_secs),
        Duration::from_secs(cfg.runtime.sync_interval_secs),
    );
    let mut maintenance_tick =
        tokio::time::interval_at(start, Duration::from_secs(cfg.runtime.poll_interval_secs));
    let mut shutdown_tick = tokio::time::interval(Duration::from_millis(500));
    let mut settings_tick = tokio::time::interval(Duration::from_secs(1));
    let settings_path = qb_manager::runtime_settings::path_for(&base_cfg);
    let mut settings_fingerprint = qb_manager::runtime_settings::fingerprint(&settings_path)?;
    let mut last_history_prune = tokio::time::Instant::now();
    sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    maintenance_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while running.load(Ordering::SeqCst) {
        let maintenance = tokio::select! {
            _ = maintenance_tick.tick() => Some(true),
            _ = sync_tick.tick() => Some(false),
            Some(_) = hook_wake_rx.recv() => Some(false),
            _ = settings_tick.tick() => {
                let candidate_fingerprint = qb_manager::runtime_settings::fingerprint(&settings_path);
                match candidate_fingerprint {
                    Ok(fingerprint) if fingerprint == settings_fingerprint => {}
                    Ok(fingerprint) => {
                        settings_fingerprint = fingerprint;
                        match qb_manager::runtime_settings::load_effective(&base_cfg) {
                    Ok((candidate, settings)) if settings.revision != applied_settings.revision => {
                        let enabling_auto_tag = !cfg.safety.auto_tag_new_torrents
                            && candidate.safety.auto_tag_new_torrents;
                        let transition = async {
                            if enabling_auto_tag {
                                let fresh = qb_manager::snapshot::TorrentSnapshot::initialize(
                                    &mut client,
                                )
                                .await?;
                                automation_state.prepare_enabled_baseline(
                                    &fresh.to_vec(),
                                    &automation_state_path,
                                )?;
                                snapshot = fresh;
                            }
                            Ok::<(), anyhow::Error>(())
                        }
                        .await;
                        match transition {
                            Ok(()) => {
                                match QbClient::with_client(&candidate, qb_http.clone()) {
                                    Ok(updated) => client = updated,
                                    Err(error) => {
                                        warn!(error = %format!("{error:#}"), "rebuild qBittorrent client for runtime settings failed");
                                        continue;
                                    }
                                }
                                info!(
                                    previous_revision = applied_settings.revision,
                                    revision = settings.revision,
                                    "runtime settings applied"
                                );
                                cfg = candidate;
                                if let Ok(mut shared) = callback_cfg.write() {
                                    *shared = cfg.clone();
                                }
                                applied_settings = settings;
                            }
                            Err(error) => warn!(
                                error = %format!("{error:#}"),
                                revision = settings.revision,
                                "runtime settings transition failed; keeping last-known-good configuration"
                            ),
                        }
                    }
                    Ok(_) => {}
                    Err(error) => warn!(
                        error = %format!("{error:#}"),
                        "invalid runtime settings update; keeping last-known-good configuration"
                    ),
                        }
                    }
                    Err(error) => warn!(
                        error = %format!("{error:#}"),
                        "runtime settings fingerprint failed; keeping last-known-good configuration"
                    ),
                }
                None
            }
            _ = shutdown_tick.tick() => None,
        };
        let Some(maintenance) = maintenance else {
            continue;
        };
        match poll_once(
            &cfg,
            &mut client,
            &notifier,
            &mut codec_state,
            &mut dup_state,
            &mut skip_small_state,
            &mut secs_since_dup_scan,
            &mut snapshot,
            &mut automation_state,
            &automation_state_path,
            &state,
            &disk_io,
            Some(&mut codec_probes),
            &mut library_cache,
            Some(&archive_wake_tx),
            maintenance,
        )
        .await
        {
            Ok(()) => notifier.on_poll_ok(),
            Err(error) => {
                let message = format!("{error:#}");
                error!(error = %message, "poll failed");
                notifier.on_poll_err(&message).await;
            }
        }
        if maintenance {
            secs_since_dup_scan =
                secs_since_dup_scan.saturating_add(cfg.runtime.poll_interval_secs);
            match state.expire_telegram_proposals() {
                Ok(expired) if expired > 0 => {
                    info!(expired, "expired stale Telegram proposals")
                }
                Ok(_) => {}
                Err(error) => warn!(error = %error, "periodic Telegram proposal expiry failed"),
            }
            if last_history_prune.elapsed() >= Duration::from_secs(24 * 60 * 60) {
                match state.prune_history() {
                    Ok(pruned) => {
                        if pruned > 0 {
                            info!(pruned, "pruned old durable history");
                        }
                        last_history_prune = tokio::time::Instant::now();
                    }
                    Err(error) => warn!(error = %error, "periodic durable history prune failed"),
                }
            }
        }
    }

    let _ = archive_wake_tx.try_send(());
    if let Some(task) = telegram_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = callback_task {
        let _ = task.await;
    }
    let _ = archive_worker.await;
    if let Some(task) = outbox_task {
        task.abort();
    }

    info!("qb-manager stopped");
    Ok(())
}

async fn run_check_format(
    cfg: &Config,
    hash: Option<String>,
    path: Option<PathBuf>,
    name: Option<String>,
    force_notify: bool,
) -> Result<i32> {
    if !cfg.codec_check.enabled {
        bail!("codec_check.enabled is false");
    }

    let mut client = QbClient::new(cfg)?;
    let (hash_s, name_s, host_path) = if let Some(h) = hash {
        let t = client
            .torrent_by_hash(&h)
            .await?
            .with_context(|| format!("torrent not found: {h}"))?;
        let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
        (t.hash, t.name, host)
    } else if let Some(p) = path {
        let host = cfg.map_to_host(&p);
        (
            "path".to_string(),
            name.unwrap_or_else(|| host.display().to_string()),
            host,
        )
    } else {
        bail!("provide --hash or --path");
    };

    if !host_path.exists() {
        println!("status=no_media");
        println!("path={}", host_path.display());
        println!("detail=path does not exist yet (download incomplete?)");
        return Ok(3);
    }

    let report = check_path(cfg, &host_path, &hash_s, &name_s)?;
    log_report(&report);
    println!("{}", format_report(&report));

    let mut state = CodecState::load(&cfg.codec_check.state_file);
    let notifier = Notifier::from_config(cfg);

    match report.status {
        CheckStatus::Ok => {
            // clear previous alert state if now ok
            if state.get(&report.hash).is_some() {
                state.remove(&report.hash);
                let _ = state.save(&cfg.codec_check.state_file);
            }
            Ok(0)
        }
        CheckStatus::NoMedia => Ok(3),
        CheckStatus::Incompatible => {
            let prev = state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || prev.as_deref() != Some("alerted")
                    && prev.as_deref() != Some("ignored")
                    && prev.as_deref() != Some("deleted");
            if should_notify {
                let queued = notifier
                    .notify_codec_incompatible(&report.hash, &format_telegram_alert(&report))
                    .await;
                if queued {
                    state.set(
                        &report.hash,
                        "alerted",
                        &report.name,
                        &report.content_path,
                        &bad_summary(&report),
                    );
                    state.save(&cfg.codec_check.state_file)?;
                }
            } else {
                info!(hash = %report.hash, prev = ?prev, "skip notify (already handled)");
            }
            Ok(2)
        }
    }
}

async fn handle_telegram_action(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    state: &qb_manager::state::StateStore,
    action: CallbackAction,
) {
    qb_manager::telegram_actions::handle(
        cfg,
        client,
        notifier,
        codec_state,
        dup_state,
        state,
        action,
    )
    .await;
}

async fn drain_codec_queue(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
) -> usize {
    if !cfg.codec_check.enabled {
        return 0;
    }
    let queue_path = &cfg.codec_check.queue_file;
    let lines = match qb_manager::jobs::claim_legacy_queue(queue_path) {
        Ok(lines) if !lines.is_empty() => lines,
        _ => return 0,
    };
    let mut alerted = 0usize;
    for line in lines {
        let hash = line.trim();
        if hash.is_empty() || hash == "test_hash_demo" {
            continue;
        }
        match process_codec_hash(cfg, client, notifier, codec_state, hash, false).await {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => {
                let _ = qb_manager::jobs::enqueue_event(&cfg.runtime.job_dir, hash);
                warn!(hash = %hash, error = %format!("{e:#}"), "queue codec check failed");
            }
        }
    }
    if alerted > 0 {
        info!(alerted, "codec queue processed");
    }
    alerted
}

/// Returns Ok(true) if a new incompatible alert was sent.
async fn process_codec_hash(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    hash: &str,
    force_notify: bool,
) -> Result<bool> {
    let t = match client.torrent_by_hash(hash).await? {
        Some(t) => t,
        None => {
            warn!(%hash, "codec queue: torrent not found");
            return Ok(false);
        }
    };
    if t.content_path.is_empty() {
        return Ok(false);
    }
    let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
    if !host.exists() {
        info!(%hash, path = %host.display(), "codec queue: path missing (incomplete?)");
        return Ok(false);
    }
    let check_key = torrent_check_key(cfg, &t);
    if !force_notify
        && codec_state
            .get(&t.hash)
            .is_some_and(|e| e.check_key == check_key)
    {
        return Ok(false);
    }
    let report = check_path(cfg, &host, &t.hash, &t.name)?;
    log_report(&report);
    apply_codec_report(notifier, codec_state, &t, check_key, report, force_notify).await
}

async fn apply_codec_report(
    notifier: &Notifier,
    codec_state: &mut CodecState,
    torrent: &qb_manager::qb::Torrent,
    check_key: String,
    report: CheckReport,
    force_notify: bool,
) -> Result<bool> {
    match report.status {
        CheckStatus::Ok => {
            codec_state.set_checked(
                &torrent.hash,
                "ok",
                &torrent.name,
                &report.content_path,
                "",
                check_key,
            );
            Ok(false)
        }
        CheckStatus::NoMedia => {
            codec_state.set_checked(
                &torrent.hash,
                "no_media",
                &torrent.name,
                &report.content_path,
                "",
                check_key,
            );
            Ok(false)
        }
        CheckStatus::Incompatible => {
            let prev = codec_state.get(&torrent.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify {
                let queued = notifier
                    .notify_codec_incompatible(&torrent.hash, &format_telegram_alert(&report))
                    .await;
                if queued {
                    codec_state.set_checked(
                        &torrent.hash,
                        "alerted",
                        &torrent.name,
                        &report.content_path,
                        &bad_summary(&report),
                        check_key,
                    );
                }
                Ok(queued)
            } else {
                Ok(false)
            }
        }
    }
}

async fn run_check_dup(
    cfg: &Config,
    hash: Option<String>,
    name: Option<String>,
    force_notify: bool,
) -> Result<i32> {
    if !cfg.dup_check.enabled {
        bail!("dup_check.enabled is false");
    }

    let mut client = QbClient::new(cfg)?;
    let torrents = client.list_torrents().await?;
    let (hash_s, name_s, content_path) = if let Some(h) = hash {
        let t = client
            .torrent_by_hash(&h)
            .await?
            .with_context(|| format!("torrent not found: {h}"))?;
        let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
        (t.hash, t.name, host.to_string_lossy().into_owned())
    } else if let Some(n) = name {
        ("name".to_string(), n, String::new())
    } else {
        bail!("provide --hash or --name");
    };
    let library = if cfg.dup_check.check_library {
        if cfg.uses_library_catalog() {
            if !cfg.runtime.state_db.is_file() {
                bail!("library index is not initialized; run `qb lib refresh`");
            }
            let catalog = load_library_catalog(cfg)?;
            let state = qb_manager::state::StateStore::open_read_only(&cfg.runtime.state_db)?;
            let codes = duplicate_candidate_code(cfg, &name_s, &content_path)
                .into_iter()
                .collect::<Vec<_>>();
            build_targeted_cached_library_index(&catalog, &state, &codes)?
        } else {
            build_library_index(cfg)
        }
    } else {
        LibraryIndex::new()
    };
    let qb_index = build_qb_index(&torrents, "", &cfg.rules.code_strip_patterns);

    let report = check_duplicate_indexed(cfg, &hash_s, &name_s, &content_path, &library, &qb_index);
    log_dup_report(&report);
    println!("{}", format_dup_report(&report));

    let mut state = DupState::load(&cfg.dup_check.state_file);
    let notifier = Notifier::from_config(cfg);

    match report.status {
        DupStatus::Ok => Ok(0),
        DupStatus::NoCode => Ok(3),
        DupStatus::Incomplete => Ok(3),
        DupStatus::Duplicate => {
            let prev = state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify && report.hash != "name" {
                let queued = notifier
                    .notify_duplicate(
                        &report.hash,
                        &format_dup_telegram(
                            &report,
                            cfg.notify.telegram.language.eq_ignore_ascii_case("zh-cn"),
                        ),
                    )
                    .await;
                if queued {
                    state.set(
                        &report.hash,
                        "alerted",
                        report.code.as_deref().unwrap_or(""),
                        &report.name,
                        &match_summary(&report),
                    );
                    state.save(&cfg.dup_check.state_file)?;
                }
            } else if report.hash == "name" {
                // name-only CLI: notify without state key if force
                if force_notify {
                    notifier
                        .notify_duplicate(
                            "name",
                            &format_dup_telegram(
                                &report,
                                cfg.notify.telegram.language.eq_ignore_ascii_case("zh-cn"),
                            ),
                        )
                        .await;
                }
            } else {
                info!(hash = %report.hash, prev = ?prev, "dup: skip notify (already handled)");
            }
            Ok(2)
        }
    }
}

async fn drain_dup_queue(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
    torrents: &[qb_manager::qb::Torrent],
    library: &LibraryIndex,
) -> usize {
    if !cfg.dup_check.enabled {
        return 0;
    }
    let queue_path = &cfg.dup_check.queue_file;
    let lines = match qb_manager::jobs::claim_legacy_queue(queue_path) {
        Ok(lines) if !lines.is_empty() => lines,
        _ => return 0,
    };
    let mut alerted = 0usize;
    let qb_index = build_qb_index(torrents, "", &cfg.rules.code_strip_patterns);
    for line in lines {
        let hash = line.trim();
        if hash.is_empty() {
            continue;
        }
        match process_dup_hash(
            cfg, client, notifier, dup_state, torrents, library, &qb_index, hash, false,
        )
        .await
        {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => {
                let _ = qb_manager::jobs::enqueue_event(&cfg.runtime.job_dir, hash);
                warn!(hash = %hash, error = %format!("{e:#}"), "queue dup check failed");
            }
        }
    }
    if alerted > 0 {
        info!(alerted, "dup queue processed");
    }
    alerted
}

/// Returns Ok(true) if a new duplicate alert was sent.
#[allow(clippy::too_many_arguments)]
async fn process_dup_hash(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
    torrents: &[qb_manager::qb::Torrent],
    library: &LibraryIndex,
    qb_index: &std::collections::HashMap<String, Vec<(String, String)>>,
    hash: &str,
    force_notify: bool,
) -> Result<bool> {
    let t = match torrents
        .iter()
        .find(|x| x.hash.eq_ignore_ascii_case(hash) || x.hash.starts_with(hash))
        .cloned()
    {
        Some(t) => Some(t),
        None => client.torrent_by_hash(hash).await?,
    };
    let Some(t) = t else {
        warn!(%hash, "dup: torrent not found");
        return Ok(false);
    };
    let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
    let report = check_duplicate_indexed(
        cfg,
        &t.hash,
        &t.name,
        &host.to_string_lossy(),
        library,
        qb_index,
    );
    log_dup_report(&report);
    match report.status {
        DupStatus::Ok | DupStatus::NoCode => {
            dup_state.mark_seen(&t.hash);
            Ok(false)
        }
        DupStatus::Incomplete => Ok(false),
        DupStatus::Duplicate => {
            dup_state.mark_seen(&t.hash);
            let prev = dup_state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify {
                let queued = notifier
                    .notify_duplicate(
                        &report.hash,
                        &format_dup_telegram(
                            &report,
                            cfg.notify.telegram.language.eq_ignore_ascii_case("zh-cn"),
                        ),
                    )
                    .await;
                if queued {
                    dup_state.set(
                        &report.hash,
                        "alerted",
                        report.code.as_deref().unwrap_or(""),
                        &report.name,
                        &match_summary(&report),
                    );
                }
                Ok(queued)
            } else {
                Ok(false)
            }
        }
    }
}

/// Scan for newly added torrents and run duplicate check.
/// Returns number of new duplicate alerts.
async fn scan_new_torrents_dup(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
    torrents: &[qb_manager::qb::Torrent],
    library: &LibraryIndex,
) -> Result<usize> {
    if !cfg.dup_check.enabled || !cfg.dup_check.scan_new_in_daemon {
        return Ok(0);
    }
    let qb_index = build_qb_index(torrents, "", &cfg.rules.code_strip_patterns);

    // first run: seed seen set without alerting (avoid storm on restart)
    if !dup_state.seen_initialized() {
        let mut seeded = 0usize;
        for t in torrents
            .iter()
            .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        {
            dup_state.mark_seen(&t.hash);
            seeded += 1;
        }
        dup_state.initialize_seen();
        info!(
            n = seeded,
            "dup: seeded seen_hashes (no alerts on first scan)"
        );
        return Ok(0);
    }

    let mut alerted = 0usize;
    for t in torrents {
        if !cfg.tags_are_managed(&t.tags) {
            continue;
        }
        if dup_state.has_seen(&t.hash) {
            continue;
        }
        match process_dup_hash(
            cfg, client, notifier, dup_state, torrents, library, &qb_index, &t.hash, false,
        )
        .await
        {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => warn!(hash = %t.hash, error = %format!("{e:#}"), "dup new scan failed"),
        }
    }
    Ok(alerted)
}

struct CodecProbeCoordinator {
    sender: tokio::sync::mpsc::Sender<(String, String, Result<CheckReport>)>,
    receiver: tokio::sync::mpsc::Receiver<(String, String, Result<CheckReport>)>,
    pending: std::collections::HashSet<String>,
    disk_io: Arc<tokio::sync::Semaphore>,
    probe_limit: Arc<tokio::sync::Semaphore>,
}

impl CodecProbeCoordinator {
    fn new(cfg: &Config, disk_io: Arc<tokio::sync::Semaphore>) -> Self {
        let (sender, receiver) = tokio::sync::mpsc::channel(128);
        Self {
            sender,
            receiver,
            pending: std::collections::HashSet::new(),
            disk_io,
            probe_limit: Arc::new(tokio::sync::Semaphore::new(cfg.runtime.probe_concurrency)),
        }
    }

    fn drain(&mut self) -> std::collections::HashMap<String, (String, Result<CheckReport>)> {
        let mut reports = std::collections::HashMap::new();
        while let Ok((hash, key, report)) = self.receiver.try_recv() {
            self.pending.remove(&hash);
            reports.insert(hash, (key, report));
        }
        reports
    }

    fn schedule(&mut self, cfg: &Config, torrents: &[qb_manager::qb::Torrent], state: &CodecState) {
        if !cfg.codec_check.enabled {
            return;
        }
        for torrent in torrents
            .iter()
            .filter(|torrent| {
                torrent.progress >= 1.0
                    && !torrent.content_path.is_empty()
                    && cfg.tags_are_managed(&torrent.tags)
                    && (cfg.codec_check.scan_completed_in_daemon
                        || cfg.archive.enabled && is_archive_state(&torrent.state))
            })
            .filter(|torrent| {
                let key = torrent_check_key(cfg, torrent);
                !state.get(&torrent.hash).is_some_and(|entry| {
                    entry.check_key == key
                        || matches!(entry.status.as_str(), "ignored" | "deleted" | "alerted")
                })
            })
            .take(cfg.probe_batch_limit())
        {
            if !self.pending.insert(torrent.hash.clone()) {
                continue;
            }
            let cfg = cfg.clone();
            let torrent = torrent.clone();
            let sender = self.sender.clone();
            let disk_io = self.disk_io.clone();
            let probe_limit = self.probe_limit.clone();
            tokio::spawn(async move {
                let permits = async {
                    let disk = disk_io.acquire_owned().await.ok()?;
                    let probe = probe_limit.acquire_owned().await.ok()?;
                    Some((disk, probe))
                }
                .await;
                let key = torrent_check_key(&cfg, &torrent);
                let hash = torrent.hash.clone();
                let result = if let Some((_disk, _probe)) = permits {
                    let host = cfg.map_to_host(Path::new(&torrent.content_path));
                    tokio::task::spawn_blocking(move || {
                        check_path(&cfg, &host, &torrent.hash, &torrent.name)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(anyhow::anyhow!("codec probe task failed: {error}"))
                    })
                } else {
                    Err(anyhow::anyhow!("codec probe semaphore closed"))
                };
                let _ = sender.send((hash, key, result)).await;
            });
        }
    }
}

async fn probe_completed(
    cfg: &Config,
    torrents: &[qb_manager::qb::Torrent],
    state: &CodecState,
    disk_io: &Arc<tokio::sync::Semaphore>,
) -> std::collections::HashMap<String, (String, Result<CheckReport>)> {
    if !cfg.codec_check.enabled || !cfg.codec_check.scan_completed_in_daemon {
        return std::collections::HashMap::new();
    }
    let mut set = tokio::task::JoinSet::new();
    let probe_limit = Arc::new(tokio::sync::Semaphore::new(cfg.runtime.probe_concurrency));
    for torrent in torrents
        .iter()
        .filter(|torrent| {
            torrent.progress >= 1.0
                && !torrent.content_path.is_empty()
                && cfg.tags_are_managed(&torrent.tags)
        })
        .filter(|torrent| {
            let key = torrent_check_key(cfg, torrent);
            !state.get(&torrent.hash).is_some_and(|entry| {
                entry.check_key == key
                    || matches!(entry.status.as_str(), "ignored" | "deleted" | "alerted")
            })
        })
        .take(cfg.probe_batch_limit())
    {
        let key = torrent_check_key(cfg, torrent);
        let host = cfg.map_to_host(Path::new(&torrent.content_path));
        if !host.exists() {
            continue;
        }
        let cfg = cfg.clone();
        let torrent = torrent.clone();
        let permit = disk_io.clone();
        let probe_permit = probe_limit.clone();
        set.spawn(async move {
            let _permit = permit
                .acquire_owned()
                .await
                .expect("probe semaphore closed");
            let _probe_permit = probe_permit
                .acquire_owned()
                .await
                .expect("probe concurrency semaphore closed");
            let hash = torrent.hash.clone();
            let result = tokio::task::spawn_blocking(move || {
                check_path(&cfg, &host, &torrent.hash, &torrent.name)
            })
            .await
            .unwrap_or_else(|error| Err(anyhow::anyhow!("probe task failed: {error}")));
            (hash, key, result)
        });
    }
    let mut reports = std::collections::HashMap::new();
    while let Some(result) = set.join_next().await {
        if let Ok((hash, key, report)) = result {
            reports.insert(hash, (key, report));
        }
    }
    reports
}

#[allow(clippy::too_many_arguments)]
async fn poll_once(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    skip_small_state: &mut SkipSmallState,
    secs_since_dup_scan: &mut u64,
    snapshot: &mut qb_manager::snapshot::TorrentSnapshot,
    automation_state: &mut qb_manager::automation::TorrentAutomationState,
    automation_state_path: &Path,
    state: &qb_manager::state::StateStore,
    disk_io: &Arc<tokio::sync::Semaphore>,
    mut codec_probes: Option<&mut CodecProbeCoordinator>,
    library_cache: &mut LibraryIndexCache,
    archive_wake: Option<&tokio::sync::mpsc::Sender<()>>,
    maintenance: bool,
) -> Result<()> {
    snapshot.refresh(client).await?;
    let automation = qb_manager::automation::reconcile(
        cfg,
        client,
        snapshot,
        automation_state,
        automation_state_path,
    )
    .await?;
    if automation.snapshot_changed {
        // qB tag/force mutations must be visible before finished-hook and archive gates run.
        snapshot.refresh(client).await?;
    }
    if automation.tagged > 0 || automation.force_start_cleared > 0 {
        info!(
            tagged = automation.tagged,
            force_start_cleared = automation.force_start_cleared,
            "torrent automation applied"
        );
    }
    let torrents = snapshot.to_vec();
    let mut probe_results = if let Some(coordinator) = codec_probes.as_deref_mut() {
        let ready = coordinator.drain();
        coordinator.schedule(cfg, &torrents, codec_state);
        ready
    } else {
        std::collections::HashMap::new()
    };
    if maintenance {
        let live_hashes = torrents
            .iter()
            .map(|torrent| torrent.hash.as_str())
            .collect::<std::collections::HashSet<_>>();
        let state_now = u64::try_from(now_unix()).unwrap_or_default();
        let codec_pruned = codec_state.prune_stale(
            |hash| live_hashes.contains(hash),
            state_now,
            qb_manager::codec::STALE_CODEC_HISTORY_TTL_SECS,
            qb_manager::codec::STALE_CODEC_HISTORY_LIMIT,
        );
        let dup_pruned = dup_state.prune_stale(
            |hash| live_hashes.contains(hash),
            state_now,
            qb_manager::dup::STALE_DUP_HISTORY_TTL_SECS,
            qb_manager::dup::STALE_DUP_HISTORY_LIMIT,
        );
        let seen_pruned = dup_state.retain_live_seen(|hash| live_hashes.contains(hash));
        if codec_pruned > 0 || dup_pruned > 0 || seen_pruned > 0 {
            info!(
                codec_pruned,
                dup_pruned, seen_pruned, "pruned stale in-memory state"
            );
        }

        if let Some(wake) = archive_wake {
            let _ = wake.try_send(());
        } else {
            refresh_due_library_indexes(cfg).await?;
            if cfg.actions_enabled() {
                let recovered =
                    qb_manager::archive::reconcile_pending_async(cfg, &cfg.runtime.state_db)
                        .await?;
                if recovered > 0 {
                    info!(recovered, "reconciled pending archive jobs");
                }
            }
        }
    }

    if cfg.hooks.finished.enabled && !cfg.is_strict_dry_run() {
        qb_manager::hooks::import_inbox(&cfg.hooks.finished.inbox_dir, state)?;
        qb_manager::hooks::import_legacy_inbox(&cfg.paths.download_dir, state)?;
    }
    let event_jobs = state.pending_hook_events(32)?;
    let library = if cfg.dup_check.enabled
        && cfg.dup_check.check_library
        && (maintenance || !event_jobs.is_empty())
    {
        if cfg.uses_library_catalog() {
            let catalog = load_runtime_library_catalog(cfg)?;
            let codes = torrents
                .iter()
                .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
                .filter_map(|torrent| {
                    duplicate_candidate_code(cfg, &torrent.name, &torrent.content_path)
                })
                .collect::<Vec<_>>();
            build_targeted_cached_library_index(&catalog, state, &codes)?
        } else {
            let _permit = disk_io
                .acquire()
                .await
                .map_err(|_| anyhow::anyhow!("disk IO semaphore closed"))?;
            library_cache.snapshot(cfg, false)
        }
    } else {
        LibraryIndex::new()
    };

    // Process the durable, at-least-once completion events first. Missing torrent/path is
    // retryable because qB and bind mounts can lag behind the external-program hook.
    let qb_index = if event_jobs.is_empty() {
        std::collections::HashMap::new()
    } else {
        build_qb_index(&torrents, "", &cfg.rules.code_strip_patterns)
    };
    let mut codec_alerted = 0usize;
    let mut dup_alerted = 0usize;
    for event in event_jobs {
        let Some(torrent) = torrents
            .iter()
            .find(|torrent| torrent.hash.eq_ignore_ascii_case(&event.hash))
        else {
            state.retry_hook_event(
                &event,
                "torrent is not visible in qBittorrent yet",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        };
        if !cfg.tags_are_managed(&torrent.tags) {
            state.complete_hook_event(&event.id)?;
            continue;
        }
        // qB's external-program hook can race its Web API update. Do not turn a "finished"
        // filesystem event into a premature codec/duplicate result while bytes are still due.
        // Seeding states are intentionally accepted here: this gate is for read-only completion
        // analysis, not archive eligibility.
        if !is_download_complete(torrent) {
            state.retry_hook_event(
                &event,
                "download completion is not visible in qBittorrent yet",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        }
        if torrent.content_path.is_empty() {
            state.retry_hook_event(
                &event,
                "torrent content_path is not ready",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        }
        let mapped = cfg.map_to_host(Path::new(&torrent.content_path));
        if !mapped.exists() {
            state.retry_hook_event(
                &event,
                "mapped content path is not visible yet",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        }
        let codec = if cfg.codec_check.enabled {
            if codec_probes.is_some() {
                let key = torrent_check_key(cfg, torrent);
                if codec_state
                    .get(&torrent.hash)
                    .is_some_and(|entry| entry.check_key == key)
                {
                    Ok(false)
                } else {
                    match probe_results.remove(&torrent.hash) {
                        Some((result_key, Ok(report))) if result_key == key => {
                            log_report(&report);
                            apply_codec_report(notifier, codec_state, torrent, key, report, false)
                                .await
                        }
                        Some((_, Err(error))) => Err(error),
                        _ => Err(anyhow::anyhow!(
                            "background codec verification is still pending"
                        )),
                    }
                }
            } else {
                process_codec_hash(cfg, client, notifier, codec_state, &event.hash, false).await
            }
        } else {
            Ok(false)
        };
        let duplicate = if cfg.dup_check.enabled {
            process_dup_hash(
                cfg,
                client,
                notifier,
                dup_state,
                &torrents,
                &library,
                &qb_index,
                &event.hash,
                false,
            )
            .await
        } else {
            Ok(false)
        };
        match (codec, duplicate) {
            (Ok(codec_sent), Ok(dup_sent)) => {
                codec_alerted += usize::from(codec_sent);
                dup_alerted += usize::from(dup_sent);
                state.complete_hook_event(&event.id)?;
            }
            (codec, duplicate) => {
                state.retry_hook_event(
                    &event,
                    &format!("codec={:?}; duplicate={:?}", codec.err(), duplicate.err()),
                    cfg.hooks.finished.max_attempts,
                )?;
            }
        }
    }

    if !maintenance {
        codec_state.save_if_dirty(&cfg.codec_check.state_file)?;
        dup_state.save_if_dirty(&cfg.dup_check.state_file)?;
        return Ok(());
    }

    // Import deprecated single-file queues during the v0.1 compatibility window.
    codec_alerted += drain_codec_queue(cfg, client, notifier, codec_state).await;
    dup_alerted += drain_dup_queue(cfg, client, notifier, dup_state, &torrents, &library).await;

    // new-torrent dup scan if interval elapsed
    if cfg.dup_check.enabled
        && cfg.dup_check.scan_new_in_daemon
        && *secs_since_dup_scan >= cfg.dup_check.new_torrent_scan_secs
    {
        match scan_new_torrents_dup(cfg, client, notifier, dup_state, &torrents, &library).await {
            Ok(n) => dup_alerted += n,
            Err(e) => warn!(error = %format!("{e:#}"), "dup scan in poll_once failed"),
        }
        *secs_since_dup_scan = 0;
    }

    // Download-time: priority=0 for small files (no Telegram). Archive delete_small_files kept.
    let skip_small_n = match skip_small_files_in_active(cfg, client, &torrents, skip_small_state)
        .await
    {
        Ok((n, state_changed)) => {
            if state_changed {
                let _ = skip_small_state.save(&cfg.runtime.job_dir.join("skip-small-state.json"));
            }
            n
        }
        Err(e) => {
            warn!(error = %format!("{e:#}"), "skip_small_files failed");
            0
        }
    };

    let mut archived = 0usize;
    let mut dead = 0usize;
    let now = now_unix();
    let observation_started = if cfg.is_strict_dry_run() {
        std::collections::HashMap::new()
    } else {
        let max_gap_secs = max_observation_gap_secs(cfg);
        let updates = torrents
            .iter()
            .map(|torrent| {
                let signal = cfg
                    .tags_are_managed(&torrent.tags)
                    .then(|| classify_dead_signal(torrent, &cfg.dead_torrent))
                    .flatten();
                qb_manager::state::TorrentObservationUpdate {
                    hash: torrent.hash.clone(),
                    reason: signal
                        .as_ref()
                        .map(|value| value.reason.as_str().to_string()),
                    progress: torrent.progress,
                    amount_left: torrent.amount_left,
                    state: torrent.state.clone(),
                    now,
                    threshold_secs: signal.as_ref().map_or(0, |value| value.threshold_secs),
                    max_gap_secs,
                }
            })
            .collect::<Vec<_>>();
        state.reconcile_torrent_observations(&updates)?
    };
    let mut dead_lines: Vec<String> = Vec::new();
    if codec_probes.is_none() {
        probe_results = probe_completed(cfg, &torrents, codec_state, disk_io).await;
    }

    // drop alerted entries for torrents no longer present (except ignored/deleted keep optional)
    // keep state history; no prune needed for small sets

    for mut t in torrents {
        // 1) Archive completed + seeding stopped by qB
        let host_path = cfg.map_to_host(std::path::Path::new(&t.content_path));
        if cfg.archive.enabled
            && cfg.tags_are_managed(&t.tags)
            && is_eligible(&t, &cfg.paths.download_dir, &host_path)
        {
            if let Some(job) = state.archive_job(&t.hash)? {
                if matches!(job.state.as_str(), "cancelled" | "completed") {
                    info!(hash = %t.hash, "archive job is terminal; skip automatic reprocessing");
                    continue;
                }
                if job.state != "planned" || job.next_attempt > now {
                    info!(
                        hash = %t.hash,
                        state = %job.state,
                        next_attempt = job.next_attempt,
                        "archive job is owned by recovery or waiting for backoff"
                    );
                    continue;
                }
            }
            t.content_path = host_path.to_string_lossy().into_owned();
            let (catalog, target_library, route_source, route_digest) =
                match resolve_archive_route(cfg, state, &t.hash) {
                    Ok(route) => route,
                    Err(error) => {
                        let message = format!("{error:#}");
                        error!(hash = %t.hash, error = %message, "archive route is unavailable");
                        notifier
                            .notify_archive_error(&t.hash, &t.name, &message)
                            .await;
                        continue;
                    }
                };
            let previous_health = state.library_snapshot_status(&target_library.id)?;
            match check_one_library(&target_library, false) {
                Ok(detail) => {
                    let notification = library_health_notification(
                        previous_health
                            .as_ref()
                            .map(|status| status.health_state.as_str()),
                        "healthy",
                    );
                    state.set_library_health_status(
                        &target_library.id,
                        "healthy",
                        Some(&detail),
                    )?;
                    if let (LibraryHealthNotification::Recovered, Some(previous)) =
                        (notification, previous_health.as_ref())
                    {
                        let episode = previous.health_checked_at.unwrap_or_default().to_string();
                        notifier
                            .notify_library_recovered(
                                &target_library.id,
                                &target_library.name,
                                library_kind_name(target_library.kind()),
                                &episode,
                            )
                            .await;
                    }
                }
                Err(error) => {
                    let detail = format!("{error:#}");
                    state.set_library_health_status(
                        &target_library.id,
                        "offline",
                        Some(&detail),
                    )?;
                    // Always enqueue against the stable health-episode key. This covers an
                    // index refresh noticing the outage before an archive does, while the
                    // durable outbox still de-duplicates repeated archive passes.
                    let episode = state
                        .library_snapshot_status(&target_library.id)?
                        .and_then(|status| status.health_checked_at)
                        .unwrap_or(now)
                        .to_string();
                    notifier
                        .notify_library_waiting(
                            &target_library.id,
                            &target_library.name,
                            library_kind_name(target_library.kind()),
                            &detail,
                            &episode,
                        )
                        .await;
                    warn!(
                        hash = %t.hash,
                        library = %target_library.id,
                        error = %detail,
                        "archive waits for selected library; torrent remains attached"
                    );
                    continue;
                }
            }
            info!(
                hash = %t.hash,
                name = %t.name,
                ratio = t.ratio,
                state = %t.state,
                content_path = %t.content_path,
                library = %target_library.id,
                route = %route_source,
                "archive eligible"
            );

            // codec check before archive (files still on disk)
            let mut codec_ok_for_faststart = !cfg.codec_check.enabled;
            if cfg.codec_check.enabled {
                let key = torrent_check_key(cfg, &t);
                if let Some(cached) = codec_state.get(&t.hash).filter(|e| e.check_key == key) {
                    codec_ok_for_faststart = cached.status == "ok";
                } else {
                    let checked = match probe_results.remove(&t.hash) {
                        Some((result_key, result)) if result_key == key => result,
                        Some(_) if codec_probes.is_some() => {
                            info!(hash = %t.hash, "archive waits for a current background codec result");
                            continue;
                        }
                        None if codec_probes.is_some() => {
                            info!(hash = %t.hash, "archive waits for background codec verification");
                            continue;
                        }
                        _ => {
                            check_path(cfg, std::path::Path::new(&t.content_path), &t.hash, &t.name)
                        }
                    };
                    match checked {
                        Ok(report) => {
                            log_report(&report);
                            codec_ok_for_faststart = report.status == CheckStatus::Ok;
                            if report.status == CheckStatus::Ok
                                || report.status == CheckStatus::NoMedia
                            {
                                codec_state.set_checked(
                                    &t.hash,
                                    if report.status == CheckStatus::Ok {
                                        "ok"
                                    } else {
                                        "no_media"
                                    },
                                    &t.name,
                                    &t.content_path,
                                    "",
                                    key.clone(),
                                );
                            }
                            if report.status == CheckStatus::Incompatible {
                                let prev = codec_state.get(&t.hash).map(|e| e.status.clone());
                                if prev.as_deref() != Some("ignored")
                                    && prev.as_deref() != Some("deleted")
                                    && prev.as_deref() != Some("alerted")
                                {
                                    let queued = notifier
                                        .notify_codec_incompatible(
                                            &t.hash,
                                            &format_telegram_alert(&report),
                                        )
                                        .await;
                                    if queued {
                                        codec_state.set(
                                            &t.hash,
                                            "alerted",
                                            &t.name,
                                            &t.content_path,
                                            &bad_summary(&report),
                                        );
                                        codec_alerted += 1;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            warn!(hash = %t.hash, error = %format!("{e:#}"), "codec check failed")
                        }
                    }
                }
            }

            if cfg.is_observe() {
                info!(hash = %t.hash, "observe: archive plan accepted without mutation");
                continue;
            }
            let archive_result: Result<Option<PathBuf>> = if let Some(wake) = archive_wake {
                qb_manager::archive::enqueue_archive_to_library(
                    cfg,
                    state,
                    client,
                    &t,
                    codec_ok_for_faststart,
                    &target_library,
                    catalog.revision,
                    &route_digest,
                    &route_source,
                )
                .await
                .map(|job| {
                    let _ = wake.try_send(());
                    info!(hash = %job.hash, job = %job.id, "archive plan durably enqueued");
                    None
                })
            } else {
                let _disk_permit = disk_io
                    .acquire()
                    .await
                    .map_err(|_| anyhow::anyhow!("disk IO semaphore closed"))?;
                qb_manager::archive::archive_torrent_to_library(
                    cfg,
                    state,
                    client,
                    &t,
                    codec_ok_for_faststart,
                    &target_library,
                    catalog.revision,
                    &route_digest,
                    &route_source,
                )
                .await
                .map(Some)
            };
            match archive_result {
                Ok(Some(destination)) => {
                    archived += 1;
                    library_cache.mark_dirty();
                    if let Some(relative) = destination
                        .strip_prefix(target_library.root())
                        .ok()
                        .and_then(|path| path.to_str())
                    {
                        let name = destination
                            .file_name()
                            .map(|value| value.to_string_lossy().into_owned())
                            .unwrap_or_else(|| t.name.clone());
                        let entry = make_library_index_entry(
                            cfg,
                            &target_library.id,
                            &name,
                            relative,
                            "directory",
                            None,
                        );
                        let _ = state.upsert_library_index_entry(&entry);
                    }
                    notifier
                        .notify_archive_success_in_library(
                            &t.hash,
                            &t.name,
                            &destination.display().to_string(),
                            &format!("{} ({})", target_library.name, target_library.id),
                            library_kind_name(target_library.kind()),
                            if target_library.kind() == LibraryKind::RcloneMount {
                                "remote marker + size manifest"
                            } else {
                                "filesystem commit + layout"
                            },
                        )
                        .await;
                }
                Ok(None) => archived += 1,
                Err(error) => {
                    let message = format!("{error:#}");
                    if let Some(job) = state
                        .archive_job(&t.hash)?
                        .filter(|job| !matches!(job.state.as_str(), "cancelled" | "completed"))
                    {
                        let exponent = job.attempts.min(6);
                        let delay = 30_i64.saturating_mul(1_i64 << exponent).min(30 * 60);
                        if let Err(schedule_error) =
                            state.schedule_archive_retry(&t.hash, &message, delay)
                        {
                            warn!(
                                hash = %t.hash,
                                error = %format!("{schedule_error:#}"),
                                "failed to persist archive retry"
                            );
                        }
                    }
                    error!(hash = %t.hash, error = %message, "archive transaction failed");
                    notifier
                        .notify_archive_error_in_library(
                            &t.hash,
                            &t.name,
                            &format!("{} ({})", target_library.name, target_library.id),
                            library_kind_name(target_library.kind()),
                            &message,
                        )
                        .await;
                }
            }
            continue;
        }

        // 2) Codec check for completed downloads still in qB
        if cfg.codec_check.enabled
            && cfg.codec_check.scan_completed_in_daemon
            && t.progress >= 1.0
            && !t.content_path.is_empty()
            && cfg.tags_are_managed(&t.tags)
        {
            let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
            if host.exists() {
                let check_key = torrent_check_key(cfg, &t);
                let prev = codec_state.get(&t.hash).map(|e| e.status.clone());
                let skip = matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                ) || codec_state
                    .get(&t.hash)
                    .is_some_and(|e| e.check_key == check_key);
                if !skip {
                    let checked = match probe_results.remove(&t.hash) {
                        Some((result_key, result)) if result_key == check_key => result,
                        Some(_) | None if codec_probes.is_some() => continue,
                        _ => check_path(cfg, &host, &t.hash, &t.name),
                    };
                    match checked {
                        Ok(report) => {
                            if report.status == CheckStatus::Incompatible {
                                log_report(&report);
                                let queued = notifier
                                    .notify_codec_incompatible(
                                        &t.hash,
                                        &format_telegram_alert(&report),
                                    )
                                    .await;
                                if queued {
                                    codec_state.set_checked(
                                        &t.hash,
                                        "alerted",
                                        &t.name,
                                        &host.to_string_lossy(),
                                        &bad_summary(&report),
                                        check_key.clone(),
                                    );
                                    codec_alerted += 1;
                                }
                            } else if report.status == CheckStatus::Ok {
                                codec_state.set_checked(
                                    &t.hash,
                                    "ok",
                                    &t.name,
                                    &host.to_string_lossy(),
                                    "",
                                    check_key.clone(),
                                );
                            } else {
                                codec_state.set_checked(
                                    &t.hash,
                                    "no_media",
                                    &t.name,
                                    &host.to_string_lossy(),
                                    "",
                                    check_key.clone(),
                                );
                            }
                        }
                        Err(e) => {
                            warn!(hash = %t.hash, error = %format!("{e:#}"), "codec scan failed")
                        }
                    }
                }
            }
        }

        // 3) Dead torrent handling. A candidate must remain continuously unhealthy for the
        // configured window; added_on is never used as a deletion shortcut.
        if cfg.tags_are_managed(&t.tags) {
            let Some(signal) = classify_dead_signal(&t, &cfg.dead_torrent) else {
                continue;
            };
            let Some(episode_started_at) = observation_started.get(&t.hash).copied() else {
                continue;
            };
            if !path_ok_for_dead(&t, cfg) {
                continue;
            }

            dead += 1;
            info!(
                hash = %t.hash,
                reason = signal.reason.as_str(),
                state = %t.state,
                progress = t.progress,
                "dead torrent continuous threshold reached"
            );
            let line = format!(
                "{} | {} | prog={:.3} | state={} | hash={}",
                signal.reason.as_str(),
                truncate(&t.name, 80),
                t.progress,
                t.state,
                qb_manager::qb::short_hash(&t.hash)
            );

            if cfg.dead_torrent.action != DeadTorrentAction::AutoDelete {
                notifier
                    .notify_dead_candidate(
                        &t.hash,
                        episode_started_at,
                        &t.name,
                        &line,
                        cfg.dead_torrent.action == DeadTorrentAction::TelegramConfirm,
                    )
                    .await;
                info!(
                    hash = %t.hash,
                    action = ?cfg.dead_torrent.action,
                    "dead torrent candidate retained for review"
                );
                continue;
            }

            if cfg.is_observe() {
                info!(hash = %t.hash, "observe: would auto-delete dead torrent after audit");
                continue;
            }

            // The polling snapshot may be minutes old by the time a destructive action is
            // reached. Refresh and re-authorize every safety boundary immediately before the
            // audit/delete pair; a removed tag, recovered torrent, changed reason, or unsafe path
            // cancels the episode instead of deleting from stale state.
            let live = match client.torrent_by_hash(&t.hash).await {
                Ok(Some(live)) => live,
                Ok(None) => {
                    state.clear_observations(&t.hash)?;
                    info!(hash = %t.hash, "dead delete cancelled: torrent is no longer present");
                    continue;
                }
                Err(error) => {
                    warn!(
                        hash = %t.hash,
                        error = %format!("{error:#}"),
                        "dead delete blocked: live qBittorrent refresh failed"
                    );
                    continue;
                }
            };
            let live_signal = match authorize_live_dead_delete(&t.hash, signal.reason, &live, cfg) {
                Ok(signal) => signal,
                Err(error) => {
                    state.clear_observations(&t.hash)?;
                    info!(
                        hash = %t.hash,
                        error = %format!("{error:#}"),
                        "dead delete cancelled by final live safety check"
                    );
                    continue;
                }
            };
            let live_started_at = state.observe_condition(
                &live.hash,
                live_signal.reason.as_str(),
                true,
                live.progress,
                live.amount_left,
                &live.state,
                now_unix(),
                live_signal.threshold_secs,
                max_observation_gap_secs(cfg),
            )?;
            if live_started_at.is_none() {
                info!(hash = %live.hash, "dead delete cancelled: continuous threshold is no longer satisfied");
                continue;
            }
            let delete_line = format!(
                "{} | {} | prog={:.3} | state={} | hash={}",
                live_signal.reason.as_str(),
                truncate(&live.name, 80),
                live.progress,
                live.state,
                qb_manager::qb::short_hash(&live.hash)
            );
            // A metadata-less torrent has no canonical content_path to authorize. Removing its
            // qBittorrent entry is safe, but deleteFiles must stay false until a concrete path can
            // be proven inside download_dir.
            let delete_files = cfg.dead_torrent.delete_files && !live.content_path.is_empty();
            if cfg.dead_torrent.delete_files && !delete_files {
                info!(hash = %live.hash, "dead torrent has no verifiable content path; removing qBittorrent entry without deleteFiles");
            }
            let mut record = build_record(
                &live,
                live_signal.reason,
                &live_signal.detail,
                delete_files,
                false,
                now_unix(),
            );
            if let Err(error) = append_audit(&cfg.dead_torrent.audit_log, &record) {
                let message = format!("{error:#}");
                error!(
                    hash = %live.hash,
                    error = %message,
                    "audit log failed; skip delete to avoid unlogged removal"
                );
                notifier
                    .notify_archive_error(
                        &live.hash,
                        &live.name,
                        &format!("audit failed: {message}"),
                    )
                    .await;
                continue;
            }
            if let Err(error) = client.delete_torrent(&live.hash, delete_files, false).await {
                let message = format!("{error:#}");
                record.set_phase("delete_failed", now_unix());
                let _ = append_audit(&cfg.dead_torrent.audit_log, &record);
                error!(hash = %live.hash, error = %message, "dead torrent delete failed");
                notifier
                    .notify_archive_error(
                        &live.hash,
                        &live.name,
                        &format!("dead delete failed: {message}"),
                    )
                    .await;
                continue;
            }
            record.set_phase("delete_completed", now_unix());
            if let Err(error) = append_audit(&cfg.dead_torrent.audit_log, &record) {
                error!(hash = %live.hash, error = %error, "dead delete completion audit failed");
                notifier
                    .notify_archive_error(
                        &live.hash,
                        &live.name,
                        &format!("delete completed but completion audit failed: {error:#}"),
                    )
                    .await;
            }
            state.clear_observations(&live.hash)?;
            info!(hash = %live.hash, reason = live_signal.reason.as_str(), "dead torrent removed");
            if notifier.batch_dead {
                dead_lines.push(delete_line);
            } else {
                notifier.notify_dead_one(&delete_line).await;
            }
        }
    }

    if !dead_lines.is_empty() {
        notifier.notify_dead_batch(&dead_lines).await;
    }

    if archived == 0 && dead == 0 && codec_alerted == 0 && dup_alerted == 0 && skip_small_n == 0 {
        info!("no archive/dead/codec/dup/skip_small work");
    } else {
        info!(
            archived,
            dead, codec_alerted, dup_alerted, skip_small_n, "poll done"
        );
    }
    codec_state.save_if_dirty(&cfg.codec_check.state_file)?;
    dup_state.save_if_dirty(&cfg.dup_check.state_file)?;
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    type CapturedRequests = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    fn spawn_read_only_qb_server() -> (String, CapturedRequests, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = requests.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0_u8; 4096];
                let count = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..count]);
                captured
                    .lock()
                    .unwrap()
                    .push(request.lines().next().unwrap_or_default().to_string());
                let body = if request.contains("/api/v2/app/version") {
                    "5.2.3"
                } else {
                    "[]"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        (endpoint, requests, server)
    }

    fn local_library(root: PathBuf) -> Library {
        Library {
            id: "local-test".to_string(),
            name: "Local test".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
            backend: LibraryBackend::Local { root },
        }
    }

    #[test]
    fn library_health_notifications_only_follow_state_transitions() {
        assert_eq!(
            library_health_notification(None, "offline"),
            LibraryHealthNotification::Waiting
        );
        assert_eq!(
            library_health_notification(Some("healthy"), "offline"),
            LibraryHealthNotification::Waiting
        );
        assert_eq!(
            library_health_notification(Some("unknown"), "offline"),
            LibraryHealthNotification::Waiting
        );
        assert_eq!(
            library_health_notification(Some("offline"), "offline"),
            LibraryHealthNotification::None
        );
        assert_eq!(
            library_health_notification(Some("offline"), "healthy"),
            LibraryHealthNotification::Recovered
        );
        assert_eq!(
            library_health_notification(Some("healthy"), "healthy"),
            LibraryHealthNotification::None
        );
    }

    #[test]
    fn torrent_lifecycle_distinguishes_seeding_from_archive_ready() {
        assert_eq!(
            torrent_lifecycle(0.80, 20, "stalledDL"),
            TorrentLifecycle::Downloading
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "uploading"),
            TorrentLifecycle::Seeding
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "stalledUP"),
            TorrentLifecycle::Seeding
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "stoppedUP"),
            TorrentLifecycle::ArchiveReady
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "pausedUP"),
            TorrentLifecycle::ArchiveReady
        );
        assert_eq!(
            torrent_lifecycle(1.0, 1, "stoppedUP"),
            TorrentLifecycle::Downloading
        );
    }

    #[test]
    fn local_library_check_requires_a_canonical_real_directory() {
        let root = tempfile::tempdir().unwrap();
        let library = local_library(root.path().to_path_buf());
        assert!(check_one_library(&library, false).is_ok());

        let noncanonical = root.path().join("child/..");
        std::fs::create_dir(root.path().join("child")).unwrap();
        let error = check_one_library(&local_library(noncanonical), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("must already be canonical"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn local_library_check_rejects_a_symlink_root() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let link = root.path().join("library-link");
        symlink(root.path(), &link).unwrap();
        let error = check_one_library(&local_library(link), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("must not be a symlink"), "{error}");
    }

    #[test]
    fn torrent_assignment_rejects_archive_targets_after_detach() {
        let root = tempfile::tempdir().unwrap();
        let state = qb_manager::state::StateStore::open(&root.path().join("state.db")).unwrap();
        let hash = "a".repeat(40);
        let assignments = [qb_manager::state::TorrentLibraryAssignmentUpsert {
            hash: hash.clone(),
            library_id: "local-main".to_string(),
            assignment_epoch: 0,
            name_snapshot: Some("example".to_string()),
        }];

        state.set_torrent_library_assignments(&assignments).unwrap();
        state
            .create_archive_job(&qb_manager::state::ArchiveJobRecord {
                id: "job-test".to_string(),
                hash: hash.clone(),
                state: "planned".to_string(),
                source: "/downloads/example".to_string(),
                destination: "/library/example".to_string(),
                staging: "/library/.qb-manager.part.job-test".to_string(),
                manifest_json: "{}".to_string(),
                codec_ok: false,
                last_error: None,
                library_id: "local-main".to_string(),
                library_kind: "local".to_string(),
                catalog_revision: 1,
                catalog_digest: "digest".to_string(),
                route_source: "assignment".to_string(),
                target_snapshot_json: "{}".to_string(),
                attempts: 0,
                next_attempt: 0,
            })
            .unwrap();

        state.set_torrent_library_assignments(&assignments).unwrap();
        assert!(state
            .claim_archive_detach(&hash, "local-main", "digest", "assignment", 0)
            .unwrap());
        assert!(state
            .transition_archive_state(
                &hash,
                qb_manager::state::ArchiveJobState::Detaching,
                qb_manager::state::ArchiveJobState::Detached,
            )
            .unwrap());
        let error = state
            .set_torrent_library_assignments(&assignments)
            .unwrap_err();
        assert!(error.to_string().contains(&hash));
        assert!(error.to_string().contains("state detached"));
        assert!(error.to_string().contains("target is immutable"));
    }

    #[test]
    fn parses_intent_based_commands() {
        let cli = Cli::try_parse_from(["qb", "find", "SSIS", "--source", "library"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Find {
                source: SearchSource::Library,
                ..
            })
        ));
        let cli = Cli::try_parse_from(["qb", "check", "abc123", "--only", "duplicate"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Check {
                only: Some(CheckKind::Duplicate),
                ..
            })
        ));
        let cli = Cli::try_parse_from(["qb", "optimize", "/tmp/video.mp4", "--dry-run"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Optimize { dry_run: true, .. })
        ));
        let cli = Cli::try_parse_from(["qb", "run", "--once", "--dry-run"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Run {
                once: true,
                dry_run: true
            })
        ));
        let cli = Cli::try_parse_from(["qb", "jobs", "list", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Jobs {
                command: JobsCommand::List { json: true }
            })
        ));
        let cli = Cli::try_parse_from(["qb", "lib", "use", "cloud-main", "--all"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Lib {
                command: LibCommand::Use { all: true, .. }
            })
        ));
        let cli = Cli::try_parse_from([
            "qb",
            "lib",
            "assign",
            "cloud-main",
            "0123456789ab",
            "abcdef012345",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Lib {
                command: LibCommand::Assign { torrents, .. }
            }) if torrents.len() == 2
        ));
        let cli =
            Cli::try_parse_from(["qb", "set", "safety.auto_tag_new_torrents", "true"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Set { args, json: false })
                if args == ["safety.auto_tag_new_torrents", "true"]
        ));
        let cli = Cli::try_parse_from(["qb", "set", "ls", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Set { args, json: true }) if args == ["ls"]
        ));
    }

    #[test]
    fn combined_check_exit_code_prefers_findings() {
        assert_eq!(combine_check_codes(0, 0), 0);
        assert_eq!(combine_check_codes(3, 3), 3);
        assert_eq!(combine_check_codes(3, 2), 2);
        assert_eq!(combine_check_codes(1, 2), 1);
    }

    #[tokio::test]
    async fn pure_dry_run_does_not_create_local_state() {
        let (endpoint, requests, server) = spawn_read_only_qb_server();

        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        let state_db = root.path().join("state/state.db");
        let job_dir = root.path().join("jobs");
        let hook_dir = root.path().join("downloads/.qb-manager/inbox");
        std::fs::create_dir(root.path().join("downloads")).unwrap();
        std::fs::create_dir(root.path().join("library")).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\nhooks:\n  finished:\n    inbox_dir: {}\n",
                root.path().join("downloads").display(),
                root.path().join("library").display(),
                state_db.display(),
                job_dir.display(),
                hook_dir.display(),
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();

        run_once_dry(&config).await.unwrap();
        server.join().unwrap();

        assert!(!state_db.exists());
        assert!(!job_dir.exists());
        assert!(!hook_dir.exists());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }

    #[tokio::test]
    async fn version_two_pure_dry_run_never_touches_catalog_lock_or_runtime_paths() {
        let (endpoint, requests, server) = spawn_read_only_qb_server();
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let library_root = root.path().join("library");
        let catalog_dir = root.path().join("catalog");
        let catalog_path = catalog_dir.join("libraries.yaml");
        let config_path = root.path().join("config.yaml");
        let state_db = root.path().join("state/state.db");
        let job_dir = root.path().join("jobs");
        let hook_dir = root.path().join("downloads/.qb-manager/inbox");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&library_root).unwrap();
        std::fs::create_dir_all(&catalog_dir).unwrap();
        let catalog = LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: "local-main".to_string(),
            libraries: vec![Library {
                id: "local-main".to_string(),
                name: "Local".to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                backend: LibraryBackend::Local { root: library_root },
            }],
        };
        std::fs::write(&catalog_path, serde_yaml::to_string(&catalog).unwrap()).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\nhooks:\n  finished:\n    inbox_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                state_db.display(),
                job_dir.display(),
                hook_dir.display(),
            ),
        )
        .unwrap();
        let config_before = std::fs::read(&config_path).unwrap();
        let catalog_before = std::fs::read(&catalog_path).unwrap();
        let store = CatalogStore::new(&catalog_path);
        assert!(!store.lock_path().exists());
        let config = Config::load(&config_path).unwrap();

        run_once_dry(&config).await.unwrap();
        server.join().unwrap();

        assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
        assert_eq!(std::fs::read(&catalog_path).unwrap(), catalog_before);
        assert!(!store.lock_path().exists());
        assert!(!state_db.exists());
        assert!(!state_db.parent().unwrap().exists());
        assert!(!job_dir.exists());
        assert!(!hook_dir.exists());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }

    #[test]
    fn route_epoch_preserves_then_invalidates_per_torrent_assignment() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        std::fs::create_dir(&downloads).unwrap();
        let catalog_path = root.path().join("libraries.yaml");
        let state_path = root.path().join("state.db");
        let config_path = root.path().join("config.yaml");
        let libraries = ["local-a", "local-b", "local-c"]
            .into_iter()
            .map(|id| Library {
                id: id.to_string(),
                name: id.to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: 1800,
                backend: LibraryBackend::Local {
                    root: root.path().join(id),
                },
            })
            .collect();
        let catalog = LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: "local-a".to_string(),
            libraries,
        };
        let store = CatalogStore::new(&catalog_path);
        store.create(&catalog, &downloads).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                state_path.display(),
                root.path().join("jobs").display(),
            ),
        )
        .unwrap();
        let cfg = Config::load(&config_path).unwrap();
        let state = qb_manager::state::StateStore::open(&state_path).unwrap();
        let hash = "a".repeat(40);
        state
            .set_torrent_library_assignment(&hash, "local-b", 0, Some("example"))
            .unwrap();

        let (_, target, source, _) = resolve_archive_route(&cfg, &state, &hash).unwrap();
        assert_eq!(target.id, "local-b");
        assert_eq!(source, "assignment");

        store
            .update(&downloads, |catalog| {
                catalog.active_library = "local-c".to_string();
                Ok(())
            })
            .unwrap();
        let (_, target, source, _) = resolve_archive_route(&cfg, &state, &hash).unwrap();
        assert_eq!(target.id, "local-b");
        assert_eq!(source, "assignment");

        store
            .update(&downloads, |catalog| {
                catalog.assignment_epoch += 1;
                Ok(())
            })
            .unwrap();
        let (_, target, source, _) = resolve_archive_route(&cfg, &state, &hash).unwrap();
        assert_eq!(target.id, "local-c");
        assert_eq!(source, "global");
    }

    #[test]
    fn guarded_library_mutations_serialize_assignment_and_recheck_unfinished_jobs() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let local_a = root.path().join("local-a");
        let local_b = root.path().join("local-b");
        std::fs::create_dir(&downloads).unwrap();
        std::fs::create_dir(&local_a).unwrap();
        std::fs::create_dir(&local_b).unwrap();
        let catalog_path = root.path().join("libraries.yaml");
        let state_path = root.path().join("state.db");
        let config_path = root.path().join("config.yaml");
        let catalog = LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: "local-a".to_string(),
            libraries: vec![
                Library {
                    id: "local-a".to_string(),
                    name: "Local A".to_string(),
                    enabled: true,
                    archive_enabled: true,
                    index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                    backend: LibraryBackend::Local { root: local_a },
                },
                Library {
                    id: "local-b".to_string(),
                    name: "Local B".to_string(),
                    enabled: true,
                    archive_enabled: true,
                    index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                    backend: LibraryBackend::Local {
                        root: local_b.clone(),
                    },
                },
            ],
        };
        let store = CatalogStore::new(&catalog_path);
        store.create(&catalog, &downloads).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                state_path.display(),
                root.path().join("jobs").display(),
            ),
        )
        .unwrap();
        let cfg = Config::load(&config_path).unwrap();
        qb_manager::state::StateStore::open(&state_path).unwrap();

        // Hold the same shared catalog lock used by `qb lib assign`, but pause immediately before
        // its SQLite write. A delete/disable guard must wait for this lock and then observe the
        // newly committed assignment instead of checking SQLite before acquiring its own lock.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let assignment_store = store.clone();
        let assignment_downloads = downloads.clone();
        let assignment_state_path = state_path.clone();
        let assignment_hash = "a".repeat(40);
        let assignment_hash_for_thread = assignment_hash.clone();
        let assignment = std::thread::spawn(move || {
            let state =
                qb_manager::state::StateStore::open(&assignment_state_path).expect("open state");
            assignment_store.with_locked_catalog(&assignment_downloads, |catalog| {
                let library = catalog.find("local-b").context("local-b must exist")?;
                if !library.enabled || !library.archive_enabled {
                    bail!("local-b is not assignable");
                }
                locked_tx.send(()).expect("announce shared lock");
                continue_rx.recv().expect("continue assignment");
                state.set_torrent_library_assignment(
                    &assignment_hash_for_thread,
                    "local-b",
                    catalog.assignment_epoch,
                    Some("example"),
                )
            })
        });
        locked_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();

        let delete_store = store.clone();
        let delete_cfg = cfg.clone();
        let (delete_started_tx, delete_started_rx) = std::sync::mpsc::channel();
        let delete = std::thread::spawn(move || {
            delete_started_tx.send(()).unwrap();
            guarded_library_update(
                &delete_cfg,
                &delete_store,
                "local-b",
                LibraryMutationGuard::Unreferenced,
                |catalog| {
                    catalog.libraries.retain(|library| library.id != "local-b");
                    Ok(())
                },
            )
        });
        delete_started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let delete_was_blocked = !delete.is_finished();
        continue_tx.send(()).unwrap();
        assignment.join().unwrap().unwrap();
        let delete_error = delete.join().unwrap().unwrap_err().to_string();

        assert!(
            delete_was_blocked,
            "exclusive catalog update bypassed a shared assignment lock"
        );
        assert!(
            delete_error.contains("per-torrent assignments"),
            "{delete_error}"
        );
        assert!(store.load(&downloads).unwrap().find("local-b").is_some());
        let state = qb_manager::state::StateStore::open(&state_path).unwrap();
        assert_eq!(
            state
                .torrent_library_assignment(&assignment_hash)
                .unwrap()
                .unwrap()
                .library_id,
            "local-b"
        );

        state
            .create_archive_job(&qb_manager::state::ArchiveJobRecord {
                id: "job-edit-guard".to_string(),
                hash: "b".repeat(40),
                state: "planned".to_string(),
                source: downloads.join("example").display().to_string(),
                destination: local_b.join("example").display().to_string(),
                staging: local_b
                    .join(".qb-manager.part.job-edit-guard")
                    .display()
                    .to_string(),
                manifest_json: "{}".to_string(),
                codec_ok: false,
                last_error: None,
                library_id: "local-b".to_string(),
                library_kind: "local".to_string(),
                catalog_revision: 1,
                catalog_digest: "digest".to_string(),
                route_source: "assignment".to_string(),
                target_snapshot_json: "{}".to_string(),
                attempts: 0,
                next_attempt: 0,
            })
            .unwrap();
        let replacement = root.path().join("replacement");
        let edit_error = guarded_library_update(
            &cfg,
            &store,
            "local-b",
            LibraryMutationGuard::NoUnfinishedJobs,
            |catalog| {
                let LibraryBackend::Local { root } = &mut catalog
                    .libraries
                    .iter_mut()
                    .find(|library| library.id == "local-b")
                    .unwrap()
                    .backend
                else {
                    unreachable!();
                };
                *root = replacement.clone();
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            edit_error.contains("unfinished archive jobs"),
            "{edit_error}"
        );
        assert_eq!(
            store
                .load(&downloads)
                .unwrap()
                .find("local-b")
                .unwrap()
                .root(),
            local_b
        );
    }
}
