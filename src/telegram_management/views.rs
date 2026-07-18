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
            (catalog.active_library == library.id).then_some(l(zh, "DEFAULT", "默认")),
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
        l(zh, "Default archive library", "默认归档库"),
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
    let status = format!(
        "● {} · {}",
        l(zh, "ONLINE", "在线"),
        role_label(role, zh)
    );
    let html = telegram_ui::render_card(
        "◈",
        &cfg.instance.name,
        l(zh, "Control deck", "控制舱"),
        Some(&status),
        Some(l(
            zh,
            "Choose a read-only workspace or open managed torrents.",
            "选择只读工作区，或打开受管任务列表。",
        )),
        &[],
        None,
        Some(l(
            zh,
            "Every view remains inside the required-tags safety boundary.",
            "所有视图都受必需标签安全边界保护。",
        )),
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
    let status = format!("● {} · {}", l(zh, "ONLINE", "在线"), role_label(role, zh));
    let managed = torrents.len().to_string();
    let downloading = downloading.to_string();
    let seeding = seeding.to_string();
    let ready = ready.to_string();
    let down = rate(down);
    let up = rate(up);
    let lifecycle = format!("{downloading} / {seeding} / {ready}");
    let transfer = format!("{down} / {up}");
    let queue = format!("{hooks} / {archives} / {notifications}");
    let fields = [
        CardField { label: l(zh, "Managed", "受管任务"), value: &managed },
        CardField { label: l(zh, "Download / seed / ready", "下载 / 做种 / 待归档"), value: &lifecycle },
        CardField { label: l(zh, "Transfer ↓ / ↑", "传输 ↓ / ↑"), value: &transfer },
        CardField { label: l(zh, "Hooks / archives / notices", "钩子 / 归档 / 通知"), value: &queue },
    ];
    let mut html = telegram_ui::render_card(
        "⌁",
        &cfg.instance.name,
        l(zh, "Live telemetry", "实时状态"),
        Some(&status),
        None,
        &fields,
        None,
        None,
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
