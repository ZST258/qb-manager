use anyhow::{Context, Result};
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
                    let name = if update.from_username.is_empty() {
                        update.from_user_id.to_string()
                    } else {
                        format!("@{} ({})", update.from_username, update.from_user_id)
                    };
                    let html = format!(
                        "<b>QB / ACCESS REQUEST</b>\n<code>● GROUP VERIFIED</code>\n\n<b>新的访问请求</b>\n群组  <code>{chat_id}</code>\n成员  <code>{}</code>\n\n<i>选择角色；未授权前机器人在群内保持静默。</i>",
                        escape(&name)
                    );
                    let keyboard = json!({"inline_keyboard":[[
                        {"text":"设为 Reader","callback_data":format!("tmg:r:{chat_id}:{}", update.from_user_id)},
                        {"text":"设为建议者","callback_data":format!("tmg:p:{chat_id}:{}", update.from_user_id)}
                    ],[{"text":"拒绝","callback_data":format!("tmg:x:{chat_id}:{}", update.from_user_id)}]]});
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
    if matches!(data, "/start" | "/menu" | "/help") || data == "tm:menu" {
        finish_navigation(
            send_menu(notifier, chat_id, edit_message_id, role).await,
            notifier,
            update,
            "menu",
            chat_id,
        )
        .await;
        return true;
    }
    if data == "/add" {
        let html = "<b>QB / ADD TORRENT</b>\n<code>● INPUT READY</code>\n\n回复这条消息并发送：\n• 一条 <code>magnet:?xt=...</code>\n• UTF-8 <code>.txt</code>，每行一个 magnet（最多 200 条）\n• 一个或多个 <code>.torrent</code> 文件\n\n可以混合发送 .txt 与 .torrent；任务会自动带上 required tags。\n<i>建议者提交后将生成一小时审批提案。</i>";
        let _ = notifier
            .send_management_html(
                chat_id,
                html,
                Some(json!({"inline_keyboard":[[{"text":"取消","callback_data":"tm:menu"}]]})),
            )
            .await;
        return true;
    }
    if data == "/cancel" {
        let _ = notifier
            .send_management_html(
                chat_id,
                "<b>QB / INPUT</b>\n<code>○ CANCELLED</code>\n\n当前输入已取消。",
                Some(
                    json!({"inline_keyboard":[[{"text":"返回控制舱","callback_data":"tm:menu"}]]}),
                ),
            )
            .await;
        return true;
    }
    if data == "/torrents" || data == "tm:list" {
        finish_navigation(
            send_list(cfg, client, notifier, chat_id, edit_message_id).await,
            notifier,
            update,
            "torrent list",
            chat_id,
        )
        .await;
        return true;
    }
    if data == "/status" || data == "tm:status" {
        finish_navigation(
            send_status(cfg, client, notifier, state, chat_id, edit_message_id, role).await,
            notifier,
            update,
            "status",
            chat_id,
        )
        .await;
        return true;
    }
    if let Some(document) = update.document.as_ref() {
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
                    "仅接受不超过 10 MiB 的有效 .torrent 文件。",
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
                "仅接受 .txt（最多 256 KiB）或 .torrent（最多 10 MiB）文件。",
            )
            .await;
            return true;
        }
        let batch = match notifier
            .download_management_document(document, 256 * 1024)
            .await
        {
            Ok(bytes) => match parse_magnet_batch(&bytes) {
                Ok(batch) => batch,
                Err(error) => {
                    send_input_error(notifier, chat_id, &error.to_string()).await;
                    return true;
                }
            },
            Err(error) => {
                warn!(%error, %chat_id, "download Telegram magnet batch failed");
                send_input_error(notifier, chat_id, "文件读取失败，请检查格式和大小后重试。").await;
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
            notifier,
            update,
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
    match role {
        TorrentRole::Reader => {
            respond_mutation(
                notifier,
                update,
                false,
                "READ ONLY",
                "Reader 只有只读权限。",
            )
            .await;
        }
        TorrentRole::Proposer => {
            match state.create_telegram_proposal(
                chat_id,
                update.from_user_id,
                action,
                &payload,
                3600,
            ) {
                Ok(id) => {
                    let html = format!(
                        "<b>QB / CHANGE REQUEST</b>\n<code>● AWAITING ADMIN · 60 MIN</code>\n\n<b>群员建议一项修改</b>\n群组  <code>{chat_id}</code>\n成员  <code>{}</code>\n操作  <code>{}</code>\n\n<i>批准时会重新核验任务、标签与归档状态。</i>",
                        update.from_user_id, escape(action)
                    );
                    let keyboard = json!({"inline_keyboard":[[
                        {"text":"批准","callback_data":format!("tmp:a:{id}")},
                        {"text":"拒绝","callback_data":format!("tmp:d:{id}")}
                    ]]});
                    let _ = notifier
                        .send_management_html(notifier.admin_user_id(), &html, Some(keyboard))
                        .await;
                    respond_mutation(
                        notifier,
                        update,
                        true,
                        "AWAITING ADMIN",
                        "提案已发送给 Admin，有效期一小时。",
                    )
                    .await;
                }
                Err(error) => warn!(%error, "create Telegram proposal failed"),
            }
        }
        TorrentRole::Admin => {
            if action == "delete_files" {
                if let Ok(id) = state.create_telegram_proposal(
                    chat_id,
                    update.from_user_id,
                    action,
                    &payload,
                    3600,
                ) {
                    let _ = state.transition_telegram_proposal(&id, "pending_admin", "approved");
                    let _ = state.arm_telegram_proposal_final(&id);
                    let keyboard = json!({"inline_keyboard":[[
                        {"text":"确认删除任务和数据","callback_data":format!("tmp:f:{id}")},
                        {"text":"取消","callback_data":format!("tmp:d:{id}")}
                    ]]});
                    let html = "<b>QB / DANGER ZONE</b>\n<code>× FINAL CONFIRMATION · 60 SEC</code>\n\n<b>删除任务和数据</b>\n将再次实时复核标签、路径与归档状态。此操作不可撤销。";
                    let _ = notifier
                        .send_management_html(notifier.admin_user_id(), html, Some(keyboard))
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
                        "BATCH ACCEPTED",
                        format!(
                            "已向 qBittorrent 提交 {accepted} 条；忽略无效 {invalid} 条、文件内重复 {duplicates} 条。"
                        ),
                    )
                } else if action == "add_magnet" {
                    (
                        "TORRENT ACCEPTED",
                        "Magnet 已提交到 qBittorrent，并附加管理标签。".to_string(),
                    )
                } else if action == "add_torrent" {
                    (
                        "TORRENT FILE ACCEPTED",
                        ".torrent 文件已提交到 qBittorrent，并附加管理标签。".to_string(),
                    )
                } else {
                    ("COMPLETED", "操作已完成。".to_string())
                }
            } else {
                ("FAILED", "操作失败，服务日志已记录具体原因。".to_string())
            };
            respond_mutation(notifier, update, result.is_ok(), title, &detail).await;
            if let Err(error) = result {
                warn!(%error, %action, "Telegram admin operation failed");
            }
        }
    }
    true
}

async fn respond_mutation(
    notifier: &Notifier,
    update: &CallbackAction,
    success: bool,
    title: &str,
    detail: &str,
) {
    let chat_id = update.chat_id.parse::<i64>().unwrap_or_default();
    if update.is_message {
        let html = format!(
            "<b>QB / ACTION RESULT</b>\n<code>{} {}</code>\n\n{}",
            if success { "●" } else { "×" },
            escape(title),
            escape(detail)
        );
        if let Err(error) = notifier
            .send_management_html(
                chat_id,
                &html,
                Some(json!({"inline_keyboard":[[{"text":"查看 Torrent","callback_data":"tm:list"},{"text":"返回控制舱","callback_data":"tm:menu"}]]})),
            )
            .await
        {
            warn!(%error, %chat_id, "send Telegram mutation result failed");
        }
    } else if let Err(error) = notifier.answer_callback(&update.id, Some(detail)).await {
        warn!(%error, %chat_id, "answer Telegram mutation callback failed");
    }
}

async fn handle_admin_callback(
    notifier: &Notifier,
    state: &StateStore,
    cfg: &Config,
    client: &mut QbClient,
    update: &CallbackAction,
) -> bool {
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
                let _ = state.set_telegram_group_role(group, user, role, notifier.admin_user_id());
                let _ = notifier.sync_member_commands(group, user, role).await;
                let _ = notifier
                    .answer_callback(
                        &update.id,
                        Some(if role.is_some() {
                            "权限已保存"
                        } else {
                            "已拒绝并撤销权限"
                        }),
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
        _ => return true,
    };
    if proposal.expires_at <= now_unix() {
        let _ = state.transition_telegram_proposal(id, &proposal.state, "expired");
        let _ = notifier
            .answer_callback(&update.id, Some("提案已过期或已处理"))
            .await;
        return true;
    }
    if decision == "d" {
        let _ = state.transition_telegram_proposal(id, &proposal.state, "denied");
        let _ = notifier.answer_callback(&update.id, Some("已拒绝")).await;
        return true;
    }
    if decision == "f" && proposal.state == "approved" {
        let _ = state.transition_telegram_proposal(id, "approved", "executing");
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
        let _ = notifier
            .answer_callback(
                &update.id,
                Some(if result.is_ok() {
                    "数据已删除"
                } else {
                    "删除失败"
                }),
            )
            .await;
        return true;
    }
    if decision == "a"
        && state
            .transition_telegram_proposal(id, "pending_admin", "approved")
            .unwrap_or(false)
    {
        if proposal.action == "delete_files" {
            let _ = state.arm_telegram_proposal_final(id);
            let keyboard = json!({"inline_keyboard":[[
                {"text":"最终确认删除数据","callback_data":format!("tmp:f:{id}")},
                {"text":"取消","callback_data":format!("tmp:d:{id}")}
            ]]});
            let _ = notifier.send_management_html(notifier.admin_user_id(), "<b>QB / DANGER ZONE</b>\n<code>× FINAL CONFIRMATION · 60 SEC</code>\n\n删除任务和数据不可撤销。", Some(keyboard)).await;
            return true;
        }
        let _ = state.transition_telegram_proposal(id, "approved", "executing");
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
        let _ = notifier
            .answer_callback(
                &update.id,
                Some(if result.is_ok() {
                    "已批准并执行"
                } else {
                    "批准后执行失败"
                }),
            )
            .await;
        let html = format!(
            "<b>QB / REQUEST RESULT</b>\n<code>{} {}</code>\n\n操作  <code>{}</code>",
            if result.is_ok() { "●" } else { "×" },
            if result.is_ok() {
                "COMPLETED"
            } else {
                "FAILED"
            },
            escape(&proposal.action)
        );
        let _ = notifier
            .send_management_html(proposal.group_id, &html, None)
            .await;
    }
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
        validate_torrent_bytes(&bytes)?;
        client
            .add_torrent_file(bytes, &cfg.safety.required_tags, false)
            .await?;
        return Ok(());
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
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
    role: TorrentRole,
) -> Result<()> {
    let html = format!("<b>QB / CONTROL DECK</b>\n<code>● ONLINE · {role:?}</code>\n\n<b>受管任务控制台</b>\n所有视图均受 required tags 边界保护。\n\n<i>选择一个工作区开始。</i>");
    let keyboard = json!({"inline_keyboard":[[
        {"text":"📋 Torrent","callback_data":"tm:list"},
        {"text":"遥测状态","callback_data":"tm:status"}
    ],[
        {"text":"刷新控制舱","callback_data":"tm:menu"}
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
    let mut html = format!("<b>QB / LIVE TELEMETRY</b>\n<code>● ONLINE · {role:?}</code>\n\n受管任务  <code>{}</code>\n下载中  <code>{downloading}</code>\n做种中  <code>{seeding}</code>\n待归档  <code>{ready}</code>\n\n总下载  <code>{}</code>\n总上传  <code>{}</code>\n\n<b>任务队列</b>\nHook <code>{hooks}</code>  ·  归档 <code>{archives}</code>  ·  通知 <code>{notifications}</code>", torrents.len(), rate(down), rate(up));
    if cfg.uses_library_catalog() {
        if let Ok(catalog) =
            CatalogStore::new(&cfg.libraries.catalog_file).load_read_only(&cfg.paths.download_dir)
        {
            html.push_str("\n\n<b>媒体库容量</b>");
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
                            "\n{}  <code>{percent:.1}% · {} free</code>",
                            escape(&library.name),
                            size(free)
                        ));
                    }
                    None => html.push_str(&format!(
                        "\n{}  <code>unavailable</code>",
                        escape(&library.name)
                    )),
                }
            }
        }
    }
    render_view(notifier, chat_id, message_id, &html, Some(json!({"inline_keyboard":[[{"text":"打开 Torrent","callback_data":"tm:list"},{"text":"刷新","callback_data":"tm:status"}],[{"text":"返回控制舱","callback_data":"tm:menu"}]]}))).await
}

async fn send_list(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    chat_id: i64,
    message_id: Option<i64>,
) -> Result<()> {
    let torrents = managed_torrents(cfg, client.list_torrents().await?);
    let active = torrents
        .iter()
        .filter(|torrent| torrent.dlspeed > 0 || torrent.upspeed > 0)
        .count();
    let mut html = format!(
        "<b>QB / TORRENTS</b>\n<code>● {} MANAGED · {} ACTIVE</code>\n",
        torrents.len(),
        active
    );
    let mut rows = Vec::new();
    for torrent in torrents.iter().take(6) {
        let short = &torrent.hash[..12];
        html.push_str(&format!(
            "\n<b>{}</b>\n<code>{}  {:>5.1}%  {}</code>\n",
            escape(&truncate(&torrent.name, 42)),
            progress_bar(torrent.progress),
            torrent.progress * 100.0,
            status_word(&torrent.state)
        ));
        rows.push(vec![json!({"text":format!("{:.0}% · {}",torrent.progress*100.0,truncate(&torrent.name,24)),"callback_data":format!("tm:show:{short}")})]);
    }
    rows.push(vec![
        json!({"text":"遥测状态","callback_data":"tm:status"}),
        json!({"text":"返回控制舱","callback_data":"tm:menu"}),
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
    let short = &torrent.hash[..12];
    let html = format!("<b>QB / TORRENT DETAIL</b>\n<code>{} · {}</code>\n\n<b>{}</b>\n<code>{}  {:>5.1}%</code>\n\n状态  <code>{}</code>\n下载  <code>{}</code>\n上传  <code>{}</code>\n分享率  <code>{:.2}</code>\n标签  <code>{}</code>", short, status_word(&torrent.state), escape(&torrent.name), progress_bar(torrent.progress), torrent.progress*100.0, escape(&torrent.state), rate(torrent.dlspeed), rate(torrent.upspeed), torrent.ratio, escape(&torrent.tags));
    let mut rows = vec![
        vec![
            json!({"text":"▶️ 开始","callback_data":format!("tm:start:{short}")}),
            json!({"text":"⏸ 停止","callback_data":format!("tm:stop:{short}")}),
        ],
        vec![
            json!({"text":"🔍 校验","callback_data":format!("tm:check:{short}")}),
            json!({"text":"📡 汇报","callback_data":format!("tm:ann:{short}")}),
        ],
    ];
    if role == TorrentRole::Admin || role == TorrentRole::Proposer {
        rows.push(vec![
            json!({"text":"取消管理","callback_data":format!("tm:unmanage:{short}")}),
            json!({"text":"移除任务","callback_data":format!("tm:delete:{short}")}),
        ]);
        rows.push(vec![
            json!({"text":"⚠ 删除任务和数据","callback_data":format!("tm:deletefiles:{short}")}),
        ]);
    }
    rows.push(vec![json!({"text":"⬅️ 返回","callback_data":"tm:list"})]);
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

fn parse_magnet_batch(bytes: &[u8]) -> Result<MagnetBatch> {
    let text = std::str::from_utf8(bytes).context("文件必须使用 UTF-8 编码")?;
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
            anyhow::bail!("每个文件最多包含 200 行非空内容");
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
        anyhow::bail!("文件中没有有效的 magnet 链接");
    }
    Ok(MagnetBatch {
        magnets,
        total,
        invalid,
        duplicates,
    })
}

fn validate_torrent_bytes(bytes: &[u8]) -> Result<()> {
    if bytes.len() < 16 || bytes.len() > 10 * 1024 * 1024 {
        anyhow::bail!(".torrent 文件为空或超过 10 MiB");
    }
    if bytes.first() != Some(&b'd')
        || bytes.last() != Some(&b'e')
        || !bytes.windows(b"4:info".len()).any(|part| part == b"4:info")
    {
        anyhow::bail!("文件不是有效的 bencoded .torrent 元数据");
    }
    Ok(())
}

async fn send_input_error(notifier: &Notifier, chat_id: i64, detail: &str) {
    let html = format!(
        "<b>QB / ADD TORRENT</b>\n<code>× INPUT REJECTED</code>\n\n{}",
        escape(detail)
    );
    if let Err(error) = notifier
        .send_management_html(
            chat_id,
            &html,
            Some(json!({"inline_keyboard":[[{"text":"返回控制舱","callback_data":"tm:menu"}]]})),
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

async fn finish_navigation(
    result: Result<()>,
    notifier: &Notifier,
    update: &CallbackAction,
    view: &'static str,
    chat_id: i64,
) {
    log_send_error(result, view, chat_id);
    if let Err(error) = notifier.answer_callback(&update.id, None).await {
        warn!(%error, %chat_id, view, "answer Telegram navigation callback failed");
    }
}
fn truncate(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}
fn progress_bar(progress: f64) -> String {
    let filled = (progress.clamp(0.0, 1.0) * 10.0).round() as usize;
    format!("{}{}", "▰".repeat(filled), "▱".repeat(10 - filled))
}
fn status_word(state: &str) -> &'static str {
    if state.contains("error") || state.contains("missing") {
        "× ERROR"
    } else if state.contains("DL") || state == "downloading" {
        "↓ DOWNLOAD"
    } else if state.contains("UP") || state == "uploading" {
        "↑ SEED"
    } else if state.contains("paused") || state.contains("stopped") {
        "Ⅱ STOPPED"
    } else {
        "● ACTIVE"
    }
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
        assert_eq!(escape("A&B <x>"), "A&amp;B &lt;x&gt;");
        assert_eq!(status_word("stalledDL"), "↓ DOWNLOAD");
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
        let batch = parse_magnet_batch(input).unwrap();
        assert_eq!(batch.total, 4);
        assert_eq!(batch.invalid, 1);
        assert_eq!(batch.duplicates, 1);
        assert_eq!(batch.magnets.len(), 2);
    }

    #[test]
    fn torrent_file_gate_rejects_arbitrary_binary_data() {
        assert!(validate_torrent_bytes(b"not a torrent file").is_err());
        assert!(validate_torrent_bytes(b"d4:infod4:name3:fooee").is_ok());
    }
}
