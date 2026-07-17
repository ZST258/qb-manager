use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use tracing::{info, warn};

use crate::config::{Config, DeadTorrentConfig};
use crate::qb::Torrent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadReason {
    MetaTimeout,
    StalledDownload,
    ErrorState,
}

#[derive(Debug, Clone)]
pub struct DeadSignal {
    pub reason: DeadReason,
    pub detail: String,
    pub threshold_secs: i64,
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

#[derive(Debug, Clone, Serialize)]
pub struct DeadRecord {
    pub recorded_at: String,
    pub phase: String,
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

/// Long gaps cannot prove that a dead condition remained continuous while the daemon was not
/// observing qBittorrent. Allow one missed maintenance tick, then restart the episode fail-safe.
pub fn max_observation_gap_secs(cfg: &Config) -> i64 {
    i64::try_from(cfg.runtime.poll_interval_secs.saturating_mul(2))
        .unwrap_or(i64::MAX)
        .max(60)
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
pub fn classify_dead(
    t: &Torrent,
    cfg: &DeadTorrentConfig,
    now: i64,
) -> Option<(DeadReason, String)> {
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
    let signal = classify_dead_signal(t, cfg)?;
    (age_secs >= signal.threshold_secs).then_some((signal.reason, signal.detail))
}

/// Return the current dead-torrent signal without applying an age shortcut.
/// The daemon persists this signal and requires it to remain continuous for threshold_secs.
pub fn classify_dead_signal(t: &Torrent, cfg: &DeadTorrentConfig) -> Option<DeadSignal> {
    if !cfg.enabled {
        return None;
    }
    let explicit_meta_state = matches!(t.state.as_str(), "metaDL" | "forcedMetaDL");
    let metadata_evidence = t.has_metadata
        || (!explicit_meta_state && (t.total_size > 0 || t.size > 0 || !t.content_path.is_empty()));
    if explicit_meta_state || !metadata_evidence {
        return Some(DeadSignal {
            reason: DeadReason::MetaTimeout,
            detail: format!(
                "metadata unavailable continuously: state={}, has_metadata={}",
                t.state, t.has_metadata
            ),
            threshold_secs: (cfg.meta_dead_after_hours as i64).saturating_mul(3600),
        });
    }

    if matches!(t.state.as_str(), "error" | "missingFiles") {
        return Some(DeadSignal {
            reason: DeadReason::ErrorState,
            detail: format!(
                "error state continuously: state={}, progress={:.4}",
                t.state, t.progress
            ),
            threshold_secs: (cfg.download_dead_after_days as i64).saturating_mul(86400),
        });
    }

    if t.progress < 1.0
        && is_incomplete_download_state(&t.state)
        && t.num_seeds == 0
        && t.dlspeed == 0
    {
        return Some(DeadSignal {
            reason: DeadReason::StalledDownload,
            detail: format!(
                "no progress signal: state={}, progress={:.4}, seeds={}, complete={}, dlspeed={}",
                t.state, t.progress, t.num_seeds, t.num_complete, t.dlspeed
            ),
            threshold_secs: (cfg.download_dead_after_days as i64).saturating_mul(86400),
        });
    }
    None
}

fn is_incomplete_download_state(state: &str) -> bool {
    matches!(
        state,
        "stalledDL" | "downloading" | "forcedDL" | "queuedDL" | "checkingDL" | "allocating"
    )
}

pub fn path_ok_for_dead(t: &Torrent, cfg: &Config) -> bool {
    // No content path yet (no metadata): allow delete by hash only.
    if t.content_path.is_empty() {
        return true;
    }
    match cfg.validate_download_path(Path::new(&t.content_path)) {
        Ok(_) => true,
        Err(error) => {
            warn!(
                hash = %t.hash,
                content_path = %t.content_path,
                error = %format!("{error:#}"),
                "dead candidate skipped: content path is not a canonical download descendant"
            );
            false
        }
    }
}

/// Final fail-closed authorization immediately before an automatic destructive qBittorrent call.
/// The earlier polling snapshot is intentionally insufficient: tags, state and save paths can all
/// change while the daemon is doing other work.
pub fn authorize_live_dead_delete(
    expected_hash: &str,
    expected_reason: DeadReason,
    live: &Torrent,
    cfg: &Config,
) -> Result<DeadSignal> {
    if !matches!(expected_hash.len(), 40 | 64)
        || !expected_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !live.hash.eq_ignore_ascii_case(expected_hash)
    {
        bail!("live qBittorrent response does not match the exact requested torrent hash");
    }
    if cfg.is_observe() {
        bail!("safety mode no longer permits destructive actions");
    }
    if !cfg.tags_are_managed(&live.tags) {
        bail!("torrent no longer has every required managed tag");
    }
    let signal = classify_dead_signal(live, &cfg.dead_torrent)
        .context("torrent no longer satisfies the configured dead-torrent rule")?;
    if signal.reason != expected_reason {
        bail!("torrent dead-state reason changed during live authorization");
    }
    if !path_ok_for_dead(live, cfg) {
        bail!("torrent content path failed the canonical download-root safety check");
    }
    Ok(signal)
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
        recorded_at: format_unix(now),
        phase: "delete_prepared".to_string(),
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

impl DeadRecord {
    pub fn set_phase(&mut self, phase: &str, now: i64) {
        self.phase = phase.to_string();
        self.recorded_at = format_unix(now);
    }
}

/// Append one JSON line. Must succeed before API delete.
pub fn append_audit(path: &Path, record: &DeadRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create audit log dir {}", parent.display()))?;
    }
    let created = !path.exists();
    let line = serde_json::to_string(record).context("serialize dead record")?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options
        .open(path)
        .with_context(|| format!("open audit log {}", path.display()))?;
    writeln!(f, "{line}").with_context(|| format!("write audit log {}", path.display()))?;
    f.sync_all()?;
    if created {
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
    }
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
            upspeed: 0,
            eta: 0,
            num_seeds: 0,
            num_complete: 0,
            amount_left: 100,
            size: 100,
            total_size: 100,
            tracker: String::new(),
            infohash_v1: "abc".into(),
            infohash_v2: String::new(),
            completion_on: 0,
            last_activity: 0,
            category: String::new(),
            tags: String::new(),
            force_start: false,
        }
    }

    fn cfg() -> DeadTorrentConfig {
        DeadTorrentConfig {
            enabled: true,
            action: crate::config::DeadTorrentAction::AutoDelete,
            download_dead_after_days: 3,
            meta_dead_after_hours: 12,
            delete_files: true,
            audit_log: "/tmp/dead.jsonl".into(),
        }
    }

    fn active_config(root: &tempfile::TempDir) -> Config {
        let download = root.path().join("downloads");
        let library = root.path().join("library");
        std::fs::create_dir(&download).unwrap();
        std::fs::create_dir(&library).unwrap();
        let path = root.path().join("config.yaml");
        std::fs::write(
            &path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\nsafety:\n  mode: active\n  required_tags: [qb-manager]\ndead_torrent:\n  enabled: true\n  action: auto_delete\n",
                download.display(),
                library.display()
            ),
        )
        .unwrap();
        Config::load(&path).unwrap()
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

    #[test]
    fn live_delete_authorization_fails_after_tag_or_path_changes() {
        let root = tempfile::tempdir().unwrap();
        let config = active_config(&root);
        let download = &config.paths.download_dir;
        let content = download.join("partial.bin");
        std::fs::write(&content, b"partial").unwrap();

        let mut torrent = sample("stalledDL", 0.2, 1);
        torrent.hash = "a".repeat(40);
        torrent.tags = "qb-manager".to_string();
        torrent.content_path = content.display().to_string();
        authorize_live_dead_delete(
            &torrent.hash,
            DeadReason::StalledDownload,
            &torrent,
            &config,
        )
        .unwrap();

        torrent.tags.clear();
        let error = authorize_live_dead_delete(
            &torrent.hash,
            DeadReason::StalledDownload,
            &torrent,
            &config,
        )
        .unwrap_err();
        assert!(error.to_string().contains("managed tag"));

        torrent.tags = "qb-manager".to_string();
        let outside = root.path().join("outside.bin");
        std::fs::write(&outside, b"outside").unwrap();
        torrent.content_path = download.join("../outside.bin").display().to_string();
        let error = authorize_live_dead_delete(
            &torrent.hash,
            DeadReason::StalledDownload,
            &torrent,
            &config,
        )
        .unwrap_err();
        assert!(error.to_string().contains("canonical download-root"));
        assert_eq!(std::fs::read(outside).unwrap(), b"outside");
    }

    #[cfg(unix)]
    #[test]
    fn audit_is_private_and_records_phases() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("dead.jsonl");
        let torrent = sample("stalledDL", 0.2, 1);
        let mut record = build_record(
            &torrent,
            DeadReason::StalledDownload,
            "no progress",
            true,
            false,
            10,
        );
        append_audit(&path, &record).unwrap();
        record.set_phase("delete_completed", 11);
        append_audit(&path, &record).unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["phase"], "delete_prepared");
        assert_eq!(lines[1]["phase"], "delete_completed");
    }
}
