//! During download: mark files below min_file_size as "do not download" (priority 0).
//! Does NOT replace archive-time delete_small_files — that stays in process.rs.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::qb::{QbClient, Torrent};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SkipSmallState {
    #[serde(default)]
    checked: HashMap<String, u64>,
}

impl SkipSmallState {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        crate::jobs::write_atomic(path, self)
    }
}

/// Returns number of files newly set to priority 0.
pub async fn skip_small_files_in_active(
    cfg: &Config,
    client: &mut QbClient,
    torrents: &[Torrent],
    state: &mut SkipSmallState,
) -> Result<(usize, bool)> {
    if !cfg.skip_small_files.enabled {
        return Ok((0, false));
    }
    let min = cfg.min_file_size_bytes() as i64;
    let mut total_skipped = 0usize;
    let mut torrents_touched = 0usize;
    let live: std::collections::HashSet<&str> = torrents
        .iter()
        .map(|torrent| torrent.hash.as_str())
        .collect();
    let old_len = state.checked.len();
    state.checked.retain(|hash, _| live.contains(hash.as_str()));
    let mut state_changed = state.checked.len() != old_len;

    for t in torrents {
        if !cfg.tags_are_managed(&t.tags) {
            continue;
        }
        if state.checked.get(&t.hash) == Some(&cfg.rules.min_file_size_mb) {
            continue;
        }
        if !torrent_has_metadata(t) {
            continue;
        }
        // Skip error/missing; meta still downloading already filtered above
        if matches!(
            t.state.as_str(),
            "error" | "missingFiles" | "checkingResumeData" | "moving"
        ) {
            continue;
        }

        let files = match client.list_files(&t.hash).await {
            Ok(f) => f,
            Err(e) => {
                warn!(
                    hash = %t.hash,
                    error = %format!("{e:#}"),
                    "skip_small: list_files failed"
                );
                continue;
            }
        };
        if files.is_empty() {
            continue;
        }

        let mut ids: Vec<usize> = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let idx = f.index.unwrap_or(i);
            if f.size >= 0 && f.size < min && f.priority != 0 {
                ids.push(idx);
                debug!(
                    hash = %t.hash,
                    index = idx,
                    size = f.size,
                    name = %f.name,
                    "skip_small: mark do-not-download"
                );
            }
        }
        if ids.is_empty() {
            if !cfg.is_strict_dry_run() {
                let previous = state
                    .checked
                    .insert(t.hash.clone(), cfg.rules.min_file_size_mb);
                state_changed |= previous != Some(cfg.rules.min_file_size_mb);
            }
            continue;
        }

        match client
            .set_file_priority(&t.hash, &ids, 0, cfg.is_observe())
            .await
        {
            Ok(()) => {
                if !cfg.is_strict_dry_run() {
                    let previous = state
                        .checked
                        .insert(t.hash.clone(), cfg.rules.min_file_size_mb);
                    state_changed |= previous != Some(cfg.rules.min_file_size_mb);
                }
                total_skipped += ids.len();
                torrents_touched += 1;
                info!(
                    hash = %t.hash,
                    name = %truncate(&t.name, 60),
                    n = ids.len(),
                    min_mb = cfg.rules.min_file_size_mb,
                    "skip_small: set priority=0 for small files"
                );
            }
            Err(e) => {
                warn!(
                    hash = %t.hash,
                    error = %format!("{e:#}"),
                    "skip_small: set_file_priority failed"
                );
            }
        }
    }

    if total_skipped > 0 {
        info!(
            files = total_skipped,
            torrents = torrents_touched,
            "skip_small: poll done"
        );
    } else {
        debug!("skip_small: nothing to skip");
    }
    Ok((total_skipped, state_changed))
}

fn torrent_has_metadata(t: &Torrent) -> bool {
    if t.has_metadata {
        return true;
    }
    // qB may omit has_metadata; treat non-meta states with size as ready
    !matches!(t.state.as_str(), "metaDL" | "forcedMetaDL" | "unknown")
        && (t.total_size > 0 || t.size > 0 || !t.content_path.is_empty())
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
