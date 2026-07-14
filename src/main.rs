mod code;
mod config;
mod dead;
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

    let mut client = QbClient::new(&cfg)?;
    match client.version() {
        Ok(v) => info!(version = %v, "connected to qBittorrent"),
        Err(e) => warn!(error = %e, "failed to query app/version (will retry in loop)"),
    }

    while running.load(Ordering::SeqCst) {
        if let Err(e) = poll_once(&cfg, &mut client) {
            error!(error = %format!("{e:#}"), "poll failed");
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

fn poll_once(cfg: &Config, client: &mut QbClient) -> Result<()> {
    let torrents = client.list_torrents()?;
    let mut archived = 0usize;
    let mut dead = 0usize;
    let now = now_unix();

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
                error!(hash = %t.hash, error = %format!("{e:#}"), "archive delete torrent failed");
                continue;
            }

            if !cfg.daemon.dry_run {
                thread::sleep(Duration::from_millis(500));
            }

            match process_torrent(cfg, &t) {
                Ok(dest) => info!(hash = %t.hash, dest = %dest.display(), "archived"),
                Err(e) => error!(hash = %t.hash, error = %format!("{e:#}"), "archive process failed"),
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
                error!(
                    hash = %t.hash,
                    error = %format!("{e:#}"),
                    "audit log failed; skip delete to avoid unlogged removal"
                );
                continue;
            }

            if let Err(e) =
                client.delete_torrent(&t.hash, cfg.dead_torrent.delete_files, cfg.daemon.dry_run)
            {
                error!(hash = %t.hash, error = %format!("{e:#}"), "dead torrent delete failed");
                continue;
            }
            info!(hash = %t.hash, reason = reason.as_str(), "dead torrent removed");
        }
    }

    if archived == 0 && dead == 0 {
        info!("no archive/dead torrents");
    } else {
        info!(archived, dead, "poll done");
    }
    Ok(())
}
