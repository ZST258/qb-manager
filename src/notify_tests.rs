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
        assert!(html.starts_with("⚠️ <b>Archive failed</b>"));
        assert!(html.contains("<code>QB · storage-node &lt;primary&gt;</code>"));
        assert!(html.contains("movie &lt;unsafe&gt;"));
        assert!(html.contains("<b>Hash</b>  <code>a&amp;b</code>"));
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

    #[tokio::test]
    async fn archive_route_warnings_are_durable_deduplicated_and_escaped() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(StateStore::open(&dir.path().join("state.db")).unwrap());
        let mut notifier = notifier("zh-cn");
        notifier.state = Some(Arc::clone(&state));
        let hash = "a".repeat(40);

        for _ in 0..2 {
            assert!(
                notifier
                    .notify_archive_route_anomaly(
                        &hash,
                        "movie <unsafe>",
                        "Ignored qbm tag",
                        "qbm 标签无效",
                        "qbm-<unsafe>",
                        "Invalid route tag.",
                        "标签未匹配媒体库。",
                        false,
                    )
                    .await
            );
        }
        notifier
            .notify_archive_route_anomaly(
                &hash,
                "movie",
                "Conflicting qbm tags",
                "多个 qbm 标签冲突",
                "qbm-a, qbm-b",
                "Two destinations were selected.",
                "标签选择了两个归档目标。",
                true,
            )
            .await;

        let pending = state.pending_notifications(10).unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending
            .iter()
            .all(|item| item.kind == "archive_route_warning"));
        let html = pending
            .iter()
            .find_map(|item| {
                item.payload["html"]
                    .as_str()
                    .filter(|html| html.contains("qbm-&lt;unsafe&gt;"))
            })
            .unwrap();
        assert!(html.contains("movie &lt;unsafe&gt;"));
        assert!(html.contains("qbm-&lt;unsafe&gt;"));
        assert!(!html.contains("movie <unsafe>"));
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
