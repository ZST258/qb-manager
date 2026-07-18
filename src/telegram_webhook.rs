//! Telegram webhook transport and durable ingress boundary.
//!
//! TLS intentionally terminates at an operator-managed reverse proxy. The daemon only binds the
//! configured private HTTP socket and acknowledges an update after SQLite accepts it.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header::CONTENT_TYPE, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tower::limit::ConcurrencyLimitLayer;

use crate::notify::{CallbackAction, Notifier, TelegramUpdateEnvelope};
use crate::state::{StateStore, TelegramUpdateInput};

pub const WEBHOOK_BODY_LIMIT: usize = 4 * 1024 * 1024;
pub const WEBHOOK_SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
const WEBHOOK_CONCURRENCY_LIMIT: usize = 32;

#[derive(Clone)]
struct WebhookState {
    notifier: Notifier,
    state: Arc<StateStore>,
    secret: Arc<[u8]>,
    wake: mpsc::Sender<()>,
}

pub fn router(
    path: &str,
    notifier: Notifier,
    state: Arc<StateStore>,
    secret: &str,
    wake: mpsc::Sender<()>,
) -> Result<Router> {
    if !crate::config::telegram_webhook_path_is_static(path) {
        bail!("Telegram webhook route must be a static safe ASCII path");
    }
    let state = WebhookState {
        notifier,
        state,
        secret: Arc::from(secret.as_bytes()),
        wake,
    };
    Ok(Router::new()
        .route(path, post(receive_update))
        .route("/healthz", get(health))
        .layer(DefaultBodyLimit::max(WEBHOOK_BODY_LIMIT))
        // Applied outermost, before body extraction, so parallel large requests cannot multiply
        // the body limit into unbounded resident memory or SQLite writer contention.
        .layer(ConcurrencyLimitLayer::new(WEBHOOK_CONCURRENCY_LIMIT))
        .with_state(state))
}

pub async fn bind(address: &str) -> Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("bind Telegram webhook listener {address}"))
}

pub async fn serve(listener: TcpListener, router: Router) -> Result<()> {
    axum::serve(listener, router)
        .await
        .context("serve Telegram webhook")
}

async fn receive_update(
    State(webhook): State<WebhookState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let provided = headers
        .get(WEBHOOK_SECRET_HEADER)
        .map(|value| value.as_bytes())
        .filter(|value| value.len() <= 256);
    if !provided.is_some_and(|value| secret_matches(value, &webhook.secret)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let update: Value = match serde_json::from_slice(&body) {
        Ok(update) => update,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let envelope = match webhook.notifier.parse_update(&update) {
        Ok(Some(envelope)) => envelope,
        Ok(None) => return StatusCode::OK.into_response(),
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let input = match persistent_input(&envelope) {
        Ok(input) => input,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    match webhook.state.enqueue_telegram_updates(&[input], None) {
        Ok(inserted) => {
            if inserted > 0 {
                let _ = webhook.wake.try_send(());
                if !envelope.action.is_message {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(1),
                        webhook.notifier.answer_callback(
                            &envelope.action.id,
                            Some(webhook.notifier.received_text()),
                        ),
                    )
                    .await;
                }
            }
            StatusCode::OK.into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn health(State(webhook): State<WebhookState>) -> Response {
    match webhook.state.telegram_update_counts() {
        Ok(counts) => (StatusCode::OK, Json(json!({"status":"ok","queue":counts}))).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"degraded"})),
        )
            .into_response(),
    }
}

pub fn persistent_input(envelope: &TelegramUpdateEnvelope) -> Result<TelegramUpdateInput> {
    Ok(TelegramUpdateInput {
        update_id: envelope.update_id,
        kind: update_kind(&envelope.action).to_string(),
        action: serde_json::to_value(&envelope.action)
            .context("serialize normalized Telegram action")?,
    })
}

pub fn decode_action(value: &Value) -> Result<CallbackAction> {
    serde_json::from_value(value.clone()).context("decode normalized Telegram action")
}

/// Conservative classification: unknown input is a mutation and is never replayed blindly.
pub fn update_kind(action: &CallbackAction) -> &'static str {
    let data = action.data.trim();
    if action.document.is_some() || data.starts_with("magnet:?xt=") {
        return "mutation";
    }
    if matches!(
        data.split_ascii_whitespace().next().unwrap_or(""),
        "/start"
            | "/menu"
            | "/help"
            | "/status"
            | "/torrents"
            | "/find"
            | "/libraries"
            | "/library"
    ) || [
        "tm:menu",
        "tm:status",
        "tm:list",
        "tm:show:",
        "tf:",
        "tl:",
        "tq:",
    ]
    .iter()
    .any(|prefix| data == *prefix || data.starts_with(prefix))
    {
        "read_only"
    } else {
        "mutation"
    }
}

fn secret_matches(provided: &[u8], expected: &[u8]) -> bool {
    provided.ct_eq(expected).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn action(data: &str) -> CallbackAction {
        CallbackAction {
            id: String::new(),
            data: data.to_string(),
            message_id: None,
            chat_id: "42".to_string(),
            from_user_id: 42,
            from_username: String::new(),
            is_group: false,
            is_message: true,
            document: None,
        }
    }

    #[test]
    fn secret_comparison_and_update_classification_fail_closed() {
        assert!(secret_matches(b"a-secure-token", b"a-secure-token"));
        assert!(!secret_matches(b"a-secure-token", b"a-different-token"));
        assert_eq!(update_kind(&action("/status")), "read_only");
        assert_eq!(update_kind(&action("tq:l")), "read_only");
        assert_eq!(update_kind(&action("tq:f:token:a:0")), "read_only");
        assert_eq!(update_kind(&action("/find --source qb test")), "read_only");
        assert_eq!(update_kind(&action("tm:start:abcdef")), "mutation");
        assert_eq!(update_kind(&action("unexpected")), "mutation");
    }

    #[test]
    fn normalized_action_round_trips_without_raw_update_payload() {
        let envelope = TelegramUpdateEnvelope {
            update_id: 7,
            action: action("/libraries"),
        };
        let input = persistent_input(&envelope).unwrap();
        assert_eq!(input.kind, "read_only");
        assert_eq!(decode_action(&input.action).unwrap().data, "/libraries");
    }

    #[tokio::test]
    async fn router_accepts_normal_length_secret_headers() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            r#"
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    allow_unauthenticated_localhost: true
paths:
  download_dir: /srv/downloads
  dest_dir: /srv/library
rules: {}
notifications:
  enabled: true
  telegram:
    bot_token: test-token
    chat_id: "42"
"#,
        )
        .unwrap();
        let config = crate::config::Config::load(&config_path).unwrap();
        let state = Arc::new(StateStore::open(&root.path().join("state.db")).unwrap());
        let notifier =
            Notifier::with_client_and_state(&config, reqwest::Client::new(), state.clone());
        let (wake, _wake_rx) = mpsc::channel(1);

        for length in [32_usize, 64] {
            let secret = "s".repeat(length);
            let app = router(
                "/telegram/webhook",
                notifier.clone(),
                state.clone(),
                &secret,
                wake.clone(),
            )
            .unwrap();
            let body = serde_json::to_vec(&json!({
                "update_id": length,
                "message": {
                    "message_id": length,
                    "chat": {"id": 42, "type": "private"},
                    "from": {"id": 42},
                    "text": "/status"
                }
            }))
            .unwrap();
            let response = app
                .oneshot(
                    Request::post("/telegram/webhook")
                        .header(CONTENT_TYPE, "application/json")
                        .header(WEBHOOK_SECRET_HEADER, secret)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "secret length {length}");
        }
        assert_eq!(
            state
                .telegram_update_counts()
                .unwrap()
                .get("pending")
                .copied(),
            Some(2)
        );
    }
}
