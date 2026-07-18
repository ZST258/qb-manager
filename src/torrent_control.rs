use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::qb::{QbClient, Torrent};
use crate::state::StateStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentRole {
    Reader,
    Proposer,
    Admin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentCommand {
    Start,
    Stop,
    Recheck,
    Reannounce,
    ForceStart(bool),
    Delete { delete_files: bool },
    Manage,
    Unmanage,
}

#[derive(Debug, Clone, Serialize)]
pub struct TorrentCommandOutcome {
    pub hash: String,
    pub name: String,
    pub action: String,
    pub final_state: Option<String>,
}

pub fn managed_torrents(cfg: &Config, torrents: Vec<Torrent>) -> Vec<Torrent> {
    torrents
        .into_iter()
        .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        .collect()
}

pub fn resolve_managed(cfg: &Config, torrents: &[Torrent], selector: &str) -> Result<Torrent> {
    let selector = selector.trim();
    if selector.len() < 8 || !selector.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("torrent selector must be a full hash or unique hexadecimal prefix of at least 8 characters");
    }
    let matches = torrents
        .iter()
        .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        .filter(|torrent| {
            torrent
                .hash
                .to_ascii_lowercase()
                .starts_with(&selector.to_ascii_lowercase())
        })
        .cloned()
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [torrent] => Ok(torrent.clone()),
        [] => bail!("managed torrent not found"),
        _ => bail!("torrent hash prefix is ambiguous"),
    }
}

pub async fn execute(
    cfg: &Config,
    client: &mut QbClient,
    state: &StateStore,
    selector: &str,
    command: TorrentCommand,
) -> Result<TorrentCommandOutcome> {
    cfg.require_mutation("torrent control operation")?;
    let listed = if crate::control::global_read_model_is_installed() {
        crate::control::current_torrents()?
    } else {
        // Offline administrative commands have no daemon snapshot. The instance lock held by
        // their caller guarantees that this cannot compete with the daemon's read broker.
        client.list_torrents().await?
    };
    let initial = if command == TorrentCommand::Manage {
        if !matches!(selector.len(), 40 | 64)
            || !selector.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            bail!("manage requires one full 40- or 64-character hash");
        }
        crate::control::submodule_torrent(client, selector)
            .await?
            .context("torrent not found")?
    } else {
        resolve_managed(cfg, &listed, selector)?
    };
    let live = crate::control::submodule_torrent(client, &initial.hash)
        .await?
        .context("torrent disappeared before operation")?;
    if live.added_on != initial.added_on {
        bail!("torrent identity changed before operation");
    }
    if command != TorrentCommand::Manage && !cfg.tags_are_managed(&live.tags) {
        bail!("torrent is no longer managed; required tags were removed");
    }
    if let Some(job) = state.archive_job(&live.hash)? {
        if !matches!(job.state.as_str(), "completed" | "cancelled") {
            bail!(
                "torrent has unfinished archive job in state {}; control operation refused",
                job.state
            );
        }
    }

    let action = match command {
        TorrentCommand::Start => {
            client.start_torrent(&live.hash).await?;
            "start"
        }
        TorrentCommand::Stop => {
            client.stop_torrent(&live.hash).await?;
            "stop"
        }
        TorrentCommand::Recheck => {
            client.recheck_torrent(&live.hash).await?;
            "recheck"
        }
        TorrentCommand::Reannounce => {
            client.reannounce_torrent(&live.hash).await?;
            "reannounce"
        }
        TorrentCommand::ForceStart(value) => {
            client.set_force_start(&live.hash, value).await?;
            if value {
                "force_start"
            } else {
                "force_stop"
            }
        }
        TorrentCommand::Delete { delete_files } => {
            if delete_files {
                if live.content_path.is_empty() {
                    bail!("cannot delete data without a concrete content path");
                }
                let mapped = cfg.map_to_host(Path::new(&live.content_path));
                cfg.validate_download_path(&mapped)?;
            }
            client
                .delete_torrent(&live.hash, delete_files, false)
                .await?;
            match crate::control::next_submodule_torrent(client, &live.hash).await {
                Ok(None) => {}
                Ok(Some(_)) => {
                    bail!("qBittorrent accepted delete but still reports the exact torrent hash")
                }
                Err(error) => {
                    return Err(error).context(
                        "qBittorrent delete was accepted but exact absence could not be verified",
                    )
                }
            }
            return Ok(TorrentCommandOutcome {
                hash: live.hash,
                name: live.name,
                action: if delete_files {
                    "delete_files"
                } else {
                    "delete"
                }
                .to_string(),
                final_state: None,
            });
        }
        TorrentCommand::Manage => {
            let candidate = if live.save_path.is_empty() {
                &live.content_path
            } else {
                &live.save_path
            };
            if candidate.is_empty() || cfg.validate_download_path(Path::new(candidate)).is_err() {
                bail!("unmanaged torrent is outside the managed download directory");
            }
            client
                .add_tags(&live.hash, &cfg.safety.required_tags)
                .await?;
            "manage"
        }
        TorrentCommand::Unmanage => {
            crate::automation::TorrentAutomationState::suppress_retag(
                &live,
                &listed,
                &cfg.runtime.job_dir.join("torrent-automation-state.json"),
            )?;
            client
                .remove_tags(&live.hash, &cfg.safety.required_tags)
                .await?;
            "unmanage"
        }
    };
    let after = crate::control::next_submodule_torrent(client, &live.hash).await?;
    if command == TorrentCommand::Unmanage {
        if after
            .as_ref()
            .is_some_and(|torrent| cfg.tags_are_managed(&torrent.tags))
        {
            bail!("qBittorrent still reports all required tags after unmanage");
        }
    } else if command == TorrentCommand::Manage
        && !after
            .as_ref()
            .is_some_and(|torrent| cfg.tags_are_managed(&torrent.tags))
    {
        bail!("qBittorrent did not apply all required tags");
    }
    Ok(TorrentCommandOutcome {
        hash: live.hash,
        name: live.name,
        action: action.to_string(),
        final_state: after.map(|torrent| torrent.state),
    })
}
