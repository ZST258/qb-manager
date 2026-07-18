#[derive(Debug, Clone, PartialEq, Eq)]
struct ArchiveFailureNotification {
    hash: String,
    name: String,
    library_id: String,
    library_label: String,
    library_kind: String,
}

fn latest_archive_failure_notification(
    state: &qb_manager::state::StateStore,
) -> Result<Option<ArchiveFailureNotification>> {
    let activities = state.archive_activities(256)?;
    let latest_activity = activities.iter().max_by_key(|activity| activity.updated_at);
    let jobs = state.pending_archive_jobs()?;
    let latest_job = jobs.iter().max_by_key(|job| job.updated_at);
    let hash = match (latest_activity, latest_job) {
        (Some(activity), Some(job)) if activity.updated_at > job.updated_at => &activity.hash,
        (_, Some(job)) => &job.hash,
        (Some(activity), None) => &activity.hash,
        (None, None) => return Ok(None),
    };
    let activity = activities.iter().find(|activity| activity.hash == *hash);
    let job = state.archive_job(hash)?;
    let name = activity
        .map(|activity| activity.name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| {
            job.as_ref()
                .map(|job| job.display_name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            job.as_ref().and_then(|job| {
                Path::new(&job.destination)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
        })
        .unwrap_or_else(|| hash.clone());
    let library_id = activity
        .and_then(|activity| activity.library_id.as_deref())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .or_else(|| {
            job.as_ref()
                .map(|job| job.library_id.trim())
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let library_name = job.as_ref().and_then(|job| {
        serde_json::from_str::<serde_json::Value>(&job.target_snapshot_json)
            .ok()
            .and_then(|snapshot| {
                snapshot
                    .pointer("/library/name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
    });
    let library_label = match library_name.filter(|name| !name.trim().is_empty()) {
        Some(name) if !library_id.is_empty() => format!("{name} ({library_id})"),
        Some(name) => name,
        None => library_id.clone(),
    };
    let library_kind = job
        .as_ref()
        .map(|job| job.library_kind.trim())
        .filter(|kind| !kind.is_empty())
        .unwrap_or("unknown")
        .to_string();
    Ok(Some(ArchiveFailureNotification {
        hash: hash.clone(),
        name,
        library_id,
        library_label,
        library_kind,
    }))
}

async fn run_daemon(base_cfg: Config) -> Result<()> {
    let (mut cfg, mut applied_settings) = qb_manager::runtime_settings::load_effective(&base_cfg)?;
    let deployment_gate = Arc::new(qb_manager::deployment_gate::DeploymentIngressGate::load(
        cfg.is_observe(),
    )?);
    let ingress_policy = deployment_gate.policy();
    let startup_catalog = load_library_catalog(&cfg)?;
    info!("qb-manager starting");
    info!(endpoint = %cfg.qbittorrent.endpoint, "qBittorrent");
    info!(api_key = %cfg.api_key_preview(), "auth");
    info!(download_dir = %cfg.paths.download_dir.display(), "download_dir");
    info!(
        active_library = %startup_catalog.active_library,
        libraries = startup_catalog.libraries.len(),
        catalog_revision = startup_catalog.revision,
        "media libraries"
    );
    for library in &startup_catalog.libraries {
        info!(
            library = %library.id,
            kind = library_kind_name(library.kind()),
            path = %library.root().display(),
            active = library.id == startup_catalog.active_library,
            "media library"
        );
    }
    info!(
        min_file_size_mb = cfg.rules.min_file_size_mb,
        archive_states = "stoppedUP|pausedUP",
        "rules"
    );
    info!(
        enabled = cfg.dead_torrent.enabled,
        download_dead_after_days = cfg.dead_torrent.download_dead_after_days,
        meta_dead_after_hours = cfg.dead_torrent.meta_dead_after_hours,
        delete_files = cfg.dead_torrent.delete_files,
        audit_log = %cfg.dead_torrent.audit_log.display(),
        "dead_torrent"
    );
    info!(
        enabled = cfg.notify.enabled,
        chat_id = %cfg.notify.telegram.chat_id,
        dead = cfg.notify.events.dead_torrent,
        archive_error = cfg.notify.events.archive_error,
        poll_error = cfg.notify.events.poll_error,
        codec = cfg.notify.events.codec_incompatible,
        "notify"
    );
    info!(
        enabled = cfg.codec_check.enabled,
        scan = cfg.codec_check.scan_completed_in_daemon,
        video = ?cfg.codec_check.allowed_video_codecs,
        audio = ?cfg.codec_check.allowed_audio_codecs,
        state = %cfg.codec_check.state_file.display(),
        "codec_check"
    );
    info!(
        enabled = cfg.faststart.enabled,
        on_archive = cfg.faststart.on_archive,
        only_if_needed = cfg.faststart.only_if_needed,
        map_av = cfg.faststart.map_primary_av_only,
        fix_ts = cfg.faststart.fix_timestamps_if_needed,
        "faststart"
    );
    info!(
        enabled = cfg.dup_check.enabled,
        scan_new = cfg.dup_check.scan_new_in_daemon,
        scan_secs = cfg.dup_check.new_torrent_scan_secs,
        check_library = cfg.dup_check.check_library,
        check_qb = cfg.dup_check.check_qb,
        state = %cfg.dup_check.state_file.display(),
        "dup_check"
    );
    info!(
        enabled = cfg.skip_small_files.enabled,
        min_file_size_mb = cfg.rules.min_file_size_mb,
        "skip_small_files (download-time priority=0; archive delete kept)"
    );
    info!(
        poll_interval_secs = cfg.runtime.poll_interval_secs,
        dry_run = cfg.is_observe(),
        "daemon"
    );
    if let Some(marker) = deployment_gate.marker() {
        warn!(
            path = %deployment_gate.path().display(),
            release = %marker.release,
            commit = %marker.commit,
            created_at = marker.created_at,
            "deployment ingress gate active for process lifetime; all hook and Telegram input, notifications, outbox delivery, and stateful maintenance are suspended"
        );
    }

    let _global_instance_lock = qb_manager::state::InstanceLock::acquire_global_daemon()?;
    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let state = Arc::new(qb_manager::state::StateStore::open(&cfg.runtime.state_db)?);
    recover_runtime_state(&state, ingress_policy.stateful_maintenance)?;
    if deployment_gate.is_active() && cfg.notify.enabled {
        state.set_telegram_transport_status(&qb_manager::state::TelegramTransportStatus {
            mode: cfg.notify.telegram.update_mode.as_str().to_string(),
            receiver_state: "gated".to_string(),
            registration_state: "gated".to_string(),
            last_error: Some(
                "atomic deployment observe gate: Telegram ingress and delivery suspended"
                    .to_string(),
            ),
            updated_at: now_unix(),
            ..Default::default()
        })?;
    }
    let disk_io = Arc::new(tokio::sync::Semaphore::new(cfg.runtime.disk_io_concurrency));
    let runtime_cfg = Arc::new(RwLock::new(cfg.clone()));
    info!(
        state_db = %state.path().display(),
        lock = %_instance_lock.path().display(),
        "durable state ready"
    );
    let running = Arc::new(AtomicBool::new(true));
    {
        let flag = running.clone();
        ctrlc::set_handler(move || {
            flag.store(false, Ordering::SeqCst);
        })
        .context("install signal handler")?;
    }

    let qb_request_broker_task =
        qb_manager::qb::install_request_broker(running.clone(), &cfg.qbittorrent.broker)?;

    let control_model = qb_manager::control::QbReadModel::default();
    qb_manager::control::install_global_read_model(control_model.clone())?;
    let control_broker_task = {
        let config = runtime_cfg.clone();
        let model = control_model.clone();
        let running = running.clone();
        tokio::spawn(async move {
            qb_manager::control::run_snapshot_broker(config, model, running).await;
        })
    };
    let control_server_task = {
        let config = runtime_cfg.clone();
        let model = control_model.clone();
        let running = running.clone();
        tokio::spawn(async move {
            if let Err(error) = qb_manager::control::serve(
                PathBuf::from(qb_manager::control::DEFAULT_CONTROL_SOCKET),
                config,
                model,
                running,
            )
            .await
            {
                error!(error = %format!("{error:#}"), "control server stopped");
            }
        })
    };

    let qb_http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .context("build qBittorrent http client")?;
    let telegram_http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .context("build Telegram http client")?;
    let mut notifier = Notifier::with_client_and_state(&cfg, telegram_http, state.clone());

    let mut client = QbClient::with_client(&cfg, qb_http.clone())?;
    let initial_torrents = match control_model.wait_until_ready().await {
        Ok(torrents) => {
            info!(
                count = torrents.len(),
                "connected to daemon qBittorrent snapshot broker"
            );
            Some(torrents)
        }
        Err(error) => {
            warn!(error = %error, "initial daemon qB snapshot is unavailable; runtime will retry");
            None
        }
    };
    if notifier.is_enabled() && ingress_policy.notification_delivery {
        if let Err(error) = notifier.sync_management_commands().await {
            warn!(error = %format!("{error:#}"), "register Telegram command menu failed");
        }
        notifier.notify_startup().await;
    }

    let mut codec_state = CodecState::load(&cfg.codec_check.state_file);
    let mut dup_state = DupState::load(&cfg.dup_check.state_file);
    let mut library_cache = LibraryIndexCache::default();
    let mut codec_probes = CodecProbeCoordinator::new(&cfg, disk_io.clone());
    let skip_state_path = cfg.runtime.job_dir.join("skip-small-state.json");
    let mut skip_small_state = SkipSmallState::load(&skip_state_path);
    let mut secs_since_dup_scan: u64 = cfg.dup_check.new_torrent_scan_secs; // scan on first loop
    let mut snapshot = initial_torrents
        .map(qb_manager::snapshot::TorrentSnapshot::from_torrents)
        .unwrap_or_default();
    let automation_state_path = cfg.runtime.job_dir.join("torrent-automation-state.json");
    let mut automation_state = match qb_manager::automation::TorrentAutomationState::load(
        &automation_state_path,
    ) {
        Ok(state) => state,
        Err(error) => {
            warn!(
                path = %automation_state_path.display(),
                error = %format!("{error:#}"),
                "automation state is invalid; creating a fail-closed baseline"
            );
            if snapshot.is_authoritative() && ingress_policy.stateful_maintenance {
                let state = qb_manager::automation::TorrentAutomationState::fail_closed_baseline(
                    &snapshot.to_vec(),
                );
                state.save(&automation_state_path)?;
                state
            } else {
                warn!(
                        "automation baseline was not written because the first qBittorrent snapshot failed or deployment ingress is gated"
                    );
                qb_manager::automation::TorrentAutomationState::uninitialized()
            }
        }
    };
    if ingress_policy.stateful_maintenance
        && snapshot.is_authoritative()
        && cfg.safety.auto_tag_new_torrents
        && automation_state.prepare_enabled_baseline(&snapshot.to_vec(), &automation_state_path)?
    {
        info!("automatic tagging startup baseline created");
    }
    if snapshot.is_authoritative() && cfg.actions_enabled() {
        let live_hashes = snapshot
            .values()
            .map(|torrent| torrent.hash.clone())
            .collect();
        let resumed = qb_manager::jobs::resume_archives(&cfg, &live_hashes)?;
        if resumed > 0 {
            info!(resumed, "recovered legacy archive jobs");
        }
    }

    if ingress_policy.hook_inbox_and_legacy_queues
        && cfg.hooks.finished.enabled
        && !cfg.is_strict_dry_run()
    {
        qb_manager::hooks::ensure_inbox_with_access(
            &cfg.hooks.finished.inbox_dir,
            cfg.hooks.finished.access,
        )?;
    }
    let (hook_wake_tx, mut hook_wake_rx) = tokio::sync::mpsc::channel(1);
    let _hook_watcher = if ingress_policy.hook_inbox_and_legacy_queues && cfg.hooks.finished.enabled
    {
        match qb_manager::hooks::HookWatcher::start(&cfg.hooks.finished.inbox_dir, hook_wake_tx) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                warn!(error = %error, "hook file watcher unavailable; timer fallback remains active");
                None
            }
        }
    } else {
        None
    };

    let (archive_wake_tx, mut archive_wake_rx) = tokio::sync::mpsc::channel(1);
    let archive_worker = {
        let worker_cfg = runtime_cfg.clone();
        let worker_running = running.clone();
        let worker_state_path = cfg.runtime.state_db.clone();
        let worker_state = state.clone();
        let worker_disk_io = disk_io.clone();
        let worker_notifier = notifier.clone();
        tokio::spawn(async move {
            let mut fallback = tokio::time::interval(Duration::from_secs(30));
            fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while worker_running.load(Ordering::SeqCst) {
                tokio::select! {
                    _ = fallback.tick() => {}
                    message = archive_wake_rx.recv() => {
                        if message.is_none() {
                            break;
                        }
                    }
                }
                while worker_running.load(Ordering::SeqCst) {
                    let current_cfg = worker_cfg
                        .read()
                        .map(|cfg| cfg.clone())
                        .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
                    if !current_cfg.actions_enabled() {
                        break;
                    }
                    let permit = match worker_disk_io.clone().acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => return,
                    };
                    let started = tokio::time::Instant::now();
                    let result = qb_manager::archive::process_next_archive_job(
                        &current_cfg,
                        &worker_state_path,
                    )
                    .await;
                    drop(permit);
                    match result {
                        Ok(qb_manager::archive::ArchiveWorkerStep::Completed(outcome)) => {
                            info!(
                                hash = %outcome.hash,
                                worker_ms = started.elapsed().as_millis() as u64,
                                destination = %outcome.destination.display(),
                                "single archive worker completed a transaction"
                            );
                            worker_notifier
                                .notify_archive_success_in_library(
                                    &outcome.hash,
                                    &outcome.name,
                                    &outcome.destination.display().to_string(),
                                    &format!("{} ({})", outcome.library.name, outcome.library.id),
                                    library_kind_name(outcome.library.kind()),
                                    if outcome.library.kind() == LibraryKind::RcloneMount {
                                        "remote marker + size manifest"
                                    } else {
                                        "filesystem commit + layout"
                                    },
                                )
                                .await;
                        }
                        Ok(qb_manager::archive::ArchiveWorkerStep::Advanced { hash, phase }) => {
                            info!(%hash, %phase, "archive worker reached a durable phase boundary");
                        }
                        Ok(qb_manager::archive::ArchiveWorkerStep::Idle) => {
                            if !worker_running.load(Ordering::SeqCst) {
                                break;
                            }
                            let permit = match worker_disk_io.clone().acquire_owned().await {
                                Ok(permit) => permit,
                                Err(_) => return,
                            };
                            if let Err(error) = refresh_due_library_indexes(&current_cfg).await {
                                warn!(error = %format!("{error:#}"), "background library index refresh failed");
                            }
                            drop(permit);
                            break;
                        }
                        Err(error) => {
                            let message = format!("{error:#}");
                            warn!(
                                error = %message,
                                worker_ms = started.elapsed().as_millis() as u64,
                                "single archive worker stopped at a durable phase boundary"
                            );
                            let route_changed = error
                                .downcast_ref::<qb_manager::archive::ArchiveRouteChanged>();
                            match (route_changed, latest_archive_failure_notification(&worker_state)) {
                                (Some(changed), Ok(Some(context))) => {
                                    let tags = qbm_tags_for_notice(&changed.tags).join(", ");
                                    worker_notifier
                                        .notify_archive_route_anomaly(
                                            &context.hash,
                                            &context.name,
                                            "Route changed before detach",
                                            "detach 前路由发生变化",
                                            if tags.is_empty() { "(removed)" } else { &tags },
                                            "The final live route inputs or catalog no longer match the planned media library.",
                                            "最终实时路由输入或媒体库目录已与计划中的目标不一致。",
                                            true,
                                        )
                                        .await;
                                }
                                (None, Ok(Some(context))) if !context.library_id.is_empty() => {
                                    worker_notifier
                                        .notify_archive_error_in_library(
                                            &context.hash,
                                            &context.name,
                                            &context.library_label,
                                            &context.library_kind,
                                            &message,
                                        )
                                        .await;
                                }
                                (None, Ok(Some(context))) => {
                                    worker_notifier
                                        .notify_archive_error(
                                            &context.hash,
                                            &context.name,
                                            &message,
                                        )
                                        .await;
                                }
                                (_, Ok(None)) => warn!(
                                    "archive failure notification omitted because no durable job context was available"
                                ),
                                (_, Err(context_error)) => warn!(
                                    error = %format!("{context_error:#}"),
                                    "archive failure notification context could not be loaded"
                                ),
                            }
                            break;
                        }
                    }
                }
            }
        })
    };

    let callback_cfg = runtime_cfg.clone();
    let (telegram_wake_tx, mut telegram_wake_rx) = tokio::sync::mpsc::channel::<()>(1);
    let _ = telegram_wake_tx.try_send(());
    let callback_task = if notifier.is_enabled() && ingress_policy.telegram_executor {
        let executor_notifier = notifier.clone();
        let executor_state = state.clone();
        let executor_cfg = callback_cfg.clone();
        let executor_http = qb_http.clone();
        let executor_running = running.clone();
        Some(tokio::spawn(async move {
            let initial = executor_cfg
                .read()
                .map(|cfg| cfg.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
            let mut executor_codec_state = CodecState::load(&initial.codec_check.state_file);
            let mut executor_dup_state = DupState::load(&initial.dup_check.state_file);
            while executor_running.load(Ordering::SeqCst) {
                tokio::select! {
                    value = telegram_wake_rx.recv() => {
                        if value.is_none() { break; }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                while let Ok(Some(update)) = executor_state.claim_next_telegram_update() {
                    let action = match qb_manager::telegram_webhook::decode_action(&update.action) {
                        Ok(action) => action,
                        Err(error) => {
                            let _ = executor_state.fail_telegram_update(
                                &update,
                                &format!("{error:#}"),
                                false,
                            );
                            continue;
                        }
                    };
                    let current_cfg = executor_cfg
                        .read()
                        .map(|cfg| cfg.clone())
                        .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
                    let mut executor_client = match QbClient::with_client(
                        &current_cfg,
                        executor_http.clone(),
                    ) {
                        Ok(client) => client,
                        Err(error) => {
                            let message = format!("{error:#}");
                            warn!(error = %message, "create qBittorrent client for Telegram executor failed");
                            let _ = executor_state.fail_telegram_update(&update, &message, true);
                            continue;
                        }
                    };
                    info!(
                        update_id = update.update_id,
                        callback = %action.data,
                        "Telegram update executor started"
                    );
                    handle_telegram_action(
                        &current_cfg,
                        &mut executor_client,
                        &executor_notifier,
                        &mut executor_codec_state,
                        &mut executor_dup_state,
                        &executor_state,
                        action,
                    )
                    .await;
                    if let Err(error) = executor_state.complete_telegram_update(update.update_id) {
                        warn!(%error, update_id = update.update_id, "complete Telegram update failed");
                        break;
                    }
                }
            }
        }))
    } else {
        None
    };
    let mut webhook_server_task = None;
    let telegram_task = if notifier.is_enabled() && ingress_policy.telegram_receiver {
        match cfg.notify.telegram.update_mode {
            TelegramUpdateMode::Polling => {
                let poller = notifier.clone();
                let state = state.clone();
                let running = running.clone();
                let wake = telegram_wake_tx.clone();
                let zh = cfg.notify.telegram.language == "zh-cn";
                Some(tokio::spawn(async move {
                    let mut retry_delay_secs = 1_u64;
                    while running.load(Ordering::SeqCst) {
                        match poller.delete_webhook().await {
                            Ok(()) => break,
                            Err(error) => {
                                let message = format!("{error:#}");
                                let _ = state.set_telegram_transport_status(
                                    &qb_manager::state::TelegramTransportStatus {
                                        mode: "polling".to_string(),
                                        receiver_state: "degraded".to_string(),
                                        registration_state: "deleting_webhook".to_string(),
                                        last_error_at: Some(now_unix()),
                                        last_error: Some(message.clone()),
                                        updated_at: now_unix(),
                                        ..Default::default()
                                    },
                                );
                                warn!(error = %message, retry_delay_secs, "delete Telegram webhook failed; polling is paused");
                                tokio::time::sleep(Duration::from_secs(retry_delay_secs)).await;
                                retry_delay_secs = retry_delay_secs.saturating_mul(2).min(60);
                            }
                        }
                    }
                    let mut offset = state.telegram_offset().unwrap_or(0);
                    retry_delay_secs = 1;
                    while running.load(Ordering::SeqCst) {
                        let previous_offset = offset;
                        let envelopes = match poller.try_poll_update_envelopes(&mut offset).await {
                            Ok(envelopes) => envelopes,
                            Err(error) => {
                                // Parsing can fail after getUpdates has yielded earlier IDs. Do
                                // not advance the in-memory cursor until the whole normalized batch
                                // is durably committed with its offset.
                                offset = previous_offset;
                                let message = format!("{error:#}");
                                let _ = state.set_telegram_transport_status(
                                    &qb_manager::state::TelegramTransportStatus {
                                        mode: "polling".to_string(),
                                        receiver_state: "degraded".to_string(),
                                        registration_state: "disabled".to_string(),
                                        last_error_at: Some(now_unix()),
                                        last_error: Some(message.clone()),
                                        updated_at: now_unix(),
                                        ..Default::default()
                                    },
                                );
                                warn!(error = %message, retry_delay_secs, "telegram getUpdates failed; backing off");
                                tokio::time::sleep(Duration::from_secs(retry_delay_secs)).await;
                                retry_delay_secs = retry_delay_secs.saturating_mul(2).min(60);
                                continue;
                            }
                        };
                        let inputs = envelopes
                            .iter()
                            .map(qb_manager::telegram_webhook::persistent_input)
                            .collect::<Result<Vec<_>>>();
                        let inputs = match inputs {
                            Ok(inputs) => inputs,
                            Err(error) => {
                                offset = previous_offset;
                                warn!(error = %format!("{error:#}"), "normalize Telegram update batch failed");
                                continue;
                            }
                        };
                        if let Err(error) = state.enqueue_telegram_updates(&inputs, Some(offset)) {
                            offset = previous_offset;
                            warn!(error = %error, "persist Telegram update batch failed; offset retained");
                            tokio::time::sleep(Duration::from_secs(retry_delay_secs)).await;
                            retry_delay_secs = retry_delay_secs.saturating_mul(2).min(60);
                            continue;
                        }
                        retry_delay_secs = 1;
                        if !inputs.is_empty() {
                            let _ = wake.try_send(());
                        }
                        for envelope in &envelopes {
                            if !envelope.action.is_message {
                                let text = if zh {
                                    "已收到，正在核验"
                                } else {
                                    "Received; verifying"
                                };
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(1),
                                    poller.answer_callback(&envelope.action.id, Some(text)),
                                )
                                .await;
                            }
                        }
                        let now = now_unix();
                        let _ = state.set_telegram_transport_status(
                            &qb_manager::state::TelegramTransportStatus {
                                mode: "polling".to_string(),
                                receiver_state: "healthy".to_string(),
                                registration_state: "disabled".to_string(),
                                last_success_at: Some(now),
                                last_update_at: (!inputs.is_empty()).then_some(now),
                                updated_at: now,
                                ..Default::default()
                            },
                        );
                    }
                }))
            }
            TelegramUpdateMode::Webhook => {
                let webhook = &cfg.notify.telegram.webhook;
                let path = reqwest::Url::parse(&webhook.public_url)?.path().to_string();
                let listener = qb_manager::telegram_webhook::bind(&webhook.listen_addr).await?;
                let router = qb_manager::telegram_webhook::router(
                    &path,
                    notifier.clone(),
                    state.clone(),
                    &webhook.secret_token,
                    telegram_wake_tx.clone(),
                )?;
                webhook_server_task = Some(tokio::spawn(async move {
                    if let Err(error) = qb_manager::telegram_webhook::serve(listener, router).await
                    {
                        error!(error = %format!("{error:#}"), "Telegram webhook server stopped");
                    }
                }));
                let registrar = notifier.clone();
                let state = state.clone();
                let running = running.clone();
                let public_url = webhook.public_url.clone();
                let secret = webhook.secret_token.clone();
                Some(tokio::spawn(async move {
                    let mut retry_delay_secs = 1_u64;
                    while running.load(Ordering::SeqCst) {
                        match registrar.set_webhook(&public_url, &secret).await {
                            Ok(()) => {
                                let now = now_unix();
                                let _ = state.set_telegram_transport_status(
                                    &qb_manager::state::TelegramTransportStatus {
                                        mode: "webhook".to_string(),
                                        receiver_state: "healthy".to_string(),
                                        registration_state: "registered".to_string(),
                                        last_success_at: Some(now),
                                        updated_at: now,
                                        ..Default::default()
                                    },
                                );
                                retry_delay_secs = 1;
                                tokio::time::sleep(Duration::from_secs(300)).await;
                                match registrar.webhook_info().await {
                                    Ok(info)
                                        if info.url == public_url
                                            && info.last_error_message.is_none() =>
                                    {
                                        let now = now_unix();
                                        let _ = state.set_telegram_transport_status(
                                            &qb_manager::state::TelegramTransportStatus {
                                                mode: "webhook".to_string(),
                                                receiver_state: "healthy".to_string(),
                                                registration_state: "registered".to_string(),
                                                last_success_at: Some(now),
                                                last_error_at: info.last_error_date,
                                                last_error: info.last_error_message,
                                                remote_pending: info.pending_update_count,
                                                updated_at: now,
                                                ..Default::default()
                                            },
                                        );
                                        continue;
                                    }
                                    Ok(info) => {
                                        let now = now_unix();
                                        let url_mismatch = info.url != public_url;
                                        let remote_error =
                                            info.last_error_message.as_deref().map(|message| {
                                                qb_manager::security::redact_diagnostic(
                                                    message,
                                                    &[&secret],
                                                )
                                            });
                                        let message = match (url_mismatch, remote_error) {
                                            (true, Some(error)) => Some(format!(
                                                "Telegram reports a different webhook URL; {error}"
                                            )),
                                            (true, None) => Some(
                                                "Telegram reports a different webhook URL"
                                                    .to_string(),
                                            ),
                                            (false, error) => error,
                                        };
                                        let registration_state = if url_mismatch {
                                            "mismatch"
                                        } else {
                                            "remote_error"
                                        };
                                        let last_error_at = info
                                            .last_error_date
                                            .or_else(|| url_mismatch.then_some(now));
                                        let _ = state.set_telegram_transport_status(
                                            &qb_manager::state::TelegramTransportStatus {
                                                mode: "webhook".to_string(),
                                                receiver_state: "degraded".to_string(),
                                                registration_state: registration_state.to_string(),
                                                last_error_at,
                                                last_error: message.clone(),
                                                remote_pending: info.pending_update_count,
                                                updated_at: now,
                                                ..Default::default()
                                            },
                                        );
                                        warn!(
                                            registration_state,
                                            remote_pending = info.pending_update_count,
                                            error = %message.as_deref().unwrap_or("webhook health mismatch"),
                                            "Telegram webhook health check is degraded"
                                        );
                                        continue;
                                    }
                                    Err(error) => {
                                        let now = now_unix();
                                        let message = qb_manager::security::redact_diagnostic(
                                            &format!("{error:#}"),
                                            &[&secret],
                                        );
                                        let _ = state.set_telegram_transport_status(
                                            &qb_manager::state::TelegramTransportStatus {
                                                mode: "webhook".to_string(),
                                                receiver_state: "degraded".to_string(),
                                                registration_state: "inspection_failed".to_string(),
                                                last_error_at: Some(now),
                                                last_error: Some(message.clone()),
                                                updated_at: now,
                                                ..Default::default()
                                            },
                                        );
                                        warn!(
                                            error = %message,
                                            "Telegram getWebhookInfo failed; registration will be retried"
                                        );
                                        continue;
                                    }
                                }
                            }
                            Err(error) => {
                                let message = format!("{error:#}");
                                let now = now_unix();
                                let _ = state.set_telegram_transport_status(
                                    &qb_manager::state::TelegramTransportStatus {
                                        mode: "webhook".to_string(),
                                        receiver_state: "degraded".to_string(),
                                        registration_state: "retrying".to_string(),
                                        last_error_at: Some(now),
                                        last_error: Some(message.clone()),
                                        updated_at: now,
                                        ..Default::default()
                                    },
                                );
                                warn!(error = %message, retry_delay_secs, "register Telegram webhook failed; archive service remains active");
                                tokio::time::sleep(Duration::from_secs(retry_delay_secs)).await;
                                retry_delay_secs = retry_delay_secs.saturating_mul(2).min(60);
                            }
                        }
                    }
                }))
            }
        }
    } else {
        None
    };
    let outbox_task = if notifier.is_enabled() && ingress_policy.notification_delivery {
        let outbox = notifier.clone();
        let running = running.clone();
        Some(tokio::spawn(async move {
            while running.load(Ordering::SeqCst) {
                outbox.flush_outbox().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }))
    } else {
        None
    };

    let start = tokio::time::Instant::now();
    let mut sync_tick = tokio::time::interval_at(
        start + Duration::from_secs(cfg.runtime.sync_interval_secs),
        Duration::from_secs(cfg.runtime.sync_interval_secs),
    );
    let mut maintenance_tick =
        tokio::time::interval_at(start, Duration::from_secs(cfg.runtime.poll_interval_secs));
    let mut shutdown_tick = tokio::time::interval(Duration::from_millis(500));
    let mut settings_tick = tokio::time::interval(Duration::from_secs(1));
    let settings_path = qb_manager::runtime_settings::path_for(&base_cfg);
    let mut settings_fingerprint = qb_manager::runtime_settings::fingerprint(&settings_path)?;
    let mut last_history_prune = tokio::time::Instant::now();
    let mut route_alerts = RouteAlertTracker::default();
    sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    maintenance_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while running.load(Ordering::SeqCst) {
        let maintenance = tokio::select! {
            _ = maintenance_tick.tick() => Some(true),
            _ = sync_tick.tick() => Some(false),
            Some(_) = hook_wake_rx.recv() => Some(false),
            _ = settings_tick.tick() => {
                let candidate_fingerprint = qb_manager::runtime_settings::fingerprint(&settings_path);
                match candidate_fingerprint {
                    Ok(fingerprint) if fingerprint == settings_fingerprint => {}
                    Ok(fingerprint) => {
                        settings_fingerprint = fingerprint;
                        match qb_manager::runtime_settings::load_effective(&base_cfg) {
                    Ok((candidate, settings)) if settings.revision != applied_settings.revision => {
                        if let Err(error) = deployment_gate.require_observe(candidate.is_observe()) {
                            warn!(
                                error = %format!("{error:#}"),
                                revision = settings.revision,
                                "runtime settings transition rejected by deployment ingress gate"
                            );
                            continue;
                        }
                        let enabling_auto_tag = ingress_policy.stateful_maintenance
                            && !cfg.safety.auto_tag_new_torrents
                            && candidate.safety.auto_tag_new_torrents;
                        let transition = async {
                            if enabling_auto_tag {
                                let fresh = qb_manager::snapshot::TorrentSnapshot::from_torrents(
                                    control_model.torrents()?,
                                );
                                automation_state.prepare_enabled_baseline(
                                    &fresh.to_vec(),
                                    &automation_state_path,
                                )?;
                                snapshot = fresh;
                            }
                            Ok::<(), anyhow::Error>(())
                        }
                        .await;
                        match transition {
                            Ok(()) => {
                                match QbClient::with_client(&candidate, qb_http.clone()) {
                                    Ok(updated) => client = updated,
                                    Err(error) => {
                                        warn!(error = %format!("{error:#}"), "rebuild qBittorrent client for runtime settings failed");
                                        continue;
                                    }
                                }
                                info!(
                                    previous_revision = applied_settings.revision,
                                    revision = settings.revision,
                                    "runtime settings applied"
                                );
                                cfg = candidate;
                                if let Ok(mut shared) = callback_cfg.write() {
                                    *shared = cfg.clone();
                                }
                                applied_settings = settings;
                            }
                            Err(error) => warn!(
                                error = %format!("{error:#}"),
                                revision = settings.revision,
                                "runtime settings transition failed; keeping last-known-good configuration"
                            ),
                        }
                    }
                    Ok(_) => {}
                    Err(error) => warn!(
                        error = %format!("{error:#}"),
                        "invalid runtime settings update; keeping last-known-good configuration"
                    ),
                        }
                    }
                    Err(error) => warn!(
                        error = %format!("{error:#}"),
                        "runtime settings fingerprint failed; keeping last-known-good configuration"
                    ),
                }
                None
            }
            _ = shutdown_tick.tick() => None,
        };
        let Some(maintenance) = maintenance else {
            continue;
        };
        match poll_once(
            &cfg,
            &mut client,
            &notifier,
            &mut codec_state,
            &mut dup_state,
            &mut skip_small_state,
            &mut secs_since_dup_scan,
            &mut snapshot,
            Some(&control_model),
            &mut automation_state,
            &automation_state_path,
            &state,
            &disk_io,
            Some(&mut codec_probes),
            &mut library_cache,
            Some(&archive_wake_tx),
            &mut route_alerts,
            ingress_policy.stateful_maintenance,
            maintenance,
        )
        .await
        {
            Ok(()) => {
                if ingress_policy.notification_delivery {
                    notifier.on_poll_ok();
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                error!(error = %message, "poll failed");
                if ingress_policy.notification_delivery {
                    notifier.on_poll_err(&message).await;
                }
            }
        }
        if maintenance && ingress_policy.stateful_maintenance {
            secs_since_dup_scan =
                secs_since_dup_scan.saturating_add(cfg.runtime.poll_interval_secs);
            match state.expire_telegram_proposals() {
                Ok(expired) if expired > 0 => {
                    info!(expired, "expired stale Telegram proposals")
                }
                Ok(_) => {}
                Err(error) => warn!(error = %error, "periodic Telegram proposal expiry failed"),
            }
            if last_history_prune.elapsed() >= Duration::from_secs(24 * 60 * 60) {
                match state.prune_history() {
                    Ok(pruned) => {
                        if pruned > 0 {
                            info!(pruned, "pruned old durable history");
                        }
                        last_history_prune = tokio::time::Instant::now();
                    }
                    Err(error) => warn!(error = %error, "periodic durable history prune failed"),
                }
            }
        }
    }

    let _ = archive_wake_tx.try_send(());
    if let Some(task) = telegram_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = webhook_server_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = callback_task {
        let _ = task.await;
    }
    let _ = control_broker_task.await;
    let _ = qb_request_broker_task.await;
    let _ = control_server_task.await;
    let _ = archive_worker.await;
    if let Some(task) = outbox_task {
        task.abort();
    }

    info!("qb-manager stopped");
    Ok(())
}
