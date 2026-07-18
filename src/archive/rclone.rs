fn reconcile_rclone_job(
    cfg: &Config,
    state: &StateStore,
    job: &ArchiveJobRecord,
    mode: FilesystemPhaseMode,
) -> Result<PathBuf> {
    let source = PathBuf::from(&job.source);
    let destination = PathBuf::from(&job.destination);
    let mut snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse immutable rclone archive target")?;
    let (
        mount_path,
        remote_root,
        remote_workspace_root,
        rclone_config,
        rclone_binary,
        transfers,
        checkers,
        multi_thread_streams,
    ) = match &snapshot.library.backend {
        LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            remote_workspace_root,
            workspace_root: _,
            rclone_config,
            rclone_binary,
            transfers,
            checkers,
            multi_thread_streams,
        } => (
            mount_path.clone(),
            remote_root.clone(),
            remote_workspace_root.clone(),
            rclone_config.clone(),
            rclone_binary.clone(),
            *transfers,
            *checkers,
            *multi_thread_streams,
        ),
        LibraryBackend::Local { .. } => {
            bail!("rclone archive job contains a non-rclone target snapshot")
        }
    };
    let final_relative_path = destination.strip_prefix(&mount_path).with_context(|| {
        format!(
            "archive destination {} is outside its immutable mount {}",
            destination.display(),
            mount_path.display()
        )
    })?;
    if final_relative_path.as_os_str().is_empty() {
        bail!("rclone archive destination cannot be the library root");
    }

    let phase = ArchiveJobState::parse(&job.state)?;
    if !matches!(
        phase,
        ArchiveJobState::Optimized
            | ArchiveJobState::Committed
            | ArchiveJobState::Cleaning
            | ArchiveJobState::Completed
    ) {
        bail!(
            "rclone archive reconciliation cannot run from state {}",
            phase.as_str()
        );
    }
    if phase == ArchiveJobState::Optimized
        && snapshot.publish_protocol == ArchivePublishProtocol::CopyMarkerV1
    {
        let detail = "legacy copy_marker_v1 rclone job was not committed; automatic final-copy recovery is disabled and the remote paths require operator inspection";
        if !state.park_legacy_rclone_archive_needs_attention(
            &job.hash,
            ArchiveJobState::Optimized,
            detail,
        )? {
            bail!("legacy rclone job changed state before it could be parked safely");
        }
        let mut parked = job.clone();
        parked.state = ArchiveJobState::NeedsAttention.as_str().to_string();
        report_archive_activity(
            state,
            &parked,
            "legacy_publish_protocol",
            "blocked",
            Some(detail),
            None,
            None,
        );
        record_archive_event(state, &parked, "legacy_publish_protocol", "error", detail);
        bail!("{detail}");
    }

    if phase == ArchiveJobState::Optimized
        && (snapshot.rclone_manifest.is_none() || snapshot.source_cleanup_manifest.is_none())
    {
        validate_rclone_cleanup_source(cfg, &source)?;
        let cleanup = match snapshot.source_cleanup_manifest.as_ref() {
            Some(expected) => {
                let live_expected = hardlink_post_source_identity(job, &snapshot, expected)?
                    .unwrap_or_else(|| expected.clone());
                let current = capture_source_cleanup_manifest_metadata(&source)?;
                if !source_cleanup_manifest_metadata_matches(&current, &live_expected) {
                    bail!(
                        "persisted rclone cleanup identity no longer matches the optimized source"
                    );
                }
                expected.clone()
            }
            None if job.layout_version >= 2 => {
                bail!("layout-v2 rclone archive job has no creation-time source identity; refusing to regenerate its baseline")
            }
            None => {
                bail!("legacy rclone archive job has no creation-time source identity; full-file baseline regeneration is retired")
            }
        };
        if cleanup.layout.file_count == 0 {
            bail!("optimized archive source is empty");
        }
        let manifest = if job.layout_version >= 2 {
            let (_, _, payload) = validated_workspace_job_paths(job, &snapshot)?;
            rclone_manifest_from_layout(&local_layout_summary(&payload, false)?)?
        } else {
            rclone_manifest_from_cleanup(&cleanup)?
        };
        if snapshot
            .rclone_manifest
            .as_ref()
            .is_some_and(|existing| existing != &manifest)
        {
            bail!("persisted rclone manifest no longer matches the optimized source");
        }
        snapshot.rclone_manifest = Some(manifest);
        snapshot.source_cleanup_manifest = Some(cleanup);
        let encoded = encode_archive_target_snapshot(&snapshot)?;
        if !state.update_archive_target_snapshot_if_state(
            &job.hash,
            ArchiveJobState::Optimized,
            &encoded,
        )? {
            bail!("rclone manifest persistence lost its optimized state CAS; source preserved");
        }
    }
    let manifest = snapshot
        .rclone_manifest
        .clone()
        .context("rclone archive job has no persisted optimized manifest")?;
    let cleanup = snapshot
        .source_cleanup_manifest
        .as_ref()
        .context("rclone archive job has no persisted source cleanup identity")?;
    validate_source_cleanup_manifest(cleanup)?;
    if cleanup.root_identity.canonical_path != source {
        bail!("rclone source cleanup identity belongs to a different archive source");
    }
    if job.layout_version < 2 && manifest != rclone_manifest_from_cleanup(cleanup)? {
        bail!("persisted rclone manifest is not bound to its source cleanup identity");
    }
    let live_cleanup = if path_entry_exists(&source)? {
        hardlink_post_source_identity(job, &snapshot, cleanup)?.unwrap_or_else(|| cleanup.clone())
    } else {
        cleanup.clone()
    };
    if mode == FilesystemPhaseMode::CleanupAuthorized {
        if phase != ArchiveJobState::Cleaning {
            bail!(
                "rclone source cleanup authorization is invalid in state {}",
                phase.as_str()
            );
        }
        report_archive_activity(
            state,
            job,
            "source_cleanup",
            "running",
            Some("removing the identity-verified rclone download source"),
            Some((0, cleanup.layout.total_bytes, "bytes")),
            Some(&source),
        );
        remove_authorized_rclone_source(cfg, &source, &live_cleanup)?;
        record_archive_event(
            state,
            job,
            "source_cleanup",
            "info",
            "identity-verified rclone download source removed",
        );
        if job.layout_version >= 2 {
            report_archive_activity(
                state,
                job,
                "workspace_cleanup",
                "running",
                Some("removing the completed local rclone workspace job"),
                None,
                None,
            );
            cleanup_rclone_workspace(job, &snapshot)?;
            record_archive_event(
                state,
                job,
                "workspace_cleanup",
                "info",
                "local rclone archive workspace job removed",
            );
        }
        if !state.transition_archive_state(
            &job.hash,
            ArchiveJobState::Cleaning,
            ArchiveJobState::Completed,
        )? {
            bail!("rclone cleanup lost its cleaning -> completed state CAS");
        }
        let mut completed = job.clone();
        completed.state = ArchiveJobState::Completed.as_str().to_string();
        record_archive_event(
            state,
            &completed,
            "complete",
            "info",
            "rclone archive transaction completed",
        );
        clear_archive_activity_best_effort(state, &completed);
        return Ok(destination);
    }
    let source_cleanup_sha256 = source_cleanup_digest(cleanup)?;
    if phase == ArchiveJobState::Optimized && path_entry_exists(&source)? {
        // Re-scan after the durable snapshot CAS. The manifest is derived from one capture, while
        // this second pass proves the live tree did not change before rclone starts reading it.
        verify_complete_rclone_cleanup_source(cfg, &source, &live_cleanup)
            .context("optimized rclone source changed before upload; source preserved")?;
    }

    let target = RcloneTargetSnapshot {
        library_id: job.library_id.clone(),
        catalog_revision: job.catalog_revision,
        mount_path,
        remote_root,
        remote_workspace_root,
        rclone_binary,
        rclone_config,
    };
    let options = RcloneArchiveOptions {
        transfers,
        checkers,
        multi_thread_streams,
        ..RcloneArchiveOptions::default()
    };
    let backend_source = if job.layout_version >= 2 {
        let (_, _, payload) = validated_workspace_job_paths(job, &snapshot)?;
        if path_entry_exists(&payload)? {
            let actual = rclone_manifest_from_layout(&local_layout_summary(&payload, false)?)?;
            if actual != manifest {
                bail!("optimized workspace payload changed before rclone upload");
            }
        }
        payload
    } else {
        source.clone()
    };
    let operation = if phase == ArchiveJobState::Optimized {
        "rclone_incomplete_prepare"
    } else {
        "rclone_final_verify"
    };
    let operation_detail = if phase == ArchiveJobState::Optimized {
        "preparing the final-name .incomplete upload before atomic remote publish"
    } else {
        "re-verifying the published remote payload, ownership markers, and activation state"
    };
    report_archive_activity(
        state,
        job,
        operation,
        "running",
        Some(operation_detail),
        Some((0, manifest.total_bytes, "bytes")),
        Some(&backend_source),
    );
    let manifest_total_bytes = manifest.total_bytes;
    let backend =
        RcloneArchiveBackend::new(target, options)?.with_observer(|event: &RcloneEvent| {
            report_rclone_event(state, job, &backend_source, manifest_total_bytes, event);
        });
    let backend_publish_protocol = match snapshot.publish_protocol {
        ArchivePublishProtocol::CopyMarkerV1 => RclonePublishProtocol::CopyMarkerV1,
        ArchivePublishProtocol::IncompleteRenameV2 => RclonePublishProtocol::IncompleteRenameV2,
    };
    let result = match backend.archive(&RcloneArchiveRequest {
        job_id: job.id.clone(),
        source_path: backend_source.clone(),
        final_relative_path: final_relative_path.to_path_buf(),
        manifest,
        source_cleanup_sha256,
        publish_protocol: backend_publish_protocol,
    }) {
        Ok(result) => result,
        Err(error)
            if error
                .downcast_ref::<RcloneArchiveNeedsAttention>()
                .is_some()
                && snapshot.publish_protocol == ArchivePublishProtocol::IncompleteRenameV2
                && matches!(
                    phase,
                    ArchiveJobState::Optimized
                        | ArchiveJobState::Committed
                        | ArchiveJobState::Cleaning
                ) =>
        {
            let reason = error
                .downcast_ref::<RcloneArchiveNeedsAttention>()
                .expect("guarded needs-attention error")
                .to_string();
            let detail = format!(
                "rclone publish cannot be proven atomic and requires operator inspection: {reason}"
            );
            if !state.park_rclone_publish_needs_attention(&job.hash, phase, &detail)? {
                bail!("rclone archive changed state before its unsafe publish could be parked");
            }
            let mut parked = job.clone();
            parked.state = ArchiveJobState::NeedsAttention.as_str().to_string();
            parked.last_error = Some(detail.clone());
            report_archive_activity(
                state,
                &parked,
                "rclone_publish_safety",
                "blocked",
                Some(&detail),
                None,
                None,
            );
            record_archive_event(state, &parked, "rclone_publish_safety", "error", &detail);
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if !result.source_may_be_deleted {
        bail!("rclone backend did not authorize source cleanup");
    }
    let verify_detail = format!(
        "remote payload and completion marker verified ({:?})",
        result.disposition
    );
    report_archive_activity(
        state,
        job,
        "rclone_final_verify",
        "running",
        Some(&verify_detail),
        Some((manifest_total_bytes, manifest_total_bytes, "bytes")),
        None,
    );
    if phase == ArchiveJobState::Optimized {
        record_archive_event(
            state,
            job,
            "rclone_activate",
            "info",
            "remote incomplete payload was atomically renamed and activated",
        );
    }
    record_archive_event(state, job, "rclone_final_verify", "info", &verify_detail);

    if phase == ArchiveJobState::Completed {
        clear_archive_activity_best_effort(state, job);
        return Ok(destination);
    }
    if phase == ArchiveJobState::Optimized {
        if !state.transition_archive_state(
            &job.hash,
            ArchiveJobState::Optimized,
            ArchiveJobState::Committed,
        )? {
            bail!("rclone commit lost its optimized -> committed state CAS; source preserved");
        }
        let mut committed = job.clone();
        committed.state = ArchiveJobState::Committed.as_str().to_string();
        report_archive_activity(
            state,
            &committed,
            "source_cleanup",
            "queued",
            Some("remote commit verified; waiting for the final live qBittorrent absence gate"),
            None,
            Some(&source),
        );
        // The remote marker is committed, but source cleanup requires a fresh async qB check.
        return Ok(destination);
    }
    if phase == ArchiveJobState::Committed {
        match &snapshot.source_cleanup_manifest {
            Some(_) if path_entry_exists(&source)? => {
                verify_complete_rclone_cleanup_source(cfg, &source, &live_cleanup)?;
            }
            Some(_) => {}
            None if path_entry_exists(&source)? => {
                bail!("committed rclone job has no cleanup manifest; source preserved")
            }
            None => {}
        }
        report_archive_activity(
            state,
            job,
            "source_cleanup",
            "queued",
            Some("remote payload verified; waiting for source cleanup authorization"),
            None,
            Some(&source),
        );
        return Ok(destination);
    }
    report_archive_activity(
        state,
        job,
        "source_cleanup",
        "queued",
        Some("remote payload verified at cleanup boundary; final authorization is pending"),
        None,
        Some(&source),
    );
    if phase != ArchiveJobState::Cleaning {
        bail!("unexpected rclone cleanup phase {}", phase.as_str());
    }
    // Remote verification only. The async orchestrator performs another exact qB GET before the
    // source-only CleanupAuthorized phase.
    Ok(destination)
}
fn validate_rclone_cleanup_source(cfg: &Config, source: &Path) -> Result<()> {
    validate_archive_tree_root(source, "rclone archive source")?;
    validate_rclone_archive_source_names(source)?;
    let resolved = cfg.validate_download_path(source)?;
    if resolved != source {
        bail!(
            "rclone archive source {} is no longer its canonical download path {}",
            source.display(),
            resolved.display()
        );
    }
    let _ = tree_layout(source)?;
    Ok(())
}

fn verify_complete_rclone_cleanup_source(
    cfg: &Config,
    source: &Path,
    expected: &SourceCleanupManifest,
) -> Result<()> {
    validate_rclone_cleanup_source(cfg, source)?;
    validate_source_cleanup_manifest(expected)?;
    if !source_cleanup_manifest_metadata_matches(
        &capture_source_cleanup_manifest_metadata(source)?,
        expected,
    ) {
        bail!("committed rclone source identity/layout changed; cleanup not authorized");
    }
    Ok(())
}

fn remove_authorized_rclone_source(
    cfg: &Config,
    source: &Path,
    expected: &SourceCleanupManifest,
) -> Result<()> {
    if !path_entry_exists(source)? {
        return Ok(());
    }
    validate_rclone_cleanup_source(cfg, source)?;
    validate_source_cleanup_manifest(expected)?;
    // Cleaning may be resuming after this job already removed an authorized child, which changes
    // parent directory timestamps. Keep the root path/device/inode binding here; every remaining
    // file is still checked against its frozen mtime/ctime immediately before deletion.
    verify_source_root_stable_location(source, &expected.root_identity)?;
    let source_metadata = fs::symlink_metadata(source)?;
    let (current_layout, current_directories) =
        tree_layout_and_directories_filtered(source, false)?;
    for (relative, size) in &current_layout {
        let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
        let matched = expected
            .layout
            .files
            .binary_search_by(|entry| entry.relative_path_hex.as_str().cmp(&key))
            .ok()
            .and_then(|index| expected.layout.files.get(index))
            .is_some_and(|entry| entry.size == *size);
        if !matched {
            bail!(
                "rclone cleaning source contains a new or changed file {}; refusing deletion",
                relative.display()
            );
        }
        let path = if expected.root_identity.source_is_file {
            source.to_path_buf()
        } else {
            source.join(relative)
        };
        let metadata = fs::symlink_metadata(&path)?;
        let identity = expected_path_identity(&expected.file_identities, relative)
            .context("rclone cleanup file identity is missing")?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || !metadata_matches_identity(&metadata, identity)
        {
            bail!(
                "rclone cleaning source file identity changed {}; refusing deletion",
                relative.display()
            );
        }
    }
    for relative in &current_directories {
        let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
        if expected.layout.directories.binary_search(&key).is_err() {
            bail!(
                "rclone cleaning source contains a new directory {}; refusing deletion",
                relative.display()
            );
        }
        let path = source.join(relative);
        let metadata = fs::symlink_metadata(&path)?;
        let identity = expected_path_identity(&expected.directory_identities, relative)
            .context("rclone cleanup directory identity is missing")?;
        if metadata.file_type().is_symlink()
            || !metadata.is_dir()
            || !metadata_matches_stable_location(&metadata, identity)
        {
            bail!(
                "rclone cleaning source directory identity changed {}; refusing deletion",
                relative.display()
            );
        }
    }
    if source_metadata.is_file() {
        let relative = PathBuf::from(source.file_name().context("archive file has no name")?);
        let metadata = fs::symlink_metadata(source)?;
        let identity = expected_path_identity(&expected.file_identities, &relative)
            .context("single-file rclone cleanup identity is missing")?;
        if !metadata.is_file() || !file_matches_identity(source, &metadata, identity)? {
            bail!("single-file rclone cleanup source identity changed; refusing deletion");
        }
        fs::remove_file(source)?;
        sync_parent(source)?;
        return Ok(());
    }
    for (relative, expected_size) in current_layout {
        let path = source.join(&relative);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("recheck rclone cleanup file {}", path.display()))?;
        let identity = expected_path_identity(&expected.file_identities, &relative)
            .context("rclone cleanup file identity is missing during final recheck")?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() != expected_size
            || !file_matches_identity(&path, &metadata, identity)?
        {
            bail!(
                "rclone cleanup file identity changed after content verification; refusing to remove {}",
                path.display()
            );
        }
        fs::remove_file(&path)?;
    }
    let (remaining_files, mut remaining_directories) =
        tree_layout_and_directories_filtered(source, false)?;
    if !remaining_files.is_empty() {
        bail!("rclone archive source gained a file during cleanup");
    }
    for relative in &remaining_directories {
        let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
        if expected.layout.directories.binary_search(&key).is_err() {
            bail!(
                "rclone archive source gained a directory during cleanup: {}",
                relative.display()
            );
        }
    }
    remaining_directories.sort_by(|left, right| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| right.cmp(left))
    });
    for relative in remaining_directories {
        let directory = source.join(&relative);
        validate_archive_directory_root(&directory, "authorized rclone cleanup directory")?;
        let metadata = fs::symlink_metadata(&directory)?;
        if !expected_path_identity(&expected.directory_identities, &relative)
            .is_some_and(|identity| metadata_matches_stable_location(&metadata, identity))
        {
            bail!(
                "rclone cleanup directory identity changed; refusing to remove {}",
                directory.display()
            );
        }
        File::open(&directory)?.sync_all()?;
        fs::remove_dir(&directory).with_context(|| {
            format!(
                "remove authorized empty rclone cleanup directory {}",
                directory.display()
            )
        })?;
    }
    verify_source_root_stable_location(source, &expected.root_identity)?;
    File::open(source)?.sync_all()?;
    fs::remove_dir(source)?;
    sync_parent(source)
}

fn validated_local_job_paths(_cfg: &Config, job: &ArchiveJobRecord) -> Result<LocalJobPaths> {
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse immutable local archive target snapshot")?;
    if snapshot.library.id != job.library_id {
        bail!("local archive target snapshot library id does not match its job");
    }
    let LibraryBackend::Local {
        root,
        workspace_root,
    } = &snapshot.library.backend
    else {
        bail!("local archive job contains a non-local target snapshot");
    };
    let expected_identity = snapshot
        .local_root_identity
        .as_ref()
        .context("local archive target snapshot has no root identity")?;
    let actual_identity = current_local_root_identity(root)?;
    if actual_identity != *expected_identity {
        bail!(
            "local library root identity changed or its mount disconnected: {}",
            root.display()
        );
    }
    if expected_identity.canonical_path != *root {
        bail!("local archive snapshot contains inconsistent canonical roots");
    }
    validate_job_id(&job.id)?;

    let source = PathBuf::from(&job.source);
    let destination = PathBuf::from(&job.destination);
    let staging = PathBuf::from(&job.staging);
    validate_direct_child(root, &destination, "local archive destination")?;
    let (effective_workspace_root, workspace_job, expected_staging, claim) =
        if job.layout_version >= 2 {
            let expected_workspace_identity = snapshot
                .workspace_root_identity
                .as_ref()
                .context("layout-v2 local archive snapshot has no workspace identity")?;
            if current_local_root_identity(workspace_root)? != *expected_workspace_identity {
                bail!(
                    "local archive workspace identity changed or its mount disconnected: {}",
                    workspace_root.display()
                );
            }
            if !same_filesystem(root, workspace_root)? {
                bail!("local archive workspace and media root are no longer on one filesystem");
            }
            let workspace_job = workspace_root.join(&job.id);
            validate_direct_child(
                workspace_root,
                &workspace_job,
                "local archive workspace job",
            )?;
            let staging = workspace_job.join("payload");
            validate_direct_child(&workspace_job, &staging, "local archive workspace payload")?;
            let claim = workspace_job.join(".qb-manager-claim.json");
            (workspace_root.clone(), workspace_job, staging, claim)
        } else {
            let expected_staging = root.join(format!(".qb-manager.part.{}", job.id));
            (
                root.clone(),
                root.clone(),
                expected_staging,
                root.join(format!(".qb-manager.claim.{}.json", job.id)),
            )
        };
    if staging != expected_staging {
        bail!(
            "local staging path {} does not match immutable job layout {}",
            staging.display(),
            expected_staging.display()
        );
    }
    if job.layout_version < 2 {
        validate_direct_child(root, &staging, "local archive staging")?;
    }
    Ok(LocalJobPaths {
        root: root.clone(),
        workspace_root: effective_workspace_root,
        workspace_job,
        source,
        destination,
        staging,
        claim,
    })
}
