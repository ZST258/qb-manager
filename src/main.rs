use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use qb_manager::codec::{
    bad_summary, check_path, find_hash_by_short, format_report, format_telegram_alert, log_report,
    torrent_check_key, CheckReport, CheckStatus, CodecState,
};
use qb_manager::config::Config;
use qb_manager::dead::{append_audit, build_record, classify_dead, now_unix, path_ok_for_dead};
use qb_manager::dup::{
    build_library_index, build_qb_index, check_duplicate_indexed,
    find_hash_by_short as find_dup_hash_by_short, format_report as format_dup_report,
    format_telegram_alert as format_dup_telegram, log_report as log_dup_report, match_summary,
    DupState, DupStatus,
};
use qb_manager::faststart::{
    faststart_tree, format_summary as format_faststart_summary, FaststartAction,
};
use qb_manager::notify::{CodecAction, DupAction, Notifier, TgAction};
use qb_manager::process::process_torrent;
use qb_manager::qb::{is_eligible, QbClient};
use qb_manager::search::{format_hit, search_library, search_qb};
use qb_manager::skip_small::{skip_small_files_in_active, SkipSmallState};

#[derive(Debug, Parser)]
#[command(
    name = "qb-manager",
    about = "qBittorrent archive manager (also installed as `qb`)"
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
    /// Run the manager daemon.
    Run,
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
    Doctor,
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
    let is_daemon = matches!(cli.command, Some(Commands::Run | Commands::Daemon));
    let default_filter = if is_daemon { "info" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter)),
        )
        .with_target(false)
        .init();

    if cli.command.is_none() {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    let cfg = Config::load(&cli.config)
        .with_context(|| format!("load config {}", cli.config.display()))?;

    match cli.command.expect("checked above") {
        Commands::Run => run_daemon(cfg).await,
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
        Commands::Doctor => run_doctor(&cfg).await,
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
    let dry = dry_run || cfg.daemon.dry_run;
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

async fn run_doctor(cfg: &Config) -> Result<()> {
    let mut failed = false;
    let mut client = QbClient::new(cfg)?;
    match client.version().await {
        Ok(version) => println!("ok\tqbittorrent\t{version}"),
        Err(error) => {
            failed = true;
            println!("fail\tqbittorrent\t{error:#}");
        }
    }
    for (name, path) in [
        ("download_dir", &cfg.paths.download_dir),
        ("dest_dir", &cfg.paths.dest_dir),
        ("job_dir", &cfg.daemon.job_dir),
    ] {
        if path.is_dir() || (name == "job_dir" && path.parent().is_some_and(Path::is_dir)) {
            println!("ok\t{name}\t{}", path.display());
        } else {
            failed = true;
            println!("fail\t{name}\t{}", path.display());
        }
    }
    for (name, bin) in [
        ("ffprobe", cfg.codec_check.ffprobe_path.as_str()),
        ("ffmpeg", cfg.faststart.ffmpeg_path.as_str()),
    ] {
        match tokio::process::Command::new(bin)
            .arg("-version")
            .output()
            .await
        {
            Ok(output) if output.status.success() => println!("ok\t{name}\t{bin}"),
            Ok(output) => {
                failed = true;
                println!("fail\t{name}\texit {}", output.status);
            }
            Err(error) => {
                failed = true;
                println!("fail\t{name}\t{error}");
            }
        }
    }
    let pending = qb_manager::jobs::count_pending(&cfg.daemon.job_dir).unwrap_or(0);
    println!("ok\tpending_jobs\t{pending}");
    if failed {
        bail!("doctor found one or more problems")
    }
    Ok(())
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
        poll_interval_secs = cfg.daemon.poll_interval_secs,
        dry_run = cfg.daemon.dry_run,
        "daemon"
    );

    let running = Arc::new(AtomicBool::new(true));
    {
        let flag = running.clone();
        ctrlc::set_handler(move || {
            flag.store(false, Ordering::SeqCst);
        })
        .context("install signal handler")?;
    }

    let shared_http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .context("build shared http client")?;
    let mut notifier = Notifier::with_client(&cfg, shared_http.clone());
    if notifier.is_enabled() {
        notifier.notify_startup().await;
    }

    let mut client = QbClient::with_client(&cfg, shared_http)?;
    match client.version().await {
        Ok(v) => info!(version = %v, "connected to qBittorrent"),
        Err(e) => warn!(error = %e, "failed to query app/version (will retry in loop)"),
    }

    let mut codec_state = CodecState::load(&cfg.codec_check.state_file);
    let mut dup_state = DupState::load(&cfg.dup_check.state_file);
    let skip_state_path = cfg.daemon.job_dir.join("skip-small-state.json");
    let mut skip_small_state = SkipSmallState::load(&skip_state_path);
    let mut tg_offset: i64 = 0;
    let mut secs_since_dup_scan: u64 = cfg.dup_check.new_torrent_scan_secs; // scan on first loop
    let mut snapshot = qb_manager::snapshot::TorrentSnapshot::initialize(&mut client).await?;
    let live_hashes = snapshot.values().map(|t| t.hash.clone()).collect();
    let resumed = qb_manager::jobs::resume_archives(&cfg, &live_hashes)?;
    if resumed > 0 {
        info!(resumed, "recovered archive jobs");
    }
    let mut next_poll = tokio::time::Instant::now();

    while running.load(Ordering::SeqCst) {
        if notifier.is_enabled() {
            handle_telegram_actions(
                &cfg,
                &mut client,
                &notifier,
                &mut codec_state,
                &mut dup_state,
                &mut tg_offset,
            )
            .await;
        } else {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if tokio::time::Instant::now() >= next_poll {
            match poll_once(
                &cfg,
                &mut client,
                &notifier,
                &mut codec_state,
                &mut dup_state,
                &mut skip_small_state,
                &mut secs_since_dup_scan,
                &mut snapshot,
            )
            .await
            {
                Ok(()) => notifier.on_poll_ok(),
                Err(e) => {
                    error!(error = %format!("{e:#}"), "poll failed");
                    notifier.on_poll_err(&format!("{e:#}")).await;
                }
            }
            secs_since_dup_scan = secs_since_dup_scan.saturating_add(cfg.daemon.poll_interval_secs);
            next_poll =
                tokio::time::Instant::now() + Duration::from_secs(cfg.daemon.poll_interval_secs);
        }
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
                notifier
                    .notify_codec_incompatible(&report.hash, &format_telegram_alert(&report))
                    .await;
                state.set(
                    &report.hash,
                    "alerted",
                    &report.name,
                    &report.content_path,
                    &bad_summary(&report),
                );
                state.save(&cfg.codec_check.state_file)?;
            } else {
                info!(hash = %report.hash, prev = ?prev, "skip notify (already handled)");
            }
            Ok(2)
        }
    }
}

async fn handle_telegram_actions(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    offset: &mut i64,
) {
    if !notifier.is_enabled() {
        return;
    }
    let actions = notifier.poll_callbacks(offset).await;
    for act in actions {
        let parsed = match Notifier::parse_tg_action(&act.data) {
            Some(a) => a,
            None => {
                let _ = notifier
                    .answer_callback(&act.id, Some("unknown action"))
                    .await;
                continue;
            }
        };
        match parsed {
            TgAction::Codec(CodecAction::Ignore { hash_short }) => {
                let Some(full) = find_hash_by_short(codec_state, &hash_short) else {
                    let _ = notifier
                        .answer_callback(&act.id, Some("unknown hash"))
                        .await;
                    continue;
                };
                if let Some(e) = codec_state.get(&full).cloned() {
                    codec_state.set(&full, "ignored", &e.name, &e.content_path, &e.bad_summary);
                } else {
                    codec_state.set(&full, "ignored", "", "", "");
                }
                let _ = codec_state.save(&cfg.codec_check.state_file);
                let _ = notifier.answer_callback(&act.id, Some("已忽略")).await;
                if let Some(mid) = act.message_id {
                    let _ = notifier
                        .edit_message(mid, &format!("[qb-manager] 已忽略\nhash={full}\n不再告警"))
                        .await;
                }
                info!(hash = %full, "codec alert ignored via telegram");
            }
            TgAction::Codec(CodecAction::Delete { hash_short }) => {
                let full = find_hash_by_short(codec_state, &hash_short).or(resolve_hash_from_live(
                    client,
                    &hash_short,
                )
                .await);
                let Some(full) = full else {
                    let _ = notifier
                        .answer_callback(&act.id, Some("unknown hash"))
                        .await;
                    continue;
                };

                let entry = codec_state.get(&full).cloned();
                let content_path = entry
                    .as_ref()
                    .map(|e| e.content_path.clone())
                    .unwrap_or_default();
                let name = entry.as_ref().map(|e| e.name.clone()).unwrap_or_default();

                let err_msg = delete_torrent_and_files(cfg, client, &full, &content_path).await;

                codec_state.set(
                    &full,
                    "deleted",
                    &name,
                    &content_path,
                    entry.as_ref().map(|e| e.bad_summary.as_str()).unwrap_or(""),
                );
                let _ = codec_state.save(&cfg.codec_check.state_file);

                if let Some(e) = err_msg {
                    let _ = notifier
                        .answer_callback(&act.id, Some("部分失败，见消息"))
                        .await;
                    if let Some(mid) = act.message_id {
                        let _ = notifier.edit_message(
                            mid,
                            &format!(
                                "[qb-manager] 删除请求已处理（可能部分失败）\nhash={full}\nname={name}\nerror={e}"
                            ),
                        ).await;
                    }
                } else {
                    let _ = notifier.answer_callback(&act.id, Some("已删除")).await;
                    if let Some(mid) = act.message_id {
                        let _ = notifier
                            .edit_message(
                                mid,
                                &format!("[qb-manager] 已删除种子+文件\nhash={full}\nname={name}"),
                            )
                            .await;
                    }
                }
            }
            TgAction::Dup(DupAction::Ignore { hash_short }) => {
                let Some(full) = find_dup_hash_by_short(dup_state, &hash_short) else {
                    let _ = notifier
                        .answer_callback(&act.id, Some("unknown hash"))
                        .await;
                    continue;
                };
                if let Some(e) = dup_state.get(&full).cloned() {
                    dup_state.set(&full, "ignored", &e.code, &e.name, &e.match_summary);
                } else {
                    dup_state.set(&full, "ignored", "", "", "");
                }
                let _ = dup_state.save(&cfg.dup_check.state_file);
                let _ = notifier.answer_callback(&act.id, Some("已保留")).await;
                if let Some(mid) = act.message_id {
                    let _ = notifier
                        .edit_message(
                            mid,
                            &format!("[qb-manager] 重复任务已保留\nhash={full}\n不再告警"),
                        )
                        .await;
                }
                info!(hash = %full, "dup alert ignored via telegram");
            }
            TgAction::Dup(DupAction::Delete { hash_short }) => {
                let full = find_dup_hash_by_short(dup_state, &hash_short)
                    .or(resolve_hash_from_live(client, &hash_short).await);
                let Some(full) = full else {
                    let _ = notifier
                        .answer_callback(&act.id, Some("unknown hash"))
                        .await;
                    continue;
                };

                let entry = dup_state.get(&full).cloned();
                let name = entry.as_ref().map(|e| e.name.clone()).unwrap_or_default();
                let code = entry.as_ref().map(|e| e.code.clone()).unwrap_or_default();
                let summary = entry
                    .as_ref()
                    .map(|e| e.match_summary.clone())
                    .unwrap_or_default();

                // resolve content path from live torrent if possible
                let content_path = client
                    .torrent_by_hash(&full)
                    .await
                    .ok()
                    .flatten()
                    .map(|t| {
                        cfg.map_to_host(std::path::Path::new(&t.content_path))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .unwrap_or_default();

                let err_msg = delete_torrent_and_files(cfg, client, &full, &content_path).await;

                dup_state.set(&full, "deleted", &code, &name, &summary);
                let _ = dup_state.save(&cfg.dup_check.state_file);

                if let Some(e) = err_msg {
                    let _ = notifier
                        .answer_callback(&act.id, Some("部分失败，见消息"))
                        .await;
                    if let Some(mid) = act.message_id {
                        let _ = notifier.edit_message(
                            mid,
                            &format!(
                                "[qb-manager] 重复任务删除（可能部分失败）\nhash={full}\nname={name}\nerror={e}"
                            ),
                        ).await;
                    }
                } else {
                    let _ = notifier.answer_callback(&act.id, Some("已删除")).await;
                    if let Some(mid) = act.message_id {
                        let _ = notifier.edit_message(
                            mid,
                            &format!(
                                "[qb-manager] 已删除重复任务+文件\nhash={full}\nname={name}\ncode={code}"
                            ),
                        ).await;
                    }
                }
            }
        }
    }
}

async fn resolve_hash_from_live(client: &mut QbClient, hash_short: &str) -> Option<String> {
    client.list_torrents().await.ok().and_then(|list| {
        let mut m: Vec<String> = list
            .into_iter()
            .map(|t| t.hash)
            .filter(|h| h.starts_with(hash_short))
            .collect();
        if m.len() == 1 {
            m.pop()
        } else {
            None
        }
    })
}

/// Delete torrent+files. Returns optional error message if partially failed.
async fn delete_torrent_and_files(
    cfg: &Config,
    client: &mut QbClient,
    full: &str,
    content_path: &str,
) -> Option<String> {
    let mut err_msg = None;
    if cfg.daemon.dry_run {
        info!(hash = %full, "dry_run: would delete torrent+files via telegram");
        return None;
    }
    match client.delete_torrent(full, true, false).await {
        Ok(()) => info!(hash = %full, "deleted torrent+files via telegram"),
        Err(e) => {
            warn!(hash = %full, error = %format!("{e:#}"), "delete torrent failed; try files only");
            err_msg = Some(format!("{e:#}"));
        }
    }
    if !content_path.is_empty() {
        let p = std::path::Path::new(content_path);
        if p.exists() {
            let res = if p.is_dir() {
                std::fs::remove_dir_all(p)
            } else {
                std::fs::remove_file(p)
            };
            match res {
                Ok(()) => info!(path = %content_path, "removed content path"),
                Err(e) => warn!(path = %content_path, error = %e, "remove content path failed"),
            }
        }
    }
    err_msg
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
                let _ = qb_manager::jobs::enqueue_event(&cfg.daemon.job_dir, hash);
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
                notifier
                    .notify_codec_incompatible(&report.hash, &format_telegram_alert(&report))
                    .await;
                codec_state.set_checked(
                    &report.hash,
                    "alerted",
                    &report.name,
                    &report.content_path,
                    &bad_summary(&report),
                    check_key,
                );
                let _ = codec_state.save(&cfg.codec_check.state_file);
                Ok(true)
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
                notifier
                    .notify_duplicate(&report.hash, &format_dup_telegram(&report))
                    .await;
                state.set(
                    &report.hash,
                    "alerted",
                    report.code.as_deref().unwrap_or(""),
                    &report.name,
                    &match_summary(&report),
                );
                state.save(&cfg.dup_check.state_file)?;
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
                let _ = qb_manager::jobs::enqueue_event(&cfg.daemon.job_dir, hash);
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
                notifier
                    .notify_duplicate(&report.hash, &format_dup_telegram(&report))
                    .await;
                dup_state.set(
                    &report.hash,
                    "alerted",
                    report.code.as_deref().unwrap_or(""),
                    &report.name,
                    &match_summary(&report),
                );
                let _ = dup_state.save(&cfg.dup_check.state_file);
                Ok(true)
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
        for t in torrents {
            dup_state.mark_seen(&t.hash);
        }
        let _ = dup_state.save(&cfg.dup_check.state_file);
        info!(
            n = torrents.len(),
            "dup: seeded seen_hashes (no alerts on first scan)"
        );
        return Ok(0);
    }

    let mut alerted = 0usize;
    let mut dirty = false;
    for t in torrents {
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
) -> std::collections::HashMap<String, (String, Result<CheckReport>)> {
    if !cfg.codec_check.enabled {
        return std::collections::HashMap::new();
    }
    let limit = Arc::new(tokio::sync::Semaphore::new(cfg.daemon.probe_concurrency));
    let mut set = tokio::task::JoinSet::new();
    for torrent in torrents
        .iter()
        .filter(|t| t.progress >= 1.0 && !t.content_path.is_empty())
    {
        let key = torrent_check_key(cfg, torrent);
        if state
            .get(&torrent.hash)
            .is_some_and(|entry| entry.check_key == key)
        {
            continue;
        }
        let host = cfg.map_to_host(Path::new(&torrent.content_path));
        if !host.exists() {
            continue;
        }
        let cfg = cfg.clone();
        let torrent = torrent.clone();
        let permit = limit.clone();
        set.spawn(async move {
            let _permit = permit
                .acquire_owned()
                .await
                .expect("probe semaphore closed");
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
) -> Result<()> {
    snapshot.refresh(client).await?;
    let torrents = snapshot.to_vec();
    let library = if cfg.dup_check.enabled && cfg.dup_check.check_library {
        build_library_index(cfg)
    } else {
        std::collections::HashMap::new()
    };
    // Process external-program queue from qB container first
    let mut codec_alerted = drain_codec_queue(cfg, client, notifier, codec_state).await;
    let mut dup_alerted =
        drain_dup_queue(cfg, client, notifier, dup_state, &torrents, &library).await;
    let _ = qb_manager::jobs::import_event_queue(&cfg.paths.download_dir, &cfg.daemon.job_dir);
    let event_jobs = qb_manager::jobs::pending_events(&cfg.daemon.job_dir).unwrap_or_default();
    if !event_jobs.is_empty() {
        let qb_index = build_qb_index(&torrents, "", &cfg.rules.code_strip_patterns);
        for job in event_jobs {
            let codec = if cfg.codec_check.enabled {
                process_codec_hash(cfg, client, notifier, codec_state, &job.hash, false).await
            } else {
                Ok(false)
            };
            let duplicate = if cfg.dup_check.enabled {
                process_dup_hash(
                    cfg, client, notifier, dup_state, &torrents, &library, &qb_index, &job.hash,
                    false,
                )
                .await
            } else {
                Ok(false)
            };
            match (codec, duplicate) {
                (Ok(c), Ok(d)) => {
                    codec_alerted += usize::from(c);
                    dup_alerted += usize::from(d);
                    let _ = qb_manager::jobs::complete_event(&cfg.daemon.job_dir, &job.hash);
                }
                (c, d) => {
                    let error = format!("codec={:?}; duplicate={:?}", c.err(), d.err());
                    let _ = qb_manager::jobs::fail_event(&cfg.daemon.job_dir, job, &error);
                }
            }
        }
    }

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
    let skip_small_n =
        match skip_small_files_in_active(cfg, client, &torrents, skip_small_state).await {
            Ok(n) => {
                let _ = skip_small_state.save(&cfg.daemon.job_dir.join("skip-small-state.json"));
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
    let live_hashes: std::collections::HashSet<String> =
        torrents.iter().map(|t| t.hash.clone()).collect();
    let mut probe_results = probe_completed(cfg, &torrents, codec_state).await;

    // drop alerted entries for torrents no longer present (except ignored/deleted keep optional)
    // keep state history; no prune needed for small sets

    for mut t in torrents {
        // 1) Archive completed + seeding stopped by qB
        let host_path = cfg.map_to_host(std::path::Path::new(&t.content_path));
        if is_eligible(&t, &cfg.paths.download_dir, &host_path) {
            t.content_path = host_path.to_string_lossy().into_owned();
            archived += 1;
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
                                    notifier
                                        .notify_codec_incompatible(
                                            &t.hash,
                                            &format_telegram_alert(&report),
                                        )
                                        .await;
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
                        Err(e) => {
                            warn!(hash = %t.hash, error = %format!("{e:#}"), "codec check failed")
                        }
                    }
                }
            }

            if !cfg.daemon.dry_run {
                if let Err(e) = qb_manager::jobs::prepare_archive(cfg, &t, codec_ok_for_faststart) {
                    let err = format!("persist archive journal: {e:#}");
                    notifier.notify_archive_error(&t.hash, &t.name, &err).await;
                    continue;
                }
            }

            if let Err(e) = client
                .delete_torrent(&t.hash, false, cfg.daemon.dry_run)
                .await
            {
                let err = format!("{e:#}");
                error!(hash = %t.hash, error = %err, "archive delete torrent failed");
                notifier.notify_archive_error(&t.hash, &t.name, &err).await;
                continue;
            }
            if !cfg.daemon.dry_run {
                if let Err(e) = qb_manager::jobs::set_archive_phase(
                    cfg,
                    &t.hash,
                    qb_manager::jobs::ArchivePhase::Detached,
                ) {
                    error!(hash = %t.hash, error = %e, "archive journal update failed");
                    continue;
                }
            }

            if !cfg.daemon.dry_run {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }

            // After leaving qB: copy-remux for Direct Play (safe; not while seeding).
            if cfg.faststart.enabled
                && cfg.faststart.on_archive
                && codec_ok_for_faststart
                && !t.content_path.is_empty()
            {
                let content = std::path::Path::new(&t.content_path);
                if content.exists() {
                    match faststart_tree(cfg, content, cfg.daemon.dry_run) {
                        Ok(sum) => {
                            info!(
                                hash = %t.hash,
                                total = sum.total,
                                skipped = sum.skipped,
                                remuxed = sum.remuxed,
                                failed = sum.failed,
                                "faststart on archive"
                            );
                            if sum.failed > 0 && cfg.faststart.fail_archive_on_error {
                                let err = format!("faststart failed for {} file(s)", sum.failed);
                                error!(hash = %t.hash, error = %err, "archive aborted");
                                notifier.notify_archive_error(&t.hash, &t.name, &err).await;
                                qb_manager::jobs::set_archive_error(cfg, &t.hash, &err);
                                continue;
                            }
                        }
                        Err(e) => {
                            let err = format!("{e:#}");
                            warn!(hash = %t.hash, error = %err, "faststart on archive error");
                            if cfg.faststart.fail_archive_on_error {
                                notifier.notify_archive_error(&t.hash, &t.name, &err).await;
                                qb_manager::jobs::set_archive_error(cfg, &t.hash, &err);
                                continue;
                            }
                        }
                    }
                }
            }
            if !cfg.daemon.dry_run {
                let _ = qb_manager::jobs::set_archive_phase(
                    cfg,
                    &t.hash,
                    qb_manager::jobs::ArchivePhase::Optimized,
                );
            }

            match process_torrent(cfg, &t) {
                Ok(dest) => {
                    if !cfg.daemon.dry_run {
                        let _ = qb_manager::jobs::set_archive_phase(
                            cfg,
                            &t.hash,
                            qb_manager::jobs::ArchivePhase::Moved,
                        );
                        let _ = qb_manager::jobs::complete_archive(cfg, &t.hash);
                    }
                    info!(hash = %t.hash, dest = %dest.display(), "archived");
                    notifier
                        .notify_archive_success(&t.hash, &t.name, &dest.display().to_string())
                        .await;
                }
                Err(e) => {
                    let err = format!("{e:#}");
                    qb_manager::jobs::set_archive_error(cfg, &t.hash, &err);
                    error!(hash = %t.hash, error = %err, "archive process failed");
                    notifier.notify_archive_error(&t.hash, &t.name, &err).await;
                }
            }
            continue;
        }

        // 2) Codec check for completed downloads still in qB
        if cfg.codec_check.enabled
            && cfg.codec_check.scan_completed_in_daemon
            && t.progress >= 1.0
            && !t.content_path.is_empty()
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
                                notifier
                                    .notify_codec_incompatible(
                                        &t.hash,
                                        &format_telegram_alert(&report),
                                    )
                                    .await;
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

        // 3) Dead torrent cleanup
        if let Some((reason, detail)) = classify_dead(&t, &cfg.dead_torrent, now) {
            if !path_ok_for_dead(&t, cfg) {
                continue;
            }
            dead += 1;
            info!(
                hash = %t.hash,
                name = %t.name,
                reason = reason.as_str(),
                state = %t.state,
                progress = t.progress,
                "dead torrent"
            );

            let record = build_record(
                &t,
                reason,
                &detail,
                cfg.dead_torrent.delete_files,
                cfg.daemon.dry_run,
                now,
            );

            if let Err(e) = append_audit(&cfg.dead_torrent.audit_log, &record) {
                let err = format!("{e:#}");
                error!(
                    hash = %t.hash,
                    error = %err,
                    "audit log failed; skip delete to avoid unlogged removal"
                );
                notifier
                    .notify_archive_error(&t.hash, &t.name, &format!("audit failed: {err}"))
                    .await;
                continue;
            }

            if let Err(e) = client
                .delete_torrent(&t.hash, cfg.dead_torrent.delete_files, cfg.daemon.dry_run)
                .await
            {
                let err = format!("{e:#}");
                error!(hash = %t.hash, error = %err, "dead torrent delete failed");
                notifier
                    .notify_archive_error(&t.hash, &t.name, &format!("dead delete failed: {err}"))
                    .await;
                continue;
            }
            info!(hash = %t.hash, reason = reason.as_str(), "dead torrent removed");

            let line = format!(
                "{} | {} | prog={:.3} | state={} | hash={}",
                reason.as_str(),
                truncate(&t.name, 80),
                t.progress,
                t.state,
                &t.hash[..t.hash.len().min(12)]
            );
            if notifier.batch_dead {
                dead_lines.push(line);
            } else {
                notifier.notify_dead_one(&line).await;
            }
        }
    }

    // prune alerted entries for gone torrents? keep for telegram delete path
    let _ = live_hashes;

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
    }

    #[test]
    fn combined_check_exit_code_prefers_findings() {
        assert_eq!(combine_check_codes(0, 0), 0);
        assert_eq!(combine_check_codes(3, 3), 3);
        assert_eq!(combine_check_codes(3, 2), 2);
        assert_eq!(combine_check_codes(1, 2), 1);
    }
}
