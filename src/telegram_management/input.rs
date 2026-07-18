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
