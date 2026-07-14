mod code;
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

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::dead::{append_audit, build_record, classify_dead, now_unix, path_ok_for_dead};
use crate::notify::Notifier;
use crate::process::process_torrent;
use crate::qb::{is_eligible, QbClient};

#[derive(Debug, Parser)]
#[command(name = "qb-manager", about = "qBittorrent archive manager")]
struct Cli {
    /// Path to config.yaml
    #[arg(short, long, default_value = "config.yaml")]
    config: PathBuf,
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
        "notify"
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

    while running.load(Ordering::SeqCst) {
        match poll_once(&cfg, &mut client, &notifier) {
            Ok(()) => notifier.on_poll_ok(),
            Err(e) => {
                error!(error = %format!("{e:#}"), "poll failed");
                notifier.on_poll_err(&format!("{e:#}"));
            }
        }

        let steps = cfg.daemon.poll_interval_secs.max(1);
        for _ in 0..steps {
            if !running.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    info!("qb-manager stopped");
    Ok(())
}

fn poll_once(cfg: &Config, client: &mut QbClient, notifier: &Notifier) -> Result<()> {
    let torrents = client.list_torrents()?;
    let mut archived = 0usize;
    let mut dead = 0usize;
    let now = now_unix();
    let mut dead_lines: Vec<String> = Vec::new();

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

        // 2) Dead torrent cleanup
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
                notifier.notify_archive_error(&t.hash, &t.name, &format!("dead delete failed: {err}"));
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

    if !dead_lines.is_empty() {
        notifier.notify_dead_batch(&dead_lines);
    }

    if archived == 0 && dead == 0 {
        info!("no archive/dead torrents");
    } else {
        info!(archived, dead, "poll done");
    }
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>())
    }
}
