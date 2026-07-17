use std::sync::{Arc, OnceLock};

use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::codec::short_hash;
use crate::config::Config;
use crate::http::{read_body_limited, read_text_limited};
use crate::state::StateStore;

const TELEGRAM_RESPONSE_LIMIT: usize = 256 * 1024;
const TELEGRAM_UPDATES_LIMIT: usize = 4 * 1024 * 1024;
const TELEGRAM_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const TELEGRAM_DOCUMENT_MAX: usize = 10 * 1024 * 1024;

#[derive(Clone)]
pub struct Notifier {
    enabled: bool,
    client: Client,
    bot_token: String,
    chat_id: String,
    instance_name: String,
    language: String,
    allowed_user_ids: Vec<i64>,
    message_thread_id: Option<i64>,
    notify_startup_enabled: bool,
    pub events_dead: bool,
    pub events_archive_error: bool,
    pub events_poll_error: bool,
    pub events_archive_success: bool,
    pub events_codec_incompatible: bool,
    pub events_duplicate: bool,
    pub events_library_health: bool,
    pub batch_dead: bool,
    pub poll_error_threshold: u32,
    poll_fail_streak: u32,
    dry_run: bool,
    state: Option<Arc<StateStore>>,
    management_enabled: bool,
    admin_user_id: i64,
    bot_username: Arc<OnceLock<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallbackAction {
    pub id: String,
    pub data: String,
    pub message_id: Option<i64>,
    pub chat_id: String,
    pub from_user_id: i64,
    pub from_username: String,
    pub is_group: bool,
    pub is_message: bool,
    pub document: Option<TelegramDocument>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramDocument {
    pub file_id: String,
    pub file_name: String,
    pub mime_type: String,
    pub file_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramUpdateEnvelope {
    pub update_id: i64,
    pub action: CallbackAction,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramWebhookInfo {
    pub url: String,
    pub pending_update_count: u64,
    pub last_error_date: Option<i64>,
    pub last_error_message: Option<String>,
}

#[derive(Debug, Clone)]
pub enum CodecAction {
    RequestDelete { hash_short: String },
    Ignore { hash_short: String },
}

#[derive(Debug, Clone)]
pub enum DupAction {
    RequestDelete { hash_short: String },
    Ignore { hash_short: String },
}

#[derive(Debug, Clone)]
pub enum DeadAction {
    RequestDelete { hash_short: String },
    Keep { hash_short: String },
}

#[derive(Debug, Clone)]
pub enum TgAction {
    Codec(CodecAction),
    Dup(DupAction),
    Dead(DeadAction),
    Confirm { action_id: String },
    Cancel { action_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionResultKind {
    Muted,
    Kept,
    Deleted,
    DeleteFailed,
    Cancelled,
    Expired,
    Recovered,
}

impl Notifier {
    pub fn from_config(cfg: &Config) -> Self {
        let n = &cfg.notify;
        Self {
            enabled: cfg.notify_ready(),
            client: Client::builder()
                // The bot token is embedded in the request URL. Refuse redirects so an
                // unexpected endpoint can never forward it to another host.
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .expect("notify http client"),
            bot_token: n.telegram.bot_token.trim().to_string(),
            chat_id: n.telegram.chat_id.trim().to_string(),
            instance_name: cfg.instance.name.clone(),
            language: n.telegram.language.clone(),
            allowed_user_ids: n.telegram.allowed_user_ids.clone(),
            message_thread_id: n.telegram.message_thread_id,
            notify_startup_enabled: n.telegram.notify_startup,
            events_dead: n.events.dead_torrent,
            events_archive_error: n.events.archive_error,
            events_poll_error: n.events.poll_error,
            events_archive_success: n.events.archive_success,
            events_codec_incompatible: n.events.codec_incompatible,
            events_duplicate: n.events.duplicate,
            events_library_health: n.events.library_health,
            batch_dead: n.batch_dead_per_poll,
            poll_error_threshold: n.poll_error_threshold.max(1),
            poll_fail_streak: 0,
            dry_run: cfg.is_observe(),
            state: None,
            management_enabled: n.telegram.management.enabled,
            admin_user_id: cfg.telegram_admin_user_id(),
            bot_username: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_client(cfg: &Config, client: Client) -> Self {
        let mut notifier = Self::from_config(cfg);
        notifier.client = client;
        notifier
    }

    pub fn with_client_and_state(cfg: &Config, client: Client, state: Arc<StateStore>) -> Self {
        let mut notifier = Self::with_client(cfg, client);
        notifier.state = Some(state);
        notifier
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn chat_id(&self) -> &str {
        &self.chat_id
    }

    pub async fn send(&self, text: &str) {
        if !self.enabled {
            return;
        }
        if self.dry_run {
            info!(%text, "dry_run: skip telegram notify");
            return;
        }
        let html = self.render_card("ℹ️", "Notice", "通知", None, &[], Some(text), None);
        let _ = self.send_rendered(&html, None).await;
    }

    fn api_url(&self, method: &str) -> String {
        format!("https://api.telegram.org/bot{}/{}", self.bot_token, method)
    }

    pub async fn set_webhook(&self, public_url: &str, secret_token: &str) -> Result<()> {
        let response = self
            .client
            .post(self.api_url("setWebhook"))
            .json(&json!({
                "url": public_url,
                "secret_token": secret_token,
                "allowed_updates": ["callback_query", "message"],
                "max_connections": 1,
                "drop_pending_updates": false
            }))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("Telegram setWebhook: {}", error.without_url()))?;
        self.require_telegram_ok(response, "setWebhook", &[secret_token])
            .await
    }

    pub async fn delete_webhook(&self) -> Result<()> {
        let response = self
            .client
            .post(self.api_url("deleteWebhook"))
            .json(&json!({"drop_pending_updates":false}))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("Telegram deleteWebhook: {}", error.without_url()))?;
        self.require_telegram_ok(response, "deleteWebhook", &[])
            .await
    }

    pub async fn webhook_info(&self) -> Result<TelegramWebhookInfo> {
        let response = self
            .client
            .post(self.api_url("getWebhookInfo"))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("Telegram getWebhookInfo: {}", error.without_url()))?;
        let status = response.status();
        let bytes = read_body_limited(response, TELEGRAM_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!("Telegram getWebhookInfo failed: HTTP {status}");
        }
        let value: Value = serde_json::from_slice(&bytes).context("parse getWebhookInfo")?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            bail!("Telegram getWebhookInfo was not accepted");
        }
        Ok(TelegramWebhookInfo {
            url: value
                .pointer("/result/url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            pending_update_count: value
                .pointer("/result/pending_update_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            last_error_date: value
                .pointer("/result/last_error_date")
                .and_then(Value::as_i64),
            last_error_message: value
                .pointer("/result/last_error_message")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    async fn require_telegram_ok(
        &self,
        response: reqwest::Response,
        operation: &str,
        extra_secrets: &[&str],
    ) -> Result<()> {
        let status = response.status();
        let body = read_text_limited(response, TELEGRAM_RESPONSE_LIMIT).await?;
        if !status.is_success()
            || serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|value| value.get("ok").and_then(Value::as_bool))
                != Some(true)
        {
            let mut secrets = vec![self.bot_token.as_str()];
            secrets.extend_from_slice(extra_secrets);
            bail!(
                "Telegram {operation} failed: HTTP {status}: {}",
                crate::security::redact_diagnostic(&body, &secrets)
            );
        }
        Ok(())
    }

    pub async fn download_management_document(
        &self,
        document: &TelegramDocument,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let limit = limit.min(TELEGRAM_DOCUMENT_MAX);
        if document.file_id.is_empty() || document.file_size > limit as u64 {
            bail!("Telegram document is missing or exceeds {limit} bytes");
        }
        let response = self
            .client
            .post(self.api_url("getFile"))
            .json(&json!({"file_id": document.file_id}))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("Telegram getFile: {}", error.without_url()))?;
        let status = response.status();
        let body = read_body_limited(response, TELEGRAM_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!("Telegram getFile failed: HTTP {status}");
        }
        let value: Value = serde_json::from_slice(&body).context("parse Telegram getFile")?;
        let file_path = value
            .pointer("/result/file_path")
            .and_then(Value::as_str)
            .context("Telegram getFile response missing file_path")?;
        if file_path.is_empty()
            || file_path.starts_with('/')
            || file_path.contains("..")
            || file_path.contains(['\\', '?', '#'])
        {
            bail!("Telegram returned an unsafe file path");
        }
        let url = format!(
            "https://api.telegram.org/file/bot{}/{}",
            self.bot_token, file_path
        );
        let response = self
            .client
            .get(url)
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Telegram document download: {}", error.without_url())
            })?;
        let status = response.status();
        if !status.is_success() {
            bail!("Telegram document download failed: HTTP {status}");
        }
        read_body_limited(response, limit).await
    }

    async fn send_telegram(&self, html: &str, reply_markup: Option<Value>) -> Result<Option<i64>> {
        if html.chars().count() > 3900 {
            bail!("Telegram HTML exceeds the 3900-character safety limit");
        }
        let body = self.send_message_body(html, reply_markup);
        let resp = self
            .client
            .post(self.api_url("sendMessage"))
            .json(&body)
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("telegram sendMessage request: {}", error.without_url())
            })?;
        let status = resp.status();
        let body_text = read_text_limited(resp, TELEGRAM_RESPONSE_LIMIT)
            .await
            .context("read Telegram sendMessage response")?;
        if !status.is_success() {
            bail!(
                "telegram HTTP {status}: {}",
                crate::security::redact_diagnostic(&body_text, &[&self.bot_token])
            );
        }
        let mut message_id = None;
        if let Ok(v) = serde_json::from_str::<Value>(&body_text) {
            if v.get("ok").and_then(|x| x.as_bool()) == Some(false) {
                bail!(
                    "telegram api error: {}",
                    crate::security::redact_diagnostic(&body_text, &[&self.bot_token])
                );
            }
            message_id = v.pointer("/result/message_id").and_then(Value::as_i64);
        }
        info!("telegram message sent");
        Ok(message_id)
    }

    fn send_message_body(&self, html: &str, reply_markup: Option<Value>) -> Value {
        let mut body = json!({
            "chat_id": self.chat_id,
            "text": html,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        });
        if let Some(thread_id) = self.message_thread_id {
            body["message_thread_id"] = json!(thread_id);
        }
        if let Some(rm) = reply_markup {
            body["reply_markup"] = rm;
        }
        body
    }

    pub fn management_enabled(&self) -> bool {
        self.management_enabled
    }

    pub fn admin_user_id(&self) -> i64 {
        self.admin_user_id
    }

    pub async fn bot_username(&self) -> Result<&str> {
        if let Some(username) = self.bot_username.get() {
            return Ok(username);
        }
        let response = self
            .client
            .post(self.api_url("getMe"))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("Telegram getMe: {}", error.without_url()))?;
        let status = response.status();
        let body = read_body_limited(response, TELEGRAM_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!("Telegram getMe failed: HTTP {status}");
        }
        let value: Value = serde_json::from_slice(&body).context("parse Telegram getMe")?;
        let username = value
            .pointer("/result/username")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .context("Telegram getMe response missing username")?
            .to_string();
        let _ = self.bot_username.set(username);
        self.bot_username
            .get()
            .map(String::as_str)
            .context("cache Telegram bot username")
    }

    pub async fn send_management_html(
        &self,
        chat_id: i64,
        html: &str,
        reply_markup: Option<Value>,
    ) -> Result<Option<i64>> {
        validate_management_payload(html, reply_markup.as_ref())?;
        let mut body = self.send_message_body(html, reply_markup);
        body["chat_id"] = json!(chat_id);
        body.as_object_mut()
            .map(|object| object.remove("message_thread_id"));
        let resp = self
            .client
            .post(self.api_url("sendMessage"))
            .json(&body)
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Telegram management send: {}", error.without_url())
            })?;
        let status = resp.status();
        let text = read_text_limited(resp, TELEGRAM_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!(
                "Telegram management send failed: HTTP {status}: {}",
                crate::security::redact_diagnostic(&text, &[&self.bot_token])
            );
        }
        let value: Value = serde_json::from_str(&text)?;
        Ok(value.pointer("/result/message_id").and_then(Value::as_i64))
    }

    /// Replace an existing Telegram management card in place. This keeps button-driven
    /// navigation in one message instead of filling the chat with transient screens.
    pub async fn edit_management_html(
        &self,
        chat_id: i64,
        message_id: i64,
        html: &str,
        reply_markup: Option<Value>,
    ) -> Result<()> {
        validate_management_payload(html, reply_markup.as_ref())?;
        let mut body = self.send_message_body(html, reply_markup);
        body["chat_id"] = json!(chat_id);
        body["message_id"] = json!(message_id);
        body.as_object_mut()
            .map(|object| object.remove("message_thread_id"));
        let resp = self
            .client
            .post(self.api_url("editMessageText"))
            .json(&body)
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Telegram management edit: {}", error.without_url())
            })?;
        let status = resp.status();
        let text = read_text_limited(resp, TELEGRAM_RESPONSE_LIMIT).await?;
        // Refreshing an unchanged screen is a successful no-op from the user's perspective.
        if !status.is_success() && !text.contains("message is not modified") {
            bail!(
                "Telegram management edit failed: HTTP {status}: {}",
                crate::security::redact_diagnostic(&text, &[&self.bot_token])
            );
        }
        Ok(())
    }

    pub async fn admin_is_in_group(&self, group_id: i64) -> bool {
        if !self.management_enabled || self.admin_user_id <= 0 {
            return false;
        }
        let response = self
            .client
            .post(self.api_url("getChatMember"))
            .json(&json!({
                "chat_id": group_id, "user_id": self.admin_user_id
            }))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await;
        let Ok(response) = response else {
            warn!(group_id, "Telegram getChatMember request failed");
            return false;
        };
        let http_status = response.status();
        let Ok(bytes) = read_body_limited(response, TELEGRAM_RESPONSE_LIMIT).await else {
            warn!(group_id, "Telegram getChatMember response read failed");
            return false;
        };
        if !http_status.is_success() {
            warn!(group_id, %http_status, "Telegram getChatMember returned an error");
            return false;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            warn!(group_id, "Telegram getChatMember response was invalid JSON");
            return false;
        };
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            warn!(group_id, "Telegram getChatMember was not accepted");
            return false;
        }
        let status = value
            .pointer("/result/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        matches!(status, "creator" | "administrator" | "member")
            || status == "restricted"
                && value.pointer("/result/is_member").and_then(Value::as_bool) == Some(true)
    }

    /// Register Telegram's native slash-command menu so typing `/` shows concise guidance.
    pub async fn sync_management_commands(&self) -> Result<()> {
        if !self.management_enabled {
            return Ok(());
        }
        self.delete_command_scope(json!({"type":"default"})).await?;
        self.set_command_scope(json!({"type":"chat","chat_id":self.admin_user_id}), "admin")
            .await
    }

    pub async fn sync_member_commands(
        &self,
        chat_id: i64,
        user_id: i64,
        role: Option<&str>,
    ) -> Result<()> {
        let scope = json!({"type":"chat_member","chat_id":chat_id,"user_id":user_id});
        match role {
            Some(role @ ("reader" | "proposer" | "admin")) => {
                self.set_command_scope(scope, role).await
            }
            _ => self.delete_command_scope(scope).await,
        }
    }

    async fn set_command_scope(&self, scope: Value, role: &str) -> Result<()> {
        let zh = self.language.eq_ignore_ascii_case("zh-cn");
        let mut commands = if zh {
            vec![
                json!({"command":"start","description":"打开 qb-manager 控制舱"}),
                json!({"command":"menu","description":"返回主菜单"}),
                json!({"command":"status","description":"查看实时状态与容量"}),
                json!({"command":"torrents","description":"查看受管任务"}),
                json!({"command":"help","description":"查看权限与命令说明"}),
            ]
        } else {
            vec![
                json!({"command":"start","description":"Open the qb-manager control deck"}),
                json!({"command":"menu","description":"Return to the main menu"}),
                json!({"command":"status","description":"Show live status and capacity"}),
                json!({"command":"torrents","description":"Browse managed torrents"}),
                json!({"command":"help","description":"Show commands and permissions"}),
            ]
        };
        if matches!(role, "proposer" | "admin") {
            commands.push(if zh {
                json!({"command":"add","description":"建议添加 Magnet 或种子"})
            } else {
                json!({"command":"add","description":"Propose a magnet or torrent"})
            });
        }
        let resp = self
            .client
            .post(self.api_url("setMyCommands"))
            .json(&json!({"commands":commands,"scope":scope}))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("Telegram setMyCommands: {}", error.without_url()))?;
        let status = resp.status();
        let text = read_text_limited(resp, TELEGRAM_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!(
                "Telegram setMyCommands failed: HTTP {status}: {}",
                crate::security::redact_diagnostic(&text, &[&self.bot_token])
            );
        }
        Ok(())
    }

    async fn delete_command_scope(&self, scope: Value) -> Result<()> {
        let resp = self
            .client
            .post(self.api_url("deleteMyCommands"))
            .json(&json!({"scope":scope}))
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Telegram deleteMyCommands: {}", error.without_url())
            })?;
        let status = resp.status();
        let text = read_text_limited(resp, TELEGRAM_RESPONSE_LIMIT).await?;
        if !status.is_success() {
            bail!(
                "Telegram deleteMyCommands failed: HTTP {status}: {}",
                crate::security::redact_diagnostic(&text, &[&self.bot_token])
            );
        }
        Ok(())
    }

    pub async fn notify_dead_batch(&self, lines: &[String]) {
        if !self.enabled || !self.events_dead || lines.is_empty() {
            return;
        }
        let shown = lines.len().min(10);
        let mut details = String::new();
        for (index, line) in lines.iter().take(shown).enumerate() {
            details.push_str(&format!("{}. {}\n", index + 1, line));
        }
        if lines.len() > shown {
            details.push_str(&format!("… +{} more", lines.len() - shown));
        }
        let count = lines.len().to_string();
        let html = self.render_card(
            "🧹",
            "Dead torrents removed",
            "死种已清理",
            None,
            &[(self.label("Count", "数量"), count.as_str())],
            Some(details.trim_end()),
            None,
        );
        self.send_rendered(&html, None).await;
    }

    pub async fn notify_dead_one(&self, line: &str) {
        if !self.enabled || !self.events_dead {
            return;
        }
        let html = self.render_card(
            "🧹",
            "Dead torrent removed",
            "死种已清理",
            None,
            &[],
            Some(line),
            None,
        );
        self.send_rendered(&html, None).await;
    }

    pub async fn notify_dead_candidate(
        &self,
        hash: &str,
        episode_started_at: i64,
        name: &str,
        line: &str,
        review_delete: bool,
    ) {
        if !self.enabled || !self.events_dead {
            return;
        }
        let short = short_hash(hash);
        let html = self.render_card(
            "⚠️",
            "Dead torrent candidate",
            "死种候选",
            Some(name),
            &[(self.label("Hash", "哈希"), short.as_str())],
            Some(line),
            Some(if review_delete {
                self.label(
                    "Review the current state before deleting.",
                    "删除前会再次核对实时状态。",
                )
            } else {
                self.label(
                    "Report only; no deletion has been scheduled.",
                    "仅报告；没有安排删除操作。",
                )
            }),
        );
        let keyboard = review_delete.then(|| {
            json!({
                "inline_keyboard": [[
                    {
                        "text": self.label("Review deletion", "审核删除"),
                        "callback_data": format!("deadask:{short}")
                    },
                    {
                        "text": self.label("Keep", "保留"),
                        "callback_data": format!("deadkeep:{short}")
                    }
                ]]
            })
        });
        let _ = self
            .queue_or_send(
                &format!("dead_candidate:{hash}:{episode_started_at}"),
                "dead_candidate",
                &html,
                keyboard,
            )
            .await;
    }

    pub async fn notify_archive_error(&self, hash: &str, name: &str, err: &str) {
        if !self.enabled || !self.events_archive_error {
            return;
        }
        let html = self.render_card(
            "❌",
            "Archive failed",
            "归档失败",
            Some(name),
            &[(self.label("Hash", "哈希"), short_hash(hash).as_str())],
            Some(err),
            Some(self.label(
                "The source was retained for recovery.",
                "源文件会保留以便恢复。",
            )),
        );
        self.send_rendered(&html, None).await;
    }

    pub async fn notify_archive_success(&self, hash: &str, name: &str, dest: &str) {
        if !self.enabled || !self.events_archive_success {
            return;
        }
        let short = short_hash(hash);
        let html = self.render_card(
            "✅",
            "Archive completed",
            "归档完成",
            Some(name),
            &[
                (self.label("Hash", "哈希"), short.as_str()),
                (self.label("Destination", "目标"), dest),
            ],
            None,
            None,
        );
        self.send_rendered(&html, None).await;
    }

    pub async fn notify_archive_success_in_library(
        &self,
        hash: &str,
        name: &str,
        dest: &str,
        library: &str,
        kind: &str,
        verification: &str,
    ) {
        if !self.enabled || !self.events_archive_success {
            return;
        }
        let short = short_hash(hash);
        let html = self.render_card(
            "✅",
            "Archive completed",
            "归档完成",
            Some(name),
            &[
                (self.label("Hash", "哈希"), short.as_str()),
                (self.label("Library", "媒体库"), library),
                (self.label("Type", "类型"), kind),
                (self.label("Destination", "目标"), dest),
                (self.label("Verification", "校验"), verification),
            ],
            None,
            None,
        );
        self.send_rendered(&html, None).await;
    }

    pub async fn notify_archive_error_in_library(
        &self,
        hash: &str,
        name: &str,
        library: &str,
        kind: &str,
        err: &str,
    ) {
        if !self.enabled || !self.events_archive_error {
            return;
        }
        let short = short_hash(hash);
        let html = self.render_card(
            "❌",
            "Archive failed",
            "归档失败",
            Some(name),
            &[
                (self.label("Hash", "哈希"), short.as_str()),
                (self.label("Library", "媒体库"), library),
                (self.label("Type", "类型"), kind),
            ],
            Some(err),
            Some(self.label(
                "The source is retained until the destination is verified.",
                "目标通过校验前会始终保留源文件。",
            )),
        );
        self.send_rendered(&html, None).await;
    }

    pub async fn notify_library_waiting(
        &self,
        library_id: &str,
        library_name: &str,
        kind: &str,
        detail: &str,
        episode: &str,
    ) {
        if !self.enabled || !self.events_library_health {
            return;
        }
        let html = self.render_card(
            "⏸️",
            "Archive waiting for library",
            "归档正在等待媒体库",
            Some(library_name),
            &[
                (self.label("Library ID", "媒体库 ID"), library_id),
                (self.label("Type", "类型"), kind),
                (self.label("State", "状态"), self.label("offline", "离线")),
            ],
            Some(detail),
            Some(self.label(
                "The torrent stays attached; no fallback library is selected.",
                "任务会留在 qB 中，不会自动切换到其他媒体库。",
            )),
        );
        let _ = self
            .queue_or_send(
                &format!("library_waiting:{library_id}:{episode}"),
                "library_waiting",
                &html,
                None,
            )
            .await;
    }

    pub async fn notify_library_recovered(
        &self,
        library_id: &str,
        library_name: &str,
        kind: &str,
        episode: &str,
    ) {
        if !self.enabled || !self.events_library_health {
            return;
        }
        let html = self.render_card(
            "▶️",
            "Library recovered",
            "媒体库已恢复",
            Some(library_name),
            &[
                (self.label("Library ID", "媒体库 ID"), library_id),
                (self.label("Type", "类型"), kind),
                (self.label("State", "状态"), self.label("healthy", "正常")),
            ],
            None,
            Some(self.label(
                "Waiting archives may resume.",
                "等待中的归档任务可以继续执行。",
            )),
        );
        let _ = self
            .queue_or_send(
                &format!("library_recovered:{library_id}:{episode}"),
                "library_recovered",
                &html,
                None,
            )
            .await;
    }

    pub async fn notify_codec_incompatible(&self, hash: &str, text: &str) -> bool {
        if !self.enabled || !self.events_codec_incompatible {
            return false;
        }
        if self.dry_run {
            info!(%text, "dry_run: skip codec telegram notify");
            return false;
        }
        let sh = short_hash(hash);
        let html = self.render_card(
            "⚠️",
            "Playback compatibility issue",
            "播放兼容性问题",
            None,
            &[(self.label("Hash", "哈希"), sh.as_str())],
            Some(text),
            Some(self.label(
                "Deleting removes the torrent and its files.",
                "删除会同时移除任务和文件。",
            )),
        );
        let keyboard = json!({
            "inline_keyboard": [[
                {"text": self.label("Delete torrent + files", "删除任务和文件"), "callback_data": format!("cfask:{sh}")},
                {"text": self.label("Keep", "保留"), "callback_data": format!("cfign:{sh}")}
            ]]
        });
        self.queue_or_send(
            &format!("codec_incompatible:{hash}"),
            "codec_incompatible",
            &html,
            Some(keyboard),
        )
        .await
    }

    pub async fn notify_duplicate(&self, hash: &str, text: &str) -> bool {
        if !self.enabled || !self.events_duplicate {
            return false;
        }
        if self.dry_run {
            info!(%text, "dry_run: skip duplicate telegram notify");
            return false;
        }
        let sh = short_hash(hash);
        let html = self.render_card(
            "⚠️",
            "Duplicate torrent detected",
            "发现重复任务",
            None,
            &[(self.label("Hash", "哈希"), sh.as_str())],
            Some(text),
            Some(self.label(
                "Deleting removes the new task and its files.",
                "删除会移除新任务及其文件。",
            )),
        );
        let keyboard = json!({
            "inline_keyboard": [[
                {"text": self.label("Delete task + files", "删除任务和文件"), "callback_data": format!("dupask:{sh}")},
                {"text": self.label("Keep", "保留"), "callback_data": format!("dupign:{sh}")}
            ]]
        });
        self.queue_or_send(
            &format!("duplicate:{hash}"),
            "duplicate",
            &html,
            Some(keyboard),
        )
        .await
    }

    fn label<'a>(&self, en: &'a str, zh: &'a str) -> &'a str {
        if self.language.eq_ignore_ascii_case("zh-cn") {
            zh
        } else {
            en
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_card(
        &self,
        icon: &str,
        title_en: &str,
        title_zh: &str,
        summary: Option<&str>,
        fields: &[(&str, &str)],
        details: Option<&str>,
        warning: Option<&str>,
    ) -> String {
        let title = self.label(title_en, title_zh);
        let mut html = format!(
            "{icon} <b>{} · {}</b>",
            escape_html(&truncate_tg(&self.instance_name, 40)),
            escape_html(title)
        );
        if let Some(summary) = summary.filter(|value| !value.is_empty()) {
            html.push('\n');
            html.push_str(&escape_html(&truncate_tg(summary, 240)));
        }
        for (label, value) in fields {
            html.push_str(&format!(
                "\n<b>{}:</b> <code>{}</code>",
                escape_html(label),
                escape_html(&truncate_tg(value, 300))
            ));
        }
        if let Some(details) = details.filter(|value| !value.is_empty()) {
            html.push_str("\n\n<pre>");
            html.push_str(&escape_html(&truncate_tg(details, 2200)));
            html.push_str("</pre>");
        }
        if let Some(warning) = warning.filter(|value| !value.is_empty()) {
            html.push_str("\n<i>");
            html.push_str(&escape_html(&truncate_tg(warning, 300)));
            html.push_str("</i>");
        }
        html
    }

    async fn send_rendered(&self, html: &str, reply_markup: Option<Value>) -> bool {
        let event_key = format!("event:{}", uuid::Uuid::new_v4().simple());
        self.queue_or_send(&event_key, "generic", html, reply_markup)
            .await
    }

    async fn queue_or_send(
        &self,
        event_key: &str,
        kind: &str,
        html: &str,
        reply_markup: Option<Value>,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if self.dry_run {
            info!("dry_run: skip rendered Telegram notification");
            return false;
        }
        if let Some(state) = &self.state {
            let payload = json!({
                "html": html,
                "reply_markup": reply_markup,
            });
            return match state.enqueue_notification(event_key, kind, &self.language, &payload) {
                Ok(_) => true,
                Err(error) => {
                    warn!(error = %error, %event_key, "queue Telegram notification failed");
                    false
                }
            };
        }
        if let Err(error) = self.send_telegram(html, reply_markup).await {
            warn!(error = %format!("{error:#}"), "Telegram notification failed");
            return false;
        }
        true
    }

    pub async fn flush_outbox(&self) {
        let Some(state) = &self.state else {
            return;
        };
        let items = match state.pending_notifications(16) {
            Ok(items) => items,
            Err(error) => {
                warn!(error = %error, "read Telegram outbox failed");
                return;
            }
        };
        for item in items {
            let html = item
                .payload
                .get("html")
                .and_then(Value::as_str)
                .unwrap_or("");
            let markup = item
                .payload
                .get("reply_markup")
                .filter(|value| !value.is_null())
                .cloned();
            match self.send_telegram(html, markup).await {
                Ok(message_id) => {
                    if let Err(error) = state.mark_notification_delivered(&item.id, message_id) {
                        warn!(error = %error, "mark Telegram outbox item delivered failed");
                    }
                }
                Err(error) => {
                    if let Err(store_error) = state.retry_notification(&item, &format!("{error:#}"))
                    {
                        warn!(error = %store_error, "reschedule Telegram outbox item failed");
                    }
                    // A transport/API failure normally affects the whole batch. Stop here so a
                    // backlog cannot hammer a failed endpoint; the next outbox tick will retry.
                    break;
                }
            }
        }
    }

    pub fn received_text(&self) -> &'static str {
        self.label("Received", "已收到")
    }

    pub fn text<'a>(&self, en: &'a str, zh: &'a str) -> &'a str {
        self.label(en, zh)
    }

    pub fn on_poll_ok(&mut self) {
        self.poll_fail_streak = 0;
    }

    pub async fn on_poll_err(&mut self, err: &str) {
        self.poll_fail_streak = self.poll_fail_streak.saturating_add(1);
        if !self.enabled || !self.events_poll_error {
            return;
        }
        if self.poll_fail_streak == self.poll_error_threshold
            || (self.poll_fail_streak > self.poll_error_threshold
                && self
                    .poll_fail_streak
                    .is_multiple_of(self.poll_error_threshold))
        {
            let count = self.poll_fail_streak.to_string();
            let html = self.render_card(
                "❌",
                "qBittorrent polling failed",
                "qBittorrent 轮询失败",
                None,
                &[(
                    self.label("Consecutive failures", "连续失败"),
                    count.as_str(),
                )],
                Some(err),
                None,
            );
            self.send_rendered(&html, None).await;
        }
    }

    pub async fn notify_startup(&self) {
        if !self.enabled || !self.notify_startup_enabled {
            return;
        }
        let html = self.render_card(
            "✅",
            "Service is ready",
            "服务已就绪",
            Some(self.label(
                "Telegram notifications are enabled.",
                "Telegram 通知已启用。",
            )),
            &[],
            None,
            None,
        );
        self.send_rendered(&html, None).await;
    }

    /// Poll Telegram callbacks using a bounded 30-second long poll.
    pub async fn poll_callbacks(&self, offset: &mut i64) -> Vec<CallbackAction> {
        match self.try_poll_callbacks(offset).await {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %format!("{e:#}"), "telegram getUpdates failed");
                Vec::new()
            }
        }
    }

    /// Result-returning polling API used by the daemon so transport failures can be backed off.
    pub async fn try_poll_callbacks(&self, offset: &mut i64) -> Result<Vec<CallbackAction>> {
        Ok(self
            .try_poll_update_envelopes(offset)
            .await?
            .into_iter()
            .map(|envelope| envelope.action)
            .collect())
    }

    pub async fn try_poll_update_envelopes(
        &self,
        offset: &mut i64,
    ) -> Result<Vec<TelegramUpdateEnvelope>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        self.poll_updates_inner(offset).await
    }

    async fn poll_updates_inner(&self, offset: &mut i64) -> Result<Vec<TelegramUpdateEnvelope>> {
        let url = self.api_url("getUpdates");
        let body = json!({
            "offset": *offset,
            "timeout": 30,
            "allowed_updates": ["callback_query", "message"],
        });
        let resp = self
            .client
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("getUpdates request: {}", error.without_url()))?;
        let status = resp.status();
        let text = read_body_limited(resp, TELEGRAM_UPDATES_LIMIT)
            .await
            .context("read getUpdates response")?;
        if !status.is_success() {
            bail!(
                "getUpdates HTTP {status}: {}",
                String::from_utf8_lossy(&text)
            );
        }
        let v: Value = serde_json::from_slice(&text).context("parse getUpdates")?;
        if v.get("ok").and_then(|x| x.as_bool()) != Some(true) {
            bail!("getUpdates not ok: {}", String::from_utf8_lossy(&text));
        }
        let mut out = Vec::new();
        let results = v
            .get("result")
            .and_then(|x| x.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        for upd in results {
            if let Some(id) = upd.get("update_id").and_then(|x| x.as_i64()) {
                *offset = id + 1;
            }
            if let Some(envelope) = self.parse_update(upd)? {
                out.push(envelope);
            }
        }
        Ok(out)
    }

    /// Parse and authorize one Telegram update identically for polling and webhook transports.
    pub fn parse_update(&self, update: &Value) -> Result<Option<TelegramUpdateEnvelope>> {
        let update_id = update
            .get("update_id")
            .and_then(Value::as_i64)
            .context("Telegram update is missing update_id")?;
        if update_id < 0 {
            bail!("Telegram update_id cannot be negative");
        }
        let (cq, is_message) = if let Some(value) = update.get("callback_query") {
            (value, false)
        } else if let Some(value) = update.get("message") {
            (value, true)
        } else {
            return Ok(None);
        };
        let data = cq
            .get(if is_message { "text" } else { "data" })
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = if is_message {
            String::new()
        } else {
            cq.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let chat_id = cq
            .pointer(if is_message {
                "/chat/id"
            } else {
                "/message/chat/id"
            })
            .and_then(|value| {
                value
                    .as_i64()
                    .map(|number| number.to_string())
                    .or_else(|| value.as_str().map(str::to_string))
            })
            .unwrap_or_default();
        let message_id = cq
            .pointer(if is_message {
                "/message_id"
            } else {
                "/message/message_id"
            })
            .and_then(Value::as_i64);
        let from_user_id = cq
            .pointer("/from/id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let from_username = cq
            .pointer("/from/username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let chat_type = cq
            .pointer(if is_message {
                "/chat/type"
            } else {
                "/message/chat/type"
            })
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_group = matches!(chat_type, "group" | "supergroup");
        let document = is_message
            .then(|| cq.get("document"))
            .flatten()
            .and_then(|value| {
                Some(TelegramDocument {
                    file_id: value.get("file_id")?.as_str()?.to_string(),
                    file_name: value
                        .get("file_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    mime_type: value
                        .get("mime_type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    file_size: value
                        .get("file_size")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::MAX),
                })
            });
        if !self.management_enabled && chat_id != self.chat_id {
            warn!(%chat_id, expected = %self.chat_id, "ignore callback from other chat");
            return Ok(None);
        }
        if !self.management_enabled
            && !self.allowed_user_ids.is_empty()
            && !self.allowed_user_ids.contains(&from_user_id)
        {
            warn!(from_user_id, "ignore callback from unauthorized user");
            return Ok(None);
        }
        Ok(Some(TelegramUpdateEnvelope {
            update_id,
            action: CallbackAction {
                id,
                data,
                message_id,
                chat_id,
                from_user_id,
                from_username,
                is_group,
                is_message,
                document,
            },
        }))
    }

    pub async fn answer_callback(&self, callback_id: &str, text: Option<&str>) -> Result<()> {
        if !self.enabled || callback_id.is_empty() {
            return Ok(());
        }
        let mut body = json!({ "callback_query_id": callback_id });
        if let Some(t) = text {
            body["text"] = json!(truncate_tg(t, 180));
            body["show_alert"] = json!(false);
        }
        let resp = self
            .client
            .post(self.api_url("answerCallbackQuery"))
            .json(&body)
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("answerCallbackQuery: {}", error.without_url()))?;
        let status = resp.status();
        let t = read_text_limited(resp, TELEGRAM_RESPONSE_LIMIT)
            .await
            .context("read answerCallbackQuery response")?;
        if !status.is_success() {
            bail!("answerCallbackQuery failed: {t}");
        }
        Ok(())
    }

    pub async fn edit_delete_confirmation(
        &self,
        message_id: i64,
        action_id: &str,
        subject: &str,
    ) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let html = self.render_card(
            "⚠️",
            "Confirm permanent deletion",
            "确认永久删除",
            Some(subject),
            &[],
            None,
            Some(self.label(
                "This removes both the qBittorrent task and its files.",
                "该操作会同时删除 qBittorrent 任务和文件。",
            )),
        );
        let body = json!({
            "chat_id": self.chat_id,
            "message_id": message_id,
            "text": html,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "reply_markup": {
                "inline_keyboard": [[
                    {
                        "text": self.label("Confirm permanent deletion", "确认永久删除"),
                        "callback_data": format!("confirm:{action_id}")
                    },
                    {
                        "text": self.label("Cancel", "取消"),
                        "callback_data": format!("cancel:{action_id}")
                    }
                ]]
            }
        });
        let response = self
            .client
            .post(self.api_url("editMessageText"))
            .json(&body)
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("edit delete confirmation: {}", error.without_url())
            })?;
        let status = response.status();
        let text = read_text_limited(response, TELEGRAM_RESPONSE_LIMIT)
            .await
            .context("read edit delete confirmation response")?;
        if !status.is_success() {
            bail!(
                "edit delete confirmation HTTP {status}: {}",
                crate::security::redact_diagnostic(&text, &[&self.bot_token])
            );
        }
        Ok(())
    }

    pub async fn edit_action_result(
        &self,
        message_id: i64,
        kind: ActionResultKind,
        hash: Option<&str>,
        detail: Option<&str>,
    ) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let (icon, title_en, title_zh, warning) = match kind {
            ActionResultKind::Muted => (
                "🔕",
                "Alert muted",
                "已关闭此项提醒",
                Some(self.label(
                    "The torrent was kept; matching alerts will not repeat.",
                    "任务已保留；同类提醒不会重复发送。",
                )),
            ),
            ActionResultKind::Kept => (
                "🛡️",
                "Torrent kept",
                "任务已保留",
                Some(self.label(
                    "No qBittorrent task or file was deleted.",
                    "没有删除 qBittorrent 任务或文件。",
                )),
            ),
            ActionResultKind::Deleted => (
                "✅",
                "Deletion completed",
                "删除已完成",
                Some(self.label(
                    "The live torrent was revalidated before deletion.",
                    "删除前已重新核对实时任务。",
                )),
            ),
            ActionResultKind::DeleteFailed => (
                "❌",
                "Deletion failed",
                "删除失败",
                Some(self.label(
                    "Review the error; qb-manager will not delete local paths directly.",
                    "请检查错误；qb-manager 不会绕过 qBittorrent 直接删除本地目录。",
                )),
            ),
            ActionResultKind::Cancelled => (
                "🛡️",
                "Deletion cancelled",
                "已取消删除",
                Some(self.label(
                    "No qBittorrent task or file was deleted.",
                    "没有删除 qBittorrent 任务或文件。",
                )),
            ),
            ActionResultKind::Expired => (
                "⌛",
                "Confirmation expired",
                "确认已过期",
                Some(self.label(
                    "Request a new review if deletion is still needed.",
                    "如仍需删除，请重新发起审核。",
                )),
            ),
            ActionResultKind::Recovered => (
                "🟢",
                "Torrent recovered",
                "任务已恢复",
                Some(self.label(
                    "Deletion was cancelled after the live state check.",
                    "实时状态核对后已取消删除。",
                )),
            ),
        };
        let short = hash.map(short_hash);
        let fields: Vec<(&str, &str)> = short
            .as_deref()
            .map(|value| vec![(self.label("Hash", "哈希"), value)])
            .unwrap_or_default();
        let html = self.render_card(icon, title_en, title_zh, None, &fields, detail, warning);
        let body = json!({
            "chat_id": self.chat_id,
            "message_id": message_id,
            "text": html,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
            "reply_markup": {"inline_keyboard": []},
        });
        let resp = self
            .client
            .post(self.api_url("editMessageText"))
            .json(&body)
            .timeout(TELEGRAM_SEND_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("editMessageText: {}", error.without_url()))?;
        let status = resp.status();
        let t = read_text_limited(resp, TELEGRAM_RESPONSE_LIMIT)
            .await
            .context("read editMessageText response")?;
        if !status.is_success() {
            bail!("editMessageText HTTP {status}: {t}");
        }
        Ok(())
    }

    /// Compatibility wrapper for integrations that still submit a plain result detail.
    pub async fn edit_message(&self, message_id: i64, text: &str) -> Result<()> {
        self.edit_action_result(message_id, ActionResultKind::Kept, None, Some(text))
            .await
    }

    pub fn parse_codec_action(data: &str) -> Option<CodecAction> {
        if let Some(rest) = data.strip_prefix("cfask:") {
            return Some(CodecAction::RequestDelete {
                hash_short: rest.to_string(),
            });
        }
        if let Some(rest) = data.strip_prefix("cfign:") {
            return Some(CodecAction::Ignore {
                hash_short: rest.to_string(),
            });
        }
        None
    }

    pub fn parse_dup_action(data: &str) -> Option<DupAction> {
        if let Some(rest) = data.strip_prefix("dupask:") {
            return Some(DupAction::RequestDelete {
                hash_short: rest.to_string(),
            });
        }
        if let Some(rest) = data.strip_prefix("dupign:") {
            return Some(DupAction::Ignore {
                hash_short: rest.to_string(),
            });
        }
        None
    }

    pub fn parse_tg_action(data: &str) -> Option<TgAction> {
        if let Some(action_id) = data.strip_prefix("confirm:") {
            return Some(TgAction::Confirm {
                action_id: action_id.to_string(),
            });
        }
        if let Some(action_id) = data.strip_prefix("cancel:") {
            return Some(TgAction::Cancel {
                action_id: action_id.to_string(),
            });
        }
        if let Some(a) = Self::parse_codec_action(data) {
            return Some(TgAction::Codec(a));
        }
        if let Some(a) = Self::parse_dup_action(data) {
            return Some(TgAction::Dup(a));
        }
        if let Some(hash_short) = data.strip_prefix("deadask:") {
            return Some(TgAction::Dead(DeadAction::RequestDelete {
                hash_short: hash_short.to_string(),
            }));
        }
        if let Some(hash_short) = data.strip_prefix("deadkeep:") {
            return Some(TgAction::Dead(DeadAction::Keep {
                hash_short: hash_short.to_string(),
            }));
        }
        None
    }
}

fn validate_management_payload(html: &str, reply_markup: Option<&Value>) -> Result<()> {
    if html.chars().count() > 3900 {
        bail!("Telegram management HTML exceeds 3900 characters");
    }
    fn visit(value: &Value) -> Result<()> {
        match value {
            Value::Object(object) => {
                for (key, value) in object {
                    if key == "callback_data" && value.as_str().is_some_and(|data| data.len() > 64)
                    {
                        bail!("Telegram callback_data exceeds 64 bytes");
                    }
                    visit(value)?;
                }
            }
            Value::Array(values) => {
                for value in values {
                    visit(value)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    if let Some(reply_markup) = reply_markup {
        visit(reply_markup)?;
    }
    Ok(())
}

fn truncate_tg(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out = s.chars().take(max.saturating_sub(20)).collect::<String>();
    out.push_str("\n…(truncated)");
    out
}

pub fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notifier(language: &str) -> Notifier {
        Notifier {
            enabled: true,
            client: Client::new(),
            bot_token: "test-token".to_string(),
            chat_id: "123".to_string(),
            instance_name: "storage-node <primary>".to_string(),
            language: language.to_string(),
            allowed_user_ids: vec![42],
            message_thread_id: Some(9),
            notify_startup_enabled: false,
            events_dead: true,
            events_archive_error: true,
            events_poll_error: true,
            events_archive_success: true,
            events_codec_incompatible: true,
            events_duplicate: true,
            events_library_health: true,
            batch_dead: true,
            poll_error_threshold: 3,
            poll_fail_streak: 0,
            dry_run: false,
            state: None,
            management_enabled: false,
            admin_user_id: 123,
            bot_username: Arc::new(OnceLock::new()),
        }
    }

    #[test]
    fn escapes_untrusted_telegram_html() {
        assert_eq!(
            escape_html("A&B <video> \"name\""),
            "A&amp;B &lt;video&gt; &quot;name&quot;"
        );
    }

    #[test]
    fn truncates_unicode_on_character_boundaries() {
        let value = "种子".repeat(100);
        let truncated = truncate_tg(&value, 20);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert!(truncated.contains("truncated"));
    }

    #[test]
    fn renders_escaped_html_card_with_clear_hierarchy() {
        let notifier = notifier("en");
        let html = notifier.render_card(
            "⚠️",
            "Archive failed",
            "归档失败",
            Some("movie <unsafe>"),
            &[("Hash", "a&b")],
            Some("disk <I/O> error"),
            Some("Source retained"),
        );
        assert!(html.starts_with("⚠️ <b>storage-node &lt;primary&gt; · Archive failed</b>"));
        assert!(html.contains("movie &lt;unsafe&gt;"));
        assert!(html.contains("<b>Hash:</b> <code>a&amp;b</code>"));
        assert!(html.contains("<pre>disk &lt;I/O&gt; error</pre>"));
        assert!(html.ends_with("<i>Source retained</i>"));
        assert!(!html.contains("<unsafe>"));
    }

    #[test]
    fn telegram_payload_explicitly_uses_html_and_thread() {
        let notifier = notifier("zh-cn");
        let body = notifier
            .send_message_body("✅ <b>服务已就绪</b>", Some(json!({"inline_keyboard": []})));
        assert_eq!(body["parse_mode"], "HTML");
        assert_eq!(body["message_thread_id"], 9);
        assert_eq!(body["disable_web_page_preview"], true);
        assert_eq!(body["text"], "✅ <b>服务已就绪</b>");
        assert!(body.get("reply_markup").is_some());
    }

    #[tokio::test]
    async fn library_waiting_is_deduplicated_for_one_health_episode() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(StateStore::open(&dir.path().join("state.db")).unwrap());
        let mut notifier = notifier("zh-cn");
        notifier.state = Some(Arc::clone(&state));

        for detail in ["mount offline", "mount still offline"] {
            notifier
                .notify_library_waiting(
                    "cloud-main",
                    "Cloud <Main>",
                    "rclone_mount",
                    detail,
                    "12345",
                )
                .await;
        }

        let pending = state.pending_notifications(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event_key, "library_waiting:cloud-main:12345");
        assert_eq!(pending[0].kind, "library_waiting");
        let html = pending[0].payload["html"].as_str().unwrap();
        assert!(html.contains("Cloud &lt;Main&gt;"));
        assert!(!html.contains("Cloud <Main>"));
    }

    #[test]
    fn parses_two_step_callback_actions() {
        assert!(matches!(
            Notifier::parse_tg_action("confirm:abc"),
            Some(TgAction::Confirm { action_id }) if action_id == "abc"
        ));
        assert!(matches!(
            Notifier::parse_tg_action("deadask:123456789abc"),
            Some(TgAction::Dead(DeadAction::RequestDelete { hash_short }))
                if hash_short == "123456789abc"
        ));
        assert!(Notifier::parse_tg_action("delete-now").is_none());
    }
}
