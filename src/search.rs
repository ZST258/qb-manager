use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use tracing::warn;

use crate::code::{extract_normalized_code_with_strip, normalize_code};
use crate::config::Config;
use crate::library::{
    is_incomplete_archive_name, path_has_incomplete_archive_component, LibraryCatalog, LibraryKind,
};
use crate::qb::Torrent;
use crate::state::StateStore;

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub source: &'static str, // "library" | "qb"
    pub code: Option<String>,
    pub name: String,
    pub path: Option<String>,
    pub hash: Option<String>,
    pub library_id: Option<String>,
    pub library_kind: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSource {
    All,
    Library,
    Qb,
}

impl SearchSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Library => "library",
            Self::Qb => "qb",
        }
    }

    pub fn includes_library(self) -> bool {
        matches!(self, Self::All | Self::Library)
    }

    pub fn includes_qb(self) -> bool {
        matches!(self, Self::All | Self::Qb)
    }

    pub fn from_callback(value: &str) -> Option<Self> {
        match value {
            "a" => Some(Self::All),
            "l" => Some(Self::Library),
            "q" => Some(Self::Qb),
            _ => None,
        }
    }

    pub fn callback_code(self) -> &'static str {
        match self {
            Self::All => "a",
            Self::Library => "l",
            Self::Qb => "q",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRequest {
    pub source: SearchSource,
    pub query: String,
}

/// Parse the arguments following `/find`.
///
/// Telegram input is deliberately bounded here rather than in rendering code so an oversized
/// query can never be copied into a callback session or sent to either search backend.
pub fn parse_search_request(arguments: &str) -> Result<SearchRequest> {
    let mut parts = arguments.split_whitespace();
    let first = parts.next().unwrap_or_default();
    let (source, query_parts) = if first == "--source" {
        let value = parts
            .next()
            .ok_or_else(|| anyhow::anyhow!("--source requires all, library, or qb"))?;
        (parse_source(value)?, parts.collect::<Vec<_>>())
    } else if let Some(value) = first.strip_prefix("--source=") {
        (parse_source(value)?, parts.collect::<Vec<_>>())
    } else {
        let mut query = Vec::new();
        if !first.is_empty() {
            query.push(first);
        }
        query.extend(parts);
        (SearchSource::All, query)
    };
    let query = query_parts.join(" ");
    let length = query.chars().count();
    if !(1..=128).contains(&length) {
        bail!("find query must contain 1 to 128 characters");
    }
    Ok(SearchRequest { source, query })
}

fn parse_source(value: &str) -> Result<SearchSource> {
    match value.to_ascii_lowercase().as_str() {
        "all" => Ok(SearchSource::All),
        "library" => Ok(SearchSource::Library),
        "qb" => Ok(SearchSource::Qb),
        _ => bail!("--source must be all, library, or qb"),
    }
}

#[derive(Debug, Clone)]
struct QueryPlan {
    raw: String,
    raw_upper: String,
    /// Full normalized code if extractable (e.g. SSIS-522)
    code: Option<String>,
    /// Letter prefix for studio series (e.g. SSIS, IPX)
    prefix: Option<String>,
}

fn plan_query(query: &str, strip: &[String]) -> QueryPlan {
    let raw = query.trim().to_string();
    let raw_upper = raw.to_ascii_uppercase();
    let code = extract_normalized_code_with_strip(&raw, strip).map(|c| normalize_code(&c));

    let prefix = if let Some(ref c) = code {
        // SSIS-522 → also allow prefix listing is separate; for exact we keep code
        c.split('-').next().map(|s| s.to_string())
    } else {
        // pure letters like "SSIS" or "ssis"
        let letters: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .collect::<String>()
            .to_ascii_uppercase();
        let has_digit = raw.chars().any(|c| c.is_ascii_digit());
        if !letters.is_empty() && !has_digit && letters.len() >= 2 && letters.len() <= 12 {
            Some(letters)
        } else if !letters.is_empty() && raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            // mixed but no extractable code — still try letter run as prefix if starts with letters
            let head: String = raw_upper
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            if head.len() >= 2 {
                Some(head)
            } else {
                None
            }
        } else {
            None
        }
    };

    QueryPlan {
        raw,
        raw_upper,
        code,
        prefix,
    }
}

fn name_matches(plan: &QueryPlan, display: &str, entry_code: Option<&str>) -> bool {
    let display_upper = display.to_ascii_uppercase();

    // Full code query (e.g. SSIS-522 / abp984): exact normalized match only.
    // Do NOT expand to whole studio series.
    if let Some(ref q) = plan.code {
        if let Some(e) = entry_code {
            if normalize_code(e) == *q {
                return true;
            }
        }
        // display contains normalized code or compact form
        if display_upper.contains(q) {
            return true;
        }
        let compact_q: String = q.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let compact_d: String = display_upper
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        if compact_q.len() >= 4 && compact_d.contains(&compact_q) {
            return true;
        }
        if let Some(e) = entry_code {
            let compact_e: String = normalize_code(e)
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            if compact_e == compact_q {
                return true;
            }
        }
        return false;
    }

    // Prefix-only query (e.g. SSIS): all SSIS-*
    if let Some(ref pref) = plan.prefix {
        if let Some(e) = entry_code {
            let en = normalize_code(e);
            if en == *pref || en.starts_with(&format!("{pref}-")) {
                return true;
            }
        }
        if display_upper.starts_with(pref)
            || display_upper.contains(&format!("{pref}-"))
            || display_upper.contains(&format!("{pref}_"))
        {
            return true;
        }
    }

    // Free-text substring (names, fragments)
    if !plan.raw.is_empty() && display_upper.contains(&plan.raw_upper) {
        return true;
    }

    false
}

pub fn search_library(cfg: &Config, query: &str) -> Result<Vec<SearchHit>> {
    let strip = &cfg.rules.code_strip_patterns;
    let plan = plan_query(query, strip);
    let dest = &cfg.paths.dest_dir;
    let mut hits = Vec::new();

    if !dest.is_dir() {
        warn!(path = %dest.display(), "search: dest_dir not a directory");
        return Ok(hits);
    }

    let rd = match std::fs::read_dir(dest) {
        Ok(rd) => rd,
        Err(e) => {
            warn!(path = %dest.display(), error = %e, "search: read dest_dir failed");
            return Ok(hits);
        }
    };

    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || is_incomplete_archive_name(&name) {
            continue;
        }
        let code = extract_normalized_code_with_strip(&name, strip);
        if name_matches(&plan, &name, code.as_deref()) {
            hits.push(SearchHit {
                source: "library",
                code,
                name: name.clone(),
                path: Some(ent.path().display().to_string()),
                hash: None,
                library_id: None,
                library_kind: None,
                stale: false,
            });
        }
    }

    hits.sort_by(|a, b| {
        a.code
            .as_deref()
            .unwrap_or(&a.name)
            .cmp(b.code.as_deref().unwrap_or(&b.name))
    });
    Ok(hits)
}

/// Search durable per-library snapshots without touching local disks or cloud mounts.
pub fn search_cached_libraries(
    cfg: &Config,
    catalog: &LibraryCatalog,
    state: &StateStore,
    query: &str,
) -> Result<Vec<SearchHit>> {
    let strip = &cfg.rules.code_strip_patterns;
    let plan = plan_query(query, strip);
    let statuses = state
        .list_library_snapshot_statuses()?
        .into_iter()
        .map(|status| (status.library_id.clone(), status))
        .collect::<std::collections::HashMap<_, _>>();
    let mut hits = Vec::new();
    for library in catalog.libraries.iter().filter(|library| library.enabled) {
        let stale = statuses
            .get(&library.id)
            .is_none_or(|status| status.index_state != "fresh" || status.health_state == "offline");
        for entry in state.list_library_index(&library.id)? {
            if is_incomplete_archive_name(&entry.name)
                || path_has_incomplete_archive_component(Path::new(&entry.relative_path))
            {
                continue;
            }
            let code = (!entry.normalized_code.is_empty())
                .then(|| entry.normalized_code.to_ascii_uppercase());
            if !name_matches(&plan, &entry.name, code.as_deref()) {
                continue;
            }
            hits.push(SearchHit {
                source: "library",
                code,
                name: entry.name,
                path: Some(
                    library
                        .root()
                        .join(&entry.relative_path)
                        .display()
                        .to_string(),
                ),
                hash: None,
                library_id: Some(library.id.clone()),
                library_kind: Some(
                    match library.kind() {
                        LibraryKind::Local => "local",
                        LibraryKind::RcloneMount => "rclone_mount",
                    }
                    .to_string(),
                ),
                stale,
            });
        }
    }
    hits.sort_by(|left, right| {
        left.code
            .as_deref()
            .unwrap_or(&left.name)
            .cmp(right.code.as_deref().unwrap_or(&right.name))
            .then_with(|| left.library_id.cmp(&right.library_id))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(hits)
}

pub fn search_qb(cfg: &Config, torrents: &[Torrent], query: &str) -> Vec<SearchHit> {
    let strip = &cfg.rules.code_strip_patterns;
    let plan = plan_query(query, strip);
    let mut hits = Vec::new();

    for t in torrents {
        let mut code = extract_normalized_code_with_strip(&t.name, strip);
        if code.is_none() && !t.content_path.is_empty() {
            let leaf = Path::new(&t.content_path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            code = extract_normalized_code_with_strip(&leaf, strip);
        }
        let matched = name_matches(&plan, &t.name, code.as_deref())
            || (!t.content_path.is_empty()
                && name_matches(
                    &plan,
                    Path::new(&t.content_path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(""),
                    code.as_deref(),
                ));
        if matched {
            hits.push(SearchHit {
                source: "qb",
                code,
                name: t.name.clone(),
                path: if t.content_path.is_empty() {
                    None
                } else {
                    Some(
                        cfg.map_to_host(Path::new(&t.content_path))
                            .display()
                            .to_string(),
                    )
                },
                hash: Some(t.hash.clone()),
                library_id: None,
                library_kind: None,
                stale: false,
            });
        }
    }

    hits.sort_by(|a, b| {
        a.code
            .as_deref()
            .unwrap_or(&a.name)
            .cmp(b.code.as_deref().unwrap_or(&b.name))
    });
    hits
}

/// Search qBittorrent while enforcing the same required-tag boundary as management views.
pub fn search_managed_qb(cfg: &Config, torrents: &[Torrent], query: &str) -> Vec<SearchHit> {
    let managed = torrents
        .iter()
        .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        .cloned()
        .collect::<Vec<_>>();
    search_qb(cfg, &managed, query)
}

pub fn format_hit(hit: &SearchHit, quiet: bool) -> String {
    let code = hit.code.as_deref().unwrap_or("-");
    if quiet {
        return match hit.source {
            "library" => hit.path.clone().unwrap_or_else(|| hit.name.clone()),
            "qb" => format!(
                "{} {}",
                hit.hash
                    .as_ref()
                    .map(|h| h.chars().take(12).collect::<String>())
                    .unwrap_or_else(|| "-".into()),
                hit.name
            ),
            _ => hit.name.clone(),
        };
    }
    match hit.source {
        "library" => {
            let library = hit
                .library_id
                .as_deref()
                .map(|id| {
                    format!(
                        "{}:{}{}",
                        id,
                        hit.library_kind.as_deref().unwrap_or("library"),
                        if hit.stale { ":stale" } else { "" }
                    )
                })
                .unwrap_or_else(|| "library".to_string());
            format!(
                "{library:24}  {code:12}  {}",
                hit.path.as_deref().unwrap_or(&hit.name)
            )
        }
        "qb" => format!(
            "qb       {:12}  hash={}  {}",
            code,
            hit.hash
                .as_ref()
                .map(|h| h.chars().take(12).collect::<String>())
                .unwrap_or_else(|| "-".into()),
            truncate(&hit.name, 80)
        ),
        _ => format!("{}  {}  {}", hit.source, code, hit.name),
    }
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

/// Used by tests / callers that only have a path list.
#[allow(dead_code)]
pub fn search_paths(paths: &[PathBuf], query: &str, strip: &[String]) -> Vec<SearchHit> {
    let plan = plan_query(query, strip);
    let mut hits = Vec::new();
    for p in paths {
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_incomplete_archive_name(&name) {
            continue;
        }
        let code = extract_normalized_code_with_strip(&name, strip);
        if name_matches(&plan, &name, code.as_deref()) {
            hits.push(SearchHit {
                source: "library",
                code,
                name,
                path: Some(p.display().to_string()),
                hash: None,
                library_id: None,
                library_kind: None,
                stale: false,
            });
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_ssis_matches_series() {
        let strip: Vec<String> = vec![];
        let plan = plan_query("SSIS", &strip);
        assert_eq!(plan.prefix.as_deref(), Some("SSIS"));
        assert!(name_matches(&plan, "SSIS-082", Some("SSIS-082")));
        assert!(name_matches(&plan, "SSIS-669-UC", Some("SSIS-669")));
        assert!(!name_matches(&plan, "IPX-726", Some("IPX-726")));
    }

    #[test]
    fn exact_code_matches_uc_folder() {
        let strip: Vec<String> = vec![];
        let plan = plan_query("ABP-984", &strip);
        assert_eq!(plan.code.as_deref(), Some("ABP-984"));
        assert!(name_matches(&plan, "ABP-984-UC", Some("ABP-984")));
    }

    #[test]
    fn parses_bounded_find_sources_and_queries() {
        assert_eq!(
            parse_search_request("SSIS-522").unwrap(),
            SearchRequest {
                source: SearchSource::All,
                query: "SSIS-522".to_string()
            }
        );
        assert_eq!(
            parse_search_request("--source library a title fragment").unwrap(),
            SearchRequest {
                source: SearchSource::Library,
                query: "a title fragment".to_string()
            }
        );
        assert_eq!(
            parse_search_request("--source=QB abc").unwrap(),
            SearchRequest {
                source: SearchSource::Qb,
                query: "abc".to_string()
            }
        );
        assert!(parse_search_request("").is_err());
        assert!(parse_search_request("--source remote abc").is_err());
        assert!(parse_search_request(&"界".repeat(129)).is_err());
    }

    #[test]
    fn search_source_callback_codes_round_trip() {
        for source in [SearchSource::All, SearchSource::Library, SearchSource::Qb] {
            assert_eq!(
                SearchSource::from_callback(source.callback_code()),
                Some(source)
            );
        }
        assert_eq!(SearchSource::from_callback("other"), None);
    }

    #[test]
    fn managed_qb_search_never_returns_an_untagged_torrent() {
        let cfg: Config = serde_yaml::from_str(
            r#"
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    allow_unauthenticated_localhost: true
paths:
  download_dir: /srv/downloads
  dest_dir: /srv/library
rules: {}
"#,
        )
        .unwrap();
        let torrents = vec![
            Torrent {
                hash: "a".repeat(40),
                name: "ABC-123 managed".to_string(),
                tags: "qb-manager, movies".to_string(),
                ..Torrent::default()
            },
            Torrent {
                hash: "b".repeat(40),
                name: "ABC-123 private".to_string(),
                tags: "movies".to_string(),
                ..Torrent::default()
            },
        ];
        let hits = search_managed_qb(&cfg, &torrents, "ABC-123");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].hash.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn path_search_excludes_unpublished_archive_names() {
        let paths = vec![
            PathBuf::from("/media/ABC-123.incomplete"),
            PathBuf::from("/media/ABC-123.InCoMpLeTe"),
            PathBuf::from("/media/ABC-123"),
        ];
        let hits = search_paths(&paths, "ABC-123", &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "ABC-123");
    }
}
