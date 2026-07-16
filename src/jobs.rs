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

/// Resume jobs after qB has already detached the torrent. Prepared jobs still present
/// in qB are left for the normal eligibility pass.
pub fn resume_archives(
    cfg: &Config,
    live_hashes: &std::collections::HashSet<String>,
) -> Result<usize> {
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
        if job.phase == ArchivePhase::Prepared {
            if live_hashes.contains(&job.torrent.hash) {
                continue;
            }
            job.phase = ArchivePhase::Detached;
            write_atomic(&path, &job)?;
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
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let claim = path.with_extension(format!("processing.{}.{}", std::process::id(), now()));
    match fs::rename(path, &claim) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("claim {}", path.display())),
    }
    let mut raw = String::new();
    File::open(&claim)?.read_to_string(&mut raw)?;
    fs::remove_file(&claim)?;
    Ok(raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}

pub fn enqueue_event(job_dir: &Path, hash: &str) -> Result<()> {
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
        let raw = fs::read_to_string(&claim).unwrap_or_default();
        if let Some(hash) = raw.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
            enqueue_event(job_dir, hash)?;
            imported += 1;
        }
        fs::remove_file(claim)?;
    }
    Ok(imported)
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
    let path = job_dir.join(format!("event-{hash}.json"));
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn fail_event(job_dir: &Path, mut job: EventJob, error: &str) -> Result<()> {
    const BACKOFF: [u64; 5] = [5, 30, 120, 600, 1800];
    let delay = BACKOFF[(job.attempts as usize).min(BACKOFF.len() - 1)];
    job.attempts = job.attempts.saturating_add(1);
    job.next_attempt = now().saturating_add(delay);
    job.last_error = Some(error.to_string());
    write_atomic(&job_dir.join(format!("event-{}.json", job.hash)), &job)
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
    #[test]
    fn atomic_json_roundtrip() {
        let dir = std::env::temp_dir().join(format!("qb-manager-test-{}", std::process::id()));
        let path = dir.join("state.json");
        write_atomic(&path, &vec!["a", "b"]).unwrap();
        let got: Vec<String> = read_json(&path).unwrap();
        assert_eq!(got, ["a", "b"]);
        let _ = fs::remove_dir_all(dir);
    }
}
