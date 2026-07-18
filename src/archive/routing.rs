fn prepare_destination_root(target: &Library, catalog_revision: u64) -> Result<PathBuf> {
    prepare_workspace_root(target)?;
    match &target.backend {
        LibraryBackend::Local { root, .. } => {
            let metadata = fs::symlink_metadata(root)
                .with_context(|| format!("inspect destination root {}", root.display()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                bail!(
                    "local destination root must already exist as a real directory: {}",
                    root.display()
                );
            }
            let canonical = fs::canonicalize(root)
                .with_context(|| format!("canonicalize {}", root.display()))?;
            if canonical != *root {
                bail!(
                    "local destination root must be canonical and cannot traverse symlinks: {}",
                    root.display()
                );
            }
            Ok(canonical)
        }
        LibraryBackend::RcloneMount { mount_path, .. } => {
            rclone_backend_for_target(target, catalog_revision)?
                .check_ready()
                .context("rclone library is not ready; torrent remains attached")?;
            fs::canonicalize(mount_path)
                .with_context(|| format!("canonicalize {}", mount_path.display()))
        }
    }
}
fn library_with_canonical_root(target: &Library, root: &Path) -> Library {
    let mut target = target.clone();
    match &mut target.backend {
        LibraryBackend::Local {
            root: local_root, ..
        } => *local_root = root.to_path_buf(),
        LibraryBackend::RcloneMount { mount_path, .. } => *mount_path = root.to_path_buf(),
    }
    target
}

fn report_archive_activity(
    state: &StateStore,
    job: &ArchiveJobRecord,
    operation: &str,
    status: &str,
    detail: Option<&str>,
    progress: Option<(u64, u64, &str)>,
    current_item: Option<&Path>,
) {
    let now = archive_now_unix();
    let phase = state
        .archive_job(&job.hash)
        .ok()
        .flatten()
        .map(|current| current.state)
        .unwrap_or_else(|| job.state.clone());
    let activity = ArchiveActivity {
        hash: job.hash.clone(),
        job_id: Some(job.id.clone()),
        name: if job.display_name.is_empty() {
            Path::new(&job.destination)
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| job.hash.clone())
        } else {
            job.display_name.clone()
        },
        library_id: Some(job.library_id.clone()),
        phase: Some(phase),
        operation: operation.to_string(),
        status: status.to_string(),
        detail: detail.map(str::to_string),
        progress: progress.map(|(current, total, unit)| ArchiveProgress {
            current,
            total,
            unit: unit.to_string(),
        }),
        current_item: current_item.map(|path| path.to_string_lossy().into_owned()),
        started_at: now,
        updated_at: now,
    };
    if let Err(error) = state.set_archive_activity(&activity) {
        warn!(%error, hash = %job.hash, operation, "archive telemetry update failed");
    }
}

fn record_archive_event(
    state: &StateStore,
    job: &ArchiveJobRecord,
    operation: &str,
    level: &str,
    message: &str,
) {
    record_archive_event_with_progress(state, job, operation, level, message, None);
}

fn record_archive_event_with_progress(
    state: &StateStore,
    job: &ArchiveJobRecord,
    operation: &str,
    level: &str,
    message: &str,
    progress: Option<(u64, u64, &str)>,
) {
    let phase = state
        .archive_job(&job.hash)
        .ok()
        .flatten()
        .map(|current| current.state)
        .unwrap_or_else(|| job.state.clone());
    let event = ArchiveEvent {
        id: Uuid::new_v4().simple().to_string(),
        hash: job.hash.clone(),
        job_id: Some(job.id.clone()),
        phase: Some(phase),
        operation: operation.to_string(),
        level: level.to_string(),
        message: message.to_string(),
        progress: progress.map(|(current, total, unit)| ArchiveProgress {
            current,
            total,
            unit: unit.to_string(),
        }),
        created_at: archive_now_unix(),
    };
    if let Err(error) = state.record_archive_event(&event) {
        warn!(%error, hash = %job.hash, operation, "archive event persistence failed");
    }
}

fn report_faststart_event(state: &StateStore, job: &ArchiveJobRecord, event: &FaststartEvent) {
    let total = u64::try_from(event.total).unwrap_or(u64::MAX);
    let completed = u64::try_from(event.completed)
        .unwrap_or(u64::MAX)
        .min(total);
    match event.kind {
        FaststartEventKind::Started => {
            let detail = format!(
                "probing/remuxing as needed: {} ({completed}/{total})",
                event.path.display()
            );
            report_archive_activity(
                state,
                job,
                "faststart_remux",
                "running",
                Some(&detail),
                Some((completed, total, "files")),
                Some(&event.path),
            );
            record_archive_event_with_progress(
                state,
                job,
                "faststart_scan",
                "info",
                &detail,
                Some((completed, total, "files")),
            );
        }
        FaststartEventKind::Finished => {
            let action = event.action.unwrap_or(FaststartAction::Failed);
            let (operation, level, label) = match action {
                FaststartAction::Skipped => ("faststart_scan", "info", "skipped"),
                FaststartAction::Remuxed => ("faststart_remux", "info", "remuxed"),
                FaststartAction::Failed => ("faststart_remux", "error", "failed"),
            };
            let result_detail = event.detail.as_deref().unwrap_or("no detail");
            let detail = format!(
                "Faststart {label} {} ({completed}/{total}): {result_detail}",
                event.path.display()
            );
            report_archive_activity(
                state,
                job,
                operation,
                "running",
                Some(&detail),
                Some((completed, total, "files")),
                Some(&event.path),
            );
            record_archive_event_with_progress(
                state,
                job,
                operation,
                level,
                &detail,
                Some((completed, total, "files")),
            );
        }
    }
}

fn report_rclone_event(
    state: &StateStore,
    job: &ArchiveJobRecord,
    source: &Path,
    total_bytes: u64,
    event: &RcloneEvent,
) {
    let (total, unit) = if matches!(
        event.operation,
        RcloneOperation::IncompleteUpload
            | RcloneOperation::IncompleteVerify
            | RcloneOperation::FinalVerify
    ) {
        (total_bytes, "bytes")
    } else {
        (1, "steps")
    };
    let (current, level, lifecycle, activity_status) = match event.status {
        RcloneEventStatus::Running => (0, "info", "started", "running"),
        RcloneEventStatus::Completed => (total, "info", "completed", "running"),
        RcloneEventStatus::Error => (0, "error", "failed", "blocked"),
    };
    let mut detail = format!("{}: {}", lifecycle, event.description);
    if let Some(exit_code) = event.exit_code {
        detail.push_str(&format!(" (exit {exit_code})"));
    }
    if let Some(extra) = &event.detail {
        detail.push_str(": ");
        detail.push_str(extra);
    }
    report_archive_activity(
        state,
        job,
        event.operation.as_str(),
        activity_status,
        Some(&detail),
        Some((current, total, unit)),
        Some(source),
    );
    record_archive_event_with_progress(
        state,
        job,
        event.operation.as_str(),
        level,
        &detail,
        Some((current, total, unit)),
    );
}

fn report_faststart_summary(
    state: &StateStore,
    job: &ArchiveJobRecord,
    summary: &FaststartSummary,
) {
    let total = u64::try_from(summary.total).unwrap_or(u64::MAX);
    let detail = format!(
        "Faststart scan complete: total={}, remuxed={}, skipped={}, failed={}",
        summary.total, summary.remuxed, summary.skipped, summary.failed
    );
    report_archive_activity(
        state,
        job,
        "faststart_remux",
        "running",
        Some(&detail),
        Some((total, total, "files")),
        summary.results.last().map(|result| result.path.as_path()),
    );
    record_archive_event(state, job, "faststart_scan", "info", &detail);
    let level = if summary.failed > 0 {
        "warning"
    } else {
        "info"
    };
    record_archive_event(state, job, "faststart_remux", level, &detail);
    for failure in summary
        .results
        .iter()
        .filter(|result| result.action == FaststartAction::Failed)
        .take(32)
    {
        record_archive_event(
            state,
            job,
            "faststart_remux",
            "error",
            &format!("{}: {}", failure.path.display(), failure.detail),
        );
    }
}

fn clear_archive_activity_best_effort(state: &StateStore, job: &ArchiveJobRecord) {
    if let Err(error) = state.clear_archive_activity(&job.hash) {
        warn!(%error, hash = %job.hash, "archive telemetry cleanup failed");
    }
}

fn archive_now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(0)
}

fn claim_detach_if_route_current(
    cfg: &Config,
    state: &StateStore,
    hash: &str,
    expected_library: &Library,
    expected_digest: &str,
    expected_source: &str,
    live_tags: &str,
) -> Result<bool> {
    if !cfg.uses_library_catalog() {
        let tag_selected = expected_source == "tag"
            && expected_library.id == "legacy-local"
            && live_tags
                .split(',')
                .map(str::trim)
                .any(|tag| tag == "qbm-legacy-local");
        if !(tag_selected
            || (expected_source == "legacy" && expected_library.id == "legacy-local"))
        {
            return Ok(false);
        }
        return state.claim_archive_detach(
            hash,
            &expected_library.id,
            expected_digest,
            expected_source,
            0,
        );
    }
    CatalogStore::new(&cfg.libraries.catalog_file).with_locked_catalog(
        &cfg.paths.download_dir,
        |catalog| {
            let encoded =
                serde_yaml::to_string(catalog).context("serialize current catalog digest")?;
            let digest = format!("{:x}", Sha256::digest(encoded.as_bytes()));
            let assignment =
                state.torrent_library_assignment_at_epoch(hash, catalog.assignment_epoch)?;
            let tag_route = crate::library::library_tag_route(live_tags, catalog);
            if tag_route.is_conflict() {
                return Ok(false);
            }
            let (library, source) = if let Some(library_id) = tag_route.selected_library_id() {
                (
                    catalog
                        .find(library_id)
                        .expect("tag resolver returned an unknown catalog library"),
                    "tag",
                )
            } else if let Some(assignment) = assignment {
                (
                    catalog.find(&assignment.library_id).with_context(|| {
                        format!(
                            "torrent assignment references missing library {}",
                            assignment.library_id
                        )
                    })?,
                    "assignment",
                )
            } else {
                (
                    catalog
                        .active()
                        .context("catalog has no active archive library")?,
                    "global",
                )
            };
            if !library.enabled
                || !library.archive_enabled
                || library.id != expected_library.id
                || source != expected_source
                || digest != expected_digest
            {
                return Ok(false);
            }
            state.claim_archive_detach(
                hash,
                &expected_library.id,
                expected_digest,
                expected_source,
                catalog.assignment_epoch,
            )
        },
    )
}

fn rclone_backend_for_target(
    target: &Library,
    catalog_revision: u64,
) -> Result<RcloneArchiveBackend> {
    let LibraryBackend::RcloneMount {
        mount_path,
        remote_root,
        remote_workspace_root,
        workspace_root: _,
        rclone_config,
        rclone_binary,
        transfers,
        checkers,
        multi_thread_streams,
    } = &target.backend
    else {
        bail!("library {} is not an rclone target", target.id);
    };
    RcloneArchiveBackend::new(
        RcloneTargetSnapshot {
            library_id: target.id.clone(),
            catalog_revision,
            mount_path: mount_path.clone(),
            remote_root: remote_root.clone(),
            remote_workspace_root: remote_workspace_root.clone(),
            rclone_binary: rclone_binary.clone(),
            rclone_config: rclone_config.clone(),
        },
        RcloneArchiveOptions {
            transfers: *transfers,
            checkers: *checkers,
            multi_thread_streams: *multi_thread_streams,
            ..RcloneArchiveOptions::default()
        },
    )
}

fn verify_target_writable(target: &Library, catalog_revision: u64, probe_id: &str) -> Result<()> {
    match &target.backend {
        LibraryBackend::Local { workspace_root, .. } => {
            probe_local_workspace_writable(workspace_root, probe_id)
        }
        LibraryBackend::RcloneMount {
            workspace_root,
            rclone_config,
            ..
        } => {
            probe_local_workspace_writable(workspace_root, probe_id)?;
            require_rclone_config_writable(rclone_config)?;
            rclone_backend_for_target(target, catalog_revision)?.check_writable(probe_id)
        }
    }
}

fn probe_local_workspace_writable(workspace_root: &Path, probe_id: &str) -> Result<()> {
    validate_job_id(probe_id)?;
    let probe = workspace_root.join(format!(".write-probe-{probe_id}"));
    validate_direct_child(workspace_root, &probe, "archive workspace write probe")?;
    let result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&probe)
            .with_context(|| format!("create write probe in {}", workspace_root.display()))?;
        file.write_all(b"qb-manager archive write probe\n")?;
        file.sync_all()?;
        fs::remove_file(&probe)?;
        sync_parent(&probe)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&probe);
    }
    result
}

/// Local-only pre-detach checks. Layout-v2 performs its probes exclusively in the external
/// workspace; the media root remains read-only until the final atomic publish.
fn preflight_local_archive(cfg: &Config, job: &ArchiveJobRecord) -> Result<()> {
    if job.layout_version < 2 {
        return preflight_legacy_local_archive(cfg, job);
    }
    let paths = validated_local_job_paths(cfg, job)?;
    if path_entry_exists(&paths.destination)? {
        bail!(
            "local archive destination appeared before detach: {}",
            paths.destination.display()
        );
    }
    if path_entry_exists(&paths.workspace_job)? || path_entry_exists(&paths.staging)? {
        bail!(
            "local archive workspace job appeared before detach: {}",
            paths.workspace_job.display()
        );
    }
    if path_entry_exists(&paths.claim)? {
        bail!(
            "local archive claim appeared before detach: {}",
            paths.claim.display()
        );
    }
    validate_local_source(cfg, &paths.source)?;
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    let frozen_cleanup = snapshot
        .source_cleanup_manifest
        .as_ref()
        .context("layout-v2 local archive has no frozen source identity")?;
    let cleanup = capture_local_cleanup_manifest_metadata(&paths.source, &paths.root)?;
    if !source_cleanup_manifest_metadata_matches(&cleanup, frozen_cleanup) {
        bail!("local archive source changed during preflight");
    }
    let pre_optimization_layout = cleanup.layout.clone();
    if pre_optimization_layout.file_count == 0 {
        bail!("local archive source is empty during preflight");
    }
    validate_complete_cow_marker_size(job, frozen_cleanup)?;
    // Optimization can remove files but cannot add path entries, so this is a conservative upper
    // bound that prevents discovering an oversized durable cleanup manifest only after detach.
    let cleanup_upper_bound = cleanup_manifest_upper_bound(cleanup.clone());
    // Build and validate the marker from the real captured layout first. The encoding-only upper
    // bound intentionally contains u64::MAX sizes and a placeholder digest, so passing that fake
    // layout through integrity validation would reject every local archive preflight.
    let mut preflight_marker =
        local_marker_for_cleanup(job, &paths, pre_optimization_layout.clone(), &cleanup)?;
    preflight_marker.payload = cleanup_manifest_encoding_upper_bound(pre_optimization_layout);
    let marker_bytes = u64::try_from(encode_local_marker(&preflight_marker)?.len())
        .context("local archive marker size exceeds u64")?;
    let mut snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    snapshot.source_cleanup_manifest = Some(cleanup_upper_bound);
    let _ = encode_archive_target_snapshot(&snapshot)?;
    let manifest: ArchiveManifest =
        serde_json::from_str(&job.manifest_json).context("parse local archive manifest")?;
    let available = fs2::available_space(&paths.workspace_root)?;
    let margin = manifest.total_bytes / 20 + 64 * 1024 * 1024;
    let required = manifest
        .total_bytes
        .saturating_add(margin)
        .saturating_add(same_filesystem_marker_reserve(marker_bytes));
    if available < required {
        bail!("insufficient archive workspace space: need {required} bytes, have {available}");
    }

    probe_workspace_layout(&paths)?;

    // Catch a mount/root replacement that happened during the probes themselves.
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    let expected = snapshot
        .local_root_identity
        .context("local archive target snapshot has no root identity")?;
    if current_local_root_identity(&paths.root)? != expected {
        bail!("local library root changed during archive preflight");
    }
    let expected_workspace = snapshot
        .workspace_root_identity
        .context("local archive target snapshot has no workspace identity")?;
    if current_local_root_identity(&paths.workspace_root)? != expected_workspace {
        bail!("local archive workspace root changed during archive preflight");
    }
    Ok(())
}

fn preflight_legacy_local_archive(cfg: &Config, job: &ArchiveJobRecord) -> Result<()> {
    let paths = validated_local_job_paths(cfg, job)?;
    for (path, label) in [
        (&paths.destination, "destination"),
        (&paths.staging, "staging"),
        (&paths.claim, "claim"),
    ] {
        if path_entry_exists(path)? {
            bail!(
                "local archive {label} appeared before detach: {}",
                path.display()
            );
        }
    }
    validate_local_source(cfg, &paths.source)?;
    let cleanup = capture_local_cleanup_manifest_metadata(&paths.source, &paths.root)?;
    if cleanup.layout.file_count == 0 {
        bail!("local archive source is empty during preflight");
    }
    let marker = local_marker_for_cleanup(job, &paths, cleanup.layout.clone(), &cleanup)?;
    let marker_bytes = u64::try_from(encode_local_marker(&marker)?.len())?;
    let manifest: ArchiveManifest = serde_json::from_str(&job.manifest_json)?;
    let available = fs2::available_space(&paths.root)?;
    let required = if same_filesystem(&paths.source, &paths.root)? {
        same_filesystem_marker_reserve(marker_bytes)
    } else {
        manifest
            .total_bytes
            .saturating_add(manifest.total_bytes / 20 + 64 * 1024 * 1024)
    };
    if available < required {
        bail!("insufficient destination space: need {required} bytes, have {available}");
    }
    probe_exact_directory(&paths.destination)?;
    probe_exact_directory(&paths.staging)?;
    probe_exact_file(&paths.claim)?;
    Ok(())
}

fn probe_workspace_layout(paths: &LocalJobPaths) -> Result<()> {
    fs::create_dir(&paths.workspace_job).with_context(|| {
        format!(
            "create exact archive workspace probe {}",
            paths.workspace_job.display()
        )
    })?;
    let result = (|| -> Result<()> {
        probe_exact_directory(&paths.staging)?;
        probe_exact_file(&paths.claim)?;
        File::open(&paths.workspace_job)?.sync_all()?;
        fs::remove_dir(&paths.workspace_job)?;
        sync_parent(&paths.workspace_job)
    })();
    if result.is_err() {
        let _ = remove_path(&paths.workspace_job);
        let _ = sync_parent(&paths.workspace_job);
    }
    result
}

fn same_filesystem_marker_reserve(marker_bytes: u64) -> u64 {
    marker_bytes
        .saturating_mul(2)
        .saturating_add(LOCAL_METADATA_RESERVE)
}

fn preflight_rclone_cleanup_manifest(cfg: &Config, job: &ArchiveJobRecord) -> Result<()> {
    let source = PathBuf::from(&job.source);
    validate_rclone_cleanup_source(cfg, &source)?;
    let cleanup = capture_source_cleanup_manifest_metadata(&source)?;
    if cleanup.layout.file_count == 0 {
        bail!("rclone archive source is empty during cleanup-manifest preflight");
    }
    let mut snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    if let Some(frozen) = snapshot.source_cleanup_manifest.as_ref() {
        validate_complete_cow_marker_size(job, frozen)?;
    }
    let manifest_upper_bound = RcloneManifestSnapshot {
        digest_sha256: "f".repeat(64),
        // Optimization can only remove entries, so the current count has at least as many JSON
        // digits as the eventual count. The byte total uses the widest possible u64 encoding.
        file_count: cleanup.layout.file_count,
        total_bytes: u64::MAX,
    };
    if job.layout_version >= 2
        && snapshot
            .source_cleanup_manifest
            .as_ref()
            .is_some_and(|frozen| !source_cleanup_manifest_metadata_matches(&cleanup, frozen))
    {
        bail!("rclone archive source changed during preflight");
    }
    if job.layout_version >= 2 {
        let (workspace_root, workspace_job, payload) =
            validated_workspace_job_paths(job, &snapshot)?;
        if path_entry_exists(&workspace_job)? || path_entry_exists(&payload)? {
            bail!(
                "rclone archive workspace job appeared before detach: {}",
                workspace_job.display()
            );
        }
        let manifest: ArchiveManifest = serde_json::from_str(&job.manifest_json)?;
        let margin = manifest.total_bytes / 20 + 64 * 1024 * 1024;
        let required = manifest.total_bytes.saturating_add(margin);
        let available = fs2::available_space(&workspace_root)?;
        if available < required {
            bail!(
                "insufficient rclone local workspace space: need {required} bytes, have {available}"
            );
        }
        probe_rclone_workspace_layout(&workspace_root, &workspace_job, &payload)?;
    }
    snapshot.source_cleanup_manifest = Some(cleanup_manifest_upper_bound(cleanup));
    snapshot.rclone_manifest = Some(manifest_upper_bound);
    let _ = encode_archive_target_snapshot(&snapshot)?;
    Ok(())
}

fn probe_rclone_workspace_layout(
    workspace_root: &Path,
    workspace_job: &Path,
    payload: &Path,
) -> Result<()> {
    validate_direct_child(workspace_root, workspace_job, "rclone workspace job probe")?;
    validate_direct_child(workspace_job, payload, "rclone workspace payload probe")?;
    fs::create_dir(workspace_job).with_context(|| {
        format!(
            "create rclone workspace job probe {}",
            workspace_job.display()
        )
    })?;
    let result = (|| -> Result<()> {
        probe_exact_directory(payload)?;
        File::open(workspace_job)?.sync_all()?;
        fs::remove_dir(workspace_job)?;
        sync_parent(workspace_job)
    })();
    if result.is_err() {
        let _ = remove_path(workspace_job);
        let _ = sync_parent(workspace_job);
    }
    result
}

fn probe_exact_directory(path: &Path) -> Result<()> {
    fs::create_dir(path)
        .with_context(|| format!("create exact archive directory probe {}", path.display()))?;
    let result = (|| -> Result<()> {
        File::open(path)?.sync_all()?;
        sync_parent(path)?;
        fs::remove_dir(path)?;
        sync_parent(path)
    })();
    if result.is_err() {
        let _ = fs::remove_dir(path);
        let _ = sync_parent(path);
    }
    result
}

fn probe_exact_file(path: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("create exact archive claim probe {}", path.display()))?;
    let result = (|| -> Result<()> {
        file.write_all(b"qb-manager local archive preflight\n")?;
        file.sync_all()?;
        drop(file);
        sync_parent(path)?;
        fs::remove_file(path)?;
        sync_parent(path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
        let _ = sync_parent(path);
    }
    result
}

enum DestinationReservationAttempt<T> {
    Accepted(T),
    Collision,
}

fn archive_destination_reservation_key(library: &Library, destination: &Path) -> Result<String> {
    let root = library.root();
    let relative = destination.strip_prefix(root).with_context(|| {
        format!(
            "archive destination {} escaped reservation root {}",
            destination.display(),
            root.display()
        )
    })?;
    if relative.components().count() != 1
        || !matches!(relative.components().next(), Some(Component::Normal(_)))
    {
        bail!("archive destination reservation requires one safe root child");
    }

    let mut digest = Sha256::new();
    match &library.backend {
        LibraryBackend::Local { root, .. } => {
            digest.update(b"local\0");
            update_reservation_digest_field(&mut digest, os_str_bytes(root.as_os_str()).as_ref());
        }
        LibraryBackend::RcloneMount { remote_root, .. } => {
            digest.update(b"rclone\0");
            let normalized = normalize_remote_reservation_root(remote_root)?;
            update_reservation_digest_field(&mut digest, normalized.as_bytes());
        }
    }
    update_reservation_digest_field(&mut digest, os_str_bytes(relative.as_os_str()).as_ref());
    Ok(format!("archive-destination-v1:{:x}", digest.finalize()))
}

fn update_reservation_digest_field(digest: &mut Sha256, value: &[u8]) {
    digest.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    digest.update(value);
}

fn normalize_remote_reservation_root(remote_root: &str) -> Result<String> {
    let (remote, path) = remote_root
        .split_once(':')
        .context("rclone reservation root has no remote separator")?;
    let path = path
        .split('/')
        .filter(|component| !component.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    Ok(format!("{remote}:{path}"))
}

/// Check the live media target and then let the caller atomically reserve the candidate alongside
/// its SQLite job write. Filesystem/remote probes cannot share a transaction with SQLite, so the
/// same candidate is checked again immediately before detach and publication remains no-replace.
fn select_and_reserve_library_destination<T>(
    cfg: &Config,
    target: &Library,
    catalog_revision: u64,
    local_root: &Path,
    name: &str,
    mut reserve: impl FnMut(&Path) -> Result<DestinationReservationAttempt<T>>,
) -> Result<(PathBuf, T)> {
    let download_root = fs::canonicalize(&cfg.paths.download_dir).with_context(|| {
        format!(
            "canonicalize download root {}",
            cfg.paths.download_dir.display()
        )
    })?;
    if local_root == download_root
        || local_root.starts_with(&download_root)
        || download_root.starts_with(local_root)
    {
        bail!(
            "library root {} overlaps download root {}",
            local_root.display(),
            download_root.display()
        );
    }
    let backend = if target.kind() == LibraryKind::RcloneMount {
        Some(rclone_backend_for_target(target, catalog_revision)?)
    } else {
        None
    };
    for suffix in 0..10_000_u32 {
        if suffix > 0 && cfg.archive.conflict_policy == ConflictPolicy::Fail {
            break;
        }
        let candidate_name = if suffix == 0 {
            name.to_string()
        } else {
            format!("{name}-{suffix}")
        };
        let relative = PathBuf::from(&candidate_name);
        let destination = local_root.join(&relative);
        validate_direct_child(local_root, &destination, "archive destination candidate")?;
        let exists = if let Some(backend) = backend.as_ref() {
            backend.destination_exists(&relative)?
        } else {
            path_entry_exists(&destination)?
        };
        if exists {
            if cfg.archive.conflict_policy == ConflictPolicy::Fail {
                bail!(
                    "archive destination already exists: {}",
                    destination.display()
                );
            }
            continue;
        }
        match reserve(&destination)? {
            DestinationReservationAttempt::Accepted(value) => {
                return Ok((destination, value));
            }
            DestinationReservationAttempt::Collision => {
                if cfg.archive.conflict_policy == ConflictPolicy::Fail {
                    bail!(
                        "archive destination is reserved by another unfinished job: {}",
                        destination.display()
                    );
                }
            }
        }
    }
    bail!("could not find a free destination for {name}")
}

fn destination_name(cfg: &Config, torrent: &Torrent, source: &Path) -> Result<String> {
    let download_root = fs::canonicalize(&cfg.paths.download_dir).with_context(|| {
        format!(
            "canonicalize download root {} while choosing archive name",
            cfg.paths.download_dir.display()
        )
    })?;
    let _source_metadata = fs::symlink_metadata(source).with_context(|| {
        format!(
            "inspect archive source {} while choosing name",
            source.display()
        )
    })?;
    if !source.starts_with(&download_root) {
        bail!(
            "archive source {} is outside canonical download root {}",
            source.display(),
            download_root.display()
        );
    }

    // Every new archive transaction uses the same exact media-code wrapper policy, regardless of
    // whether qBittorrent exposes a bare file, a nested file, or a directory as its content path.
    // When neither the source name nor torrent title contains a recognized code, the resolver's
    // existing source-name fallback remains deterministic. Destination conflicts are handled by
    // the configured fail/suffix policy rather than by leaking a torrent hash into the folder.
    let raw = resolve_folder_name_with_strip(source, &torrent.name, &cfg.rules.code_strip_patterns);
    Ok(safe_component_without_hash(&raw))
}

fn cleaned_component(value: &str, max_bytes: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '\0' => '_',
            _ if ch.is_control() => '_',
            _ => ch,
        })
        .collect();
    let cleaned = cleaned.trim_matches([' ', '.', '_']);
    let human = if cleaned.is_empty() || matches!(cleaned, "." | "..") {
        "archive"
    } else {
        cleaned
    };
    let human = truncate_utf8_bytes(human, max_bytes)
        .trim_matches([' ', '.', '_'])
        .to_string();
    if human.is_empty() {
        "archive".to_string()
    } else {
        human
    }
}

fn safe_component_without_hash(value: &str) -> String {
    // Reserve five bytes for the largest conflict suffix (`-9999`).
    cleaned_component(value, EXT4_COMPONENT_MAX_BYTES.saturating_sub(5))
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

#[cfg(test)]
fn choose_destination(cfg: &Config, root: &Path, name: &str) -> Result<PathBuf> {
    let base = root.join(name);
    if !base.exists() {
        return Ok(base);
    }
    match cfg.archive.conflict_policy {
        ConflictPolicy::Fail => bail!("archive destination already exists: {}", base.display()),
        ConflictPolicy::Suffix => {
            for suffix in 1..10_000 {
                let candidate = root.join(format!("{name}-{suffix}"));
                if !candidate.exists() {
                    return Ok(candidate);
                }
            }
            bail!("could not find a free destination for {name}")
        }
    }
}
