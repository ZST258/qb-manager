use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore};

use crate::config::Config;
use crate::library::CatalogStore;
use crate::qb::{is_archive_state, QbClient, Torrent};
use crate::search::{search_cached_libraries, search_library, search_qb, SearchHit};
use crate::snapshot::TorrentSnapshot;
use crate::state::StateStore;

pub const CONTROL_PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_CONTROL_SOCKET: &str = "/run/qb-manager/control.sock";
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SNAPSHOT_AGE_SECS: i64 = 5;
const MAX_CONCURRENT_REQUESTS: usize = 128;
const MAX_CONCURRENT_BULK_RESPONSES: usize = 8;
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(10);
static GLOBAL_READ_MODEL: OnceLock<QbReadModel> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbStatusSnapshot {
    pub version: Option<String>,
    pub connected: bool,
    pub detail: Option<String>,
    pub updated_at: i64,
    pub total: usize,
    pub managed: usize,
    pub downloading: usize,
    pub seeding: usize,
    pub archive_ready: usize,
    pub errors: usize,
    pub completed: usize,
    pub force_started: usize,
    pub download_speed_bytes_sec: u64,
    pub upload_speed_bytes_sec: u64,
    #[serde(default)]
    pub broker_queue_depth: usize,
    #[serde(default)]
    pub broker_inflight: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlSearchHit {
    pub source: String,
    pub code: Option<String>,
    pub name: String,
    pub path: Option<String>,
    pub hash: Option<String>,
    pub library_id: Option<String>,
    pub library_kind: Option<String>,
    pub stale: bool,
}

impl From<SearchHit> for ControlSearchHit {
    fn from(hit: SearchHit) -> Self {
        Self {
            source: hit.source.to_string(),
            code: hit.code,
            name: hit.name,
            path: hit.path,
            hash: hit.hash,
            library_id: hit.library_id,
            library_kind: hit.library_kind,
            stale: hit.stale,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ControlRequest {
    Ping,
    Status,
    Torrents,
    ShareLimitActionIsStop,
    Find { query: String, source: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlResponse {
    pub protocol_version: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<QbStatusSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hits: Option<Vec<ControlSearchHit>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrents: Option<Arc<Vec<Torrent>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_limit_action_is_stop: Option<bool>,
}

impl ControlResponse {
    fn ok() -> Self {
        Self {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            ok: true,
            error: None,
            status: None,
            hits: None,
            torrents: None,
            share_limit_action_is_stop: None,
        }
    }

    fn error(error: impl Into<String>) -> Self {
        Self {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            ok: false,
            error: Some(error.into()),
            status: None,
            hits: None,
            torrents: None,
            share_limit_action_is_stop: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct QbReadSnapshot {
    version: Option<String>,
    torrents: Arc<Vec<Torrent>>,
    updated_at: i64,
    last_error: Option<String>,
    generation: u64,
}

#[derive(Debug, Clone)]
pub struct QbReadModel {
    inner: Arc<RwLock<QbReadSnapshot>>,
    published: Arc<Notify>,
}

impl Default for QbReadModel {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(QbReadSnapshot::default())),
            published: Arc::new(Notify::new()),
        }
    }
}

impl QbReadModel {
    fn publish_success(&self, version: Option<String>, torrents: Vec<Torrent>) {
        if let Ok(mut snapshot) = self.inner.write() {
            snapshot.version = version.or_else(|| snapshot.version.clone());
            snapshot.torrents = Arc::new(torrents);
            snapshot.updated_at = now_unix();
            snapshot.last_error = None;
            snapshot.generation = snapshot.generation.saturating_add(1);
        }
        self.published.notify_waiters();
    }

    fn publish_error(&self, error: String) {
        if let Ok(mut snapshot) = self.inner.write() {
            snapshot.last_error = Some(error);
        }
    }

    fn snapshot(&self) -> QbReadSnapshot {
        self.inner
            .read()
            .map(|snapshot| snapshot.clone())
            .unwrap_or_default()
    }

    pub fn torrents(&self) -> Result<Vec<Torrent>> {
        Ok((*fresh_snapshot(self)?.torrents).clone())
    }

    pub async fn next_torrents(&self) -> Result<Vec<Torrent>> {
        let previous = self.snapshot().generation;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let notified = self.published.notified();
            let snapshot = self.snapshot();
            if snapshot.generation > previous {
                return Ok((*fresh_snapshot(self)?.torrents).clone());
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .context("timed out waiting for the daemon qB snapshot generation")?;
        }
    }

    pub async fn wait_until_ready(&self) -> Result<Vec<Torrent>> {
        if let Ok(torrents) = self.torrents() {
            return Ok(torrents);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let notified = self.published.notified();
            if let Ok(torrents) = self.torrents() {
                return Ok(torrents);
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .context("timed out waiting for the initial daemon qB snapshot")?;
        }
    }
}

pub fn install_global_read_model(model: QbReadModel) -> Result<()> {
    GLOBAL_READ_MODEL
        .set(model)
        .map_err(|_| anyhow::anyhow!("global qB read model is already installed"))
}

pub fn current_torrents() -> Result<Vec<Torrent>> {
    let model = GLOBAL_READ_MODEL
        .get()
        .context("daemon qB read model is not initialized")?;
    let snapshot = model.snapshot();
    let age = now_unix().saturating_sub(snapshot.updated_at);
    if snapshot.updated_at == 0 || age > MAX_SNAPSHOT_AGE_SECS {
        bail!(
            "daemon qB snapshot is stale (age={}s): {}",
            age,
            snapshot.last_error.as_deref().unwrap_or("not initialized")
        );
    }
    Ok((*snapshot.torrents).clone())
}

pub fn current_torrent(hash: &str) -> Result<Option<Torrent>> {
    let model = GLOBAL_READ_MODEL
        .get()
        .context("daemon qB read model is not initialized")?;
    let snapshot = fresh_snapshot(model)?;
    Ok(snapshot
        .torrents
        .iter()
        .find(|torrent| torrent.hash.eq_ignore_ascii_case(hash))
        .cloned())
}

pub async fn next_current_torrent(hash: &str) -> Result<Option<Torrent>> {
    let model = GLOBAL_READ_MODEL
        .get()
        .context("daemon qB read model is not initialized")?;
    let torrents = model.next_torrents().await?;
    Ok(torrents
        .into_iter()
        .find(|torrent| torrent.hash.eq_ignore_ascii_case(hash)))
}

/// Read through the daemon snapshot when it exists. The direct fallback is reserved for the
/// explicitly single-process `run --once` recovery path and unit tests, where no broker exists.
pub async fn submodule_torrent(
    offline_client: &mut QbClient,
    hash: &str,
) -> Result<Option<Torrent>> {
    if global_read_model_is_installed() {
        current_torrent(hash)
    } else {
        offline_client.torrent_by_hash(hash).await
    }
}

/// Wait passively for the broker's next fixed-rate generation after a mutation, then validate
/// from that snapshot. This never wakes the broker or creates an extra qB request.
pub async fn next_submodule_torrent(
    offline_client: &mut QbClient,
    hash: &str,
) -> Result<Option<Torrent>> {
    if global_read_model_is_installed() {
        next_current_torrent(hash).await
    } else {
        offline_client.torrent_by_hash(hash).await
    }
}

pub fn global_read_model_is_installed() -> bool {
    GLOBAL_READ_MODEL.get().is_some()
}

pub async fn run_snapshot_broker(
    config: Arc<RwLock<Config>>,
    model: QbReadModel,
    running: Arc<AtomicBool>,
) {
    let mut client: Option<QbClient> = None;
    let mut snapshot = TorrentSnapshot::default();
    let mut version: Option<String> = None;
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while running.load(Ordering::SeqCst) {
        ticker.tick().await;
        let cfg = config
            .read()
            .map(|cfg| cfg.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        if client.is_none() {
            match QbClient::new(&cfg) {
                Ok(created) => client = Some(created),
                Err(error) => {
                    model.publish_error(format!("create qB client: {error:#}"));
                    continue;
                }
            }
        }
        let current = client.as_mut().expect("qB client initialized");
        if version.is_none() {
            match current.version().await {
                Ok(value) => version = Some(value),
                Err(error) => {
                    model.publish_error(format!("query qB version: {error:#}"));
                    client = None;
                    continue;
                }
            }
        }
        let refreshed = if snapshot.is_authoritative() {
            snapshot.refresh_incremental(current).await
        } else {
            match TorrentSnapshot::initialize_incremental(current).await {
                Ok(initial) => {
                    snapshot = initial;
                    Ok(())
                }
                Err(error) => Err(error),
            }
        };
        match refreshed {
            Ok(()) => model.publish_success(version.clone(), snapshot.to_vec()),
            Err(error) => {
                model.publish_error(format!("refresh qB snapshot: {error:#}"));
                client = None;
                version = None;
            }
        }
    }
}

pub async fn serve(
    socket_path: PathBuf,
    config: Arc<RwLock<Config>>,
    model: QbReadModel,
    running: Arc<AtomicBool>,
) -> Result<()> {
    prepare_socket_path(&socket_path)?;
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("bind control socket {}", socket_path.display()))?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod control socket {}", socket_path.display()))?;
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let bulk_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_BULK_RESPONSES));

    while running.load(Ordering::SeqCst) {
        let accepted = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await;
        let (stream, _) = match accepted {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => return Err(error).context("accept control connection"),
            Err(_) => continue,
        };
        let permit = match permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                // Drop immediately. Spawning a writer here would turn an overload into an
                // unbounded task queue controlled by local clients.
                drop(stream);
                continue;
            }
        };
        let cfg = config.clone();
        let read_model = model.clone();
        let bulk_permits = bulk_permits.clone();
        tokio::spawn(async move {
            let _permit = permit;
            match tokio::time::timeout(
                CONTROL_IO_TIMEOUT,
                handle_connection(stream, cfg, read_model, bulk_permits),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(error = %format!("{error:#}"), "control request failed");
                }
                Err(_) => tracing::warn!("control request timed out"),
            }
        });
    }
    drop(listener);
    let _ = fs::remove_file(&socket_path);
    Ok(())
}

async fn handle_connection(
    mut stream: UnixStream,
    config: Arc<RwLock<Config>>,
    model: QbReadModel,
    bulk_permits: Arc<Semaphore>,
) -> Result<()> {
    let request: ControlRequest = read_frame(&mut stream, MAX_REQUEST_BYTES).await?;
    let _bulk_permit = if matches!(
        &request,
        ControlRequest::Torrents | ControlRequest::Find { .. }
    ) {
        Some(
            bulk_permits
                .acquire_owned()
                .await
                .context("control bulk-response gateway is closed")?,
        )
    } else {
        None
    };
    let cfg = config
        .read()
        .map(|cfg| cfg.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
    let response = match request {
        ControlRequest::Ping => ControlResponse::ok(),
        ControlRequest::Status => {
            let mut response = ControlResponse::ok();
            response.status = Some(status_snapshot(&cfg, &model.snapshot()));
            response
        }
        ControlRequest::Torrents => match fresh_snapshot(&model) {
            Ok(snapshot) => {
                let mut response = ControlResponse::ok();
                response.torrents = Some(snapshot.torrents);
                response
            }
            Err(error) => ControlResponse::error(format!("{error:#}")),
        },
        ControlRequest::ShareLimitActionIsStop => {
            let result = match QbClient::new(&cfg) {
                Ok(mut client) => client.share_limit_action_is_stop().await,
                Err(error) => Err(error),
            };
            match result {
                Ok(value) => {
                    let mut response = ControlResponse::ok();
                    response.share_limit_action_is_stop = Some(value);
                    response
                }
                Err(error) => ControlResponse::error(format!("{error:#}")),
            }
        }
        ControlRequest::Find { query, source } => {
            // Catalog and SQLite reads are synchronous. Keep concurrent CLI searches off the
            // async reactor so status, Telegram ingress, and the snapshot ticker remain prompt.
            let result =
                tokio::task::spawn_blocking(move || find_hits(&cfg, &model, &query, &source))
                    .await
                    .context("control find worker panicked")?;
            match result {
                Ok(hits) => {
                    let mut response = ControlResponse::ok();
                    response.hits = Some(hits);
                    response
                }
                Err(error) => ControlResponse::error(format!("{error:#}")),
            }
        }
    };
    write_response(&mut stream, &response).await
}

fn find_hits(
    cfg: &Config,
    model: &QbReadModel,
    query: &str,
    source: &str,
) -> Result<Vec<ControlSearchHit>> {
    if query.trim().is_empty() || query.chars().count() > 128 {
        bail!("find query must contain 1 to 128 characters");
    }
    if !matches!(source, "all" | "library" | "qb") {
        bail!("find source must be all, library, or qb");
    }
    let mut hits = Vec::new();
    if source != "qb" {
        if cfg.uses_library_catalog() {
            if !cfg.runtime.state_db.is_file() {
                bail!("library index is not initialized; run `qb lib refresh`");
            }
            let catalog = CatalogStore::new(&cfg.libraries.catalog_file)
                .load_read_only(&cfg.paths.download_dir)?;
            let state = StateStore::open_read_only(&cfg.runtime.state_db)?;
            hits.extend(search_cached_libraries(cfg, &catalog, &state, query)?);
        } else {
            hits.extend(search_library(cfg, query)?);
        }
    }
    if source != "library" {
        let snapshot = model.snapshot();
        let age = now_unix().saturating_sub(snapshot.updated_at);
        if snapshot.updated_at == 0 || age > MAX_SNAPSHOT_AGE_SECS {
            bail!(
                "daemon qB snapshot is stale (age={}s): {}",
                age,
                snapshot.last_error.as_deref().unwrap_or("not initialized")
            );
        }
        hits.extend(search_qb(cfg, &snapshot.torrents, query));
    }
    Ok(hits.into_iter().map(ControlSearchHit::from).collect())
}

fn status_snapshot(cfg: &Config, snapshot: &QbReadSnapshot) -> QbStatusSnapshot {
    let age = now_unix().saturating_sub(snapshot.updated_at);
    let connected = snapshot.updated_at > 0 && age <= MAX_SNAPSHOT_AGE_SECS;
    let torrents = &snapshot.torrents;
    let managed = torrents
        .iter()
        .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        .count();
    let mut downloading = 0;
    let mut seeding = 0;
    let mut archive_ready = 0;
    for torrent in torrents.iter() {
        if torrent.progress < 1.0 || torrent.amount_left > 0 {
            downloading += 1;
        } else if is_archive_state(&torrent.state) {
            archive_ready += 1;
        } else {
            seeding += 1;
        }
    }
    let (broker_queue_depth, broker_inflight) = crate::qb::request_broker_load();
    QbStatusSnapshot {
        version: snapshot.version.clone(),
        connected,
        detail: (!connected).then(|| {
            snapshot
                .last_error
                .clone()
                .unwrap_or_else(|| format!("qB snapshot is stale ({age}s)"))
        }),
        updated_at: snapshot.updated_at,
        total: torrents.len(),
        managed,
        downloading,
        seeding,
        archive_ready,
        errors: torrents
            .iter()
            .filter(|torrent| torrent.state.contains("error") || torrent.state.contains("missing"))
            .count(),
        completed: torrents
            .iter()
            .filter(|torrent| torrent.progress >= 1.0 && torrent.amount_left <= 0)
            .count(),
        force_started: torrents
            .iter()
            .filter(|torrent| torrent.force_start)
            .count(),
        download_speed_bytes_sec: torrents
            .iter()
            .map(|torrent| torrent.dlspeed.max(0) as u64)
            .sum(),
        upload_speed_bytes_sec: torrents
            .iter()
            .map(|torrent| torrent.upspeed.max(0) as u64)
            .sum(),
        broker_queue_depth,
        broker_inflight,
    }
}

fn fresh_snapshot(model: &QbReadModel) -> Result<QbReadSnapshot> {
    let snapshot = model.snapshot();
    let age = now_unix().saturating_sub(snapshot.updated_at);
    if snapshot.updated_at == 0 || age > MAX_SNAPSHOT_AGE_SECS {
        bail!(
            "daemon qB snapshot is stale (age={}s): {}",
            age,
            snapshot.last_error.as_deref().unwrap_or("not initialized")
        );
    }
    Ok(snapshot)
}

pub async fn request(socket_path: &Path, request: &ControlRequest) -> Result<ControlResponse> {
    let mut stream =
        tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(socket_path))
            .await
            .context("control socket connection timed out")?
            .with_context(|| format!("connect control socket {}", socket_path.display()))?;
    let response: ControlResponse = tokio::time::timeout(CONTROL_IO_TIMEOUT, async {
        write_frame(&mut stream, request, MAX_REQUEST_BYTES).await?;
        read_frame(&mut stream, MAX_RESPONSE_BYTES).await
    })
    .await
    .context("control request timed out")??;
    if response.protocol_version != CONTROL_PROTOCOL_VERSION {
        bail!(
            "control protocol mismatch: daemon={} cli={}",
            response.protocol_version,
            CONTROL_PROTOCOL_VERSION
        );
    }
    if !response.ok {
        bail!(
            "{}",
            response
                .error
                .as_deref()
                .unwrap_or("control request failed")
        );
    }
    Ok(response)
}

async fn write_response(stream: &mut UnixStream, response: &ControlResponse) -> Result<()> {
    write_frame(stream, response, MAX_RESPONSE_BYTES).await
}

async fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T, limit: usize) -> Result<()> {
    let body = serde_json::to_vec(value).context("serialize control frame")?;
    if body.len() > limit || body.len() > u32::MAX as usize {
        bail!("control frame exceeds {limit} bytes");
    }
    stream.write_u32(body.len() as u32).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_frame<T: for<'de> Deserialize<'de>>(
    stream: &mut UnixStream,
    limit: usize,
) -> Result<T> {
    let length = stream
        .read_u32()
        .await
        .context("read control frame length")? as usize;
    if length == 0 || length > limit {
        bail!("invalid control frame length {length}");
    }
    let mut body = vec![0; length];
    stream
        .read_exact(&mut body)
        .await
        .context("read control frame body")?;
    serde_json::from_slice(&body).context("decode control frame")
}

fn prepare_socket_path(path: &Path) -> Result<()> {
    let parent = path.parent().context("control socket path has no parent")?;
    if !parent.is_dir() {
        bail!("control socket parent does not exist: {}", parent.display());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            fs::remove_file(path)
                .with_context(|| format!("remove stale control socket {}", path.display()))?;
        }
        Ok(_) => bail!(
            "refusing to replace non-socket control path {}",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    }
    Ok(())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_error_is_versioned_and_bounded() {
        let response = ControlResponse::error("busy");
        assert_eq!(response.protocol_version, CONTROL_PROTOCOL_VERSION);
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("busy"));
    }

    #[test]
    fn socket_setup_refuses_to_replace_a_regular_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("control.sock");
        fs::write(&path, b"operator-owned").unwrap();
        let error = prepare_socket_path(&path).unwrap_err();
        assert!(error.to_string().contains("refusing to replace non-socket"));
        assert_eq!(fs::read(path).unwrap(), b"operator-owned");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_snapshot_clients_do_not_touch_qbittorrent() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        fs::write(
            &config_path,
            "qbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: /srv/downloads\n  dest_dir: /srv/library\nrules: {}\n",
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let model = QbReadModel::default();
        model.publish_success(
            Some("v5.2.3".to_string()),
            vec![Torrent {
                hash: "a".repeat(40),
                name: "MIDA-708".to_string(),
                progress: 1.0,
                state: "stoppedUP".to_string(),
                ..Torrent::default()
            }],
        );
        let socket = root.path().join("control.sock");
        let running = Arc::new(AtomicBool::new(true));
        let task = tokio::spawn(serve(
            socket.clone(),
            Arc::new(RwLock::new(config)),
            model,
            running.clone(),
        ));
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut clients = tokio::task::JoinSet::new();
        for _ in 0..50 {
            let socket = socket.clone();
            clients.spawn(async move {
                request(&socket, &ControlRequest::Torrents)
                    .await
                    .unwrap()
                    .torrents
                    .unwrap()
            });
        }
        while let Some(result) = clients.join_next().await {
            let torrents = result.unwrap();
            assert_eq!(torrents.len(), 1);
            assert_eq!(torrents[0].name, "MIDA-708");
        }

        let mut searches = tokio::task::JoinSet::new();
        for _ in 0..50 {
            let socket = socket.clone();
            searches.spawn(async move {
                request(
                    &socket,
                    &ControlRequest::Find {
                        query: "MIDA-708".to_string(),
                        source: "qb".to_string(),
                    },
                )
                .await
                .unwrap()
                .hits
                .unwrap()
            });
        }
        while let Some(result) = searches.join_next().await {
            let hits = result.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].name, "MIDA-708");
        }
        running.store(false, Ordering::SeqCst);
        task.await.unwrap().unwrap();
    }
}
