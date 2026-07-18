#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_deck_progress_and_html_are_bounded_and_escaped() {
        assert_eq!(progress_bar(0.5).chars().count(), 10);
        assert_eq!(progress_bar(2.0), "▰".repeat(10));
        assert_eq!(
            escape("A&B <x> \"name\""),
            "A&amp;B &lt;x&gt; &quot;name&quot;"
        );
        assert_eq!(status_word("stalledDL", false), "↓ DOWNLOAD");
        assert_eq!(status_word("stoppedUP", false), "Ⅱ STOPPED");
        assert_eq!(status_word("pausedUP", true), "Ⅱ 已停止");
        assert_eq!(status_word("error", false), "× ERROR");
        assert_eq!(status_word("uploading", false), "↑ SEED");
    }

    #[test]
    fn normalizes_group_command_mentions_without_touching_payloads() {
        assert_eq!(normalize_bot_command("/start", None).unwrap(), "/start");
        assert_eq!(
            normalize_bot_command("/start@cloudzstqbbot", Some("cloudzstqbbot")).unwrap(),
            "/start"
        );
        assert_eq!(
            normalize_bot_command("/status@CloudZstQbBot", Some("cloudzstqbbot")).unwrap(),
            "/status"
        );
        assert_eq!(
            normalize_bot_command("/command@cloudzstqbbot one two", Some("cloudzstqbbot")).unwrap(),
            "/command one two"
        );
        assert_eq!(
            normalize_bot_command("magnet:?xt=urn:btih:abc@cloudzstqbbot", None).unwrap(),
            "magnet:?xt=urn:btih:abc@cloudzstqbbot"
        );
        assert!(normalize_bot_command("/start@anotherbot", Some("cloudzstqbbot")).is_none());
        assert!(normalize_bot_command("/start@cloudzstqbbot", None).is_none());
    }

    #[test]
    fn parses_bounded_magnet_batch_and_skips_invalid_or_duplicate_lines() {
        let input = b"\xef\xbb\xbfmagnet:?xt=urn:btih:one\ninvalid\nmagnet:?xt=urn:btih:one\n\nmagnet:?xt=urn:btih:two\n";
        let batch = parse_magnet_batch(input, false).unwrap();
        assert_eq!(batch.total, 4);
        assert_eq!(batch.invalid, 1);
        assert_eq!(batch.duplicates, 1);
        assert_eq!(batch.magnets.len(), 2);
    }

    #[test]
    fn torrent_file_gate_rejects_arbitrary_binary_data() {
        assert!(validate_torrent_bytes(b"not a torrent file", false).is_err());
        assert!(validate_torrent_bytes(b"d4:infod4:name3:fooee", false).is_ok());
    }

    #[test]
    fn pagination_covers_one_six_seven_and_multiple_pages() {
        assert_eq!(page_bounds(1, 0, 6), (0, 1, 0, 1));
        assert_eq!(page_bounds(6, 0, 6), (0, 1, 0, 6));
        assert_eq!(page_bounds(7, 0, 6), (0, 2, 0, 6));
        assert_eq!(page_bounds(7, 1, 6), (1, 2, 6, 7));
        assert_eq!(page_bounds(20, usize::MAX, 6), (3, 4, 18, 20));
    }

    #[test]
    fn proposal_summary_never_displays_tracker_or_passkey() {
        let payload = json!({
            "magnet": "magnet:?xt=urn:btih:abcdef0123456789&tr=https://tracker.invalid/passkey-secret&dn=private-name"
        });
        let summary = proposal_summary("add_magnet", &payload, false);
        assert!(summary.contains("abcdef0123456789"));
        assert!(!summary.contains("tracker"));
        assert!(!summary.contains("passkey"));
        assert!(!summary.contains("private-name"));
    }

    #[test]
    fn callback_data_uses_the_telegram_64_byte_boundary() {
        let valid = json!({"callback_data":"a".repeat(64)});
        assert!(validate_callback_lengths(&valid).is_ok());
        let invalid = json!({"callback_data":"a".repeat(65)});
        assert!(validate_callback_lengths(&invalid).is_err());
        let multibyte = json!({"callback_data":"界".repeat(22)});
        assert!(validate_callback_lengths(&multibyte).is_err());
    }

    #[test]
    fn read_command_parsers_require_exact_commands_and_safe_library_ids() {
        assert_eq!(command_arguments("/find abc", "/find"), Some("abc"));
        assert_eq!(command_arguments("/find\nabc", "/find"), Some("abc"));
        assert_eq!(command_arguments("/find", "/find"), Some(""));
        assert_eq!(command_arguments("/finder abc", "/find"), None);
        assert_eq!(
            parse_library_request("local-main").unwrap(),
            LibraryRequest::Detail("local-main".to_string())
        );
        assert_eq!(
            parse_library_request("cloud-2 contents").unwrap(),
            LibraryRequest::Contents("cloud-2".to_string())
        );
        assert!(parse_library_request("").is_err());
        assert!(parse_library_request("UPPER").is_err());
        assert!(parse_library_request("local-main contents extra").is_err());
    }

    #[test]
    fn opaque_read_callbacks_are_short_and_strictly_parsed() {
        let token = "0123456789abcdef"; // gitleaks:allow
        let find = find_callback(token, SearchSource::Library, usize::MAX);
        assert!(find.len() <= 64);
        assert_eq!(
            parse_find_callback(&find),
            Some((token, SearchSource::Library, usize::MAX))
        );
        assert!(parse_find_callback("tq:f:token:x:0").is_none());

        let contents = library_contents_callback(token, 42);
        assert!(contents.len() <= 64);
        assert_eq!(
            parse_library_contents_callback(&contents),
            Some((token, 42))
        );
        let libraries = libraries_callback(token, usize::MAX);
        assert!(libraries.len() <= 64);
        assert_eq!(
            parse_libraries_callback(&libraries),
            Some((token, usize::MAX))
        );
        let detail = library_detail_callback(token, u64::MAX, usize::MAX);
        assert!(detail.len() <= 64);
        assert_eq!(
            parse_library_detail_callback(&detail),
            Some((token, u64::MAX, usize::MAX))
        );
        assert!(parse_library_detail_callback("tq:d:token:7:2:extra").is_none());
    }

    #[test]
    fn read_sessions_expire_bind_identity_and_remain_bounded() {
        let mut store = ReadSessionStore::default();
        let token = store.insert(
            10,
            20,
            ReadSessionKind::Find {
                query: "example".to_string(),
            },
            1_000,
        );
        assert!(store.get(&token, 10, 20, 1_001).is_some());
        assert!(store.get(&token, 11, 20, 1_001).is_none());
        assert!(store.get(&token, 10, 21, 1_001).is_none());
        assert!(store
            .get(&token, 10, 20, 1_000 + READ_SESSION_TTL_SECS)
            .is_none());

        for index in 0..=MAX_READ_SESSIONS {
            store.insert(
                10,
                index as i64,
                ReadSessionKind::LibraryContents {
                    library_id: "local-main".to_string(),
                },
                2_000,
            );
        }
        assert_eq!(store.sessions.len(), MAX_READ_SESSIONS);
    }

    #[test]
    fn group_search_rendering_never_includes_absolute_paths() {
        let hit = SearchHit {
            source: "library",
            code: Some("ABC-123".to_string()),
            name: "A&B <private>".to_string(),
            path: Some("/srv/media/private/ABC-123".to_string()),
            hash: None,
            library_id: Some("local-main".to_string()),
            library_kind: Some("local".to_string()),
            stale: false,
        };
        let group = render_search_hit(&hit, false, false);
        assert!(!group.contains("/srv/media"));
        assert!(group.contains("A&amp;B &lt;private&gt;"));
        let private_admin = render_search_hit(&hit, true, false);
        assert!(private_admin.contains("/srv/media/private/ABC-123"));
        assert!(!may_reveal_paths(true, TorrentRole::Admin, 42, -100, 42));
        assert!(!may_reveal_paths(false, TorrentRole::Reader, 42, 42, 42));
        assert!(may_reveal_paths(false, TorrentRole::Admin, 42, 42, 42));
    }

    #[test]
    fn list_section_header_localizes_context_and_escapes_values() {
        let mut english = "<header>".to_string();
        append_list_section_header(
            &mut english,
            false,
            Some(ListContext::Keyword("A&B <query>")),
            Some("Only the first page is shown."),
        );
        assert_eq!(
            english,
            "<header>\n\n<b>Keyword:</b> <code>A&amp;B &lt;query&gt;</code>\n<i>Only the first page is shown.</i>\n<code>────────────</code>"
        );

        let mut chinese = "<header>".to_string();
        append_list_section_header(
            &mut chinese,
            true,
            Some(ListContext::Library("媒体库<&")),
            None,
        );
        assert_eq!(
            chinese,
            "<header>\n\n<b>媒体库：</b><code>媒体库&lt;&amp;</code>\n<code>────────────</code>"
        );
    }

    #[test]
    fn keyword_context_is_distinct_when_query_matches_the_first_result() {
        let hit = SearchHit {
            source: "library",
            code: Some("SSIS-669".to_string()),
            name: "SSIS-669".to_string(),
            path: None,
            hash: None,
            library_id: Some("local-main".to_string()),
            library_kind: Some("local".to_string()),
            stale: false,
        };
        let mut html = "<header>".to_string();
        append_list_section_header(
            &mut html,
            true,
            Some(ListContext::Keyword("SSIS-669")),
            None,
        );
        html.push_str(&render_search_hit(&hit, false, true));

        let context = html.find("<b>关键词：</b><code>SSIS-669</code>").unwrap();
        let divider = html.find(LIST_SECTION_DIVIDER).unwrap();
        let result = html.find("<b>SSIS-669</b>").unwrap();
        assert!(context < divider && divider < result);
        assert_eq!(html.matches(LIST_SECTION_DIVIDER).count(), 1);
    }

    #[test]
    fn empty_and_paginated_list_sections_keep_one_divider() {
        for (total, requested) in [(0, 0), (1, 0), (7, 0), (7, 1), (20, usize::MAX)] {
            let (page, page_count, _, _) = page_bounds(total, requested, READ_PAGE_SIZE);
            let mut html = format!("<header>{}/{}", page + 1, page_count);
            append_list_section_header(&mut html, false, None, None);
            if total == 0 {
                html.push_str("\n\n<i>No entries.</i>");
            } else {
                html.push_str("\n\n<b>Entry</b>");
            }
            assert_eq!(html.matches(LIST_SECTION_DIVIDER).count(), 1);
        }
    }

    #[test]
    fn telegram_library_contents_hide_stale_incomplete_cache_entries() {
        assert!(!library_entry_is_published(
            "SSIS-669.InCoMpLeTe",
            "SSIS-669.InCoMpLeTe"
        ));
        assert!(!library_entry_is_published(
            "video.mp4",
            "SSIS-669.incomplete/video.mp4"
        ));
        assert!(library_entry_is_published("SSIS-669", "SSIS-669"));
    }

    #[test]
    fn bounded_escape_and_relative_path_gate_protect_read_views() {
        let escaped = escape_bounded(&"<&".repeat(100), 32);
        assert!(escaped.chars().count() <= 32);
        assert!(!escaped.contains('<'));
        assert!(safe_relative_path("folder/item"));
        assert!(!safe_relative_path("/absolute/item"));
        assert!(!safe_relative_path("../escape"));
    }
}
