use anyhow::{bail, Context, Result};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, COOKIE, REFERER, SET_COOKIE};
use reqwest::Url;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::http::{read_body_limited, read_text_limited};

const SMALL_RESPONSE_LIMIT: usize = 64 * 1024;
const TORRENT_RESPONSE_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Torrent {
    pub hash: String,
    pub name: String,
    pub progress: f64,
    pub ratio: f64,
    pub state: String,
    #[serde(default)]
    pub content_path: String,
    #[serde(default)]
    pub save_path: String,
    #[serde(default)]
    pub added_on: i64,
    #[serde(default)]
    pub magnet_uri: String,
    #[serde(default)]
    pub has_metadata: bool,
    #[serde(default)]
    pub dlspeed: i64,
    #[serde(default)]
    pub upspeed: i64,
    #[serde(default)]
    pub eta: i64,
    #[serde(default)]
    pub num_seeds: i64,
    #[serde(default)]
    pub num_complete: i64,
    #[serde(default)]
    pub amount_left: i64,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub total_size: i64,
    #[serde(default)]
    pub tracker: String,
    #[serde(default)]
    pub infohash_v1: String,
    #[serde(default)]
    pub infohash_v2: String,
    #[serde(default)]
    pub completion_on: i64,
    #[serde(default)]
    pub last_activity: i64,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: String,
    /// qB exposes this independently from `state`; checking torrents can still be force-started.
    #[serde(default)]
    pub force_start: bool,
}

#[derive(Debug, Deserialize)]
pub struct SyncDelta {
    pub rid: u64,
    #[serde(default)]
    pub full_update: bool,
    #[serde(default)]
    pub torrents: std::collections::HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub torrents_removed: Vec<String>,
}

pub struct QbClient {
    client: Client,
    base: String,
    api_key: String,
    username: String,
    password: String,
    using_api_key: bool,
    logged_in: bool,
    sid_cookie: Option<String>,
}

impl QbClient {
    pub fn new(cfg: &Config) -> Result<Self> {
        let base = cfg.qbittorrent.endpoint.trim_end_matches('/').to_string();
        let api_key = cfg.qbittorrent.api_key.trim().to_string();
        let using_api_key = !api_key.is_empty();

        let mut headers = HeaderMap::new();
        if let Ok(referer) = HeaderValue::from_str(&base) {
            headers.insert(REFERER, referer);
        }

        let client = Client::builder()
            .default_headers(headers)
            // Never forward API keys or login form credentials through an HTTP 307/308. Reverse
            // proxy users should configure the final qBittorrent endpoint explicitly.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .context("build http client")?;

        Ok(Self {
            client,
            base,
            api_key,
            username: cfg.qbittorrent.username.clone(),
            password: cfg.qbittorrent.password.clone(),
            using_api_key,
            logged_in: false,
            sid_cookie: None,
        })
    }

    /// Reuse an application-wide connection pool.
    pub fn with_client(cfg: &Config, client: Client) -> Result<Self> {
        let mut value = Self::new(cfg)?;
        value.client = client;
        Ok(value)
    }

    fn url(&self, path: &str) -> Result<Url> {
        let path = path.trim_start_matches('/');
        Url::parse(&format!("{}/{}", self.base, path))
            .with_context(|| format!("invalid url {}/{}", self.base, path))
    }

    fn apply_auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Ok(referer) = HeaderValue::from_str(&self.base) {
            req = req.header(REFERER, referer);
        }
        if self.using_api_key {
            req = req.header(AUTHORIZATION, format!("Bearer {}", self.api_key));
        } else if let Some(cookie) = &self.sid_cookie {
            req = req.header(COOKIE, cookie);
        }
        req
    }

    async fn ensure_session(&mut self) -> Result<()> {
        if self.using_api_key || self.logged_in {
            return Ok(());
        }
        if self.username.is_empty() {
            // localhost bypass / no auth
            self.logged_in = true;
            return Ok(());
        }

        let url = self.url("api/v2/auth/login")?;
        let resp = self
            .client
            .post(url)
            .form(&[
                ("username", self.username.as_str()),
                ("password", self.password.as_str()),
            ])
            .send()
            .await
            .context("login request")?;

        let status = resp.status();
        let sid = resp
            .headers()
            .get(SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::to_owned);
        let body = read_text_limited(resp, SMALL_RESPONSE_LIMIT)
            .await
            .context("read login response")?;
        if !status.is_success() {
            bail!("login failed: HTTP {status}: {body}");
        }
        if body.trim() != "Ok." && !body.is_empty() && body.trim() != "Ok" {
            // older/newer variants; some return Ok. only
            if !body.to_ascii_lowercase().contains("ok") {
                bail!("login rejected: {body}");
            }
        }
        self.sid_cookie = sid;
        self.logged_in = true;
        info!("logged in with username/password");
        Ok(())
    }

    async fn send(&mut self, req: reqwest::RequestBuilder) -> Result<Response> {
        self.ensure_session().await?;
        let retry = req.try_clone();
        let resp = self.apply_auth(req).send().await.context("http request")?;
        if resp.status().as_u16() == 403 || resp.status().as_u16() == 401 {
            if !self.using_api_key {
                self.logged_in = false;
                self.sid_cookie = None;
                self.ensure_session().await?;
                if let Some(retry) = retry {
                    let retried = self
                        .apply_auth(retry)
                        .send()
                        .await
                        .context("retry http request")?;
                    if retried.status().is_success() {
                        return Ok(retried);
                    }
                }
            }
            bail!(
                "unauthorized (HTTP {}): check api_key / credentials / localhost bypass",
                resp.status()
            );
        }
        Ok(resp)
    }

    pub async fn version(&mut self) -> Result<String> {
        let url = self.url("api/v2/app/version")?;
        let resp = self.send(self.client.get(url)).await?;
        let status = resp.status();
        let body = read_text_limited(resp, SMALL_RESPONSE_LIMIT)
            .await
            .context("read version body")?;
        if !status.is_success() {
            bail!("app/version failed: HTTP {status}: {body}");
        }
        Ok(body.trim().to_string())
    }

    pub async fn list_torrents(&mut self) -> Result<Vec<Torrent>> {
        let url = self.url("api/v2/torrents/info")?;
        let resp = self.send(self.client.get(url)).await?;
        let status = resp.status();
        let limit = if status.is_success() {
            TORRENT_RESPONSE_LIMIT
        } else {
            SMALL_RESPONSE_LIMIT
        };
        let body = read_body_limited(resp, limit)
            .await
            .context("read torrents body")?;
        if !status.is_success() {
            bail!(
                "torrents/info failed: HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let list: Vec<Torrent> =
            serde_json::from_slice(&body).context("parse torrents/info json")?;
        debug!(count = list.len(), "fetched torrents");
        Ok(list)
    }

    pub async fn sync_maindata(&mut self, rid: u64) -> Result<SyncDelta> {
        let url = self.url("api/v2/sync/maindata")?;
        let resp = self
            .send(self.client.get(url).query(&[("rid", rid)]))
            .await?;
        let status = resp.status();
        let limit = if status.is_success() {
            TORRENT_RESPONSE_LIMIT
        } else {
            SMALL_RESPONSE_LIMIT
        };
        let body = read_body_limited(resp, limit)
            .await
            .context("read sync/maindata body")?;
        if !status.is_success() {
            bail!(
                "sync/maindata failed: HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        serde_json::from_slice(&body).context("parse sync/maindata json")
    }

    pub async fn torrent_by_hash(&mut self, hash: &str) -> Result<Option<Torrent>> {
        validate_full_hash(hash)?;
        let url = self.url("api/v2/torrents/info")?;
        let resp = self
            .send(self.client.get(url).query(&[("hashes", hash)]))
            .await?;
        let status = resp.status();
        let limit = if status.is_success() {
            TORRENT_RESPONSE_LIMIT
        } else {
            SMALL_RESPONSE_LIMIT
        };
        let body = read_body_limited(resp, limit)
            .await
            .context("read torrents body")?;
        if !status.is_success() {
            bail!(
                "torrents/info by hash failed: HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let list: Vec<Torrent> =
            serde_json::from_slice(&body).context("parse torrents/info json")?;
        select_exact_torrent(list, hash)
    }

    pub async fn add_tags(&mut self, hash: &str, tags: &[String]) -> Result<()> {
        validate_full_hash(hash)?;
        if tags.is_empty() {
            return Ok(());
        }
        if tags.iter().any(|tag| tag.contains(',')) {
            bail!("qBittorrent tags cannot contain commas");
        }
        let url = self.url("api/v2/torrents/addTags")?;
        let joined = tags.join(",");
        let resp = self
            .send(
                self.client
                    .post(url)
                    .form(&[("hashes", hash), ("tags", joined.as_str())]),
            )
            .await?;
        let status = resp.status();
        let body = read_text_limited(resp, SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!("torrents/addTags failed: HTTP {status}: {body}");
        }
        info!(%hash, tags = %joined, "added managed torrent tags");
        Ok(())
    }

    pub async fn remove_tags(&mut self, hash: &str, tags: &[String]) -> Result<()> {
        validate_full_hash(hash)?;
        if tags.is_empty() {
            return Ok(());
        }
        let joined = tags.join(",");
        self.post_form_ok(
            "api/v2/torrents/removeTags",
            &[("hashes", hash), ("tags", joined.as_str())],
        )
        .await
    }

    pub async fn start_torrent(&mut self, hash: &str) -> Result<()> {
        self.torrent_action_compat(hash, "start", "resume").await
    }

    pub async fn stop_torrent(&mut self, hash: &str) -> Result<()> {
        self.torrent_action_compat(hash, "stop", "pause").await
    }

    pub async fn recheck_torrent(&mut self, hash: &str) -> Result<()> {
        validate_full_hash(hash)?;
        self.post_form_ok("api/v2/torrents/recheck", &[("hashes", hash)])
            .await
    }

    pub async fn reannounce_torrent(&mut self, hash: &str) -> Result<()> {
        validate_full_hash(hash)?;
        self.post_form_ok("api/v2/torrents/reannounce", &[("hashes", hash)])
            .await
    }

    pub async fn add_magnet(&mut self, magnet: &str, tags: &[String], paused: bool) -> Result<()> {
        if !magnet.starts_with("magnet:?xt=") || magnet.len() > 16 * 1024 {
            bail!("invalid or oversized magnet URI");
        }
        let joined = tags.join(",");
        let paused = if paused { "true" } else { "false" };
        self.post_form_ok(
            "api/v2/torrents/add",
            &[
                ("urls", magnet),
                ("tags", joined.as_str()),
                ("paused", paused),
            ],
        )
        .await
    }

    pub async fn add_magnets(
        &mut self,
        magnets: &[String],
        tags: &[String],
        paused: bool,
    ) -> Result<()> {
        if magnets.is_empty() || magnets.len() > 200 {
            bail!("magnet batch must contain between 1 and 200 entries");
        }
        for magnet in magnets {
            if !magnet.starts_with("magnet:?xt=") || magnet.len() > 16 * 1024 {
                bail!("invalid or oversized magnet URI in batch");
            }
        }
        let urls = magnets.join("\n");
        let joined = tags.join(",");
        let paused = if paused { "true" } else { "false" };
        self.post_form_ok(
            "api/v2/torrents/add",
            &[
                ("urls", urls.as_str()),
                ("tags", joined.as_str()),
                ("paused", paused),
            ],
        )
        .await
    }

    pub async fn add_torrent_file(
        &mut self,
        torrent: Vec<u8>,
        tags: &[String],
        paused: bool,
    ) -> Result<()> {
        if torrent.is_empty() || torrent.len() > 10 * 1024 * 1024 {
            bail!("invalid or oversized torrent file");
        }
        let part = reqwest::multipart::Part::bytes(torrent)
            .file_name("upload.torrent")
            .mime_str("application/x-bittorrent")?;
        let form = reqwest::multipart::Form::new()
            .part("torrents", part)
            .text("tags", tags.join(","))
            .text("paused", if paused { "true" } else { "false" });
        let url = self.url("api/v2/torrents/add")?;
        let response = self.send(self.client.post(url).multipart(form)).await?;
        let status = response.status();
        let body = read_text_limited(response, SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!("torrents/add file failed: HTTP {status}: {body}");
        }
        Ok(())
    }

    async fn torrent_action_compat(
        &mut self,
        hash: &str,
        primary: &str,
        legacy: &str,
    ) -> Result<()> {
        validate_full_hash(hash)?;
        let path = format!("api/v2/torrents/{primary}");
        match self.post_form_status(&path, &[("hashes", hash)]).await? {
            (status, _) if status.is_success() => Ok(()),
            (status, _) if status.as_u16() == 404 => {
                let legacy = format!("api/v2/torrents/{legacy}");
                self.post_form_ok(&legacy, &[("hashes", hash)]).await
            }
            (status, body) => bail!("torrents/{primary} failed: HTTP {status}: {body}"),
        }
    }

    async fn post_form_ok(&mut self, path: &str, form: &[(&str, &str)]) -> Result<()> {
        let (status, body) = self.post_form_status(path, form).await?;
        if !status.is_success() {
            bail!("{path} failed: HTTP {status}: {body}");
        }
        Ok(())
    }

    async fn post_form_status(
        &mut self,
        path: &str,
        form: &[(&str, &str)],
    ) -> Result<(reqwest::StatusCode, String)> {
        let url = self.url(path)?;
        let resp = self.send(self.client.post(url).form(form)).await?;
        let status = resp.status();
        let body = read_text_limited(resp, SMALL_RESPONSE_LIMIT).await?;
        Ok((status, body))
    }

    pub async fn set_force_start(&mut self, hash: &str, value: bool) -> Result<()> {
        validate_full_hash(hash)?;
        let url = self.url("api/v2/torrents/setForceStart")?;
        let value = if value { "true" } else { "false" };
        let resp = self
            .send(
                self.client
                    .post(url)
                    .form(&[("hashes", hash), ("value", value)]),
            )
            .await?;
        let status = resp.status();
        let body = read_text_limited(resp, SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!("torrents/setForceStart failed: HTTP {status}: {body}");
        }
        Ok(())
    }

    /// qB value 0 means stop when a share limit is reached. Remove modes are unsafe because they
    /// can delete the torrent or payload before qb-manager archives it.
    pub async fn share_limit_action_is_stop(&mut self) -> Result<bool> {
        let url = self.url("api/v2/app/preferences")?;
        let resp = self.send(self.client.get(url)).await?;
        let status = resp.status();
        let body = read_body_limited(resp, SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!(
                "app/preferences failed: HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let preferences: serde_json::Value =
            serde_json::from_slice(&body).context("parse app/preferences json")?;
        Ok(preferences.get("max_ratio_act").and_then(|v| v.as_i64()) == Some(0))
    }

    pub async fn delete_torrent(
        &mut self,
        hash: &str,
        delete_files: bool,
        dry_run: bool,
    ) -> Result<()> {
        validate_full_hash(hash)?;
        if dry_run {
            info!(
                %hash,
                delete_files,
                "dry_run: would delete torrent"
            );
            return Ok(());
        }
        let url = self.url("api/v2/torrents/delete")?;
        let delete_files_s = if delete_files { "true" } else { "false" };
        let resp = self
            .send(
                self.client
                    .post(url)
                    .form(&[("hashes", hash), ("deleteFiles", delete_files_s)]),
            )
            .await?;
        let status = resp.status();
        let body = read_text_limited(resp, SMALL_RESPONSE_LIMIT)
            .await
            .context("read torrents/delete response")?;
        if !status.is_success() {
            bail!("torrents/delete failed: HTTP {status}: {body}");
        }
        info!(%hash, delete_files, "removed torrent from qBittorrent");
        Ok(())
    }

    /// List files in a torrent (requires metadata).
    pub async fn list_files(&mut self, hash: &str) -> Result<Vec<TorrentFile>> {
        validate_full_hash(hash)?;
        let url = self.url("api/v2/torrents/files")?;
        let resp = self
            .send(self.client.get(url).query(&[("hash", hash)]))
            .await?;
        let status = resp.status();
        let limit = if status.is_success() {
            TORRENT_RESPONSE_LIMIT
        } else {
            SMALL_RESPONSE_LIMIT
        };
        let body = read_body_limited(resp, limit)
            .await
            .context("read torrents/files body")?;
        if !status.is_success() {
            bail!(
                "torrents/files failed: HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        // empty body when no metadata yet
        if body.iter().all(u8::is_ascii_whitespace)
            || body
                .iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .eq(*b"[]")
        {
            return Ok(Vec::new());
        }
        let list: Vec<TorrentFile> =
            serde_json::from_slice(&body).context("parse torrents/files json")?;
        Ok(list)
    }

    /// Set file download priority. priority 0 = do not download.
    /// `ids` are file indexes (as returned by torrents/files; qB uses index field or array order).
    pub async fn set_file_priority(
        &mut self,
        hash: &str,
        ids: &[usize],
        priority: u8,
        dry_run: bool,
    ) -> Result<()> {
        validate_full_hash(hash)?;
        if ids.is_empty() {
            return Ok(());
        }
        let id_list = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("|");
        if dry_run {
            info!(
                %hash,
                ids = %id_list,
                priority,
                "dry_run: would set file priority"
            );
            return Ok(());
        }
        let url = self.url("api/v2/torrents/filePrio")?;
        let prio = priority.to_string();
        let resp = self
            .send(self.client.post(url).form(&[
                ("hash", hash),
                ("id", id_list.as_str()),
                ("priority", prio.as_str()),
            ]))
            .await?;
        let status = resp.status();
        let body = read_text_limited(resp, SMALL_RESPONSE_LIMIT)
            .await
            .context("read torrents/filePrio response")?;
        if !status.is_success() {
            bail!("torrents/filePrio failed: HTTP {status}: {body}");
        }
        debug!(%hash, ids = %id_list, priority, "set file priority");
        Ok(())
    }
}

fn validate_full_hash(hash: &str) -> Result<()> {
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("qBittorrent operation requires a full 40- or 64-character hexadecimal hash");
    }
    Ok(())
}

fn select_exact_torrent(list: Vec<Torrent>, requested_hash: &str) -> Result<Option<Torrent>> {
    let mut exact = list
        .into_iter()
        .filter(|torrent| torrent.hash.eq_ignore_ascii_case(requested_hash));
    let first = exact.next();
    if exact.next().is_some() {
        bail!("qBittorrent returned duplicate entries for one exact torrent hash");
    }
    Ok(first)
}

/// File entry from GET /api/v2/torrents/files
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TorrentFile {
    /// File index (qB 4.1+ may include this; fallback to array index in callers).
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub name: String,
    /// Size in bytes
    #[serde(default)]
    pub size: i64,
    /// 0 = do not download, 1 = normal, etc.
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub progress: f64,
}

/// qB 5.x: stoppedUP; qB 4.x alias: pausedUP.
/// Seeding policy (ratio / days) is owned by qBittorrent; we only archive after it stops seeding.
pub fn is_archive_state(state: &str) -> bool {
    matches!(state, "stoppedUP" | "pausedUP")
}

/// qB's payload-level completion signal. This deliberately says nothing about archive readiness:
/// a completed torrent may still be uploading and must remain attached until `is_archive_state`.
pub fn is_download_complete(torrent: &Torrent) -> bool {
    torrent.progress >= 1.0 && torrent.amount_left <= 0
}

pub fn is_eligible(
    t: &Torrent,
    download_dir: &std::path::Path,
    host_content_path: &std::path::Path,
) -> bool {
    if t.force_start {
        return false;
    }
    if !is_download_complete(t) {
        return false;
    }
    if !is_archive_state(&t.state) {
        return false;
    }
    if is_blocked_state(&t.state) {
        return false;
    }
    if t.content_path.is_empty() {
        warn!(hash = %t.hash, name = %t.name, "skip: empty content_path");
        return false;
    }
    if !is_under_dir(host_content_path, download_dir) {
        warn!(
            hash = %t.hash,
            content_path = %t.content_path,
            host_path = %host_content_path.display(),
            download_dir = %download_dir.display(),
            "skip: mapped content_path not under download_dir"
        );
        return false;
    }
    true
}

fn is_blocked_state(state: &str) -> bool {
    matches!(
        state,
        "checkingUP"
            | "checkingDL"
            | "checkingResumeData"
            | "moving"
            | "error"
            | "missingFiles"
            | "metaDL"
            | "forcedMetaDL"
            | "allocating"
    )
}

pub fn is_under_dir(path: &std::path::Path, root: &std::path::Path) -> bool {
    let path = normalize_for_compare(path);
    let root = normalize_for_compare(root);
    path.starts_with(&root)
}

fn normalize_for_compare(path: &std::path::Path) -> std::path::PathBuf {
    // Best-effort: absolute-ish string compare without requiring path to exist yet.
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.trim_end_matches('/').to_string();
    std::path::PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_qbittorrent_four_and_five_archive_states() {
        assert!(is_archive_state("pausedUP"));
        assert!(is_archive_state("stoppedUP"));
        assert!(!is_archive_state("uploading"));
    }

    #[test]
    fn completed_seeding_states_are_not_archive_eligible() {
        let mut torrent: Torrent = serde_json::from_value(serde_json::json!({
            "hash": "a".repeat(40),
            "name": "release",
            "progress": 1.0,
            "amount_left": 0,
            "ratio": 2.0,
            "state": "uploading",
            "content_path": "/srv/downloads/release"
        }))
        .unwrap();
        let root = std::path::Path::new("/srv/downloads");
        let content = std::path::Path::new("/srv/downloads/release");

        assert!(is_download_complete(&torrent));
        for state in [
            "uploading",
            "stalledUP",
            "forcedUP",
            "queuedUP",
            "checkingUP",
        ] {
            torrent.state = state.to_string();
            assert!(
                !is_eligible(&torrent, root, content),
                "{state} must remain attached"
            );
        }
        for state in ["stoppedUP", "pausedUP"] {
            torrent.state = state.to_string();
            assert!(is_eligible(&torrent, root, content));
        }

        torrent.state = "stoppedUP".to_string();
        torrent.amount_left = 1;
        assert!(!is_download_complete(&torrent));
        assert!(!is_eligible(&torrent, root, content));
    }

    #[test]
    fn force_started_stopped_torrent_is_not_archive_eligible() {
        let torrent: Torrent = serde_json::from_value(serde_json::json!({
            "hash": "a".repeat(40),
            "name": "release",
            "progress": 1.0,
            "amount_left": 0,
            "ratio": 1.0,
            "state": "stoppedUP",
            "content_path": "/srv/downloads/release",
            "force_start": true
        }))
        .unwrap();
        assert!(!is_eligible(
            &torrent,
            std::path::Path::new("/srv/downloads"),
            std::path::Path::new("/srv/downloads/release")
        ));
    }

    #[test]
    fn deserializes_sparse_qb_four_torrent_payload() {
        let torrent: Torrent = serde_json::from_value(serde_json::json!({
            "hash": "abc",
            "name": "release",
            "progress": 1.0,
            "ratio": 2.0,
            "state": "pausedUP"
        }))
        .unwrap();
        assert_eq!(torrent.state, "pausedUP");
        assert!(torrent.content_path.is_empty());
        assert!(!torrent.has_metadata);
    }

    #[test]
    fn path_prefix_comparison_is_component_aware() {
        assert!(is_under_dir(
            std::path::Path::new("/srv/downloads/movie"),
            std::path::Path::new("/srv/downloads")
        ));
        assert!(!is_under_dir(
            std::path::Path::new("/srv/downloads-escape/movie"),
            std::path::Path::new("/srv/downloads")
        ));
    }

    #[test]
    fn exact_hash_lookup_rejects_unrelated_or_duplicate_api_rows() {
        let requested = "a".repeat(40);
        let mut unrelated: Torrent = serde_json::from_value(serde_json::json!({
            "hash": "b".repeat(40),
            "name": "unrelated",
            "progress": 1.0,
            "ratio": 0.0,
            "state": "stoppedUP"
        }))
        .unwrap();
        assert!(select_exact_torrent(vec![unrelated.clone()], &requested)
            .unwrap()
            .is_none());

        unrelated.hash = requested.clone();
        assert!(select_exact_torrent(vec![unrelated.clone()], &requested)
            .unwrap()
            .is_some());
        assert!(select_exact_torrent(vec![unrelated.clone(), unrelated], &requested).is_err());
        assert!(validate_full_hash("short").is_err());
    }
}
