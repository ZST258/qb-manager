mod code;
mod config;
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
        min_ratio = cfg.rules.min_ratio,
        min_file_size_mb = cfg.rules.min_file_size_mb,
        "rules"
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
    let mut eligible = 0usize;
    for mut t in torrents {
        let host_path = cfg.map_to_host(std::path::Path::new(&t.content_path));
        if !is_eligible(
            &t,
            cfg.rules.min_ratio,
            &cfg.paths.download_dir,
            &host_path,
        ) {
            continue;
        }
        // Process on host filesystem path.
        t.content_path = host_path.to_string_lossy().into_owned();
        eligible += 1;
        info!(
            hash = %t.hash,
            name = %t.name,
            ratio = t.ratio,
            state = %t.state,
            content_path = %t.content_path,
            "eligible torrent"
        );

        if let Err(e) = client.delete_torrent(&t.hash, cfg.daemon.dry_run) {
            error!(hash = %t.hash, error = %format!("{e:#}"), "delete torrent failed");
            continue;
        }

        if !cfg.daemon.dry_run {
            thread::sleep(Duration::from_millis(500));
        }

        match process_torrent(cfg, &t) {
            Ok(dest) => info!(hash = %t.hash, dest = %dest.display(), "processed"),
            Err(e) => error!(hash = %t.hash, error = %format!("{e:#}"), "process failed"),
        }
    }
    if eligible == 0 {
        info!("no eligible torrents");
    } else {
        info!(eligible, "poll done");
    }
    Ok(())
}
