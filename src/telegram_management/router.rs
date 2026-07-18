pub async fn handle(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    state: &StateStore,
    update: &CallbackAction,
) -> bool {
    if !notifier.management_enabled() {
        return false;
    }
    let admin = notifier.admin_user_id();
    let chat_id = update.chat_id.parse::<i64>().unwrap_or_default();
    let role = if update.is_group {
        // An update authored by the configured Admin is itself authoritative proof that the
        // Admin is currently in the group. `getChatMember` for another user is only guaranteed
        // when the bot is a group administrator, so do not let that API limitation mute Admin.
        if update.from_user_id == admin {
            TorrentRole::Admin
        } else {
            if !notifier.admin_is_in_group(chat_id).await {
                return true;
            }
            match state.telegram_group_role(chat_id, update.from_user_id) {
                Ok(Some(role)) if role == "reader" => TorrentRole::Reader,
                Ok(Some(role)) if role == "proposer" => TorrentRole::Proposer,
                _ => {
                    let zh = is_zh(cfg);
                    let name = if update.from_username.is_empty() {
                        update.from_user_id.to_string()
                    } else {
                        format!("@{} ({})", update.from_username, update.from_user_id)
                    };
                    let html = format!(
                        "<b>QB / {}</b>\n<code>● {}</code>\n\n<b>{}</b>\n{}  <code>{chat_id}</code>\n{}  <code>{}</code>\n\n<i>{}</i>",
                        l(zh, "ACCESS REQUEST", "访问请求"),
                        l(zh, "GROUP VERIFIED", "群组已核验"),
                        l(zh, "New member request", "新的成员请求"),
                        l(zh, "Group", "群组"),
                        l(zh, "Member", "成员"),
                        escape(&name)
                        ,l(zh, "Choose a role. The bot stays silent in the group until access is granted.", "请选择角色；授权前机器人在群组中保持静默。")
                    );
                    let keyboard = json!({"inline_keyboard":[[
                        {"text":l(zh, "Grant Reader", "授予只读者"),"callback_data":format!("tmg:r:{chat_id}:{}", update.from_user_id)},
                        {"text":l(zh, "Grant Proposer", "授予提议者"),"callback_data":format!("tmg:p:{chat_id}:{}", update.from_user_id)}
                    ],[{"text":l(zh, "Deny", "拒绝"),"callback_data":format!("tmg:x:{chat_id}:{}", update.from_user_id)}]]});
                    if let Err(error) = notifier
                        .send_management_html(admin, &html, Some(keyboard))
                        .await
                    {
                        warn!(%error, %chat_id, "send Telegram group access request failed");
                    }
                    return true;
                }
            }
        }
    } else if update.from_user_id == admin && chat_id == admin {
        TorrentRole::Admin
    } else {
        return true;
    };
    if update.is_group {
        let role_name = match role {
            TorrentRole::Reader => "reader",
            TorrentRole::Proposer => "proposer",
            TorrentRole::Admin => "admin",
        };
        let _ = notifier
            .sync_member_commands(chat_id, update.from_user_id, Some(role_name))
            .await;
    }

    if update.from_user_id == admin
        && handle_admin_callback(notifier, state, cfg, client, update).await
    {
        return true;
    }

    let raw_data = update.data.trim();
    let expected_username = if first_command_mention(raw_data).is_some() {
        match notifier.bot_username().await {
            Ok(username) => Some(username),
            Err(error) => {
                warn!(%error, "resolve Telegram bot username failed");
                return true;
            }
        }
    } else {
        None
    };
    let Some(normalized_data) = normalize_bot_command(raw_data, expected_username) else {
        return true;
    };
    let data = normalized_data.as_ref();
    let edit_message_id = if update.is_message {
        None
    } else {
        update.message_id
    };
    if data == "/help" {
        let zh = is_zh(cfg);
        let role_name = role_label(role, zh);
        let mutation_help = match role {
            TorrentRole::Reader => {
                if zh {
                    "只读者只能查看状态和任务。"
                } else {
                    "Readers can inspect status and torrents only."
                }
            }
            TorrentRole::Proposer => {
                if zh {
                    "提议者可以提交变更；管理员批准后才会执行。"
                } else {
                    "Proposers may submit changes; execution requires Admin approval."
                }
            }
            TorrentRole::Admin => {
                if zh {
                    "管理员可以执行管理操作；删除数据仍需最终确认。"
                } else {
                    "Admins may manage torrents; deleting data still requires final confirmation."
                }
            }
        };
        let html = format!(
            "<b>QB / {}</b>\n<code>● {role_name}</code>\n\n<code>/menu</code>  {}\n<code>/status</code>  {}\n<code>/torrents</code>  {}\n<code>/find [--source all|library|qb] query</code>  {}\n<code>/libraries</code>  {}\n<code>/library id [contents]</code>  {}\n<code>/add</code>  {}\n\n{}",
            l(zh, "HELP", "帮助"),
            if zh { "控制舱" } else { "Control deck" },
            if zh { "运行状态" } else { "Runtime status" },
            if zh { "受管任务" } else { "Managed torrents" },
            if zh { "搜索任务与媒体库缓存" } else { "Search torrents and cached libraries" },
            if zh { "媒体库列表" } else { "List media libraries" },
            if zh { "媒体库详情或缓存内容" } else { "Library details or cached contents" },
            if zh { "输入说明" } else { "Input instructions" },
            mutation_help,
        );
        finish_navigation(
            render_view(
                notifier,
                chat_id,
                edit_message_id,
                &html,
                Some(json!({"inline_keyboard":[[{"text":if zh { "返回控制舱" } else { "Control deck" },"callback_data":"tm:menu"}]]})),
            )
            .await,
            "help",
            chat_id,
        )
        .await;
        return true;
    }
    if matches!(data, "/start" | "/menu") || data == "tm:menu" {
        finish_navigation(
            send_menu(cfg, notifier, chat_id, edit_message_id, role).await,
            "menu",
            chat_id,
        )
        .await;
        return true;
    }
    if data == "/add" {
        let zh = is_zh(cfg);
        let html = if zh {
            "<b>QB / 添加任务</b>\n<code>● 无输入会话</code>\n\n直接向机器人发送以下任一内容：\n• 一条 <code>magnet:?xt=...</code>\n• UTF-8 <code>.txt</code>，每行一条 Magnet（最多 200 条）\n• 一个 <code>.torrent</code> 文件\n\n任务会自动附加必需标签；提议者的提交需要管理员批准。"
        } else {
            "<b>QB / ADD TORRENT</b>\n<code>● NO INPUT SESSION</code>\n\nSend the bot any one of these directly:\n• one <code>magnet:?xt=...</code> URI\n• a UTF-8 <code>.txt</code> file with up to 200 magnets\n• one <code>.torrent</code> file\n\nRequired tags are added automatically; Proposer submissions require Admin approval."
        };
        let _ = notifier
            .send_management_html(
                chat_id,
                html,
                Some(json!({"inline_keyboard":[[{"text":if zh { "返回" } else { "Back" },"callback_data":"tm:menu"}]]})),
            )
            .await;
        return true;
    }
    if data == "/cancel" {
        let zh = is_zh(cfg);
        let _ = notifier
            .send_management_html(
                chat_id,
                if zh {
                    "<b>QB / 输入</b>\n<code>○ 无输入会话</code>\n\n无需取消；直接使用菜单或发送新内容。"
                } else {
                    "<b>QB / INPUT</b>\n<code>○ NO INPUT SESSION</code>\n\nThere is nothing to cancel; use the menu or send new input directly."
                },
                Some(
                    json!({"inline_keyboard":[[{"text":if zh { "返回控制舱" } else { "Control deck" },"callback_data":"tm:menu"}]]}),
                ),
            )
            .await;
        return true;
    }
    if data == "/torrents" || data == "tm:list" || data.starts_with("tm:list:") {
        let page = data
            .strip_prefix("tm:list:")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        finish_navigation(
            send_list(cfg, client, notifier, chat_id, edit_message_id, page).await,
            "torrent list",
            chat_id,
        )
        .await;
        return true;
    }
    if data == "/status" || data == "tm:status" {
        finish_navigation(
            send_status(cfg, client, notifier, state, chat_id, edit_message_id, role).await,
            "status",
            chat_id,
        )
        .await;
        return true;
    }
    let reveal_paths = may_reveal_paths(update.is_group, role, update.from_user_id, chat_id, admin);
    if data == "tq:find-help" {
        finish_navigation(
            send_find_help(cfg, notifier, chat_id, edit_message_id).await,
            "find help",
            chat_id,
        )
        .await;
        return true;
    }
    if let Some(arguments) = command_arguments(data, "/find") {
        let request = match parse_search_request(arguments) {
            Ok(request) => request,
            Err(error) => {
                finish_navigation(
                    send_read_error(
                        cfg,
                        notifier,
                        chat_id,
                        edit_message_id,
                        l(is_zh(cfg), "INVALID FIND QUERY", "搜索参数无效"),
                        &error.to_string(),
                    )
                    .await,
                    "find input error",
                    chat_id,
                )
                .await;
                return true;
            }
        };
        let token = create_read_session(
            chat_id,
            update.from_user_id,
            ReadSessionKind::Find {
                query: request.query.clone(),
            },
        );
        finish_navigation(
            send_find(
                cfg,
                client,
                notifier,
                state,
                chat_id,
                edit_message_id,
                &token,
                &request,
                0,
                reveal_paths,
            )
            .await,
            "find",
            chat_id,
        )
        .await;
        return true;
    }
    if let Some((token, source, page)) = parse_find_callback(data) {
        let Some(session) = read_session(token, chat_id, update.from_user_id) else {
            finish_navigation(
                send_expired_view(cfg, notifier, chat_id, edit_message_id).await,
                "expired find",
                chat_id,
            )
            .await;
            return true;
        };
        let ReadSessionKind::Find { query } = session.kind else {
            return true;
        };
        let request = SearchRequest { source, query };
        finish_navigation(
            send_find(
                cfg,
                client,
                notifier,
                state,
                chat_id,
                edit_message_id,
                token,
                &request,
                page,
                reveal_paths,
            )
            .await,
            "find page",
            chat_id,
        )
        .await;
        return true;
    }
    if data == "/libraries" || data == "tq:l" {
        let token = create_read_session(chat_id, update.from_user_id, ReadSessionKind::Libraries);
        finish_navigation(
            send_libraries(cfg, notifier, state, chat_id, edit_message_id, &token, 0).await,
            "libraries",
            chat_id,
        )
        .await;
        return true;
    }
    if let Some((token, page)) = parse_libraries_callback(data) {
        let Some(session) = read_session(token, chat_id, update.from_user_id) else {
            finish_navigation(
                send_expired_view(cfg, notifier, chat_id, edit_message_id).await,
                "expired libraries",
                chat_id,
            )
            .await;
            return true;
        };
        if session.kind != ReadSessionKind::Libraries {
            return true;
        }
        finish_navigation(
            send_libraries(cfg, notifier, state, chat_id, edit_message_id, token, page).await,
            "libraries page",
            chat_id,
        )
        .await;
        return true;
    }
    if let Some((token, revision, index)) = parse_library_detail_callback(data) {
        let Some(session) = read_session(token, chat_id, update.from_user_id) else {
            finish_navigation(
                send_expired_view(cfg, notifier, chat_id, edit_message_id).await,
                "expired library detail",
                chat_id,
            )
            .await;
            return true;
        };
        if session.kind != ReadSessionKind::Libraries {
            return true;
        }
        finish_navigation(
            send_library_detail_by_index(
                cfg,
                notifier,
                state,
                chat_id,
                edit_message_id,
                update.from_user_id,
                revision,
                index,
                reveal_paths,
            )
            .await,
            "library detail",
            chat_id,
        )
        .await;
        return true;
    }
    if let Some((token, page)) = parse_library_contents_callback(data) {
        let Some(session) = read_session(token, chat_id, update.from_user_id) else {
            finish_navigation(
                send_expired_view(cfg, notifier, chat_id, edit_message_id).await,
                "expired library contents",
                chat_id,
            )
            .await;
            return true;
        };
        let ReadSessionKind::LibraryContents { library_id } = session.kind else {
            return true;
        };
        finish_navigation(
            send_library_contents(
                cfg,
                notifier,
                state,
                chat_id,
                edit_message_id,
                token,
                &library_id,
                page,
                reveal_paths,
            )
            .await,
            "library contents",
            chat_id,
        )
        .await;
        return true;
    }
    if let Some(arguments) = command_arguments(data, "/library") {
        let request = match parse_library_request(arguments) {
            Ok(request) => request,
            Err(error) => {
                finish_navigation(
                    send_read_error(
                        cfg,
                        notifier,
                        chat_id,
                        edit_message_id,
                        l(is_zh(cfg), "INVALID LIBRARY QUERY", "媒体库参数无效"),
                        &error.to_string(),
                    )
                    .await,
                    "library input error",
                    chat_id,
                )
                .await;
                return true;
            }
        };
        match request {
            LibraryRequest::Detail(library_id) => {
                finish_navigation(
                    send_library_detail(
                        cfg,
                        notifier,
                        state,
                        chat_id,
                        edit_message_id,
                        update.from_user_id,
                        &library_id,
                        reveal_paths,
                    )
                    .await,
                    "library detail",
                    chat_id,
                )
                .await;
            }
            LibraryRequest::Contents(library_id) => {
                let token = create_read_session(
                    chat_id,
                    update.from_user_id,
                    ReadSessionKind::LibraryContents {
                        library_id: library_id.clone(),
                    },
                );
                finish_navigation(
                    send_library_contents(
                        cfg,
                        notifier,
                        state,
                        chat_id,
                        edit_message_id,
                        &token,
                        &library_id,
                        0,
                        reveal_paths,
                    )
                    .await,
                    "library contents",
                    chat_id,
                )
                .await;
            }
        }
        return true;
    }
    if let Some(document) = update.document.as_ref() {
        let zh = is_zh(cfg);
        let file_name = document.file_name.to_ascii_lowercase();
        if file_name.ends_with(".torrent") {
            if document.file_size > 10 * 1024 * 1024
                || !matches!(
                    document.mime_type.as_str(),
                    "application/x-bittorrent" | "application/octet-stream"
                )
            {
                send_input_error(
                    notifier,
                    chat_id,
                    l(
                        zh,
                        "Only a valid .torrent file up to 10 MiB is accepted.",
                        "仅接受不超过 10 MiB 的有效 .torrent 文件。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
            return mutation(
                cfg,
                client,
                notifier,
                state,
                update,
                role,
                "add_torrent",
                json!({
                    "file_id": document.file_id,
                    "file_name": document.file_name,
                    "mime_type": document.mime_type,
                    "file_size": document.file_size
                }),
            )
            .await;
        }
        if !file_name.ends_with(".txt")
            || !matches!(
                document.mime_type.as_str(),
                "text/plain" | "application/octet-stream"
            )
        {
            send_input_error(
                notifier,
                chat_id,
                l(
                    zh,
                    "Only a .txt file up to 256 KiB or a .torrent file up to 10 MiB is accepted.",
                    "仅接受 .txt（最多 256 KiB）或 .torrent（最多 10 MiB）文件。",
                ),
                zh,
            )
            .await;
            return true;
        }
        let batch = match notifier
            .download_management_document(document, 256 * 1024)
            .await
        {
            Ok(bytes) => match parse_magnet_batch(&bytes, zh) {
                Ok(batch) => batch,
                Err(error) => {
                    send_input_error(notifier, chat_id, &error.to_string(), zh).await;
                    return true;
                }
            },
            Err(error) => {
                warn!(%error, %chat_id, "download Telegram magnet batch failed");
                send_input_error(
                    notifier,
                    chat_id,
                    l(
                        zh,
                        "The file could not be read. Check its format and size, then retry.",
                        "文件读取失败，请检查格式和大小后重试。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
        };
        return mutation(
            cfg,
            client,
            notifier,
            state,
            update,
            role,
            "add_magnets",
            json!({
                "magnets": batch.magnets,
                "total": batch.total,
                "invalid": batch.invalid,
                "duplicates": batch.duplicates
            }),
        )
        .await;
    }
    if data.starts_with("magnet:?xt=") {
        return mutation(
            cfg,
            client,
            notifier,
            state,
            update,
            role,
            "add_magnet",
            json!({"magnet":data}),
        )
        .await;
    }
    if let Some(selector) = data.strip_prefix("tm:show:") {
        finish_navigation(
            send_detail(
                cfg,
                client,
                notifier,
                chat_id,
                edit_message_id,
                selector,
                role,
            )
            .await,
            "torrent detail",
            chat_id,
        )
        .await;
        return true;
    }
    for (prefix, action) in [
        ("tm:start:", "start"),
        ("tm:stop:", "stop"),
        ("tm:check:", "recheck"),
        ("tm:ann:", "reannounce"),
        ("tm:force:", "force_start"),
        ("tm:unmanage:", "unmanage"),
        ("tm:delete:", "delete"),
        ("tm:deletefiles:", "delete_files"),
    ] {
        if let Some(selector) = data.strip_prefix(prefix) {
            return mutation(
                cfg,
                client,
                notifier,
                state,
                update,
                role,
                action,
                json!({"selector":selector}),
            )
            .await;
        }
    }
    if role == TorrentRole::Proposer {
        for prefix in ["cfask:", "dupask:", "deadask:"] {
            if let Some(selector) = data.strip_prefix(prefix) {
                return mutation(
                    cfg,
                    client,
                    notifier,
                    state,
                    update,
                    role,
                    "delete_files",
                    json!({"selector":selector}),
                )
                .await;
            }
        }
        return true;
    }
    if role == TorrentRole::Reader {
        return true;
    }
    // Authorized management messages are consumed. Unknown callback data may belong to the
    // existing codec/duplicate/dead notification workflow and must continue to its parser.
    update.is_message
}
#[allow(clippy::too_many_arguments)]
async fn mutation(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    state: &StateStore,
    update: &CallbackAction,
    role: TorrentRole,
    action: &str,
    payload: Value,
) -> bool {
    let chat_id = update.chat_id.parse::<i64>().unwrap_or_default();
    let zh = is_zh(cfg);
    if role != TorrentRole::Reader && cfg.require_mutation("Telegram torrent mutation").is_err() {
        respond_mutation(
            notifier,
            update,
            false,
            l(zh, "MUTATION DISABLED", "修改已禁用"),
            l(
                zh,
                "This change is disabled by the current safety mode.",
                "当前安全模式禁止此项修改。",
            ),
            zh,
        )
        .await;
        return true;
    }
    match role {
        TorrentRole::Reader => {
            respond_mutation(
                notifier,
                update,
                false,
                l(zh, "READ ONLY", "只读"),
                l(zh, "Readers have read-only access.", "只读者只能查看信息。"),
                zh,
            )
            .await;
        }
        TorrentRole::Proposer => {
            let payload = match prepare_proposal_payload(cfg, client, state, action, payload).await
            {
                Ok(payload) => payload,
                Err(error) => {
                    respond_mutation(
                        notifier,
                        update,
                        false,
                        l(zh, "REQUEST REJECTED", "请求被拒绝"),
                        &localized_safety_error(zh, &error),
                        zh,
                    )
                    .await;
                    return true;
                }
            };
            match state.create_telegram_proposal(
                chat_id,
                update.from_user_id,
                action,
                &payload,
                3600,
            ) {
                Ok(id) => {
                    let summary = proposal_summary(action, &payload, zh);
                    let html = format!(
                        "<b>QB / {}</b>\n<code>● {}</code>\n\n<b>{}</b>\n{}  <code>{}</code>\n{}  <code>{chat_id}</code>\n{}  <code>{}</code>\n{}  <code>{}</code>\n\n<i>{}</i>",
                        l(zh, "CHANGE REQUEST", "变更请求"),
                        l(zh, "AWAITING ADMIN · 60 MIN", "等待管理员 · 60 分钟"),
                        l(zh, "A member proposed a change", "成员提交了一项变更"),
                        l(zh, "Requester", "请求人"),
                        update.from_user_id,
                        l(zh, "Group", "群组"),
                        l(zh, "Action", "操作"),
                        escape(action_label(action, zh)),
                        l(zh, "Target", "目标"),
                        escape(&summary),
                        l(zh, "Approval revalidates identity, tags, path, and archive ownership.", "批准时会重新核验身份、标签、路径与归档任务。"),
                    );
                    let keyboard = json!({"inline_keyboard":[[
                        {"text":l(zh, "Approve", "批准"),"callback_data":format!("tmp:a:{id}")},
                        {"text":l(zh, "Deny", "拒绝"),"callback_data":format!("tmp:d:{id}")}
                    ]]});
                    let _ = notifier
                        .send_management_html(notifier.admin_user_id(), &html, Some(keyboard))
                        .await;
                    respond_mutation(
                        notifier,
                        update,
                        true,
                        l(zh, "AWAITING ADMIN", "等待管理员"),
                        l(
                            zh,
                            "The proposal was sent to the Admin and expires in one hour.",
                            "提案已发送给管理员，有效期一小时。",
                        ),
                        zh,
                    )
                    .await;
                }
                Err(error) => {
                    warn!(%error, "create Telegram proposal failed");
                    respond_mutation(
                        notifier,
                        update,
                        false,
                        l(zh, "REQUEST REJECTED", "请求被拒绝"),
                        &localized_safety_error(zh, &error),
                        zh,
                    )
                    .await;
                }
            }
        }
        TorrentRole::Admin => {
            if action == "delete_files" {
                let payload =
                    match prepare_proposal_payload(cfg, client, state, action, payload).await {
                        Ok(payload) => payload,
                        Err(error) => {
                            respond_mutation(
                                notifier,
                                update,
                                false,
                                l(zh, "REQUEST REJECTED", "请求被拒绝"),
                                &localized_safety_error(zh, &error),
                                zh,
                            )
                            .await;
                            return true;
                        }
                    };
                if let Ok(id) = state.create_telegram_proposal(
                    chat_id,
                    update.from_user_id,
                    action,
                    &payload,
                    3600,
                ) {
                    if state
                        .transition_telegram_proposal(&id, "pending_admin", "approved")
                        .ok()
                        != Some(true)
                        || state.arm_telegram_proposal_final(&id).ok() != Some(true)
                    {
                        respond_mutation(
                            notifier,
                            update,
                            false,
                            l(zh, "FAILED", "失败"),
                            l(
                                zh,
                                "Execution ownership could not be acquired; no qBittorrent write was made.",
                                "无法取得执行权；未执行任何 qBittorrent 写入。",
                            ),
                            zh,
                        )
                        .await;
                        return true;
                    }
                    let keyboard = json!({"inline_keyboard":[[
                        {"text":l(zh, "Confirm task and data deletion", "确认删除任务和数据"),"callback_data":format!("tmp:f:{id}")}
                    ],[
                        {"text":l(zh, "Cancel", "取消"),"callback_data":format!("tmp:d:{id}")}
                    ]]});
                    let html = format!(
                        "<b>QB / {}</b>\n<code>× {}</code>\n\n<b>{}</b>\n{}",
                        l(zh, "DANGER ZONE", "危险操作"),
                        l(zh, "FINAL CONFIRMATION · 60 SEC", "最终确认 · 60 秒"),
                        l(zh, "Delete torrent and data", "删除任务和数据"),
                        l(zh, "Tags, path, and archive ownership will be checked live again. This cannot be undone.", "将再次实时核验标签、路径和归档状态。此操作不可撤销。"),
                    );
                    let _ = notifier
                        .send_management_html(notifier.admin_user_id(), &html, Some(keyboard))
                        .await;
                }
                return true;
            }
            let result = execute_payload(cfg, client, notifier, state, action, &payload).await;
            let (title, detail) = if result.is_ok() {
                if action == "add_magnets" {
                    let accepted = payload
                        .get("magnets")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let invalid = payload.get("invalid").and_then(Value::as_u64).unwrap_or(0);
                    let duplicates = payload
                        .get("duplicates")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    (
                        l(zh, "BATCH ACCEPTED", "批次已接受"),
                        if zh {
                            format!("已向 qBittorrent 提交 {accepted} 条；忽略无效 {invalid} 条、重复 {duplicates} 条。")
                        } else {
                            format!("Submitted {accepted} item(s) to qBittorrent; ignored {invalid} invalid and {duplicates} duplicate item(s).")
                        },
                    )
                } else if action == "add_magnet" {
                    (
                        l(zh, "TORRENT ACCEPTED", "任务已接受"),
                        l(
                            zh,
                            "The magnet was submitted to qBittorrent with the management tags.",
                            "Magnet 已提交到 qBittorrent，并附加管理标签。",
                        )
                        .to_string(),
                    )
                } else if action == "add_torrent" {
                    (
                        l(zh, "TORRENT FILE ACCEPTED", "种子文件已接受"),
                        l(zh, "The .torrent file was submitted to qBittorrent with the management tags.", ".torrent 文件已提交到 qBittorrent，并附加管理标签。").to_string(),
                    )
                } else {
                    (
                        l(zh, "COMPLETED", "已完成"),
                        l(zh, "The operation completed.", "操作已完成。").to_string(),
                    )
                }
            } else {
                (
                    l(zh, "FAILED", "失败"),
                    l(
                        zh,
                        "The operation failed. The specific reason was written to the service log.",
                        "操作失败，具体原因已写入服务日志。",
                    )
                    .to_string(),
                )
            };
            respond_mutation(notifier, update, result.is_ok(), title, &detail, zh).await;
            if let Err(error) = result {
                warn!(%error, %action, "Telegram admin operation failed");
            }
        }
    }
    true
}
