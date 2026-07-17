use std::cell::Cell;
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
use crate::library::{
    is_incomplete_archive_name, path_has_incomplete_archive_component, LibraryCatalog,
};
use crate::qb::Torrent;
use crate::state::StateStore;

pub const STALE_DUP_HISTORY_TTL_SECS: u64 = 90 * 24 * 60 * 60;
pub const STALE_DUP_HISTORY_LIMIT: usize = 2_048;

#[derive(Debug, Clone)]
pub struct LibraryIndexMatch {
    pub library_id: Option<String>,
    pub path: PathBuf,
    pub stale: bool,
}

#[derive(Debug, Clone, Default)]
pub struct LibraryIndex {
    entries: HashMap<String, Vec<LibraryIndexMatch>>,
    incomplete_libraries: Vec<String>,
}

impl LibraryIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, code: &str) -> Option<&Vec<LibraryIndexMatch>> {
        self.entries.get(code)
    }

    pub fn is_complete(&self) -> bool {
        self.incomplete_libraries.is_empty()
    }

    pub fn incomplete_libraries(&self) -> &[String] {
        &self.incomplete_libraries
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DupStatus {
    Ok,
    Duplicate,
    NoCode,
    Incomplete,
}

#[derive(Debug, Clone)]
pub struct DupMatch {
    pub source: &'static str, // "qb" | "library"
    pub code: String,
    pub detail: String,
    pub peer_hash: Option<String>,
    pub peer_name: Option<String>,
    pub path: Option<String>,
    pub library_id: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone)]
pub struct DupReport {
    pub hash: String,
    pub name: String,
    pub code: Option<String>,
    pub status: DupStatus,
    pub matches: Vec<DupMatch>,
    pub incomplete_libraries: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DupState {
    pub entries: HashMap<String, DupStateEntry>,
    /// Hashes already seen by daemon (new-torrent detection).
    #[serde(default)]
    pub seen_hashes: HashSet<String>,
    /// Distinguishes a genuinely first run from an initialized daemon whose qB list is empty.
    #[serde(default)]
    seen_initialized: bool,
    #[serde(skip)]
    dirty: Cell<bool>,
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
    index: LibraryIndex,
    refreshed_at: Option<Instant>,
    dirty: bool,
}

impl LibraryIndexCache {
    pub fn snapshot(&mut self, cfg: &Config, force: bool) -> LibraryIndex {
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
        let mut state = match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        };
        // Backward compatibility for state written before `seen_initialized` existed.
        if !state.seen_initialized && !state.seen_hashes.is_empty() {
            state.seen_initialized = true;
            state.dirty.set(true);
        }
        state
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::jobs::write_atomic(path, self)
            .with_context(|| format!("write dup state {}", path.display()))?;
        self.dirty.set(false);
        Ok(())
    }

    pub fn save_if_dirty(&self, path: &Path) -> Result<bool> {
        if !self.dirty.get() {
            return Ok(false);
        }
        self.save(path)?;
        Ok(true)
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
        self.dirty.set(true);
    }

    pub fn remove(&mut self, hash: &str) {
        if self.entries.remove(hash).is_some() {
            self.dirty.set(true);
        }
    }

    pub fn mark_seen(&mut self, hash: &str) {
        let inserted = self.seen_hashes.insert(hash.to_string());
        let changed = !self.seen_initialized || inserted;
        self.seen_initialized = true;
        if changed {
            self.dirty.set(true);
        }
    }

    pub fn has_seen(&self, hash: &str) -> bool {
        self.seen_hashes.contains(hash)
    }

    pub fn seen_initialized(&self) -> bool {
        self.seen_initialized
    }

    pub fn initialize_seen(&mut self) {
        if !self.seen_initialized {
            self.seen_initialized = true;
            self.dirty.set(true);
        }
    }

    /// Forget hashes that no longer exist in qB. `seen_initialized` remains set so a later torrent
    /// is treated as new even after qB was empty or the daemon restarted while it was empty.
    pub fn retain_live_seen<F>(&mut self, is_live: F) -> usize
    where
        F: Fn(&str) -> bool,
    {
        self.seen_initialized |= !self.seen_hashes.is_empty();
        let before = self.seen_hashes.len();
        self.seen_hashes.retain(|hash| is_live(hash));
        let removed = before.saturating_sub(self.seen_hashes.len());
        if removed > 0 {
            self.dirty.set(true);
        }
        removed
    }

    /// Keep every live entry and a bounded, time-limited history of handled duplicate alerts.
    pub fn prune_stale<F>(
        &mut self,
        is_live: F,
        now: u64,
        history_ttl_secs: u64,
        history_limit: usize,
    ) -> usize
    where
        F: Fn(&str) -> bool,
    {
        let cutoff = now.saturating_sub(history_ttl_secs);
        let before = self.entries.len();
        self.entries.retain(|hash, entry| {
            is_live(hash)
                || (matches!(entry.status.as_str(), "alerted" | "ignored" | "deleted")
                    && entry.updated_at >= cutoff)
        });

        let stale_count = self.entries.keys().filter(|hash| !is_live(hash)).count();
        if stale_count <= history_limit {
            let removed = before.saturating_sub(self.entries.len());
            if removed > 0 {
                self.dirty.set(true);
            }
            return removed;
        }
        let mut stale = self
            .entries
            .iter()
            .filter(|(hash, _)| !is_live(hash))
            .map(|(hash, entry)| (hash.clone(), entry.updated_at))
            .collect::<Vec<_>>();
        stale.sort_unstable_by(|left, right| {
            right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0))
        });
        for (hash, _) in stale.into_iter().skip(history_limit) {
            self.entries.remove(&hash);
        }
        let removed = before.saturating_sub(self.entries.len());
        if removed > 0 {
            self.dirty.set(true);
        }
        removed
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Index dest_dir top-level entries by normalized code.
pub fn build_library_index(cfg: &Config) -> LibraryIndex {
    let mut index = LibraryIndex::new();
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
        if name.starts_with('.') || is_incomplete_archive_name(&name) {
            continue;
        }
        if let Some(code) = extract_normalized_code_with_strip(&name, strip) {
            index
                .entries
                .entry(code)
                .or_default()
                .push(LibraryIndexMatch {
                    library_id: None,
                    path: ent.path(),
                    stale: false,
                });
        }
    }
    debug!(n = index.entries.len(), "dup: library index built");
    index
}

pub fn build_cached_library_index(
    catalog: &LibraryCatalog,
    state: &StateStore,
) -> Result<LibraryIndex> {
    let statuses = state
        .list_library_snapshot_statuses()?
        .into_iter()
        .map(|status| (status.library_id.clone(), status))
        .collect::<HashMap<_, _>>();
    let mut index = LibraryIndex::new();
    for library in catalog.libraries.iter().filter(|library| library.enabled) {
        let stale = statuses
            .get(&library.id)
            .is_none_or(|status| status.health_state == "offline" || status.index_state != "fresh");
        for entry in state.list_library_index(&library.id)? {
            if entry.normalized_code.is_empty()
                || cached_entry_is_incomplete(&entry.name, &entry.relative_path)
            {
                continue;
            }
            index
                .entries
                .entry(entry.normalized_code.to_ascii_uppercase())
                .or_default()
                .push(LibraryIndexMatch {
                    library_id: Some(library.id.clone()),
                    path: library.root().join(entry.relative_path),
                    stale,
                });
        }
        if stale {
            index.incomplete_libraries.push(library.id.clone());
        }
    }
    Ok(index)
}

pub fn duplicate_candidate_code(cfg: &Config, name: &str, content_path: &str) -> Option<String> {
    extract_normalized_code_with_strip(name, &cfg.rules.code_strip_patterns).or_else(|| {
        Path::new(content_path)
            .file_name()
            .map(|value| value.to_string_lossy())
            .and_then(|leaf| {
                extract_normalized_code_with_strip(&leaf, &cfg.rules.code_strip_patterns)
            })
    })
}

/// Build a compact index for only the codes needed by this daemon/CLI pass. StateStore performs
/// the underlying SQLite lookup in batches of at most 128 parameters.
pub fn build_targeted_cached_library_index(
    catalog: &LibraryCatalog,
    state: &StateStore,
    codes: &[String],
) -> Result<LibraryIndex> {
    let statuses = state
        .list_library_snapshot_statuses()?
        .into_iter()
        .map(|status| (status.library_id.clone(), status))
        .collect::<HashMap<_, _>>();
    let enabled = catalog
        .libraries
        .iter()
        .filter(|library| library.enabled)
        .map(|library| (library.id.clone(), library))
        .collect::<HashMap<_, _>>();
    let mut index = LibraryIndex::new();
    for library in enabled.values() {
        let stale = statuses
            .get(&library.id)
            .is_none_or(|status| status.health_state == "offline" || status.index_state != "fresh");
        if stale {
            index.incomplete_libraries.push(library.id.clone());
        }
    }
    for entry in state.library_index_entries_by_codes(codes)? {
        let Some(library) = enabled.get(&entry.library_id) else {
            continue;
        };
        if entry.normalized_code.is_empty()
            || cached_entry_is_incomplete(&entry.name, &entry.relative_path)
        {
            continue;
        }
        let stale = statuses
            .get(&entry.library_id)
            .is_none_or(|status| status.health_state == "offline" || status.index_state != "fresh");
        index
            .entries
            .entry(entry.normalized_code.to_ascii_uppercase())
            .or_default()
            .push(LibraryIndexMatch {
                library_id: Some(entry.library_id),
                path: library.root().join(entry.relative_path),
                stale,
            });
    }
    index.incomplete_libraries.sort_unstable();
    Ok(index)
}

fn cached_entry_is_incomplete(name: &str, relative_path: &str) -> bool {
    is_incomplete_archive_name(name)
        || path_has_incomplete_archive_component(Path::new(relative_path))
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
    library: &LibraryIndex,
) -> DupReport {
    let qb_index = build_qb_index(torrents, hash, &cfg.rules.code_strip_patterns);
    check_duplicate_indexed(cfg, hash, name, content_path, library, &qb_index)
}

pub fn check_duplicate_indexed(
    cfg: &Config,
    hash: &str,
    name: &str,
    content_path: &str,
    library: &LibraryIndex,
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
            incomplete_libraries: Vec::new(),
        };
    };
    let norm = normalize_code(&raw_code);
    let mut matches = Vec::new();

    if cfg.dup_check.check_library {
        if let Some(library_matches) = library.get(&norm) {
            for item in library_matches {
                let path = item.path.display().to_string();
                let label = item.library_id.as_deref().unwrap_or("library");
                matches.push(DupMatch {
                    source: "library",
                    code: norm.clone(),
                    detail: format!("[{label}{}] {path}", if item.stale { ":stale" } else { "" }),
                    peer_hash: None,
                    peer_name: None,
                    path: Some(path),
                    library_id: item.library_id.clone(),
                    stale: item.stale,
                });
            }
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
                    library_id: None,
                    stale: false,
                });
            }
        }
    }

    let status = if !matches.is_empty() {
        DupStatus::Duplicate
    } else if cfg.dup_check.check_library && !library.is_complete() {
        DupStatus::Incomplete
    } else {
        DupStatus::Ok
    };

    DupReport {
        hash: hash.to_string(),
        name: name.to_string(),
        code: Some(norm),
        status,
        matches,
        incomplete_libraries: library.incomplete_libraries().to_vec(),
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
        DupStatus::Incomplete => "incomplete",
    };
    let mut out = format!(
        "status={status}\nhash={}\nname={}\ncode={code}",
        report.hash, report.name
    );
    for (i, m) in report.matches.iter().enumerate() {
        out.push_str(&format!("\nmatch[{}]={} {}", i + 1, m.source, m.detail));
    }
    if !report.incomplete_libraries.is_empty() {
        out.push_str(&format!(
            "\nincomplete_libraries={}",
            report.incomplete_libraries.join(",")
        ));
    }
    out
}

pub fn format_telegram_alert(report: &DupReport) -> String {
    format_telegram_alert_localized(report, true)
}

pub fn format_telegram_alert_localized(report: &DupReport, chinese: bool) -> String {
    let code = report.code.as_deref().unwrap_or("-");
    let mut msg = if chinese {
        format!(
            "编号：{code}\n任务：{}\n哈希：{}",
            report.name,
            short_hash(&report.hash)
        )
    } else {
        format!(
            "Code: {code}\nTorrent: {}\nHash: {}",
            report.name,
            short_hash(&report.hash)
        )
    };
    for m in &report.matches {
        match m.source {
            "library" => {
                let id = m.library_id.as_deref().unwrap_or("library");
                let stale = if m.stale {
                    if chinese {
                        "，索引过期"
                    } else {
                        ", stale index"
                    }
                } else {
                    ""
                };
                msg.push_str(&format!(
                    "\n{} [{id}{stale}]：{}",
                    if chinese { "媒体库" } else { "Library" },
                    m.path.as_deref().unwrap_or(&m.detail)
                ));
            }
            "qb" => msg.push_str(&format!(
                "\n{}：{} ({})",
                if chinese { "qB 任务" } else { "qB torrent" },
                m.peer_name.as_deref().unwrap_or("?"),
                m.peer_hash
                    .as_ref()
                    .map(|h| short_hash(h))
                    .unwrap_or_else(|| "?".into())
            )),
            _ => msg.push_str(&format!("\n{}：{}", m.source, m.detail)),
        }
    }
    if !report.incomplete_libraries.is_empty() {
        msg.push_str(&format!(
            "\n{}：{}",
            if chinese {
                "未完成索引"
            } else {
                "Incomplete indexes"
            },
            report.incomplete_libraries.join(", ")
        ));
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
        DupStatus::Incomplete => warn!(
            hash = %report.hash,
            code = ?report.code,
            libraries = %report.incomplete_libraries.join(","),
            "dup: cached library index is incomplete; no-match result is not authoritative"
        ),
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

    #[test]
    fn incomplete_library_snapshots_are_explicit() {
        let mut index = LibraryIndex::new();
        index.incomplete_libraries.push("cloud-main".to_string());
        assert!(!index.is_complete());
        assert_eq!(index.incomplete_libraries(), ["cloud-main"]);
    }

    #[test]
    fn cached_unpublished_entries_are_excluded_case_insensitively() {
        assert!(cached_entry_is_incomplete(
            "ABC-123.InCoMpLeTe",
            "ABC-123.InCoMpLeTe"
        ));
        assert!(cached_entry_is_incomplete(
            "video.mp4",
            "ABC-123.incomplete/video.mp4"
        ));
        assert!(!cached_entry_is_incomplete("ABC-123", "ABC-123"));
    }

    #[test]
    fn seen_hashes_follow_live_qb_set_without_losing_initialization() {
        let mut state = DupState::default();
        state.mark_seen("gone");
        state.mark_seen("live");

        assert_eq!(state.retain_live_seen(|hash| hash == "live"), 1);
        assert!(state.seen_initialized());
        assert!(state.has_seen("live"));
        assert!(!state.has_seen("gone"));

        assert_eq!(state.retain_live_seen(|_| false), 1);
        assert!(state.seen_hashes.is_empty());
        assert!(state.seen_initialized());
    }

    #[test]
    fn empty_first_scan_initialization_survives_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dup-state.json");
        let mut state = DupState::default();
        state.initialize_seen();
        state.save(&path).unwrap();

        let loaded = DupState::load(&path);
        assert!(loaded.seen_initialized());
        assert!(loaded.seen_hashes.is_empty());
    }

    #[test]
    fn stale_duplicate_history_has_ttl_and_cap_but_live_entries_are_preserved() {
        let mut state = DupState::default();
        for (hash, status, updated_at) in [
            ("live", "alerted", 1),
            ("recent-alert", "alerted", 95),
            ("recent-ignore", "ignored", 94),
            ("old-ignore", "ignored", 10),
        ] {
            state.entries.insert(
                hash.to_string(),
                DupStateEntry {
                    status: status.to_string(),
                    code: String::new(),
                    name: String::new(),
                    match_summary: String::new(),
                    updated_at,
                },
            );
        }

        let removed = state.prune_stale(|hash| hash == "live", 100, 20, 1);

        assert_eq!(removed, 2);
        assert!(state.entries.contains_key("live"));
        assert!(state.entries.contains_key("recent-alert"));
        assert!(!state.entries.contains_key("recent-ignore"));
        assert!(!state.entries.contains_key("old-ignore"));
    }
}
