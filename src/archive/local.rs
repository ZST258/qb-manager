fn encode_archive_target_snapshot(snapshot: &ArchiveTargetSnapshot) -> Result<String> {
    let encoded = serde_json::to_string(snapshot).context("serialize archive target snapshot")?;
    if encoded.len() > usize::try_from(MAX_LOCAL_MARKER_BYTES).unwrap_or(usize::MAX) {
        bail!("archive source cleanup manifest exceeds the 16 MiB safety limit");
    }
    Ok(encoded)
}
fn persist_local_cleanup_manifest(
    _cfg: &Config,
    _state: &StateStore,
    job: &ArchiveJobRecord,
) -> Result<ArchiveJobRecord> {
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse immutable local archive target snapshot")?;
    if let Some(cleanup) = &snapshot.source_cleanup_manifest {
        validate_source_cleanup_manifest(cleanup)?;
        return Ok(job.clone());
    }
    if job.layout_version >= 2 {
        bail!("layout-v2 local archive job has no creation-time source identity; refusing to regenerate its baseline");
    }
    bail!("legacy local archive job has no creation-time source identity; full-file baseline regeneration is retired")
}

fn source_cleanup_manifest_from_job(job: &ArchiveJobRecord) -> Result<SourceCleanupManifest> {
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse archive target snapshot for source cleanup")?;
    let cleanup = snapshot
        .source_cleanup_manifest
        .context("archive job has no persisted source cleanup identity")?;
    validate_source_cleanup_manifest(&cleanup)?;
    if job.library_kind == "local" && cleanup.local_same_filesystem.is_none() {
        bail!("local archive cleanup identity has no persisted transfer mode");
    }
    if cleanup.root_identity.canonical_path != Path::new(&job.source) {
        bail!("archive source cleanup identity belongs to a different path");
    }
    Ok(cleanup)
}

fn reconcile_local_job(
    cfg: &Config,
    state: &StateStore,
    job: &ArchiveJobRecord,
    mode: FilesystemPhaseMode,
) -> Result<PathBuf> {
    let phase = ArchiveJobState::parse(&job.state)?;
    let job = if phase == ArchiveJobState::Optimized {
        persist_local_cleanup_manifest(cfg, state, job)?
    } else {
        job.clone()
    };
    let paths = validated_local_job_paths(cfg, &job)?;
    let cleanup = source_cleanup_manifest_from_job(&job)?;
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    let live_cleanup = if path_entry_exists(&paths.source)? {
        hardlink_post_source_identity(&job, &snapshot, &cleanup)?.unwrap_or_else(|| cleanup.clone())
    } else {
        cleanup.clone()
    };

    // Handle this impossible layout before considering either path independently. In particular,
    // never accept a valid-looking final marker while an uncommitted staging tree also exists.
    let staging_present = path_entry_exists(&paths.staging)?;
    let destination_present = path_entry_exists(&paths.destination)?;
    if staging_present && destination_present {
        bail!(
            "both local staging and destination exist for archive job {}; manual review required",
            job.id
        );
    }
    if mode == FilesystemPhaseMode::CleanupAuthorized {
        if phase != ArchiveJobState::Cleaning {
            bail!(
                "local source cleanup authorization is invalid in state {}",
                phase.as_str()
            );
        }
        report_archive_activity(
            state,
            &job,
            "source_cleanup",
            "running",
            Some("removing the identity-verified download source"),
            Some((0, cleanup.layout.total_bytes, "bytes")),
            Some(&paths.source),
        );
        validate_archive_directory_root(&paths.destination, "local archive destination")?;
        let marker = read_required_local_marker(&paths.destination.join(LOCAL_MARKER_NAME))?;
        ensure_local_marker_binding(&marker, &job, &paths)?;
        remove_matching_claim(&job, &paths, &marker)?;
        remove_authorized_local_source(cfg, &paths, &live_cleanup)?;
        if snapshot.workspace_transfer_protocol == WorkspaceTransferProtocol::HardlinkCowV1 {
            apply_sanitized_payload_permissions(
                &paths.destination,
                &paths.source,
                &paths.root,
                &cleanup,
            )?;
        }
        record_archive_event(
            state,
            &job,
            "source_cleanup",
            "info",
            "identity-verified local download source removed",
        );
        if job.layout_version >= 2 {
            report_archive_activity(
                state,
                &job,
                "workspace_cleanup",
                "running",
                Some("removing the completed archive workspace job"),
                None,
                Some(&paths.workspace_job),
            );
            cleanup_workspace_job(&job, &snapshot, &cleanup, &paths)?;
            record_archive_event(
                state,
                &job,
                "workspace_cleanup",
                "info",
                "local archive workspace job removed",
            );
        }
        if !state.transition_archive_state(
            &job.hash,
            ArchiveJobState::Cleaning,
            ArchiveJobState::Completed,
        )? {
            bail!("local archive cleanup lost its cleaning -> completed state CAS");
        }
        let mut completed = job.clone();
        completed.state = ArchiveJobState::Completed.as_str().to_string();
        record_archive_event(
            state,
            &completed,
            "complete",
            "info",
            "local archive transaction completed",
        );
        clear_archive_activity_best_effort(state, &completed);
        return Ok(paths.destination);
    }

    if path_entry_exists(&paths.source)? {
        validate_local_source(cfg, &paths.source)?;
    }

    if phase == ArchiveJobState::Completed {
        report_archive_activity(
            state,
            &job,
            "local_verify",
            "running",
            Some("verifying the completed local destination marker and payload"),
            None,
            Some(&paths.destination),
        );
        if staging_present {
            bail!("completed local archive job still has a staging directory");
        }
        let marker = verify_final_destination(&job, &paths)?;
        remove_matching_claim(&job, &paths, &marker)?;
        record_archive_event(
            state,
            &job,
            "local_verify",
            "info",
            "completed local destination verified",
        );
        clear_archive_activity_best_effort(state, &job);
        return Ok(paths.destination);
    }

    if phase == ArchiveJobState::Optimized {
        if job.layout_version >= 2 {
            if !path_entry_exists(&paths.source)? {
                bail!("layout-v2 archive source disappeared before publish");
            }
            let current_cleanup =
                capture_local_cleanup_manifest_metadata(&paths.source, &paths.root)?;
            if !source_cleanup_manifest_metadata_matches(&current_cleanup, &live_cleanup) {
                bail!(
                    "layout-v2 archive source identity or content changed before publish; source preserved"
                );
            }
        }
        report_archive_activity(
            state,
            &job,
            "local_publish",
            "running",
            Some("atomically publishing the workspace payload with no replacement"),
            Some((0, cleanup.layout.total_bytes, "bytes")),
            Some(&paths.staging),
        );
        let marker = prepare_or_recover_local_destination(
            &job,
            &paths,
            staging_present,
            destination_present,
        )?;
        report_archive_activity(
            state,
            &job,
            "local_verify",
            "running",
            Some("verifying the published destination marker and payload layout"),
            Some((
                marker.payload.total_bytes,
                marker.payload.total_bytes,
                "bytes",
            )),
            Some(&paths.destination),
        );
        remove_matching_claim(&job, &paths, &marker)?;
        if !state.transition_archive_state(
            &job.hash,
            ArchiveJobState::Optimized,
            ArchiveJobState::Committed,
        )? {
            bail!(
                "local archive commit lost its optimized -> committed state CAS; source preserved"
            );
        }
        let mut committed = job.clone();
        committed.state = ArchiveJobState::Committed.as_str().to_string();
        record_archive_event(
            state,
            &committed,
            "local_publish",
            "info",
            "local workspace payload published atomically",
        );
        record_archive_event(
            state,
            &committed,
            "local_verify",
            "info",
            "published local destination verified",
        );
        report_archive_activity(
            state,
            &committed,
            "source_cleanup",
            "queued",
            Some("publish committed; waiting for the final live qBittorrent absence gate"),
            None,
            Some(&paths.source),
        );
        // Stop at the durable commit boundary. The async orchestrator must refresh qBittorrent
        // after a potentially long copy before it can authorize any source cleanup.
        return Ok(paths.destination);
    }

    if phase == ArchiveJobState::Committed {
        report_archive_activity(
            state,
            &job,
            "local_verify",
            "running",
            Some("re-verifying the committed local destination before cleanup"),
            None,
            Some(&paths.destination),
        );
        let marker = verify_final_destination(&job, &paths)?;
        remove_matching_claim(&job, &paths, &marker)?;
        if path_entry_exists(&paths.source)? {
            validate_local_source(cfg, &paths.source)?;
            let current_cleanup =
                capture_local_cleanup_manifest_metadata(&paths.source, &paths.root)?;
            if !source_cleanup_manifest_metadata_matches(&current_cleanup, &live_cleanup)
                || (job.layout_version < 2 && current_cleanup.layout != marker.payload)
            {
                bail!(
                    "committed destination is valid but source identity/layout changed; cleanup not authorized"
                );
            }
        }
        record_archive_event(
            state,
            &job,
            "local_verify",
            "info",
            "committed local destination and source cleanup identity verified",
        );
        report_archive_activity(
            state,
            &job,
            "source_cleanup",
            "queued",
            Some("destination verified; waiting for source cleanup authorization"),
            None,
            Some(&paths.source),
        );
        // Verification is intentionally side-effect free. Only the async live-qB gate may claim
        // Committed -> Cleaning after checking the hash again.
        return Ok(paths.destination);
    }

    if phase != ArchiveJobState::Cleaning {
        bail!(
            "local archive reconciliation cannot run from state {}",
            phase.as_str()
        );
    }
    report_archive_activity(
        state,
        &job,
        "local_verify",
        "running",
        Some("verifying the committed local payload at the cleanup boundary"),
        None,
        Some(&paths.destination),
    );
    let marker = verify_final_destination(&job, &paths)?;
    remove_matching_claim(&job, &paths, &marker)?;
    record_archive_event(
        state,
        &job,
        "local_verify",
        "info",
        "local destination verified at cleanup boundary",
    );
    report_archive_activity(
        state,
        &job,
        "source_cleanup",
        "queued",
        Some("cleanup boundary verified; waiting for final source-removal authorization"),
        None,
        Some(&paths.source),
    );
    // Verification only. The async orchestrator performs another exact qB GET before invoking
    // the source-only CleanupAuthorized phase.
    Ok(paths.destination)
}

fn prepare_or_recover_local_destination(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    staging_present: bool,
    destination_present: bool,
) -> Result<LocalArchiveMarker> {
    let source_present = path_entry_exists(&paths.source)?;
    if destination_present {
        let marker = verify_final_destination(job, paths)?;
        if source_present && job.layout_version < 2 {
            let source_layout = local_layout_summary(&paths.source, false)?;
            if source_layout != marker.payload {
                bail!(
                    "source and owned destination layouts differ for archive job {}",
                    job.id
                );
            }
        }
        return Ok(marker);
    }

    if job.layout_version >= 2 {
        if !staging_present {
            bail!("optimized layout-v2 archive has no complete workspace payload");
        }
        let marker = require_owned_staging_marker(job, paths)?;
        let staging_layout = local_layout_summary(&paths.staging, true)?;
        if staging_layout != marker.payload || staging_layout.file_count == 0 {
            bail!("layout-v2 workspace payload is incomplete; refusing final publish");
        }
        ensure_internal_marker(job, paths, &marker)?;
        return commit_local_staging(job, paths, &marker);
    }

    if staging_present {
        let marker = require_owned_staging_marker(job, paths)?;
        let staging_layout = local_layout_summary(&paths.staging, true)?;
        if source_present {
            let source_layout = local_layout_summary(&paths.source, false)?;
            if source_layout != marker.payload {
                bail!(
                    "local staging claim no longer matches source layout for archive job {}",
                    job.id
                );
            }
            if staging_layout != marker.payload {
                // The random job claim proves this partial tree is ours. It is therefore safe to
                // remove and rebuild it; an unclaimed path is never cleaned automatically.
                remove_owned_staging(job, paths, &marker)?;
                return transfer_local(job, paths);
            }
        } else if staging_layout != marker.payload {
            bail!(
                "source is missing and local staging is not completely verified; refusing commit"
            );
        }
        ensure_internal_marker(job, paths, &marker)?;
        return commit_local_staging(job, paths, &marker);
    }

    if !source_present {
        bail!("source, staging and destination are all missing");
    }
    transfer_local(job, paths)
}

fn transfer_local(job: &ArchiveJobRecord, paths: &LocalJobPaths) -> Result<LocalArchiveMarker> {
    if path_entry_exists(&paths.destination)? {
        bail!(
            "destination already exists: {}",
            paths.destination.display()
        );
    }
    if path_entry_exists(&paths.staging)? {
        bail!("staging already exists: {}", paths.staging.display());
    }
    validate_archive_tree_root(&paths.source, "local archive source")?;
    ensure_source_marker_name_is_free(&paths.source)?;
    let expected_cleanup = source_cleanup_manifest_from_job(job)?;
    let current_cleanup = capture_local_cleanup_manifest_metadata(&paths.source, &paths.root)?;
    if !source_cleanup_manifest_metadata_matches(&current_cleanup, &expected_cleanup) {
        bail!("local archive source identity changed after optimization; refusing transfer");
    }
    let payload = current_cleanup.layout.clone();
    if payload.file_count == 0 {
        bail!("optimized local archive source is empty");
    }
    let marker = expected_local_marker(job, paths, payload)?;
    acquire_local_claim(job, paths, &marker)?;

    let result = (|| -> Result<LocalArchiveMarker> {
        if same_filesystem(&paths.source, &paths.root)? {
            stage_by_rename(&paths.source, &paths.staging, job, paths, &marker)?;
        } else {
            fs::create_dir(&paths.staging)
                .with_context(|| format!("create local staging {}", paths.staging.display()))?;
            sync_parent(&paths.staging)?;
            write_marker_create_new(&paths.staging.join(LOCAL_MARKER_NAME), &marker)?;
            copy_to_existing_staging(&paths.source, &paths.staging)?;
        }
        apply_sanitized_payload_permissions(
            &paths.staging,
            &paths.source,
            &paths.root,
            &expected_cleanup,
        )?;
        let staging_layout = local_layout_summary(&paths.staging, true)?;
        if staging_layout != marker.payload {
            bail!("local staging layout verification failed");
        }
        ensure_internal_marker(job, paths, &marker)?;
        commit_local_staging(job, paths, &marker)
    })();
    if result.is_err() && !path_entry_exists(&paths.staging).unwrap_or(true) {
        // If no filesystem payload was created, leave no stale claim. Once staging exists the
        // claim is intentionally retained so recovery can prove whether cleanup is safe.
        let _ = remove_matching_claim(job, paths, &marker);
    }
    result
}

fn stage_by_rename(
    source: &Path,
    staging: &Path,
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    marker: &LocalArchiveMarker,
) -> Result<()> {
    let cleanup = source_cleanup_manifest_from_job(job)?;
    if cleanup.local_same_filesystem != Some(true) {
        bail!("local rename selected without a persisted same-filesystem identity");
    }
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
        bail!("local archive source root is a symlink or special file");
    }
    if metadata.is_dir() {
        fs::rename(source, staging).with_context(|| {
            format!(
                "stage local directory {} -> {}",
                source.display(),
                staging.display()
            )
        })?;
        // Persist removal from the download directory before recording the new marker, then
        // persist the marker and staging entry before the final rename.
        sync_parent(source)?;
        sync_parent(staging)?;
        if let Err(identity_error) = verify_renamed_local_payload_identity(paths, staging, &cleanup)
        {
            if !path_entry_exists(source)? {
                fs::rename(staging, source)
                    .context("restore local source after renamed identity mismatch")?;
                sync_parent(source)?;
                sync_parent(staging)?;
                let _ = remove_matching_claim(job, paths, marker);
            }
            return Err(identity_error);
        }
        write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), marker)?;
        return Ok(());
    }

    // For a single file, flushing it after rename is too late to establish the correct ordering:
    // first make file data durable, then the staging directory/marker, then the rename and both
    // directory entries. This is also safe to resume after any individual fsync.
    File::open(source)?.sync_all()?;
    fs::create_dir(staging)?;
    sync_parent(staging)?;
    write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), marker)?;
    let file_name = source.file_name().context("source file has no name")?;
    let staged_file = staging.join(file_name);
    fs::rename(source, &staged_file)?;
    File::open(&staged_file)?.sync_all()?;
    sync_parent(source)?;
    File::open(staging)?.sync_all()?;
    sync_parent(staging)?;
    if let Err(identity_error) = verify_renamed_local_payload_identity(paths, staging, &cleanup) {
        if !path_entry_exists(source)? {
            fs::rename(&staged_file, source)
                .context("restore single-file source after renamed identity mismatch")?;
            sync_parent(source)?;
            File::open(staging)?.sync_all()?;
            let _ = remove_owned_staging(job, paths, marker);
        }
        return Err(identity_error);
    }
    ensure_internal_marker(job, paths, marker)
}

fn copy_to_existing_staging(source: &Path, staging: &Path) -> Result<()> {
    if fs::symlink_metadata(source)?.is_file() {
        let file_name = source.file_name().context("source file has no name")?;
        copy_file(source, &staging.join(file_name))?;
    } else {
        copy_tree_contents(source, staging)?;
    }
    sync_tree(staging)?;
    Ok(())
}

fn copy_to_existing_staging_tracked(
    state: &StateStore,
    job: &ArchiveJobRecord,
    source: &Path,
    staging: &Path,
    total_bytes: u64,
) -> Result<()> {
    let mut copied_bytes = 0_u64;
    let report_step = (total_bytes / 100).max(16 * 1024 * 1024).max(1);
    let mut next_report = report_step;
    copy_to_existing_staging_with_progress(source, staging, &mut |path, bytes| {
        copied_bytes = copied_bytes.saturating_add(bytes);
        if total_bytes > 0 && copied_bytes >= next_report {
            let detail = format!("copied {copied_bytes} of {total_bytes} bytes into workspace");
            report_archive_activity(
                state,
                job,
                "workspace_transfer",
                "running",
                Some(&detail),
                Some((copied_bytes.min(total_bytes), total_bytes, "bytes")),
                Some(path),
            );
            next_report = copied_bytes.saturating_add(report_step);
        }
    })?;
    report_archive_activity(
        state,
        job,
        "workspace_transfer",
        "running",
        Some("workspace copy completed; layout verification is pending"),
        Some((total_bytes, total_bytes, "bytes")),
        Some(staging),
    );
    Ok(())
}

fn copy_to_existing_staging_with_progress<F>(
    source: &Path,
    staging: &Path,
    progress: &mut F,
) -> Result<()>
where
    F: FnMut(&Path, u64),
{
    if fs::symlink_metadata(source)?.is_file() {
        let file_name = source.file_name().context("source file has no name")?;
        copy_file(source, &staging.join(file_name))?;
        progress(source, fs::symlink_metadata(source)?.len());
    } else {
        copy_tree_contents_with_progress(source, staging, progress)?;
    }
    sync_tree(staging)?;
    Ok(())
}

fn hardlink_to_existing_staging_with_progress<F>(
    source: &Path,
    staging: &Path,
    progress: &mut F,
) -> Result<()>
where
    F: FnMut(&Path, u64),
{
    if fs::symlink_metadata(source)?.is_file() {
        let file_name = source.file_name().context("source file has no name")?;
        hardlink_regular_file(source, &staging.join(file_name))?;
        progress(source, fs::symlink_metadata(source)?.len());
    } else {
        hardlink_tree_contents_with_progress(source, staging, progress)?;
    }
    sync_directory_tree(staging)
}

fn hardlink_tree_contents_with_progress<F>(
    source: &Path,
    destination: &Path,
    progress: &mut F,
) -> Result<()>
where
    F: FnMut(&Path, u64),
{
    validate_archive_directory_root(source, "hardlink archive source directory")?;
    validate_archive_directory_root(destination, "hardlink archive workspace directory")?;
    let source_metadata = fs::symlink_metadata(source)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            fs::create_dir(&to)?;
            hardlink_tree_contents_with_progress(&from, &to, progress)?;
        } else if file_type.is_file() {
            let metadata = entry.metadata()?;
            hardlink_regular_file(&from, &to)?;
            progress(&from, metadata.len());
        } else {
            bail!("archive source contains a symlink or unsupported special file");
        }
    }
    apply_temporary_directory_permissions(destination, &source_metadata)
}

#[cfg(target_os = "linux")]
fn hardlink_regular_file(source: &Path, destination: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let before = fs::symlink_metadata(source)?;
    if before.file_type().is_symlink() || !before.is_file() {
        bail!(
            "hardlink source is not a real regular file: {}",
            source.display()
        );
    }
    let source_parent = source.parent().context("hardlink source has no parent")?;
    let destination_parent = destination
        .parent()
        .context("hardlink destination has no parent")?;
    let mut directory_options = fs::OpenOptions::new();
    directory_options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let source_directory = directory_options.open(source_parent)?;
    let destination_directory = directory_options.open(destination_parent)?;
    let source_name = CString::new(
        source
            .file_name()
            .context("hardlink source has no file name")?
            .as_bytes(),
    )
    .context("hardlink source name contains a NUL byte")?;
    let destination_name = CString::new(
        destination
            .file_name()
            .context("hardlink destination has no file name")?
            .as_bytes(),
    )
    .context("hardlink destination name contains a NUL byte")?;
    // SAFETY: both pointers are live C strings and both directory descriptors stay open for the
    // syscall. No AT_SYMLINK_FOLLOW flag is supplied, so the kernel links exactly the
    // lstat-validated source entry instead of following a final symlink.
    let result = unsafe {
        libc::linkat(
            source_directory.as_raw_fd(),
            source_name.as_ptr(),
            destination_directory.as_raw_fd(),
            destination_name.as_ptr(),
            0,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!("hardlink {} -> {}", source.display(), destination.display())
        });
    }
    let source_after = fs::symlink_metadata(source)?;
    let destination_after = fs::symlink_metadata(destination)?;
    if source_after.file_type().is_symlink()
        || !source_after.is_file()
        || destination_after.file_type().is_symlink()
        || !destination_after.is_file()
        || metadata_device_inode(&before) != metadata_device_inode(&source_after)
        || metadata_device_inode(&source_after) != metadata_device_inode(&destination_after)
        || before.len() != source_after.len()
        || before.len() != destination_after.len()
        || !metadata_matches_hardlink_stable_fields(&source_after, &before)
        || !metadata_matches_hardlink_stable_fields(&destination_after, &before)
    {
        bail!(
            "hardlink source or destination changed during creation: {}",
            source.display()
        );
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn hardlink_regular_file(_source: &Path, _destination: &Path) -> Result<()> {
    bail!("hardlink_cow_v1 requires Linux linkat")
}

fn metadata_matches_hardlink_stable_fields(
    current: &fs::Metadata,
    expected: &fs::Metadata,
) -> bool {
    let (current_mtime_sec, current_mtime_nsec, _, _, current_mode) =
        metadata_unix_identity(current);
    let (expected_mtime_sec, expected_mtime_nsec, _, _, expected_mode) =
        metadata_unix_identity(expected);
    current_mtime_sec == expected_mtime_sec
        && current_mtime_nsec == expected_mtime_nsec
        && current_mode == expected_mode
}

fn commit_local_staging(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    marker: &LocalArchiveMarker,
) -> Result<LocalArchiveMarker> {
    if path_entry_exists(&paths.destination)? {
        bail!("destination appeared while local staging was being committed");
    }
    let cleanup = source_cleanup_manifest_from_job(job)?;
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    let live_cleanup =
        hardlink_post_source_identity(job, &snapshot, &cleanup)?.unwrap_or_else(|| cleanup.clone());
    if job.layout_version >= 2 {
        if !path_entry_exists(&paths.source)? {
            bail!("layout-v2 archive source disappeared at the publish boundary");
        }
        let current_cleanup = capture_local_cleanup_manifest_metadata(&paths.source, &paths.root)?;
        if !source_cleanup_manifest_metadata_matches(&current_cleanup, &live_cleanup) {
            bail!(
                "layout-v2 archive source identity or content changed at the publish boundary; source preserved"
            );
        }
    }
    if snapshot.workspace_transfer_protocol == WorkspaceTransferProtocol::CopyV1 {
        apply_sanitized_payload_permissions(&paths.staging, &paths.source, &paths.root, &cleanup)?;
    }
    require_exact_internal_marker(job, paths, &paths.staging, marker)?;
    let layout = local_layout_summary(&paths.staging, true)?;
    if layout != marker.payload {
        bail!("refusing to commit an incomplete local staging tree");
    }
    if job.layout_version < 2 {
        verify_renamed_local_payload_identity(paths, &paths.staging, &cleanup)?;
    }
    let publish = if job.layout_version >= 2 {
        rename_no_replace(&paths.staging, &paths.destination)
    } else {
        fs::rename(&paths.staging, &paths.destination).map_err(anyhow::Error::from)
    };
    publish.with_context(|| {
        format!(
            "commit local staging {} -> {}",
            paths.staging.display(),
            paths.destination.display()
        )
    })?;
    sync_parent(&paths.destination)?;
    let verified = verify_final_destination(job, paths)?;
    remove_matching_claim(job, paths, &verified)?;
    Ok(verified)
}

fn remove_owned_staging(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    marker: &LocalArchiveMarker,
) -> Result<()> {
    require_owned_staging_marker(job, paths)?;
    validate_archive_tree_root(&paths.staging, "job-owned local staging")?;
    let internal = paths.staging.join(LOCAL_MARKER_NAME);
    if path_entry_exists(&internal)? {
        require_exact_internal_marker(job, paths, &paths.staging, marker)?;
    }
    remove_path(&paths.staging)?;
    sync_parent(&paths.staging)?;
    remove_matching_claim(job, paths, marker)
}

fn verify_final_destination(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
) -> Result<LocalArchiveMarker> {
    validate_archive_directory_root(&paths.destination, "local archive destination")?;
    let marker_path = paths.destination.join(LOCAL_MARKER_NAME);
    let marker = read_required_local_marker(&marker_path)?;
    ensure_local_marker_binding(&marker, job, paths)?;
    let layout = local_layout_summary(&paths.destination, true)?;
    if layout != marker.payload || layout.file_count == 0 {
        bail!("local archive destination marker exists but payload layout verification failed");
    }
    let cleanup = source_cleanup_manifest_from_job(job)?;
    if job.layout_version < 2 {
        verify_renamed_local_payload_identity(paths, &paths.destination, &cleanup)?;
    }
    Ok(marker)
}

fn require_owned_staging_marker(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
) -> Result<LocalArchiveMarker> {
    validate_archive_directory_root(&paths.staging, "local archive staging")?;
    let internal_path = paths.staging.join(LOCAL_MARKER_NAME);
    let internal = read_optional_local_marker(&internal_path)?;
    let claim = read_optional_local_marker(&paths.claim)?;
    let marker = match (internal, claim) {
        (Some(internal), Some(claim)) => {
            if internal != claim {
                bail!("local staging marker and claim disagree");
            }
            internal
        }
        (Some(marker), None) | (None, Some(marker)) => marker,
        (None, None) => bail!("local staging has no matching qb-manager ownership marker"),
    };
    ensure_local_marker_binding(&marker, job, paths)?;
    Ok(marker)
}

fn ensure_internal_marker(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    marker: &LocalArchiveMarker,
) -> Result<()> {
    let marker_path = paths.staging.join(LOCAL_MARKER_NAME);
    match read_optional_local_marker(&marker_path)? {
        Some(existing) => {
            ensure_local_marker_binding(&existing, job, paths)?;
            if existing != *marker {
                bail!("existing local staging marker has a different payload manifest");
            }
            Ok(())
        }
        None => write_marker_create_new(&marker_path, marker),
    }
}

fn require_exact_internal_marker(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    directory: &Path,
    expected: &LocalArchiveMarker,
) -> Result<()> {
    let actual = read_required_local_marker(&directory.join(LOCAL_MARKER_NAME))?;
    ensure_local_marker_binding(&actual, job, paths)?;
    if actual != *expected {
        bail!("local archive marker payload does not match the job claim");
    }
    Ok(())
}
