use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::code::{extract_code_with_strip, extract_normalized_code_with_strip, normalize_code};
use crate::config::Config;
use crate::qb::Torrent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DupStatus {
    Ok,
    Duplicate,
    NoCode,
}

#[derive(Debug, Clone)]
pub struct DupMatch {
    pub source: &'static str, // "qb" | "library"
    pub code: String,
    pub detail: String,
    pub peer_hash: Option<String>,
    pub peer_name: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DupReport {
    pub hash: String,
    pub name: String,
    pub code: Option<String>,
    pub status: DupStatus,
    pub matches: Vec<DupMatch>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DupState {
    pub entries: HashMap<String, DupStateEntry>,
    /// Hashes already seen by daemon (new-torrent detection).
    #[serde(default)]
    pub seen_hashes: HashSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DupStateEntry {
    pub status: String,
    pub code: String,
    pub name: String,
    pub match_summary: String,
    pub updated_at: u64,
}

#[derive(Debug, Default)]
pub struct LibraryIndexCache {
    index: HashMap<String, PathBuf>,
    refreshed_at: Option<Instant>,
    dirty: bool,
}

impl LibraryIndexCache {
    pub fn snapshot(&mut self, cfg: &Config, force: bool) -> HashMap<String, PathBuf> {
        let refresh_secs = if cfg.runtime.storage_profile == "ssd" {
            5 * 60
        } else {
            30 * 60
        };
        let expired = self
            .refreshed_at
            .is_none_or(|instant| instant.elapsed() >= Duration::from_secs(refresh_secs));
        if force || self.dirty || expired {
            self.index = build_library_index(cfg);
            self.refreshed_at = Some(Instant::now());
            self.dirty = false;
        }
        self.index.clone()
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }
}

impl DupState {
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::jobs::write_atomic(path, self)
            .with_context(|| format!("write dup state {}", path.display()))
    }

    pub fn get(&self, hash: &str) -> Option<&DupStateEntry> {
        self.entries.get(hash)
    }

    pub fn set(&mut self, hash: &str, status: &str, code: &str, name: &str, match_summary: &str) {
        self.entries.insert(
            hash.to_string(),
            DupStateEntry {
                status: status.to_string(),
                code: code.to_string(),
                name: name.to_string(),
                match_summary: match_summary.to_string(),
                updated_at: now_unix(),
            },
        );
    }

    pub fn remove(&mut self, hash: &str) {
        self.entries.remove(hash);
    }

    pub fn mark_seen(&mut self, hash: &str) {
        self.seen_hashes.insert(hash.to_string());
    }

    pub fn has_seen(&self, hash: &str) -> bool {
        self.seen_hashes.contains(hash)
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Index dest_dir top-level entries by normalized code.
pub fn build_library_index(cfg: &Config) -> HashMap<String, PathBuf> {
    let mut index = HashMap::new();
    let dest = &cfg.paths.dest_dir;
    if !dest.is_dir() {
        warn!(path = %dest.display(), "dup: dest_dir not a directory");
        return index;
    }
    let strip = &cfg.rules.code_strip_patterns;
    let rd = match fs::read_dir(dest) {
        Ok(rd) => rd,
        Err(e) => {
            warn!(path = %dest.display(), error = %e, "dup: read dest_dir failed");
            return index;
        }
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if let Some(code) = extract_normalized_code_with_strip(&name, strip) {
            // first wins; keep path for reporting
            index.entry(code).or_insert_with(|| ent.path());
        }
    }
    debug!(n = index.len(), "dup: library index built");
    index
}

/// Index other torrents by normalized code (exclude self_hash).
pub fn build_qb_index(
    torrents: &[Torrent],
    self_hash: &str,
    strip: &[String],
) -> HashMap<String, Vec<(String, String)>> {
    let mut index: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for t in torrents {
        if t.hash.eq_ignore_ascii_case(self_hash) {
            continue;
        }
        let mut code = extract_normalized_code_with_strip(&t.name, strip);
        if code.is_none() && !t.content_path.is_empty() {
            let leaf = Path::new(&t.content_path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            code = extract_normalized_code_with_strip(&leaf, strip);
        }
        if let Some(c) = code {
            index
                .entry(c)
                .or_default()
                .push((t.hash.clone(), t.name.clone()));
        }
    }
    index
}

pub fn check_duplicate(
    cfg: &Config,
    hash: &str,
    name: &str,
    content_path: &str,
    torrents: &[Torrent],
    library: &HashMap<String, PathBuf>,
) -> DupReport {
    let qb_index = build_qb_index(torrents, hash, &cfg.rules.code_strip_patterns);
    check_duplicate_indexed(cfg, hash, name, content_path, library, &qb_index)
}

pub fn check_duplicate_indexed(
    cfg: &Config,
    hash: &str,
    name: &str,
    content_path: &str,
    library: &HashMap<String, PathBuf>,
    qb_index: &HashMap<String, Vec<(String, String)>>,
) -> DupReport {
    let strip = &cfg.rules.code_strip_patterns;
    let mut code = extract_code_with_strip(name, strip);
    if code.is_none() && !content_path.is_empty() {
        let leaf = Path::new(content_path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        code = extract_code_with_strip(&leaf, strip);
    }

    let Some(raw_code) = code else {
        return DupReport {
            hash: hash.to_string(),
            name: name.to_string(),
            code: None,
            status: DupStatus::NoCode,
            matches: Vec::new(),
        };
    };
    let norm = normalize_code(&raw_code);
    let mut matches = Vec::new();

    if cfg.dup_check.check_library {
        if let Some(path) = library.get(&norm) {
            matches.push(DupMatch {
                source: "library",
                code: norm.clone(),
                detail: path.display().to_string(),
                peer_hash: None,
                peer_name: None,
                path: Some(path.display().to_string()),
            });
        }
    }

    if cfg.dup_check.check_qb {
        if let Some(peers) = qb_index.get(&norm) {
            for (ph, pn) in peers {
                if ph.eq_ignore_ascii_case(hash) {
                    continue;
                }
                matches.push(DupMatch {
                    source: "qb",
                    code: norm.clone(),
                    detail: format!("{pn} ({})", short_hash(ph)),
                    peer_hash: Some(ph.clone()),
                    peer_name: Some(pn.clone()),
                    path: None,
                });
            }
        }
    }

    let status = if matches.is_empty() {
        DupStatus::Ok
    } else {
        DupStatus::Duplicate
    };

    DupReport {
        hash: hash.to_string(),
        name: name.to_string(),
        code: Some(norm),
        status,
        matches,
    }
}

pub fn match_summary(report: &DupReport) -> String {
    report
        .matches
        .iter()
        .map(|m| format!("{}: {}", m.source, m.detail))
        .collect::<Vec<_>>()
        .join(" | ")
}

pub fn format_report(report: &DupReport) -> String {
    let code = report.code.as_deref().unwrap_or("-");
    let status = match report.status {
        DupStatus::Ok => "ok",
        DupStatus::Duplicate => "duplicate",
        DupStatus::NoCode => "no_code",
    };
    let mut out = format!(
        "status={status}\nhash={}\nname={}\ncode={code}",
        report.hash, report.name
    );
    for (i, m) in report.matches.iter().enumerate() {
        out.push_str(&format!("\nmatch[{}]={} {}", i + 1, m.source, m.detail));
    }
    out
}

pub fn format_telegram_alert(report: &DupReport) -> String {
    let code = report.code.as_deref().unwrap_or("-");
    let mut msg = format!(
        "[qb-manager] 重复任务\ncode={code}\nname={}\nhash={}",
        report.name,
        short_hash(&report.hash)
    );
    for m in &report.matches {
        match m.source {
            "library" => msg.push_str(&format!("\nmatch=library {}", m.detail)),
            "qb" => msg.push_str(&format!(
                "\nmatch=qb {} hash={}",
                m.peer_name.as_deref().unwrap_or("?"),
                m.peer_hash
                    .as_ref()
                    .map(|h| short_hash(h))
                    .unwrap_or_else(|| "?".into())
            )),
            _ => msg.push_str(&format!("\nmatch={} {}", m.source, m.detail)),
        }
    }
    msg
}

pub fn short_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}

pub fn find_hash_by_short(state: &DupState, short: &str) -> Option<String> {
    if short.is_empty() {
        return None;
    }
    if state.entries.contains_key(short) {
        return Some(short.to_string());
    }
    let mut matches: Vec<String> = state
        .entries
        .keys()
        .filter(|h| h.starts_with(short))
        .cloned()
        .collect();
    if matches.len() == 1 {
        return matches.pop();
    }
    None
}

pub fn log_report(report: &DupReport) {
    match report.status {
        DupStatus::Ok => info!(
            hash = %report.hash,
            code = ?report.code,
            "dup: ok (no match)"
        ),
        DupStatus::NoCode => info!(hash = %report.hash, name = %report.name, "dup: no code"),
        DupStatus::Duplicate => info!(
            hash = %report.hash,
            code = ?report.code,
            matches = %match_summary(report),
            "dup: DUPLICATE"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_matches_library_style_names() {
        assert_eq!(normalize_code("ABP-984-UC"), normalize_code("ABP-984"));
        assert_eq!(
            extract_normalized_code_with_strip("ABP-984-UC", &[]).as_deref(),
            Some("ABP-984")
        );
    }
}
