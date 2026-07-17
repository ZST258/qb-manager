use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use tracing::warn;

use crate::config::Config;
use crate::dead::now_unix;
use crate::library::CatalogStore;
use crate::notify::{CallbackAction, Notifier};
use crate::qb::QbClient;
use crate::state::{StateStore, TelegramProposal};
use crate::torrent_control::{
    execute, managed_torrents, resolve_managed, TorrentCommand, TorrentRole,
};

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
            "<b>QB / {}</b>\n<code>● {role_name}</code>\n\n<code>/menu</code>  {}\n<code>/status</code>  {}\n<code>/torrents</code>  {}\n<code>/add</code>  {}\n\n{}",
            l(zh, "HELP", "帮助"),
            if zh { "控制舱" } else { "Control deck" },
            if zh { "运行状态" } else { "Runtime status" },
            if zh { "受管任务" } else { "Managed torrents" },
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
    client: &mut QbClient,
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
    let listed = client.list_torrents().await?;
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
        let live = client
            .torrent_by_hash(expected_hash)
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
        {"text":if zh { "刷新控制舱" } else { "Refresh" },"callback_data":"tm:menu"}
    ]]});
    render_view(notifier, chat_id, message_id, &html, Some(keyboard)).await
}

async fn send_status(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    state: &StateStore,
    chat_id: i64,
    message_id: Option<i64>,
    role: TorrentRole,
) -> Result<()> {
    let torrents = managed_torrents(cfg, client.list_torrents().await?);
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
    client: &mut QbClient,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    page: usize,
) -> Result<()> {
    const PAGE_SIZE: usize = 6;
    let mut torrents = managed_torrents(cfg, client.list_torrents().await?);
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
        "<b>QB / {}</b>\n<code>● {} {} · {} {} · {}/{}</code>\n",
        l(zh, "TORRENTS", "任务列表"),
        torrents.len(),
        if zh { "受管" } else { "MANAGED" },
        active,
        if zh { "活跃" } else { "ACTIVE" },
        page + 1,
        page_count,
    );
    let mut rows = Vec::new();
    for torrent in &torrents[start..end] {
        let short = crate::qb::short_hash(&torrent.hash);
        html.push_str(&format!(
            "\n<b>{}</b>\n<code>{}  {:>5.1}%  {}</code>\n",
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
    client: &mut QbClient,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    selector: &str,
    role: TorrentRole,
) -> Result<()> {
    let torrents = client.list_torrents().await?;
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
}
