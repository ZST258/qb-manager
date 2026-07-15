mod code;
mod codec;
mod config;
mod dead;
mod dup;
mod faststart;
mod notify;
mod process;
mod qb;
mod search;
mod skip_small;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::codec::{
    bad_summary, check_path, find_hash_by_short, format_report, format_telegram_alert, log_report,
    CheckStatus, CodecState,
};
use crate::config::Config;
use crate::dead::{append_audit, build_record, classify_dead, now_unix, path_ok_for_dead};
use crate::dup::{
    build_library_index, check_duplicate, find_hash_by_short as find_dup_hash_by_short,
    format_report as format_dup_report, format_telegram_alert as format_dup_telegram,
    log_report as log_dup_report, match_summary, DupState, DupStatus,
};
use crate::faststart::{format_summary as format_faststart_summary, faststart_tree, FaststartAction};
use crate::notify::{CodecAction, DupAction, Notifier, TgAction};
use crate::process::process_torrent;
use crate::qb::{is_eligible, QbClient};
use crate::search::{format_hit, search_library, search_qb};
use crate::skip_small::skip_small_files_in_active;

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
    /// Run archive / dead / codec / dup daemon (default)
    Daemon,
    /// Search library + qB by code / prefix / name (like grep)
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
    Dup {
        /// Code or free-form name
        query: String,
        /// Force Telegram alert even if already alerted
        #[arg(long)]
        force_notify: bool,
    },
    /// Check whether a torrent/path is Direct Play compatible (H.264+AAC/MP3)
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
    Faststart {
        /// File or directory (e.g. /emby/pikpak or a single .mp4)
        #[arg(long)]
        path: PathBuf,
        /// List actions only; do not write files
        #[arg(long)]
        dry_run: bool,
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

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let is_daemon = matches!(cli.command, None | Some(Commands::Daemon));
    let default_filter = if is_daemon { "info" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter)),
        )
        .with_target(false)
        .init();

    let cfg = Config::load(&cli.config)
        .with_context(|| format!("load config {}", cli.config.display()))?;

    match cli.command.unwrap_or(Commands::Daemon) {
        Commands::Daemon => run_daemon(cfg),
        Commands::Grep {
            query,
            lib_only,
            qb_only,
            quiet,
        } => {
            let code = run_grep(&cfg, &query, lib_only, qb_only, quiet)?;
            std::process::exit(code);
        }
        Commands::Dup { query, force_notify } => {
            let code = run_check_dup(&cfg, None, Some(query), force_notify)?;
            std::process::exit(code);
        }
        Commands::CheckFormat {
            hash,
            path,
            name,
            force_notify,
        } => {
            let code = run_check_format(&cfg, hash, path, name, force_notify)?;
            std::process::exit(code);
        }
        Commands::CheckDup {
            hash,
            name,
            force_notify,
        } => {
            let code = run_check_dup(&cfg, hash, name, force_notify)?;
            std::process::exit(code);
        }
        Commands::Faststart { path, dry_run } => {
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

/// Exit: 0 = hits, 1 = no match, 2 = error (via Result)
fn run_grep(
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
        let torrents = client.list_torrents()?;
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

fn run_daemon(cfg: Config) -> Result<()> {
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

    let mut notifier = Notifier::from_config(&cfg);
    if notifier.is_enabled() {
        notifier.notify_startup();
    }

    let mut client = QbClient::new(&cfg)?;
    match client.version() {
        Ok(v) => info!(version = %v, "connected to qBittorrent"),
        Err(e) => warn!(error = %e, "failed to query app/version (will retry in loop)"),
    }

    let mut codec_state = CodecState::load(&cfg.codec_check.state_file);
    let mut dup_state = DupState::load(&cfg.dup_check.state_file);
    let mut tg_offset: i64 = 0;
    let mut secs_since_dup_scan: u64 = cfg.dup_check.new_torrent_scan_secs; // scan on first loop

    while running.load(Ordering::SeqCst) {
        // handle telegram decisions first
        handle_telegram_actions(
            &cfg,
            &mut client,
            &notifier,
            &mut codec_state,
            &mut dup_state,
            &mut tg_offset,
        );

        match poll_once(
            &cfg,
            &mut client,
            &notifier,
            &mut codec_state,
            &mut dup_state,
            &mut secs_since_dup_scan,
        ) {
            Ok(()) => notifier.on_poll_ok(),
            Err(e) => {
                error!(error = %format!("{e:#}"), "poll failed");
                notifier.on_poll_err(&format!("{e:#}"));
            }
        }

        let steps = cfg.daemon.poll_interval_secs.max(1);
        for i in 0..steps {
            if !running.load(Ordering::SeqCst) {
                break;
            }
            // light poll for callbacks every second while waiting
            if notifier.is_enabled() {
                handle_telegram_actions(
                    &cfg,
                    &mut client,
                    &notifier,
                    &mut codec_state,
                    &mut dup_state,
                    &mut tg_offset,
                );
            }
            // drain qB container queue frequently (external program path)
            if cfg.codec_check.enabled && i % 5 == 0 {
                let n = drain_codec_queue(&cfg, &mut client, &notifier, &mut codec_state);
                if n > 0 {
                    info!(n, "codec queue drained mid-wait");
                }
            }
            if cfg.dup_check.enabled && i % 5 == 0 {
                let n = drain_dup_queue(&cfg, &mut client, &notifier, &mut dup_state);
                if n > 0 {
                    info!(n, "dup queue drained mid-wait");
                }
            }
            secs_since_dup_scan = secs_since_dup_scan.saturating_add(1);
            // mid-wait new-torrent scan on configured interval (default 300s)
            if cfg.dup_check.enabled
                && cfg.dup_check.scan_new_in_daemon
                && secs_since_dup_scan >= cfg.dup_check.new_torrent_scan_secs
            {
                match scan_new_torrents_dup(&cfg, &mut client, &notifier, &mut dup_state) {
                    Ok(n) if n > 0 => info!(n, "dup new-torrent scan mid-wait"),
                    Ok(_) => {}
                    Err(e) => warn!(error = %format!("{e:#}"), "dup new-torrent scan failed"),
                }
                secs_since_dup_scan = 0;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    info!("qb-manager stopped");
    Ok(())
}

fn run_check_format(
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
            .torrent_by_hash(&h)?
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
                notifier.notify_codec_incompatible(&report.hash, &format_telegram_alert(&report));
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

fn handle_telegram_actions(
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
    let actions = notifier.poll_callbacks(offset);
    for act in actions {
        let parsed = match Notifier::parse_tg_action(&act.data) {
            Some(a) => a,
            None => {
                let _ = notifier.answer_callback(&act.id, Some("unknown action"));
                continue;
            }
        };
        match parsed {
            TgAction::Codec(CodecAction::Ignore { hash_short }) => {
                let Some(full) = find_hash_by_short(codec_state, &hash_short) else {
                    let _ = notifier.answer_callback(&act.id, Some("unknown hash"));
                    continue;
                };
                if let Some(e) = codec_state.get(&full).cloned() {
                    codec_state.set(&full, "ignored", &e.name, &e.content_path, &e.bad_summary);
                } else {
                    codec_state.set(&full, "ignored", "", "", "");
                }
                let _ = codec_state.save(&cfg.codec_check.state_file);
                let _ = notifier.answer_callback(&act.id, Some("已忽略"));
                if let Some(mid) = act.message_id {
                    let _ = notifier.edit_message(
                        mid,
                        &format!("[qb-manager] 已忽略\nhash={full}\n不再告警"),
                    );
                }
                info!(hash = %full, "codec alert ignored via telegram");
            }
            TgAction::Codec(CodecAction::Delete { hash_short }) => {
                let Some(full) = find_hash_by_short(codec_state, &hash_short).or_else(|| {
                    resolve_hash_from_live(client, &hash_short)
                }) else {
                    let _ = notifier.answer_callback(&act.id, Some("unknown hash"));
                    continue;
                };

                let entry = codec_state.get(&full).cloned();
                let content_path = entry
                    .as_ref()
                    .map(|e| e.content_path.clone())
                    .unwrap_or_default();
                let name = entry
                    .as_ref()
                    .map(|e| e.name.clone())
                    .unwrap_or_default();

                let err_msg = delete_torrent_and_files(cfg, client, &full, &content_path);

                codec_state.set(
                    &full,
                    "deleted",
                    &name,
                    &content_path,
                    entry
                        .as_ref()
                        .map(|e| e.bad_summary.as_str())
                        .unwrap_or(""),
                );
                let _ = codec_state.save(&cfg.codec_check.state_file);

                if let Some(e) = err_msg {
                    let _ = notifier.answer_callback(&act.id, Some("部分失败，见消息"));
                    if let Some(mid) = act.message_id {
                        let _ = notifier.edit_message(
                            mid,
                            &format!(
                                "[qb-manager] 删除请求已处理（可能部分失败）\nhash={full}\nname={name}\nerror={e}"
                            ),
                        );
                    }
                } else {
                    let _ = notifier.answer_callback(&act.id, Some("已删除"));
                    if let Some(mid) = act.message_id {
                        let _ = notifier.edit_message(
                            mid,
                            &format!("[qb-manager] 已删除种子+文件\nhash={full}\nname={name}"),
                        );
                    }
                }
            }
            TgAction::Dup(DupAction::Ignore { hash_short }) => {
                let Some(full) = find_dup_hash_by_short(dup_state, &hash_short) else {
                    let _ = notifier.answer_callback(&act.id, Some("unknown hash"));
                    continue;
                };
                if let Some(e) = dup_state.get(&full).cloned() {
                    dup_state.set(&full, "ignored", &e.code, &e.name, &e.match_summary);
                } else {
                    dup_state.set(&full, "ignored", "", "", "");
                }
                let _ = dup_state.save(&cfg.dup_check.state_file);
                let _ = notifier.answer_callback(&act.id, Some("已保留"));
                if let Some(mid) = act.message_id {
                    let _ = notifier.edit_message(
                        mid,
                        &format!("[qb-manager] 重复任务已保留\nhash={full}\n不再告警"),
                    );
                }
                info!(hash = %full, "dup alert ignored via telegram");
            }
            TgAction::Dup(DupAction::Delete { hash_short }) => {
                let Some(full) = find_dup_hash_by_short(dup_state, &hash_short).or_else(|| {
                    resolve_hash_from_live(client, &hash_short)
                }) else {
                    let _ = notifier.answer_callback(&act.id, Some("unknown hash"));
                    continue;
                };

                let entry = dup_state.get(&full).cloned();
                let name = entry
                    .as_ref()
                    .map(|e| e.name.clone())
                    .unwrap_or_default();
                let code = entry
                    .as_ref()
                    .map(|e| e.code.clone())
                    .unwrap_or_default();
                let summary = entry
                    .as_ref()
                    .map(|e| e.match_summary.clone())
                    .unwrap_or_default();

                // resolve content path from live torrent if possible
                let content_path = client
                    .torrent_by_hash(&full)
                    .ok()
                    .flatten()
                    .map(|t| {
                        cfg.map_to_host(std::path::Path::new(&t.content_path))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .unwrap_or_default();

                let err_msg = delete_torrent_and_files(cfg, client, &full, &content_path);

                dup_state.set(&full, "deleted", &code, &name, &summary);
                let _ = dup_state.save(&cfg.dup_check.state_file);

                if let Some(e) = err_msg {
                    let _ = notifier.answer_callback(&act.id, Some("部分失败，见消息"));
                    if let Some(mid) = act.message_id {
                        let _ = notifier.edit_message(
                            mid,
                            &format!(
                                "[qb-manager] 重复任务删除（可能部分失败）\nhash={full}\nname={name}\nerror={e}"
                            ),
                        );
                    }
                } else {
                    let _ = notifier.answer_callback(&act.id, Some("已删除"));
                    if let Some(mid) = act.message_id {
                        let _ = notifier.edit_message(
                            mid,
                            &format!(
                                "[qb-manager] 已删除重复任务+文件\nhash={full}\nname={name}\ncode={code}"
                            ),
                        );
                    }
                }
            }
        }
    }
}

fn resolve_hash_from_live(client: &mut QbClient, hash_short: &str) -> Option<String> {
    client.list_torrents().ok().and_then(|list| {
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
fn delete_torrent_and_files(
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
    match client.delete_torrent(full, true, false) {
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

fn drain_codec_queue(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
) -> usize {
    if !cfg.codec_check.enabled {
        return 0;
    }
    let queue_path = &cfg.codec_check.queue_file;
    let raw = match std::fs::read_to_string(queue_path) {
        Ok(s) if !s.trim().is_empty() => s,
        _ => return 0,
    };
    // clear queue first to avoid reprocessing on crash mid-way duplicates are ok (state dedupes)
    if let Err(e) = std::fs::write(queue_path, "") {
        warn!(error = %e, path = %queue_path.display(), "failed to clear codec queue");
    }
    let mut alerted = 0usize;
    for line in raw.lines() {
        let hash = line.trim();
        if hash.is_empty() || hash == "test_hash_demo" {
            continue;
        }
        match process_codec_hash(cfg, client, notifier, codec_state, hash, false) {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => warn!(hash = %hash, error = %format!("{e:#}"), "queue codec check failed"),
        }
    }
    if alerted > 0 {
        info!(alerted, "codec queue processed");
    }
    alerted
}

/// Returns Ok(true) if a new incompatible alert was sent.
fn process_codec_hash(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    hash: &str,
    force_notify: bool,
) -> Result<bool> {
    let t = match client.torrent_by_hash(hash)? {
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
    let report = check_path(cfg, &host, &t.hash, &t.name)?;
    log_report(&report);
    match report.status {
        CheckStatus::Ok => {
            if codec_state.get(&report.hash).is_some() {
                codec_state.remove(&report.hash);
                let _ = codec_state.save(&cfg.codec_check.state_file);
            }
            Ok(false)
        }
        CheckStatus::NoMedia => Ok(false),
        CheckStatus::Incompatible => {
            let prev = codec_state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify {
                notifier.notify_codec_incompatible(&report.hash, &format_telegram_alert(&report));
                codec_state.set(
                    &report.hash,
                    "alerted",
                    &report.name,
                    &report.content_path,
                    &bad_summary(&report),
                );
                let _ = codec_state.save(&cfg.codec_check.state_file);
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }
}

fn run_check_dup(
    cfg: &Config,
    hash: Option<String>,
    name: Option<String>,
    force_notify: bool,
) -> Result<i32> {
    if !cfg.dup_check.enabled {
        bail!("dup_check.enabled is false");
    }

    let mut client = QbClient::new(cfg)?;
    let torrents = client.list_torrents()?;
    let library = if cfg.dup_check.check_library {
        build_library_index(cfg)
    } else {
        std::collections::HashMap::new()
    };

    let (hash_s, name_s, content_path) = if let Some(h) = hash {
        let t = client
            .torrent_by_hash(&h)?
            .with_context(|| format!("torrent not found: {h}"))?;
        let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
        (t.hash, t.name, host.to_string_lossy().into_owned())
    } else if let Some(n) = name {
        ("name".to_string(), n, String::new())
    } else {
        bail!("provide --hash or --name");
    };

    let report = check_duplicate(cfg, &hash_s, &name_s, &content_path, &torrents, &library);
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
                notifier.notify_duplicate(&report.hash, &format_dup_telegram(&report));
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
                    notifier.notify_duplicate("name", &format_dup_telegram(&report));
                }
            } else {
                info!(hash = %report.hash, prev = ?prev, "dup: skip notify (already handled)");
            }
            Ok(2)
        }
    }
}

fn drain_dup_queue(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
) -> usize {
    if !cfg.dup_check.enabled {
        return 0;
    }
    let queue_path = &cfg.dup_check.queue_file;
    let raw = match std::fs::read_to_string(queue_path) {
        Ok(s) if !s.trim().is_empty() => s,
        _ => return 0,
    };
    if let Err(e) = std::fs::write(queue_path, "") {
        warn!(error = %e, path = %queue_path.display(), "failed to clear dup queue");
    }
    let mut alerted = 0usize;
    let torrents = match client.list_torrents() {
        Ok(t) => t,
        Err(e) => {
            warn!(error = %format!("{e:#}"), "dup queue: list torrents failed");
            return 0;
        }
    };
    let library = if cfg.dup_check.check_library {
        build_library_index(cfg)
    } else {
        std::collections::HashMap::new()
    };
    for line in raw.lines() {
        let hash = line.trim();
        if hash.is_empty() {
            continue;
        }
        match process_dup_hash(cfg, client, notifier, dup_state, &torrents, &library, hash, false)
        {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => warn!(hash = %hash, error = %format!("{e:#}"), "queue dup check failed"),
        }
    }
    if alerted > 0 {
        info!(alerted, "dup queue processed");
    }
    alerted
}

/// Returns Ok(true) if a new duplicate alert was sent.
fn process_dup_hash(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
    torrents: &[crate::qb::Torrent],
    library: &std::collections::HashMap<String, PathBuf>,
    hash: &str,
    force_notify: bool,
) -> Result<bool> {
    let t = match client.torrent_by_hash(hash)? {
        Some(t) => Some(t),
        None => torrents
            .iter()
            .find(|x| x.hash.eq_ignore_ascii_case(hash) || x.hash.starts_with(hash))
            .cloned(),
    };
    let Some(t) = t else {
        warn!(%hash, "dup: torrent not found");
        return Ok(false);
    };
    let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
    let report = check_duplicate(
        cfg,
        &t.hash,
        &t.name,
        &host.to_string_lossy(),
        torrents,
        library,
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
                notifier.notify_duplicate(&report.hash, &format_dup_telegram(&report));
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
fn scan_new_torrents_dup(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
) -> Result<usize> {
    if !cfg.dup_check.enabled || !cfg.dup_check.scan_new_in_daemon {
        return Ok(0);
    }
    let torrents = client.list_torrents()?;
    let library = if cfg.dup_check.check_library {
        build_library_index(cfg)
    } else {
        std::collections::HashMap::new()
    };

    // first run: seed seen set without alerting (avoid storm on restart)
    if dup_state.seen_hashes.is_empty() && !torrents.is_empty() {
        for t in &torrents {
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
    for t in &torrents {
        if dup_state.has_seen(&t.hash) {
            continue;
        }
        dirty = true;
        match process_dup_hash(
            cfg,
            client,
            notifier,
            dup_state,
            &torrents,
            &library,
            &t.hash,
            false,
        ) {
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

fn poll_once(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    secs_since_dup_scan: &mut u64,
) -> Result<()> {
    // Process external-program queue from qB container first
    let mut codec_alerted = drain_codec_queue(cfg, client, notifier, codec_state);
    let mut dup_alerted = drain_dup_queue(cfg, client, notifier, dup_state);

    // new-torrent dup scan if interval elapsed
    if cfg.dup_check.enabled
        && cfg.dup_check.scan_new_in_daemon
        && *secs_since_dup_scan >= cfg.dup_check.new_torrent_scan_secs
    {
        match scan_new_torrents_dup(cfg, client, notifier, dup_state) {
            Ok(n) => dup_alerted += n,
            Err(e) => warn!(error = %format!("{e:#}"), "dup scan in poll_once failed"),
        }
        *secs_since_dup_scan = 0;
    }

    let torrents = client.list_torrents()?;

    // Download-time: priority=0 for small files (no Telegram). Archive delete_small_files kept.
    let skip_small_n = match skip_small_files_in_active(cfg, client, &torrents) {
        Ok(n) => n,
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
                match check_path(cfg, std::path::Path::new(&t.content_path), &t.hash, &t.name) {
                    Ok(report) => {
                        log_report(&report);
                        codec_ok_for_faststart = report.status == CheckStatus::Ok;
                        if report.status == CheckStatus::Incompatible {
                            let prev = codec_state.get(&t.hash).map(|e| e.status.clone());
                            if prev.as_deref() != Some("ignored")
                                && prev.as_deref() != Some("deleted")
                                && prev.as_deref() != Some("alerted")
                            {
                                notifier.notify_codec_incompatible(
                                    &t.hash,
                                    &format_telegram_alert(&report),
                                );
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
                    Err(e) => warn!(hash = %t.hash, error = %format!("{e:#}"), "codec check failed"),
                }
            }

            if let Err(e) = client.delete_torrent(&t.hash, false, cfg.daemon.dry_run) {
                let err = format!("{e:#}");
                error!(hash = %t.hash, error = %err, "archive delete torrent failed");
                notifier.notify_archive_error(&t.hash, &t.name, &err);
                continue;
            }

            if !cfg.daemon.dry_run {
                thread::sleep(Duration::from_millis(500));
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
                                let err = format!(
                                    "faststart failed for {} file(s)",
                                    sum.failed
                                );
                                error!(hash = %t.hash, error = %err, "archive aborted");
                                notifier.notify_archive_error(&t.hash, &t.name, &err);
                                continue;
                            }
                        }
                        Err(e) => {
                            let err = format!("{e:#}");
                            warn!(hash = %t.hash, error = %err, "faststart on archive error");
                            if cfg.faststart.fail_archive_on_error {
                                notifier.notify_archive_error(&t.hash, &t.name, &err);
                                continue;
                            }
                        }
                    }
                }
            }

            match process_torrent(cfg, &t) {
                Ok(dest) => {
                    info!(hash = %t.hash, dest = %dest.display(), "archived");
                    notifier.notify_archive_success(&t.hash, &t.name, &dest.display().to_string());
                }
                Err(e) => {
                    let err = format!("{e:#}");
                    error!(hash = %t.hash, error = %err, "archive process failed");
                    notifier.notify_archive_error(&t.hash, &t.name, &err);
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
                let prev = codec_state.get(&t.hash).map(|e| e.status.clone());
                let skip = matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
                if !skip {
                    match check_path(cfg, &host, &t.hash, &t.name) {
                        Ok(report) => {
                            if report.status == CheckStatus::Incompatible {
                                log_report(&report);
                                notifier.notify_codec_incompatible(
                                    &t.hash,
                                    &format_telegram_alert(&report),
                                );
                                codec_state.set(
                                    &t.hash,
                                    "alerted",
                                    &t.name,
                                    &host.to_string_lossy(),
                                    &bad_summary(&report),
                                );
                                let _ = codec_state.save(&cfg.codec_check.state_file);
                                codec_alerted += 1;
                            } else if report.status == CheckStatus::Ok {
                                // optional: mark ok silently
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
                notifier.notify_archive_error(&t.hash, &t.name, &format!("audit failed: {err}"));
                continue;
            }

            if let Err(e) =
                client.delete_torrent(&t.hash, cfg.dead_torrent.delete_files, cfg.daemon.dry_run)
            {
                let err = format!("{e:#}");
                error!(hash = %t.hash, error = %err, "dead torrent delete failed");
                notifier
                    .notify_archive_error(&t.hash, &t.name, &format!("dead delete failed: {err}"));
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
                notifier.notify_dead_one(&line);
            }
        }
    }

    // prune alerted entries for gone torrents? keep for telegram delete path
    let _ = live_hashes;

    if !dead_lines.is_empty() {
        notifier.notify_dead_batch(&dead_lines);
    }

    if archived == 0 && dead == 0 && codec_alerted == 0 && dup_alerted == 0 && skip_small_n == 0 {
        info!("no archive/dead/codec/dup/skip_small work");
    } else {
        info!(
            archived,
            dead,
            codec_alerted,
            dup_alerted,
            skip_small_n,
            "poll done"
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
