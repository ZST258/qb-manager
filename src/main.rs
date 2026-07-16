use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use qb_manager::codec::{
    bad_summary, check_path, format_report, format_telegram_alert, log_report, torrent_check_key,
    CheckReport, CheckStatus, CodecState,
};
use qb_manager::config::{Config, DeadTorrentAction};
use qb_manager::dead::{
    append_audit, build_record, classify_dead_signal, now_unix, path_ok_for_dead,
};
use qb_manager::dup::{
    build_library_index, build_qb_index, check_duplicate_indexed,
    format_report as format_dup_report, format_telegram_alert as format_dup_telegram,
    log_report as log_dup_report, match_summary, DupState, DupStatus, LibraryIndexCache,
};
use qb_manager::faststart::{
    faststart_tree, format_summary as format_faststart_summary, FaststartAction,
};
use qb_manager::notify::{CallbackAction, Notifier};
use qb_manager::qb::{is_eligible, QbClient};
use qb_manager::search::{format_hit, search_library, search_qb};
use qb_manager::skip_small::{skip_small_files_in_active, SkipSmallState};

#[derive(Debug, Parser)]
#[command(
    name = "qb-manager",
    about = "Safe, durable qBittorrent archive manager (also installed as `qb`)",
    version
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
    if let Commands::Init { output, language } = command {
        return run_init(output.as_deref().unwrap_or(&cli.config), language);
    }
    let mut cfg = Config::load(&cli.config)
        .with_context(|| format!("load config {}", cli.config.display()))?;

    match command {
        Commands::Init { .. } => unreachable!("handled before config loading"),
        Commands::Run { once, dry_run } => {
            if once && dry_run {
                return run_once_dry(&cfg).await;
            }
            if dry_run {
                cfg.runtime.dry_run = true;
            }
            if once {
                run_once(&cfg).await
            } else {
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

fn run_init(output: &Path, language: UiLanguage) -> Result<()> {
    use std::io::Write;

    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create configuration directory {}", parent.display()))?;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(output)
        .with_context(|| format!("create {} (refusing to overwrite)", output.display()))?;
    let mut template = include_str!("../config.example.yaml").to_string();
    if matches!(language, UiLanguage::ZhCn) {
        template = template.replace(
            "language: \"en\" # en | zh-CN",
            "language: \"zh-CN\" # en | zh-CN",
        );
    }
    file.write_all(template.as_bytes())?;
    file.sync_all()?;
    println!("created {}", output.display());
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
        let short_hash = &torrent.hash[..torrent.hash.len().min(12)];
        let name = cli_field(&torrent.name);
        let host = cfg.map_to_host(Path::new(&torrent.content_path));
        if cfg.archive.enabled && is_eligible(torrent, &cfg.paths.download_dir, &host) {
            archive += 1;
            println!("plan\tarchive\t{short_hash}\t{name}");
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
        qb_manager::archive::reconcile_pending(cfg, &state)?;
    }

    let qb_http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .context("build qBittorrent http client")?;
    let telegram_http = reqwest::Client::builder()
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

    poll_once(
        cfg,
        &mut client,
        &notifier,
        &mut codec_state,
        &mut dup_state,
        &mut skip_state,
        &mut secs_since_dup_scan,
        &mut snapshot,
        &state,
        &disk_io,
        &mut library_cache,
        true,
    )
    .await?;
    notifier.flush_outbox().await;
    println!("completed one reconciliation pass");
    Ok(())
}

async fn run_status(cfg: &Config, json: bool) -> Result<()> {
    let mut client = QbClient::new(cfg)?;
    let version = client.version().await?;
    let torrents = client.list_torrents().await?;
    let managed = torrents
        .iter()
        .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        .count();
    let completed = torrents
        .iter()
        .filter(|torrent| torrent.progress >= 1.0)
        .count();
    let downloading = torrents
        .iter()
        .filter(|torrent| torrent.progress < 1.0)
        .count();
    let state_initialized = cfg.runtime.state_db.is_file();
    let (hooks, archives, notifications) = if state_initialized {
        qb_manager::state::StateStore::open(&cfg.runtime.state_db)?.counts()?
    } else {
        (0, 0, 0)
    };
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
                    "completed": completed,
                    "downloading": downloading
                },
                "jobs": {
                    "hooks": hooks,
                    "archives": archives,
                    "notifications": notifications
                },
                "state": {
                    "initialized": state_initialized,
                    "path": cfg.runtime.state_db
                }
            }))?
        );
    } else {
        println!("instance\t{}", cfg.instance.name);
        println!(
            "mode\t{}",
            if cfg.is_observe() {
                "observe"
            } else {
                "active"
            }
        );
        println!("qbittorrent\t{version}");
        println!(
            "torrents\ttotal={} managed={} completed={} downloading={}",
            torrents.len(),
            managed,
            completed,
            downloading
        );
        println!("jobs\thooks={hooks} archives={archives} notifications={notifications}");
        println!(
            "state\t{}\t{}",
            if state_initialized {
                "ready"
            } else {
                "not_initialized"
            },
            cfg.runtime.state_db.display()
        );
    }
    Ok(())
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
    for (name, path) in [
        ("download_dir", &cfg.paths.download_dir),
        ("dest_dir", &cfg.paths.dest_dir),
    ] {
        if path.is_dir() {
            doctor_check(
                &mut checks,
                DoctorLevel::Pass,
                name,
                path.display().to_string(),
                None::<String>,
            );
        } else {
            let required = name == "download_dir" || cfg.archive.enabled;
            doctor_check(
                &mut checks,
                if required {
                    DoctorLevel::Fail
                } else {
                    DoctorLevel::Warn
                },
                name,
                format!("{} is not a directory", path.display()),
                Some(format!(
                    "create {} and grant the service user access",
                    path.display()
                )),
            );
        }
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
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("read credential metadata {}", path.display()))?;
    Ok(metadata.is_file() && metadata.permissions().mode() & 0o077 == 0)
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
    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let state = qb_manager::state::StateStore::open(&cfg.runtime.state_db)?;
    match command {
        JobsCommand::List { json } => {
            let hooks = state.unresolved_hook_events(1_000)?;
            let archives = state.pending_archive_jobs()?;
            let notifications = state.unresolved_notifications(1_000)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "hooks": hooks,
                        "archives": archives,
                        "notifications": notifications
                    }))?
                );
            } else if hooks.is_empty() && archives.is_empty() && notifications.is_empty() {
                println!("no pending jobs");
            } else {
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
                bail!("archive job is already completed or cancelled: {hash}");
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
        hits.extend(search_library(cfg, query)?);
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

async fn run_daemon(cfg: Config) -> Result<()> {
    info!("qb-manager starting");
    info!(endpoint = %cfg.qbittorrent.endpoint, "qBittorrent");
    info!(api_key = %cfg.api_key_preview(), "auth");
    info!(download_dir = %cfg.paths.download_dir.display(), "download_dir");
    info!(dest_dir = %cfg.paths.dest_dir.display(), "dest_dir");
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
    info!(
        state_db = %state.path().display(),
        lock = %_instance_lock.path().display(),
        "durable state ready"
    );
    if cfg.actions_enabled() {
        let recovered = qb_manager::archive::reconcile_pending(&cfg, &state)?;
        if recovered > 0 {
            info!(recovered, "reconciled durable archive jobs");
        }
    }

    let running = Arc::new(AtomicBool::new(true));
    {
        let flag = running.clone();
        ctrlc::set_handler(move || {
            flag.store(false, Ordering::SeqCst);
        })
        .context("install signal handler")?;
    }

    let qb_http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .context("build qBittorrent http client")?;
    let telegram_http = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .context("build Telegram http client")?;
    let mut notifier = Notifier::with_client_and_state(&cfg, telegram_http, state.clone());

    let mut client = QbClient::with_client(&cfg, qb_http)?;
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
        notifier.notify_startup().await;
    }

    let mut codec_state = CodecState::load(&cfg.codec_check.state_file);
    let mut dup_state = DupState::load(&cfg.dup_check.state_file);
    let mut library_cache = LibraryIndexCache::default();
    let skip_state_path = cfg.runtime.job_dir.join("skip-small-state.json");
    let mut skip_small_state = SkipSmallState::load(&skip_state_path);
    let mut secs_since_dup_scan: u64 = cfg.dup_check.new_torrent_scan_secs; // scan on first loop
    let mut snapshot = if connected {
        qb_manager::snapshot::TorrentSnapshot::initialize(&mut client)
            .await
            .unwrap_or_default()
    } else {
        qb_manager::snapshot::TorrentSnapshot::default()
    };
    if connected {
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
        qb_manager::hooks::ensure_inbox(&cfg.hooks.finished.inbox_dir)?;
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

    let (callback_tx, mut callback_rx) = tokio::sync::mpsc::channel(64);
    let telegram_task = if notifier.is_enabled() {
        let poller = notifier.clone();
        let state = state.clone();
        let running = running.clone();
        Some(tokio::spawn(async move {
            let mut offset = state.telegram_offset().unwrap_or(0);
            while running.load(Ordering::SeqCst) {
                let actions = poller.poll_callbacks(&mut offset).await;
                if let Err(error) = state.set_telegram_offset(offset) {
                    warn!(error = %error, "persist Telegram offset failed");
                }
                for action in actions {
                    let _ = poller
                        .answer_callback(&action.id, Some(poller.received_text()))
                        .await;
                    if callback_tx.send(action).await.is_err() {
                        return;
                    }
                }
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
    let mut outbox_tick = tokio::time::interval(Duration::from_secs(2));
    sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    maintenance_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while running.load(Ordering::SeqCst) {
        let maintenance = tokio::select! {
            _ = maintenance_tick.tick() => Some(true),
            _ = sync_tick.tick() => Some(false),
            Some(_) = hook_wake_rx.recv() => Some(false),
            Some(action) = callback_rx.recv() => {
                handle_telegram_action(
                    &cfg,
                    &mut client,
                    &notifier,
                    &mut codec_state,
                    &mut dup_state,
                    &state,
                    action,
                ).await;
                None
            }
            _ = outbox_tick.tick() => {
                notifier.flush_outbox().await;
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
            &state,
            &disk_io,
            &mut library_cache,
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
        }
    }

    if let Some(task) = telegram_task {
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
    match report.status {
        CheckStatus::Ok => {
            codec_state.set_checked(
                &report.hash,
                "ok",
                &report.name,
                &report.content_path,
                "",
                check_key,
            );
            let _ = codec_state.save(&cfg.codec_check.state_file);
            Ok(false)
        }
        CheckStatus::NoMedia => {
            codec_state.set_checked(
                &report.hash,
                "no_media",
                &report.name,
                &report.content_path,
                "",
                check_key,
            );
            let _ = codec_state.save(&cfg.codec_check.state_file);
            Ok(false)
        }
        CheckStatus::Incompatible => {
            let prev = codec_state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify {
                let queued = notifier
                    .notify_codec_incompatible(&report.hash, &format_telegram_alert(&report))
                    .await;
                if queued {
                    codec_state.set_checked(
                        &report.hash,
                        "alerted",
                        &report.name,
                        &report.content_path,
                        &bad_summary(&report),
                        check_key,
                    );
                    let _ = codec_state.save(&cfg.codec_check.state_file);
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
    let library = if cfg.dup_check.check_library {
        build_library_index(cfg)
    } else {
        std::collections::HashMap::new()
    };
    let qb_index = build_qb_index(&torrents, "", &cfg.rules.code_strip_patterns);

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

    let report = check_duplicate_indexed(cfg, &hash_s, &name_s, &content_path, &library, &qb_index);
    log_dup_report(&report);
    println!("{}", format_dup_report(&report));

    let mut state = DupState::load(&cfg.dup_check.state_file);
    let notifier = Notifier::from_config(cfg);

    match report.status {
        DupStatus::Ok => Ok(0),
        DupStatus::NoCode => Ok(3),
        DupStatus::Duplicate => {
            let prev = state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify && report.hash != "name" {
                let queued = notifier
                    .notify_duplicate(&report.hash, &format_dup_telegram(&report))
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
                        .notify_duplicate("name", &format_dup_telegram(&report))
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
    library: &std::collections::HashMap<String, PathBuf>,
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
    library: &std::collections::HashMap<String, PathBuf>,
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
    dup_state.mark_seen(&t.hash);

    match report.status {
        DupStatus::Ok | DupStatus::NoCode => {
            let _ = dup_state.save(&cfg.dup_check.state_file);
            Ok(false)
        }
        DupStatus::Duplicate => {
            let prev = dup_state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify {
                let queued = notifier
                    .notify_duplicate(&report.hash, &format_dup_telegram(&report))
                    .await;
                if queued {
                    dup_state.set(
                        &report.hash,
                        "alerted",
                        report.code.as_deref().unwrap_or(""),
                        &report.name,
                        &match_summary(&report),
                    );
                    let _ = dup_state.save(&cfg.dup_check.state_file);
                }
                Ok(queued)
            } else {
                let _ = dup_state.save(&cfg.dup_check.state_file);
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
    library: &std::collections::HashMap<String, PathBuf>,
) -> Result<usize> {
    if !cfg.dup_check.enabled || !cfg.dup_check.scan_new_in_daemon {
        return Ok(0);
    }
    let qb_index = build_qb_index(torrents, "", &cfg.rules.code_strip_patterns);

    // first run: seed seen set without alerting (avoid storm on restart)
    if dup_state.seen_hashes.is_empty() && !torrents.is_empty() {
        let mut seeded = 0usize;
        for t in torrents
            .iter()
            .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        {
            dup_state.mark_seen(&t.hash);
            seeded += 1;
        }
        let _ = dup_state.save(&cfg.dup_check.state_file);
        info!(
            n = seeded,
            "dup: seeded seen_hashes (no alerts on first scan)"
        );
        return Ok(0);
    }

    let mut alerted = 0usize;
    let mut dirty = false;
    for t in torrents {
        if !cfg.tags_are_managed(&t.tags) {
            continue;
        }
        if dup_state.has_seen(&t.hash) {
            continue;
        }
        dirty = true;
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
    if dirty {
        let _ = dup_state.save(&cfg.dup_check.state_file);
    }
    Ok(alerted)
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
    state: &qb_manager::state::StateStore,
    disk_io: &Arc<tokio::sync::Semaphore>,
    library_cache: &mut LibraryIndexCache,
    maintenance: bool,
) -> Result<()> {
    snapshot.refresh(client).await?;
    let torrents = snapshot.to_vec();

    if cfg.hooks.finished.enabled && !cfg.is_strict_dry_run() {
        qb_manager::hooks::ensure_inbox(&cfg.hooks.finished.inbox_dir)?;
        qb_manager::hooks::import_inbox(&cfg.hooks.finished.inbox_dir, state)?;
        qb_manager::hooks::import_legacy_inbox(&cfg.paths.download_dir, state)?;
    }
    let event_jobs = state.pending_hook_events(32)?;
    let library = if cfg.dup_check.enabled
        && cfg.dup_check.check_library
        && (maintenance || !event_jobs.is_empty())
    {
        let _permit = disk_io
            .acquire()
            .await
            .map_err(|_| anyhow::anyhow!("disk IO semaphore closed"))?;
        library_cache.snapshot(cfg, false)
    } else {
        std::collections::HashMap::new()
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
        let Some(torrent) = torrents.iter().find(|torrent| {
            torrent.hash.eq_ignore_ascii_case(&event.hash) || torrent.hash.starts_with(&event.hash)
        }) else {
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
            process_codec_hash(cfg, client, notifier, codec_state, &event.hash, false).await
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
    let mut dead_lines: Vec<String> = Vec::new();
    let mut probe_results = probe_completed(cfg, &torrents, codec_state, disk_io).await;

    // drop alerted entries for torrents no longer present (except ignored/deleted keep optional)
    // keep state history; no prune needed for small sets

    for mut t in torrents {
        // 1) Archive completed + seeding stopped by qB
        let host_path = cfg.map_to_host(std::path::Path::new(&t.content_path));
        if cfg.archive.enabled
            && cfg.tags_are_managed(&t.tags)
            && is_eligible(&t, &cfg.paths.download_dir, &host_path)
        {
            if state
                .archive_job(&t.hash)?
                .is_some_and(|job| matches!(job.state.as_str(), "cancelled" | "completed"))
            {
                info!(hash = %t.hash, "archive job is terminal; skip automatic reprocessing");
                continue;
            }
            t.content_path = host_path.to_string_lossy().into_owned();
            info!(
                hash = %t.hash,
                name = %t.name,
                ratio = t.ratio,
                state = %t.state,
                content_path = %t.content_path,
                "archive eligible"
            );

            // codec check before archive (files still on disk)
            let mut codec_ok_for_faststart = !cfg.codec_check.enabled;
            if cfg.codec_check.enabled {
                let key = torrent_check_key(cfg, &t);
                if let Some(cached) = codec_state.get(&t.hash).filter(|e| e.check_key == key) {
                    codec_ok_for_faststart = cached.status == "ok";
                } else {
                    let checked = probe_results
                        .remove(&t.hash)
                        .map(|(_, r)| r)
                        .unwrap_or_else(|| {
                            check_path(cfg, std::path::Path::new(&t.content_path), &t.hash, &t.name)
                        });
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
                                let _ = codec_state.save(&cfg.codec_check.state_file);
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
                                        let _ = codec_state.save(&cfg.codec_check.state_file);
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
            let _disk_permit = disk_io
                .acquire()
                .await
                .map_err(|_| anyhow::anyhow!("disk IO semaphore closed"))?;
            match qb_manager::archive::archive_torrent(
                cfg,
                state,
                client,
                &t,
                codec_ok_for_faststart,
            )
            .await
            {
                Ok(destination) => {
                    archived += 1;
                    library_cache.mark_dirty();
                    notifier
                        .notify_archive_success(
                            &t.hash,
                            &t.name,
                            &destination.display().to_string(),
                        )
                        .await;
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    if state
                        .archive_job(&t.hash)?
                        .is_some_and(|job| !matches!(job.state.as_str(), "cancelled" | "completed"))
                    {
                        state.update_archive_state(&t.hash, "needs_attention", Some(&message))?;
                    }
                    error!(hash = %t.hash, error = %message, "archive transaction failed");
                    notifier
                        .notify_archive_error(&t.hash, &t.name, &message)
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
                    let checked = probe_results
                        .remove(&t.hash)
                        .map(|(_, r)| r)
                        .unwrap_or_else(|| check_path(cfg, &host, &t.hash, &t.name));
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
                                    let _ = codec_state.save(&cfg.codec_check.state_file);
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
                                let _ = codec_state.save(&cfg.codec_check.state_file);
                            } else {
                                codec_state.set_checked(
                                    &t.hash,
                                    "no_media",
                                    &t.name,
                                    &host.to_string_lossy(),
                                    "",
                                    check_key.clone(),
                                );
                                let _ = codec_state.save(&cfg.codec_check.state_file);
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
                if !cfg.is_strict_dry_run() {
                    state.clear_observations(&t.hash)?;
                }
                continue;
            };
            let episode_started_at = if cfg.is_strict_dry_run() {
                None
            } else {
                state.observe_condition(
                    &t.hash,
                    signal.reason.as_str(),
                    true,
                    t.progress,
                    t.amount_left,
                    &t.state,
                    now,
                    signal.threshold_secs,
                )?
            };
            let Some(episode_started_at) = episode_started_at else {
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
                &t.hash[..t.hash.len().min(12)]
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

            let mut record = build_record(
                &t,
                signal.reason,
                &signal.detail,
                cfg.dead_torrent.delete_files,
                false,
                now,
            );
            if let Err(error) = append_audit(&cfg.dead_torrent.audit_log, &record) {
                let message = format!("{error:#}");
                error!(
                    hash = %t.hash,
                    error = %message,
                    "audit log failed; skip delete to avoid unlogged removal"
                );
                notifier
                    .notify_archive_error(&t.hash, &t.name, &format!("audit failed: {message}"))
                    .await;
                continue;
            }
            if let Err(error) = client
                .delete_torrent(&t.hash, cfg.dead_torrent.delete_files, false)
                .await
            {
                let message = format!("{error:#}");
                record.set_phase("delete_failed", now_unix());
                let _ = append_audit(&cfg.dead_torrent.audit_log, &record);
                error!(hash = %t.hash, error = %message, "dead torrent delete failed");
                notifier
                    .notify_archive_error(
                        &t.hash,
                        &t.name,
                        &format!("dead delete failed: {message}"),
                    )
                    .await;
                continue;
            }
            record.set_phase("delete_completed", now_unix());
            if let Err(error) = append_audit(&cfg.dead_torrent.audit_log, &record) {
                error!(hash = %t.hash, error = %error, "dead delete completion audit failed");
                notifier
                    .notify_archive_error(
                        &t.hash,
                        &t.name,
                        &format!("delete completed but completion audit failed: {error:#}"),
                    )
                    .await;
            }
            state.clear_observations(&t.hash)?;
            info!(hash = %t.hash, reason = signal.reason.as_str(), "dead torrent removed");
            if notifier.batch_dead {
                dead_lines.push(line);
            } else {
                notifier.notify_dead_one(&line).await;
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
                "qbittorrent:\n  endpoint: {endpoint}\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\nhooks:\n  finished:\n    inbox_dir: {}\n",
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
}
