use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use tracing::warn;
use uuid::Uuid;

use crate::config::Config;
use crate::dead::now_unix;
use crate::library::{
    is_incomplete_archive_name, path_has_incomplete_archive_component, CatalogStore,
    LibraryCatalog, LibraryKind,
};
use crate::notify::{CallbackAction, Notifier};
use crate::qb::QbClient;
use crate::search::{
    parse_search_request, search_cached_libraries, search_library, search_managed_qb, SearchHit,
    SearchRequest, SearchSource,
};
use crate::state::{StateStore, TelegramProposal};
use crate::torrent_control::{
    execute, managed_torrents, resolve_managed, TorrentCommand, TorrentRole,
};

const READ_PAGE_SIZE: usize = 6;
const READ_SESSION_TTL_SECS: i64 = 10 * 60;
const MAX_READ_SESSIONS: usize = 256;
const MAX_SEARCH_RESULTS: usize = 600;
const LIST_SECTION_DIVIDER: &str = "<code>────────────</code>";

#[derive(Debug, Clone, Copy)]
enum ListContext<'a> {
    Keyword(&'a str),
    Library(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadSessionKind {
    Find { query: String },
    Libraries,
    LibraryContents { library_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadSession {
    chat_id: i64,
    user_id: i64,
    created_at: i64,
    expires_at: i64,
    kind: ReadSessionKind,
}

#[derive(Debug, Default)]
struct ReadSessionStore {
    sessions: HashMap<String, ReadSession>,
}

impl ReadSessionStore {
    fn insert(&mut self, chat_id: i64, user_id: i64, kind: ReadSessionKind, now: i64) -> String {
        self.sessions.retain(|_, session| session.expires_at > now);
        while self.sessions.len() >= MAX_READ_SESSIONS {
            let oldest = self
                .sessions
                .iter()
                .min_by(|(left_token, left), (right_token, right)| {
                    left.created_at
                        .cmp(&right.created_at)
                        .then_with(|| left_token.cmp(right_token))
                })
                .map(|(token, _)| token.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.sessions.remove(&oldest);
        }
        let token = loop {
            let value = Uuid::new_v4().simple().to_string();
            let candidate = value[..16].to_string();
            if !self.sessions.contains_key(&candidate) {
                break candidate;
            }
        };
        self.sessions.insert(
            token.clone(),
            ReadSession {
                chat_id,
                user_id,
                created_at: now,
                expires_at: now.saturating_add(READ_SESSION_TTL_SECS),
                kind,
            },
        );
        token
    }

    fn get(&mut self, token: &str, chat_id: i64, user_id: i64, now: i64) -> Option<ReadSession> {
        self.sessions.retain(|_, session| session.expires_at > now);
        self.sessions
            .get(token)
            .filter(|session| session.chat_id == chat_id && session.user_id == user_id)
            .cloned()
    }
}

static READ_SESSIONS: OnceLock<Mutex<ReadSessionStore>> = OnceLock::new();

fn create_read_session(chat_id: i64, user_id: i64, kind: ReadSessionKind) -> String {
    let sessions = READ_SESSIONS.get_or_init(|| Mutex::new(ReadSessionStore::default()));
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(chat_id, user_id, kind, now_unix())
}

fn read_session(token: &str, chat_id: i64, user_id: i64) -> Option<ReadSession> {
    let sessions = READ_SESSIONS.get_or_init(|| Mutex::new(ReadSessionStore::default()));
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(token, chat_id, user_id, now_unix())
}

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

fn action_label(action: &str, zh: bool) -> &'static str {
    let (english, chinese) = match action {
        "start" => ("Start torrent", "启动任务"),
        "stop" => ("Stop torrent", "停止任务"),
        "recheck" => ("Recheck torrent", "重新校验任务"),
        "reannounce" => ("Reannounce torrent", "重新汇报任务"),
        "force_start" => ("Force start", "强制启动"),
        "unmanage" => ("Remove management tags", "移除管理标签"),
        "delete" => ("Delete torrent task", "删除任务"),
        "delete_files" => ("Delete torrent and data", "删除任务和数据"),
        "add_magnet" => ("Add magnet", "添加 Magnet"),
        "add_magnets" => ("Add magnet batch", "批量添加 Magnet"),
        "add_torrent" => ("Add torrent file", "添加种子文件"),
        _ => ("Torrent mutation", "任务修改"),
    };
    l(zh, english, chinese)
}

fn proposal_summary(action: &str, payload: &Value, zh: bool) -> String {
    if matches!(action, "add_magnet" | "add_magnets") {
        let magnets = if action == "add_magnet" {
            payload
                .get("magnet")
                .and_then(Value::as_str)
                .into_iter()
                .collect::<Vec<_>>()
        } else {
            payload
                .get("magnets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
        };
        let hashes = magnets
            .iter()
            .filter_map(|magnet| magnet_info_hash(magnet))
            .take(3)
            .collect::<Vec<_>>();
        return if hashes.is_empty() {
            if zh {
                format!("{} 条 Magnet", magnets.len())
            } else {
                format!("{} magnet(s)", magnets.len())
            }
        } else if zh {
            format!("{} 条 Magnet：{}", magnets.len(), hashes.join(", "))
        } else {
            format!("{} magnet(s): {}", magnets.len(), hashes.join(", "))
        };
    }
    if action == "add_torrent" {
        return l(zh, "1 .torrent file", "1 个 .torrent 文件").to_string();
    }
    let hash = payload
        .get("expected_hash")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = payload
        .get("expected_name")
        .and_then(Value::as_str)
        .unwrap_or("torrent");
    format!("{} · {}", crate::qb::short_hash(hash), truncate(name, 48))
}

fn magnet_info_hash(magnet: &str) -> Option<String> {
    magnet
        .split_once('?')?
        .1
        .split('&')
        .find_map(|part| part.strip_prefix("xt=urn:btih:"))
        .map(|hash| truncate(hash, 64))
}

async fn send_proposal_result(
    notifier: &Notifier,
    proposal: &TelegramProposal,
    success: bool,
    detail: &str,
    zh: bool,
) {
    let html = format!(
        "<b>QB / {}</b>\n<code>{} {}</code>\n\n{}  <code>{}</code>\n{}  <code>{}</code>\n{}  <code>{}</code>\n\n{}",
        l(zh, "REQUEST RESULT", "请求结果"),
        if success { "●" } else { "×" },
        if success {
            l(zh, "COMPLETED", "已完成")
        } else {
            l(zh, "FAILED", "失败")
        },
        l(zh, "Requester", "请求人"),
        proposal.user_id,
        l(zh, "Action", "操作"),
        escape(action_label(&proposal.action, zh)),
        l(zh, "Target", "目标"),
        escape(&proposal_summary(&proposal.action, &proposal.payload, zh)),
        escape(&truncate(detail, 700)),
    );
    let keyboard = json!({"inline_keyboard":[[
        {"text":l(zh, "Torrents", "任务列表"),"callback_data":"tm:list"}
    ],[
        {"text":l(zh, "Back", "返回"),"callback_data":"tm:menu"}
    ]]});
    if let Err(error) = notifier
        .send_management_html(proposal.group_id, &html, Some(keyboard))
        .await
    {
        warn!(%error, proposal = %proposal.id, "send Telegram proposal result failed");
    }
}

fn localized_safety_error(zh: bool, error: &anyhow::Error) -> String {
    let raw = crate::security::redact_diagnostic(&format!("{error:#}"), &[]);
    if !zh {
        return truncate(&raw, 700);
    }
    let lower = raw.to_ascii_lowercase();
    if lower.contains("maximum 10") || lower.contains("proposal limit") {
        "待审批提案已达到每个群组或用户 10 项的上限。".to_string()
    } else if lower.contains("unfinished archive") {
        "目标存在未完成的归档任务。".to_string()
    } else if lower.contains("required managed tag") || lower.contains("no longer managed") {
        "目标已不再具备全部必需管理标签。".to_string()
    } else if lower.contains("identity") || lower.contains("content path changed") {
        "目标身份或内容路径已变化。".to_string()
    } else if lower.contains("not found") || lower.contains("disappeared") {
        "目标任务已不存在。".to_string()
    } else if lower.contains("ambiguous") {
        "目标哈希前缀不唯一。".to_string()
    } else if lower.contains("mutation gate") || lower.contains("safety.mode") {
        "当前安全模式禁止修改。".to_string()
    } else if lower.contains("outside") || lower.contains("path") {
        "目标路径未通过安全边界核验。".to_string()
    } else {
        "操作未通过安全核验；具体原因已写入服务日志。".to_string()
    }
}

async fn prepare_proposal_payload(
    cfg: &Config,
    _client: &mut QbClient,
    state: &StateStore,
    action: &str,
    mut payload: Value,
) -> Result<Value> {
    if matches!(action, "add_magnet" | "add_magnets" | "add_torrent") {
        return Ok(payload);
    }
    let selector = payload
        .get("selector")
        .and_then(Value::as_str)
        .context("missing torrent selector")?;
    let listed = crate::control::current_torrents()?;
    let torrent = resolve_managed(cfg, &listed, selector)?;
    if let Some(job) = state.archive_job(&torrent.hash)? {
        if !matches!(job.state.as_str(), "completed" | "cancelled") {
            anyhow::bail!(
                "torrent has an unfinished archive job in state {}",
                job.state
            );
        }
    }
    let object = payload
        .as_object_mut()
        .context("proposal payload must be a JSON object")?;
    object.insert("selector".to_string(), json!(torrent.hash.clone()));
    object.insert("expected_hash".to_string(), json!(torrent.hash.clone()));
    object.insert("expected_added_on".to_string(), json!(torrent.added_on));
    object.insert(
        "expected_content_path".to_string(),
        json!(torrent.content_path.clone()),
    );
    object.insert(
        "expected_name".to_string(),
        json!(truncate(&torrent.name, 256)),
    );
    Ok(payload)
}

async fn respond_mutation(
    notifier: &Notifier,
    update: &CallbackAction,
    success: bool,
    title: &str,
    detail: &str,
    zh: bool,
) {
    let chat_id = update.chat_id.parse::<i64>().unwrap_or_default();
    let html = format!(
        "<b>QB / {}</b>\n<code>{} {}</code>\n\n{}",
        l(zh, "ACTION RESULT", "操作结果"),
        if success { "●" } else { "×" },
        escape(title),
        escape(&truncate(detail, 700))
    );
    let keyboard = if success {
        json!({"inline_keyboard":[[{
            "text":l(zh, "Torrents", "任务列表"),
            "callback_data":"tm:list"
        }],[{
            "text":l(zh, "Back", "返回"),
            "callback_data":"tm:menu"
        }]]})
    } else {
        json!({"inline_keyboard":[[{
            "text":l(zh, "Retry", "重试"),
            "callback_data":update.data.clone()
        }],[{
            "text":l(zh, "Back", "返回"),
            "callback_data":"tm:menu"
        }]]})
    };
    let result = if let Some(message_id) = update.message_id.filter(|_| !update.is_message) {
        notifier
            .edit_management_html(chat_id, message_id, &html, Some(keyboard))
            .await
    } else {
        notifier
            .send_management_html(chat_id, &html, Some(keyboard))
            .await
            .map(|_| ())
    };
    if let Err(error) = result {
        warn!(%error, %chat_id, "render Telegram mutation result failed");
    }
}

async fn handle_admin_callback(
    notifier: &Notifier,
    state: &StateStore,
    cfg: &Config,
    client: &mut QbClient,
    update: &CallbackAction,
) -> bool {
    let zh = is_zh(cfg);
    if let Some(rest) = update.data.strip_prefix("tmg:") {
        let parts = rest.split(':').collect::<Vec<_>>();
        if parts.len() == 3 {
            let group = parts[1].parse::<i64>().ok();
            let user = parts[2].parse::<i64>().ok();
            if let (Some(group), Some(user)) = (group, user) {
                let role = match parts[0] {
                    "r" => Some("reader"),
                    "p" => Some("proposer"),
                    _ => None,
                };
                let result =
                    state.set_telegram_group_role(group, user, role, notifier.admin_user_id());
                if result.is_ok() {
                    let _ = notifier.sync_member_commands(group, user, role).await;
                }
                respond_mutation(
                    notifier,
                    update,
                    result.is_ok(),
                    if result.is_ok() {
                        l(zh, "ACCESS UPDATED", "权限已更新")
                    } else {
                        l(zh, "ACCESS FAILED", "权限更新失败")
                    },
                    if result.is_ok() {
                        if role.is_some() {
                            l(zh, "The member role was saved.", "成员角色已保存。")
                        } else {
                            l(zh, "Access was denied and revoked.", "访问已拒绝并撤销。")
                        }
                    } else {
                        l(
                            zh,
                            "The role could not be saved; no permission changed.",
                            "角色保存失败；权限没有变化。",
                        )
                    },
                    zh,
                )
                .await;
            }
        }
        return true;
    }
    let Some(rest) = update.data.strip_prefix("tmp:") else {
        return false;
    };
    let Some((decision, id)) = rest.split_once(':') else {
        return true;
    };
    let proposal = match state.telegram_proposal(id) {
        Ok(Some(proposal)) => proposal,
        Ok(None) => {
            respond_mutation(
                notifier,
                update,
                false,
                l(zh, "REQUEST NOT FOUND", "请求不存在"),
                l(
                    zh,
                    "The proposal no longer exists; no write was made.",
                    "提案已不存在；未执行任何写入。",
                ),
                zh,
            )
            .await;
            return true;
        }
        Err(error) => {
            warn!(%error, proposal = %id, "read Telegram proposal failed");
            respond_mutation(
                notifier,
                update,
                false,
                l(zh, "REQUEST UNAVAILABLE", "请求不可用"),
                l(
                    zh,
                    "The proposal could not be read; no write was made.",
                    "无法读取提案；未执行任何写入。",
                ),
                zh,
            )
            .await;
            return true;
        }
    };
    if proposal.expires_at <= now_unix() {
        let _ = state.transition_telegram_proposal(id, &proposal.state, "expired");
        respond_mutation(
            notifier,
            update,
            false,
            l(zh, "REQUEST EXPIRED", "请求已过期"),
            l(
                zh,
                "The proposal expired; no write was made.",
                "提案已过期；未执行任何写入。",
            ),
            zh,
        )
        .await;
        return true;
    }
    if decision == "d" {
        let denied = state
            .transition_telegram_proposal(id, &proposal.state, "denied")
            .unwrap_or(false);
        respond_mutation(
            notifier,
            update,
            denied,
            if denied {
                l(zh, "REQUEST DENIED", "请求已拒绝")
            } else {
                l(zh, "ALREADY PROCESSED", "请求已处理")
            },
            if denied {
                l(
                    zh,
                    "No qBittorrent write was made.",
                    "未执行任何 qBittorrent 写入。",
                )
            } else {
                l(
                    zh,
                    "The proposal state already changed; it was not executed again.",
                    "提案状态已变化；没有重复执行。",
                )
            },
            zh,
        )
        .await;
        return true;
    }

    if proposal.user_id != notifier.admin_user_id() {
        let requester_is_still_proposer = state
            .telegram_group_role(proposal.group_id, proposal.user_id)
            .ok()
            .flatten()
            .as_deref()
            == Some("proposer");
        if !requester_is_still_proposer || !notifier.admin_is_in_group(proposal.group_id).await {
            let _ = state.transition_telegram_proposal(id, &proposal.state, "stale");
            respond_mutation(
                notifier,
                update,
                false,
                l(zh, "IDENTITY CHECK FAILED", "身份核验失败"),
                l(
                    zh,
                    "The requester role or group authority changed; no write was made.",
                    "请求人角色或群组授权已变化；未执行任何写入。",
                ),
                zh,
            )
            .await;
            return true;
        }
    }
    if let Err(error) = cfg.require_mutation("Telegram proposal approval") {
        warn!(%error, proposal = %id, "proposal blocked by mutation gate");
        respond_mutation(
            notifier,
            update,
            false,
            l(zh, "MUTATION DISABLED", "修改已禁用"),
            l(
                zh,
                "The current safety mode permits no qBittorrent writes.",
                "当前安全模式禁止 qBittorrent 写入。",
            ),
            zh,
        )
        .await;
        return true;
    }

    if decision == "f" && proposal.state == "approved" {
        match state.transition_telegram_proposal(id, "approved", "executing") {
            Ok(true) => {}
            Ok(false) => {
                respond_mutation(
                    notifier,
                    update,
                    false,
                    l(zh, "ALREADY PROCESSED", "请求已处理"),
                    l(
                        zh,
                        "Execution ownership was not acquired; the operation was not repeated.",
                        "未取得执行权；操作没有重复执行。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
            Err(error) => {
                warn!(%error, proposal = %id, "proposal execution CAS failed");
                respond_mutation(
                    notifier,
                    update,
                    false,
                    l(zh, "EXECUTION LOCK FAILED", "执行锁定失败"),
                    l(
                        zh,
                        "Execution ownership could not be acquired; no write was made.",
                        "无法取得执行权；未执行任何写入。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
        }
        let result = execute_payload(
            cfg,
            client,
            notifier,
            state,
            &proposal.action,
            &proposal.payload,
        )
        .await;
        let _ = state.transition_telegram_proposal(
            id,
            "executing",
            if result.is_ok() {
                "completed"
            } else {
                "failed"
            },
        );
        let detail = result
            .as_ref()
            .map(|_| {
                l(
                    zh,
                    "The torrent and its data were deleted.",
                    "任务及其数据已删除。",
                )
                .to_string()
            })
            .unwrap_or_else(|error| localized_safety_error(zh, error));
        respond_mutation(
            notifier,
            update,
            result.is_ok(),
            if result.is_ok() {
                l(zh, "DELETION COMPLETED", "删除已完成")
            } else {
                l(zh, "DELETION FAILED", "删除失败")
            },
            &detail,
            zh,
        )
        .await;
        send_proposal_result(notifier, &proposal, result.is_ok(), &detail, zh).await;
        return true;
    }
    if decision == "a" {
        match state.transition_telegram_proposal(id, "pending_admin", "approved") {
            Ok(true) => {}
            Ok(false) => {
                respond_mutation(
                    notifier,
                    update,
                    false,
                    l(zh, "ALREADY PROCESSED", "请求已处理"),
                    l(
                        zh,
                        "The proposal state already changed; it was not executed again.",
                        "提案状态已变化；没有重复执行。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
            Err(error) => {
                warn!(%error, proposal = %id, "proposal approval CAS failed");
                respond_mutation(
                    notifier,
                    update,
                    false,
                    l(zh, "APPROVAL LOCK FAILED", "批准锁定失败"),
                    l(
                        zh,
                        "Approval ownership could not be acquired; no write was made.",
                        "无法取得批准权；未执行任何写入。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
        }
        if proposal.action == "delete_files" {
            if state.arm_telegram_proposal_final(id).ok() != Some(true) {
                respond_mutation(
                    notifier,
                    update,
                    false,
                    l(zh, "CONFIRMATION FAILED", "确认创建失败"),
                    l(
                        zh,
                        "The final confirmation could not be armed; no write was made.",
                        "无法建立最终确认；未执行任何写入。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
            let keyboard = json!({"inline_keyboard":[[
                {"text":l(zh, "Confirm data deletion", "最终确认删除数据"),"callback_data":format!("tmp:f:{id}")}
            ],[
                {"text":l(zh, "Cancel", "取消"),"callback_data":format!("tmp:d:{id}")}
            ]]});
            let html = format!(
                "<b>QB / {}</b>\n<code>× {}</code>\n\n{}",
                l(zh, "DANGER ZONE", "危险操作"),
                l(zh, "FINAL CONFIRMATION · 60 SEC", "最终确认 · 60 秒"),
                l(
                    zh,
                    "Deleting the torrent and its data cannot be undone.",
                    "删除任务和数据不可撤销。"
                ),
            );
            let chat_id = update.chat_id.parse::<i64>().unwrap_or_default();
            let result =
                render_view(notifier, chat_id, update.message_id, &html, Some(keyboard)).await;
            log_send_error(result, "proposal final confirmation", chat_id);
            return true;
        }
        match state.transition_telegram_proposal(id, "approved", "executing") {
            Ok(true) => {}
            Ok(false) => {
                respond_mutation(
                    notifier,
                    update,
                    false,
                    l(zh, "ALREADY PROCESSED", "请求已处理"),
                    l(
                        zh,
                        "Execution ownership was not acquired; the operation was not repeated.",
                        "未取得执行权；操作没有重复执行。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
            Err(error) => {
                warn!(%error, proposal = %id, "proposal execution CAS failed");
                respond_mutation(
                    notifier,
                    update,
                    false,
                    l(zh, "EXECUTION LOCK FAILED", "执行锁定失败"),
                    l(
                        zh,
                        "Execution ownership could not be acquired; no write was made.",
                        "无法取得执行权；未执行任何写入。",
                    ),
                    zh,
                )
                .await;
                return true;
            }
        }
        let result = execute_payload(
            cfg,
            client,
            notifier,
            state,
            &proposal.action,
            &proposal.payload,
        )
        .await;
        let final_state = if result.is_ok() {
            "completed"
        } else {
            "failed"
        };
        let _ = state.transition_telegram_proposal(id, "executing", final_state);
        let detail = result
            .as_ref()
            .map(|_| {
                l(
                    zh,
                    "The approved operation completed.",
                    "批准的操作已完成。",
                )
                .to_string()
            })
            .unwrap_or_else(|error| localized_safety_error(zh, error));
        respond_mutation(
            notifier,
            update,
            result.is_ok(),
            if result.is_ok() {
                l(zh, "APPROVED AND COMPLETED", "已批准并完成")
            } else {
                l(zh, "APPROVED BUT FAILED", "批准后执行失败")
            },
            &detail,
            zh,
        )
        .await;
        send_proposal_result(notifier, &proposal, result.is_ok(), &detail, zh).await;
        return true;
    }
    respond_mutation(
        notifier,
        update,
        false,
        l(zh, "INVALID DECISION", "无效决定"),
        l(
            zh,
            "The proposal action was not recognized; no write was made.",
            "无法识别提案操作；未执行任何写入。",
        ),
        zh,
    )
    .await;
    true
}

async fn execute_payload(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    state: &StateStore,
    action: &str,
    payload: &Value,
) -> Result<()> {
    if action == "add_magnet" {
        let magnet = payload
            .get("magnet")
            .and_then(Value::as_str)
            .context("missing magnet")?;
        client
            .add_magnet(magnet, &cfg.safety.required_tags, false)
            .await?;
        return Ok(());
    }
    if action == "add_magnets" {
        let magnets = payload
            .get("magnets")
            .and_then(Value::as_array)
            .context("missing magnet batch")?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .context("invalid magnet batch entry")
            })
            .collect::<Result<Vec<_>>>()?;
        client
            .add_magnets(&magnets, &cfg.safety.required_tags, false)
            .await?;
        return Ok(());
    }
    if action == "add_torrent" {
        let document = crate::notify::TelegramDocument {
            file_id: payload
                .get("file_id")
                .and_then(Value::as_str)
                .context("missing torrent file_id")?
                .to_string(),
            file_name: payload
                .get("file_name")
                .and_then(Value::as_str)
                .context("missing torrent file name")?
                .to_string(),
            mime_type: payload
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_string(),
            file_size: payload
                .get("file_size")
                .and_then(Value::as_u64)
                .context("missing torrent file size")?,
        };
        if !document
            .file_name
            .to_ascii_lowercase()
            .ends_with(".torrent")
        {
            anyhow::bail!("invalid torrent file name");
        }
        let bytes = notifier
            .download_management_document(&document, 10 * 1024 * 1024)
            .await?;
        validate_torrent_bytes(&bytes, is_zh(cfg))?;
        client
            .add_torrent_file(bytes, &cfg.safety.required_tags, false)
            .await?;
        return Ok(());
    }
    if let Some(expected_hash) = payload.get("expected_hash").and_then(Value::as_str) {
        let live = crate::control::submodule_torrent(client, expected_hash)
            .await?
            .context("proposal target disappeared before approval")?;
        let expected_added_on = payload
            .get("expected_added_on")
            .and_then(Value::as_i64)
            .context("proposal target is missing added_on identity")?;
        let expected_content_path = payload
            .get("expected_content_path")
            .and_then(Value::as_str)
            .context("proposal target is missing path identity")?;
        if live.added_on != expected_added_on || live.content_path != expected_content_path {
            anyhow::bail!("proposal target identity or content path changed before approval");
        }
        if !cfg.tags_are_managed(&live.tags) {
            anyhow::bail!("proposal target no longer has every required managed tag");
        }
        if let Some(job) = state.archive_job(expected_hash)? {
            if !matches!(job.state.as_str(), "completed" | "cancelled") {
                anyhow::bail!("proposal target now has an unfinished archive job");
            }
        }
    }
    let selector = payload
        .get("selector")
        .and_then(Value::as_str)
        .context("missing torrent selector")?;
    let command = match action {
        "start" => TorrentCommand::Start,
        "stop" => TorrentCommand::Stop,
        "recheck" => TorrentCommand::Recheck,
        "reannounce" => TorrentCommand::Reannounce,
        "force_start" => TorrentCommand::ForceStart(true),
        "unmanage" => TorrentCommand::Unmanage,
        "delete" => TorrentCommand::Delete {
            delete_files: false,
        },
        "delete_files" => TorrentCommand::Delete { delete_files: true },
        _ => anyhow::bail!("unsupported proposal action"),
    };
    execute(cfg, client, state, selector, command).await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LibraryRequest {
    Detail(String),
    Contents(String),
}

fn may_reveal_paths(
    is_group: bool,
    role: TorrentRole,
    from_user_id: i64,
    chat_id: i64,
    admin_user_id: i64,
) -> bool {
    !is_group
        && role == TorrentRole::Admin
        && from_user_id == admin_user_id
        && chat_id == admin_user_id
}

fn command_arguments<'a>(value: &'a str, command: &str) -> Option<&'a str> {
    if value == command {
        return Some("");
    }
    let rest = value.strip_prefix(command)?;
    rest.chars()
        .next()
        .is_some_and(char::is_whitespace)
        .then(|| rest.trim())
}

fn parse_library_request(arguments: &str) -> Result<LibraryRequest> {
    let parts = arguments.split_whitespace().collect::<Vec<_>>();
    let library_id = parts
        .first()
        .copied()
        .context("usage: /library <id> [contents]")?;
    if library_id.len() > 64
        || !library_id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        bail!("library id must be a lowercase slug of at most 64 bytes");
    }
    match parts.as_slice() {
        [_] => Ok(LibraryRequest::Detail(library_id.to_string())),
        [_, command] if command.eq_ignore_ascii_case("contents") => {
            Ok(LibraryRequest::Contents(library_id.to_string()))
        }
        _ => bail!("usage: /library <id> [contents]"),
    }
}

fn parse_find_callback(value: &str) -> Option<(&str, SearchSource, usize)> {
    let mut parts = value.strip_prefix("tq:f:")?.split(':');
    let token = parts.next()?;
    let source = SearchSource::from_callback(parts.next()?)?;
    let page = parts.next()?.parse::<usize>().ok()?;
    (parts.next().is_none() && !token.is_empty()).then_some((token, source, page))
}

fn parse_libraries_callback(value: &str) -> Option<(&str, usize)> {
    let mut parts = value.strip_prefix("tq:l:")?.split(':');
    let token = parts.next()?;
    let page = parts.next()?.parse::<usize>().ok()?;
    (parts.next().is_none() && !token.is_empty()).then_some((token, page))
}

fn parse_library_detail_callback(value: &str) -> Option<(&str, u64, usize)> {
    let mut parts = value.strip_prefix("tq:d:")?.split(':');
    let token = parts.next()?;
    let revision = parts.next()?.parse::<u64>().ok()?;
    let index = parts.next()?.parse::<usize>().ok()?;
    (parts.next().is_none() && !token.is_empty()).then_some((token, revision, index))
}

fn parse_library_contents_callback(value: &str) -> Option<(&str, usize)> {
    let mut parts = value.strip_prefix("tq:c:")?.split(':');
    let token = parts.next()?;
    let page = parts.next()?.parse::<usize>().ok()?;
    (parts.next().is_none() && !token.is_empty()).then_some((token, page))
}

fn find_callback(token: &str, source: SearchSource, page: usize) -> String {
    format!("tq:f:{token}:{}:{page}", source.callback_code())
}

fn library_contents_callback(token: &str, page: usize) -> String {
    format!("tq:c:{token}:{page}")
}

fn libraries_callback(token: &str, page: usize) -> String {
    format!("tq:l:{token}:{page}")
}

fn library_detail_callback(token: &str, revision: u64, index: usize) -> String {
    format!("tq:d:{token}:{revision}:{index}")
}

fn load_read_catalog(cfg: &Config) -> Result<LibraryCatalog> {
    if cfg.uses_library_catalog() {
        CatalogStore::new(&cfg.libraries.catalog_file).load_read_only(&cfg.paths.download_dir)
    } else {
        Ok(LibraryCatalog::legacy_local(
            "legacy-local",
            "Media library",
            cfg.paths.dest_dir.clone(),
        ))
    }
}

fn append_list_section_header(
    html: &mut String,
    zh: bool,
    context: Option<ListContext<'_>>,
    notice: Option<&str>,
) {
    html.push_str("\n\n");
    if let Some(context) = context {
        let (label, value) = match context {
            ListContext::Keyword(value) => (l(zh, "Keyword", "关键词"), value),
            ListContext::Library(value) => (l(zh, "Library", "媒体库"), value),
        };
        html.push_str("<b>");
        html.push_str(label);
        html.push_str(if zh { "：</b>" } else { ":</b> " });
        html.push_str("<code>");
        html.push_str(&escape_bounded(value, 180));
        html.push_str("</code>\n");
    }
    if let Some(notice) = notice {
        html.push_str("<i>");
        html.push_str(&escape_bounded(notice, 500));
        html.push_str("</i>\n");
    }
    html.push_str(LIST_SECTION_DIVIDER);
}

async fn send_find_help(
    cfg: &Config,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
) -> Result<()> {
    let zh = is_zh(cfg);
    let html = if zh {
        "<b>QB / 搜索</b>\n<code>● 只读 · 缓存优先</code>\n\n<code>/find 关键词</code>\n<code>/find --source library 关键词</code>\n<code>/find --source qb 关键词</code>\n\n媒体库结果来自 SQLite 索引缓存；qB 结果仅包含具备全部必需标签的受管任务。查询长度为 1–128 个字符。"
    } else {
        "<b>QB / FIND</b>\n<code>● READ ONLY · CACHE FIRST</code>\n\n<code>/find query</code>\n<code>/find --source library query</code>\n<code>/find --source qb query</code>\n\nLibrary results use the SQLite index cache. qB results include only managed torrents carrying every required tag. Queries must contain 1–128 characters."
    };
    render_view(
        notifier,
        chat_id,
        message_id,
        html,
        Some(json!({"inline_keyboard":[[
            {"text":l(zh, "Libraries", "媒体库"),"callback_data":"tq:l"},
            {"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}
        ]]})),
    )
    .await
}

async fn send_read_error(
    cfg: &Config,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    title: &str,
    detail: &str,
) -> Result<()> {
    let zh = is_zh(cfg);
    let html = format!(
        "<b>QB / {}</b>\n<code>× {}</code>\n\n{}",
        l(zh, "READ VIEW", "只读视图"),
        escape_bounded(title, 100),
        escape_bounded(detail, 500),
    );
    render_view(
        notifier,
        chat_id,
        message_id,
        &html,
        Some(json!({"inline_keyboard":[[
            {"text":l(zh, "Find help", "搜索帮助"),"callback_data":"tq:find-help"},
            {"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}
        ]]})),
    )
    .await
}

async fn send_expired_view(
    cfg: &Config,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
) -> Result<()> {
    let zh = is_zh(cfg);
    send_read_error(
        cfg,
        notifier,
        chat_id,
        message_id,
        l(zh, "VIEW EXPIRED", "视图已过期"),
        l(
            zh,
            "This private view expired after ten minutes. Run the command again.",
            "此专属视图已在十分钟后过期，请重新执行命令。",
        ),
    )
    .await
}

async fn send_library_missing(
    cfg: &Config,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    library_id: &str,
) -> Result<()> {
    let zh = is_zh(cfg);
    let html = format!(
        "<b>QB / {}</b>\n<code>× {}</code>\n\n{}  <code>{}</code>",
        l(zh, "LIBRARY", "媒体库"),
        l(zh, "NOT FOUND", "不存在"),
        l(zh, "Library", "媒体库"),
        escape_bounded(library_id, 80),
    );
    render_view(
        notifier,
        chat_id,
        message_id,
        &html,
        Some(json!({"inline_keyboard":[[
            {"text":l(zh, "Libraries", "媒体库列表"),"callback_data":"tq:l"},
            {"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}
        ]]})),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_find(
    cfg: &Config,
    _client: &mut QbClient,
    notifier: &Notifier,
    state: &StateStore,
    chat_id: i64,
    message_id: Option<i64>,
    token: &str,
    request: &SearchRequest,
    page: usize,
    reveal_paths: bool,
) -> Result<()> {
    let mut hits = Vec::new();
    if request.source.includes_library() {
        if cfg.uses_library_catalog() {
            let catalog = load_read_catalog(cfg)?;
            hits.extend(search_cached_libraries(
                cfg,
                &catalog,
                state,
                &request.query,
            )?);
        } else {
            hits.extend(search_library(cfg, &request.query)?);
        }
    }
    if request.source.includes_qb() {
        let torrents = crate::control::current_torrents()?;
        hits.extend(search_managed_qb(cfg, &torrents, &request.query));
    }
    let total = hits.len();
    let truncated_results = total > MAX_SEARCH_RESULTS;
    hits.truncate(MAX_SEARCH_RESULTS);
    let (page, page_count, start, end) = page_bounds(hits.len(), page, READ_PAGE_SIZE);
    let zh = is_zh(cfg);
    let source_label = match request.source {
        SearchSource::All => l(zh, "ALL", "全部"),
        SearchSource::Library => l(zh, "LIBRARY", "媒体库"),
        SearchSource::Qb => "QB",
    };
    let mut html = format!(
        "<b>QB / {}</b>\n<code>● {} · {} {} · {}/{}</code>",
        l(zh, "FIND", "搜索"),
        source_label,
        total,
        l(zh, "RESULTS", "条结果"),
        page + 1,
        page_count,
    );
    append_list_section_header(
        &mut html,
        zh,
        Some(ListContext::Keyword(&request.query)),
        truncated_results.then_some(l(
            zh,
            "Only the first 600 results are shown; narrow the query for more precision.",
            "仅显示前 600 条结果，请缩小查询范围。",
        )),
    );
    let mut rows = Vec::new();
    if hits.is_empty() {
        html.push_str(&format!(
            "\n\n<i>{}</i>",
            l(
                zh,
                "No matching cached entry or managed torrent.",
                "没有匹配的缓存条目或受管任务。"
            )
        ));
    }
    for hit in &hits[start..end] {
        html.push_str(&render_search_hit(hit, reveal_paths, zh));
        if hit.source == "qb" {
            if let Some(hash) = hit.hash.as_deref() {
                let selector = crate::qb::short_hash(hash);
                rows.push(vec![json!({
                    "text": format!("QB · {}", truncate(&hit.name, 30)),
                    "callback_data": format!("tm:show:{selector}")
                })]);
            }
        }
    }
    let mut navigation = Vec::new();
    if page > 0 {
        navigation.push(json!({
            "text":l(zh, "⬅ Previous", "⬅ 上一页"),
            "callback_data":find_callback(token, request.source, page - 1)
        }));
    }
    if page + 1 < page_count {
        navigation.push(json!({
            "text":l(zh, "Next ➡", "下一页 ➡"),
            "callback_data":find_callback(token, request.source, page + 1)
        }));
    }
    if !navigation.is_empty() {
        rows.push(navigation);
    }
    rows.push(vec![
        json!({"text":source_button(SearchSource::All, request.source, zh),"callback_data":find_callback(token, SearchSource::All, 0)}),
        json!({"text":source_button(SearchSource::Library, request.source, zh),"callback_data":find_callback(token, SearchSource::Library, 0)}),
        json!({"text":source_button(SearchSource::Qb, request.source, zh),"callback_data":find_callback(token, SearchSource::Qb, 0)}),
    ]);
    rows.push(vec![json!({
        "text":l(zh, "Control deck", "返回控制舱"),
        "callback_data":"tm:menu"
    })]);
    render_view(
        notifier,
        chat_id,
        message_id,
        &html,
        Some(json!({"inline_keyboard":rows})),
    )
    .await
}

fn source_button(source: SearchSource, selected: SearchSource, zh: bool) -> String {
    let label = match source {
        SearchSource::All => l(zh, "All", "全部"),
        SearchSource::Library => l(zh, "Library", "媒体库"),
        SearchSource::Qb => "QB",
    };
    format!("{} {label}", if source == selected { "●" } else { "○" })
}

fn render_search_hit(hit: &SearchHit, reveal_paths: bool, zh: bool) -> String {
    let mut metadata = vec![match hit.source {
        "qb" => "QB".to_string(),
        _ => l(zh, "LIBRARY", "媒体库").to_string(),
    }];
    if let Some(code) = hit.code.as_deref().filter(|code| !code.is_empty()) {
        metadata.push(escape_bounded(code, 40));
    }
    if let Some(library_id) = hit.library_id.as_deref() {
        metadata.push(escape_bounded(library_id, 70));
    }
    if hit.stale {
        metadata.push(l(zh, "STALE", "陈旧").to_string());
    }
    if hit.source == "qb" {
        if let Some(hash) = hit.hash.as_deref() {
            metadata.push(crate::qb::short_hash(hash).to_string());
        }
    }
    let mut rendered = format!(
        "\n\n<b>{}</b>\n<code>{}</code>",
        escape_bounded(&hit.name, 100),
        metadata.join(" · "),
    );
    if reveal_paths {
        if let Some(path) = hit.path.as_deref() {
            rendered.push_str(&format!("\n<code>{}</code>", escape_bounded(path, 180)));
        }
    }
    rendered
}

async fn send_libraries(
    cfg: &Config,
    notifier: &Notifier,
    state: &StateStore,
    chat_id: i64,
    message_id: Option<i64>,
    token: &str,
    page: usize,
) -> Result<()> {
    let catalog = load_read_catalog(cfg)?;
    let statuses = state
        .list_library_snapshot_statuses()?
        .into_iter()
        .map(|status| (status.library_id.clone(), status))
        .collect::<HashMap<_, _>>();
    let (page, page_count, start, end) = page_bounds(catalog.libraries.len(), page, READ_PAGE_SIZE);
    let zh = is_zh(cfg);
    let enabled = catalog
        .libraries
        .iter()
        .filter(|library| library.enabled)
        .count();
    let mut html = format!(
        "<b>QB / {}</b>\n<code>● {} {} · {} {} · {}/{}</code>",
        l(zh, "LIBRARIES", "媒体库"),
        catalog.libraries.len(),
        l(zh, "TOTAL", "总计"),
        enabled,
        l(zh, "ENABLED", "已启用"),
        page + 1,
        page_count,
    );
    append_list_section_header(&mut html, zh, None, None);
    let mut rows = Vec::new();
    if catalog.libraries.is_empty() {
        html.push_str(&format!(
            "\n\n<i>{}</i>",
            l(zh, "No library is configured.", "尚未配置媒体库。")
        ));
    }
    for (index, library) in catalog.libraries.iter().enumerate().take(end).skip(start) {
        let status = statuses.get(&library.id);
        let health = status.map_or("unknown", |status| status.health_state.as_str());
        let entries = status.map_or(0, |status| status.entry_count);
        let flags = [
            (catalog.active_library == library.id).then_some(l(zh, "ACTIVE", "当前")),
            library.enabled.then_some(l(zh, "ENABLED", "启用")),
            library.archive_enabled.then_some(l(zh, "ARCHIVE", "归档")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        html.push_str(&format!(
            "\n\n<b>{}</b>\n<code>{} · {} · {} · {} {}</code>",
            escape_bounded(&library.name, 100),
            escape_bounded(&library.id, 70),
            library_kind_label(library.kind()),
            if flags.is_empty() {
                l(zh, "DISABLED", "停用")
            } else {
                &flags
            },
            escape_bounded(health, 40),
            entries,
        ));
        rows.push(vec![json!({
            "text":truncate(&library.name, 32),
            "callback_data":library_detail_callback(token, catalog.revision, index)
        })]);
    }
    let mut navigation = Vec::new();
    if page > 0 {
        navigation.push(json!({"text":l(zh, "⬅ Previous", "⬅ 上一页"),"callback_data":libraries_callback(token, page - 1)}));
    }
    if page + 1 < page_count {
        navigation.push(json!({"text":l(zh, "Next ➡", "下一页 ➡"),"callback_data":libraries_callback(token, page + 1)}));
    }
    if !navigation.is_empty() {
        rows.push(navigation);
    }
    rows.push(vec![
        json!({"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}),
    ]);
    render_view(
        notifier,
        chat_id,
        message_id,
        &html,
        Some(json!({"inline_keyboard":rows})),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_library_detail_by_index(
    cfg: &Config,
    notifier: &Notifier,
    state: &StateStore,
    chat_id: i64,
    message_id: Option<i64>,
    user_id: i64,
    revision: u64,
    index: usize,
    reveal_paths: bool,
) -> Result<()> {
    let catalog = load_read_catalog(cfg)?;
    if catalog.revision != revision {
        return send_expired_view(cfg, notifier, chat_id, message_id).await;
    }
    let Some(library) = catalog.libraries.get(index) else {
        return send_expired_view(cfg, notifier, chat_id, message_id).await;
    };
    send_library_detail(
        cfg,
        notifier,
        state,
        chat_id,
        message_id,
        user_id,
        &library.id,
        reveal_paths,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_library_detail(
    cfg: &Config,
    notifier: &Notifier,
    state: &StateStore,
    chat_id: i64,
    message_id: Option<i64>,
    user_id: i64,
    library_id: &str,
    reveal_paths: bool,
) -> Result<()> {
    let catalog = load_read_catalog(cfg)?;
    let Some(library) = catalog.find(library_id) else {
        return send_library_missing(cfg, notifier, chat_id, message_id, library_id).await;
    };
    let status = state.library_snapshot_status(library_id)?;
    let assignments = state
        .list_torrent_library_assignments_at_epoch(catalog.assignment_epoch)?
        .into_iter()
        .filter(|assignment| assignment.library_id == library_id)
        .count();
    let capacity = fs2::total_space(library.root())
        .ok()
        .zip(fs2::available_space(library.root()).ok());
    let zh = is_zh(cfg);
    let health = status
        .as_ref()
        .map_or("unknown", |status| status.health_state.as_str());
    let index = status
        .as_ref()
        .map_or("missing", |status| status.index_state.as_str());
    let entries = status.as_ref().map_or(0, |status| status.entry_count);
    let updated = status
        .as_ref()
        .map(|status| relative_age(status.updated_at, zh))
        .unwrap_or_else(|| l(zh, "never", "从未").to_string());
    let mut html = format!(
        "<b>QB / {}</b>\n<code>● {} · {}</code>\n\n<b>{}</b>\n\n{}  <code>{}</code>\n{}  <code>{}</code>\n{}  <code>{}</code>\n{}  <code>{}</code>\n{}  <code>{}</code>\n{}  <code>{entries}</code>\n{}  <code>{assignments}</code>\n{}  <code>{}</code>",
        l(zh, "LIBRARY DETAIL", "媒体库详情"),
        escape_bounded(&library.id, 70),
        library_kind_label(library.kind()),
        escape_bounded(&library.name, 120),
        l(zh, "Active", "当前库"),
        yes_no(catalog.active_library == library.id, zh),
        l(zh, "Enabled", "已启用"),
        yes_no(library.enabled, zh),
        l(zh, "Archive", "允许归档"),
        yes_no(library.archive_enabled, zh),
        l(zh, "Health", "健康"),
        escape_bounded(health, 60),
        l(zh, "Index", "索引"),
        escape_bounded(index, 60),
        l(zh, "Entries", "条目"),
        l(zh, "Assignments", "指定任务"),
        l(zh, "Updated", "更新时间"),
        escape_bounded(&updated, 80),
    );
    match capacity {
        Some((total, free)) => html.push_str(&format!(
            "\n{}  <code>{} / {} {}</code>",
            l(zh, "Capacity", "容量"),
            size(free),
            size(total),
            l(zh, "free", "可用"),
        )),
        None => html.push_str(&format!(
            "\n{}  <code>{}</code>",
            l(zh, "Capacity", "容量"),
            l(zh, "unavailable", "不可用"),
        )),
    }
    if reveal_paths {
        html.push_str(&format!(
            "\n{}  <code>{}</code>",
            l(zh, "Path", "路径"),
            escape_bounded(&library.root().display().to_string(), 220),
        ));
    }
    let token = create_read_session(
        chat_id,
        user_id,
        ReadSessionKind::LibraryContents {
            library_id: library.id.clone(),
        },
    );
    let keyboard = json!({"inline_keyboard":[[
        {"text":l(zh, "Cached contents", "缓存内容"),"callback_data":library_contents_callback(&token, 0)},
        {"text":l(zh, "Libraries", "媒体库列表"),"callback_data":"tq:l"}
    ],[
        {"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}
    ]]});
    render_view(notifier, chat_id, message_id, &html, Some(keyboard)).await
}

#[allow(clippy::too_many_arguments)]
async fn send_library_contents(
    cfg: &Config,
    notifier: &Notifier,
    state: &StateStore,
    chat_id: i64,
    message_id: Option<i64>,
    token: &str,
    library_id: &str,
    page: usize,
    reveal_paths: bool,
) -> Result<()> {
    let catalog = load_read_catalog(cfg)?;
    let Some(library) = catalog.find(library_id) else {
        return send_library_missing(cfg, notifier, chat_id, message_id, library_id).await;
    };
    let entries = state
        .list_library_index(library_id)?
        .into_iter()
        .filter(|entry| library_entry_is_published(&entry.name, &entry.relative_path))
        .collect::<Vec<_>>();
    let status = state.library_snapshot_status(library_id)?;
    let (page, page_count, start, end) = page_bounds(entries.len(), page, READ_PAGE_SIZE);
    let zh = is_zh(cfg);
    let index_state = status
        .as_ref()
        .map_or("missing", |status| status.index_state.as_str());
    let mut html = format!(
        "<b>QB / {}</b>\n<code>● {} · {} {} · {} · {}/{}</code>",
        l(zh, "LIBRARY CONTENTS", "媒体库内容"),
        escape_bounded(&library.id, 70),
        entries.len(),
        l(zh, "CACHED", "条缓存"),
        escape_bounded(index_state, 50),
        page + 1,
        page_count,
    );
    append_list_section_header(
        &mut html,
        zh,
        Some(ListContext::Library(&library.name)),
        None,
    );
    if entries.is_empty() {
        html.push_str(&format!(
            "\n\n<i>{}</i>",
            l(
                zh,
                "The cached index is empty. Refresh the library index from the CLI.",
                "索引缓存为空，请从 CLI 刷新媒体库索引。",
            )
        ));
    }
    for entry in &entries[start..end] {
        let mut metadata = Vec::new();
        if !entry.normalized_code.is_empty() {
            metadata.push(escape_bounded(&entry.normalized_code, 40));
        }
        metadata.push(escape_bounded(&entry.entry_kind, 30));
        if let Some(bytes) = entry.size_bytes.filter(|bytes| *bytes >= 0) {
            metadata.push(size(bytes as u64));
        }
        html.push_str(&format!(
            "\n\n<b>{}</b>\n<code>{}</code>",
            escape_bounded(&entry.name, 100),
            metadata.join(" · "),
        ));
        if reveal_paths && safe_relative_path(&entry.relative_path) {
            let path = library.root().join(&entry.relative_path);
            html.push_str(&format!(
                "\n<code>{}</code>",
                escape_bounded(&path.display().to_string(), 180),
            ));
        }
    }
    let mut rows = Vec::new();
    let mut navigation = Vec::new();
    if page > 0 {
        navigation.push(json!({
            "text":l(zh, "⬅ Previous", "⬅ 上一页"),
            "callback_data":library_contents_callback(token, page - 1)
        }));
    }
    if page + 1 < page_count {
        navigation.push(json!({
            "text":l(zh, "Next ➡", "下一页 ➡"),
            "callback_data":library_contents_callback(token, page + 1)
        }));
    }
    if !navigation.is_empty() {
        rows.push(navigation);
    }
    rows.push(vec![
        json!({"text":l(zh, "Libraries", "媒体库列表"),"callback_data":"tq:l"}),
        json!({"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}),
    ]);
    render_view(
        notifier,
        chat_id,
        message_id,
        &html,
        Some(json!({"inline_keyboard":rows})),
    )
    .await
}

fn library_entry_is_published(name: &str, relative_path: &str) -> bool {
    !is_incomplete_archive_name(name)
        && !path_has_incomplete_archive_component(Path::new(relative_path))
}

fn safe_relative_path(value: &str) -> bool {
    let path = Path::new(value);
    !path.is_absolute()
        && path.components().all(|component| {
            matches!(
                component,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

fn library_kind_label(kind: LibraryKind) -> &'static str {
    match kind {
        LibraryKind::Local => "LOCAL",
        LibraryKind::RcloneMount => "RCLONE",
    }
}

fn yes_no(value: bool, zh: bool) -> &'static str {
    if value {
        l(zh, "yes", "是")
    } else {
        l(zh, "no", "否")
    }
}

fn relative_age(timestamp: i64, zh: bool) -> String {
    let seconds = now_unix().saturating_sub(timestamp).max(0);
    if seconds < 60 {
        return l(zh, "just now", "刚刚").to_string();
    }
    if seconds < 60 * 60 {
        return if zh {
            format!("{} 分钟前", seconds / 60)
        } else {
            format!("{}m ago", seconds / 60)
        };
    }
    if seconds < 24 * 60 * 60 {
        return if zh {
            format!("{} 小时前", seconds / (60 * 60))
        } else {
            format!("{}h ago", seconds / (60 * 60))
        };
    }
    if zh {
        format!("{} 天前", seconds / (24 * 60 * 60))
    } else {
        format!("{}d ago", seconds / (24 * 60 * 60))
    }
}

async fn send_menu(
    cfg: &Config,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    role: TorrentRole,
) -> Result<()> {
    let zh = is_zh(cfg);
    let html = format!(
        "<b>QB / {}</b>\n<code>● {} · {}</code>\n\n<b>{}</b>\n{}\n\n<i>{}</i>",
        l(zh, "CONTROL DECK", "控制舱"),
        l(zh, "ONLINE", "在线"),
        role_label(role, zh),
        if zh {
            "受管任务控制台"
        } else {
            "Managed torrent console"
        },
        if zh {
            "所有视图均受必需标签边界保护。"
        } else {
            "Every view is protected by the required-tags boundary."
        },
        if zh {
            "选择一个工作区开始。"
        } else {
            "Choose a workspace to begin."
        },
    );
    let keyboard = json!({"inline_keyboard":[[
        {"text":l(zh, "📋 Torrents", "📋 任务列表"),"callback_data":"tm:list"},
        {"text":if zh { "遥测状态" } else { "Telemetry" },"callback_data":"tm:status"}
    ],[
        {"text":if zh { "🔎 搜索" } else { "🔎 Find" },"callback_data":"tq:find-help"},
        {"text":if zh { "媒体库" } else { "Libraries" },"callback_data":"tq:l"}
    ],[
        {"text":if zh { "刷新控制舱" } else { "Refresh" },"callback_data":"tm:menu"}
    ]]});
    render_view(notifier, chat_id, message_id, &html, Some(keyboard)).await
}

async fn send_status(
    cfg: &Config,
    _client: &mut QbClient,
    notifier: &Notifier,
    state: &StateStore,
    chat_id: i64,
    message_id: Option<i64>,
    role: TorrentRole,
) -> Result<()> {
    let torrents = managed_torrents(cfg, crate::control::current_torrents()?);
    let downloading = torrents
        .iter()
        .filter(|torrent| torrent.progress < 1.0)
        .count();
    let seeding = torrents
        .iter()
        .filter(|torrent| torrent.progress >= 1.0 && !crate::qb::is_archive_state(&torrent.state))
        .count();
    let ready = torrents
        .iter()
        .filter(|torrent| torrent.progress >= 1.0 && crate::qb::is_archive_state(&torrent.state))
        .count();
    let down: i64 = torrents.iter().map(|torrent| torrent.dlspeed.max(0)).sum();
    let up: i64 = torrents.iter().map(|torrent| torrent.upspeed.max(0)).sum();
    let (hooks, archives, notifications) = state.counts().unwrap_or_default();
    let zh = is_zh(cfg);
    let mut html = format!(
        "<b>QB / {}</b>\n<code>● {} · {}</code>\n\n{}  <code>{}</code>\n{}  <code>{downloading}</code>\n{}  <code>{seeding}</code>\n{}  <code>{ready}</code>\n\n{}  <code>{}</code>\n{}  <code>{}</code>\n\n<b>{}</b>\n{} <code>{hooks}</code>  ·  {} <code>{archives}</code>  ·  {} <code>{notifications}</code>",
        l(zh, "LIVE TELEMETRY", "实时状态"),
        l(zh, "ONLINE", "在线"),
        role_label(role, zh),
        l(zh, "Managed torrents", "受管任务"),
        torrents.len(),
        l(zh, "Downloading", "下载中"),
        l(zh, "Seeding", "做种中"),
        l(zh, "Archive ready", "待归档"),
        l(zh, "Total download", "总下载"),
        rate(down),
        l(zh, "Total upload", "总上传"),
        rate(up),
        l(zh, "Job queue", "任务队列"),
        l(zh, "Hooks", "钩子"),
        l(zh, "Archives", "归档"),
        l(zh, "Notifications", "通知"),
    );
    if cfg.uses_library_catalog() {
        if let Ok(catalog) =
            CatalogStore::new(&cfg.libraries.catalog_file).load_read_only(&cfg.paths.download_dir)
        {
            html.push_str(&format!(
                "\n\n<b>{}</b>",
                l(zh, "Library capacity", "媒体库容量")
            ));
            for library in catalog.libraries.iter().filter(|library| library.enabled) {
                match fs2::total_space(library.root())
                    .ok()
                    .zip(fs2::available_space(library.root()).ok())
                {
                    Some((total, free)) => {
                        let used = total.saturating_sub(free);
                        let percent = if total > 0 {
                            used as f64 * 100.0 / total as f64
                        } else {
                            0.0
                        };
                        html.push_str(&format!(
                            "\n{}  <code>{percent:.1}% · {} {}</code>",
                            escape(&library.name),
                            size(free),
                            l(zh, "free", "可用")
                        ));
                    }
                    None => html.push_str(&format!(
                        "\n{}  <code>{}</code>",
                        escape(&library.name),
                        l(zh, "unavailable", "不可用")
                    )),
                }
            }
        }
    }
    render_view(notifier, chat_id, message_id, &html, Some(json!({"inline_keyboard":[[{"text":l(zh, "Open torrents", "打开任务列表"),"callback_data":"tm:list"},{"text":l(zh, "Refresh", "刷新"),"callback_data":"tm:status"}],[{"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}]]}))).await
}

async fn send_list(
    cfg: &Config,
    _client: &mut QbClient,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    page: usize,
) -> Result<()> {
    const PAGE_SIZE: usize = 6;
    let mut torrents = managed_torrents(cfg, crate::control::current_torrents()?);
    torrents.sort_by(|left, right| {
        torrent_sort_rank(left)
            .cmp(&torrent_sort_rank(right))
            .then_with(|| {
                left.name
                    .to_ascii_lowercase()
                    .cmp(&right.name.to_ascii_lowercase())
            })
            .then_with(|| left.hash.cmp(&right.hash))
    });
    let active = torrents
        .iter()
        .filter(|torrent| torrent.dlspeed > 0 || torrent.upspeed > 0)
        .count();
    let (page, page_count, start, end) = page_bounds(torrents.len(), page, PAGE_SIZE);
    let zh = is_zh(cfg);
    let mut html = format!(
        "<b>QB / {}</b>\n<code>● {} {} · {} {} · {}/{}</code>",
        l(zh, "TORRENTS", "任务列表"),
        torrents.len(),
        if zh { "受管" } else { "MANAGED" },
        active,
        if zh { "活跃" } else { "ACTIVE" },
        page + 1,
        page_count,
    );
    append_list_section_header(&mut html, zh, None, None);
    let mut rows = Vec::new();
    for torrent in &torrents[start..end] {
        let short = crate::qb::short_hash(&torrent.hash);
        html.push_str(&format!(
            "\n\n<b>{}</b>\n<code>{}  {:>5.1}%  {}</code>",
            escape(&truncate(&torrent.name, 42)),
            progress_bar(torrent.progress),
            torrent.progress * 100.0,
            status_word(&torrent.state, zh)
        ));
        rows.push(vec![json!({"text":format!("{:.0}% · {}",torrent.progress*100.0,truncate(&torrent.name,24)),"callback_data":format!("tm:show:{short}")})]);
    }
    let mut navigation = Vec::new();
    if page > 0 {
        navigation.push(json!({
            "text": if zh { "⬅ 上一页" } else { "⬅ Previous" },
            "callback_data": format!("tm:list:{}", page - 1)
        }));
    }
    if page + 1 < page_count {
        navigation.push(json!({
            "text": if zh { "下一页 ➡" } else { "Next ➡" },
            "callback_data": format!("tm:list:{}", page + 1)
        }));
    }
    if !navigation.is_empty() {
        rows.push(navigation);
    }
    rows.push(vec![
        json!({"text":if zh { "遥测状态" } else { "Telemetry" },"callback_data":"tm:status"}),
        json!({"text":if zh { "返回控制舱" } else { "Control deck" },"callback_data":"tm:menu"}),
    ]);
    render_view(
        notifier,
        chat_id,
        message_id,
        &html,
        Some(json!({"inline_keyboard":rows})),
    )
    .await
}

async fn send_detail(
    cfg: &Config,
    _client: &mut QbClient,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    selector: &str,
    role: TorrentRole,
) -> Result<()> {
    let torrents = crate::control::current_torrents()?;
    let torrent = resolve_managed(cfg, &torrents, selector)?;
    let short = crate::qb::short_hash(&torrent.hash);
    let zh = is_zh(cfg);
    let html = format!("<b>QB / {}</b>\n<code>{} · {}</code>\n\n<b>{}</b>\n<code>{}  {:>5.1}%</code>\n\n{}  <code>{}</code>\n{}  <code>{}</code>\n{}  <code>{}</code>\n{}  <code>{:.2}</code>\n{}  <code>{}</code>", l(zh, "TORRENT DETAIL", "任务详情"), short, status_word(&torrent.state, zh), escape(&truncate(&torrent.name, 180)), progress_bar(torrent.progress), torrent.progress*100.0, if zh { "状态" } else { "State" }, escape(&truncate(&torrent.state, 64)), if zh { "下载" } else { "Download" }, rate(torrent.dlspeed), if zh { "上传" } else { "Upload" }, rate(torrent.upspeed), if zh { "分享率" } else { "Ratio" }, torrent.ratio, if zh { "标签" } else { "Tags" }, escape(&truncate(&torrent.tags, 300)));
    let mut rows = vec![
        vec![
            json!({"text":l(zh, "▶️ Start", "▶️ 开始"),"callback_data":format!("tm:start:{short}")}),
            json!({"text":l(zh, "⏸ Stop", "⏸ 停止"),"callback_data":format!("tm:stop:{short}")}),
        ],
        vec![
            json!({"text":l(zh, "🔍 Recheck", "🔍 校验"),"callback_data":format!("tm:check:{short}")}),
            json!({"text":l(zh, "📡 Reannounce", "📡 汇报"),"callback_data":format!("tm:ann:{short}")}),
        ],
    ];
    if role == TorrentRole::Admin || role == TorrentRole::Proposer {
        rows.push(vec![json!({"text":if zh { "取消管理" } else { "Unmanage" },"callback_data":format!("tm:unmanage:{short}")})]);
        rows.push(vec![json!({"text":if zh { "⚠ 移除任务" } else { "⚠ Delete task" },"callback_data":format!("tm:delete:{short}")})]);
        rows.push(vec![
            json!({"text":if zh { "⚠ 删除任务和数据" } else { "⚠ Delete task and data" },"callback_data":format!("tm:deletefiles:{short}")}),
        ]);
    }
    rows.push(vec![
        json!({"text":if zh { "⬅️ 返回" } else { "⬅️ Back" },"callback_data":"tm:list"}),
    ]);
    render_view(
        notifier,
        chat_id,
        message_id,
        &html,
        Some(json!({"inline_keyboard":rows})),
    )
    .await
}

async fn render_view(
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    html: &str,
    keyboard: Option<Value>,
) -> Result<()> {
    if html.chars().count() > 3900 {
        bail!("Telegram management HTML exceeds the 3900-character safety limit");
    }
    if let Some(keyboard) = keyboard.as_ref() {
        validate_callback_lengths(keyboard)?;
    }
    if let Some(message_id) = message_id {
        notifier
            .edit_management_html(chat_id, message_id, html, keyboard)
            .await
    } else {
        notifier
            .send_management_html(chat_id, html, keyboard)
            .await
            .map(|_| ())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct MagnetBatch {
    magnets: Vec<String>,
    total: usize,
    invalid: usize,
    duplicates: usize,
}

fn parse_magnet_batch(bytes: &[u8], zh: bool) -> Result<MagnetBatch> {
    let text = std::str::from_utf8(bytes).with_context(|| {
        l(
            zh,
            "The file must use UTF-8 encoding.",
            "文件必须使用 UTF-8 编码。",
        )
    })?;
    let mut magnets = Vec::new();
    let mut seen = HashSet::new();
    let mut total = 0_usize;
    let mut invalid = 0_usize;
    let mut duplicates = 0_usize;
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        total += 1;
        if total > 200 {
            anyhow::bail!(l(
                zh,
                "A file may contain at most 200 non-empty lines.",
                "每个文件最多包含 200 行非空内容。"
            ));
        }
        if !line.starts_with("magnet:?xt=") || line.len() > 16 * 1024 {
            invalid += 1;
            continue;
        }
        if !seen.insert(line.to_string()) {
            duplicates += 1;
            continue;
        }
        magnets.push(line.to_string());
    }
    if magnets.is_empty() {
        anyhow::bail!(l(
            zh,
            "The file contains no valid magnet URI.",
            "文件中没有有效的 Magnet 链接。"
        ));
    }
    Ok(MagnetBatch {
        magnets,
        total,
        invalid,
        duplicates,
    })
}

fn validate_torrent_bytes(bytes: &[u8], zh: bool) -> Result<()> {
    if bytes.len() < 16 || bytes.len() > 10 * 1024 * 1024 {
        anyhow::bail!(l(
            zh,
            "The .torrent file is empty or exceeds 10 MiB.",
            ".torrent 文件为空或超过 10 MiB。"
        ));
    }
    if bytes.first() != Some(&b'd')
        || bytes.last() != Some(&b'e')
        || !bytes.windows(b"4:info".len()).any(|part| part == b"4:info")
    {
        anyhow::bail!(l(
            zh,
            "The file is not valid bencoded .torrent metadata.",
            "文件不是有效的 bencoded .torrent 元数据。"
        ));
    }
    Ok(())
}

async fn send_input_error(notifier: &Notifier, chat_id: i64, detail: &str, zh: bool) {
    let html = format!(
        "<b>QB / {}</b>\n<code>× {}</code>\n\n{}",
        l(zh, "ADD TORRENT", "添加任务"),
        l(zh, "INPUT REJECTED", "输入被拒绝"),
        escape(detail)
    );
    if let Err(error) = notifier
        .send_management_html(
            chat_id,
            &html,
            Some(json!({"inline_keyboard":[[{"text":l(zh, "Control deck", "返回控制舱"),"callback_data":"tm:menu"}]]})),
        )
        .await
    {
        warn!(%error, %chat_id, "send Telegram input error failed");
    }
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_bounded(value: &str, max_chars: usize) -> String {
    let mut output = String::new();
    let mut length = 0_usize;
    let mut truncated = false;
    for character in value.chars() {
        let replacement = match character {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            _ => {
                if length + 1 > max_chars {
                    truncated = true;
                    break;
                }
                output.push(character);
                length += 1;
                continue;
            }
        };
        let replacement_length = replacement.chars().count();
        if length + replacement_length > max_chars {
            truncated = true;
            break;
        }
        output.push_str(replacement);
        length += replacement_length;
    }
    if truncated && length < max_chars {
        output.push('…');
    }
    output
}

fn first_command_mention(value: &str) -> Option<&str> {
    let first = value.split_whitespace().next()?;
    if !first.starts_with('/') {
        return None;
    }
    first.split_once('@').map(|(_, mention)| mention)
}

/// Telegram appends `@BotName` to slash commands in groups. Normalize only commands addressed
/// to this bot; commands for another bot are consumed silently so bots can safely share a group.
fn normalize_bot_command<'a>(
    value: &'a str,
    bot_username: Option<&str>,
) -> Option<std::borrow::Cow<'a, str>> {
    use std::borrow::Cow;

    let Some(first) = value.split_whitespace().next() else {
        return Some(Cow::Borrowed(value));
    };
    if !first.starts_with('/') {
        return Some(Cow::Borrowed(value));
    }
    let Some((command, mention)) = first.split_once('@') else {
        return Some(Cow::Borrowed(value));
    };
    if command.len() < 2 || mention.is_empty() {
        return Some(Cow::Borrowed(value));
    }
    if !bot_username.is_some_and(|username| username.eq_ignore_ascii_case(mention)) {
        return None;
    }
    Some(Cow::Owned(format!("{command}{}", &value[first.len()..])))
}

fn log_send_error(result: Result<()>, view: &'static str, chat_id: i64) {
    if let Err(error) = result {
        warn!(%error, %chat_id, view, "Telegram management reply failed");
    }
}

async fn finish_navigation(result: Result<()>, view: &'static str, chat_id: i64) {
    log_send_error(result, view, chat_id);
    // The poller already ACKed the callback within one second. Business rendering edits the
    // original card; sending a second callback answer here would race that initial ACK.
}
fn truncate(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}
fn progress_bar(progress: f64) -> String {
    let filled = (progress.clamp(0.0, 1.0) * 10.0).round() as usize;
    format!("{}{}", "▰".repeat(filled), "▱".repeat(10 - filled))
}
fn status_word(state: &str, zh: bool) -> &'static str {
    if state.contains("error") || state.contains("missing") {
        if zh {
            "× 错误"
        } else {
            "× ERROR"
        }
    } else if state.contains("paused") || state.contains("stopped") {
        if zh {
            "Ⅱ 已停止"
        } else {
            "Ⅱ STOPPED"
        }
    } else if state.contains("DL") || state == "downloading" {
        if zh {
            "↓ 下载"
        } else {
            "↓ DOWNLOAD"
        }
    } else if state.contains("UP") || state == "uploading" {
        if zh {
            "↑ 做种"
        } else {
            "↑ SEED"
        }
    } else if zh {
        "● 活跃"
    } else {
        "● ACTIVE"
    }
}

fn torrent_sort_rank(torrent: &crate::qb::Torrent) -> u8 {
    if torrent.state.contains("error") || torrent.state.contains("missing") {
        0
    } else if torrent.progress < 1.0 || torrent.amount_left > 0 || torrent.state.contains("DL") {
        1
    } else if !crate::qb::is_archive_state(&torrent.state) {
        2
    } else {
        3
    }
}

fn page_bounds(total: usize, requested: usize, page_size: usize) -> (usize, usize, usize, usize) {
    let page_size = page_size.max(1);
    let page_count = total.div_ceil(page_size).max(1);
    let page = requested.min(page_count - 1);
    let start = page.saturating_mul(page_size);
    let end = (start + page_size).min(total);
    (page, page_count, start, end)
}

fn is_zh(cfg: &Config) -> bool {
    cfg.notify.telegram.language == "zh-cn"
}

fn l(zh: bool, english: &'static str, chinese: &'static str) -> &'static str {
    if zh {
        chinese
    } else {
        english
    }
}

fn role_label(role: TorrentRole, zh: bool) -> &'static str {
    match role {
        TorrentRole::Reader => l(zh, "READER", "只读者"),
        TorrentRole::Proposer => l(zh, "PROPOSER", "提议者"),
        TorrentRole::Admin => l(zh, "ADMIN", "管理员"),
    }
}

fn validate_callback_lengths(value: &Value) -> Result<()> {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if key == "callback_data" && value.as_str().is_some_and(|data| data.len() > 64) {
                    bail!("Telegram callback_data exceeds 64 bytes");
                }
                validate_callback_lengths(value)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                validate_callback_lengths(value)?;
            }
        }
        _ => {}
    }
    Ok(())
}
fn rate(bytes: i64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB/s", bytes as f64 / 1024.0 / 1024.0)
    } else {
        format!("{:.1} KiB/s", bytes.max(0) as f64 / 1024.0)
    }
}
fn size(bytes: u64) -> String {
    let gib = bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    if gib >= 1024.0 {
        format!("{:.1} TiB", gib / 1024.0)
    } else {
        format!("{gib:.1} GiB")
    }
}

#[allow(dead_code)]
fn _proposal_identity(proposal: &TelegramProposal) -> (i64, i64) {
    (proposal.group_id, proposal.user_id)
}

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
