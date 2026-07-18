use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::Config;
use crate::qb::{is_download_complete, is_under_dir, QbClient, Torrent};
use crate::snapshot::TorrentSnapshot;

const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentAutomationState {
    #[serde(default = "state_version")]
    version: u32,
    #[serde(default)]
    auto_tag_enabled: bool,
    #[serde(default)]
    processed: HashMap<String, i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutomationOutcome {
    pub tagged: usize,
    pub force_start_cleared: usize,
    pub snapshot_changed: bool,
}

fn state_version() -> u32 {
    STATE_VERSION
}

impl TorrentAutomationState {
    pub fn uninitialized() -> Self {
        Self {
            version: STATE_VERSION,
            ..Self::default()
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::uninitialized());
        }
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let state: Self =
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
        if state.version != STATE_VERSION {
            anyhow::bail!(
                "unsupported torrent automation state version {}",
                state.version
            );
        }
        Ok(state)
    }

    /// Corrupt state must never make every existing torrent look newly added. Seed a fresh
    /// baseline and require a successful durable write before automatic tagging resumes.
    pub fn fail_closed_baseline(torrents: &[Torrent]) -> Self {
        Self {
            version: STATE_VERSION,
            auto_tag_enabled: true,
            processed: torrent_keys(torrents),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        let temp = temporary_path(path);
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))?;
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Publish the false -> true transition only after the complete current snapshot is durable.
    pub fn prepare_enabled_baseline(&mut self, torrents: &[Torrent], path: &Path) -> Result<bool> {
        if self.auto_tag_enabled {
            return Ok(false);
        }
        self.processed = torrent_keys(torrents);
        self.auto_tag_enabled = true;
        self.save(path)?;
        Ok(true)
    }

    pub fn suppress_retag(torrent: &Torrent, baseline: &[Torrent], path: &Path) -> Result<()> {
        let mut state = Self::load(path).unwrap_or_else(|_| Self::fail_closed_baseline(baseline));
        if !state.auto_tag_enabled {
            state.processed = torrent_keys(baseline);
        }
        state.auto_tag_enabled = true;
        state
            .processed
            .insert(torrent.hash.clone(), torrent.added_on);
        state.save(path)
    }
}

pub async fn reconcile(
    cfg: &Config,
    client: &mut QbClient,
    snapshot: &TorrentSnapshot,
    state: &mut TorrentAutomationState,
    state_path: &Path,
) -> Result<AutomationOutcome> {
    snapshot.require_authoritative()?;
    let torrents = snapshot.to_vec();
    let mut outcome = AutomationOutcome::default();
    let mut dirty = false;

    if !cfg.safety.auto_tag_new_torrents {
        if state.auto_tag_enabled {
            state.auto_tag_enabled = false;
            dirty = true;
        }
    } else if !state.auto_tag_enabled {
        state.prepare_enabled_baseline(&torrents, state_path)?;
        info!(
            count = state.processed.len(),
            "automatic tagging baseline created"
        );
    } else {
        let live: HashSet<&str> = torrents
            .iter()
            .map(|torrent| torrent.hash.as_str())
            .collect();
        let before = state.processed.len();
        state
            .processed
            .retain(|hash, _| live.contains(hash.as_str()));
        dirty |= before != state.processed.len();

        for torrent in &torrents {
            if state.processed.get(&torrent.hash) == Some(&torrent.added_on) {
                continue;
            }
            if !torrent_is_in_managed_download_dir(cfg, torrent) {
                state
                    .processed
                    .insert(torrent.hash.clone(), torrent.added_on);
                dirty = true;
                continue;
            }
            if !cfg.actions_enabled() {
                continue;
            }
            match client
                .add_tags(&torrent.hash, &cfg.safety.required_tags)
                .await
            {
                Ok(()) => {
                    state
                        .processed
                        .insert(torrent.hash.clone(), torrent.added_on);
                    dirty = true;
                    outcome.tagged += 1;
                    outcome.snapshot_changed = true;
                }
                Err(error) => warn!(
                    hash = %torrent.hash,
                    error = %format!("{error:#}"),
                    "automatic tagging failed; will retry"
                ),
            }
        }
    }

    if dirty {
        state.save(state_path)?;
    }

    if cfg.safety.clear_force_start_on_download_complete && cfg.actions_enabled() {
        let candidates = torrents
            .iter()
            .filter(|torrent| {
                torrent.force_start
                    && is_download_complete(torrent)
                    && cfg.tags_are_managed(&torrent.tags)
                    && torrent_is_in_managed_download_dir(cfg, torrent)
            })
            .map(|torrent| torrent.hash.clone())
            .collect::<Vec<_>>();
        if !candidates.is_empty() {
            if !client.share_limit_action_is_stop().await? {
                anyhow::bail!(
                    "refusing to clear Force Start: qBittorrent share-limit action is not Stop"
                );
            }
            for hash in candidates {
                let Some(live) = crate::control::submodule_torrent(client, &hash).await? else {
                    continue;
                };
                if !live.force_start
                    || !is_download_complete(&live)
                    || !cfg.tags_are_managed(&live.tags)
                    || !torrent_is_in_managed_download_dir(cfg, &live)
                {
                    continue;
                }
                match client.set_force_start(&live.hash, false).await {
                    Ok(()) => {
                        match crate::control::next_submodule_torrent(client, &live.hash).await? {
                            Some(after) if !after.force_start => {
                                outcome.force_start_cleared += 1;
                                outcome.snapshot_changed = true;
                                info!(hash = %live.hash, "cleared Force Start on completed torrent");
                            }
                            _ => warn!(hash = %live.hash, "Force Start remained set; will retry"),
                        }
                    }
                    Err(error) => warn!(
                        hash = %live.hash,
                        error = %format!("{error:#}"),
                        "failed to clear Force Start; will retry"
                    ),
                }
            }
        }
    }

    Ok(outcome)
}

fn torrent_keys(torrents: &[Torrent]) -> HashMap<String, i64> {
    torrents
        .iter()
        .map(|torrent| (torrent.hash.clone(), torrent.added_on))
        .collect()
}

fn torrent_is_in_managed_download_dir(cfg: &Config, torrent: &Torrent) -> bool {
    let candidate = if torrent.save_path.is_empty() {
        &torrent.content_path
    } else {
        &torrent.save_path
    };
    !candidate.is_empty()
        && is_under_dir(
            &cfg.map_to_host(Path::new(candidate)),
            &cfg.paths.download_dir,
        )
}

fn temporary_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("torrent-automation-state.json");
    path.with_file_name(format!(".{name}.{}.tmp", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn torrent(hash: &str, added_on: i64) -> Torrent {
        serde_json::from_value(serde_json::json!({
            "hash": hash,
            "name": "test",
            "progress": 0.5,
            "ratio": 0.0,
            "state": "downloading",
            "added_on": added_on
        }))
        .unwrap()
    }

    #[test]
    fn corrupt_state_recovery_baselines_every_visible_torrent() {
        let torrents = vec![torrent(&"a".repeat(40), 10), torrent(&"b".repeat(40), 20)];
        let state = TorrentAutomationState::fail_closed_baseline(&torrents);
        assert!(state.auto_tag_enabled);
        assert_eq!(state.processed.len(), 2);
    }

    #[test]
    fn state_round_trip_is_private_and_versioned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let state = TorrentAutomationState::fail_closed_baseline(&[torrent(&"a".repeat(40), 7)]);
        state.save(&path).unwrap();
        let loaded = TorrentAutomationState::load(&path).unwrap();
        assert_eq!(loaded.processed.get(&"a".repeat(40)), Some(&7));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
