#[allow(clippy::too_many_arguments)]
async fn poll_once(
    cfg: &Config,
    client: &mut QbClient,
    notifier: &Notifier,
    codec_state: &mut CodecState,
    dup_state: &mut DupState,
    skip_small_state: &mut SkipSmallState,
    secs_since_dup_scan: &mut u64,
    snapshot: &mut qb_manager::snapshot::TorrentSnapshot,
    read_model: Option<&qb_manager::control::QbReadModel>,
    automation_state: &mut qb_manager::automation::TorrentAutomationState,
    automation_state_path: &Path,
    state: &qb_manager::state::StateStore,
    disk_io: &Arc<tokio::sync::Semaphore>,
    mut codec_probes: Option<&mut CodecProbeCoordinator>,
    library_cache: &mut LibraryIndexCache,
    archive_wake: Option<&tokio::sync::mpsc::Sender<()>>,
    route_alerts: &mut RouteAlertTracker,
    stateful_maintenance_allowed: bool,
    maintenance: bool,
) -> Result<()> {
    if let Some(read_model) = read_model {
        *snapshot = qb_manager::snapshot::TorrentSnapshot::from_torrents(read_model.torrents()?);
    } else {
        snapshot.refresh(client).await?;
    }
    if !stateful_maintenance_allowed {
        if maintenance {
            info!(
                "deployment ingress gate retained; maintenance stopped after read-only qBittorrent snapshot"
            );
        }
        return Ok(());
    }
    let automation = qb_manager::automation::reconcile(
        cfg,
        client,
        snapshot,
        automation_state,
        automation_state_path,
    )
    .await?;
    if automation.snapshot_changed {
        // qB tag/force mutations must be visible before finished-hook and archive gates run.
        if let Some(read_model) = read_model {
            *snapshot = qb_manager::snapshot::TorrentSnapshot::from_torrents(
                read_model.next_torrents().await?,
            );
        } else {
            snapshot.refresh(client).await?;
        }
    }
    if automation.tagged > 0 || automation.force_start_cleared > 0 {
        info!(
            tagged = automation.tagged,
            force_start_cleared = automation.force_start_cleared,
            "torrent automation applied"
        );
    }
    let torrents = snapshot.to_vec();
    let mut probe_results = if let Some(coordinator) = codec_probes.as_deref_mut() {
        let ready = coordinator.drain();
        coordinator.schedule(cfg, &torrents, codec_state);
        ready
    } else {
        std::collections::HashMap::new()
    };
    if maintenance {
        let live_hashes = torrents
            .iter()
            .map(|torrent| torrent.hash.as_str())
            .collect::<std::collections::HashSet<_>>();
        let state_now = u64::try_from(now_unix()).unwrap_or_default();
        let codec_pruned = codec_state.prune_stale(
            |hash| live_hashes.contains(hash),
            state_now,
            qb_manager::codec::STALE_CODEC_HISTORY_TTL_SECS,
            qb_manager::codec::STALE_CODEC_HISTORY_LIMIT,
        );
        let dup_pruned = dup_state.prune_stale(
            |hash| live_hashes.contains(hash),
            state_now,
            qb_manager::dup::STALE_DUP_HISTORY_TTL_SECS,
            qb_manager::dup::STALE_DUP_HISTORY_LIMIT,
        );
        let seen_pruned = dup_state.retain_live_seen(|hash| live_hashes.contains(hash));
        if codec_pruned > 0 || dup_pruned > 0 || seen_pruned > 0 {
            info!(
                codec_pruned,
                dup_pruned, seen_pruned, "pruned stale in-memory state"
            );
        }

        if let Some(wake) = archive_wake {
            let _ = wake.try_send(());
        } else {
            refresh_due_library_indexes(cfg).await?;
            if cfg.actions_enabled() {
                let recovered =
                    qb_manager::archive::reconcile_pending_async(cfg, &cfg.runtime.state_db)
                        .await?;
                if recovered > 0 {
                    info!(recovered, "reconciled pending archive jobs");
                }
            }
        }
    }

    if cfg.hooks.finished.enabled && !cfg.is_strict_dry_run() {
        qb_manager::hooks::import_inbox(&cfg.hooks.finished.inbox_dir, state)?;
        qb_manager::hooks::import_legacy_inbox(&cfg.paths.download_dir, state)?;
    }
    let event_jobs = state.pending_hook_events(32)?;
    let library = if cfg.dup_check.enabled
        && cfg.dup_check.check_library
        && (maintenance || !event_jobs.is_empty())
    {
        if cfg.uses_library_catalog() {
            let catalog = load_runtime_library_catalog(cfg)?;
            let codes = torrents
                .iter()
                .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
                .filter_map(|torrent| {
                    duplicate_candidate_code(cfg, &torrent.name, &torrent.content_path)
                })
                .collect::<Vec<_>>();
            build_targeted_cached_library_index(&catalog, state, &codes)?
        } else {
            let _permit = disk_io
                .acquire()
                .await
                .map_err(|_| anyhow::anyhow!("disk IO semaphore closed"))?;
            library_cache.snapshot(cfg, false)
        }
    } else {
        LibraryIndex::new()
    };

    // Process the durable, at-least-once completion events first. Missing torrent/path is
    // retryable because qB and bind mounts can lag behind the external-program hook.
    let qb_index = if event_jobs.is_empty() {
        std::collections::HashMap::new()
    } else {
        build_qb_index(&torrents, "", &cfg.rules.code_strip_patterns)
    };
    let mut codec_alerted = 0usize;
    let mut dup_alerted = 0usize;
    for event in event_jobs {
        let Some(torrent) = torrents
            .iter()
            .find(|torrent| torrent.hash.eq_ignore_ascii_case(&event.hash))
        else {
            state.retry_hook_event(
                &event,
                "torrent is not visible in qBittorrent yet",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        };
        if !cfg.tags_are_managed(&torrent.tags) {
            state.complete_hook_event(&event.id)?;
            continue;
        }
        // qB's external-program hook can race its Web API update. Do not turn a "finished"
        // filesystem event into a premature codec/duplicate result while bytes are still due.
        // Seeding states are intentionally accepted here: this gate is for read-only completion
        // analysis, not archive eligibility.
        if !is_download_complete(torrent) {
            state.retry_hook_event(
                &event,
                "download completion is not visible in qBittorrent yet",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        }
        if torrent.content_path.is_empty() {
            state.retry_hook_event(
                &event,
                "torrent content_path is not ready",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        }
        let mapped = cfg.map_to_host(Path::new(&torrent.content_path));
        if !mapped.exists() {
            state.retry_hook_event(
                &event,
                "mapped content path is not visible yet",
                cfg.hooks.finished.max_attempts,
            )?;
            continue;
        }
        let codec = if cfg.codec_check.enabled {
            if codec_probes.is_some() {
                let key = torrent_check_key(cfg, torrent);
                if codec_state
                    .get(&torrent.hash)
                    .is_some_and(|entry| entry.check_key == key)
                {
                    Ok(false)
                } else {
                    match probe_results.remove(&torrent.hash) {
                        Some((result_key, Ok(report))) if result_key == key => {
                            log_report(&report);
                            apply_codec_report(notifier, codec_state, torrent, key, report, false)
                                .await
                        }
                        Some((_, Err(error))) => Err(error),
                        _ => Err(anyhow::anyhow!(
                            "background codec verification is still pending"
                        )),
                    }
                }
            } else {
                process_codec_hash(cfg, client, notifier, codec_state, &event.hash, false).await
            }
        } else {
            Ok(false)
        };
        let duplicate = if cfg.dup_check.enabled {
            process_dup_hash(
                cfg,
                client,
                notifier,
                dup_state,
                &torrents,
                &library,
                &qb_index,
                &event.hash,
                false,
            )
            .await
        } else {
            Ok(false)
        };
        match (codec, duplicate) {
            (Ok(codec_sent), Ok(dup_sent)) => {
                codec_alerted += usize::from(codec_sent);
                dup_alerted += usize::from(dup_sent);
                state.complete_hook_event(&event.id)?;
            }
            (codec, duplicate) => {
                state.retry_hook_event(
                    &event,
                    &format!("codec={:?}; duplicate={:?}", codec.err(), duplicate.err()),
                    cfg.hooks.finished.max_attempts,
                )?;
            }
        }
    }

    if !maintenance {
        codec_state.save_if_dirty(&cfg.codec_check.state_file)?;
        dup_state.save_if_dirty(&cfg.dup_check.state_file)?;
        return Ok(());
    }
    let mut archive_candidates = Vec::new();
    let mut current_route_alerts = route_alerts.begin_poll();

    // Import deprecated single-file queues during the v0.1 compatibility window.
    codec_alerted += drain_codec_queue(cfg, client, notifier, codec_state).await;
    dup_alerted += drain_dup_queue(cfg, client, notifier, dup_state, &torrents, &library).await;

    // new-torrent dup scan if interval elapsed
    if cfg.dup_check.enabled
        && cfg.dup_check.scan_new_in_daemon
        && *secs_since_dup_scan >= cfg.dup_check.new_torrent_scan_secs
    {
        match scan_new_torrents_dup(cfg, client, notifier, dup_state, &torrents, &library).await {
            Ok(n) => dup_alerted += n,
            Err(e) => warn!(error = %format!("{e:#}"), "dup scan in poll_once failed"),
        }
        *secs_since_dup_scan = 0;
    }

    // Download-time: priority=0 for small files (no Telegram). Archive delete_small_files kept.
    let skip_small_n = match skip_small_files_in_active(cfg, client, &torrents, skip_small_state)
        .await
    {
        Ok((n, state_changed)) => {
            if state_changed {
                let _ = skip_small_state.save(&cfg.runtime.job_dir.join("skip-small-state.json"));
            }
            n
        }
        Err(e) => {
            warn!(error = %format!("{e:#}"), "skip_small_files failed");
            0
        }
    };

    let mut archived = 0usize;
    let mut dead = 0usize;
    let now = now_unix();
    let observation_started = if cfg.is_strict_dry_run() {
        std::collections::HashMap::new()
    } else {
        let max_gap_secs = max_observation_gap_secs(cfg);
        let updates = torrents
            .iter()
            .map(|torrent| {
                let signal = cfg
                    .tags_are_managed(&torrent.tags)
                    .then(|| classify_dead_signal(torrent, &cfg.dead_torrent))
                    .flatten();
                qb_manager::state::TorrentObservationUpdate {
                    hash: torrent.hash.clone(),
                    reason: signal
                        .as_ref()
                        .map(|value| value.reason.as_str().to_string()),
                    progress: torrent.progress,
                    amount_left: torrent.amount_left,
                    state: torrent.state.clone(),
                    now,
                    threshold_secs: signal.as_ref().map_or(0, |value| value.threshold_secs),
                    max_gap_secs,
                }
            })
            .collect::<Vec<_>>();
        state.reconcile_torrent_observations(&updates)?
    };
    let mut dead_lines: Vec<String> = Vec::new();
    if codec_probes.is_none() {
        probe_results = probe_completed(cfg, &torrents, codec_state, disk_io).await;
    }

    // drop alerted entries for torrents no longer present (except ignored/deleted keep optional)
    // keep state history; no prune needed for small sets

    for mut t in torrents {
        // 1) Archive completed + seeding stopped by qB
        let host_path = cfg.map_to_host(std::path::Path::new(&t.content_path));
        if cfg.archive.enabled
            && cfg.tags_are_managed(&t.tags)
            && is_eligible(&t, &cfg.paths.download_dir, &host_path)
        {
            if let Some(job) = state.archive_job(&t.hash)? {
                if matches!(job.state.as_str(), "cancelled" | "completed") {
                    info!(hash = %t.hash, "archive job is terminal; skip automatic reprocessing");
                    continue;
                }
                if job.next_attempt > now {
                    archive_candidates.push(qb_manager::state::ArchiveCandidate {
                        hash: t.hash.clone(),
                        name: t.name.clone(),
                        library_id: (!job.library_id.is_empty()).then_some(job.library_id.clone()),
                        status: "retry_wait".to_string(),
                        operation: "backoff".to_string(),
                        detail: Some(format!(
                            "archive retry is scheduled for {}; phase={}{}",
                            job.next_attempt,
                            job.state,
                            job.last_error
                                .as_deref()
                                .map(|error| format!("; {error}"))
                                .unwrap_or_default()
                        )),
                        updated_at: now,
                    });
                    info!(
                        hash = %t.hash,
                        state = %job.state,
                        next_attempt = job.next_attempt,
                        "archive job is waiting for backoff"
                    );
                    continue;
                }
                if job.state != "planned" {
                    archive_candidates.push(qb_manager::state::ArchiveCandidate {
                        hash: t.hash.clone(),
                        name: t.name.clone(),
                        library_id: (!job.library_id.is_empty()).then_some(job.library_id.clone()),
                        status: if job.state == "needs_attention" {
                            "blocked"
                        } else {
                            "queued"
                        }
                        .to_string(),
                        operation: "recovery".to_string(),
                        detail: Some(job.last_error.clone().unwrap_or_else(|| {
                            format!("durable archive recovery owns phase {}", job.state)
                        })),
                        updated_at: now,
                    });
                    info!(
                        hash = %t.hash,
                        state = %job.state,
                        "archive job is owned by durable recovery"
                    );
                    continue;
                }
            }
            t.content_path = host_path.to_string_lossy().into_owned();
            // `t.tags` comes from the daemon-owned immutable snapshot; route resolution performs
            // no qB request or worker-side tag discovery.
            let route = match resolve_archive_route(cfg, state, &t.hash, &t.tags) {
                    Ok(route) => route,
                    Err(error) => {
                        let message = format!("{error:#}");
                        archive_candidates.push(qb_manager::state::ArchiveCandidate {
                            hash: t.hash.clone(),
                            name: t.name.clone(),
                            library_id: None,
                            status: "blocked".to_string(),
                            operation: "route_resolution".to_string(),
                            detail: Some(message.clone()),
                            updated_at: now,
                        });
                        error!(hash = %t.hash, error = %message, "archive route is unavailable");
                        if let Some(tag_error) = error.downcast_ref::<ArchiveTagRouteError>() {
                            if !tag_error.ignored_tags.is_empty()
                                && route_alerts.should_notify(
                                    &mut current_route_alerts,
                                    &t.hash,
                                    "ignored qbm tags",
                                    &tag_error.ignored_tags,
                                )
                            {
                                let queued = notifier
                                    .notify_archive_route_anomaly(
                                        &t.hash,
                                        &t.name,
                                        "Ignored qbm tag",
                                        "qbm 标签无效",
                                        &tag_error.ignored_tags.join(", "),
                                        "One or more qbm-* tags did not exactly match a media-library ID.",
                                        "一个或多个 qbm-* 标签未精确匹配媒体库 ID。",
                                        false,
                                    )
                                    .await;
                                if !queued {
                                    route_alerts.retry_after_failure(
                                        &mut current_route_alerts,
                                        &t.hash,
                                        "ignored qbm tags",
                                        &tag_error.ignored_tags,
                                    );
                                }
                            }
                            if route_alerts.should_notify(
                                &mut current_route_alerts,
                                &t.hash,
                                tag_error.kind,
                                &tag_error.tags,
                            ) {
                                let queued = notifier
                                    .notify_archive_route_anomaly(
                                        &t.hash,
                                        &t.name,
                                        tag_error.kind,
                                        match tag_error.kind {
                                            "conflicting qbm tags" => "多个 qbm 标签冲突",
                                            _ => "qbm 标签指向不可用媒体库",
                                        },
                                        &tag_error.tags.join(", "),
                                        &tag_error.message,
                                        if tag_error.kind == "conflicting qbm tags" {
                                            "多个有效 qbm 标签指向不同媒体库，无法安全选择归档目标。"
                                        } else {
                                            "qbm 标签指向已停用或禁止归档的媒体库。"
                                        },
                                        true,
                                    )
                                    .await;
                                if !queued {
                                    route_alerts.retry_after_failure(
                                        &mut current_route_alerts,
                                        &t.hash,
                                        tag_error.kind,
                                        &tag_error.tags,
                                    );
                                }
                            }
                        } else {
                            notifier
                                .notify_archive_error(&t.hash, &t.name, &message)
                                .await;
                        }
                        continue;
                    }
                };
            if !route.ignored_tags.is_empty()
                && route_alerts.should_notify(
                    &mut current_route_alerts,
                    &t.hash,
                    "ignored qbm tags",
                    &route.ignored_tags,
                )
            {
                let queued = notifier
                    .notify_archive_route_anomaly(
                        &t.hash,
                        &t.name,
                        "Ignored qbm tag",
                        "qbm 标签无效",
                        &route.ignored_tags.join(", "),
                        "One or more qbm-* tags did not exactly match a media-library ID.",
                        "一个或多个 qbm-* 标签未精确匹配媒体库 ID。",
                        false,
                    )
                    .await;
                if !queued {
                    route_alerts.retry_after_failure(
                        &mut current_route_alerts,
                        &t.hash,
                        "ignored qbm tags",
                        &route.ignored_tags,
                    );
                }
            }
            let ResolvedArchiveRoute {
                catalog,
                library: target_library,
                source: route_source,
                digest: route_digest,
                ignored_tags: _,
            } = route;
            let previous_health = state.library_snapshot_status(&target_library.id)?;
            match check_one_library(&target_library, false) {
                Ok(detail) => {
                    let notification = library_health_notification(
                        previous_health
                            .as_ref()
                            .map(|status| status.health_state.as_str()),
                        "healthy",
                    );
                    state.set_library_health_status(
                        &target_library.id,
                        "healthy",
                        Some(&detail),
                    )?;
                    if let (LibraryHealthNotification::Recovered, Some(previous)) =
                        (notification, previous_health.as_ref())
                    {
                        let episode = previous.health_checked_at.unwrap_or_default().to_string();
                        notifier
                            .notify_library_recovered(
                                &target_library.id,
                                &target_library.name,
                                library_kind_name(target_library.kind()),
                                &episode,
                            )
                            .await;
                    }
                }
                Err(error) => {
                    let detail = format!("{error:#}");
                    archive_candidates.push(qb_manager::state::ArchiveCandidate {
                        hash: t.hash.clone(),
                        name: t.name.clone(),
                        library_id: Some(target_library.id.clone()),
                        status: "blocked".to_string(),
                        operation: "library_health".to_string(),
                        detail: Some(detail.clone()),
                        updated_at: now,
                    });
                    state.set_library_health_status(
                        &target_library.id,
                        "offline",
                        Some(&detail),
                    )?;
                    // Always enqueue against the stable health-episode key. This covers an
                    // index refresh noticing the outage before an archive does, while the
                    // durable outbox still de-duplicates repeated archive passes.
                    let episode = state
                        .library_snapshot_status(&target_library.id)?
                        .and_then(|status| status.health_checked_at)
                        .unwrap_or(now)
                        .to_string();
                    notifier
                        .notify_library_waiting(
                            &target_library.id,
                            &target_library.name,
                            library_kind_name(target_library.kind()),
                            &detail,
                            &episode,
                        )
                        .await;
                    warn!(
                        hash = %t.hash,
                        library = %target_library.id,
                        error = %detail,
                        "archive waits for selected library; torrent remains attached"
                    );
                    continue;
                }
            }
            info!(
                hash = %t.hash,
                name = %t.name,
                ratio = t.ratio,
                state = %t.state,
                content_path = %t.content_path,
                library = %target_library.id,
                route = %route_source,
                "archive eligible"
            );

            // codec check before archive (files still on disk)
            let mut codec_ok_for_faststart = !cfg.codec_check.enabled;
            if cfg.codec_check.enabled {
                let key = torrent_check_key(cfg, &t);
                if let Some(cached) = codec_state.get(&t.hash).filter(|e| e.check_key == key) {
                    codec_ok_for_faststart = cached.status == "ok";
                } else {
                    let checked = match probe_results.remove(&t.hash) {
                        Some((result_key, result)) if result_key == key => result,
                        Some(_) if codec_probes.is_some() => {
                            archive_candidates.push(qb_manager::state::ArchiveCandidate {
                                hash: t.hash.clone(),
                                name: t.name.clone(),
                                library_id: Some(target_library.id.clone()),
                                status: "waiting".to_string(),
                                operation: "codec_probe".to_string(),
                                detail: Some(
                                    "waiting for a current background codec result".to_string(),
                                ),
                                updated_at: now,
                            });
                            info!(hash = %t.hash, "archive waits for a current background codec result");
                            continue;
                        }
                        None if codec_probes.is_some() => {
                            archive_candidates.push(qb_manager::state::ArchiveCandidate {
                                hash: t.hash.clone(),
                                name: t.name.clone(),
                                library_id: Some(target_library.id.clone()),
                                status: "waiting".to_string(),
                                operation: "codec_probe".to_string(),
                                detail: Some(
                                    "waiting for background codec verification".to_string(),
                                ),
                                updated_at: now,
                            });
                            info!(hash = %t.hash, "archive waits for background codec verification");
                            continue;
                        }
                        _ => {
                            check_path(cfg, std::path::Path::new(&t.content_path), &t.hash, &t.name)
                        }
                    };
                    match checked {
                        Ok(report) => {
                            log_report(&report);
                            codec_ok_for_faststart = report.status == CheckStatus::Ok;
                            if report.status == CheckStatus::Ok
                                || report.status == CheckStatus::NoMedia
                            {
                                codec_state.set_checked(
                                    &t.hash,
                                    if report.status == CheckStatus::Ok {
                                        "ok"
                                    } else {
                                        "no_media"
                                    },
                                    &t.name,
                                    &t.content_path,
                                    "",
                                    key.clone(),
                                );
                            }
                            if report.status == CheckStatus::Incompatible {
                                let prev = codec_state.get(&t.hash).map(|e| e.status.clone());
                                if prev.as_deref() != Some("ignored")
                                    && prev.as_deref() != Some("deleted")
                                    && prev.as_deref() != Some("alerted")
                                {
                                    let queued = notifier
                                        .notify_codec_incompatible(
                                            &t.hash,
                                            &format_telegram_alert(&report),
                                        )
                                        .await;
                                    if queued {
                                        codec_state.set(
                                            &t.hash,
                                            "alerted",
                                            &t.name,
                                            &t.content_path,
                                            &bad_summary(&report),
                                        );
                                        codec_alerted += 1;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            warn!(hash = %t.hash, error = %format!("{e:#}"), "codec check failed")
                        }
                    }
                }
            }

            if cfg.is_observe() {
                archive_candidates.push(qb_manager::state::ArchiveCandidate {
                    hash: t.hash.clone(),
                    name: t.name.clone(),
                    library_id: Some(target_library.id.clone()),
                    status: "waiting".to_string(),
                    operation: "observe".to_string(),
                    detail: Some(
                        "observe mode accepted the plan without enqueueing it".to_string(),
                    ),
                    updated_at: now,
                });
                info!(hash = %t.hash, "observe: archive plan accepted without mutation");
                continue;
            }
            let archive_result: Result<Option<PathBuf>> = if let Some(wake) = archive_wake {
                qb_manager::archive::enqueue_archive_to_library(
                    cfg,
                    state,
                    client,
                    &t,
                    codec_ok_for_faststart,
                    &target_library,
                    catalog.revision,
                    &route_digest,
                    &route_source,
                )
                .await
                .map(|job| {
                    let _ = wake.try_send(());
                    info!(hash = %job.hash, job = %job.id, "archive plan durably enqueued");
                    None
                })
            } else {
                let _disk_permit = disk_io
                    .acquire()
                    .await
                    .map_err(|_| anyhow::anyhow!("disk IO semaphore closed"))?;
                qb_manager::archive::archive_torrent_to_library(
                    cfg,
                    state,
                    client,
                    &t,
                    codec_ok_for_faststart,
                    &target_library,
                    catalog.revision,
                    &route_digest,
                    &route_source,
                )
                .await
                .map(Some)
            };
            match archive_result {
                Ok(Some(destination)) => {
                    archived += 1;
                    library_cache.mark_dirty();
                    if let Some(relative) = destination
                        .strip_prefix(target_library.root())
                        .ok()
                        .and_then(|path| path.to_str())
                    {
                        let name = destination
                            .file_name()
                            .map(|value| value.to_string_lossy().into_owned())
                            .unwrap_or_else(|| t.name.clone());
                        let entry = make_library_index_entry(
                            cfg,
                            &target_library.id,
                            &name,
                            relative,
                            "directory",
                            None,
                        );
                        let _ = state.upsert_library_index_entry(&entry);
                    }
                    notifier
                        .notify_archive_success_in_library(
                            &t.hash,
                            &t.name,
                            &destination.display().to_string(),
                            &format!("{} ({})", target_library.name, target_library.id),
                            library_kind_name(target_library.kind()),
                            if target_library.kind() == LibraryKind::RcloneMount {
                                "remote marker + size manifest"
                            } else {
                                "filesystem commit + layout"
                            },
                        )
                        .await;
                }
                // The durable job/activity created by enqueue is the authoritative queued view.
                // A candidate here could outlive a very fast worker until the next maintenance
                // cycle and falsely report a completed archive as still queued.
                Ok(None) => archived += 1,
                Err(error) => {
                    let message = format!("{error:#}");
                    if let Some(job) = state
                        .archive_job(&t.hash)?
                        .filter(|job| !matches!(job.state.as_str(), "cancelled" | "completed"))
                    {
                        let exponent = job.attempts.min(6);
                        let delay = 30_i64.saturating_mul(1_i64 << exponent).min(30 * 60);
                        if let Err(schedule_error) =
                            state.schedule_archive_retry(&t.hash, &message, delay)
                        {
                            warn!(
                                hash = %t.hash,
                                error = %format!("{schedule_error:#}"),
                                "failed to persist archive retry"
                            );
                        }
                    }
                    archive_candidates.push(qb_manager::state::ArchiveCandidate {
                        hash: t.hash.clone(),
                        name: t.name.clone(),
                        library_id: Some(target_library.id.clone()),
                        status: "retry_wait".to_string(),
                        operation: "backoff".to_string(),
                        detail: Some(message.clone()),
                        updated_at: now,
                    });
                    error!(hash = %t.hash, error = %message, "archive transaction failed");
                    notifier
                        .notify_archive_error_in_library(
                            &t.hash,
                            &t.name,
                            &format!("{} ({})", target_library.name, target_library.id),
                            library_kind_name(target_library.kind()),
                            &message,
                        )
                        .await;
                }
            }
            continue;
        }

        // 2) Codec check for completed downloads still in qB
        if cfg.codec_check.enabled
            && cfg.codec_check.scan_completed_in_daemon
            && t.progress >= 1.0
            && !t.content_path.is_empty()
            && cfg.tags_are_managed(&t.tags)
        {
            let host = cfg.map_to_host(std::path::Path::new(&t.content_path));
            if host.exists() {
                let check_key = torrent_check_key(cfg, &t);
                let prev = codec_state.get(&t.hash).map(|e| e.status.clone());
                let skip = matches!(
                    prev.as_deref(),
                    Some("alerted") | Some("ignored") | Some("deleted")
                ) || codec_state
                    .get(&t.hash)
                    .is_some_and(|e| e.check_key == check_key);
                if !skip {
                    let checked = match probe_results.remove(&t.hash) {
                        Some((result_key, result)) if result_key == check_key => result,
                        Some(_) | None if codec_probes.is_some() => continue,
                        _ => check_path(cfg, &host, &t.hash, &t.name),
                    };
                    match checked {
                        Ok(report) => {
                            if report.status == CheckStatus::Incompatible {
                                log_report(&report);
                                let queued = notifier
                                    .notify_codec_incompatible(
                                        &t.hash,
                                        &format_telegram_alert(&report),
                                    )
                                    .await;
                                if queued {
                                    codec_state.set_checked(
                                        &t.hash,
                                        "alerted",
                                        &t.name,
                                        &host.to_string_lossy(),
                                        &bad_summary(&report),
                                        check_key.clone(),
                                    );
                                    codec_alerted += 1;
                                }
                            } else if report.status == CheckStatus::Ok {
                                codec_state.set_checked(
                                    &t.hash,
                                    "ok",
                                    &t.name,
                                    &host.to_string_lossy(),
                                    "",
                                    check_key.clone(),
                                );
                            } else {
                                codec_state.set_checked(
                                    &t.hash,
                                    "no_media",
                                    &t.name,
                                    &host.to_string_lossy(),
                                    "",
                                    check_key.clone(),
                                );
                            }
                        }
                        Err(e) => {
                            warn!(hash = %t.hash, error = %format!("{e:#}"), "codec scan failed")
                        }
                    }
                }
            }
        }

        // 3) Dead torrent handling. A candidate must remain continuously unhealthy for the
        // configured window; added_on is never used as a deletion shortcut.
        if cfg.tags_are_managed(&t.tags) {
            let Some(signal) = classify_dead_signal(&t, &cfg.dead_torrent) else {
                continue;
            };
            let Some(episode_started_at) = observation_started.get(&t.hash).copied() else {
                continue;
            };
            if !path_ok_for_dead(&t, cfg) {
                continue;
            }

            dead += 1;
            info!(
                hash = %t.hash,
                reason = signal.reason.as_str(),
                state = %t.state,
                progress = t.progress,
                "dead torrent continuous threshold reached"
            );
            let line = format!(
                "{} | {} | prog={:.3} | state={} | hash={}",
                signal.reason.as_str(),
                truncate(&t.name, 80),
                t.progress,
                t.state,
                qb_manager::qb::short_hash(&t.hash)
            );

            if cfg.dead_torrent.action != DeadTorrentAction::AutoDelete {
                notifier
                    .notify_dead_candidate(
                        &t.hash,
                        episode_started_at,
                        &t.name,
                        &line,
                        cfg.dead_torrent.action == DeadTorrentAction::TelegramConfirm,
                    )
                    .await;
                info!(
                    hash = %t.hash,
                    action = ?cfg.dead_torrent.action,
                    "dead torrent candidate retained for review"
                );
                continue;
            }

            if cfg.is_observe() {
                info!(hash = %t.hash, "observe: would auto-delete dead torrent after audit");
                continue;
            }

            // The polling snapshot may be minutes old by the time a destructive action is
            // reached. Refresh and re-authorize every safety boundary immediately before the
            // audit/delete pair; a removed tag, recovered torrent, changed reason, or unsafe path
            // cancels the episode instead of deleting from stale state.
            let live = match qb_manager::control::submodule_torrent(client, &t.hash).await {
                Ok(Some(live)) => live,
                Ok(None) => {
                    state.clear_observations(&t.hash)?;
                    info!(hash = %t.hash, "dead delete cancelled: torrent is no longer present");
                    continue;
                }
                Err(error) => {
                    warn!(
                        hash = %t.hash,
                        error = %format!("{error:#}"),
                        "dead delete blocked: live qBittorrent refresh failed"
                    );
                    continue;
                }
            };
            let live_signal = match authorize_live_dead_delete(&t.hash, signal.reason, &live, cfg) {
                Ok(signal) => signal,
                Err(error) => {
                    state.clear_observations(&t.hash)?;
                    info!(
                        hash = %t.hash,
                        error = %format!("{error:#}"),
                        "dead delete cancelled by final live safety check"
                    );
                    continue;
                }
            };
            let live_started_at = state.observe_condition(
                &live.hash,
                live_signal.reason.as_str(),
                true,
                live.progress,
                live.amount_left,
                &live.state,
                now_unix(),
                live_signal.threshold_secs,
                max_observation_gap_secs(cfg),
            )?;
            if live_started_at.is_none() {
                info!(hash = %live.hash, "dead delete cancelled: continuous threshold is no longer satisfied");
                continue;
            }
            let delete_line = format!(
                "{} | {} | prog={:.3} | state={} | hash={}",
                live_signal.reason.as_str(),
                truncate(&live.name, 80),
                live.progress,
                live.state,
                qb_manager::qb::short_hash(&live.hash)
            );
            // A metadata-less torrent has no canonical content_path to authorize. Removing its
            // qBittorrent entry is safe, but deleteFiles must stay false until a concrete path can
            // be proven inside download_dir.
            let delete_files = cfg.dead_torrent.delete_files && !live.content_path.is_empty();
            if cfg.dead_torrent.delete_files && !delete_files {
                info!(hash = %live.hash, "dead torrent has no verifiable content path; removing qBittorrent entry without deleteFiles");
            }
            let mut record = build_record(
                &live,
                live_signal.reason,
                &live_signal.detail,
                delete_files,
                false,
                now_unix(),
            );
            if let Err(error) = append_audit(&cfg.dead_torrent.audit_log, &record) {
                let message = format!("{error:#}");
                error!(
                    hash = %live.hash,
                    error = %message,
                    "audit log failed; skip delete to avoid unlogged removal"
                );
                notifier
                    .notify_archive_error(
                        &live.hash,
                        &live.name,
                        &format!("audit failed: {message}"),
                    )
                    .await;
                continue;
            }
            if let Err(error) = client.delete_torrent(&live.hash, delete_files, false).await {
                let message = format!("{error:#}");
                record.set_phase("delete_failed", now_unix());
                let _ = append_audit(&cfg.dead_torrent.audit_log, &record);
                error!(hash = %live.hash, error = %message, "dead torrent delete failed");
                notifier
                    .notify_archive_error(
                        &live.hash,
                        &live.name,
                        &format!("dead delete failed: {message}"),
                    )
                    .await;
                continue;
            }
            record.set_phase("delete_completed", now_unix());
            if let Err(error) = append_audit(&cfg.dead_torrent.audit_log, &record) {
                error!(hash = %live.hash, error = %error, "dead delete completion audit failed");
                notifier
                    .notify_archive_error(
                        &live.hash,
                        &live.name,
                        &format!("delete completed but completion audit failed: {error:#}"),
                    )
                    .await;
            }
            state.clear_observations(&live.hash)?;
            info!(hash = %live.hash, reason = live_signal.reason.as_str(), "dead torrent removed");
            if notifier.batch_dead {
                dead_lines.push(delete_line);
            } else {
                notifier.notify_dead_one(&delete_line).await;
            }
        }
    }

    // Candidates describe only the current maintenance snapshot. Replacing with an empty set is
    // intentional so resolved waits disappear from `qb status` on the next successful cycle.
    state.replace_archive_candidates(&archive_candidates)?;
    route_alerts.finish_poll(current_route_alerts);

    if !dead_lines.is_empty() {
        notifier.notify_dead_batch(&dead_lines).await;
    }

    if archived == 0 && dead == 0 && codec_alerted == 0 && dup_alerted == 0 && skip_small_n == 0 {
        info!("no archive/dead/codec/dup/skip_small work");
    } else {
        info!(
            archived,
            dead, codec_alerted, dup_alerted, skip_small_n, "poll done"
        );
    }
    codec_state.save_if_dirty(&cfg.codec_check.state_file)?;
    dup_state.save_if_dirty(&cfg.dup_check.state_file)?;
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}
