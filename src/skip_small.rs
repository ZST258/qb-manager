//! During download: mark files below min_file_size as "do not download" (priority 0).
//! Does NOT replace archive-time delete_small_files — that stays in process.rs.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::qb::{is_download_complete, QbClient, Torrent};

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
    let mut state_changed = false;
    if !cfg.is_strict_dry_run() {
        let old_len = state.checked.len();
        state.checked.retain(|hash, _| live.contains(hash.as_str()));
        state_changed = state.checked.len() != old_len;
    }

    for t in torrents {
        if !cfg.tags_are_managed(&t.tags) {
            continue;
        }
        if state.checked.get(&t.hash) == Some(&cfg.rules.min_file_size_mb) {
            continue;
        }
        if !skip_small_download_is_eligible(t) {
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
            if cfg.actions_enabled() {
                let previous = state
                    .checked
                    .insert(t.hash.clone(), cfg.rules.min_file_size_mb);
                state_changed |= previous != Some(cfg.rules.min_file_size_mb);
            }
            continue;
        }

        // The daemon snapshot and file list can be stale by the time a write is about to happen.
        // Re-read this exact hash only when there is actual work, and re-apply every safety gate
        // immediately before changing qBittorrent state.
        let live = match crate::control::submodule_torrent(client, &t.hash).await {
            Ok(Some(live)) => live,
            Ok(None) => {
                warn!(
                    hash = %t.hash,
                    "skip_small: torrent disappeared before priority update"
                );
                continue;
            }
            Err(e) => {
                warn!(
                    hash = %t.hash,
                    error = %format!("{e:#}"),
                    "skip_small: live torrent revalidation failed"
                );
                continue;
            }
        };
        let ineligible_reason = if !cfg.tags_are_managed(&live.tags) {
            Some("required tags are missing")
        } else if !skip_small_download_is_eligible(&live) {
            Some("torrent is no longer an eligible incomplete download")
        } else {
            None
        };
        if let Some(reason) = ineligible_reason {
            warn!(
                hash = %t.hash,
                state = %live.state,
                reason,
                "skip_small: live torrent is no longer eligible; skip priority update"
            );
            continue;
        }

        match client
            .set_file_priority(&t.hash, &ids, 0, cfg.is_observe())
            .await
        {
            Ok(()) => {
                if cfg.actions_enabled() {
                    let previous = state
                        .checked
                        .insert(t.hash.clone(), cfg.rules.min_file_size_mb);
                    state_changed |= previous != Some(cfg.rules.min_file_size_mb);
                    total_skipped += ids.len();
                    torrents_touched += 1;
                    info!(
                        hash = %t.hash,
                        name = %truncate(&t.name, 60),
                        n = ids.len(),
                        min_mb = cfg.rules.min_file_size_mb,
                        "skip_small: set priority=0 for small files"
                    );
                } else {
                    info!(
                        hash = %t.hash,
                        n = ids.len(),
                        "skip_small: observe mode left file priorities unchanged"
                    );
                }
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

fn skip_small_download_is_eligible(torrent: &Torrent) -> bool {
    !is_download_complete(torrent)
        && torrent_has_metadata(torrent)
        && is_incomplete_download_state(&torrent.state)
}

fn is_incomplete_download_state(state: &str) -> bool {
    matches!(
        state,
        "allocating"
            | "downloading"
            | "forcedDL"
            | "queuedDL"
            | "stalledDL"
            | "checkingDL"
            | "stoppedDL"
            | "pausedDL"
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    struct MockQbServer {
        endpoint: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockQbServer {
        fn spawn(files_body: String, torrent_body: String) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = requests.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let should_stop = stop.clone();
            let handle = std::thread::spawn(move || {
                while !should_stop.load(Ordering::Acquire) {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                            continue;
                        }
                        Err(error) => panic!("mock qB accept failed: {error}"),
                    };
                    let mut buffer = [0_u8; 8192];
                    let count = stream.read(&mut buffer).unwrap();
                    let request = String::from_utf8_lossy(&buffer[..count]);
                    let first_line = request.lines().next().unwrap_or_default().to_string();
                    captured.lock().unwrap().push(first_line.clone());

                    let (status, body) = if first_line.contains("/api/v2/torrents/files?") {
                        ("200 OK", files_body.as_str())
                    } else if first_line.contains("/api/v2/torrents/info?") {
                        ("200 OK", torrent_body.as_str())
                    } else if first_line.starts_with("POST /api/v2/torrents/filePrio ") {
                        ("200 OK", "")
                    } else {
                        ("404 Not Found", "unexpected request")
                    };
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            });
            Self {
                endpoint,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockQbServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
        }
    }

    fn test_config(root: &tempfile::TempDir, endpoint: &str) -> Config {
        test_config_with_mode(root, endpoint, "active")
    }

    fn test_config_with_mode(root: &tempfile::TempDir, endpoint: &str, mode: &str) -> Config {
        let downloads = root.path().join("downloads");
        let library = root.path().join("library");
        std::fs::create_dir(&downloads).unwrap();
        std::fs::create_dir(&library).unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules:\n  min_file_size_mb: 1\nsafety:\n  mode: {mode}\n  required_tags: [qb-manager]\nskip_small_files:\n  enabled: true\n",
                downloads.display(),
                library.display()
            ),
        )
        .unwrap();
        Config::load(&config_path).unwrap()
    }

    fn torrent(state: &str, tags: &str, has_metadata: bool) -> Torrent {
        serde_json::from_value(serde_json::json!({
            "hash": HASH,
            "name": "candidate",
            "progress": 0.5,
            "ratio": 0.0,
            "state": state,
            "tags": tags,
            "has_metadata": has_metadata,
            "total_size": if has_metadata { 2_000_000 } else { 0 }
        }))
        .unwrap()
    }

    fn torrent_response(torrent: &Torrent) -> String {
        serde_json::to_string(&[torrent]).unwrap()
    }

    fn completed_torrent(state: &str) -> Torrent {
        let mut torrent = torrent(state, "qb-manager", true);
        torrent.progress = 1.0;
        torrent.amount_left = 0;
        torrent
    }

    fn small_file_response(priority: i32) -> String {
        serde_json::json!([{
            "index": 0,
            "name": "sample.txt",
            "size": 1024,
            "priority": priority,
            "progress": 0.0
        }])
        .to_string()
    }

    #[tokio::test]
    async fn stale_live_torrent_never_reaches_file_priority_mutation() {
        let cases = [
            ("disappeared", "[]".to_string()),
            (
                "tag removed",
                torrent_response(&torrent("downloading", "manual", true)),
            ),
            (
                "metadata removed",
                torrent_response(&torrent("metaDL", "qb-manager", false)),
            ),
            (
                "error state",
                torrent_response(&torrent("error", "qb-manager", true)),
            ),
            (
                "missing state",
                torrent_response(&torrent("missingFiles", "qb-manager", true)),
            ),
            (
                "resume-data check",
                torrent_response(&torrent("checkingResumeData", "qb-manager", true)),
            ),
            (
                "moving state",
                torrent_response(&torrent("moving", "qb-manager", true)),
            ),
            (
                "uploading completed",
                torrent_response(&completed_torrent("uploading")),
            ),
            (
                "stalled seeding completed",
                torrent_response(&completed_torrent("stalledUP")),
            ),
            (
                "stopped seeding completed",
                torrent_response(&completed_torrent("stoppedUP")),
            ),
        ];

        for (case, live_body) in cases {
            let server = MockQbServer::spawn(small_file_response(1), live_body);
            let root = tempfile::tempdir().unwrap();
            let config = test_config(&root, &server.endpoint);
            let snapshot = torrent("downloading", "qb-manager", true);
            let mut client = QbClient::new(&config).unwrap();
            let mut state = SkipSmallState::default();

            let result = skip_small_files_in_active(
                &config,
                &mut client,
                std::slice::from_ref(&snapshot),
                &mut state,
            )
            .await
            .unwrap();

            assert_eq!(result, (0, false), "case: {case}");
            assert!(!state.checked.contains_key(HASH), "case: {case}");
            let requests = server.requests();
            assert_eq!(requests.len(), 2, "case: {case}: {requests:?}");
            assert!(requests[0].starts_with("GET /api/v2/torrents/files?"));
            assert!(requests[1].starts_with("GET /api/v2/torrents/info?"));
            assert!(
                requests.iter().all(|line| !line.contains("filePrio")),
                "case: {case}: {requests:?}"
            );
        }
    }

    #[tokio::test]
    async fn completed_upload_snapshots_are_never_posted_or_cached() {
        for state_name in ["uploading", "stalledUP", "stoppedUP"] {
            let server = MockQbServer::spawn(small_file_response(1), "[]".to_string());
            let root = tempfile::tempdir().unwrap();
            let config = test_config(&root, &server.endpoint);
            let snapshot = completed_torrent(state_name);
            let mut client = QbClient::new(&config).unwrap();
            let mut state = SkipSmallState::default();

            let result = skip_small_files_in_active(
                &config,
                &mut client,
                std::slice::from_ref(&snapshot),
                &mut state,
            )
            .await
            .unwrap();

            assert_eq!(result, (0, false), "state: {state_name}");
            assert!(!state.checked.contains_key(HASH), "state: {state_name}");
            assert!(server.requests().is_empty(), "state: {state_name}");
        }
    }

    #[tokio::test]
    async fn live_revalidation_happens_immediately_before_priority_mutation() {
        let current = torrent("downloading", "qb-manager", true);
        let server = MockQbServer::spawn(small_file_response(1), torrent_response(&current));
        let root = tempfile::tempdir().unwrap();
        let config = test_config(&root, &server.endpoint);
        let mut client = QbClient::new(&config).unwrap();
        let mut state = SkipSmallState::default();

        let result = skip_small_files_in_active(
            &config,
            &mut client,
            std::slice::from_ref(&current),
            &mut state,
        )
        .await
        .unwrap();

        assert_eq!(result, (1, true));
        assert_eq!(state.checked.get(HASH), Some(&1));
        let requests = server.requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(requests[0].starts_with("GET /api/v2/torrents/files?"));
        assert!(requests[1].starts_with("GET /api/v2/torrents/info?"));
        assert!(requests[2].starts_with("POST /api/v2/torrents/filePrio "));
    }

    #[tokio::test]
    async fn no_live_revalidation_request_when_no_file_priority_needs_change() {
        let current = torrent("downloading", "qb-manager", true);
        let server = MockQbServer::spawn(small_file_response(0), "[]".to_string());
        let root = tempfile::tempdir().unwrap();
        let config = test_config(&root, &server.endpoint);
        let mut client = QbClient::new(&config).unwrap();
        let mut state = SkipSmallState::default();

        let result = skip_small_files_in_active(
            &config,
            &mut client,
            std::slice::from_ref(&current),
            &mut state,
        )
        .await
        .unwrap();

        assert_eq!(result, (0, true));
        assert_eq!(state.checked.get(HASH), Some(&1));
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert!(requests[0].starts_with("GET /api/v2/torrents/files?"));
    }

    #[tokio::test]
    async fn observe_mode_never_caches_a_priority_change_that_was_not_applied() {
        let current = torrent("downloading", "qb-manager", true);
        let server = MockQbServer::spawn(small_file_response(1), torrent_response(&current));
        let root = tempfile::tempdir().unwrap();
        let config = test_config_with_mode(&root, &server.endpoint, "observe");
        let mut client = QbClient::new(&config).unwrap();
        let mut state = SkipSmallState::default();

        let result = skip_small_files_in_active(
            &config,
            &mut client,
            std::slice::from_ref(&current),
            &mut state,
        )
        .await
        .unwrap();

        assert_eq!(result, (0, false));
        assert!(!state.checked.contains_key(HASH));
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests.iter().all(|line| !line.contains("filePrio")));
    }
}
