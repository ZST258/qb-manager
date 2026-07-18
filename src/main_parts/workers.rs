async fn run_check_format(
    cfg: &Config,
    hash: Option<String>,
    path: Option<PathBuf>,
    name: Option<String>,
    force_notify: bool,
) -> Result<i32> {
    if !cfg.codec_check.enabled {
        bail!("codec_check.enabled is false");
    }

    let (hash_s, name_s, host_path) = if let Some(h) = hash {
        let t = daemon_torrents()
            .await?
            .into_iter()
            .find(|torrent| torrent.hash.eq_ignore_ascii_case(&h))
            .with_context(|| format!("torrent not found: {h}"))?;
        let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
        (t.hash, t.name, host)
    } else if let Some(p) = path {
        let host = cfg.map_to_host(&p);
        (
            "path".to_string(),
            name.unwrap_or_else(|| host.display().to_string()),
            host,
        )
    } else {
        bail!("provide --hash or --path");
    };

    if !host_path.exists() {
        println!("status=no_media");
        println!("path={}", host_path.display());
        println!("detail=path does not exist yet (download incomplete?)");
        return Ok(3);
    }

    let report = check_path(cfg, &host_path, &hash_s, &name_s)?;
    log_report(&report);
    println!("{}", format_report(&report));

    let mut state = CodecState::load(&cfg.codec_check.state_file);
    let notifier = Notifier::from_config(cfg);

    match report.status {
        CheckStatus::Ok => {
            // clear previous alert state if now ok
            if state.get(&report.hash).is_some() {
                state.remove(&report.hash);
                let _ = state.save(&cfg.codec_check.state_file);
            }
            Ok(0)
        }
        CheckStatus::NoMedia => Ok(3),
        CheckStatus::Incompatible => {
            let prev = state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || prev.as_deref() != Some("alerted")
                    && prev.as_deref() != Some("ignored")
                    && prev.as_deref() != Some("deleted");
            if should_notify {
                let queued = notifier
                    .notify_codec_incompatible(&report.hash, &format_telegram_alert(&report))
                    .await;
                if queued {
                    state.set(
                        &report.hash,
                        "alerted",
                        &report.name,
                        &report.content_path,
                        &bad_summary(&report),
                    );
                    state.save(&cfg.codec_check.state_file)?;
                }
            } else {
                info!(hash = %report.hash, prev = ?prev, "skip notify (already handled)");
            }
            Ok(2)
        }
    }
}

async fn handle_telegram_action(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    state: &qb_manager::state::StateStore,
    action: CallbackAction,
) {
    qb_manager::telegram_actions::handle(
        cfg,
        client,
        notifier,
        codec_state,
        dup_state,
        state,
        action,
    )
    .await;
}

async fn drain_codec_queue(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
) -> usize {
    if !cfg.codec_check.enabled {
        return 0;
    }
    let queue_path = &cfg.codec_check.queue_file;
    let lines = match qb_manager::jobs::claim_legacy_queue(queue_path) {
        Ok(lines) if !lines.is_empty() => lines,
        _ => return 0,
    };
    let mut alerted = 0usize;
    for line in lines {
        let hash = line.trim();
        if hash.is_empty() || hash == "test_hash_demo" {
            continue;
        }
        match process_codec_hash(cfg, client, notifier, codec_state, hash, false).await {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => {
                let _ = qb_manager::jobs::enqueue_event(&cfg.runtime.job_dir, hash);
                warn!(hash = %hash, error = %format!("{e:#}"), "queue codec check failed");
            }
        }
    }
    if alerted > 0 {
        info!(alerted, "codec queue processed");
    }
    alerted
}

/// Returns Ok(true) if a new incompatible alert was sent.
async fn process_codec_hash(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    hash: &str,
    force_notify: bool,
) -> Result<bool> {
    let t = match qb_manager::control::submodule_torrent(client, hash).await? {
        Some(t) => t,
        None => {
            warn!(%hash, "codec queue: torrent not found");
            return Ok(false);
        }
    };
    if t.content_path.is_empty() {
        return Ok(false);
    }
    let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
    if !host.exists() {
        info!(%hash, path = %host.display(), "codec queue: path missing (incomplete?)");
        return Ok(false);
    }
    let check_key = torrent_check_key(cfg, &t);
    if !force_notify
        && codec_state
            .get(&t.hash)
            .is_some_and(|e| e.check_key == check_key)
    {
        return Ok(false);
    }
    let report = check_path(cfg, &host, &t.hash, &t.name)?;
    log_report(&report);
    apply_codec_report(notifier, codec_state, &t, check_key, report, force_notify).await
}

async fn apply_codec_report(
    notifier: &Notifier,
    codec_state: &mut CodecState,
    torrent: &qb_manager::qb::Torrent,
    check_key: String,
    report: CheckReport,
    force_notify: bool,
) -> Result<bool> {
    match report.status {
        CheckStatus::Ok => {
            codec_state.set_checked(
                &torrent.hash,
                "ok",
                &torrent.name,
                &report.content_path,
                "",
                check_key,
            );
            Ok(false)
        }
        CheckStatus::NoMedia => {
            codec_state.set_checked(
                &torrent.hash,
                "no_media",
                &torrent.name,
                &report.content_path,
                "",
                check_key,
            );
            Ok(false)
        }
        CheckStatus::Incompatible => {
            let prev = codec_state.get(&torrent.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify {
                let queued = notifier
                    .notify_codec_incompatible(&torrent.hash, &format_telegram_alert(&report))
                    .await;
                if queued {
                    codec_state.set_checked(
                        &torrent.hash,
                        "alerted",
                        &torrent.name,
                        &report.content_path,
                        &bad_summary(&report),
                        check_key,
                    );
                }
                Ok(queued)
            } else {
                Ok(false)
            }
        }
    }
}

async fn run_check_dup(
    cfg: &Config,
    hash: Option<String>,
    name: Option<String>,
    force_notify: bool,
) -> Result<i32> {
    if !cfg.dup_check.enabled {
        bail!("dup_check.enabled is false");
    }

    let torrents = daemon_torrents().await?;
    let (hash_s, name_s, content_path) = if let Some(h) = hash {
        let t = torrents
            .iter()
            .find(|torrent| torrent.hash.eq_ignore_ascii_case(&h))
            .cloned()
            .with_context(|| format!("torrent not found: {h}"))?;
        let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
        (t.hash, t.name, host.to_string_lossy().into_owned())
    } else if let Some(n) = name {
        ("name".to_string(), n, String::new())
    } else {
        bail!("provide --hash or --name");
    };
    let library = if cfg.dup_check.check_library {
        if cfg.uses_library_catalog() {
            if !cfg.runtime.state_db.is_file() {
                bail!("library index is not initialized; run `qb lib refresh`");
            }
            let catalog = load_library_catalog(cfg)?;
            let state = qb_manager::state::StateStore::open_read_only(&cfg.runtime.state_db)?;
            let codes = duplicate_candidate_code(cfg, &name_s, &content_path)
                .into_iter()
                .collect::<Vec<_>>();
            build_targeted_cached_library_index(&catalog, &state, &codes)?
        } else {
            build_library_index(cfg)
        }
    } else {
        LibraryIndex::new()
    };
    let qb_index = build_qb_index(&torrents, "", &cfg.rules.code_strip_patterns);

    let report = check_duplicate_indexed(cfg, &hash_s, &name_s, &content_path, &library, &qb_index);
    log_dup_report(&report);
    println!("{}", format_dup_report(&report));

    let mut state = DupState::load(&cfg.dup_check.state_file);
    let notifier = Notifier::from_config(cfg);

    match report.status {
        DupStatus::Ok => Ok(0),
        DupStatus::NoCode => Ok(3),
        DupStatus::Incomplete => Ok(3),
        DupStatus::Duplicate => {
            let prev = state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify && report.hash != "name" {
                let queued = notifier
                    .notify_duplicate(
                        &report.hash,
                        &format_dup_telegram(
                            &report,
                            cfg.notify.telegram.language.eq_ignore_ascii_case("zh-cn"),
                        ),
                    )
                    .await;
                if queued {
                    state.set(
                        &report.hash,
                        "alerted",
                        report.code.as_deref().unwrap_or(""),
                        &report.name,
                        &match_summary(&report),
                    );
                    state.save(&cfg.dup_check.state_file)?;
                }
            } else if report.hash == "name" {
                // name-only CLI: notify without state key if force
                if force_notify {
                    notifier
                        .notify_duplicate(
                            "name",
                            &format_dup_telegram(
                                &report,
                                cfg.notify.telegram.language.eq_ignore_ascii_case("zh-cn"),
                            ),
                        )
                        .await;
                }
            } else {
                info!(hash = %report.hash, prev = ?prev, "dup: skip notify (already handled)");
            }
            Ok(2)
        }
    }
}

async fn drain_dup_queue(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
    torrents: &[qb_manager::qb::Torrent],
    library: &LibraryIndex,
) -> usize {
    if !cfg.dup_check.enabled {
        return 0;
    }
    let queue_path = &cfg.dup_check.queue_file;
    let lines = match qb_manager::jobs::claim_legacy_queue(queue_path) {
        Ok(lines) if !lines.is_empty() => lines,
        _ => return 0,
    };
    let mut alerted = 0usize;
    let qb_index = build_qb_index(torrents, "", &cfg.rules.code_strip_patterns);
    for line in lines {
        let hash = line.trim();
        if hash.is_empty() {
            continue;
        }
        match process_dup_hash(
            cfg, client, notifier, dup_state, torrents, library, &qb_index, hash, false,
        )
        .await
        {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => {
                let _ = qb_manager::jobs::enqueue_event(&cfg.runtime.job_dir, hash);
                warn!(hash = %hash, error = %format!("{e:#}"), "queue dup check failed");
            }
        }
    }
    if alerted > 0 {
        info!(alerted, "dup queue processed");
    }
    alerted
}

/// Returns Ok(true) if a new duplicate alert was sent.
#[allow(clippy::too_many_arguments)]
async fn process_dup_hash(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
    torrents: &[qb_manager::qb::Torrent],
    library: &LibraryIndex,
    qb_index: &std::collections::HashMap<String, Vec<(String, String)>>,
    hash: &str,
    force_notify: bool,
) -> Result<bool> {
    let t = match torrents
        .iter()
        .find(|x| x.hash.eq_ignore_ascii_case(hash) || x.hash.starts_with(hash))
        .cloned()
    {
        Some(t) => Some(t),
        None => qb_manager::control::submodule_torrent(client, hash).await?,
    };
    let Some(t) = t else {
        warn!(%hash, "dup: torrent not found");
        return Ok(false);
    };
    let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
    let report = check_duplicate_indexed(
        cfg,
        &t.hash,
        &t.name,
        &host.to_string_lossy(),
        library,
        qb_index,
    );
    log_dup_report(&report);
    match report.status {
        DupStatus::Ok | DupStatus::NoCode => {
            dup_state.mark_seen(&t.hash);
            Ok(false)
        }
        DupStatus::Incomplete => Ok(false),
        DupStatus::Duplicate => {
            dup_state.mark_seen(&t.hash);
            let prev = dup_state.get(&report.hash).map(|e| e.status.clone());
            let should_notify = force_notify
                || !matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                );
            if should_notify {
                let queued = notifier
                    .notify_duplicate(
                        &report.hash,
                        &format_dup_telegram(
                            &report,
                            cfg.notify.telegram.language.eq_ignore_ascii_case("zh-cn"),
                        ),
                    )
                    .await;
                if queued {
                    dup_state.set(
                        &report.hash,
                        "alerted",
                        report.code.as_deref().unwrap_or(""),
                        &report.name,
                        &match_summary(&report),
                    );
                }
                Ok(queued)
            } else {
                Ok(false)
            }
        }
    }
}

/// Scan for newly added torrents and run duplicate check.
/// Returns number of new duplicate alerts.
async fn scan_new_torrents_dup(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    dup_state: &mut DupState,
    torrents: &[qb_manager::qb::Torrent],
    library: &LibraryIndex,
) -> Result<usize> {
    if !cfg.dup_check.enabled || !cfg.dup_check.scan_new_in_daemon {
        return Ok(0);
    }
    let qb_index = build_qb_index(torrents, "", &cfg.rules.code_strip_patterns);

    // first run: seed seen set without alerting (avoid storm on restart)
    if !dup_state.seen_initialized() {
        let mut seeded = 0usize;
        for t in torrents
            .iter()
            .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
        {
            dup_state.mark_seen(&t.hash);
            seeded += 1;
        }
        dup_state.initialize_seen();
        info!(
            n = seeded,
            "dup: seeded seen_hashes (no alerts on first scan)"
        );
        return Ok(0);
    }

    let mut alerted = 0usize;
    for t in torrents {
        if !cfg.tags_are_managed(&t.tags) {
            continue;
        }
        if dup_state.has_seen(&t.hash) {
            continue;
        }
        match process_dup_hash(
            cfg, client, notifier, dup_state, torrents, library, &qb_index, &t.hash, false,
        )
        .await
        {
            Ok(true) => alerted += 1,
            Ok(false) => {}
            Err(e) => warn!(hash = %t.hash, error = %format!("{e:#}"), "dup new scan failed"),
        }
    }
    Ok(alerted)
}

struct CodecProbeCoordinator {
    sender: tokio::sync::mpsc::Sender<(String, String, Result<CheckReport>)>,
    receiver: tokio::sync::mpsc::Receiver<(String, String, Result<CheckReport>)>,
    pending: std::collections::HashSet<String>,
    disk_io: Arc<tokio::sync::Semaphore>,
    probe_limit: Arc<tokio::sync::Semaphore>,
}

impl CodecProbeCoordinator {
    fn new(cfg: &Config, disk_io: Arc<tokio::sync::Semaphore>) -> Self {
        let (sender, receiver) = tokio::sync::mpsc::channel(128);
        Self {
            sender,
            receiver,
            pending: std::collections::HashSet::new(),
            disk_io,
            probe_limit: Arc::new(tokio::sync::Semaphore::new(cfg.runtime.probe_concurrency)),
        }
    }

    fn drain(&mut self) -> std::collections::HashMap<String, (String, Result<CheckReport>)> {
        let mut reports = std::collections::HashMap::new();
        while let Ok((hash, key, report)) = self.receiver.try_recv() {
            self.pending.remove(&hash);
            reports.insert(hash, (key, report));
        }
        reports
    }

    fn schedule(&mut self, cfg: &Config, torrents: &[qb_manager::qb::Torrent], state: &CodecState) {
        if !cfg.codec_check.enabled {
            return;
        }
        for torrent in torrents
            .iter()
            .filter(|torrent| {
                torrent.progress >= 1.0
                    && !torrent.content_path.is_empty()
                    && cfg.tags_are_managed(&torrent.tags)
                    && (cfg.codec_check.scan_completed_in_daemon
                        || cfg.archive.enabled && is_archive_state(&torrent.state))
            })
            .filter(|torrent| {
                let key = torrent_check_key(cfg, torrent);
                !state.get(&torrent.hash).is_some_and(|entry| {
                    entry.check_key == key
                        || matches!(entry.status.as_str(), "ignored" | "deleted" | "alerted")
                })
            })
            .take(cfg.probe_batch_limit())
        {
            if !self.pending.insert(torrent.hash.clone()) {
                continue;
            }
            let cfg = cfg.clone();
            let torrent = torrent.clone();
            let sender = self.sender.clone();
            let disk_io = self.disk_io.clone();
            let probe_limit = self.probe_limit.clone();
            tokio::spawn(async move {
                let permits = async {
                    let disk = disk_io.acquire_owned().await.ok()?;
                    let probe = probe_limit.acquire_owned().await.ok()?;
                    Some((disk, probe))
                }
                .await;
                let key = torrent_check_key(&cfg, &torrent);
                let hash = torrent.hash.clone();
                let result = if let Some((_disk, _probe)) = permits {
                    let host = cfg.map_to_host(Path::new(&torrent.content_path));
                    tokio::task::spawn_blocking(move || {
                        check_path(&cfg, &host, &torrent.hash, &torrent.name)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(anyhow::anyhow!("codec probe task failed: {error}"))
                    })
                } else {
                    Err(anyhow::anyhow!("codec probe semaphore closed"))
                };
                let _ = sender.send((hash, key, result)).await;
            });
        }
    }
}

async fn probe_completed(
    cfg: &Config,
    torrents: &[qb_manager::qb::Torrent],
    state: &CodecState,
    disk_io: &Arc<tokio::sync::Semaphore>,
) -> std::collections::HashMap<String, (String, Result<CheckReport>)> {
    if !cfg.codec_check.enabled || !cfg.codec_check.scan_completed_in_daemon {
        return std::collections::HashMap::new();
    }
    let mut set = tokio::task::JoinSet::new();
    let probe_limit = Arc::new(tokio::sync::Semaphore::new(cfg.runtime.probe_concurrency));
    for torrent in torrents
        .iter()
        .filter(|torrent| {
            torrent.progress >= 1.0
                && !torrent.content_path.is_empty()
                && cfg.tags_are_managed(&torrent.tags)
        })
        .filter(|torrent| {
            let key = torrent_check_key(cfg, torrent);
            !state.get(&torrent.hash).is_some_and(|entry| {
                entry.check_key == key
                    || matches!(entry.status.as_str(), "ignored" | "deleted" | "alerted")
            })
        })
        .take(cfg.probe_batch_limit())
    {
        let key = torrent_check_key(cfg, torrent);
        let host = cfg.map_to_host(Path::new(&torrent.content_path));
        if !host.exists() {
            continue;
        }
        let cfg = cfg.clone();
        let torrent = torrent.clone();
        let permit = disk_io.clone();
        let probe_permit = probe_limit.clone();
        set.spawn(async move {
            let _permit = permit
                .acquire_owned()
                .await
                .expect("probe semaphore closed");
            let _probe_permit = probe_permit
                .acquire_owned()
                .await
                .expect("probe concurrency semaphore closed");
            let hash = torrent.hash.clone();
            let result = tokio::task::spawn_blocking(move || {
                check_path(&cfg, &host, &torrent.hash, &torrent.name)
            })
            .await
            .unwrap_or_else(|error| Err(anyhow::anyhow!("probe task failed: {error}")));
            (hash, key, result)
        });
    }
    let mut reports = std::collections::HashMap::new();
    while let Some(result) = set.join_next().await {
        if let Ok((hash, key, report)) = result {
            reports.insert(hash, (key, report));
        }
    }
    reports
}
