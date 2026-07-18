use anyhow::{bail, Context, Result};
use reqwest::header::{HeaderValue, AUTHORIZATION, COOKIE, REFERER, SET_COOKIE};
use reqwest::Url;
use reqwest::{Client, Method, RequestBuilder, Response};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

use crate::config::Config;
const SMALL_RESPONSE_LIMIT: usize = 64 * 1024;
const TORRENT_RESPONSE_LIMIT: usize = 64 * 1024 * 1024;
static QB_REQUEST_GATE: OnceLock<Arc<Semaphore>> = OnceLock::new();
static QB_HTTP_CLIENT: OnceLock<Client> = OnceLock::new();
static QB_REQUEST_BROKER: OnceLock<mpsc::Sender<BrokerEnvelope>> = OnceLock::new();
static QB_REQUEST_BROKER_CAPACITY: OnceLock<Arc<Semaphore>> = OnceLock::new();
static QB_REQUEST_BROKER_INFLIGHT: AtomicBool = AtomicBool::new(false);
static QB_REQUEST_BROKER_QUEUED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
const QB_REQUEST_QUEUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestClass {
    Sync,
    Read,
    Write,
}

#[derive(Debug, Clone, Copy)]
struct BrokerPolicy {
    queue_capacity: usize,
    request_min_interval: std::time::Duration,
    write_min_interval: std::time::Duration,
    retry_cooldown: std::time::Duration,
}

struct BrokerEnvelope {
    request: RequestBuilder,
    context: &'static str,
    reply: oneshot::Sender<std::result::Result<BrokerResponse, String>>,
    class: RequestClass,
    attempt: u8,
    _capacity_permit: OwnedSemaphorePermit,
}

struct CoolingEnvelope {
    ready_at: tokio::time::Instant,
    envelope: BrokerEnvelope,
}

struct BrokerResponse {
    response: Response,
    release: oneshot::Sender<()>,
}

enum ResponseLease {
    Direct { _permit: OwnedSemaphorePermit },
    Broker { _release: oneshot::Sender<()> },
}

/// Keeps the global qB request permit until the bounded response body has been consumed.
/// Releasing the permit when only the response headers arrive would still allow large bodies to
/// overlap and recreate the same pressure that the gateway is intended to prevent.
struct GatedResponse {
    response: Response,
    _lease: ResponseLease,
}

impl Deref for GatedResponse {
    type Target = Response;

    fn deref(&self) -> &Self::Target {
        &self.response
    }
}

impl GatedResponse {
    async fn read_body_limited(self, limit: usize) -> Result<Vec<u8>> {
        let Self { response, _lease } = self;
        let result = crate::http::read_body_limited(response, limit).await;
        drop(_lease);
        result
    }

    async fn read_text_limited(self, limit: usize) -> Result<String> {
        let Self { response, _lease } = self;
        let result = crate::http::read_text_limited(response, limit).await;
        drop(_lease);
        result
    }
}

/// Install the daemon's only qBittorrent transport executor. Snapshot synchronization, special
/// reads, authentication, and mutations all pass through this bounded FIFO. Offline one-shot
/// commands deliberately do not install it and remain protected by the process instance lock.
pub fn install_request_broker(
    running: Arc<AtomicBool>,
    config: &crate::config::QbBrokerConfig,
) -> Result<tokio::task::JoinHandle<()>> {
    let policy = BrokerPolicy {
        queue_capacity: config.queue_capacity,
        request_min_interval: std::time::Duration::from_millis(config.request_min_interval_ms),
        write_min_interval: std::time::Duration::from_millis(config.write_min_interval_ms),
        retry_cooldown: std::time::Duration::from_millis(config.retry_cooldown_ms),
    };
    let (sender, receiver) = mpsc::channel(policy.queue_capacity);
    QB_REQUEST_BROKER_CAPACITY
        .set(Arc::new(Semaphore::new(policy.queue_capacity)))
        .map_err(|_| anyhow::anyhow!("global qB request broker capacity is already installed"))?;
    QB_REQUEST_BROKER
        .set(sender)
        .map_err(|_| anyhow::anyhow!("global qB request broker is already installed"))?;
    Ok(tokio::spawn(run_request_broker(receiver, running, policy)))
}

pub fn request_broker_load() -> (usize, bool) {
    (
        QB_REQUEST_BROKER_QUEUED.load(Ordering::Relaxed),
        QB_REQUEST_BROKER_INFLIGHT.load(Ordering::Relaxed),
    )
}

async fn run_request_broker(
    mut receiver: mpsc::Receiver<BrokerEnvelope>,
    running: Arc<AtomicBool>,
    policy: BrokerPolicy,
) {
    let mut sync_queue = VecDeque::new();
    let mut retry_queue = VecDeque::new();
    let mut normal_queue = VecDeque::new();
    let mut cooling = VecDeque::<CoolingEnvelope>::new();
    let mut last_request = None::<tokio::time::Instant>;
    let mut last_write = None::<tokio::time::Instant>;

    while running.load(Ordering::SeqCst) {
        while sync_queue.len() + retry_queue.len() + normal_queue.len() + cooling.len()
            < policy.queue_capacity
        {
            match receiver.try_recv() {
                Ok(envelope) => enqueue_by_class(envelope, &mut sync_queue, &mut normal_queue),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        let now = tokio::time::Instant::now();
        let mut retained = VecDeque::with_capacity(cooling.len());
        while let Some(item) = cooling.pop_front() {
            if item.ready_at <= now {
                retry_queue.push_back(item.envelope);
            } else {
                retained.push_back(item);
            }
        }
        cooling = retained;
        update_broker_queue_depth(
            &receiver,
            sync_queue.len() + retry_queue.len() + normal_queue.len() + cooling.len(),
        );

        let Some(mut envelope) =
            next_broker_envelope(&mut sync_queue, &mut retry_queue, &mut normal_queue)
        else {
            let wake_at = cooling
                .iter()
                .map(|item| item.ready_at)
                .min()
                .unwrap_or_else(|| tokio::time::Instant::now() + std::time::Duration::from_secs(1));
            tokio::select! {
                value = receiver.recv() => match value {
                    Some(envelope) => enqueue_by_class(envelope, &mut sync_queue, &mut normal_queue),
                    None => break,
                },
                _ = tokio::time::sleep_until(wake_at) => {}
            }
            continue;
        };

        let mut allowed_at = tokio::time::Instant::now();
        if let Some(last) = last_request {
            allowed_at = allowed_at.max(last + policy.request_min_interval);
        }
        if envelope.class == RequestClass::Write {
            if let Some(last) = last_write {
                allowed_at = allowed_at.max(last + policy.write_min_interval);
            }
        }
        if allowed_at > tokio::time::Instant::now() {
            tokio::time::sleep_until(allowed_at).await;
        }
        let dispatched_at = tokio::time::Instant::now();
        last_request = Some(dispatched_at);
        if envelope.class == RequestClass::Write {
            last_write = Some(dispatched_at);
        }
        QB_REQUEST_BROKER_INFLIGHT.store(true, Ordering::Relaxed);
        let retry = envelope.request.try_clone();
        match envelope.request.send().await {
            Ok(response) => {
                let retryable_status = response.status().is_server_error()
                    || response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS;
                if envelope.class != RequestClass::Write && envelope.attempt < 2 && retryable_status
                {
                    if let Some(request) = retry {
                        envelope.request = request;
                        envelope.attempt += 1;
                        cooling.push_back(CoolingEnvelope {
                            ready_at: tokio::time::Instant::now() + policy.retry_cooldown,
                            envelope,
                        });
                        QB_REQUEST_BROKER_INFLIGHT.store(false, Ordering::Relaxed);
                        continue;
                    }
                }
                let (release, released) = oneshot::channel();
                if envelope
                    .reply
                    .send(Ok(BrokerResponse { response, release }))
                    .is_ok()
                {
                    // The response body owns the release sender. Cancellation and every normal
                    // bounded-body path drop it, so no later qB request overlaps this response.
                    let _ = released.await;
                }
            }
            Err(error) => {
                let retryable = envelope.class != RequestClass::Write && envelope.attempt < 2;
                if retryable {
                    if let Some(request) = retry {
                        envelope.request = request;
                        envelope.attempt += 1;
                        cooling.push_back(CoolingEnvelope {
                            ready_at: tokio::time::Instant::now() + policy.retry_cooldown,
                            envelope,
                        });
                    } else {
                        let error = anyhow::Error::new(error).context(envelope.context);
                        let _ = envelope.reply.send(Err(format!("{error:#}")));
                    }
                } else {
                    let error = anyhow::Error::new(error).context(envelope.context);
                    let _ = envelope.reply.send(Err(format!("{error:#}")));
                }
            }
        }
        QB_REQUEST_BROKER_INFLIGHT.store(false, Ordering::Relaxed);
    }
    QB_REQUEST_BROKER_INFLIGHT.store(false, Ordering::Relaxed);
    QB_REQUEST_BROKER_QUEUED.store(0, Ordering::Relaxed);
}

fn enqueue_by_class(
    envelope: BrokerEnvelope,
    sync_queue: &mut VecDeque<BrokerEnvelope>,
    normal_queue: &mut VecDeque<BrokerEnvelope>,
) {
    if envelope.class == RequestClass::Sync {
        sync_queue.push_back(envelope);
    } else {
        normal_queue.push_back(envelope);
    }
}

fn next_broker_envelope(
    sync_queue: &mut VecDeque<BrokerEnvelope>,
    retry_queue: &mut VecDeque<BrokerEnvelope>,
    normal_queue: &mut VecDeque<BrokerEnvelope>,
) -> Option<BrokerEnvelope> {
    sync_queue
        .pop_front()
        .or_else(|| retry_queue.pop_front())
        .or_else(|| normal_queue.pop_front())
}

fn update_broker_queue_depth(receiver: &mpsc::Receiver<BrokerEnvelope>, internal: usize) {
    QB_REQUEST_BROKER_QUEUED.store(internal.saturating_add(receiver.len()), Ordering::Relaxed);
}

fn classify_request(request: &RequestBuilder) -> RequestClass {
    let Some(request) = request.try_clone().and_then(|request| request.build().ok()) else {
        return RequestClass::Write;
    };
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        RequestClass::Write
    } else if request.url().path().ends_with("/api/v2/sync/maindata") {
        RequestClass::Sync
    } else {
        RequestClass::Read
    }
}

async fn execute_request(req: RequestBuilder, context: &'static str) -> Result<Response> {
    let template = req.try_clone();
    let attempts = if request_is_idempotent(&template) {
        3
    } else {
        1
    };
    let mut current = Some(req);
    let mut last_error = None;
    for attempt in 0..attempts {
        let request = if attempt == 0 {
            current.take().expect("initial request is available")
        } else {
            template
                .as_ref()
                .and_then(RequestBuilder::try_clone)
                .context("idempotent qB request cannot be cloned for retry")?
        };
        match request.send().await {
            Ok(response) => return Ok(response),
            Err(error) => {
                let timed_out = error.is_timeout();
                last_error = Some(error);
                if timed_out {
                    break;
                }
                if attempt + 1 < attempts {
                    let delay = if attempt == 0 { 100 } else { 300 };
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
            }
        }
    }
    Err(last_error.expect("at least one transport attempt was made")).context(context)
}

fn request_is_idempotent(template: &Option<RequestBuilder>) -> bool {
    template
        .as_ref()
        .and_then(RequestBuilder::try_clone)
        .and_then(|request| request.build().ok())
        .is_some_and(|request| matches!(*request.method(), Method::GET | Method::HEAD))
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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
    pub torrents: std::collections::HashMap<String, TorrentPatch>,
    #[serde(default)]
    pub torrents_removed: Vec<String>,
}

/// Typed qBittorrent sync patch. Keeping patches typed avoids serializing every unchanged
/// torrent through `serde_json::Value` on each incremental refresh.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TorrentPatch {
    pub hash: Option<String>,
    pub name: Option<String>,
    pub progress: Option<f64>,
    pub ratio: Option<f64>,
    pub state: Option<String>,
    pub content_path: Option<String>,
    pub save_path: Option<String>,
    pub added_on: Option<i64>,
    pub magnet_uri: Option<String>,
    pub has_metadata: Option<bool>,
    pub dlspeed: Option<i64>,
    pub upspeed: Option<i64>,
    pub eta: Option<i64>,
    pub num_seeds: Option<i64>,
    pub num_complete: Option<i64>,
    pub amount_left: Option<i64>,
    pub size: Option<i64>,
    pub total_size: Option<i64>,
    pub tracker: Option<String>,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub completion_on: Option<i64>,
    pub last_activity: Option<i64>,
    pub category: Option<String>,
    pub tags: Option<String>,
    pub force_start: Option<bool>,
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
    mutations_allowed: bool,
}

impl QbClient {
    pub fn new(cfg: &Config) -> Result<Self> {
        let client = if let Some(client) = QB_HTTP_CLIENT.get() {
            client.clone()
        } else {
            // This pool contains no credentials or endpoint-specific default headers. Authentication
            // and Referer are applied to each request, so sharing it across runtime reloads is safe.
            let created = Client::builder()
                // Never forward API keys or login form credentials through an HTTP 307/308. Reverse
                // proxy users should configure the final qBittorrent endpoint explicitly.
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .context("build http client")?;
            let _ = QB_HTTP_CLIENT.set(created.clone());
            QB_HTTP_CLIENT.get().cloned().unwrap_or(created)
        };
        Ok(Self::from_client(cfg, client))
    }

    fn from_client(cfg: &Config, client: Client) -> Self {
        let base = cfg.qbittorrent.endpoint.trim_end_matches('/').to_string();
        let api_key = cfg.qbittorrent.api_key.trim().to_string();
        let using_api_key = !api_key.is_empty();
        Self {
            client,
            base,
            api_key,
            username: cfg.qbittorrent.username.clone(),
            password: cfg.qbittorrent.password.clone(),
            using_api_key,
            logged_in: false,
            sid_cookie: None,
            mutations_allowed: cfg.actions_enabled(),
        }
    }

    /// Reuse an application-wide connection pool.
    pub fn with_client(cfg: &Config, client: Client) -> Result<Self> {
        Ok(Self::from_client(cfg, client))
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

    fn diagnostic(&self, value: &str) -> String {
        crate::security::redact_diagnostic(value, &[&self.api_key, &self.username, &self.password])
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
            .send_transport(
                self.client.post(url).form(&[
                    ("username", self.username.as_str()),
                    ("password", self.password.as_str()),
                ]),
                "login request",
            )
            .await
            .context("login request")?;

        let status = resp.status();
        let sid = resp
            .headers()
            .get(SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::to_owned);
        let body = resp
            .read_text_limited(SMALL_RESPONSE_LIMIT)
            .await
            .context("read login response")?;
        if !status.is_success() {
            bail!("login failed: HTTP {status}: {}", self.diagnostic(&body));
        }
        if body.trim() != "Ok." && !body.is_empty() && body.trim() != "Ok" {
            // older/newer variants; some return Ok. only
            if !body.to_ascii_lowercase().contains("ok") {
                bail!("login rejected: {}", self.diagnostic(&body));
            }
        }
        self.sid_cookie = sid;
        self.logged_in = true;
        info!("logged in with username/password");
        Ok(())
    }

    async fn send(&mut self, req: reqwest::RequestBuilder) -> Result<GatedResponse> {
        self.ensure_session().await?;
        let retry = req.try_clone();
        let resp = self.send_transport(req, "http request").await?;
        let status = resp.status();
        if status.as_u16() == 403 || status.as_u16() == 401 {
            if !self.using_api_key {
                // The authentication request uses the same single-flight gate. Release the
                // rejected response first so session recovery cannot deadlock itself.
                drop(resp);
                self.logged_in = false;
                self.sid_cookie = None;
                self.ensure_session().await?;
                if let Some(retry) = retry {
                    let retried = self.send_transport(retry, "retry http request").await?;
                    if retried.status().is_success() {
                        return Ok(retried);
                    }
                }
            }
            bail!("unauthorized (HTTP {status}): check api_key / credentials / localhost bypass");
        }
        Ok(resp)
    }

    /// Retry only requests that are safe to replay and only before an HTTP response exists.
    /// Mutation requests deliberately remain single-shot because a disconnected response cannot
    /// prove that qBittorrent did not apply the operation.
    async fn send_transport(
        &self,
        req: reqwest::RequestBuilder,
        context: &'static str,
    ) -> Result<GatedResponse> {
        let request = self.apply_auth(req);
        if let Some(broker) = QB_REQUEST_BROKER.get() {
            let class = classify_request(&request);
            let capacity = QB_REQUEST_BROKER_CAPACITY
                .get()
                .context("qB request broker capacity is not initialized")?
                .clone();
            let capacity_permit =
                tokio::time::timeout(QB_REQUEST_QUEUE_TIMEOUT, capacity.acquire_owned())
                    .await
                    .context("qB request broker capacity timed out")?
                    .context("qB request broker capacity is closed")?;
            let (reply, response) = oneshot::channel();
            tokio::time::timeout(
                QB_REQUEST_QUEUE_TIMEOUT,
                broker.send(BrokerEnvelope {
                    request,
                    context,
                    reply,
                    class,
                    attempt: 0,
                    _capacity_permit: capacity_permit,
                }),
            )
            .await
            .context("qB request broker queue timed out")?
            .context("qB request broker stopped")?;
            let BrokerResponse { response, release } = response
                .await
                .context("qB request broker dropped its response")?
                .map_err(anyhow::Error::msg)?;
            return Ok(GatedResponse {
                response,
                _lease: ResponseLease::Broker { _release: release },
            });
        }

        let permit = QB_REQUEST_GATE
            .get_or_init(|| Arc::new(Semaphore::new(1)))
            .clone()
            .acquire_owned()
            .await
            .context("qB request gateway is closed")?;
        let response = execute_request(request, context).await?;
        Ok(GatedResponse {
            response,
            _lease: ResponseLease::Direct { _permit: permit },
        })
    }

    pub async fn version(&mut self) -> Result<String> {
        let url = self.url("api/v2/app/version")?;
        let resp = self
            .send(
                self.client
                    .get(url)
                    .timeout(std::time::Duration::from_secs(5)),
            )
            .await?;
        let status = resp.status();
        let body = resp
            .read_text_limited(SMALL_RESPONSE_LIMIT)
            .await
            .context("read version body")?;
        if !status.is_success() {
            bail!(
                "app/version failed: HTTP {status}: {}",
                self.diagnostic(&body)
            );
        }
        Ok(body.trim().to_string())
    }

    pub async fn list_torrents(&mut self) -> Result<Vec<Torrent>> {
        let url = self.url("api/v2/torrents/info")?;
        let resp = self
            .send(
                self.client
                    .get(url)
                    .timeout(std::time::Duration::from_secs(5)),
            )
            .await?;
        let status = resp.status();
        let limit = if status.is_success() {
            TORRENT_RESPONSE_LIMIT
        } else {
            SMALL_RESPONSE_LIMIT
        };
        let body = resp
            .read_body_limited(limit)
            .await
            .context("read torrents body")?;
        if !status.is_success() {
            let body = self.diagnostic(&String::from_utf8_lossy(&body));
            bail!("torrents/info failed: HTTP {status}: {body}");
        }
        let mut list: Vec<Torrent> =
            serde_json::from_slice(&body).context("parse torrents/info json")?;
        validate_torrent_rows(&mut list)?;
        debug!(count = list.len(), "fetched torrents");
        Ok(list)
    }

    pub async fn sync_maindata(&mut self, rid: u64) -> Result<SyncDelta> {
        let url = self.url("api/v2/sync/maindata")?;
        let resp = self
            .send(
                self.client
                    .get(url)
                    .query(&[("rid", rid)])
                    .timeout(std::time::Duration::from_secs(5)),
            )
            .await?;
        let status = resp.status();
        let limit = if status.is_success() {
            TORRENT_RESPONSE_LIMIT
        } else {
            SMALL_RESPONSE_LIMIT
        };
        let body = resp
            .read_body_limited(limit)
            .await
            .context("read sync/maindata body")?;
        if !status.is_success() {
            let body = self.diagnostic(&String::from_utf8_lossy(&body));
            bail!("sync/maindata failed: HTTP {status}: {body}");
        }
        let delta: SyncDelta = serde_json::from_slice(&body).context("parse sync/maindata json")?;
        validate_sync_delta(&delta)?;
        Ok(delta)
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
        let body = resp
            .read_body_limited(limit)
            .await
            .context("read torrents body")?;
        if !status.is_success() {
            let body = self.diagnostic(&String::from_utf8_lossy(&body));
            bail!("torrents/info by hash failed: HTTP {status}: {body}");
        }
        let mut list: Vec<Torrent> =
            serde_json::from_slice(&body).context("parse torrents/info json")?;
        validate_torrent_rows(&mut list)?;
        select_exact_torrent(list, hash)
    }

    pub async fn add_tags(&mut self, hash: &str, tags: &[String]) -> Result<()> {
        self.require_mutation("add torrent tags")?;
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
        let body = resp.read_text_limited(SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!(
                "torrents/addTags failed: HTTP {status}: {}",
                self.diagnostic(&body)
            );
        }
        info!(%hash, tags = %joined, "added managed torrent tags");
        Ok(())
    }

    pub async fn remove_tags(&mut self, hash: &str, tags: &[String]) -> Result<()> {
        self.require_mutation("remove torrent tags")?;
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
        self.require_mutation("start torrent")?;
        self.torrent_action_compat(hash, "start", "resume").await
    }

    pub async fn stop_torrent(&mut self, hash: &str) -> Result<()> {
        self.require_mutation("stop torrent")?;
        self.torrent_action_compat(hash, "stop", "pause").await
    }

    pub async fn recheck_torrent(&mut self, hash: &str) -> Result<()> {
        self.require_mutation("recheck torrent")?;
        validate_full_hash(hash)?;
        self.post_form_ok("api/v2/torrents/recheck", &[("hashes", hash)])
            .await
    }

    pub async fn reannounce_torrent(&mut self, hash: &str) -> Result<()> {
        self.require_mutation("reannounce torrent")?;
        validate_full_hash(hash)?;
        self.post_form_ok("api/v2/torrents/reannounce", &[("hashes", hash)])
            .await
    }

    pub async fn add_magnet(&mut self, magnet: &str, tags: &[String], paused: bool) -> Result<()> {
        self.require_mutation("add magnet")?;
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
        self.require_mutation("add magnet batch")?;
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
        self.require_mutation("add torrent file")?;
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
        let body = response.read_text_limited(SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!(
                "torrents/add file failed: HTTP {status}: {}",
                self.diagnostic(&body)
            );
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
        let body = resp.read_text_limited(SMALL_RESPONSE_LIMIT).await?;
        Ok((status, self.diagnostic(&body)))
    }

    pub async fn set_force_start(&mut self, hash: &str, value: bool) -> Result<()> {
        self.require_mutation("change Force Start")?;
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
        let body = resp.read_text_limited(SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!(
                "torrents/setForceStart failed: HTTP {status}: {}",
                self.diagnostic(&body)
            );
        }
        Ok(())
    }

    /// qB value 0 means stop when a share limit is reached. Remove modes are unsafe because they
    /// can delete the torrent or payload before qb-manager archives it.
    pub async fn share_limit_action_is_stop(&mut self) -> Result<bool> {
        let url = self.url("api/v2/app/preferences")?;
        let resp = self
            .send(
                self.client
                    .get(url)
                    .timeout(std::time::Duration::from_secs(5)),
            )
            .await?;
        let status = resp.status();
        let body = resp.read_body_limited(SMALL_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            let body = self.diagnostic(&String::from_utf8_lossy(&body));
            bail!("app/preferences failed: HTTP {status}: {body}");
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
        self.require_mutation("delete torrent")?;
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
        let body = resp
            .read_text_limited(SMALL_RESPONSE_LIMIT)
            .await
            .context("read torrents/delete response")?;
        if !status.is_success() {
            bail!(
                "torrents/delete failed: HTTP {status}: {}",
                self.diagnostic(&body)
            );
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
        let body = resp
            .read_body_limited(limit)
            .await
            .context("read torrents/files body")?;
        if !status.is_success() {
            let body = self.diagnostic(&String::from_utf8_lossy(&body));
            bail!("torrents/files failed: HTTP {status}: {body}");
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
        self.require_mutation("change torrent file priority")?;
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
        let body = resp
            .read_text_limited(SMALL_RESPONSE_LIMIT)
            .await
            .context("read torrents/filePrio response")?;
        if !status.is_success() {
            bail!(
                "torrents/filePrio failed: HTTP {status}: {}",
                self.diagnostic(&body)
            );
        }
        debug!(%hash, ids = %id_list, priority, "set file priority");
        Ok(())
    }

    fn require_mutation(&self, operation: &str) -> Result<()> {
        if !self.mutations_allowed {
            bail!(
                "{operation} is disabled by the mutation gate while safety.mode=observe or runtime.dry_run=true"
            );
        }
        Ok(())
    }
}

pub fn validate_full_hash(hash: &str) -> Result<()> {
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("qBittorrent operation requires a full 40- or 64-character hexadecimal hash");
    }
    Ok(())
}

pub fn short_hash(hash: &str) -> &str {
    hash.get(..hash.len().min(12)).unwrap_or(hash)
}

fn validate_torrent_rows(list: &mut [Torrent]) -> Result<()> {
    let mut seen = std::collections::HashSet::with_capacity(list.len());
    for torrent in list {
        validate_full_hash(&torrent.hash)
            .context("invalid torrent hash in qBittorrent response")?;
        if !torrent.infohash_v1.is_empty() {
            validate_full_hash(&torrent.infohash_v1)
                .context("invalid infohash_v1 in qBittorrent response")?;
        }
        if !torrent.infohash_v2.is_empty() {
            validate_full_hash(&torrent.infohash_v2)
                .context("invalid infohash_v2 in qBittorrent response")?;
        }
        torrent.hash.make_ascii_lowercase();
        if !seen.insert(torrent.hash.clone()) {
            bail!("qBittorrent returned duplicate torrent hashes");
        }
    }
    Ok(())
}

fn validate_sync_delta(delta: &SyncDelta) -> Result<()> {
    for (key, patch) in &delta.torrents {
        validate_full_hash(key).context("invalid torrent map key in qBittorrent sync response")?;
        if let Some(returned) = patch.hash.as_deref() {
            validate_full_hash(returned)
                .context("invalid torrent hash in qBittorrent sync response")?;
            if !returned.eq_ignore_ascii_case(key) {
                bail!("qBittorrent sync torrent hash does not match its map key");
            }
        }
    }
    for hash in &delta.torrents_removed {
        validate_full_hash(hash)
            .context("invalid removed torrent hash in qBittorrent sync response")?;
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
    fn broker_classifies_sync_reads_and_writes_for_priority_and_pacing() {
        let client = reqwest::Client::new();
        assert_eq!(
            classify_request(&client.get("http://127.0.0.1/api/v2/sync/maindata")),
            RequestClass::Sync
        );
        assert_eq!(
            classify_request(&client.get("http://127.0.0.1/api/v2/torrents/files")),
            RequestClass::Read
        );
        assert_eq!(
            classify_request(&client.post("http://127.0.0.1/api/v2/torrents/delete")),
            RequestClass::Write
        );
    }

    #[tokio::test]
    async fn idempotent_get_retries_a_connection_closed_before_response() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                if attempt == 1 {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nv5.2.3")
                        .unwrap();
                }
            }
        });
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: /srv/downloads\n  dest_dir: /srv/library\nrules: {{}}\n"
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let mut client = QbClient::new(&config).unwrap();
        assert_eq!(client.version().await.unwrap(), "v5.2.3");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn mutation_post_is_never_retried_after_connection_loss() {
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            captured.fetch_add(1, Ordering::SeqCst);
            drop(stream);

            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((_stream, _)) => {
                        captured.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("mock qB accept failed: {error}"),
                }
            }
        });
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: /srv/downloads\n  dest_dir: /srv/library\nrules: {{}}\nsafety:\n  mode: active\n  required_tags: [qb-manager]\n"
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let mut client = QbClient::new(&config).unwrap();
        assert!(client
            .add_tags(&"a".repeat(40), &["qb-manager".to_string()])
            .await
            .is_err());
        server.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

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

    #[test]
    fn response_boundary_rejects_malformed_hashes_and_sync_key_mismatches() {
        let valid = "a".repeat(40);
        let other = "b".repeat(40);
        let mut rows = vec![Torrent {
            hash: "not-a-hash".to_string(),
            ..Torrent::default()
        }];
        assert!(validate_torrent_rows(&mut rows).is_err());

        rows[0].hash = valid.clone();
        rows[0].infohash_v1 = "short".to_string();
        assert!(validate_torrent_rows(&mut rows).is_err());

        let mismatch = SyncDelta {
            rid: 1,
            full_update: false,
            torrents: [(
                valid.clone(),
                TorrentPatch {
                    hash: Some(other),
                    ..TorrentPatch::default()
                },
            )]
            .into_iter()
            .collect(),
            torrents_removed: Vec::new(),
        };
        assert!(validate_sync_delta(&mismatch)
            .unwrap_err()
            .to_string()
            .contains("does not match"));

        let malformed_key = SyncDelta {
            rid: 1,
            full_update: false,
            torrents: [("short".to_string(), TorrentPatch::default())]
                .into_iter()
                .collect(),
            torrents_removed: vec![valid],
        };
        assert!(validate_sync_delta(&malformed_key).is_err());
    }

    #[tokio::test]
    async fn observe_mutation_gate_rejects_every_qb_write_before_network_or_state_creation() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        let state_path = root.path().join("state.db");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:9\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\nruntime:\n  state_db: {}\n",
                root.path().join("downloads").display(),
                root.path().join("library").display(),
                state_path.display(),
            ),
        )
        .unwrap();
        let cfg = crate::config::Config::load(&config_path).unwrap();
        let mut client = QbClient::new(&cfg).unwrap();
        let hash = "a".repeat(40);
        let tags = vec!["qb-manager".to_string()];

        assert!(client.add_tags(&hash, &tags).await.is_err());
        assert!(client.remove_tags(&hash, &tags).await.is_err());
        assert!(client.start_torrent(&hash).await.is_err());
        assert!(client.stop_torrent(&hash).await.is_err());
        assert!(client.recheck_torrent(&hash).await.is_err());
        assert!(client.reannounce_torrent(&hash).await.is_err());
        assert!(client
            .add_magnet("magnet:?xt=urn:btih:synthetic", &tags, false)
            .await
            .is_err());
        assert!(client
            .add_magnets(&["magnet:?xt=urn:btih:synthetic".to_string()], &tags, false)
            .await
            .is_err());
        assert!(client
            .add_torrent_file(vec![b'd', b'e'], &tags, false)
            .await
            .is_err());
        assert!(client.set_force_start(&hash, true).await.is_err());
        assert!(client.delete_torrent(&hash, false, false).await.is_err());
        assert!(client
            .set_file_priority(&hash, &[0], 0, false)
            .await
            .is_err());

        assert!(!state_path.exists());
    }
}
