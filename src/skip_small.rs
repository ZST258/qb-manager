//! During download: mark files below min_file_size as "do not download" (priority 0).
//! Does NOT replace archive-time delete_small_files — that stays in process.rs.

use anyhow::Result;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::qb::{QbClient, Torrent};

/// Returns number of files newly set to priority 0.
pub fn skip_small_files_in_active(
    cfg: &Config,
    client: &mut QbClient,
    torrents: &[Torrent],
) -> Result<usize> {
    if !cfg.skip_small_files.enabled {
        return Ok(0);
    }
    let min = cfg.min_file_size_bytes() as i64;
    let mut total_skipped = 0usize;
    let mut torrents_touched = 0usize;

    for t in torrents {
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

        let files = match client.list_files(&t.hash) {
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
            continue;
        }

        match client.set_file_priority(&t.hash, &ids, 0, cfg.daemon.dry_run) {
            Ok(()) => {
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
    Ok(total_skipped)
}

fn torrent_has_metadata(t: &Torrent) -> bool {
    if t.has_metadata {
        return true;
    }
    // qB may omit has_metadata; treat non-meta states with size as ready
    !matches!(
        t.state.as_str(),
        "metaDL" | "forcedMetaDL" | "unknown"
    ) && (t.total_size > 0 || t.size > 0 || !t.content_path.is_empty())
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
