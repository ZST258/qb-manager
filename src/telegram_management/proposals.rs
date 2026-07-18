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
