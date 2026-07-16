use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::faststart::faststart_tree;
use crate::process::process_torrent;
use crate::qb::Torrent;

const MAX_LEGACY_QUEUE_BYTES: u64 = 1024 * 1024;
const MAX_LEGACY_QUEUE_ENTRIES: usize = 4096;
const MAX_LEGACY_EVENT_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchivePhase {
    Prepared,
    Detached,
    Optimized,
    Moved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveJournal {
    pub torrent: Torrent,
    pub phase: ArchivePhase,
    pub codec_ok: bool,
    pub updated_at: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventJob {
    pub hash: String,
    pub attempts: u32,
    pub next_attempt: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn journal_path(dir: &Path, hash: &str) -> PathBuf {
    dir.join(format!("archive-{hash}.json"))
}

pub fn prepare_archive(cfg: &Config, torrent: &Torrent, codec_ok: bool) -> Result<()> {
    let journal = ArchiveJournal {
        torrent: torrent.clone(),
        phase: ArchivePhase::Prepared,
        codec_ok,
        updated_at: now(),
        last_error: None,
    };
    write_atomic(&journal_path(&cfg.runtime.job_dir, &torrent.hash), &journal)
}

pub fn set_archive_phase(cfg: &Config, hash: &str, phase: ArchivePhase) -> Result<()> {
    let path = journal_path(&cfg.runtime.job_dir, hash);
    let mut journal: ArchiveJournal = read_json(&path)?;
    journal.phase = phase;
    journal.updated_at = now();
    journal.last_error = None;
    write_atomic(&path, &journal)
}

pub fn set_archive_error(cfg: &Config, hash: &str, error: &str) {
    let path = journal_path(&cfg.runtime.job_dir, hash);
    if let Ok(mut journal) = read_json::<ArchiveJournal>(&path) {
        journal.updated_at = now();
        journal.last_error = Some(error.to_string());
        let _ = write_atomic(&path, &journal);
    }
}

pub fn complete_archive(cfg: &Config, hash: &str) -> Result<()> {
    let path = journal_path(&cfg.runtime.job_dir, hash);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

/// Resume legacy jobs only when their journal already proves qB was detached.
///
/// A `Prepared` journal is deliberately never promoted based on the torrent being absent: absence
/// can also mean an operator removed it, and the recorded source path may since have been reused.
/// Observe mode must not consume or advance recovery evidence either.
pub fn resume_archives(
    cfg: &Config,
    live_hashes: &std::collections::HashSet<String>,
) -> Result<usize> {
    if cfg.is_observe() {
        return Ok(0);
    }
    fs::create_dir_all(&cfg.runtime.job_dir)?;
    let mut completed = 0;
    for entry in fs::read_dir(&cfg.runtime.job_dir)? {
        let path = match entry {
            Ok(e) => e.path(),
            Err(_) => continue,
        };
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.starts_with("archive-") || !name.ends_with(".json") {
            continue;
        }
        let mut job: ArchiveJournal = match read_json(&path) {
            Ok(j) => j,
            Err(_) => continue,
        };
        // A hash being live again wins over legacy recovery evidence. It may have been re-added
        // for seeding after the old journal was written, so touching its path is no longer safe.
        if live_hashes.contains(&job.torrent.hash) {
            continue;
        }
        if job.phase == ArchivePhase::Prepared {
            continue;
        }
        if job.phase == ArchivePhase::Detached {
            if cfg.faststart.enabled && cfg.faststart.on_archive && job.codec_ok {
                match faststart_tree(cfg, Path::new(&job.torrent.content_path), cfg.is_observe()) {
                    Ok(summary) if summary.failed == 0 || !cfg.faststart.fail_archive_on_error => {}
                    Ok(summary) => {
                        set_archive_error(
                            cfg,
                            &job.torrent.hash,
                            &format!("faststart failed for {} file(s)", summary.failed),
                        );
                        continue;
                    }
                    Err(error) => {
                        set_archive_error(cfg, &job.torrent.hash, &format!("{error:#}"));
                        continue;
                    }
                }
            }
            job.phase = ArchivePhase::Optimized;
            write_atomic(&path, &job)?;
        }
        if job.phase == ArchivePhase::Optimized {
            match process_torrent(cfg, &job.torrent) {
                Ok(_) => {
                    job.phase = ArchivePhase::Moved;
                    write_atomic(&path, &job)?;
                }
                Err(error) => {
                    set_archive_error(cfg, &job.torrent.hash, &format!("{error:#}"));
                    continue;
                }
            }
        }
        if job.phase == ArchivePhase::Moved {
            fs::remove_file(&path)?;
            completed += 1;
        }
    }
    Ok(completed)
}

pub fn count_pending(dir: &Path) -> Result<usize> {
    if !dir.is_dir() {
        return Ok(0);
    }
    Ok(fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .count())
}

pub fn claim_legacy_queue(path: &Path) -> Result<Vec<String>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            anyhow::bail!("legacy queue must be a regular file: {}", path.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect legacy queue {}", path.display()))
        }
    }
    let claim = path.with_extension(format!("processing.{}.{}", std::process::id(), now()));
    match fs::rename(path, &claim) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("claim {}", path.display())),
    }
    let raw = match read_claimed_regular_bounded(&claim, "legacy queue", MAX_LEGACY_QUEUE_BYTES) {
        Ok(raw) => raw,
        Err(error) => {
            fs::remove_file(&claim).with_context(|| {
                format!("remove invalid legacy queue claim {}", claim.display())
            })?;
            return Err(error);
        }
    };
    fs::remove_file(&claim)?;
    parse_legacy_queue(&raw)
}

fn parse_legacy_queue(raw: &str) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    for value in raw.lines().map(str::trim).filter(|value| !value.is_empty()) {
        validate_event_hash(value)?;
        if entries.len() >= MAX_LEGACY_QUEUE_ENTRIES {
            anyhow::bail!("legacy queue exceeds {MAX_LEGACY_QUEUE_ENTRIES} entry limit");
        }
        entries.push(value.to_ascii_lowercase());
    }
    Ok(entries)
}

pub fn enqueue_event(job_dir: &Path, hash: &str) -> Result<()> {
    validate_event_hash(hash)?;
    let path = job_dir.join(format!("event-{hash}.json"));
    if path.exists() {
        return Ok(());
    }
    write_atomic(
        &path,
        &EventJob {
            hash: hash.to_string(),
            attempts: 0,
            next_attempt: 0,
            last_error: None,
        },
    )
}

pub fn import_event_queue(download_dir: &Path, job_dir: &Path) -> Result<usize> {
    let dir = download_dir.join(".qb-manager-queue");
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut imported = 0;
    for entry in fs::read_dir(&dir)? {
        let path = match entry {
            Ok(e) => e.path(),
            Err(_) => continue,
        };
        if path.extension().and_then(|e| e.to_str()) != Some("job") {
            continue;
        }
        let claim = path.with_extension(format!("processing.{}", std::process::id()));
        if fs::rename(&path, &claim).is_err() {
            continue;
        }
        let raw = match read_claimed_regular_bounded(
            &claim,
            "legacy event queue entry",
            MAX_LEGACY_EVENT_BYTES,
        ) {
            Ok(raw) => raw,
            Err(error) => {
                fs::remove_file(&claim).with_context(|| {
                    format!("remove invalid legacy event claim {}", claim.display())
                })?;
                tracing::warn!(
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "discard invalid legacy event queue entry"
                );
                continue;
            }
        };
        let hash = raw.lines().next().map(str::trim).unwrap_or("");
        if validate_event_hash(hash).is_ok() {
            enqueue_event(job_dir, hash)?;
            imported += 1;
        } else {
            tracing::warn!(path = %path.display(), "discard legacy event with invalid torrent hash");
        }
        fs::remove_file(&claim)?;
    }
    Ok(imported)
}

fn read_claimed_regular_bounded(path: &Path, label: &str, max_bytes: u64) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect claimed {label} {}", path.display()))?;
    if !metadata.file_type().is_file() {
        anyhow::bail!("claimed {label} must be a regular file: {}", path.display());
    }
    if metadata.len() > max_bytes {
        anyhow::bail!("claimed {label} exceeds {max_bytes} byte limit");
    }

    let file =
        File::open(path).with_context(|| format!("open claimed {label} {}", path.display()))?;
    let opened_metadata = file
        .metadata()
        .with_context(|| format!("inspect opened {label} {}", path.display()))?;
    if !opened_metadata.file_type().is_file() {
        anyhow::bail!("opened {label} must be a regular file: {}", path.display());
    }
    if opened_metadata.len() > max_bytes {
        anyhow::bail!("claimed {label} exceeds {max_bytes} byte limit");
    }
    if !same_file(&metadata, &opened_metadata) {
        anyhow::bail!(
            "claimed {label} changed while being opened: {}",
            path.display()
        );
    }

    // The metadata length is only a fast rejection. `take` is the hard limit if a writer appends
    // after the claim or if the filesystem reports an inaccurate length.
    let mut bytes = Vec::with_capacity(metadata.len().min(max_bytes) as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read claimed {label} {}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        anyhow::bail!("claimed {label} exceeds {max_bytes} byte limit");
    }
    String::from_utf8(bytes).with_context(|| format!("claimed {label} is not valid UTF-8"))
}

#[cfg(unix)]
fn same_file(expected: &fs::Metadata, opened: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    expected.dev() == opened.dev() && expected.ino() == opened.ino()
}

#[cfg(not(unix))]
fn same_file(_expected: &fs::Metadata, _opened: &fs::Metadata) -> bool {
    true
}

pub fn pending_events(job_dir: &Path) -> Result<Vec<EventJob>> {
    if !job_dir.is_dir() {
        return Ok(Vec::new());
    }
    let current = now();
    let mut jobs = Vec::new();
    for entry in fs::read_dir(job_dir)? {
        let path = match entry {
            Ok(e) => e.path(),
            Err(_) => continue,
        };
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.starts_with("event-") || !name.ends_with(".json") {
            continue;
        }
        if let Ok(job) = read_json::<EventJob>(&path) {
            if job.next_attempt <= current {
                jobs.push(job);
            }
        }
    }
    Ok(jobs)
}

pub fn complete_event(job_dir: &Path, hash: &str) -> Result<()> {
    validate_event_hash(hash)?;
    let path = job_dir.join(format!("event-{hash}.json"));
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn fail_event(job_dir: &Path, mut job: EventJob, error: &str) -> Result<()> {
    validate_event_hash(&job.hash)?;
    const BACKOFF: [u64; 5] = [5, 30, 120, 600, 1800];
    let delay = BACKOFF[(job.attempts as usize).min(BACKOFF.len() - 1)];
    job.attempts = job.attempts.saturating_add(1);
    job.next_attempt = now().saturating_add(delay);
    job.last_error = Some(error.to_string());
    write_atomic(&job_dir.join(format!("event-{}.json", job.hash)), &job)
}

fn validate_event_hash(hash: &str) -> Result<()> {
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("legacy event requires a full 40- or 64-character hexadecimal torrent hash");
    }
    Ok(())
}

pub fn write_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec(value)?;
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let raw = fs::read(path)?;
    serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(root: &tempfile::TempDir, mode: &str) -> Config {
        let download = root.path().join("downloads");
        let destination = root.path().join("library");
        let job_dir = root.path().join("jobs");
        fs::create_dir_all(&download).unwrap();
        fs::create_dir_all(&destination).unwrap();
        let path = root.path().join("config.yaml");
        fs::write(
            &path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:8080\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\nsafety:\n  mode: {mode}\nruntime:\n  job_dir: {}\n",
                download.display(),
                destination.display(),
                job_dir.display()
            ),
        )
        .unwrap();
        Config::load(&path).unwrap()
    }

    fn sample_torrent(cfg: &Config) -> Torrent {
        serde_json::from_value(serde_json::json!({
            "hash": "a".repeat(40),
            "name": "example",
            "progress": 1.0,
            "ratio": 1.0,
            "state": "stoppedUP",
            "content_path": cfg.paths.download_dir.join("example"),
            "tags": "qb-manager"
        }))
        .unwrap()
    }

    #[test]
    fn atomic_json_roundtrip() {
        let dir = std::env::temp_dir().join(format!("qb-manager-test-{}", std::process::id()));
        let path = dir.join("state.json");
        write_atomic(&path, &vec!["a", "b"]).unwrap();
        let got: Vec<String> = read_json(&path).unwrap();
        assert_eq!(got, ["a", "b"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn claims_bounded_legacy_queue_without_changing_valid_semantics() {
        let root = tempfile::tempdir().unwrap();
        let queue = root.path().join("codec.queue");
        let first = "a".repeat(40);
        let second = "B".repeat(64);
        fs::write(&queue, format!(" {first}\n\n{second} \n")).unwrap();

        assert_eq!(
            claim_legacy_queue(&queue).unwrap(),
            [first, second.to_ascii_lowercase()]
        );
        assert!(!queue.exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn oversized_claimed_legacy_queue_is_rejected_before_allocation() {
        let root = tempfile::tempdir().unwrap();
        let queue = root.path().join("codec.queue");
        fs::File::create(&queue)
            .unwrap()
            .set_len(MAX_LEGACY_QUEUE_BYTES + 1)
            .unwrap();

        let error = claim_legacy_queue(&queue).unwrap_err();
        assert!(format!("{error:#}").contains("byte limit"));
        assert!(!queue.exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn invalid_claimed_legacy_queue_is_consumed_without_a_processing_orphan() {
        let root = tempfile::tempdir().unwrap();
        let queue = root.path().join("codec.queue");
        fs::write(&queue, "../../outside\n").unwrap();

        assert!(claim_legacy_queue(&queue).is_err());
        assert!(!root.path().join("outside").exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn imports_valid_legacy_event_and_removes_its_claim() {
        let root = tempfile::tempdir().unwrap();
        let download_dir = root.path().join("downloads");
        let queue_dir = download_dir.join(".qb-manager-queue");
        let job_dir = root.path().join("jobs");
        fs::create_dir_all(&queue_dir).unwrap();
        let hash = "a".repeat(40);
        fs::write(queue_dir.join("finished.job"), format!("{hash}\n")).unwrap();

        assert_eq!(import_event_queue(&download_dir, &job_dir).unwrap(), 1);
        assert_eq!(fs::read_dir(&queue_dir).unwrap().count(), 0);
        assert!(job_dir.join(format!("event-{hash}.json")).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn claimed_symlink_event_is_rejected_without_touching_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let download_dir = root.path().join("downloads");
        let queue_dir = download_dir.join(".qb-manager-queue");
        let job_dir = root.path().join("jobs");
        fs::create_dir_all(&queue_dir).unwrap();
        let target = root.path().join("target");
        fs::write(&target, "do not import or remove").unwrap();
        let event = queue_dir.join("finished.job");
        symlink(&target, &event).unwrap();

        assert_eq!(import_event_queue(&download_dir, &job_dir).unwrap(), 0);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "do not import or remove"
        );
        assert!(!event.exists());
        assert_eq!(fs::read_dir(&queue_dir).unwrap().count(), 0);
        assert!(!job_dir.exists());
    }

    #[test]
    fn oversized_claimed_event_is_removed_without_a_processing_orphan() {
        let root = tempfile::tempdir().unwrap();
        let download_dir = root.path().join("downloads");
        let queue_dir = download_dir.join(".qb-manager-queue");
        let job_dir = root.path().join("jobs");
        fs::create_dir_all(&queue_dir).unwrap();
        fs::File::create(queue_dir.join("oversized.job"))
            .unwrap()
            .set_len(MAX_LEGACY_EVENT_BYTES + 1)
            .unwrap();

        assert_eq!(import_event_queue(&download_dir, &job_dir).unwrap(), 0);
        assert_eq!(fs::read_dir(&queue_dir).unwrap().count(), 0);
        assert!(!job_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn claimed_special_event_is_rejected_without_opening_it() {
        use std::os::unix::net::UnixListener;

        let root = tempfile::tempdir().unwrap();
        let download_dir = root.path().join("downloads");
        let queue_dir = download_dir.join(".qb-manager-queue");
        let job_dir = root.path().join("jobs");
        fs::create_dir_all(&queue_dir).unwrap();
        let event = queue_dir.join("socket.job");
        let listener = UnixListener::bind(&event).unwrap();

        assert_eq!(import_event_queue(&download_dir, &job_dir).unwrap(), 0);
        assert_eq!(fs::read_dir(&queue_dir).unwrap().count(), 0);
        assert!(!job_dir.exists());
        drop(listener);
    }

    #[test]
    fn invalid_legacy_hash_cannot_escape_the_job_directory() {
        let root = tempfile::tempdir().unwrap();
        let download_dir = root.path().join("downloads");
        let queue_dir = download_dir.join(".qb-manager-queue");
        let job_dir = root.path().join("jobs");
        fs::create_dir_all(&queue_dir).unwrap();
        fs::write(queue_dir.join("finished.job"), "../../outside\n").unwrap();

        assert_eq!(import_event_queue(&download_dir, &job_dir).unwrap(), 0);
        assert!(!root.path().join("outside.json").exists());
        assert!(!job_dir.exists());
        assert_eq!(fs::read_dir(queue_dir).unwrap().count(), 0);
        assert!(enqueue_event(&job_dir, "../../outside").is_err());
    }

    #[test]
    fn legacy_queue_entry_count_is_bounded() {
        let hash = "a".repeat(40);
        let raw = std::iter::repeat_n(hash, MAX_LEGACY_QUEUE_ENTRIES + 1)
            .collect::<Vec<_>>()
            .join("\n");
        let error = parse_legacy_queue(&raw).unwrap_err();
        assert!(error.to_string().contains("entry limit"));
    }

    #[test]
    fn prepared_legacy_job_is_never_inferred_detached_from_qb_absence() {
        let root = tempfile::tempdir().unwrap();
        let cfg = test_config(&root, "active");
        let torrent = sample_torrent(&cfg);
        prepare_archive(&cfg, &torrent, false).unwrap();

        assert_eq!(
            resume_archives(&cfg, &std::collections::HashSet::new()).unwrap(),
            0
        );

        let persisted: ArchiveJournal =
            read_json(&journal_path(&cfg.runtime.job_dir, &torrent.hash)).unwrap();
        assert_eq!(persisted.phase, ArchivePhase::Prepared);
    }

    #[test]
    fn observe_or_live_hash_never_consumes_detached_legacy_journal() {
        for (mode, live) in [("observe", false), ("active", true)] {
            let root = tempfile::tempdir().unwrap();
            let cfg = test_config(&root, mode);
            let mut torrent = sample_torrent(&cfg);
            if live {
                torrent.state = "uploading".to_string();
            }
            let journal = ArchiveJournal {
                torrent: torrent.clone(),
                phase: ArchivePhase::Detached,
                codec_ok: false,
                updated_at: 1,
                last_error: None,
            };
            let path = journal_path(&cfg.runtime.job_dir, &torrent.hash);
            write_atomic(&path, &journal).unwrap();
            let live_hashes = if live {
                std::iter::once(torrent.hash.clone()).collect()
            } else {
                std::collections::HashSet::new()
            };

            assert_eq!(resume_archives(&cfg, &live_hashes).unwrap(), 0);
            let persisted: ArchiveJournal = read_json(&path).unwrap();
            assert_eq!(persisted.phase, ArchivePhase::Detached);
        }
    }
}
