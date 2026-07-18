async fn run_once(cfg: &Config) -> Result<()> {
    let deployment_gate =
        qb_manager::deployment_gate::DeploymentIngressGate::load(cfg.is_observe())?;
    let ingress_policy = deployment_gate.policy();
    let _instance_lock = qb_manager::state::InstanceLock::acquire(&cfg.runtime.state_db)?;
    let state = Arc::new(qb_manager::state::StateStore::open(&cfg.runtime.state_db)?);
    recover_runtime_state(&state, ingress_policy.stateful_maintenance)?;
    if cfg.actions_enabled() {
        qb_manager::archive::reconcile_pending_async(cfg, &cfg.runtime.state_db).await?;
    }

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
    let mut client = QbClient::with_client(cfg, qb_http)?;
    let mut snapshot = qb_manager::snapshot::TorrentSnapshot::initialize(&mut client).await?;
    let notifier = Notifier::with_client_and_state(cfg, telegram_http, state.clone());
    let mut codec_state = CodecState::load(&cfg.codec_check.state_file);
    let mut dup_state = DupState::load(&cfg.dup_check.state_file);
    let skip_state_path = cfg.runtime.job_dir.join("skip-small-state.json");
    let mut skip_state = SkipSmallState::load(&skip_state_path);
    let mut library_cache = LibraryIndexCache::default();
    let mut secs_since_dup_scan = cfg.dup_check.new_torrent_scan_secs;
    let disk_io = Arc::new(tokio::sync::Semaphore::new(cfg.runtime.disk_io_concurrency));
    let automation_state_path = cfg.runtime.job_dir.join("torrent-automation-state.json");
    let mut automation_state =
        match qb_manager::automation::TorrentAutomationState::load(&automation_state_path) {
            Ok(state) => state,
            Err(error) => {
                warn!(
                    error = %format!("{error:#}"),
                    "automation state is invalid; creating a fail-closed baseline"
                );
                if ingress_policy.stateful_maintenance {
                    let state =
                        qb_manager::automation::TorrentAutomationState::fail_closed_baseline(
                            &snapshot.to_vec(),
                        );
                    state.save(&automation_state_path)?;
                    state
                } else {
                    qb_manager::automation::TorrentAutomationState::uninitialized()
                }
            }
        };
    if ingress_policy.stateful_maintenance
        && cfg.safety.auto_tag_new_torrents
        && automation_state.prepare_enabled_baseline(&snapshot.to_vec(), &automation_state_path)?
    {
        info!("automatic tagging startup baseline created");
    }

    let mut route_alerts = RouteAlertTracker::default();
    poll_once(
        cfg,
        &mut client,
        &notifier,
        &mut codec_state,
        &mut dup_state,
        &mut skip_state,
        &mut secs_since_dup_scan,
        &mut snapshot,
        None,
        &mut automation_state,
        &automation_state_path,
        &state,
        &disk_io,
        None,
        &mut library_cache,
        None,
        &mut route_alerts,
        ingress_policy.stateful_maintenance,
        true,
    )
    .await?;
    if ingress_policy.notification_delivery {
        notifier.flush_outbox().await;
    }
    print_cli_result(
        Tone::Success,
        "complete",
        "One reconciliation pass finished",
    );
    Ok(())
}
fn recover_runtime_state(
    state: &qb_manager::state::StateStore,
    stateful_maintenance_allowed: bool,
) -> Result<()> {
    if !stateful_maintenance_allowed {
        info!(
            "deployment ingress gate active; Telegram recovery and durable history pruning skipped"
        );
        return Ok(());
    }

    let (interrupted, expired) = state.recover_actions()?;
    if interrupted > 0 || expired > 0 {
        warn!(interrupted, expired, "recovered Telegram action state");
    }
    let (replayed_updates, review_updates) = state.recover_telegram_updates()?;
    if replayed_updates > 0 || review_updates > 0 {
        warn!(
            replayed_updates,
            review_updates, "recovered Telegram update queue"
        );
    }
    let pruned = state.prune_history()?;
    if pruned > 0 {
        info!(pruned, "pruned old durable history");
    }
    Ok(())
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TorrentLifecycle {
    Downloading,
    Seeding,
    ArchiveReady,
}

#[cfg(test)]
fn torrent_lifecycle(progress: f64, amount_left: i64, state: &str) -> TorrentLifecycle {
    if progress < 1.0 || amount_left > 0 {
        TorrentLifecycle::Downloading
    } else if is_archive_state(state) {
        TorrentLifecycle::ArchiveReady
    } else {
        TorrentLifecycle::Seeding
    }
}

fn archive_activity_state(status: &str) -> ActivityState {
    match status {
        "queued" => ActivityState::Queued,
        "waiting" => ActivityState::Waiting,
        "retry_wait" => ActivityState::Retrying,
        "blocked" | "needs_attention" | "failed" => ActivityState::Failed,
        "complete" | "completed" => ActivityState::Completed,
        _ => ActivityState::Running,
    }
}

fn increment_archive_pipeline(pipeline: &mut ArchivePipelineView, state: ActivityState) {
    match state {
        ActivityState::Queued => pipeline.queued += 1,
        ActivityState::Running => pipeline.running += 1,
        ActivityState::Waiting => pipeline.waiting += 1,
        ActivityState::Retrying => pipeline.retrying += 1,
        ActivityState::Failed => pipeline.failed += 1,
        // The durable completion-event aggregate is the authoritative 24-hour count.
        ActivityState::Completed => {}
    }
}

async fn run_status(
    cfg: &Config,
    json: bool,
    once: bool,
    interval: u64,
    color: ColorPolicy,
) -> Result<()> {
    if json || once || !qb_manager::status_tui::interactive_status_available() {
        return run_status_once(cfg, json, color).await;
    }
    let initial = match collect_status_view(cfg).await {
        Ok(view) => view,
        Err(error) => disconnected_status_view(cfg, status_error_detail(cfg, &error)),
    };
    let terminal_style = TerminalStyle::detect(color, OutputTarget::Stdout);
    qb_manager::status_tui::run_status_tui(
        initial,
        StatusTuiConfig {
            refresh_interval: Duration::from_secs(interval),
            color: terminal_style.color_enabled(),
            color_depth: terminal_style.color_depth(),
            ..StatusTuiConfig::default()
        },
        || collect_status_view(cfg),
    )
    .await?;
    Ok(())
}

fn status_error_detail(cfg: &Config, error: &anyhow::Error) -> String {
    qb_manager::security::redact_diagnostic(
        &format!("{error:#}"),
        &[
            &cfg.qbittorrent.api_key,
            &cfg.qbittorrent.password,
            &cfg.notify.telegram.bot_token,
            &cfg.notify.telegram.webhook.secret_token,
        ],
    )
}

fn disconnected_status_view(cfg: &Config, detail: String) -> StatusViewModel {
    let deployment_gated =
        qb_manager::deployment_gate::DeploymentIngressGate::load(cfg.is_observe())
            .is_ok_and(|gate| gate.is_active());
    StatusViewModel {
        instance: cfg.instance.name.clone(),
        mode: if deployment_gated {
            "OBSERVE · INGRESS GATED"
        } else if cfg.is_observe() {
            "OBSERVE"
        } else {
            "ACTIVE"
        }
        .to_string(),
        generated_at: now_unix().to_string(),
        qbittorrent: ConnectionView {
            connected: false,
            version: None,
            detail: Some(detail.clone()),
        },
        telegram: TransportView {
            mode: if cfg.notify.enabled {
                cfg.notify.telegram.update_mode.as_str().to_string()
            } else {
                "disabled".to_string()
            },
            state: "unknown".to_string(),
            registration_state: "unknown".to_string(),
            ..TransportView::default()
        },
        database_ready: cfg.runtime.state_db.is_file(),
        stale: true,
        stale_detail: Some(detail),
        ..StatusViewModel::default()
    }
}

async fn run_status_once(cfg: &Config, json: bool, color: ColorPolicy) -> Result<()> {
    let deployment_gate =
        qb_manager::deployment_gate::DeploymentIngressGate::load(cfg.is_observe())?;
    let response = qb_manager::control::request(
        Path::new(qb_manager::control::DEFAULT_CONTROL_SOCKET),
        &qb_manager::control::ControlRequest::Status,
    )
    .await
    .context("query qb-manager daemon status snapshot")?;
    let qb = response
        .status
        .context("daemon status response omitted qB snapshot")?;
    let version = qb.version.as_deref().unwrap_or("unknown");
    let total = qb.total;
    let managed = qb.managed;
    let download_speed = qb.download_speed_bytes_sec;
    let upload_speed = qb.upload_speed_bytes_sec;
    let completed = qb.completed;
    let force_started = qb.force_started;
    let errors = qb.errors;
    let downloading = qb.downloading;
    let seeding = qb.seeding;
    let archive_ready = qb.archive_ready;
    let state_initialized = cfg.runtime.state_db.is_file();
    let state = if state_initialized {
        Some(qb_manager::state::StateStore::open_read_only(
            &cfg.runtime.state_db,
        )?)
    } else {
        None
    };
    let (hooks, archives, notifications) = if let Some(state) = &state {
        state.counts()?
    } else {
        (0, 0, 0)
    };
    let archive_phases = state
        .as_ref()
        .map(|state| state.archive_phase_counts())
        .transpose()?
        .unwrap_or_default();
    let executing_actions = state
        .as_ref()
        .map(|state| state.executing_action_count())
        .transpose()?
        .unwrap_or_default();
    let legacy_needs_attention =
        qb_manager::jobs::count_legacy_archive_journals(&cfg.runtime.job_dir)?;
    let quiescent =
        hooks == 0 && archives == 0 && executing_actions == 0 && legacy_needs_attention == 0;
    let catalog = load_library_catalog(cfg)?;
    let statuses = state
        .as_ref()
        .map(|state| state.list_library_snapshot_statuses())
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .map(|status| (status.library_id.clone(), status))
        .collect::<std::collections::HashMap<_, _>>();
    let assignment_count = state
        .as_ref()
        .and_then(|state| {
            state
                .list_torrent_library_assignments_at_epoch(catalog.assignment_epoch)
                .ok()
        })
        .map_or(0, |assignments| assignments.len());
    let library_rows = catalog
        .libraries
        .iter()
        .map(|library| {
            let status = statuses.get(&library.id);
            let total_bytes = fs2::total_space(library.root()).ok();
            let available_bytes = fs2::available_space(library.root()).ok();
            let used_bytes = total_bytes.zip(available_bytes).map(|(total, available)| total.saturating_sub(available));
            serde_json::json!({
                "id": library.id,
                "name": library.name,
                "kind": library_kind_name(library.kind()),
                "path": library.root(),
                "active": library.id == catalog.active_library,
                "enabled": library.enabled,
                "archive_enabled": library.archive_enabled,
                "health": status.map_or("unknown", |status| status.health_state.as_str()),
                "health_message": status.and_then(|status| status.health_message.as_deref()),
                "index": status.map_or("never", |status| status.index_state.as_str()),
                "indexed_at": status.and_then(|status| status.indexed_at),
                "entries": status.map_or(0, |status| status.entry_count),
                "capacity": {
                    "total_bytes": total_bytes,
                    "used_bytes": used_bytes,
                    "available_bytes": available_bytes,
                    "used_percent": total_bytes.zip(used_bytes).and_then(|(total, used)| (total > 0).then_some(used as f64 * 100.0 / total as f64))
                }
            })
        })
        .collect::<Vec<_>>();
    let archive_activities = state
        .as_ref()
        .map(|state| state.archive_activities(100))
        .transpose()?
        .unwrap_or_default();
    let archive_candidates = state
        .as_ref()
        .map(|state| state.archive_candidates(100))
        .transpose()?
        .unwrap_or_default();
    let pending_archive_items = state
        .as_ref()
        .map(|state| state.pending_archive_jobs())
        .transpose()?
        .unwrap_or_default();
    let mut archive_summary = std::collections::BTreeMap::<String, u64>::new();
    let mut seen_hashes = std::collections::HashSet::<String>::new();
    let mut archive_pipeline_items = Vec::new();
    for activity in &archive_activities {
        if !seen_hashes.insert(activity.hash.clone()) {
            continue;
        }
        *archive_summary.entry(activity.status.clone()).or_default() += 1;
        archive_pipeline_items.push(serde_json::to_value(activity)?);
    }
    for job in &pending_archive_items {
        if !seen_hashes.insert(job.hash.clone()) {
            continue;
        }
        let status = if job.state == "needs_attention" {
            "blocked"
        } else if job.last_error.is_some() || job.next_attempt > now_unix() {
            "retry_wait"
        } else {
            "queued"
        };
        *archive_summary.entry(status.to_string()).or_default() += 1;
        archive_pipeline_items.push(serde_json::json!({
            "hash": job.hash,
            "job_id": job.id,
            "name": job.display_name,
            "library_id": job.library_id,
            "phase": job.state,
            "operation": status,
            "status": status,
            "detail": job.last_error,
            "progress": null,
            "current_item": null,
            "started_at": job.created_at,
            "updated_at": job.updated_at,
            "attempts": job.attempts,
            "next_attempt": job.next_attempt
        }));
    }
    for candidate in &archive_candidates {
        if !seen_hashes.insert(candidate.hash.clone()) {
            continue;
        }
        *archive_summary.entry(candidate.status.clone()).or_default() += 1;
        archive_pipeline_items.push(serde_json::to_value(candidate)?);
    }
    let archive_pipeline_total = archive_pipeline_items.len();
    archive_pipeline_items.truncate(100);

    let telegram_updates = state
        .as_ref()
        .map(|state| state.unresolved_telegram_updates(100))
        .transpose()?
        .unwrap_or_default();
    let telegram_counts = state
        .as_ref()
        .map(|state| state.telegram_update_counts())
        .transpose()?
        .unwrap_or_default();
    let telegram_transport = state
        .as_ref()
        .map(|state| state.telegram_transport_status())
        .transpose()?
        .flatten();
    let mut issues = Vec::new();
    let mut archive_issue_hashes = std::collections::HashSet::new();
    if let Some(state) = &state {
        for event in state.unresolved_hook_events(100)? {
            if event.last_error.is_some() || event.state == "dead_letter" {
                issues.push(serde_json::json!({
                    "source":"hook", "id":event.id, "state":event.state,
                    "message":event.last_error, "attempts":event.attempts,
                    "next_attempt":event.next_attempt, "created_at":event.created_at
                }));
            }
        }
        for activity in &archive_activities {
            if matches!(activity.status.as_str(), "blocked" | "retry_wait")
                && archive_issue_hashes.insert(activity.hash.clone())
            {
                issues.push(serde_json::json!({
                    "source":"archive", "id":activity.job_id, "hash":activity.hash,
                    "state":activity.status, "operation":activity.operation,
                    "message":activity.detail.as_deref().unwrap_or("archive activity requires attention"),
                    "updated_at":activity.updated_at
                }));
            }
        }
        for job in &pending_archive_items {
            if (job.last_error.is_some() || job.state == "needs_attention")
                && archive_issue_hashes.insert(job.hash.clone())
            {
                issues.push(serde_json::json!({
                    "source":"archive", "id":job.id, "hash":job.hash,
                    "state":job.state,
                    "message":job.last_error.as_deref().unwrap_or("archive job requires manual attention"),
                    "attempts":job.attempts, "next_attempt":job.next_attempt,
                    "updated_at":job.updated_at
                }));
            }
        }
        for candidate in &archive_candidates {
            if matches!(candidate.status.as_str(), "blocked" | "retry_wait")
                && archive_issue_hashes.insert(candidate.hash.clone())
            {
                issues.push(serde_json::json!({
                    "source":"archive_candidate", "hash":candidate.hash,
                    "library_id":candidate.library_id, "state":candidate.status,
                    "operation":candidate.operation,
                    "message":candidate.detail.as_deref().unwrap_or("archive candidate requires attention"),
                    "updated_at":candidate.updated_at
                }));
            }
        }
        for item in state.unresolved_notifications(100)? {
            if item.last_error.is_some() || item.state == "dead_letter" {
                issues.push(serde_json::json!({
                    "source":"notification", "id":item.id, "state":item.state,
                    "kind":item.kind, "message":item.last_error,
                    "attempts":item.attempts, "next_attempt":item.next_attempt
                }));
            }
        }
    }
    for update in &telegram_updates {
        if matches!(
            update.state.as_str(),
            "needs_review" | "interrupted" | "dead_letter"
        ) {
            issues.push(serde_json::json!({
                "source":"telegram", "id":update.update_id, "state":update.state,
                "message":update.last_error, "attempts":update.attempts,
                "next_attempt":update.next_attempt, "updated_at":update.updated_at
            }));
        }
    }
    if legacy_needs_attention > 0 {
        issues.push(serde_json::json!({
            "source":"legacy_archive", "state":"needs_attention",
            "message":format!("{legacy_needs_attention} legacy archive journal(s) require review")
        }));
    }
    let issue_total = issues.len();
    issues.truncate(100);
    let terminal_style = TerminalStyle::detect(color, OutputTarget::Stdout);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "status_version": 2,
                "generated_at": now_unix(),
                "instance": cfg.instance.name,
                "mode": if cfg.is_observe() { "observe" } else { "active" },
                "deployment_ingress_gated": deployment_gate.is_active(),
                "deployment_ingress_gate": deployment_gate.status(),
                "qbittorrent": {
                    "version": version,
                    "connected": qb.connected,
                    "broker_queue_depth": qb.broker_queue_depth,
                    "broker_inflight": qb.broker_inflight
                },
                "torrents": {
                    "total": total,
                    "managed": managed,
                    "downloading": downloading,
                    "seeding": seeding,
                    "archive_ready": archive_ready
                    ,"completed": completed,
                    "errors": errors,
                    "force_started": force_started,
                    "download_speed_bytes_sec": download_speed,
                    "upload_speed_bytes_sec": upload_speed
                },
                "jobs": {
                    "hooks": hooks,
                    "archives": archives,
                    "notifications": notifications,
                    "archive_phases": archive_phases,
                    "executing_actions": executing_actions,
                    "legacy_needs_attention": legacy_needs_attention
                },
                "quiescent": quiescent,
                "archive_pipeline": {
                    "summary": archive_summary,
                    "total": archive_pipeline_total,
                    "truncated": archive_pipeline_total > archive_pipeline_items.len(),
                    "items": archive_pipeline_items
                },
                "issues": {
                    "total": issue_total,
                    "truncated": issue_total > issues.len(),
                    "items": issues
                },
                "telegram": {
                    "transport": telegram_transport.unwrap_or_else(|| qb_manager::state::TelegramTransportStatus {
                        mode: if cfg.notify.enabled { cfg.notify.telegram.update_mode.as_str() } else { "disabled" }.to_string(),
                        receiver_state: if cfg.notify.enabled { "unknown" } else { "disabled" }.to_string(),
                        registration_state: "unknown".to_string(),
                        ..Default::default()
                    }),
                    "queue": { "counts": telegram_counts, "items": telegram_updates.iter().map(|item| serde_json::json!({
                        "update_id":item.update_id, "kind":item.kind, "state":item.state,
                        "attempts":item.attempts, "next_attempt":item.next_attempt,
                        "last_error":item.last_error, "created_at":item.created_at,
                        "updated_at":item.updated_at
                    })).collect::<Vec<_>>() }
                },
                "libraries": {
                    "active": catalog.active_library,
                    "revision": catalog.revision,
                    "assignment_epoch": catalog.assignment_epoch,
                    "per_torrent_assignments": assignment_count,
                    "items": library_rows
                },
                "state": {
                    "initialized": state_initialized,
                    "path": cfg.runtime.state_db
                }
            }))?
        );
    } else {
        status_heading("QB-MANAGER", terminal_style);
        println!("  Instance       {}", cfg.instance.name);
        println!(
            "  Mode           {}",
            if cfg.is_observe() {
                terminal_style.badge(Tone::Warning, "OBSERVE")
            } else {
                terminal_style.badge(Tone::Success, "ACTIVE")
            }
        );
        println!(
            "  Ingress gate   {}",
            if deployment_gate.is_active() {
                terminal_style.badge(Tone::Warning, "DEPLOYMENT GATED")
            } else {
                terminal_style.badge(Tone::Success, "OPEN")
            }
        );
        println!(
            "  Automation     tag-new={}  clear-force={}",
            cfg.safety.auto_tag_new_torrents, cfg.safety.clear_force_start_on_download_complete
        );
        println!();
        status_heading("QBITTORRENT", terminal_style);
        println!("  Version        {version}");
        println!("  Tasks          {managed} managed / {total} total  ·  {completed} complete  ·  {errors} error");
        println!("  Lifecycle      {downloading} downloading  ·  {seeding} seeding  ·  {archive_ready} archive ready");
        println!(
            "  Transfer       ↓ {}/s  ·  ↑ {}/s",
            human_bytes(download_speed),
            human_bytes(upload_speed)
        );
        println!("  Force Start    {force_started}");
        println!(
            "  Broker         queue={}  ·  {}",
            qb.broker_queue_depth,
            if qb.broker_inflight { "active" } else { "idle" }
        );
        println!();
        status_heading("JOBS", terminal_style);
        println!("  Hooks          {hooks}");
        println!("  Archives       {archives}");
        println!("  Phases         {archive_phases:?}");
        println!("  Executing      {executing_actions}");
        println!("  Legacy review  {legacy_needs_attention}");
        println!("  Notifications  {notifications}");
        println!("  Quiescent      {quiescent}");
        for item in archive_pipeline_items.iter().take(8) {
            println!(
                "  {:12}  {:18}  {}",
                item.get("phase")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("candidate"),
                item.get("operation")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("waiting"),
                item.get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("—")
            );
        }
        if issue_total > 0 {
            println!();
            status_heading("ATTENTION", terminal_style);
            for issue in issues.iter().take(8) {
                println!(
                    "  {}  {}  {}",
                    terminal_style.badge(
                        Tone::Error,
                        issue
                            .get("source")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("issue")
                    ),
                    issue
                        .get("state")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown"),
                    issue
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("needs attention")
                );
            }
        }
        println!();
        status_heading("TELEGRAM", terminal_style);
        let local_queued = telegram_counts
            .iter()
            .filter(|(state, _)| state.as_str() != "completed")
            .map(|(_, count)| *count)
            .sum::<u64>();
        if let Some(transport) = &telegram_transport {
            let transport_tone = if transport.receiver_state == "healthy"
                && matches!(
                    transport.registration_state.as_str(),
                    "registered" | "disabled"
                ) {
                Tone::Success
            } else if transport.receiver_state == "disabled" {
                Tone::Muted
            } else {
                Tone::Warning
            };
            println!(
                "  Transport      {}  mode={}  registration={}",
                terminal_style.badge(transport_tone, &transport.receiver_state),
                transport.mode,
                transport.registration_state
            );
            println!(
                "  Queue          {local_queued} local  ·  {} remote",
                transport.remote_pending
            );
            if let Some(detail) = &transport.last_error {
                println!("  Detail         {}", cli_field(detail));
            }
        } else {
            println!(
                "  Transport      {}",
                terminal_style.badge(
                    if cfg.notify.enabled {
                        Tone::Warning
                    } else {
                        Tone::Muted
                    },
                    if cfg.notify.enabled {
                        "unknown"
                    } else {
                        "disabled"
                    }
                )
            );
            println!("  Queue          {local_queued} local");
        }
        println!();
        status_heading("LIBRARIES", terminal_style);
        println!(
            "  Default archive library  {}  ·  revision {}  ·  {} assignment(s)",
            catalog.active_library, catalog.revision, assignment_count
        );
        for library in &library_rows {
            let active = if library["active"].as_bool() == Some(true) {
                " · DEFAULT"
            } else {
                ""
            };
            println!(
                "\n  ● {}  [{}{}]",
                library["id"].as_str().unwrap_or("?"),
                library["kind"].as_str().unwrap_or("?").to_ascii_uppercase(),
                active
            );
            println!(
                "    Path         {}",
                library["path"].as_str().unwrap_or("")
            );
            println!(
                "    State        health={}  index={}  entries={}",
                library["health"].as_str().unwrap_or("unknown"),
                library["index"].as_str().unwrap_or("never"),
                library["entries"].as_u64().unwrap_or(0)
            );
            if let (Some(total), Some(used), Some(available)) = (
                library
                    .pointer("/capacity/total_bytes")
                    .and_then(|v| v.as_u64()),
                library
                    .pointer("/capacity/used_bytes")
                    .and_then(|v| v.as_u64()),
                library
                    .pointer("/capacity/available_bytes")
                    .and_then(|v| v.as_u64()),
            ) {
                let percent = if total > 0 {
                    used as f64 * 100.0 / total as f64
                } else {
                    0.0
                };
                println!(
                    "    Capacity     {} used / {} total  ({percent:.1}%)  ·  {} free",
                    human_bytes(used),
                    human_bytes(total),
                    human_bytes(available)
                );
            } else {
                println!("    Capacity     unavailable");
            }
        }
        println!();
        status_heading("DATABASE", terminal_style);
        println!(
            "  State          {}",
            if state_initialized {
                "READY"
            } else {
                "NOT INITIALIZED"
            }
        );
        println!("  Path           {}", cfg.runtime.state_db.display());
    }
    Ok(())
}

async fn collect_status_view(cfg: &Config) -> Result<StatusViewModel> {
    use std::collections::HashSet;

    let deployment_gate =
        qb_manager::deployment_gate::DeploymentIngressGate::load(cfg.is_observe())?;
    let response = qb_manager::control::request(
        Path::new(qb_manager::control::DEFAULT_CONTROL_SOCKET),
        &qb_manager::control::ControlRequest::Status,
    )
    .await
    .context("query qb-manager daemon status snapshot")?;
    let qb = response
        .status
        .context("daemon status response omitted qB snapshot")?;
    let version = qb.version.clone();
    let qb_error = qb.detail.clone();

    let state_initialized = cfg.runtime.state_db.is_file();
    let state = state_initialized
        .then(|| qb_manager::state::StateStore::open_read_only(&cfg.runtime.state_db))
        .transpose()?;
    let (hooks, archives, notifications) = state
        .as_ref()
        .map(|state| state.counts())
        .transpose()?
        .unwrap_or_default();
    let executing_actions = state
        .as_ref()
        .map(|state| state.executing_action_count())
        .transpose()?
        .unwrap_or_default();
    let legacy_needs_attention =
        qb_manager::jobs::count_legacy_archive_journals(&cfg.runtime.job_dir)?;
    let quiescent =
        hooks == 0 && archives == 0 && executing_actions == 0 && legacy_needs_attention == 0;

    let catalog = load_library_catalog_read_only(cfg)?;
    let snapshot_statuses = state
        .as_ref()
        .map(|state| state.list_library_snapshot_statuses())
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .map(|status| (status.library_id.clone(), status))
        .collect::<HashMap<_, _>>();
    let libraries = catalog
        .libraries
        .iter()
        .map(|library| {
            let status = snapshot_statuses.get(&library.id);
            let total_bytes = fs2::total_space(library.root()).ok();
            let available_bytes = fs2::available_space(library.root()).ok();
            let used_bytes = total_bytes
                .zip(available_bytes)
                .map(|(total, available)| total.saturating_sub(available));
            let health = match status.map(|status| status.health_state.as_str()) {
                Some("healthy") => HealthState::Healthy,
                Some("degraded") => HealthState::Degraded,
                Some("offline") => HealthState::Offline,
                _ => HealthState::Unknown,
            };
            LibraryView {
                id: library.id.clone(),
                name: library.name.clone(),
                kind: library_kind_name(library.kind()).to_string(),
                active: library.id == catalog.active_library,
                enabled: library.enabled,
                archive_enabled: library.archive_enabled,
                health,
                health_detail: status.and_then(|status| status.health_message.clone()),
                index_state: status
                    .map_or("never", |status| status.index_state.as_str())
                    .to_string(),
                entries: status.map_or(0, |status| status.entry_count),
                used_bytes,
                total_bytes,
                available_bytes,
                stale: status.is_none_or(|status| status.index_state != "fresh"),
            }
        })
        .collect();

    let archive_activities = state
        .as_ref()
        .map(|state| state.archive_activities(100))
        .transpose()?
        .unwrap_or_default();
    let pending_archive_items = state
        .as_ref()
        .map(|state| state.pending_archive_jobs())
        .transpose()?
        .unwrap_or_default();
    let archive_candidates = state
        .as_ref()
        .map(|state| state.archive_candidates(100))
        .transpose()?
        .unwrap_or_default();

    let mut pipeline = ArchivePipelineView::default();
    let mut seen = HashSet::new();
    if let Some(state) = &state {
        let completed_cutoff = now_unix().saturating_sub(24 * 60 * 60);
        pipeline.completed_recently = state.recent_archive_completion_count(completed_cutoff)?;
    }
    for activity in &archive_activities {
        seen.insert(activity.hash.clone());
        let state_view = archive_activity_state(&activity.status);
        increment_archive_pipeline(&mut pipeline, state_view);
        let mut progress = ProgressView::default();
        if let Some(value) = &activity.progress {
            if value.unit == "bytes" {
                progress.bytes_done = value.current;
                progress.bytes_total = Some(value.total);
            } else {
                progress.files_done = value.current;
                progress.files_total = Some(value.total);
            }
        }
        pipeline.items.push(ArchiveActivityView {
            job_id: activity.job_id.clone().unwrap_or_default(),
            name: activity.name.clone(),
            library: activity
                .library_id
                .clone()
                .unwrap_or_else(|| "—".to_string()),
            phase: activity
                .phase
                .clone()
                .unwrap_or_else(|| "candidate".to_string()),
            operation: activity.operation.clone(),
            state: state_view,
            progress,
            current_file: activity.current_item.clone(),
            detail: activity.detail.clone(),
            updated_at: Some(activity.updated_at.to_string()),
        });
    }
    for job in &pending_archive_items {
        if !seen.insert(job.hash.clone()) {
            continue;
        }
        let state_view = if job.state == "needs_attention" {
            ActivityState::Failed
        } else if job.last_error.is_some() || job.next_attempt > now_unix() {
            ActivityState::Retrying
        } else {
            ActivityState::Queued
        };
        increment_archive_pipeline(&mut pipeline, state_view);
        pipeline.items.push(ArchiveActivityView {
            job_id: job.id.clone(),
            name: if job.display_name.is_empty() {
                Path::new(&job.destination)
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| job.hash.clone())
            } else {
                job.display_name.clone()
            },
            library: job.library_id.clone(),
            phase: job.state.clone(),
            operation: match state_view {
                ActivityState::Failed => "blocked",
                ActivityState::Retrying => "retry_wait",
                _ => "queued",
            }
            .to_string(),
            state: state_view,
            progress: ProgressView::default(),
            current_file: None,
            detail: job.last_error.clone(),
            updated_at: Some(job.updated_at.to_string()),
        });
    }
    for candidate in &archive_candidates {
        if !seen.insert(candidate.hash.clone()) {
            continue;
        }
        let state_view = archive_activity_state(&candidate.status);
        increment_archive_pipeline(&mut pipeline, state_view);
        pipeline.items.push(ArchiveActivityView {
            job_id: String::new(),
            name: candidate.name.clone(),
            library: candidate
                .library_id
                .clone()
                .unwrap_or_else(|| "—".to_string()),
            phase: "candidate".to_string(),
            operation: candidate.operation.clone(),
            state: state_view,
            progress: ProgressView::default(),
            current_file: None,
            detail: candidate.detail.clone(),
            updated_at: Some(candidate.updated_at.to_string()),
        });
    }
    pipeline.total_items = pipeline.items.len();
    pipeline.items.truncate(100);

    let telegram_status = state
        .as_ref()
        .map(|state| state.telegram_transport_status())
        .transpose()?
        .flatten();
    let telegram_counts = state
        .as_ref()
        .map(|state| state.telegram_update_counts())
        .transpose()?
        .unwrap_or_default();
    let queued_updates = telegram_counts
        .iter()
        .filter(|(state, _)| state.as_str() != "completed")
        .map(|(_, count)| *count as usize)
        .sum();
    let telegram = telegram_status.as_ref().map_or_else(
        || TransportView {
            mode: if cfg.notify.enabled {
                cfg.notify.telegram.update_mode.as_str().to_string()
            } else {
                "disabled".to_string()
            },
            state: if cfg.notify.enabled {
                "unknown"
            } else {
                "disabled"
            }
            .to_string(),
            registration_state: if cfg.notify.enabled {
                "unknown"
            } else {
                "disabled"
            }
            .to_string(),
            queued_updates,
            remote_pending: 0,
            detail: None,
        },
        |transport| TransportView {
            mode: transport.mode.clone(),
            state: transport.receiver_state.clone(),
            registration_state: transport.registration_state.clone(),
            queued_updates,
            remote_pending: usize::try_from(transport.remote_pending).unwrap_or(usize::MAX),
            detail: transport.last_error.clone(),
        },
    );

    let mut issues = Vec::new();
    let mut archive_issue_hashes = HashSet::new();
    if let Some(state) = &state {
        for event in state.unresolved_hook_events(100)? {
            if event.last_error.is_some() || event.state == "dead_letter" {
                issues.push(IssueView {
                    source: "hook".to_string(),
                    summary: event.last_error.unwrap_or_else(|| event.event_type.clone()),
                    level: if event.state == "dead_letter" {
                        IssueLevel::Error
                    } else {
                        IssueLevel::Warning
                    },
                    state: event.state,
                    retry_at: (event.next_attempt > 0).then(|| event.next_attempt.to_string()),
                    occurred_at: Some(event.created_at.to_string()),
                });
            }
        }
        for activity in &archive_activities {
            if matches!(activity.status.as_str(), "blocked" | "retry_wait")
                && archive_issue_hashes.insert(activity.hash.clone())
            {
                issues.push(IssueView {
                    source: "archive".to_string(),
                    summary: activity
                        .detail
                        .clone()
                        .unwrap_or_else(|| "archive activity requires attention".to_string()),
                    level: if activity.status == "blocked" {
                        IssueLevel::Error
                    } else {
                        IssueLevel::Warning
                    },
                    state: activity.status.clone(),
                    retry_at: None,
                    occurred_at: Some(activity.updated_at.to_string()),
                });
            }
        }
        for job in &pending_archive_items {
            if (job.last_error.is_some() || job.state == "needs_attention")
                && archive_issue_hashes.insert(job.hash.clone())
            {
                issues.push(IssueView {
                    source: "archive".to_string(),
                    summary: job
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "archive job requires manual attention".to_string()),
                    level: if job.state == "needs_attention" {
                        IssueLevel::Error
                    } else {
                        IssueLevel::Warning
                    },
                    state: job.state.clone(),
                    retry_at: (job.next_attempt > 0).then(|| job.next_attempt.to_string()),
                    occurred_at: Some(job.updated_at.to_string()),
                });
            }
        }
        for candidate in &archive_candidates {
            if matches!(candidate.status.as_str(), "blocked" | "retry_wait")
                && archive_issue_hashes.insert(candidate.hash.clone())
            {
                issues.push(IssueView {
                    source: "archive_candidate".to_string(),
                    summary: candidate
                        .detail
                        .clone()
                        .unwrap_or_else(|| "archive candidate requires attention".to_string()),
                    level: if candidate.status == "blocked" {
                        IssueLevel::Error
                    } else {
                        IssueLevel::Warning
                    },
                    state: candidate.status.clone(),
                    retry_at: None,
                    occurred_at: Some(candidate.updated_at.to_string()),
                });
            }
        }
        for item in state.unresolved_notifications(100)? {
            if let Some(error) = item.last_error {
                issues.push(IssueView {
                    source: "notification".to_string(),
                    summary: error,
                    level: if item.state == "dead_letter" {
                        IssueLevel::Error
                    } else {
                        IssueLevel::Warning
                    },
                    state: item.state,
                    retry_at: (item.next_attempt > 0).then(|| item.next_attempt.to_string()),
                    occurred_at: None,
                });
            }
        }
        for update in state.unresolved_telegram_updates(100)? {
            if matches!(
                update.state.as_str(),
                "needs_review" | "dead_letter" | "interrupted"
            ) {
                issues.push(IssueView {
                    source: "telegram".to_string(),
                    summary: update
                        .last_error
                        .unwrap_or_else(|| "Telegram update needs attention".to_string()),
                    level: IssueLevel::Error,
                    state: update.state,
                    retry_at: (update.next_attempt > 0).then(|| update.next_attempt.to_string()),
                    occurred_at: Some(update.updated_at.to_string()),
                });
            }
        }
    }
    if let Some(transport) = &telegram_status {
        let degraded = !matches!(transport.receiver_state.as_str(), "healthy" | "disabled")
            || !matches!(
                transport.registration_state.as_str(),
                "registered" | "disabled" | "unknown"
            )
            || transport.last_error.is_some();
        if degraded {
            issues.push(IssueView {
                source: "telegram_transport".to_string(),
                summary: transport.last_error.clone().unwrap_or_else(|| {
                    format!(
                        "receiver={} registration={}",
                        transport.receiver_state, transport.registration_state
                    )
                }),
                level: if matches!(
                    transport.registration_state.as_str(),
                    "mismatch" | "remote_error" | "inspection_failed"
                ) {
                    IssueLevel::Error
                } else {
                    IssueLevel::Warning
                },
                state: transport.registration_state.clone(),
                retry_at: None,
                occurred_at: transport.last_error_at.map(|value| value.to_string()),
            });
        }
    }
    if let Some(detail) = &qb_error {
        issues.push(IssueView {
            source: "qbittorrent".to_string(),
            summary: detail.clone(),
            level: IssueLevel::Error,
            state: "disconnected".to_string(),
            retry_at: None,
            occurred_at: Some(now_unix().to_string()),
        });
    }
    if legacy_needs_attention > 0 {
        issues.push(IssueView {
            source: "legacy_archive".to_string(),
            summary: format!("{legacy_needs_attention} legacy archive journal(s) need review"),
            level: IssueLevel::Error,
            state: "needs_attention".to_string(),
            retry_at: None,
            occurred_at: None,
        });
    }
    if deployment_gate.is_active() {
        issues.push(IssueView {
            source: "deployment_gate".to_string(),
            summary: "atomic deployment validation is blocking all external input and notification delivery"
                .to_string(),
            level: IssueLevel::Warning,
            state: "ingress_gated".to_string(),
            retry_at: None,
            occurred_at: deployment_gate
                .marker()
                .map(|marker| marker.created_at.to_string()),
        });
    }
    let issue_total = issues.len();
    issues.truncate(100);

    Ok(StatusViewModel {
        instance: cfg.instance.name.clone(),
        mode: if deployment_gate.is_active() {
            "OBSERVE · INGRESS GATED"
        } else if cfg.is_observe() {
            "OBSERVE"
        } else {
            "ACTIVE"
        }
        .to_string(),
        generated_at: now_unix().to_string(),
        qbittorrent: ConnectionView {
            connected: qb.connected,
            version,
            detail: qb_error.clone(),
        },
        torrents: TorrentSummaryView {
            total: qb.total,
            managed: qb.managed,
            downloading: qb.downloading,
            seeding: qb.seeding,
            archive_ready: qb.archive_ready,
            errors: qb.errors,
            download_speed_bytes_sec: qb.download_speed_bytes_sec,
            upload_speed_bytes_sec: qb.upload_speed_bytes_sec,
        },
        jobs: JobSummaryView {
            hooks: hooks as usize,
            archives: archives as usize,
            notifications: notifications as usize,
            executing_actions: executing_actions as usize,
            legacy_needs_attention: legacy_needs_attention as usize,
        },
        archive: pipeline,
        libraries,
        issues,
        issue_total,
        telegram,
        database_ready: state_initialized,
        quiescent,
        stale: qb_error.is_some(),
        stale_detail: qb_error,
    })
}

fn status_heading(title: &str, style: TerminalStyle) {
    println!("{}", style.heading(title, 60));
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DoctorLevel {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
struct DoctorCheck {
    level: DoctorLevel,
    name: String,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

fn doctor_check(
    checks: &mut Vec<DoctorCheck>,
    level: DoctorLevel,
    name: impl Into<String>,
    detail: impl Into<String>,
    fix: Option<impl Into<String>>,
) {
    checks.push(DoctorCheck {
        level,
        name: name.into(),
        detail: detail.into(),
        fix: fix.map(Into::into),
    });
}

async fn check_binary(bin: &str) -> Result<()> {
    let mut command = tokio::process::Command::new(bin);
    qb_manager::command::harden_tokio_environment(&mut command);
    command.arg("-version").kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .with_context(|| format!("{bin} timed out after 10s"))??;
    if !output.status.success() {
        bail!("exit {}", output.status);
    }
    Ok(())
}

async fn run_doctor(cfg: &Config, json: bool) -> Result<()> {
    let mut checks = Vec::new();
    let mut client = QbClient::new(cfg)?;
    let daemon_qb = qb_manager::control::request(
        Path::new(qb_manager::control::DEFAULT_CONTROL_SOCKET),
        &qb_manager::control::ControlRequest::Status,
    )
    .await
    .ok()
    .and_then(|response| response.status);
    let qb_check = if let Some(status) = &daemon_qb {
        if status.connected {
            Ok(status
                .version
                .clone()
                .unwrap_or_else(|| "unknown".to_string()))
        } else {
            Err(anyhow::anyhow!(
                "{}",
                status
                    .detail
                    .as_deref()
                    .unwrap_or("daemon snapshot is stale")
            ))
        }
    } else {
        // Doctor remains useful before first installation. This is an explicit offline diagnostic
        // exception; when the daemon exists it always consumes the broker status above.
        client.version().await
    };
    match qb_check {
        Ok(version) => doctor_check(
            &mut checks,
            DoctorLevel::Pass,
            "qbittorrent",
            format!("connected to {version}"),
            None::<String>,
        ),
        Err(error) => {
            doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                "qbittorrent",
                format!("{error:#}"),
                Some("check qbittorrent.endpoint, credentials, and container networking"),
            );
        }
    }
    if cfg.safety.clear_force_start_on_download_complete {
        let share_limit_action = if daemon_qb.is_some() {
            qb_manager::control::request(
                Path::new(qb_manager::control::DEFAULT_CONTROL_SOCKET),
                &qb_manager::control::ControlRequest::ShareLimitActionIsStop,
            )
            .await
            .and_then(|response| {
                response
                    .share_limit_action_is_stop
                    .context("daemon response omitted qB share-limit action")
            })
        } else {
            client.share_limit_action_is_stop().await
        };
        match share_limit_action {
            Ok(true) => doctor_check(
                &mut checks,
                DoctorLevel::Pass,
                "qb_share_limit_action",
                "Stop (safe for archive handoff)",
                None::<String>,
            ),
            Ok(false) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                "qb_share_limit_action",
                "not Stop; qBittorrent may remove torrents or payloads at the share limit",
                Some("set qBittorrent share ratio limiting action to Stop"),
            ),
            Err(error) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                "qb_share_limit_action",
                format!("{error:#}"),
                Some("verify qBittorrent preferences API access"),
            ),
        }
    }
    if cfg.paths.download_dir.is_dir() {
        doctor_check(
            &mut checks,
            DoctorLevel::Pass,
            "download_dir",
            cfg.paths.download_dir.display().to_string(),
            None::<String>,
        );
    } else {
        doctor_check(
            &mut checks,
            DoctorLevel::Fail,
            "download_dir",
            format!("{} is not a directory", cfg.paths.download_dir.display()),
            Some(format!(
                "create {} and grant the service user access",
                cfg.paths.download_dir.display()
            )),
        );
    }
    match load_library_catalog(cfg) {
        Ok(catalog) => {
            let index_statuses = if cfg.runtime.state_db.is_file() {
                qb_manager::state::StateStore::open_read_only(&cfg.runtime.state_db)
                    .and_then(|state| state.list_library_snapshot_statuses())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|status| (status.library_id.clone(), status))
                    .collect::<std::collections::HashMap<_, _>>()
            } else {
                std::collections::HashMap::new()
            };
            doctor_check(
                &mut checks,
                DoctorLevel::Pass,
                "library_catalog",
                format!(
                    "{} libraries; active={} revision={}",
                    catalog.libraries.len(),
                    catalog.active_library,
                    catalog.revision
                ),
                None::<String>,
            );
            for library in &catalog.libraries {
                let check_name = format!("library.{}", library.id);
                if !library.enabled {
                    doctor_check(
                        &mut checks,
                        DoctorLevel::Pass,
                        check_name,
                        "disabled; live health and index checks skipped",
                        None::<String>,
                    );
                    continue;
                }
                match check_one_library(library, false) {
                    Ok(detail) => doctor_check(
                        &mut checks,
                        DoctorLevel::Pass,
                        check_name.clone(),
                        detail,
                        None::<String>,
                    ),
                    Err(error) => {
                        let required = cfg.archive.enabled
                            && library.id == catalog.active_library
                            && library.archive_enabled;
                        doctor_check(
                            &mut checks,
                            if required {
                                DoctorLevel::Fail
                            } else {
                                DoctorLevel::Warn
                            },
                            check_name.clone(),
                            format!("{error:#}"),
                            Some(if library.kind() == LibraryKind::RcloneMount {
                                "restore the fuse.rclone mount and verify the remote/config"
                            } else {
                                "create the directory and grant the service user access"
                            }),
                        );
                    }
                }
                let index_name = format!("library_index.{}", library.id);
                if let Some(status) = index_statuses.get(&library.id) {
                    let expired = status.indexed_at.is_none_or(|indexed_at| {
                        now_unix().saturating_sub(indexed_at)
                            >= i64::try_from(library.index_interval_secs).unwrap_or(i64::MAX)
                    });
                    let fresh = status.index_state == "fresh" && !expired;
                    doctor_check(
                        &mut checks,
                        if fresh {
                            DoctorLevel::Pass
                        } else {
                            DoctorLevel::Warn
                        },
                        index_name,
                        format!(
                            "state={} entries={} indexed_at={}",
                            if expired {
                                "stale"
                            } else {
                                &status.index_state
                            },
                            status.entry_count,
                            status
                                .indexed_at
                                .map(|value| value.to_string())
                                .unwrap_or_else(|| "never".to_string())
                        ),
                        (!fresh).then_some("run `qb lib refresh` and inspect library health"),
                    );
                } else {
                    doctor_check(
                        &mut checks,
                        DoctorLevel::Warn,
                        index_name,
                        "index has never been built",
                        Some("run `qb lib refresh`"),
                    );
                }
            }
            if cfg.uses_library_catalog() && !cfg.libraries.catalog_file.is_file() {
                doctor_check(
                    &mut checks,
                    DoctorLevel::Fail,
                    "library_catalog_file",
                    format!("{} is not a file", cfg.libraries.catalog_file.display()),
                    Some("run `qb lib migrate` or install libraries.example.yaml"),
                );
            }
        }
        Err(error) => doctor_check(
            &mut checks,
            DoctorLevel::Fail,
            "library_catalog",
            format!("{error:#}"),
            Some("fix the catalog or run `qb lib migrate --dry-run`"),
        ),
    }
    let state_parent = cfg
        .runtime
        .state_db
        .parent()
        .unwrap_or_else(|| Path::new("."));
    doctor_check(
        &mut checks,
        if state_parent.is_dir() {
            DoctorLevel::Pass
        } else {
            DoctorLevel::Fail
        },
        "state_dir",
        state_parent.display().to_string(),
        (!state_parent.is_dir())
            .then(|| format!("create {} for durable state", state_parent.display())),
    );

    for (enabled, name, bin) in [
        (
            cfg.codec_check.enabled,
            "ffprobe",
            cfg.codec_check.ffprobe_path.as_str(),
        ),
        (
            cfg.faststart.enabled,
            "ffmpeg",
            cfg.faststart.ffmpeg_path.as_str(),
        ),
    ] {
        if !enabled {
            continue;
        }
        match check_binary(bin).await {
            Ok(()) => doctor_check(&mut checks, DoctorLevel::Pass, name, bin, None::<String>),
            Err(error) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                name,
                format!("{error:#}"),
                Some(format!("install {name} or update its configured path")),
            ),
        }
    }

    doctor_check(
        &mut checks,
        if cfg.is_observe() {
            DoctorLevel::Warn
        } else {
            DoctorLevel::Pass
        },
        "safety_mode",
        if cfg.is_observe() {
            "observe mode: mutations are disabled"
        } else {
            "active mode with required tag scope"
        },
        cfg.is_observe()
            .then_some("after dry-run review, set safety.mode to active when ready"),
    );
    if !cfg.qbittorrent.api_key.is_empty()
        && cfg.qbittorrent.auth.api_key_file.as_os_str().is_empty()
    {
        doctor_check(
            &mut checks,
            DoctorLevel::Warn,
            "qb_credentials",
            "an inline API key is configured",
            Some("move it to qbittorrent.auth.api_key_file with mode 0600"),
        );
    }
    for (name, path) in [
        ("qb_api_key_file", &cfg.qbittorrent.auth.api_key_file),
        ("telegram_token_file", &cfg.notify.telegram.bot_token_file),
    ] {
        if path.as_os_str().is_empty() {
            continue;
        }
        match secret_permissions(path) {
            Ok(true) => doctor_check(
                &mut checks,
                DoctorLevel::Pass,
                name,
                format!("{} has private permissions", path.display()),
                None::<String>,
            ),
            Ok(false) => doctor_check(
                &mut checks,
                DoctorLevel::Warn,
                name,
                format!("{} is readable by group or others", path.display()),
                Some(format!("chmod 600 {}", path.display())),
            ),
            Err(error) => doctor_check(
                &mut checks,
                DoctorLevel::Fail,
                name,
                format!("{error:#}"),
                Some("create the credential file and grant only the service user access"),
            ),
        }
    }

    let managed_scope = if let Some(status) = daemon_qb {
        Some((status.managed, status.total))
    } else {
        client.list_torrents().await.ok().map(|torrents| {
            let managed = torrents
                .iter()
                .filter(|torrent| cfg.tags_are_managed(&torrent.tags))
                .count();
            (managed, torrents.len())
        })
    };
    if let Some((managed, total)) = managed_scope {
        doctor_check(
            &mut checks,
            if managed == 0 {
                DoctorLevel::Warn
            } else {
                DoctorLevel::Pass
            },
            "managed_scope",
            format!("{managed}/{total} torrents have all required tags",),
            (managed == 0).then_some("tag intended torrents with every safety.required_tags value"),
        );
    }

    let failed = checks.iter().any(|check| check.level == DoctorLevel::Fail);
    let warnings = checks
        .iter()
        .filter(|check| check.level == DoctorLevel::Warn)
        .count();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": !failed,
                "warnings": warnings,
                "checks": checks
            }))?
        );
    } else {
        print_cli_heading("SYSTEM DOCTOR");
        let mut table = Table::new(["STATUS", "CHECK", "DETAIL", "NEXT STEP"]);
        for check in &checks {
            let (level, tone) = match check.level {
                DoctorLevel::Pass => ("PASS", Tone::Success),
                DoctorLevel::Warn => ("WARN", Tone::Warning),
                DoctorLevel::Fail => ("FAIL", Tone::Error),
            };
            table.push_row([
                TableCell::new(level).tone(tone),
                TableCell::new(check.name.clone()).tone(Tone::Primary),
                TableCell::new(cli_field(&check.detail)),
                TableCell::new(
                    check
                        .fix
                        .as_deref()
                        .map(cli_field)
                        .unwrap_or_else(|| "—".to_string()),
                )
                .tone(if check.fix.is_some() {
                    Tone::Queue
                } else {
                    Tone::Muted
                }),
            ]);
        }
        print_cli_table(&table);
        println!();
        let passed = checks
            .iter()
            .filter(|check| check.level == DoctorLevel::Pass)
            .count();
        print_cli_result(
            if failed { Tone::Error } else { Tone::Success },
            if failed { "attention" } else { "ready" },
            format!(
                "{passed} passed  ·  {warnings} warning(s)  ·  {} failed",
                checks.len().saturating_sub(passed + warnings)
            ),
        );
    }
    if failed {
        bail!("doctor found one or more problems")
    }
    Ok(())
}

#[cfg(unix)]
fn secret_permissions(path: &Path) -> Result<bool> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("read credential metadata {}", path.display()))?;
    let mode = metadata.permissions().mode() & 0o777;
    // SAFETY: geteuid/getegid have no preconditions and do not mutate process state.
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    Ok(!metadata.file_type().is_symlink()
        && metadata.is_file()
        && ((metadata.uid() == uid && mode == 0o600)
            || (metadata.uid() == 0 && metadata.gid() == gid && mode == 0o640)))
}

#[cfg(not(unix))]
fn secret_permissions(path: &Path) -> Result<bool> {
    Ok(std::fs::metadata(path)?.is_file())
}
