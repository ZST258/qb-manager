use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Serialize;
use tracing::{info, warn};

use crate::config::{Config, DeadTorrentConfig};
use crate::qb::{is_under_dir, Torrent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadReason {
    MetaTimeout,
    StalledDownload,
    ErrorState,
}

impl DeadReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DeadReason::MetaTimeout => "meta_timeout",
            DeadReason::StalledDownload => "stalled_download",
            DeadReason::ErrorState => "error_state",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DeadRecord {
    pub deleted_at: String,
    pub reason: String,
    pub reason_detail: String,
    pub hash: String,
    pub infohash_v1: String,
    pub infohash_v2: String,
    pub name: String,
    pub magnet_uri: String,
    pub added_on: i64,
    pub added_at: String,
    pub state: String,
    pub progress: f64,
    pub size: i64,
    pub total_size: i64,
    pub amount_left: i64,
    pub num_seeds: i64,
    pub num_complete: i64,
    pub dlspeed: i64,
    pub tracker: String,
    pub save_path: String,
    pub content_path: String,
    pub has_metadata: bool,
    pub delete_files: bool,
    pub dry_run: bool,
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn format_unix(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    // Simple UTC ISO-like without extra deps: YYYY-MM-DDTHH:MM:SSZ via manual calc is heavy;
    // keep unix + RFC3339-ish via chrono-free approach using time crate? Use plain unix string fallback.
    // Prefer readable: seconds since epoch is already stored; also emit UTC via libc-free formula.
    // Use format with approximate: store as ISO by converting with a tiny impl.
    unix_to_rfc3339(ts)
}

fn unix_to_rfc3339(ts: i64) -> String {
    // Algorithm from civil_from_days (Howard Hinnant), UTC.
    let z = ts.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let sec_of_day = ts.rem_euclid(86400) as u32;
    let hh = sec_of_day / 3600;
    let mm = (sec_of_day % 3600) / 60;
    let ss = sec_of_day % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Classify dead torrent. Returns None if not dead.
pub fn classify_dead(t: &Torrent, cfg: &DeadTorrentConfig, now: i64) -> Option<(DeadReason, String)> {
    if !cfg.enabled {
        return None;
    }
    if t.added_on <= 0 {
        return None;
    }
    let age_secs = now.saturating_sub(t.added_on);
    if age_secs < 0 {
        return None;
    }
    let age_hours = age_secs as f64 / 3600.0;
    let age_days = age_secs as f64 / 86400.0;

    // B: metadata timeout
    let meta_missing = !t.has_metadata
        || matches!(t.state.as_str(), "metaDL" | "forcedMetaDL");
    if meta_missing {
        let limit = (cfg.meta_dead_after_hours as i64).saturating_mul(3600);
        if age_secs >= limit {
            let detail = format!(
                "meta timeout: has_metadata={}, state={}, age_hours={:.2}, limit_hours={}",
                t.has_metadata, t.state, age_hours, cfg.meta_dead_after_hours
            );
            return Some((DeadReason::MetaTimeout, detail));
        }
        // Still waiting for metadata; do not also apply stalled rule yet.
        return None;
    }

    // Error / missing files after age window → treat as dead download
    if matches!(t.state.as_str(), "error" | "missingFiles") {
        let limit = (cfg.download_dead_after_days as i64).saturating_mul(86400);
        if age_secs >= limit {
            let detail = format!(
                "error state={}, age_days={:.2}, progress={:.4}",
                t.state, age_days, t.progress
            );
            return Some((DeadReason::ErrorState, detail));
        }
        return None;
    }

    // A: stalled incomplete download
    if t.progress >= 1.0 {
        return None;
    }
    if !is_incomplete_download_state(&t.state) {
        return None;
    }
    if t.num_seeds != 0 || t.dlspeed != 0 {
        return None;
    }
    let limit = (cfg.download_dead_after_days as i64).saturating_mul(86400);
    if age_secs < limit {
        return None;
    }
    let detail = format!(
        "stalled download: state={}, age_days={:.2}, progress={:.4}, seeds={}, complete={}, dlspeed={}",
        t.state, age_days, t.progress, t.num_seeds, t.num_complete, t.dlspeed
    );
    Some((DeadReason::StalledDownload, detail))
}

fn is_incomplete_download_state(state: &str) -> bool {
    matches!(
        state,
        "stalledDL"
            | "downloading"
            | "forcedDL"
            | "queuedDL"
            | "checkingDL"
            | "allocating"
    )
}

pub fn path_ok_for_dead(t: &Torrent, cfg: &Config) -> bool {
    // No content path yet (no metadata): allow delete by hash only.
    if t.content_path.is_empty() {
        return true;
    }
    let host = cfg.map_to_host(Path::new(&t.content_path));
    if is_under_dir(&host, &cfg.paths.download_dir) {
        return true;
    }
    warn!(
        hash = %t.hash,
        content_path = %t.content_path,
        host = %host.display(),
        "dead candidate skipped: path outside download_dir"
    );
    false
}

pub fn build_record(
    t: &Torrent,
    reason: DeadReason,
    detail: &str,
    delete_files: bool,
    dry_run: bool,
    now: i64,
) -> DeadRecord {
    DeadRecord {
        deleted_at: format_unix(now),
        reason: reason.as_str().to_string(),
        reason_detail: detail.to_string(),
        hash: t.hash.clone(),
        infohash_v1: t.infohash_v1.clone(),
        infohash_v2: t.infohash_v2.clone(),
        name: t.name.clone(),
        magnet_uri: t.magnet_uri.clone(),
        added_on: t.added_on,
        added_at: format_unix(t.added_on),
        state: t.state.clone(),
        progress: t.progress,
        size: t.size,
        total_size: t.total_size,
        amount_left: t.amount_left,
        num_seeds: t.num_seeds,
        num_complete: t.num_complete,
        dlspeed: t.dlspeed,
        tracker: t.tracker.clone(),
        save_path: t.save_path.clone(),
        content_path: t.content_path.clone(),
        has_metadata: t.has_metadata,
        delete_files,
        dry_run,
    }
}

/// Append one JSON line. Must succeed before API delete.
pub fn append_audit(path: &Path, record: &DeadRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create audit log dir {}", parent.display()))?;
    }
    let line = serde_json::to_string(record).context("serialize dead record")?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open audit log {}", path.display()))?;
    writeln!(f, "{line}").with_context(|| format!("write audit log {}", path.display()))?;
    f.flush()?;
    info!(path = %path.display(), hash = %record.hash, reason = %record.reason, "dead torrent audited");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DeadTorrentConfig;

    fn sample(state: &str, progress: f64, added_on: i64) -> Torrent {
        Torrent {
            hash: "abc".into(),
            name: "test".into(),
            progress,
            ratio: 0.0,
            state: state.into(),
            content_path: String::new(),
            save_path: String::new(),
            added_on,
            magnet_uri: "magnet:?xt=urn:btih:abc".into(),
            has_metadata: true,
            dlspeed: 0,
            num_seeds: 0,
            num_complete: 0,
            amount_left: 100,
            size: 100,
            total_size: 100,
            tracker: String::new(),
            infohash_v1: "abc".into(),
            infohash_v2: String::new(),
        }
    }

    fn cfg() -> DeadTorrentConfig {
        DeadTorrentConfig {
            enabled: true,
            download_dead_after_days: 3,
            meta_dead_after_hours: 12,
            delete_files: true,
            audit_log: "/tmp/dead.jsonl".into(),
        }
    }

    #[test]
    fn meta_timeout() {
        let c = cfg();
        let now = 1_000_000;
        let mut t = sample("metaDL", 0.0, now - 13 * 3600);
        t.has_metadata = false;
        let r = classify_dead(&t, &c, now).unwrap();
        assert_eq!(r.0, DeadReason::MetaTimeout);

        let mut t2 = sample("metaDL", 0.0, now - 11 * 3600);
        t2.has_metadata = false;
        assert!(classify_dead(&t2, &c, now).is_none());
    }

    #[test]
    fn stalled_download() {
        let c = cfg();
        let now = 1_000_000;
        let t = sample("stalledDL", 0.3, now - 3 * 86400 - 10);
        let r = classify_dead(&t, &c, now).unwrap();
        assert_eq!(r.0, DeadReason::StalledDownload);

        let t2 = sample("stalledDL", 0.3, now - 2 * 86400);
        assert!(classify_dead(&t2, &c, now).is_none());

        let mut t3 = sample("stalledDL", 0.3, now - 4 * 86400);
        t3.num_seeds = 1;
        assert!(classify_dead(&t3, &c, now).is_none());

        let mut t4 = sample("stalledDL", 0.3, now - 4 * 86400);
        t4.dlspeed = 1000;
        assert!(classify_dead(&t4, &c, now).is_none());
    }

    #[test]
    fn completed_not_dead() {
        let c = cfg();
        let now = 1_000_000;
        let t = sample("stalledDL", 1.0, now - 10 * 86400);
        assert!(classify_dead(&t, &c, now).is_none());
        let t2 = sample("stoppedUP", 1.0, now - 10 * 86400);
        assert!(classify_dead(&t2, &c, now).is_none());
    }
}
