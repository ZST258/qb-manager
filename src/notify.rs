use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use serde_json::json;
use tracing::{info, warn};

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
    pub batch_dead: bool,
    pub poll_error_threshold: u32,
    poll_fail_streak: u32,
    dry_run: bool,
}

impl Notifier {
    pub fn from_config(cfg: &Config) -> Self {
        let n = &cfg.notify;
        Self {
            enabled: cfg.notify_ready(),
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .expect("notify http client"),
            bot_token: n.telegram.bot_token.trim().to_string(),
            chat_id: n.telegram.chat_id.trim().to_string(),
            events_dead: n.events.dead_torrent,
            events_archive_error: n.events.archive_error,
            events_poll_error: n.events.poll_error,
            events_archive_success: n.events.archive_success,
            batch_dead: n.batch_dead_per_poll,
            poll_error_threshold: n.poll_error_threshold.max(1),
            poll_fail_streak: 0,
            dry_run: cfg.daemon.dry_run,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn send(&self, text: &str) {
        if !self.enabled {
            return;
        }
        if self.dry_run {
            info!(%text, "dry_run: skip telegram notify");
            return;
        }
        if let Err(e) = self.send_telegram(text) {
            warn!(error = %format!("{e:#}"), "telegram notify failed");
        }
    }

    fn send_telegram(&self, text: &str) -> Result<()> {
        let text = truncate_tg(text, 4000);
        let url = format!(
            "https://api.telegram.org/bot{}/sendMessage",
            self.bot_token
        );
        let body = json!({
            "chat_id": self.chat_id,
            "text": text,
            "disable_web_page_preview": true,
        });
        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .context("telegram sendMessage request")?;
        let status = resp.status();
        let body_text = resp.text().unwrap_or_default();
        if !status.is_success() {
            bail!("telegram HTTP {status}: {body_text}");
        }
        // API may return 200 with ok:false
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body_text) {
            if v.get("ok").and_then(|x| x.as_bool()) == Some(false) {
                bail!("telegram api error: {body_text}");
            }
        }
        info!("telegram message sent");
        Ok(())
    }

    pub fn notify_dead_batch(&self, lines: &[String]) {
        if !self.enabled || !self.events_dead || lines.is_empty() {
            return;
        }
        let mut msg = format!("[qb-manager] 死种删除 x{}\n", lines.len());
        for (i, line) in lines.iter().enumerate() {
            msg.push_str(&format!("{}. {}\n", i + 1, line));
        }
        self.send(msg.trim_end());
    }

    pub fn notify_dead_one(&self, line: &str) {
        if !self.enabled || !self.events_dead {
            return;
        }
        self.send(&format!("[qb-manager] 死种删除\n{line}"));
    }

    pub fn notify_archive_error(&self, hash: &str, name: &str, err: &str) {
        if !self.enabled || !self.events_archive_error {
            return;
        }
        self.send(&format!(
            "[qb-manager] 归档错误\nhash={hash}\nname={name}\nerror={err}"
        ));
    }

    pub fn notify_archive_success(&self, hash: &str, name: &str, dest: &str) {
        if !self.enabled || !self.events_archive_success {
            return;
        }
        self.send(&format!(
            "[qb-manager] 归档成功\nhash={hash}\nname={name}\ndest={dest}"
        ));
    }

    pub fn on_poll_ok(&mut self) {
        self.poll_fail_streak = 0;
    }

    pub fn on_poll_err(&mut self, err: &str) {
        self.poll_fail_streak = self.poll_fail_streak.saturating_add(1);
        if !self.enabled || !self.events_poll_error {
            return;
        }
        if self.poll_fail_streak == self.poll_error_threshold
            || (self.poll_fail_streak > self.poll_error_threshold
                && self.poll_fail_streak.is_multiple_of(self.poll_error_threshold))
        {
            self.send(&format!(
                "[qb-manager] 轮询失败 x{}\nerror={err}",
                self.poll_fail_streak
            ));
        }
    }

    pub fn notify_startup(&self) {
        if !self.enabled {
            return;
        }
        self.send("[qb-manager] 通知已启用，服务已启动");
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
