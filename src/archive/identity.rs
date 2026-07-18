fn validate_local_source(cfg: &Config, source: &Path) -> Result<()> {
    validate_archive_tree_root(source, "local archive source")?;
    let resolved = cfg.validate_download_path(source)?;
    if resolved != source {
        bail!(
            "local archive source {} is no longer its canonical download path {}",
            source.display(),
            resolved.display()
        );
    }
    ensure_source_marker_name_is_free(source)?;
    // Walk metadata now, before any destructive step, so a symlink or special file anywhere in
    // the source tree cannot be silently skipped or followed later.
    let _ = tree_layout(source)?;
    Ok(())
}
fn validate_job_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        bail!("archive job id is unsafe for a local claim filename");
    }
    Ok(())
}

fn validate_direct_child(root: &Path, child: &Path, label: &str) -> Result<()> {
    if child.parent() != Some(root) {
        bail!(
            "{label} {} is outside immutable root {}",
            child.display(),
            root.display()
        );
    }
    let name = child
        .file_name()
        .context("local archive child path has no filename")?;
    if os_str_bytes(name).len() > EXT4_COMPONENT_MAX_BYTES {
        bail!("{label} filename exceeds the ext4 255-byte component limit");
    }
    Ok(())
}

fn local_root_identity_for_target(
    target: &Library,
    canonical_root: &Path,
) -> Result<Option<LocalRootIdentity>> {
    match target.backend {
        LibraryBackend::Local { .. } => current_local_root_identity(canonical_root).map(Some),
        LibraryBackend::RcloneMount { .. } => Ok(None),
    }
}

fn current_local_root_identity(root: &Path) -> Result<LocalRootIdentity> {
    let metadata = fs::symlink_metadata(root)
        .with_context(|| format!("inspect local library root {}", root.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("local library root must be an existing real directory");
    }
    let canonical_path = fs::canonicalize(root)
        .with_context(|| format!("canonicalize local library root {}", root.display()))?;
    if canonical_path != root {
        bail!(
            "local library root must already be canonical and cannot traverse symlinks: {}",
            root.display()
        );
    }
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt;
        (Some(metadata.dev()), Some(metadata.ino()))
    };
    #[cfg(not(unix))]
    let (device, inode) = (None, None);
    Ok(LocalRootIdentity {
        canonical_path,
        device,
        inode,
    })
}

fn prepare_workspace_root(target: &Library) -> Result<PathBuf> {
    let workspace = target.workspace_root();
    fs::create_dir_all(workspace)
        .with_context(|| format!("create archive workspace root {}", workspace.display()))?;
    let identity = current_local_root_identity(workspace)?;
    if identity.canonical_path != workspace {
        bail!(
            "archive workspace root must already be canonical and cannot traverse symlinks: {}",
            workspace.display()
        );
    }
    let root = target.root();
    if workspace == root || workspace.starts_with(root) || root.starts_with(workspace) {
        bail!("archive workspace root must be outside the media library root");
    }
    if target.kind() == LibraryKind::Local && !same_filesystem(workspace, root)? {
        bail!("local archive workspace must be on the same filesystem as its media root");
    }
    Ok(identity.canonical_path)
}

fn archive_workspace_payload(target: &Library, job_id: &str) -> Result<PathBuf> {
    validate_job_id(job_id)?;
    let workspace_root = prepare_workspace_root(target)?;
    let job = workspace_root.join(job_id);
    validate_direct_child(&workspace_root, &job, "archive workspace job")?;
    let payload = job.join("payload");
    validate_direct_child(&job, &payload, "archive workspace payload")?;
    Ok(payload)
}

fn select_workspace_transfer_protocol(
    source: &Path,
    workspace_root: &Path,
) -> Result<WorkspaceTransferProtocol> {
    if !cfg!(target_os = "linux") {
        return Ok(WorkspaceTransferProtocol::CopyV1);
    }
    if !same_filesystem(source, workspace_root)? {
        return Ok(WorkspaceTransferProtocol::CopyV1);
    }
    match probe_workspace_hardlink(workspace_root) {
        Ok(()) => Ok(WorkspaceTransferProtocol::HardlinkCowV1),
        Err(error) => {
            warn!(
                workspace = %workspace_root.display(),
                error = %format!("{error:#}"),
                "workspace hardlink probe failed; new archive will use copy_v1"
            );
            Ok(WorkspaceTransferProtocol::CopyV1)
        }
    }
}

fn probe_workspace_hardlink(workspace_root: &Path) -> Result<()> {
    validate_archive_directory_root(workspace_root, "archive workspace hardlink probe root")?;
    let id = Uuid::new_v4().simple().to_string();
    let source = workspace_root.join(format!(".hardlink-probe-{id}"));
    let linked = workspace_root.join(format!(".hardlink-probe-{id}.link"));
    validate_direct_child(workspace_root, &source, "archive workspace hardlink probe")?;
    validate_direct_child(
        workspace_root,
        &linked,
        "archive workspace hardlink probe link",
    )?;
    let result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&source)?;
        file.sync_all()?;
        fs::hard_link(&source, &linked)?;
        let source_metadata = fs::symlink_metadata(&source)?;
        let linked_metadata = fs::symlink_metadata(&linked)?;
        if !source_metadata.is_file()
            || !linked_metadata.is_file()
            || metadata_device_inode(&source_metadata) != metadata_device_inode(&linked_metadata)
        {
            bail!("workspace hardlink probe did not preserve the regular-file inode");
        }
        fs::remove_file(&linked)?;
        fs::remove_file(&source)?;
        sync_parent(&source)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&linked);
        let _ = fs::remove_file(&source);
    }
    result
}

fn validated_workspace_job_paths(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
) -> Result<(PathBuf, PathBuf, PathBuf)> {
    if job.layout_version < 2 {
        bail!("legacy archive job does not use an external workspace layout");
    }
    if snapshot.library.id != job.library_id {
        bail!("archive workspace snapshot library id does not match its job");
    }
    validate_job_id(&job.id)?;
    let workspace_root = snapshot.library.workspace_root().to_path_buf();
    let expected_identity = snapshot
        .workspace_root_identity
        .as_ref()
        .context("layout-v2 archive snapshot has no workspace identity")?;
    if current_local_root_identity(&workspace_root)? != *expected_identity {
        bail!("archive workspace root identity changed or its mount disconnected");
    }
    let workspace_job = workspace_root.join(&job.id);
    validate_direct_child(&workspace_root, &workspace_job, "archive workspace job")?;
    let payload = workspace_job.join("payload");
    validate_direct_child(&workspace_job, &payload, "archive workspace payload")?;
    if Path::new(&job.staging) != payload {
        bail!(
            "archive staging path {} does not match immutable workspace payload {}",
            job.staging,
            payload.display()
        );
    }
    Ok((workspace_root, workspace_job, payload))
}

fn workspace_cow_marker_path(workspace_job: &Path) -> Result<PathBuf> {
    let marker = workspace_job.join(WORKSPACE_COW_MARKER_NAME);
    validate_direct_child(workspace_job, &marker, "archive workspace COW marker")?;
    Ok(marker)
}

fn expected_building_cow_marker(
    job: &ArchiveJobRecord,
    cleanup: &SourceCleanupManifest,
) -> Result<WorkspaceCowMarker> {
    Ok(WorkspaceCowMarker {
        version: WORKSPACE_COW_MARKER_VERSION,
        job_id: job.id.clone(),
        torrent_hash: job.hash.clone(),
        library_id: job.library_id.clone(),
        source_cleanup_sha256: source_cleanup_digest(cleanup)?,
        phase: WorkspaceCowPhase::Building,
        post_link_source: None,
        optimized_layout: None,
    })
}

fn validate_complete_cow_marker_size(
    job: &ArchiveJobRecord,
    cleanup: &SourceCleanupManifest,
) -> Result<()> {
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    if snapshot.workspace_transfer_protocol != WorkspaceTransferProtocol::HardlinkCowV1 {
        return Ok(());
    }
    let marker = WorkspaceCowMarker {
        version: WORKSPACE_COW_MARKER_VERSION,
        job_id: job.id.clone(),
        torrent_hash: job.hash.clone(),
        library_id: job.library_id.clone(),
        source_cleanup_sha256: source_cleanup_digest(cleanup)?,
        phase: WorkspaceCowPhase::Complete,
        post_link_source: Some(cleanup_manifest_upper_bound(cleanup.clone())),
        optimized_layout: Some(cleanup_manifest_encoding_upper_bound(
            cleanup.layout.clone(),
        )),
    };
    if serde_json::to_vec(&marker)?.len()
        > usize::try_from(MAX_WORKSPACE_COW_MARKER_BYTES).unwrap_or(usize::MAX)
    {
        bail!("worst-case archive workspace COW marker exceeds 32 MiB");
    }
    Ok(())
}

fn ensure_cow_marker_binding(
    marker: &WorkspaceCowMarker,
    job: &ArchiveJobRecord,
    cleanup: &SourceCleanupManifest,
) -> Result<()> {
    if marker.version != WORKSPACE_COW_MARKER_VERSION
        || marker.job_id != job.id
        || !marker.torrent_hash.eq_ignore_ascii_case(&job.hash)
        || marker.library_id != job.library_id
        || marker.source_cleanup_sha256 != source_cleanup_digest(cleanup)?
    {
        bail!("archive workspace COW marker does not match its immutable job");
    }
    match marker.phase {
        WorkspaceCowPhase::Building => {
            if marker.post_link_source.is_some() || marker.optimized_layout.is_some() {
                bail!("building workspace COW marker contains completion evidence");
            }
        }
        WorkspaceCowPhase::Complete => {
            let post = marker
                .post_link_source
                .as_ref()
                .context("complete workspace COW marker has no post-link source identity")?;
            validate_source_cleanup_manifest(post)?;
            let layout = marker
                .optimized_layout
                .as_ref()
                .context("complete workspace COW marker has no optimized layout")?;
            validate_layout_summary_integrity(layout)?;
        }
    }
    Ok(())
}

fn read_optional_cow_marker(path: &Path) -> Result<Option<WorkspaceCowMarker>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_WORKSPACE_COW_MARKER_BYTES
    {
        bail!("archive workspace COW marker is not a bounded regular file");
    }
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes)
        .context("parse archive workspace COW marker")
        .map(Some)
}

fn write_cow_marker_atomic(path: &Path, marker: &WorkspaceCowMarker) -> Result<()> {
    let bytes = serde_json::to_vec(marker).context("serialize archive workspace COW marker")?;
    if bytes.len() > usize::try_from(MAX_WORKSPACE_COW_MARKER_BYTES).unwrap_or(usize::MAX) {
        bail!("archive workspace COW marker exceeds the 32 MiB safety limit");
    }
    let parent = path
        .parent()
        .context("workspace COW marker has no parent")?;
    let temporary = parent.join(format!(
        ".{WORKSPACE_COW_MARKER_NAME}.{}.tmp",
        Uuid::new_v4().simple()
    ));
    validate_direct_child(parent, &temporary, "temporary workspace COW marker")?;
    let result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        sync_parent(path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn hardlink_post_source_identity(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
    original: &SourceCleanupManifest,
) -> Result<Option<SourceCleanupManifest>> {
    if snapshot.workspace_transfer_protocol != WorkspaceTransferProtocol::HardlinkCowV1 {
        return Ok(None);
    }
    let (_, workspace_job, _) = validated_workspace_job_paths(job, snapshot)?;
    let marker_path = workspace_cow_marker_path(&workspace_job)?;
    let marker = read_optional_cow_marker(&marker_path)?
        .context("hardlink archive has no durable workspace COW marker")?;
    ensure_cow_marker_binding(&marker, job, original)?;
    if marker.phase != WorkspaceCowPhase::Complete {
        bail!("hardlink archive workspace COW marker is not complete");
    }
    marker
        .post_link_source
        .context("complete hardlink archive has no post-link source identity")
        .map(Some)
}

fn remove_matching_cow_marker(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
    cleanup: &SourceCleanupManifest,
    workspace_job: &Path,
) -> Result<()> {
    if snapshot.workspace_transfer_protocol != WorkspaceTransferProtocol::HardlinkCowV1 {
        return Ok(());
    }
    let path = workspace_cow_marker_path(workspace_job)?;
    let Some(marker) = read_optional_cow_marker(&path)? else {
        // Cleanup is intentionally restartable. A crash may happen after the durable marker was
        // unlinked and its parent synced but before the now-empty job directory was removed. Only
        // accept that exact terminal shape; an absent marker beside any entry remains suspicious.
        if fs::read_dir(workspace_job)?.next().is_none() {
            return Ok(());
        }
        bail!("hardlink workspace cleanup has no COW marker");
    };
    ensure_cow_marker_binding(&marker, job, cleanup)?;
    if marker.phase != WorkspaceCowPhase::Complete {
        bail!("refusing to remove an incomplete hardlink workspace COW marker");
    }
    fs::remove_file(&path)?;
    sync_parent(&path)
}

fn capture_source_cleanup_for_target(
    target: &Library,
    source: &Path,
    destination_root: &Path,
) -> Result<SourceCleanupManifest> {
    match target.kind() {
        LibraryKind::Local => capture_local_cleanup_manifest(source, destination_root),
        LibraryKind::RcloneMount => capture_source_cleanup_manifest(source),
    }
}

fn current_source_root_identity(source: &Path) -> Result<SourceRootIdentity> {
    let metadata = fs::symlink_metadata(source)
        .with_context(|| format!("inspect archive source root {}", source.display()))?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!("archive source root must be a real regular file or directory");
    }
    let canonical_path = fs::canonicalize(source)
        .with_context(|| format!("canonicalize archive source root {}", source.display()))?;
    if canonical_path != source {
        bail!(
            "archive source root must already be canonical and cannot traverse symlinks: {}",
            source.display()
        );
    }
    let (device, inode) = metadata_device_inode(&metadata);
    let (mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, unix_mode) =
        metadata_unix_identity(&metadata);
    Ok(SourceRootIdentity {
        canonical_path,
        source_is_file: metadata.is_file(),
        device,
        inode,
        mtime_sec,
        mtime_nsec,
        ctime_sec,
        ctime_nsec,
        unix_mode,
    })
}

fn source_path_identity(relative: &Path, metadata: &fs::Metadata) -> SourcePathIdentity {
    let (device, inode) = metadata_device_inode(metadata);
    let (mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, unix_mode) =
        metadata_unix_identity(metadata);
    SourcePathIdentity {
        relative_path_hex: hex_encode(os_str_bytes(relative.as_os_str()).as_ref()),
        content_sha256: None,
        content_digest_scheme: None,
        device,
        inode,
        mtime_sec,
        mtime_nsec,
        ctime_sec,
        ctime_nsec,
        unix_mode,
    }
}

#[cfg(unix)]
fn metadata_device_inode(metadata: &fs::Metadata) -> (Option<u64>, Option<u64>) {
    use std::os::unix::fs::MetadataExt;
    (Some(metadata.dev()), Some(metadata.ino()))
}

#[cfg(not(unix))]
fn metadata_device_inode(_metadata: &fs::Metadata) -> (Option<u64>, Option<u64>) {
    (None, None)
}

#[cfg(unix)]
fn metadata_unix_identity(metadata: &fs::Metadata) -> UnixMetadataIdentity {
    use std::os::unix::fs::MetadataExt;
    (
        Some(metadata.mtime()),
        Some(metadata.mtime_nsec()),
        Some(metadata.ctime()),
        Some(metadata.ctime_nsec()),
        Some(metadata.mode() & 0o7777),
    )
}

#[cfg(not(unix))]
fn metadata_unix_identity(_metadata: &fs::Metadata) -> UnixMetadataIdentity {
    (None, None, None, None, None)
}

fn sampled_sha256_ranges(file_size: u64) -> Vec<(u64, u64)> {
    if file_size <= SAMPLED_SHA256_FULL_FILE_MAX_BYTES {
        return vec![(0, file_size)];
    }
    (0..SAMPLED_SHA256_SEGMENTS)
        .map(|index| {
            let boundary = |part: u64| {
                u64::try_from(
                    u128::from(file_size) * u128::from(part) / u128::from(SAMPLED_SHA256_SEGMENTS),
                )
                .unwrap_or(file_size)
            };
            let interval_start = boundary(index);
            let interval_end = boundary(index + 1);
            let offset =
                interval_start + (interval_end - interval_start - SAMPLED_SHA256_SEGMENT_BYTES) / 2;
            (offset, SAMPLED_SHA256_SEGMENT_BYTES)
        })
        .collect()
}

fn stable_file_content_digest(
    path: &Path,
    expected_metadata: &fs::Metadata,
    scheme: ContentDigestScheme,
) -> Result<String> {
    if expected_metadata.file_type().is_symlink() || !expected_metadata.is_file() {
        bail!(
            "content identity target is not a regular file: {}",
            path.display()
        );
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("open content identity target {}", path.display()))?;
    let opened_before = file
        .metadata()
        .with_context(|| format!("inspect opened content identity target {}", path.display()))?;
    if !same_regular_file_metadata(&opened_before, expected_metadata) {
        bail!(
            "file changed before its content identity was captured: {}",
            path.display()
        );
    }

    let mut digest = Sha256::new();
    // One MiB keeps each sampled range to a single read on the common path while retaining one
    // allocation and one open file descriptor for the complete fingerprint task.
    let mut buffer =
        vec![0_u8; usize::try_from(SAMPLED_SHA256_SEGMENT_BYTES).unwrap_or(1024 * 1024)];
    let sampled_bytes = match scheme {
        ContentDigestScheme::FullSha256V1 => {
            bail!(
                "full_sha256_v1 content verification is retired; legacy task requires offline review: {}",
                path.display()
            )
        }
        ContentDigestScheme::SampledSha256100x1mV1 => {
            digest.update(SAMPLED_SHA256_PROTOCOL);
            digest.update(opened_before.len().to_be_bytes());
            let ranges = sampled_sha256_ranges(opened_before.len());
            let sampled_bytes = ranges.iter().map(|(_, length)| length).sum::<u64>();
            for (index, (offset, length)) in ranges.into_iter().enumerate() {
                file.seek(SeekFrom::Start(offset)).with_context(|| {
                    format!("seek sampled content identity target {}", path.display())
                })?;
                digest.update(u64::try_from(index).unwrap_or(u64::MAX).to_be_bytes());
                digest.update(offset.to_be_bytes());
                digest.update(length.to_be_bytes());
                let mut remaining = length;
                while remaining > 0 {
                    let wanted =
                        usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
                    let read = file.read(&mut buffer[..wanted]).with_context(|| {
                        format!("hash sampled content identity target {}", path.display())
                    })?;
                    if read == 0 {
                        bail!(
                            "content identity target was truncated while hashing: {}",
                            path.display()
                        );
                    }
                    digest.update(&buffer[..read]);
                    remaining -= u64::try_from(read).unwrap_or(remaining);
                }
            }
            sampled_bytes
        }
    };

    let opened_after = file.metadata().with_context(|| {
        format!(
            "reinspect opened content identity target {}",
            path.display()
        )
    })?;
    let path_after = fs::symlink_metadata(path)
        .with_context(|| format!("reinspect content identity target {}", path.display()))?;
    if !same_regular_file_metadata(&opened_before, &opened_after)
        || !same_regular_file_metadata(&opened_after, &path_after)
    {
        bail!(
            "file changed while its content identity was captured: {}",
            path.display()
        );
    }
    info!(
        scheme = "sampled_sha256_100x1m_v1",
        file_size = opened_before.len(),
        sampled_bytes,
        path = %path.display(),
        "archive content fingerprint captured"
    );
    Ok(format!("{:x}", digest.finalize()))
}

fn same_regular_file_metadata(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.is_file()
        && right.is_file()
        && left.len() == right.len()
        && metadata_device_inode(left) == metadata_device_inode(right)
        && metadata_unix_identity(left) == metadata_unix_identity(right)
}

fn file_content_matches_identity(
    path: &Path,
    metadata: &fs::Metadata,
    expected: &SourcePathIdentity,
) -> Result<bool> {
    let Some(expected_sha256) = expected.content_sha256.as_deref() else {
        // Manifests written before content identities were introduced retain their original
        // timestamp/inode semantics. New manifests always take the stronger branch below.
        return Ok(true);
    };
    let scheme = expected
        .content_digest_scheme
        .unwrap_or(ContentDigestScheme::FullSha256V1);
    if scheme == ContentDigestScheme::FullSha256V1 {
        bail!(
            "full_sha256_v1 content verification is retired; legacy task requires offline review: {}",
            path.display()
        );
    }
    Ok(stable_file_content_digest(path, metadata, scheme)? == expected_sha256)
}

fn capture_source_cleanup_manifest(source: &Path) -> Result<SourceCleanupManifest> {
    capture_source_cleanup_manifest_filtered_with_content(source, false, ContentCapture::New)
}

fn capture_source_cleanup_manifest_metadata(source: &Path) -> Result<SourceCleanupManifest> {
    capture_source_cleanup_manifest_filtered_with_content(source, false, ContentCapture::None)
}

fn capture_source_cleanup_manifest_like(
    source: &Path,
    ignore_root_marker: bool,
    expected: &SourceCleanupManifest,
) -> Result<SourceCleanupManifest> {
    capture_source_cleanup_manifest_filtered_with_content(
        source,
        ignore_root_marker,
        ContentCapture::Expected(expected),
    )
}

#[derive(Clone, Copy)]
enum ContentCapture<'a> {
    New,
    Expected(&'a SourceCleanupManifest),
    None,
}

fn capture_source_cleanup_manifest_filtered_with_content(
    source: &Path,
    ignore_root_marker: bool,
    content_capture: ContentCapture<'_>,
) -> Result<SourceCleanupManifest> {
    let root_identity = current_source_root_identity(source)?;
    let (layout, directories) = tree_layout_and_directories_filtered(source, ignore_root_marker)?;
    let summary = local_layout_summary_from_parts(&layout, &directories)?;
    let mut file_identities = Vec::with_capacity(layout.len());
    for (relative, expected_size) in &layout {
        let path = if root_identity.source_is_file {
            source.to_path_buf()
        } else {
            source.join(relative)
        };
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("capture cleanup identity for {}", path.display()))?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() != *expected_size
        {
            bail!(
                "archive source file changed while its cleanup identity was captured: {}",
                path.display()
            );
        }
        let mut identity = source_path_identity(relative, &metadata);
        let scheme = match content_capture {
            ContentCapture::New => Some(ContentDigestScheme::SampledSha256100x1mV1),
            ContentCapture::Expected(expected) => {
                let frozen = expected_path_identity(&expected.file_identities, relative)
                    .context("expected cleanup content identity is missing")?;
                identity.content_digest_scheme = frozen.content_digest_scheme;
                frozen.content_sha256.as_ref().map(|_| {
                    frozen
                        .content_digest_scheme
                        .unwrap_or(ContentDigestScheme::FullSha256V1)
                })
            }
            ContentCapture::None => None,
        };
        if let Some(scheme) = scheme {
            identity.content_sha256 = Some(
                stable_file_content_digest(&path, &metadata, scheme).with_context(|| {
                    format!("capture cleanup content identity for {}", path.display())
                })?,
            );
            if matches!(content_capture, ContentCapture::New) {
                identity.content_digest_scheme = Some(scheme);
            }
        }
        file_identities.push(identity);
    }
    let mut directory_identities = Vec::with_capacity(directories.len());
    for relative in &directories {
        let path = source.join(relative);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("capture cleanup identity for {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            bail!(
                "archive source directory changed while its cleanup identity was captured: {}",
                path.display()
            );
        }
        directory_identities.push(source_path_identity(relative, &metadata));
    }
    let manifest = SourceCleanupManifest {
        root_identity,
        layout: summary,
        file_identities,
        directory_identities,
        local_same_filesystem: None,
    };
    validate_source_cleanup_manifest(&manifest)?;
    Ok(manifest)
}

fn capture_local_cleanup_manifest(
    source: &Path,
    target_root: &Path,
) -> Result<SourceCleanupManifest> {
    let mut manifest = capture_source_cleanup_manifest(source)?;
    manifest.local_same_filesystem = Some(same_filesystem(source, target_root)?);
    Ok(manifest)
}

fn capture_local_cleanup_manifest_metadata(
    source: &Path,
    target_root: &Path,
) -> Result<SourceCleanupManifest> {
    let mut manifest = capture_source_cleanup_manifest_metadata(source)?;
    manifest.local_same_filesystem = Some(same_filesystem(source, target_root)?);
    Ok(manifest)
}

fn validate_source_cleanup_manifest(manifest: &SourceCleanupManifest) -> Result<()> {
    validate_layout_summary_integrity(&manifest.layout)?;
    validate_identity_pair(
        manifest.root_identity.device,
        manifest.root_identity.inode,
        "source root",
    )?;
    validate_unix_identity(
        manifest.root_identity.mtime_sec,
        manifest.root_identity.mtime_nsec,
        manifest.root_identity.ctime_sec,
        manifest.root_identity.ctime_nsec,
        manifest.root_identity.unix_mode,
        "source root",
    )?;
    if manifest.root_identity.canonical_path.as_os_str().is_empty()
        || !manifest.root_identity.canonical_path.is_absolute()
    {
        bail!("source cleanup root identity must contain an absolute canonical path");
    }
    if manifest.file_identities.len() != manifest.layout.files.len()
        || manifest.directory_identities.len() != manifest.layout.directories.len()
    {
        bail!("source cleanup identities do not cover the complete layout");
    }
    for (identity, layout) in manifest.file_identities.iter().zip(&manifest.layout.files) {
        if identity.relative_path_hex != layout.relative_path_hex {
            bail!("source cleanup file identities do not match the layout paths");
        }
        validate_identity_pair(identity.device, identity.inode, "source file")?;
        validate_unix_identity(
            identity.mtime_sec,
            identity.mtime_nsec,
            identity.ctime_sec,
            identity.ctime_nsec,
            identity.unix_mode,
            "source file",
        )?;
        validate_optional_content_sha256(identity.content_sha256.as_deref(), "source file")?;
        if identity.content_sha256.is_none() && identity.content_digest_scheme.is_some() {
            bail!("source file cleanup identity has a digest scheme without a digest");
        }
    }
    for (identity, relative_path_hex) in manifest
        .directory_identities
        .iter()
        .zip(&manifest.layout.directories)
    {
        if &identity.relative_path_hex != relative_path_hex {
            bail!("source cleanup directory identities do not match the layout paths");
        }
        validate_identity_pair(identity.device, identity.inode, "source directory")?;
        validate_unix_identity(
            identity.mtime_sec,
            identity.mtime_nsec,
            identity.ctime_sec,
            identity.ctime_nsec,
            identity.unix_mode,
            "source directory",
        )?;
        if identity.content_sha256.is_some() || identity.content_digest_scheme.is_some() {
            bail!("source directory cleanup identity cannot contain a content digest");
        }
    }
    if manifest.root_identity.source_is_file
        && (manifest.layout.file_count != 1 || !manifest.layout.directories.is_empty())
    {
        bail!("single-file cleanup identity has an invalid tree layout");
    }
    Ok(())
}

fn validate_identity_pair(device: Option<u64>, inode: Option<u64>, label: &str) -> Result<()> {
    if device.is_some() != inode.is_some() {
        bail!("{label} cleanup identity has an incomplete device/inode pair");
    }
    Ok(())
}

fn validate_optional_content_sha256(value: Option<&str>, label: &str) -> Result<()> {
    if value.is_some_and(|value| {
        value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        bail!("{label} cleanup identity has an invalid SHA-256 content digest");
    }
    Ok(())
}

fn validate_unix_identity(
    mtime_sec: Option<i64>,
    mtime_nsec: Option<i64>,
    ctime_sec: Option<i64>,
    ctime_nsec: Option<i64>,
    unix_mode: Option<u32>,
    label: &str,
) -> Result<()> {
    let present = [
        mtime_sec.is_some(),
        mtime_nsec.is_some(),
        ctime_sec.is_some(),
        ctime_nsec.is_some(),
        unix_mode.is_some(),
    ];
    if present.iter().any(|value| *value) && !present.iter().all(|value| *value) {
        bail!("{label} cleanup identity has incomplete Unix timestamps/mode");
    }
    for nanos in [mtime_nsec, ctime_nsec].into_iter().flatten() {
        if !(0..1_000_000_000).contains(&nanos) {
            bail!("{label} cleanup identity has an invalid nanosecond timestamp");
        }
    }
    if unix_mode.is_some_and(|mode| mode > 0o7777) {
        bail!("{label} cleanup identity has an invalid Unix mode");
    }
    Ok(())
}

fn cleanup_manifest_upper_bound(mut manifest: SourceCleanupManifest) -> SourceCleanupManifest {
    manifest.layout = cleanup_manifest_encoding_upper_bound(manifest.layout);
    if manifest.root_identity.device.is_some() {
        manifest.root_identity.device = Some(u64::MAX);
        manifest.root_identity.inode = Some(u64::MAX);
    }
    if manifest.root_identity.mtime_sec.is_some() {
        manifest.root_identity.mtime_sec = Some(i64::MIN);
        manifest.root_identity.mtime_nsec = Some(999_999_999);
        manifest.root_identity.ctime_sec = Some(i64::MIN);
        manifest.root_identity.ctime_nsec = Some(999_999_999);
        manifest.root_identity.unix_mode = Some(0o7777);
    }
    for identity in manifest
        .file_identities
        .iter_mut()
        .chain(manifest.directory_identities.iter_mut())
    {
        if identity.device.is_some() {
            identity.device = Some(u64::MAX);
            identity.inode = Some(u64::MAX);
        }
        if identity.mtime_sec.is_some() {
            identity.mtime_sec = Some(i64::MIN);
            identity.mtime_nsec = Some(999_999_999);
            identity.ctime_sec = Some(i64::MIN);
            identity.ctime_nsec = Some(999_999_999);
            identity.unix_mode = Some(0o7777);
        }
    }
    manifest
}

fn source_cleanup_digest(manifest: &SourceCleanupManifest) -> Result<String> {
    validate_source_cleanup_manifest(manifest)?;
    let encoded = serde_json::to_vec(manifest).context("serialize source cleanup identity")?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

fn rclone_manifest_from_cleanup(cleanup: &SourceCleanupManifest) -> Result<RcloneManifestSnapshot> {
    validate_source_cleanup_manifest(cleanup)?;
    Ok(RcloneManifestSnapshot {
        digest_sha256: cleanup.layout.digest_sha256.clone(),
        file_count: cleanup.layout.file_count,
        total_bytes: cleanup.layout.total_bytes,
    })
}

fn rclone_manifest_from_layout(layout: &LocalLayoutSummary) -> Result<RcloneManifestSnapshot> {
    validate_layout_summary_integrity(layout)?;
    if layout.file_count == 0 {
        bail!("rclone workspace manifest may not be empty");
    }
    Ok(RcloneManifestSnapshot {
        digest_sha256: layout.digest_sha256.clone(),
        file_count: layout.file_count,
        total_bytes: layout.total_bytes,
    })
}

fn cleanup_rclone_workspace(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
) -> Result<()> {
    let (workspace_root, workspace_job, payload) = validated_workspace_job_paths(job, snapshot)?;
    if path_entry_exists(&payload)? {
        validate_archive_directory_root(&payload, "committed rclone workspace payload")?;
        remove_path(&payload)?;
        sync_parent(&payload)?;
    }
    if !path_entry_exists(&workspace_job)? {
        return Ok(());
    }
    validate_direct_child(
        &workspace_root,
        &workspace_job,
        "rclone workspace job cleanup",
    )?;
    let cleanup = snapshot
        .source_cleanup_manifest
        .as_ref()
        .context("rclone workspace cleanup has no source identity")?;
    remove_matching_cow_marker(job, snapshot, cleanup, &workspace_job)?;
    if fs::read_dir(&workspace_job)?.next().is_some() {
        bail!("rclone workspace job contains an unexpected entry; refusing cleanup");
    }
    fs::remove_dir(&workspace_job)?;
    sync_parent(&workspace_job)
}

fn verify_source_root_stable_location(source: &Path, expected: &SourceRootIdentity) -> Result<()> {
    let current = current_source_root_identity(source)?;
    if !source_root_identity_matches(&current, expected, false) {
        bail!(
            "archive source root identity changed during cleanup; source preserved: {}",
            source.display()
        );
    }
    Ok(())
}

fn expected_path_identity<'a>(
    identities: &'a [SourcePathIdentity],
    relative: &Path,
) -> Option<&'a SourcePathIdentity> {
    let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
    identities
        .binary_search_by(|entry| entry.relative_path_hex.as_str().cmp(&key))
        .ok()
        .and_then(|index| identities.get(index))
}

fn metadata_matches_identity(metadata: &fs::Metadata, expected: &SourcePathIdentity) -> bool {
    let (device, inode) = metadata_device_inode(metadata);
    let (mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, unix_mode) =
        metadata_unix_identity(metadata);
    device == expected.device
        && inode == expected.inode
        && optional_unix_identity_matches(
            mtime_sec,
            mtime_nsec,
            ctime_sec,
            ctime_nsec,
            unix_mode,
            expected.mtime_sec,
            expected.mtime_nsec,
            expected.ctime_sec,
            expected.ctime_nsec,
            expected.unix_mode,
            true,
        )
}

fn file_matches_identity(
    path: &Path,
    metadata: &fs::Metadata,
    expected: &SourcePathIdentity,
) -> Result<bool> {
    if !metadata_matches_identity(metadata, expected) {
        return Ok(false);
    }
    file_content_matches_identity(path, metadata, expected)
}

fn metadata_matches_stable_location(
    metadata: &fs::Metadata,
    expected: &SourcePathIdentity,
) -> bool {
    let (device, inode) = metadata_device_inode(metadata);
    device == expected.device && inode == expected.inode
}

fn source_root_identity_matches(
    current: &SourceRootIdentity,
    expected: &SourceRootIdentity,
    compare_mutable_metadata: bool,
) -> bool {
    current.canonical_path == expected.canonical_path
        && current.source_is_file == expected.source_is_file
        && current.device == expected.device
        && current.inode == expected.inode
        && optional_unix_identity_matches(
            current.mtime_sec,
            current.mtime_nsec,
            current.ctime_sec,
            current.ctime_nsec,
            current.unix_mode,
            expected.mtime_sec,
            expected.mtime_nsec,
            expected.ctime_sec,
            expected.ctime_nsec,
            expected.unix_mode,
            compare_mutable_metadata,
        )
}

#[allow(clippy::too_many_arguments)]
fn optional_unix_identity_matches(
    current_mtime_sec: Option<i64>,
    current_mtime_nsec: Option<i64>,
    current_ctime_sec: Option<i64>,
    current_ctime_nsec: Option<i64>,
    current_mode: Option<u32>,
    expected_mtime_sec: Option<i64>,
    expected_mtime_nsec: Option<i64>,
    expected_ctime_sec: Option<i64>,
    expected_ctime_nsec: Option<i64>,
    expected_mode: Option<u32>,
    compare_mutable_metadata: bool,
) -> bool {
    if !compare_mutable_metadata || expected_mtime_sec.is_none() {
        return true;
    }
    current_mtime_sec == expected_mtime_sec
        && current_mtime_nsec == expected_mtime_nsec
        && current_ctime_sec == expected_ctime_sec
        && current_ctime_nsec == expected_ctime_nsec
        && current_mode == expected_mode
}

fn source_path_identity_matches(
    current: &SourcePathIdentity,
    expected: &SourcePathIdentity,
) -> bool {
    current.relative_path_hex == expected.relative_path_hex
        && optional_content_identity_matches(&current.content_sha256, &expected.content_sha256)
        && current.content_digest_scheme == expected.content_digest_scheme
        && current.device == expected.device
        && current.inode == expected.inode
        && optional_unix_identity_matches(
            current.mtime_sec,
            current.mtime_nsec,
            current.ctime_sec,
            current.ctime_nsec,
            current.unix_mode,
            expected.mtime_sec,
            expected.mtime_nsec,
            expected.ctime_sec,
            expected.ctime_nsec,
            expected.unix_mode,
            true,
        )
}

fn source_cleanup_manifest_metadata_matches(
    current: &SourceCleanupManifest,
    expected: &SourceCleanupManifest,
) -> bool {
    current.layout == expected.layout
        && current.local_same_filesystem == expected.local_same_filesystem
        && source_root_identity_matches(&current.root_identity, &expected.root_identity, true)
        && current.file_identities.len() == expected.file_identities.len()
        && current
            .file_identities
            .iter()
            .zip(&expected.file_identities)
            .all(|(current, expected)| {
                current.relative_path_hex == expected.relative_path_hex
                    && current.device == expected.device
                    && current.inode == expected.inode
                    && optional_unix_identity_matches(
                        current.mtime_sec,
                        current.mtime_nsec,
                        current.ctime_sec,
                        current.ctime_nsec,
                        current.unix_mode,
                        expected.mtime_sec,
                        expected.mtime_nsec,
                        expected.ctime_sec,
                        expected.ctime_nsec,
                        expected.unix_mode,
                        true,
                    )
            })
        && current.directory_identities.len() == expected.directory_identities.len()
        && current
            .directory_identities
            .iter()
            .zip(&expected.directory_identities)
            .all(|(current, expected)| source_path_identity_matches(current, expected))
}

fn source_cleanup_manifest_hardlink_build_matches(
    current: &SourceCleanupManifest,
    expected: &SourceCleanupManifest,
) -> bool {
    current.layout == expected.layout
        && current.local_same_filesystem == expected.local_same_filesystem
        && source_root_identity_hardlink_build_matches(
            &current.root_identity,
            &expected.root_identity,
        )
        && current.file_identities.len() == expected.file_identities.len()
        && current
            .file_identities
            .iter()
            .zip(&expected.file_identities)
            .all(|(current, expected)| {
                current.relative_path_hex == expected.relative_path_hex
                    && current.device == expected.device
                    && current.inode == expected.inode
                    && unix_identity_hardlink_build_matches(current, expected)
            })
        && current.directory_identities == expected.directory_identities
}

fn source_root_identity_hardlink_build_matches(
    current: &SourceRootIdentity,
    expected: &SourceRootIdentity,
) -> bool {
    current.canonical_path == expected.canonical_path
        && current.source_is_file == expected.source_is_file
        && current.device == expected.device
        && current.inode == expected.inode
        && current.mtime_sec == expected.mtime_sec
        && current.mtime_nsec == expected.mtime_nsec
        && current.unix_mode == expected.unix_mode
}

fn unix_identity_hardlink_build_matches(
    current: &SourcePathIdentity,
    expected: &SourcePathIdentity,
) -> bool {
    current.mtime_sec == expected.mtime_sec
        && current.mtime_nsec == expected.mtime_nsec
        && current.unix_mode == expected.unix_mode
}

fn attach_original_content_identities(
    mut current: SourceCleanupManifest,
    original: &SourceCleanupManifest,
) -> Result<SourceCleanupManifest> {
    if current.layout != original.layout
        || current.file_identities.len() != original.file_identities.len()
    {
        bail!("post-link source layout differs from the original content baseline");
    }
    current.local_same_filesystem = original.local_same_filesystem;
    for (current, original) in current
        .file_identities
        .iter_mut()
        .zip(&original.file_identities)
    {
        if current.relative_path_hex != original.relative_path_hex {
            bail!("post-link source file paths differ from the original content baseline");
        }
        current.content_sha256 = original.content_sha256.clone();
        current.content_digest_scheme = original.content_digest_scheme;
    }
    validate_source_cleanup_manifest(&current)?;
    Ok(current)
}

fn source_manifest_content_matches(
    current: &SourceCleanupManifest,
    expected: &SourceCleanupManifest,
) -> bool {
    current.layout == expected.layout
        && current.file_identities.len() == expected.file_identities.len()
        && current
            .file_identities
            .iter()
            .zip(&expected.file_identities)
            .all(|(current, expected)| {
                current.relative_path_hex == expected.relative_path_hex
                    && current.content_digest_scheme == expected.content_digest_scheme
                    && optional_content_identity_matches(
                        &current.content_sha256,
                        &expected.content_sha256,
                    )
            })
}

fn verify_renamed_local_payload_identity(
    paths: &LocalJobPaths,
    container: &Path,
    expected: &SourceCleanupManifest,
) -> Result<()> {
    if expected.local_same_filesystem != Some(true) {
        return Ok(());
    }
    let mut current = if expected.root_identity.source_is_file {
        let file_name = paths
            .source
            .file_name()
            .context("single-file archive source has no filename")?;
        capture_source_cleanup_manifest_like(&container.join(file_name), false, expected)?
    } else {
        capture_source_cleanup_manifest_like(container, true, expected)?
    };
    // A same-filesystem rename preserves device/inode identities but intentionally changes the
    // canonical path and may update ctime on the renamed root. Compare against the logical source
    // identity after normalizing only metadata that the rename itself is allowed to change.
    current.root_identity.canonical_path = expected.root_identity.canonical_path.clone();
    current.local_same_filesystem = expected.local_same_filesystem;
    if !renamed_source_manifest_matches(&current, expected) {
        bail!("renamed local payload identity no longer matches the optimized source");
    }
    Ok(())
}

fn renamed_source_manifest_matches(
    current: &SourceCleanupManifest,
    expected: &SourceCleanupManifest,
) -> bool {
    let root_metadata_matches = current.root_identity.canonical_path
        == expected.root_identity.canonical_path
        && current.root_identity.source_is_file == expected.root_identity.source_is_file
        && current.root_identity.device == expected.root_identity.device
        && current.root_identity.inode == expected.root_identity.inode
        && sanitized_mode_matches(
            current.root_identity.unix_mode,
            expected.root_identity.unix_mode,
            expected.root_identity.source_is_file,
        )
        && (!expected.root_identity.source_is_file
            || expected.root_identity.mtime_sec.is_none()
            || (current.root_identity.mtime_sec == expected.root_identity.mtime_sec
                && current.root_identity.mtime_nsec == expected.root_identity.mtime_nsec));
    current.layout == expected.layout
        && current.local_same_filesystem == expected.local_same_filesystem
        && root_metadata_matches
        && current.file_identities.len() == expected.file_identities.len()
        && current
            .file_identities
            .iter()
            .zip(&expected.file_identities)
            .all(|(current, expected)| renamed_path_identity_matches(current, expected, false))
        && current.directory_identities.len() == expected.directory_identities.len()
        && current
            .directory_identities
            .iter()
            .zip(&expected.directory_identities)
            .all(|(current, expected)| renamed_path_identity_matches(current, expected, true))
}

fn renamed_path_identity_matches(
    current: &SourcePathIdentity,
    expected: &SourcePathIdentity,
    directory: bool,
) -> bool {
    current.relative_path_hex == expected.relative_path_hex
        && optional_content_identity_matches(&current.content_sha256, &expected.content_sha256)
        && current.content_digest_scheme == expected.content_digest_scheme
        && current.device == expected.device
        && current.inode == expected.inode
        && sanitized_mode_matches(current.unix_mode, expected.unix_mode, directory)
        && (expected.mtime_sec.is_none()
            || (current.mtime_sec == expected.mtime_sec
                && current.mtime_nsec == expected.mtime_nsec))
}

fn optional_content_identity_matches(current: &Option<String>, expected: &Option<String>) -> bool {
    expected
        .as_ref()
        .is_none_or(|expected| current.as_ref() == Some(expected))
}

fn sanitized_mode_matches(current: Option<u32>, expected: Option<u32>, directory: bool) -> bool {
    match expected {
        Some(expected) => {
            current == Some(expected & 0o7777)
                || current == Some(sanitized_publish_mode(expected, directory))
        }
        None => true,
    }
}

fn sanitized_publish_mode(mode: u32, directory: bool) -> u32 {
    let required_owner_access = if directory { 0o500 } else { 0o400 };
    (mode & 0o777) | required_owner_access
}

fn validate_archive_tree_root(path: &Path, label: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect {label} {}", path.display()))?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!("{label} must be a real regular file or directory, not a symlink/special file");
    }
    Ok(())
}

fn validate_archive_directory_root(path: &Path, label: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect {label} {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("{label} must be a real directory, not a symlink/special file");
    }
    Ok(())
}

fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspect path {}", path.display())),
    }
}

fn ensure_source_marker_name_is_free(source: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.is_file()
        && source
            .file_name()
            .is_some_and(|name| name == LOCAL_MARKER_NAME)
    {
        bail!("single-file archive source uses reserved marker name {LOCAL_MARKER_NAME:?}");
    }
    if metadata.is_dir() && path_entry_exists(&source.join(LOCAL_MARKER_NAME))? {
        bail!("local archive source contains reserved root entry {LOCAL_MARKER_NAME:?}");
    }
    Ok(())
}

fn expected_local_marker(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    payload: LocalLayoutSummary,
) -> Result<LocalArchiveMarker> {
    let cleanup = source_cleanup_manifest_from_job(job)?;
    local_marker_for_cleanup(job, paths, payload, &cleanup)
}

fn local_marker_for_cleanup(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    payload: LocalLayoutSummary,
    cleanup: &SourceCleanupManifest,
) -> Result<LocalArchiveMarker> {
    validate_source_cleanup_manifest(cleanup)?;
    if job.layout_version < 2 && payload != cleanup.layout {
        bail!("local archive payload no longer matches its optimized source identity");
    }
    let destination_relative = paths
        .destination
        .strip_prefix(&paths.root)
        .context("local archive destination escaped immutable root")?
        .to_path_buf();
    if destination_relative.components().count() != 1
        || !matches!(
            destination_relative.components().next(),
            Some(Component::Normal(_))
        )
    {
        bail!("local archive destination must have exactly one safe path component");
    }
    let workspace_transfer_protocol =
        serde_json::from_str::<ArchiveTargetSnapshot>(&job.target_snapshot_json)?
            .workspace_transfer_protocol;
    Ok(LocalArchiveMarker {
        version: if workspace_transfer_protocol == WorkspaceTransferProtocol::HardlinkCowV1 {
            LOCAL_MARKER_VERSION_V3
        } else {
            LOCAL_MARKER_VERSION_V2
        },
        workspace_transfer_protocol,
        job_id: job.id.clone(),
        torrent_hash: job.hash.clone(),
        library_id: job.library_id.clone(),
        catalog_revision: job.catalog_revision,
        destination_relative,
        manifest_sha256: format!("{:x}", Sha256::digest(job.manifest_json.as_bytes())),
        source_cleanup_sha256: source_cleanup_digest(cleanup)?,
        payload,
    })
}

fn ensure_local_marker_binding(
    marker: &LocalArchiveMarker,
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
) -> Result<()> {
    validate_layout_summary_integrity(&marker.payload)?;
    let expected = expected_local_marker(job, paths, marker.payload.clone())?;
    if marker != &expected {
        bail!("local archive marker belongs to a different job, manifest, or destination");
    }
    Ok(())
}

fn validate_layout_summary_integrity(summary: &LocalLayoutSummary) -> Result<()> {
    if summary.file_count != u64::try_from(summary.files.len()).unwrap_or(u64::MAX) {
        bail!("local archive marker file count does not match its cleanup manifest");
    }
    let mut digest = Sha256::new();
    let mut total_bytes = 0_u64;
    let mut previous: Option<&str> = None;
    for entry in &summary.files {
        if previous.is_some_and(|value| value >= entry.relative_path_hex.as_str()) {
            bail!("local archive cleanup manifest paths are not unique and sorted");
        }
        previous = Some(&entry.relative_path_hex);
        let bytes = hex_decode(&entry.relative_path_hex)?;
        if bytes.is_empty() {
            bail!("local archive cleanup manifest contains an empty relative path");
        }
        digest.update(b"F");
        digest.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
        digest.update(&bytes);
        digest.update(entry.size.to_le_bytes());
        total_bytes = total_bytes
            .checked_add(entry.size)
            .context("local archive cleanup manifest size overflow")?;
    }
    previous = None;
    for directory in &summary.directories {
        if previous.is_some_and(|value| value >= directory.as_str()) {
            bail!("local archive cleanup manifest directories are not unique and sorted");
        }
        previous = Some(directory);
        let bytes = hex_decode(directory)?;
        if bytes.is_empty() {
            bail!("local archive cleanup manifest contains an empty directory path");
        }
        digest.update(b"D");
        digest.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
        digest.update(&bytes);
    }
    if total_bytes != summary.total_bytes
        || format!("{:x}", digest.finalize()) != summary.digest_sha256
    {
        bail!("local archive marker summary does not match its cleanup manifest");
    }
    Ok(())
}

fn hex_decode(encoded: &str) -> Result<Vec<u8>> {
    if !encoded.len().is_multiple_of(2) {
        bail!("local archive cleanup path has invalid hex encoding");
    }
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        bytes.push((high << 4) | low);
    }
    Ok(bytes)
}

fn hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => bail!("local archive cleanup path has non-canonical hex encoding"),
    }
}

fn remove_authorized_local_source(
    cfg: &Config,
    paths: &LocalJobPaths,
    expected: &SourceCleanupManifest,
) -> Result<()> {
    if !path_entry_exists(&paths.source)? {
        return Ok(());
    }
    validate_local_source(cfg, &paths.source)?;
    validate_source_cleanup_manifest(expected)?;
    // A prior cleaning attempt may already have removed an authorized child and changed directory
    // timestamps. Root/directory location remains frozen; remaining files retain full timestamps.
    verify_source_root_stable_location(&paths.source, &expected.root_identity)?;
    let (current_layout, current_directories) =
        tree_layout_and_directories_filtered(&paths.source, false)?;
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
                "cleaning source contains a new or changed file {}; refusing to delete it",
                relative.display()
            );
        }
        let path = if expected.root_identity.source_is_file {
            paths.source.clone()
        } else {
            paths.source.join(relative)
        };
        let metadata = fs::symlink_metadata(&path)?;
        let identity = expected_path_identity(&expected.file_identities, relative)
            .context("local cleanup file identity is missing")?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || !metadata_matches_identity(&metadata, identity)
        {
            bail!(
                "cleaning source file identity changed {}; refusing deletion",
                relative.display()
            );
        }
    }
    for relative in &current_directories {
        let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
        if expected.layout.directories.binary_search(&key).is_err() {
            bail!(
                "cleaning source contains a new directory {}; refusing to remove it",
                relative.display()
            );
        }
        let path = paths.source.join(relative);
        let metadata = fs::symlink_metadata(&path)?;
        let identity = expected_path_identity(&expected.directory_identities, relative)
            .context("local cleanup directory identity is missing")?;
        if metadata.file_type().is_symlink()
            || !metadata.is_dir()
            || !metadata_matches_stable_location(&metadata, identity)
        {
            bail!(
                "cleaning source directory identity changed {}; refusing deletion",
                relative.display()
            );
        }
    }

    let source_metadata = fs::symlink_metadata(&paths.source)?;
    if source_metadata.is_file() {
        let relative = PathBuf::from(
            paths
                .source
                .file_name()
                .context("archive file has no name")?,
        );
        let identity = expected_path_identity(&expected.file_identities, &relative)
            .context("single-file local cleanup identity is missing")?;
        if !file_matches_identity(&paths.source, &source_metadata, identity)? {
            bail!("single-file local cleanup source identity changed; refusing deletion");
        }
        fs::remove_file(&paths.source)?;
        sync_parent(&paths.source)?;
        return Ok(());
    }

    for (relative, expected_size) in current_layout {
        let path = paths.source.join(&relative);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("recheck cleanup file {}", path.display()))?;
        let identity = expected_path_identity(&expected.file_identities, &relative)
            .context("local cleanup file identity is missing during final recheck")?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() != expected_size
            || !file_matches_identity(&path, &metadata, identity)?
        {
            bail!(
                "cleanup file identity changed after content verification; refusing to remove {}",
                path.display()
            );
        }
        fs::remove_file(&path)?;
    }
    let (remaining_files, mut remaining_directories) =
        tree_layout_and_directories_filtered(&paths.source, false)?;
    if !remaining_files.is_empty() {
        bail!("local archive source gained a file during cleanup");
    }
    for relative in &remaining_directories {
        let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
        if expected.layout.directories.binary_search(&key).is_err() {
            bail!(
                "local archive source gained a directory during cleanup: {}",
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
        let directory = paths.source.join(&relative);
        validate_archive_directory_root(&directory, "authorized cleanup directory")?;
        let metadata = fs::symlink_metadata(&directory)?;
        if !expected_path_identity(&expected.directory_identities, &relative)
            .is_some_and(|identity| metadata_matches_stable_location(&metadata, identity))
        {
            bail!(
                "cleanup directory identity changed; refusing to remove {}",
                directory.display()
            );
        }
        File::open(&directory)?.sync_all()?;
        fs::remove_dir(&directory).with_context(|| {
            format!(
                "remove authorized empty cleanup directory {}",
                directory.display()
            )
        })?;
    }
    verify_source_root_stable_location(&paths.source, &expected.root_identity)?;
    File::open(&paths.source)?.sync_all()?;
    fs::remove_dir(&paths.source)?;
    sync_parent(&paths.source)
}

fn acquire_local_claim(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    marker: &LocalArchiveMarker,
) -> Result<()> {
    match read_optional_local_marker(&paths.claim)? {
        Some(existing) => {
            ensure_local_marker_binding(&existing, job, paths)?;
            if existing != *marker {
                bail!("existing local claim has a different source layout");
            }
            Ok(())
        }
        None => write_marker_create_new(&paths.claim, marker),
    }
}

fn remove_matching_claim(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    expected: &LocalArchiveMarker,
) -> Result<()> {
    let Some(actual) = read_optional_local_marker(&paths.claim)? else {
        return Ok(());
    };
    ensure_local_marker_binding(&actual, job, paths)?;
    if actual != *expected {
        bail!("refusing to remove a local claim with a different payload manifest");
    }
    fs::remove_file(&paths.claim)?;
    sync_parent(&paths.claim)
}

fn write_marker_create_new(path: &Path, marker: &LocalArchiveMarker) -> Result<()> {
    let encoded = encode_local_marker(marker)?;
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("create local archive marker {}", path.display()))?;
    file.write_all(&encoded)?;
    file.sync_all()?;
    sync_parent(path)
}

fn encode_local_marker(marker: &LocalArchiveMarker) -> Result<Vec<u8>> {
    let mut encoded = serde_json::to_vec(marker).context("serialize local archive marker")?;
    encoded.push(b'\n');
    if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > MAX_LOCAL_MARKER_BYTES {
        bail!("local archive marker exceeds the 16 MiB safety limit");
    }
    Ok(encoded)
}

fn read_optional_local_marker(path: &Path) -> Result<Option<LocalArchiveMarker>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect local marker {}", path.display()))
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!(
            "local archive marker is a symlink or special file: {}",
            path.display()
        );
    }
    if metadata.len() > MAX_LOCAL_MARKER_BYTES {
        bail!("local archive marker exceeds the safety limit");
    }
    let bytes =
        fs::read(path).with_context(|| format!("read local archive marker {}", path.display()))?;
    let marker = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse local archive marker {}", path.display()))?;
    Ok(Some(marker))
}

fn read_required_local_marker(path: &Path) -> Result<LocalArchiveMarker> {
    read_optional_local_marker(path)?.with_context(|| {
        format!(
            "required local archive marker is missing: {}",
            path.display()
        )
    })
}

fn local_layout_summary(path: &Path, ignore_root_marker: bool) -> Result<LocalLayoutSummary> {
    let (layout, directory_layout) =
        tree_layout_and_directories_filtered(path, ignore_root_marker)?;
    local_layout_summary_from_parts(&layout, &directory_layout)
}

fn local_layout_summary_from_parts(
    layout: &[(PathBuf, u64)],
    directory_layout: &[PathBuf],
) -> Result<LocalLayoutSummary> {
    let mut digest = Sha256::new();
    let mut total_bytes = 0_u64;
    let mut files = Vec::with_capacity(layout.len());
    for (relative, size) in layout {
        let bytes = os_str_bytes(relative.as_os_str());
        digest.update(b"F");
        digest.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
        digest.update(bytes.as_ref());
        digest.update(size.to_le_bytes());
        total_bytes = total_bytes
            .checked_add(*size)
            .context("local archive layout size overflow")?;
        files.push(LocalLayoutEntry {
            relative_path_hex: hex_encode(bytes.as_ref()),
            size: *size,
        });
    }
    let mut directories = Vec::with_capacity(directory_layout.len());
    for relative in directory_layout {
        let bytes = os_str_bytes(relative.as_os_str());
        digest.update(b"D");
        digest.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
        digest.update(bytes.as_ref());
        directories.push(hex_encode(bytes.as_ref()));
    }
    Ok(LocalLayoutSummary {
        digest_sha256: format!("{:x}", digest.finalize()),
        file_count: u64::try_from(layout.len()).context("too many local archive files")?,
        total_bytes,
        files,
        directories,
    })
}

fn cleanup_manifest_encoding_upper_bound(mut layout: LocalLayoutSummary) -> LocalLayoutSummary {
    layout.digest_sha256 = "f".repeat(64);
    layout.total_bytes = u64::MAX;
    for file in &mut layout.files {
        file.size = u64::MAX;
    }
    layout
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

#[cfg(unix)]
fn os_str_bytes(value: &std::ffi::OsStr) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    std::borrow::Cow::Borrowed(value.as_bytes())
}

#[cfg(not(unix))]
fn os_str_bytes(value: &std::ffi::OsStr) -> std::borrow::Cow<'_, [u8]> {
    std::borrow::Cow::Owned(value.to_string_lossy().as_bytes().to_vec())
}
