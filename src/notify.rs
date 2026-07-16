use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::codec::short_hash;
use crate::config::Config;

pub struct Notifier {
    enabled: bool,
    client: Client,
    bot_token: String,
    chat_id: String,
    pub events_dead: bool,
    pub events_archive_error: bool,
    pub events_poll_error: bool,
    pub events_archive_success: bool,
    pub events_codec_incompatible: bool,
    pub events_duplicate: bool,
    pub batch_dead: bool,
    pub poll_error_threshold: u32,
    poll_fail_streak: u32,
    dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct CallbackAction {
    pub id: String,
    pub data: String,
    pub message_id: Option<i64>,
    pub chat_id: String,
}

#[derive(Debug, Clone)]
pub enum CodecAction {
    Delete { hash_short: String },
    Ignore { hash_short: String },
}

#[derive(Debug, Clone)]
pub enum DupAction {
    Delete { hash_short: String },
    Ignore { hash_short: String },
}

#[derive(Debug, Clone)]
pub enum TgAction {
    Codec(CodecAction),
    Dup(DupAction),
}

impl Notifier {
    pub fn from_config(cfg: &Config) -> Self {
        let n = &cfg.notify;
        Self {
            enabled: cfg.notify_ready(),
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .expect("notify http client"),
            bot_token: n.telegram.bot_token.trim().to_string(),
            chat_id: n.telegram.chat_id.trim().to_string(),
            events_dead: n.events.dead_torrent,
            events_archive_error: n.events.archive_error,
            events_poll_error: n.events.poll_error,
            events_archive_success: n.events.archive_success,
            events_codec_incompatible: n.events.codec_incompatible,
            events_duplicate: n.events.duplicate,
            batch_dead: n.batch_dead_per_poll,
            poll_error_threshold: n.poll_error_threshold.max(1),
            poll_fail_streak: 0,
            dry_run: cfg.daemon.dry_run,
        }
    }

    pub fn with_client(cfg: &Config, client: Client) -> Self {
        let mut notifier = Self::from_config(cfg);
        notifier.client = client;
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
        if let Err(e) = self.send_telegram(text, None).await {
            warn!(error = %format!("{e:#}"), "telegram notify failed");
        }
    }

    fn api_url(&self, method: &str) -> String {
        format!("https://api.telegram.org/bot{}/{}", self.bot_token, method)
    }

    async fn send_telegram(&self, text: &str, reply_markup: Option<Value>) -> Result<()> {
        let text = truncate_tg(text, 4000);
        let mut body = json!({
            "chat_id": self.chat_id,
            "text": text,
            "disable_web_page_preview": true,
        });
        if let Some(rm) = reply_markup {
            body["reply_markup"] = rm;
        }
        let resp = self
            .client
            .post(self.api_url("sendMessage"))
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("telegram sendMessage request: {}", error.without_url())
            })?;
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("telegram HTTP {status}: {body_text}");
        }
        if let Ok(v) = serde_json::from_str::<Value>(&body_text) {
            if v.get("ok").and_then(|x| x.as_bool()) == Some(false) {
                bail!("telegram api error: {body_text}");
            }
        }
        info!("telegram message sent");
        Ok(())
    }

    pub async fn notify_dead_batch(&self, lines: &[String]) {
        if !self.enabled || !self.events_dead || lines.is_empty() {
            return;
        }
        let mut msg = format!("[qb-manager] 死种删除 x{}\n", lines.len());
        for (i, line) in lines.iter().enumerate() {
            msg.push_str(&format!("{}. {}\n", i + 1, line));
        }
        self.send(msg.trim_end()).await;
    }

    pub async fn notify_dead_one(&self, line: &str) {
        if !self.enabled || !self.events_dead {
            return;
        }
        self.send(&format!("[qb-manager] 死种删除\n{line}")).await;
    }

    pub async fn notify_archive_error(&self, hash: &str, name: &str, err: &str) {
        if !self.enabled || !self.events_archive_error {
            return;
        }
        self.send(&format!(
            "[qb-manager] 归档错误\nhash={hash}\nname={name}\nerror={err}"
        ))
        .await;
    }

    pub async fn notify_archive_success(&self, hash: &str, name: &str, dest: &str) {
        if !self.enabled || !self.events_archive_success {
            return;
        }
        self.send(&format!(
            "[qb-manager] 归档成功\nhash={hash}\nname={name}\ndest={dest}"
        ))
        .await;
    }

    pub async fn notify_codec_incompatible(&self, hash: &str, text: &str) {
        if !self.enabled || !self.events_codec_incompatible {
            return;
        }
        if self.dry_run {
            info!(%text, "dry_run: skip codec telegram notify");
            return;
        }
        let sh = short_hash(hash);
        let keyboard = json!({
            "inline_keyboard": [[
                {"text": "删除种子+文件", "callback_data": format!("cfdel:{sh}")},
                {"text": "忽略", "callback_data": format!("cfign:{sh}")}
            ]]
        });
        if let Err(e) = self.send_telegram(text, Some(keyboard)).await {
            warn!(error = %format!("{e:#}"), "codec telegram notify failed");
        }
    }

    pub async fn notify_duplicate(&self, hash: &str, text: &str) {
        if !self.enabled || !self.events_duplicate {
            return;
        }
        if self.dry_run {
            info!(%text, "dry_run: skip duplicate telegram notify");
            return;
        }
        let sh = short_hash(hash);
        let keyboard = json!({
            "inline_keyboard": [[
                {"text": "删除任务+文件", "callback_data": format!("dupdel:{sh}")},
                {"text": "保留", "callback_data": format!("dupign:{sh}")}
            ]]
        });
        if let Err(e) = self.send_telegram(text, Some(keyboard)).await {
            warn!(error = %format!("{e:#}"), "duplicate telegram notify failed");
        }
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
            self.send(&format!(
                "[qb-manager] 轮询失败 x{}\nerror={err}",
                self.poll_fail_streak
            ))
            .await;
        }
    }

    pub async fn notify_startup(&self) {
        if !self.enabled {
            return;
        }
        self.send("[qb-manager] 通知已启用，服务已启动").await;
    }

    /// Poll Telegram getUpdates (long poll timeout 0 for quick drain).
    pub async fn poll_callbacks(&self, offset: &mut i64) -> Vec<CallbackAction> {
        if !self.enabled {
            return Vec::new();
        }
        match self.poll_callbacks_inner(offset).await {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %format!("{e:#}"), "telegram getUpdates failed");
                Vec::new()
            }
        }
    }

    async fn poll_callbacks_inner(&self, offset: &mut i64) -> Result<Vec<CallbackAction>> {
        let url = self.api_url("getUpdates");
        let body = json!({
            "offset": *offset,
            "timeout": 30,
            "allowed_updates": ["callback_query"],
        });
        let resp = self
            .client
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("getUpdates request: {}", error.without_url()))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("getUpdates HTTP {status}: {text}");
        }
        let v: Value = serde_json::from_str(&text).context("parse getUpdates")?;
        if v.get("ok").and_then(|x| x.as_bool()) != Some(true) {
            bail!("getUpdates not ok: {text}");
        }
        let mut out = Vec::new();
        let results = v
            .get("result")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        for upd in results {
            if let Some(id) = upd.get("update_id").and_then(|x| x.as_i64()) {
                *offset = id + 1;
            }
            let cq = match upd.get("callback_query") {
                Some(c) => c,
                None => continue,
            };
            let data = cq
                .get("data")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let id = cq
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let chat_id = cq
                .pointer("/message/chat/id")
                .and_then(|x| {
                    x.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| x.as_str().map(|s| s.to_string()))
                })
                .unwrap_or_default();
            let message_id = cq.pointer("/message/message_id").and_then(|x| x.as_i64());
            // only accept from configured chat
            if chat_id != self.chat_id {
                warn!(%chat_id, expected = %self.chat_id, "ignore callback from other chat");
                let _ = self.answer_callback(&id, Some("unauthorized chat")).await;
                continue;
            }
            out.push(CallbackAction {
                id,
                data,
                message_id,
                chat_id,
            });
        }
        Ok(out)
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
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("answerCallbackQuery: {}", error.without_url()))?;
        if !resp.status().is_success() {
            let t = resp.text().await.unwrap_or_default();
            bail!("answerCallbackQuery failed: {t}");
        }
        Ok(())
    }

    pub async fn edit_message(&self, message_id: i64, text: &str) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let body = json!({
            "chat_id": self.chat_id,
            "message_id": message_id,
            "text": truncate_tg(text, 4000),
            "disable_web_page_preview": true,
        });
        let resp = self
            .client
            .post(self.api_url("editMessageText"))
            .json(&body)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("editMessageText: {}", error.without_url()))?;
        let status = resp.status();
        let t = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("editMessageText HTTP {status}: {t}");
        }
        Ok(())
    }

    pub fn parse_codec_action(data: &str) -> Option<CodecAction> {
        if let Some(rest) = data.strip_prefix("cfdel:") {
            return Some(CodecAction::Delete {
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
        if let Some(rest) = data.strip_prefix("dupdel:") {
            return Some(DupAction::Delete {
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
        if let Some(a) = Self::parse_codec_action(data) {
            return Some(TgAction::Codec(a));
        }
        if let Some(a) = Self::parse_dup_action(data) {
            return Some(TgAction::Dup(a));
        }
        None
    }
}

fn truncate_tg(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out = s.chars().take(max.saturating_sub(20)).collect::<String>();
    out.push_str("\n…(truncated)");
    out
}
