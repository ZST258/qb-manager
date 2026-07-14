mod code;
mod codec;
mod config;
mod dead;
mod notify;
mod process;
mod qb;

use std::path::PathBuf;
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
use crate::notify::{CodecAction, Notifier};
use crate::process::process_torrent;
use crate::qb::{is_eligible, QbClient};

#[derive(Debug, Parser)]
#[command(name = "qb-manager", about = "qBittorrent archive manager")]
struct Cli {
    /// Path to config.yaml
    #[arg(short, long, global = true, default_value = "config.yaml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run archive / dead / codec daemon (default)
    Daemon,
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
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)
        .with_context(|| format!("load config {}", cli.config.display()))?;

    match cli.command.unwrap_or(Commands::Daemon) {
        Commands::Daemon => run_daemon(cfg),
        Commands::CheckFormat {
            hash,
            path,
            name,
            force_notify,
        } => {
            let code = run_check_format(&cfg, hash, path, name, force_notify)?;
            std::process::exit(code);
        }
    }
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
    let mut tg_offset: i64 = 0;

    while running.load(Ordering::SeqCst) {
        // handle telegram decisions first
        handle_telegram_actions(&cfg, &mut client, &notifier, &mut codec_state, &mut tg_offset);

        match poll_once(&cfg, &mut client, &notifier, &mut codec_state) {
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
    state: &mut CodecState,
    offset: &mut i64,
) {
    if !notifier.is_enabled() {
        return;
    }
    let actions = notifier.poll_callbacks(offset);
    for act in actions {
        let parsed = match Notifier::parse_codec_action(&act.data) {
            Some(a) => a,
            None => {
                let _ = notifier.answer_callback(&act.id, Some("unknown action"));
                continue;
            }
        };
        match parsed {
            CodecAction::Ignore { hash_short } => {
                let Some(full) = find_hash_by_short(state, &hash_short) else {
                    let _ = notifier.answer_callback(&act.id, Some("unknown hash"));
                    continue;
                };
                if let Some(e) = state.get(&full).cloned() {
                    state.set(&full, "ignored", &e.name, &e.content_path, &e.bad_summary);
                } else {
                    state.set(&full, "ignored", "", "", "");
                }
                let _ = state.save(&cfg.codec_check.state_file);
                let _ = notifier.answer_callback(&act.id, Some("已忽略"));
                if let Some(mid) = act.message_id {
                    let _ = notifier.edit_message(
                        mid,
                        &format!("[qb-manager] 已忽略\nhash={full}\n不再告警"),
                    );
                }
                info!(hash = %full, "codec alert ignored via telegram");
            }
            CodecAction::Delete { hash_short } => {
                let Some(full) = find_hash_by_short(state, &hash_short).or_else(|| {
                    // try live torrent list by short prefix
                    client.list_torrents().ok().and_then(|list| {
                        let mut m: Vec<String> = list
                            .into_iter()
                            .map(|t| t.hash)
                            .filter(|h| h.starts_with(&hash_short))
                            .collect();
                        if m.len() == 1 {
                            m.pop()
                        } else {
                            None
                        }
                    })
                }) else {
                    let _ = notifier.answer_callback(&act.id, Some("unknown hash"));
                    continue;
                };

                let entry = state.get(&full).cloned();
                let content_path = entry
                    .as_ref()
                    .map(|e| e.content_path.clone())
                    .unwrap_or_default();
                let name = entry
                    .as_ref()
                    .map(|e| e.name.clone())
                    .unwrap_or_default();

                let mut err_msg = None;
                if cfg.daemon.dry_run {
                    info!(hash = %full, "dry_run: would delete torrent+files via telegram");
                } else {
                    match client.delete_torrent(&full, true, false) {
                        Ok(()) => info!(hash = %full, "deleted torrent+files via telegram"),
                        Err(e) => {
                            // torrent may already be removed; still try remove files from dest/content
                            warn!(hash = %full, error = %format!("{e:#}"), "delete torrent failed; try files only");
                            err_msg = Some(format!("{e:#}"));
                        }
                    }
                    if !content_path.is_empty() {
                        let p = std::path::Path::new(&content_path);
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
                }

                state.set(
                    &full,
                    "deleted",
                    &name,
                    &content_path,
                    entry
                        .as_ref()
                        .map(|e| e.bad_summary.as_str())
                        .unwrap_or(""),
                );
                let _ = state.save(&cfg.codec_check.state_file);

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
        }
    }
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

fn poll_once(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
) -> Result<()> {
    // Process external-program queue from qB container first
    let mut codec_alerted = drain_codec_queue(cfg, client, notifier, codec_state);

    let torrents = client.list_torrents()?;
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
            if cfg.codec_check.enabled {
                match check_path(cfg, std::path::Path::new(&t.content_path), &t.hash, &t.name) {
                    Ok(report) => {
                        log_report(&report);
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

    if archived == 0 && dead == 0 && codec_alerted == 0 {
        info!("no archive/dead/codec torrents");
    } else {
        info!(archived, dead, codec_alerted, "poll done");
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
