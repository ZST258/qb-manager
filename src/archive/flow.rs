pub async fn archive_torrent(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    torrent: &Torrent,
    codec_ok: bool,
) -> Result<PathBuf> {
    let target = Library {
        id: "legacy-local".to_string(),
        name: "Legacy local library".to_string(),
        enabled: true,
        archive_enabled: true,
        index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
        backend: LibraryBackend::Local {
            root: cfg.paths.dest_dir.clone(),
            workspace_root: cfg
                .paths
                .dest_dir
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .join(".qb-manager-archive")
                .join("legacy-local"),
        },
    };
    archive_torrent_to_library(
        cfg, state, client, torrent, codec_ok, &target, 0, "", "legacy",
    )
    .await
}
#[allow(clippy::too_many_arguments)]
pub async fn archive_torrent_to_library(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    torrent: &Torrent,
    codec_ok: bool,
    target: &Library,
    catalog_revision: u64,
    catalog_digest: &str,
    route_source: &str,
) -> Result<PathBuf> {
    let job = enqueue_archive_to_library(
        cfg,
        state,
        client,
        torrent,
        codec_ok,
        target,
        catalog_revision,
        catalog_digest,
        route_source,
    )
    .await?;
    let destination = resume_archive_job(
        cfg,
        state,
        client,
        torrent,
        target,
        catalog_revision,
        catalog_digest,
        route_source,
        job,
    )
    .await?;
    info!(hash = %torrent.hash, destination = %destination.display(), "archive transaction completed");
    Ok(destination)
}

/// Capture the immutable qB/filesystem route and durably enqueue one archive transaction. This
/// function performs planning only; detaching, remuxing, copying, rclone, verification, and
/// cleanup belong to the single archive worker.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_archive_to_library(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    torrent: &Torrent,
    codec_ok: bool,
    target: &Library,
    catalog_revision: u64,
    catalog_digest: &str,
    route_source: &str,
) -> Result<ArchiveJobRecord> {
    if cfg.is_observe() {
        bail!("archive enqueue cannot run in observe mode");
    }
    if !cfg.archive.enabled || !cfg.tags_are_managed(&torrent.tags) {
        bail!("torrent is outside the enabled archive scope");
    }
    if !target.enabled || !target.archive_enabled {
        bail!("library {} is not enabled for archives", target.id);
    }
    if let Some(mut existing) = state.archive_job(&torrent.hash)? {
        let legacy_rclone_plan = existing.state == ArchiveJobState::Planned.as_str()
            && existing.library_kind == "rclone_mount"
            && archive_publish_protocol(&existing)? == ArchivePublishProtocol::CopyMarkerV1;
        if existing.state == ArchiveJobState::Planned.as_str()
            && (existing.library_id != target.id
                || existing.catalog_digest != catalog_digest
                || existing.route_source != route_source
                || legacy_rclone_plan)
        {
            replan_attached_job(
                cfg,
                state,
                torrent,
                target,
                catalog_revision,
                catalog_digest,
                route_source,
                &mut existing,
            )?;
            existing = state
                .archive_job(&torrent.hash)?
                .context("archive job disappeared after route replan")?;
        }
        return Ok(existing);
    }

    let source = cfg.validate_download_path(Path::new(&torrent.content_path))?;
    let destination_root = prepare_destination_root(target, catalog_revision)?;
    let folder_name = destination_name(cfg, torrent, &source)?;
    let id = Uuid::new_v4().simple().to_string();
    let staging = archive_workspace_payload(target, &id)?;

    let files = client
        .list_files(&torrent.hash)
        .await
        .context("capture qBittorrent file manifest before detach")?;
    let total_bytes = files
        .iter()
        .filter_map(|file| u64::try_from(file.size).ok())
        .sum();
    let manifest = ArchiveManifest { files, total_bytes };
    ensure_manifest_has_content(cfg, &manifest)?;
    let cleanup = capture_source_cleanup_for_target(target, &source, &destination_root)?;
    let target_snapshot = ArchiveTargetSnapshot {
        library: library_with_canonical_root(target, &destination_root),
        publish_protocol: ArchivePublishProtocol::IncompleteRenameV2,
        workspace_transfer_protocol: select_workspace_transfer_protocol(
            &source,
            target.workspace_root(),
        )?,
        rclone_manifest: None,
        source_cleanup_manifest: Some(cleanup),
        local_root_identity: local_root_identity_for_target(target, &destination_root)?,
        workspace_root_identity: Some(current_local_root_identity(target.workspace_root())?),
    };
    let now = archive_now_unix();
    let mut record = ArchiveJobRecord {
        id,
        hash: torrent.hash.clone(),
        state: "planned".to_string(),
        source: source.to_string_lossy().into_owned(),
        destination: String::new(),
        staging: staging.to_string_lossy().into_owned(),
        manifest_json: serde_json::to_string(&manifest)?,
        codec_ok,
        last_error: None,
        library_id: target.id.clone(),
        library_kind: match target.kind() {
            LibraryKind::Local => "local",
            LibraryKind::RcloneMount => "rclone_mount",
        }
        .to_string(),
        catalog_revision,
        catalog_digest: catalog_digest.to_string(),
        route_source: route_source.to_string(),
        target_snapshot_json: serde_json::to_string(&target_snapshot)?,
        attempts: 0,
        next_attempt: 0,
        layout_version: 2,
        display_name: torrent.name.clone(),
        created_at: now,
        updated_at: now,
    };
    let (_, create_outcome) = select_and_reserve_library_destination(
        cfg,
        target,
        catalog_revision,
        &destination_root,
        &folder_name,
        |destination| {
            record.destination = destination.to_string_lossy().into_owned();
            let reservation_key =
                archive_destination_reservation_key(&target_snapshot.library, destination)?;
            match state.create_archive_job_with_reservation(&record, &reservation_key)? {
                ArchiveJobCreateOutcome::Created => Ok(DestinationReservationAttempt::Accepted(
                    ArchiveJobCreateOutcome::Created,
                )),
                ArchiveJobCreateOutcome::ExistingHash => Ok(
                    DestinationReservationAttempt::Accepted(ArchiveJobCreateOutcome::ExistingHash),
                ),
                ArchiveJobCreateOutcome::DestinationReserved => {
                    Ok(DestinationReservationAttempt::Collision)
                }
            }
        },
    )?;
    let persisted = state
        .archive_job(&torrent.hash)?
        .context("archive job disappeared after creation")?;
    if create_outcome == ArchiveJobCreateOutcome::ExistingHash || persisted.id != record.id {
        bail!(
            "another archive transaction already owns torrent {}",
            torrent.hash
        );
    }
    let manifest_detail = format!(
        "captured {} files ({} bytes) for library {}",
        manifest.files.len(),
        manifest.total_bytes,
        persisted.library_id
    );
    report_archive_activity(
        state,
        &persisted,
        "manifest_capture",
        "queued",
        Some(&manifest_detail),
        Some((manifest.total_bytes, manifest.total_bytes, "bytes")),
        None,
    );
    record_archive_event(
        state,
        &persisted,
        "enqueue",
        "info",
        "archive job durably queued",
    );
    record_archive_event(
        state,
        &persisted,
        "manifest_capture",
        "info",
        &manifest_detail,
    );
    Ok(persisted)
}

/// Rebuild explicitly selected cancelled, never-detached jobs as new sampled-fingerprint jobs.
/// The daemon must be offline (enforced by the CLI instance lock) and archive intake must remain
/// disabled until every replacement is durably installed.
pub async fn rebuild_cancelled_planned_fingerprints(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    hashes: &[String],
) -> Result<Vec<ArchiveFingerprintRebuildResult>> {
    if cfg.archive.enabled {
        bail!("planned fingerprint rebuild requires archive.enabled=false");
    }
    if hashes.is_empty() {
        bail!("planned fingerprint rebuild requires at least one exact torrent hash");
    }
    let mut unique = std::collections::HashSet::with_capacity(hashes.len());
    let mut prepared = Vec::with_capacity(hashes.len());
    let mut results = Vec::with_capacity(hashes.len());

    for hash in hashes {
        crate::qb::validate_full_hash(hash)?;
        let normalized = hash.to_ascii_lowercase();
        if !unique.insert(normalized) {
            bail!("planned fingerprint rebuild contains a duplicate torrent hash");
        }
        let old = state
            .archive_job(hash)?
            .with_context(|| format!("cancelled archive job not found: {hash}"))?;
        if ArchiveJobState::parse(&old.state)? != ArchiveJobState::Cancelled
            || old.layout_version != 2
        {
            bail!(
                "archive job {} must be a cancelled layout-v2 task before rebuilding",
                old.hash
            );
        }
        let old_snapshot_json = old.target_snapshot_json.clone();
        let mut snapshot: ArchiveTargetSnapshot = serde_json::from_str(&old_snapshot_json)
            .context("parse cancelled archive target snapshot for fingerprint rebuild")?;
        let old_cleanup = snapshot
            .source_cleanup_manifest
            .as_ref()
            .context("cancelled archive task has no source baseline")?;
        validate_source_cleanup_manifest(old_cleanup)?;
        ensure_cleanup_uses_retired_full_sha256(old_cleanup)?;
        if old_cleanup.root_identity.canonical_path != Path::new(&old.source) {
            bail!("cancelled archive source baseline belongs to a different path");
        }

        validate_cancelled_rebuild_paths(cfg, &old, &snapshot)?;
        let live = client
            .torrent_by_hash(&old.hash)
            .await?
            .with_context(|| format!("torrent {} is not attached in qBittorrent", old.hash))?;
        validate_live_torrent_before_detach(cfg, &live, &old)?;
        let current_metadata = capture_cleanup_metadata_for_job(&old, &snapshot)?;
        if !source_cleanup_manifest_metadata_matches(&current_metadata, old_cleanup) {
            bail!(
                "cancelled archive source metadata changed since its original planned baseline: {}",
                old.source
            );
        }

        let files = client
            .list_files(&old.hash)
            .await
            .context("recapture qBittorrent manifest for sampled fingerprint rebuild")?;
        let total_bytes = files
            .iter()
            .filter_map(|file| u64::try_from(file.size).ok())
            .sum();
        let manifest = ArchiveManifest { files, total_bytes };
        ensure_manifest_has_content(cfg, &manifest)?;

        let source = PathBuf::from(&old.source);
        let destination_root = snapshot.library.root().to_path_buf();
        let cleanup =
            capture_source_cleanup_for_target(&snapshot.library, &source, &destination_root)?;
        if cleanup.layout != old_cleanup.layout {
            bail!("cancelled archive source layout changed before sampled fingerprint rebuild");
        }
        let new_job_id = Uuid::new_v4().simple().to_string();
        let staging = archive_workspace_payload(&snapshot.library, &new_job_id)?;
        snapshot.rclone_manifest = None;
        snapshot.workspace_transfer_protocol =
            select_workspace_transfer_protocol(&source, snapshot.library.workspace_root())?;
        snapshot.source_cleanup_manifest = Some(cleanup.clone());
        snapshot.local_root_identity =
            local_root_identity_for_target(&snapshot.library, &destination_root)?;
        snapshot.workspace_root_identity = Some(current_local_root_identity(
            snapshot.library.workspace_root(),
        )?);
        let now = archive_now_unix();
        let replacement = ArchiveJobRecord {
            id: new_job_id.clone(),
            hash: old.hash.clone(),
            state: ArchiveJobState::Planned.as_str().to_string(),
            source: old.source.clone(),
            destination: old.destination.clone(),
            staging: staging.to_string_lossy().into_owned(),
            manifest_json: serde_json::to_string(&manifest)?,
            codec_ok: old.codec_ok,
            last_error: None,
            library_id: old.library_id.clone(),
            library_kind: old.library_kind.clone(),
            catalog_revision: old.catalog_revision,
            catalog_digest: old.catalog_digest.clone(),
            route_source: old.route_source.clone(),
            target_snapshot_json: encode_archive_target_snapshot(&snapshot)?,
            attempts: 0,
            next_attempt: 0,
            layout_version: 2,
            display_name: live.name.clone(),
            created_at: now,
            updated_at: now,
        };
        let reservation_key =
            archive_destination_reservation_key(&snapshot.library, Path::new(&old.destination))?;
        let planned_fingerprint_bytes = cleanup
            .layout
            .files
            .iter()
            .map(|entry| entry.size.min(SAMPLED_SHA256_FULL_FILE_MAX_BYTES))
            .sum();
        prepared.push(CancelledArchiveJobReplacement {
            expected_job_id: old.id.clone(),
            expected_target_snapshot_json: old_snapshot_json,
            replacement,
            reservation_key,
            audit_event_id: Uuid::new_v4().simple().to_string(),
            audit_message: format!(
                "cancelled pre-detach job {} replaced by {} with sampled_sha256_100x1m_v1",
                old.id, new_job_id
            ),
        });
        results.push(ArchiveFingerprintRebuildResult {
            hash: old.hash,
            old_job_id: old.id,
            new_job_id,
            fingerprint_scheme: "sampled_sha256_100x1m_v1".to_string(),
            planned_fingerprint_bytes,
        });
    }

    // Close the capture-to-CAS window with another metadata/path/qB pass. The later detach gate
    // repeats these checks again before any qBittorrent or filesystem mutation.
    for item in &prepared {
        let job = &item.replacement;
        let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
        validate_cancelled_rebuild_paths(cfg, job, &snapshot)?;
        let expected = snapshot
            .source_cleanup_manifest
            .as_ref()
            .context("replacement archive task lost its sampled source baseline")?;
        let current = capture_cleanup_metadata_for_job(job, &snapshot)?;
        if !source_cleanup_manifest_metadata_matches(&current, expected) {
            bail!(
                "archive source changed after sampled fingerprint capture: {}",
                job.source
            );
        }
        let live = client.torrent_by_hash(&job.hash).await?.with_context(|| {
            format!("torrent {} disappeared after fingerprint capture", job.hash)
        })?;
        validate_live_torrent_before_detach(cfg, &live, job)?;
    }
    state.replace_cancelled_archive_jobs(&prepared)?;
    Ok(results)
}

fn ensure_cleanup_uses_retired_full_sha256(cleanup: &SourceCleanupManifest) -> Result<()> {
    let mut legacy_digests = 0usize;
    for identity in &cleanup.file_identities {
        if identity.content_sha256.is_none() {
            bail!("cancelled archive source identity has no content digest");
        }
        match identity.content_digest_scheme {
            None | Some(ContentDigestScheme::FullSha256V1) => legacy_digests += 1,
            Some(ContentDigestScheme::SampledSha256100x1mV1) => {
                bail!("cancelled archive job already uses sampled_sha256_100x1m_v1")
            }
        }
    }
    if legacy_digests == 0 {
        bail!("cancelled archive job has no retired full_sha256_v1 identities");
    }
    Ok(())
}

fn capture_cleanup_metadata_for_job(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
) -> Result<SourceCleanupManifest> {
    let source = Path::new(&job.source);
    match job.library_kind.as_str() {
        "local" => capture_local_cleanup_manifest_metadata(source, snapshot.library.root()),
        "rclone_mount" => capture_source_cleanup_manifest_metadata(source),
        other => bail!("unsupported archive library kind {other:?}"),
    }
}

fn validate_cancelled_rebuild_paths(
    cfg: &Config,
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
) -> Result<()> {
    if path_entry_exists(Path::new(&job.destination))? {
        bail!(
            "cancelled archive destination already exists: {}",
            job.destination
        );
    }
    match job.library_kind.as_str() {
        "local" => {
            validate_local_source(cfg, Path::new(&job.source))?;
            let paths = validated_local_job_paths(cfg, job)?;
            for (path, label) in [
                (&paths.workspace_job, "workspace job"),
                (&paths.staging, "workspace payload"),
                (&paths.claim, "destination claim"),
            ] {
                if path_entry_exists(path)? {
                    bail!(
                        "cancelled archive {label} exists; task was not side-effect free: {}",
                        path.display()
                    );
                }
            }
        }
        "rclone_mount" => {
            validate_rclone_cleanup_source(cfg, Path::new(&job.source))?;
            let (_, workspace_job, payload) = validated_workspace_job_paths(job, snapshot)?;
            if path_entry_exists(&workspace_job)? || path_entry_exists(&payload)? {
                bail!(
                    "cancelled rclone archive workspace exists; task was not side-effect free: {}",
                    workspace_job.display()
                );
            }
        }
        other => bail!("unsupported archive library kind {other:?}"),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn resume_archive_job(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    torrent: &Torrent,
    target: &Library,
    catalog_revision: u64,
    catalog_digest: &str,
    route_source: &str,
    mut job: ArchiveJobRecord,
) -> Result<PathBuf> {
    match ArchiveJobState::parse(&job.state)? {
        ArchiveJobState::Cancelled => bail!("archive job was cancelled by an operator"),
        ArchiveJobState::NeedsAttention => {
            bail!("legacy archive job lost its execution phase; refusing automatic recovery")
        }
        ArchiveJobState::Completed => return reconcile_job_async(cfg, state, client, job).await,
        ArchiveJobState::Detaching => {
            let next = recover_detaching_job(state, client, &job).await?;
            if next == ArchiveJobState::Planned {
                bail!(
                    "interrupted detach was not applied; job returned to planned for a fresh claim"
                );
            }
            job = state
                .archive_job(&job.hash)?
                .context("archive job disappeared during detach recovery")?;
        }
        ArchiveJobState::Planned
        | ArchiveJobState::Detached
        | ArchiveJobState::Optimized
        | ArchiveJobState::Committed
        | ArchiveJobState::Cleaning => {}
    }

    if ArchiveJobState::parse(&job.state)? == ArchiveJobState::Planned {
        job = detach_planned_job(
            cfg,
            state,
            client,
            torrent,
            target,
            catalog_revision,
            catalog_digest,
            route_source,
            job,
        )
        .await?;
    }

    if ArchiveJobState::parse(&job.state)? == ArchiveJobState::Detached {
        optimize_detached_job(cfg, state, &job)?;
        job = state
            .archive_job(&job.hash)?
            .context("archive job disappeared after optimization")?;
    }
    reconcile_job_async(cfg, state, client, job).await
}

fn archive_publish_protocol(job: &ArchiveJobRecord) -> Result<ArchivePublishProtocol> {
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse archive target snapshot publish protocol")?;
    Ok(snapshot.publish_protocol)
}

#[allow(clippy::too_many_arguments)]
async fn detach_planned_job(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    torrent: &Torrent,
    target: &Library,
    catalog_revision: u64,
    catalog_digest: &str,
    route_source: &str,
    mut job: ArchiveJobRecord,
) -> Result<ArchiveJobRecord> {
    let live = crate::control::submodule_torrent(client, &job.hash)
        .await?
        .with_context(|| {
            format!(
                "planned torrent {} is absent from qBittorrent; refusing to infer detach",
                job.hash
            )
        })?;
    validate_live_torrent_before_detach(cfg, &live, &job)?;
    if job.library_id != target.id
        || job.catalog_digest != catalog_digest
        || job.route_source != route_source
    {
        replan_attached_job(
            cfg,
            state,
            torrent,
            target,
            catalog_revision,
            catalog_digest,
            route_source,
            &mut job,
        )?;
    }

    verify_target_writable(target, catalog_revision, &job.id)
        .context("selected library is not writable; torrent remains attached")?;
    ensure_planned_destination_available(
        cfg,
        state,
        &live,
        target,
        catalog_revision,
        catalog_digest,
        route_source,
        &mut job,
    )
    .context("archive destination reservation failed; torrent remains attached")?;
    if target.kind() == LibraryKind::Local {
        preflight_local_archive(cfg, &job)
            .context("local archive preflight failed; torrent remains attached")?;
    } else {
        preflight_rclone_cleanup_manifest(cfg, &job)
            .context("rclone cleanup-manifest preflight failed; torrent remains attached")?;
    }
    // In daemon mode this reads the daemon-published qB model through `control`; it does not open
    // a worker-owned qB read stream. The offline client is retained for run-once recovery/tests.
    let final_live = revalidate_live_torrent_before_detach(cfg, client, &job).await?;
    if !claim_detach_if_route_current(
        cfg,
        state,
        &job.hash,
        target,
        catalog_digest,
        route_source,
        &final_live.tags,
    )?
    {
        return Err(ArchiveRouteChanged {
            hash: job.hash.clone(),
            tags: final_live.tags,
        }
        .into());
    }

    job.state = ArchiveJobState::Detaching.as_str().to_string();
    report_archive_activity(
        state,
        &job,
        "detach_request",
        "running",
        Some("requesting qBittorrent detach without deleting content"),
        None,
        None,
    );
    record_archive_event(
        state,
        &job,
        "detach_request",
        "info",
        "qBittorrent detach requested with content deletion disabled",
    );
    client
        .delete_torrent(&job.hash, false, false)
        .await
        .context("detach torrent before archive filesystem changes")?;
    report_archive_activity(
        state,
        &job,
        "detach_verify",
        "running",
        Some("verifying the exact torrent hash is absent"),
        None,
        None,
    );
    match crate::control::next_submodule_torrent(client, &job.hash).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            bail!(
                "qBittorrent accepted detach for {} but still reports the exact hash; job remains detaching and source files are untouched",
                job.hash
            )
        }
        Err(error) => {
            return Err(error).context(format!(
                "qBittorrent accepted detach for {} but exact absence could not be verified; job remains detaching and source files are untouched",
                job.hash
            ))
        }
    }
    transition_or_confirm(
        state,
        &job.hash,
        ArchiveJobState::Detaching,
        ArchiveJobState::Detached,
    )?;
    let detached = state
        .archive_job(&job.hash)?
        .context("archive job disappeared after qBittorrent detach")?;
    record_archive_event(
        state,
        &detached,
        "detach_verify",
        "info",
        "qBittorrent detach verified by exact hash absence",
    );
    report_archive_activity(
        state,
        &detached,
        "workspace_transfer",
        "queued",
        Some("torrent detached; workspace preparation is ready"),
        None,
        None,
    );
    Ok(detached)
}

async fn revalidate_live_torrent_before_detach(
    cfg: &Config,
    client: &mut QbClient,
    job: &ArchiveJobRecord,
) -> Result<Torrent> {
    let live = crate::control::submodule_torrent(client, &job.hash)
        .await?
        .with_context(|| {
            format!(
                "torrent {} disappeared before the detach safety check",
                job.hash
            )
        })?;
    validate_live_torrent_before_detach(cfg, &live, job)?;
    Ok(live)
}

fn validate_live_torrent_before_detach(
    cfg: &Config,
    live: &Torrent,
    job: &ArchiveJobRecord,
) -> Result<()> {
    if !live.hash.eq_ignore_ascii_case(&job.hash) {
        bail!(
            "qBittorrent returned hash {} while revalidating {}; torrent remains attached",
            live.hash,
            job.hash
        );
    }
    if !cfg.tags_are_managed(&live.tags) {
        bail!(
            "torrent {} no longer has every required managed tag; torrent remains attached",
            job.hash
        );
    }
    let mapped = cfg.map_to_host(Path::new(&live.content_path));
    if !is_eligible(live, &cfg.paths.download_dir, &mapped) {
        bail!(
            "torrent {} is no longer archive-ready (progress={:.6}, state={}); torrent remains attached",
            job.hash,
            live.progress,
            live.state
        );
    }
    let source = cfg
        .validate_download_path(Path::new(&live.content_path))
        .context("revalidate live qBittorrent content path before detach")?;
    if source != Path::new(&job.source) {
        bail!(
            "torrent {} content path changed before detach (planned={}, live={}); torrent remains attached",
            job.hash,
            job.source,
            source.display()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn replan_attached_job(
    cfg: &Config,
    state: &StateStore,
    torrent: &Torrent,
    target: &Library,
    catalog_revision: u64,
    catalog_digest: &str,
    route_source: &str,
    job: &mut ArchiveJobRecord,
) -> Result<()> {
    let source = PathBuf::from(&job.source);
    let destination_root = prepare_destination_root(target, catalog_revision)?;
    let folder_name = destination_name(cfg, torrent, &source)?;
    let staging = archive_workspace_payload(target, &job.id)?;
    let previous_snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse attached archive snapshot before route replan")?;
    let cleanup = previous_snapshot
        .source_cleanup_manifest
        .as_ref()
        .context("attached archive job has no creation-time source identity")?;
    validate_source_cleanup_manifest(cleanup)?;
    let current = capture_cleanup_metadata_for_job(job, &previous_snapshot)?;
    if !source_cleanup_manifest_metadata_matches(&current, cleanup) {
        bail!("attached archive source changed before route replan");
    }
    let mut cleanup = cleanup.clone();
    cleanup.local_same_filesystem = match target.kind() {
        LibraryKind::Local => Some(same_filesystem(&source, &destination_root)?),
        LibraryKind::RcloneMount => None,
    };
    let target_snapshot = ArchiveTargetSnapshot {
        library: library_with_canonical_root(target, &destination_root),
        publish_protocol: ArchivePublishProtocol::IncompleteRenameV2,
        workspace_transfer_protocol: select_workspace_transfer_protocol(
            &source,
            target.workspace_root(),
        )?,
        rclone_manifest: None,
        source_cleanup_manifest: Some(cleanup),
        local_root_identity: local_root_identity_for_target(target, &destination_root)?,
        workspace_root_identity: Some(current_local_root_identity(target.workspace_root())?),
    };
    let target_snapshot_json = serde_json::to_string(&target_snapshot)?;
    let base_job = job.clone();
    let mut accepted_job = None;
    let (_, replan_outcome) = select_and_reserve_library_destination(
        cfg,
        target,
        catalog_revision,
        &destination_root,
        &folder_name,
        |destination| {
            let mut candidate = base_job.clone();
            candidate.destination = destination.to_string_lossy().into_owned();
            candidate.staging = staging.to_string_lossy().into_owned();
            candidate.library_id = target.id.clone();
            candidate.library_kind = library_kind_name(target.kind()).to_string();
            candidate.catalog_revision = catalog_revision;
            candidate.catalog_digest = catalog_digest.to_string();
            candidate.route_source = route_source.to_string();
            candidate.target_snapshot_json = target_snapshot_json.clone();
            let reservation_key =
                archive_destination_reservation_key(&target_snapshot.library, destination)?;
            match state.replan_archive_job_with_reservation(&candidate, &reservation_key)? {
                ArchiveJobReplanOutcome::Replanned => {
                    accepted_job = Some(candidate);
                    Ok(DestinationReservationAttempt::Accepted(
                        ArchiveJobReplanOutcome::Replanned,
                    ))
                }
                ArchiveJobReplanOutcome::StateChanged => Ok(
                    DestinationReservationAttempt::Accepted(ArchiveJobReplanOutcome::StateChanged),
                ),
                ArchiveJobReplanOutcome::DestinationReserved => {
                    Ok(DestinationReservationAttempt::Collision)
                }
            }
        },
    )?;
    if replan_outcome != ArchiveJobReplanOutcome::Replanned {
        bail!("archive job left planned state while it was being retargeted");
    }
    *job = accepted_job.context("replanned archive job was not retained in memory")?;
    info!(
        hash = %torrent.hash,
        library = %target.id,
        "replanned attached archive job after route change"
    );
    record_archive_event(
        state,
        job,
        "enqueue",
        "info",
        &format!("attached archive job replanned for library {}", target.id),
    );
    report_archive_activity(
        state,
        job,
        "manifest_capture",
        "queued",
        Some("route updated; frozen manifest remains queued for detach"),
        None,
        None,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ensure_planned_destination_available(
    cfg: &Config,
    state: &StateStore,
    torrent: &Torrent,
    target: &Library,
    catalog_revision: u64,
    catalog_digest: &str,
    route_source: &str,
    job: &mut ArchiveJobRecord,
) -> Result<()> {
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse planned archive target while checking its reservation")?;
    if snapshot.library.id != job.library_id {
        bail!("planned archive target snapshot does not match its library");
    }
    let destination = PathBuf::from(&job.destination);
    let reservation_key = archive_destination_reservation_key(&snapshot.library, &destination)?;
    let target_occupied =
        archive_destination_exists(&snapshot.library, job.catalog_revision, &destination)?;
    let reservation_owned = if target_occupied {
        false
    } else {
        state.ensure_archive_destination_reservation(job, &reservation_key)?
    };
    if !target_occupied && reservation_owned {
        return Ok(());
    }
    if cfg.archive.conflict_policy == ConflictPolicy::Fail {
        if target_occupied {
            bail!(
                "archive destination appeared before detach: {}",
                destination.display()
            );
        }
        bail!(
            "archive destination is reserved by another unfinished job: {}",
            destination.display()
        );
    }

    replan_attached_job(
        cfg,
        state,
        torrent,
        target,
        catalog_revision,
        catalog_digest,
        route_source,
        job,
    )?;
    record_archive_event(
        state,
        job,
        "destination_reservation",
        "info",
        "planned destination conflict resolved with a reserved suffix before detach",
    );
    Ok(())
}

fn archive_destination_exists(
    library: &Library,
    catalog_revision: u64,
    destination: &Path,
) -> Result<bool> {
    let root = library.root();
    let relative = destination.strip_prefix(root).with_context(|| {
        format!(
            "archive destination {} escaped immutable root {}",
            destination.display(),
            root.display()
        )
    })?;
    if relative.components().count() != 1
        || !matches!(relative.components().next(), Some(Component::Normal(_)))
    {
        bail!("planned archive destination must have exactly one safe path component");
    }
    match library.kind() {
        LibraryKind::Local => path_entry_exists(destination),
        LibraryKind::RcloneMount => {
            rclone_backend_for_target(library, catalog_revision)?.destination_exists(relative)
        }
    }
}

fn require_archive_destination_reservation(
    state: &StateStore,
    job: &ArchiveJobRecord,
) -> Result<()> {
    let reservation_key = if job.layout_version >= 2 {
        let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
            .context("parse archive target while recovering its destination reservation")?;
        archive_destination_reservation_key(&snapshot.library, Path::new(&job.destination))?
    } else {
        format!("legacy-destination:{}", job.destination)
    };
    if !state.ensure_archive_destination_reservation(job, &reservation_key)? {
        bail!(
            "archive destination reservation is owned by another unfinished job: {}",
            job.destination
        );
    }
    Ok(())
}

async fn recover_detaching_job(
    state: &StateStore,
    client: &mut QbClient,
    job: &ArchiveJobRecord,
) -> Result<ArchiveJobState> {
    require_archive_destination_reservation(state, job)?;
    let next = if crate::control::submodule_torrent(client, &job.hash)
        .await?
        .is_some()
    {
        ArchiveJobState::Planned
    } else {
        ArchiveJobState::Detached
    };
    if state.transition_archive_state(&job.hash, ArchiveJobState::Detaching, next)? {
        info!(hash = %job.hash, state = next.as_str(), "recovered interrupted qBittorrent detach");
        let mut recovered = job.clone();
        recovered.state = next.as_str().to_string();
        let (operation, status, detail) = if next == ArchiveJobState::Detached {
            (
                "detach_verify",
                "queued",
                "interrupted detach recovered: exact hash is absent",
            )
        } else {
            (
                "detach_request",
                "queued",
                "interrupted detach recovered: torrent remains attached",
            )
        };
        report_archive_activity(
            state,
            &recovered,
            operation,
            status,
            Some(detail),
            None,
            None,
        );
        record_archive_event(state, &recovered, operation, "info", detail);
        return Ok(next);
    }
    let current = state
        .archive_job(&job.hash)?
        .context("archive job disappeared during detach recovery")?;
    let current = ArchiveJobState::parse(&current.state)?;
    if current == next {
        Ok(current)
    } else {
        bail!(
            "archive detach recovery lost state CAS: expected detaching, found {}",
            current.as_str()
        )
    }
}

fn optimize_detached_job(cfg: &Config, state: &StateStore, job: &ArchiveJobRecord) -> Result<()> {
    let upgraded = upgrade_detached_rclone_publish_protocol(state, job)?;
    let job = upgraded.as_ref().unwrap_or(job);
    require_archive_destination_reservation(state, job)?;
    if job.layout_version >= 2 {
        return optimize_workspace_job(cfg, state, job);
    }
    let source = PathBuf::from(&job.source);
    match job.library_kind.as_str() {
        "local" => validate_local_source(cfg, &source)
            .context("revalidate local source tree before manifest cleanup")?,
        "rclone_mount" => validate_rclone_cleanup_source(cfg, &source)
            .context("revalidate rclone source tree before manifest cleanup")?,
        other => bail!("unsupported archive library kind {other:?}"),
    }
    let manifest: ArchiveManifest = serde_json::from_str(&job.manifest_json)
        .context("parse archive manifest before cleanup")?;
    let manifest_files = u64::try_from(manifest.files.len()).unwrap_or(u64::MAX);
    report_archive_activity(
        state,
        job,
        "small_file_cleanup",
        "running",
        Some("applying the frozen qBittorrent manifest filter"),
        Some((0, manifest_files, "files")),
        Some(&source),
    );
    let removed = cleanup_manifest_files(cfg, &source, &manifest)?;
    let cleanup_detail = format!("small-file cleanup removed {removed} manifest file(s)");
    record_archive_event(state, job, "small_file_cleanup", "info", &cleanup_detail);
    if cfg.faststart.enabled && cfg.faststart.on_archive && job.codec_ok && source.exists() {
        report_archive_activity(
            state,
            job,
            "faststart_scan",
            "running",
            Some("scanning eligible MP4/MOV files"),
            None,
            Some(&source),
        );
        let summary = faststart_tree_with_observer(cfg, &source, false, &|event| {
            report_faststart_event(state, job, event);
        })?;
        report_faststart_summary(state, job, &summary);
        if summary.failed > 0 && cfg.faststart.fail_archive_on_error {
            bail!("faststart failed for {} file(s)", summary.failed);
        }
    }
    transition_or_confirm(
        state,
        &job.hash,
        ArchiveJobState::Detached,
        ArchiveJobState::Optimized,
    )?;
    let mut optimized = job.clone();
    optimized.state = ArchiveJobState::Optimized.as_str().to_string();
    record_archive_event(
        state,
        &optimized,
        "workspace_verify",
        "info",
        "legacy archive optimization completed",
    );
    let operation = if job.library_kind == "local" {
        "local_publish"
    } else {
        "rclone_incomplete_prepare"
    };
    report_archive_activity(
        state,
        &optimized,
        operation,
        "queued",
        Some("optimized archive payload is ready to publish"),
        None,
        Some(&source),
    );
    Ok(())
}

fn upgrade_detached_rclone_publish_protocol(
    state: &StateStore,
    job: &ArchiveJobRecord,
) -> Result<Option<ArchiveJobRecord>> {
    if job.library_kind != "rclone_mount"
        || archive_publish_protocol(job)? != ArchivePublishProtocol::CopyMarkerV1
    {
        return Ok(None);
    }
    if ArchiveJobState::parse(&job.state)? != ArchiveJobState::Detached {
        return Ok(None);
    }
    let mut replacement: serde_json::Value = serde_json::from_str(&job.target_snapshot_json)
        .context("parse detached legacy rclone snapshot for protocol upgrade")?;
    replacement
        .as_object_mut()
        .context("detached legacy rclone snapshot must be a JSON object")?
        .insert(
            "publish_protocol".to_string(),
            serde_json::Value::String("incomplete_rename_v2".to_string()),
        );
    let replacement = serde_json::to_string(&replacement)
        .context("serialize upgraded detached rclone snapshot")?;
    if !state.upgrade_detached_legacy_rclone_publish_protocol(
        &job.hash,
        &job.target_snapshot_json,
        &replacement,
    )? {
        bail!("detached legacy rclone protocol upgrade lost its state/snapshot CAS");
    }
    let upgraded = state
        .archive_job(&job.hash)?
        .context("detached rclone job disappeared after protocol upgrade")?;
    record_archive_event(
        state,
        &upgraded,
        "publish_protocol_upgrade",
        "info",
        "detached legacy rclone job safely rebuilt under incomplete_rename_v2",
    );
    Ok(Some(upgraded))
}

/// Layout-v2 never changes the qBittorrent file bytes while preparing an archive. Copy-v1 creates
/// independent workspace files; hardlink-cow-v1 shares frozen inodes until cleanup or Faststart's
/// temp-file-plus-rename replacement makes a workspace file independent.
fn optimize_workspace_job(cfg: &Config, state: &StateStore, job: &ArchiveJobRecord) -> Result<()> {
    let source = PathBuf::from(&job.source);
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse layout-v2 archive target snapshot")?;
    let cleanup = snapshot
        .source_cleanup_manifest
        .as_ref()
        .context("layout-v2 archive has no frozen source cleanup identity")?;
    validate_source_cleanup_manifest(cleanup)?;
    let (workspace_root, workspace_job, payload) = validated_workspace_job_paths(job, &snapshot)?;
    let cow_marker_path = workspace_cow_marker_path(&workspace_job)?;
    let cow_marker = if snapshot.workspace_transfer_protocol
        == WorkspaceTransferProtocol::HardlinkCowV1
        && path_entry_exists(&workspace_job)?
    {
        read_optional_cow_marker(&cow_marker_path)?
    } else {
        None
    };
    if let Some(marker) = cow_marker.as_ref() {
        ensure_cow_marker_binding(marker, job, cleanup)?;
        if marker.phase == WorkspaceCowPhase::Complete {
            let post = marker
                .post_link_source
                .as_ref()
                .context("complete COW marker lost its post-link source identity")?;
            let current = capture_cleanup_metadata_for_job(job, &snapshot)?;
            if !source_cleanup_manifest_metadata_matches(&current, post) {
                bail!("hardlink source changed after workspace optimization");
            }
            validate_archive_directory_root(&payload, "completed hardlink workspace payload")?;
            let expected_layout = marker
                .optimized_layout
                .as_ref()
                .context("complete COW marker lost its optimized layout")?;
            if local_layout_summary(&payload, job.library_kind == "local")? != *expected_layout {
                bail!("completed hardlink workspace payload changed before state recovery");
            }
            if job.library_kind == "local" {
                let paths = validated_local_job_paths(cfg, job)?;
                let local_marker = require_owned_staging_marker(job, &paths)?;
                if local_marker.payload != *expected_layout {
                    bail!("completed hardlink workspace ownership marker has another layout");
                }
            }
            transition_or_confirm(
                state,
                &job.hash,
                ArchiveJobState::Detached,
                ArchiveJobState::Optimized,
            )?;
            record_archive_event(
                state,
                job,
                "workspace_recovery",
                "info",
                "durable hardlink workspace recovered at the optimized boundary",
            );
            return Ok(());
        }
    }
    match job.library_kind.as_str() {
        "local" => {
            validate_local_source(cfg, &source)?;
            let current = capture_cleanup_metadata_for_job(job, &snapshot)?;
            let valid = if cow_marker.is_some() {
                source_cleanup_manifest_hardlink_build_matches(&current, cleanup)
            } else {
                source_cleanup_manifest_metadata_matches(&current, cleanup)
            };
            if !valid {
                bail!("local archive source changed before workspace transfer");
            }
        }
        "rclone_mount" => {
            validate_rclone_cleanup_source(cfg, &source)?;
            let current = capture_cleanup_metadata_for_job(job, &snapshot)?;
            let valid = if cow_marker.is_some() {
                source_cleanup_manifest_hardlink_build_matches(&current, cleanup)
            } else {
                source_cleanup_manifest_metadata_matches(&current, cleanup)
            };
            if !valid {
                bail!("rclone archive source changed before workspace transfer");
            }
        }
        other => bail!("unsupported archive library kind {other:?}"),
    }

    if cow_marker.is_some() {
        let content = capture_source_cleanup_manifest_like(&source, false, cleanup)?;
        if !source_manifest_content_matches(&content, cleanup) {
            bail!("hardlink source content changed during detached workspace recovery");
        }
    }
    if path_entry_exists(&workspace_job)? {
        validate_archive_directory_root(&workspace_job, "archive workspace job")?;
        if job.library_kind == "local" {
            let paths = validated_local_job_paths(cfg, job)?;
            if path_entry_exists(&paths.claim)? {
                let stale = read_required_local_marker(&paths.claim)?;
                ensure_local_marker_binding(&stale, job, &paths)?;
                fs::remove_file(&paths.claim)?;
                sync_parent(&paths.claim)?;
            }
        }
        if path_entry_exists(&payload)? {
            validate_archive_directory_root(&payload, "archive workspace payload")?;
            remove_path(&payload).context("discard incomplete workspace payload before retry")?;
            sync_parent(&payload)?;
        }
        for entry in fs::read_dir(&workspace_job)? {
            let entry = entry?;
            if entry.file_name() != WORKSPACE_COW_MARKER_NAME {
                bail!("archive workspace job contains an unexpected entry; refusing rebuild");
            }
        }
    } else {
        fs::create_dir(&workspace_job)
            .with_context(|| format!("create archive workspace job {}", workspace_job.display()))?;
        sync_parent(&workspace_job)?;
    }
    if snapshot.workspace_transfer_protocol == WorkspaceTransferProtocol::HardlinkCowV1
        && cow_marker.is_none()
    {
        write_cow_marker_atomic(
            &cow_marker_path,
            &expected_building_cow_marker(job, cleanup)?,
        )?;
    }
    fs::create_dir(&payload)
        .with_context(|| format!("create archive workspace payload {}", payload.display()))?;
    sync_parent(&payload)?;
    match snapshot.workspace_transfer_protocol {
        WorkspaceTransferProtocol::CopyV1 => {
            report_archive_activity(
                state,
                job,
                "workspace_transfer",
                "running",
                Some("copying the frozen source into the external archive workspace"),
                Some((0, cleanup.layout.total_bytes, "bytes")),
                Some(&source),
            );
            copy_to_existing_staging_tracked(
                state,
                job,
                &source,
                &payload,
                cleanup.layout.total_bytes,
            )
            .context("copy frozen source into archive workspace")?;
        }
        WorkspaceTransferProtocol::HardlinkCowV1 => {
            report_archive_activity(
                state,
                job,
                "workspace_transfer",
                "running",
                Some("hardlinking the frozen source into the external archive workspace"),
                Some((0, cleanup.layout.total_bytes, "logical_bytes")),
                Some(&source),
            );
            let mut linked_bytes = 0_u64;
            let mut linked_files = 0_u64;
            let report_step = (cleanup.layout.total_bytes / 100)
                .max(16 * 1024 * 1024)
                .max(1);
            let mut next_report = report_step;
            hardlink_to_existing_staging_with_progress(&source, &payload, &mut |path, bytes| {
                linked_bytes = linked_bytes.saturating_add(bytes);
                linked_files = linked_files.saturating_add(1);
                if linked_bytes >= next_report || linked_bytes >= cleanup.layout.total_bytes {
                    report_archive_activity(
                        state,
                        job,
                        "workspace_transfer",
                        "running",
                        Some("hardlink workspace materialization in progress; data_read_bytes=0"),
                        Some((
                            linked_bytes.min(cleanup.layout.total_bytes),
                            cleanup.layout.total_bytes,
                            "logical_bytes",
                        )),
                        Some(path),
                    );
                    next_report = linked_bytes.saturating_add(report_step);
                }
            })
            .context("hardlink frozen source into archive workspace")?;
            record_archive_event(
                state,
                job,
                "workspace_transfer",
                "info",
                &format!(
                    "hardlink workspace materialized: hardlinked_files={linked_files}, hardlinked_bytes={}, copied_bytes=0, data_read_bytes=0",
                    cleanup.layout.total_bytes,
                ),
            );
        }
    }
    report_archive_activity(
        state,
        job,
        "workspace_verify",
        "running",
        Some("verifying workspace layout against the frozen source identity"),
        Some((
            cleanup.layout.total_bytes,
            cleanup.layout.total_bytes,
            "bytes",
        )),
        Some(&payload),
    );
    let copied_manifest = capture_source_cleanup_manifest_like(&payload, false, cleanup)?;
    let copied = copied_manifest.layout.clone();
    if copied != cleanup.layout || !source_manifest_content_matches(&copied_manifest, cleanup) {
        bail!("workspace transfer verification does not match the frozen source layout/content");
    }
    verify_frozen_source_after_workspace_copy(job, &snapshot, &source, cleanup)?;
    record_archive_event(
        state,
        job,
        "workspace_verify",
        "info",
        &format!(
            "workspace transfer verified: {} files, {} bytes",
            copied.file_count, copied.total_bytes
        ),
    );

    let manifest: ArchiveManifest = serde_json::from_str(&job.manifest_json)
        .context("parse archive manifest before workspace cleanup")?;
    let manifest_files = u64::try_from(manifest.files.len()).unwrap_or(u64::MAX);
    report_archive_activity(
        state,
        job,
        "small_file_cleanup",
        "running",
        Some("removing filtered manifest files from the workspace payload"),
        Some((0, manifest_files, "files")),
        Some(&payload),
    );
    let removed =
        cleanup_workspace_manifest_files(cfg, &payload, &source, &manifest, &copied_manifest)?;
    record_archive_event(
        state,
        job,
        "small_file_cleanup",
        "info",
        &format!("workspace cleanup removed {removed} small manifest file(s)"),
    );
    if cfg.faststart.enabled && cfg.faststart.on_archive && job.codec_ok {
        report_archive_activity(
            state,
            job,
            "faststart_scan",
            "running",
            Some("scanning the workspace payload for Faststart work"),
            None,
            Some(&payload),
        );
        let summary = faststart_tree_with_observer(cfg, &payload, false, &|event| {
            report_faststart_event(state, job, event);
        })?;
        report_faststart_summary(state, job, &summary);
        if summary.failed > 0 && cfg.faststart.fail_archive_on_error {
            bail!("faststart failed for {} file(s)", summary.failed);
        }
    }
    sync_tree(&payload)?;
    let optimized_layout = local_layout_summary(&payload, false)?;
    if optimized_layout.file_count == 0 {
        bail!("optimized archive workspace payload is empty");
    }

    if job.library_kind == "local" {
        let paths = validated_local_job_paths(cfg, job)?;
        let marker = expected_local_marker(job, &paths, optimized_layout.clone())?;
        write_marker_create_new(&payload.join(LOCAL_MARKER_NAME), &marker)?;
        acquire_local_claim(job, &paths, &marker)?;
    }
    match snapshot.workspace_transfer_protocol {
        WorkspaceTransferProtocol::CopyV1 => {
            apply_sanitized_payload_permissions(
                &payload,
                &source,
                snapshot.library.root(),
                cleanup,
            )?;
        }
        WorkspaceTransferProtocol::HardlinkCowV1 => {
            set_private_workspace_root_permissions(&payload)?;
            let post_link_source = attach_original_content_identities(
                capture_cleanup_metadata_for_job(job, &snapshot)?,
                cleanup,
            )?;
            let complete = WorkspaceCowMarker {
                version: WORKSPACE_COW_MARKER_VERSION,
                job_id: job.id.clone(),
                torrent_hash: job.hash.clone(),
                library_id: job.library_id.clone(),
                source_cleanup_sha256: source_cleanup_digest(cleanup)?,
                phase: WorkspaceCowPhase::Complete,
                post_link_source: Some(post_link_source),
                optimized_layout: Some(optimized_layout.clone()),
            };
            write_cow_marker_atomic(&cow_marker_path, &complete)?;
        }
    }
    // Recheck the workspace mount after all writes so a replacement cannot be smuggled into the
    // immutable job snapshot before the state transition.
    let expected_workspace = snapshot
        .workspace_root_identity
        .as_ref()
        .context("layout-v2 archive snapshot has no workspace identity")?;
    if current_local_root_identity(&workspace_root)? != *expected_workspace {
        bail!("archive workspace root changed during optimization");
    }
    transition_or_confirm(
        state,
        &job.hash,
        ArchiveJobState::Detached,
        ArchiveJobState::Optimized,
    )?;
    let mut optimized_job = job.clone();
    optimized_job.state = ArchiveJobState::Optimized.as_str().to_string();
    record_archive_event(
        state,
        &optimized_job,
        "workspace_verify",
        "info",
        &format!(
            "workspace payload optimized and durable: {} files, {} bytes",
            optimized_layout.file_count, optimized_layout.total_bytes
        ),
    );
    let operation = if job.library_kind == "local" {
        "local_publish"
    } else {
        "rclone_incomplete_prepare"
    };
    report_archive_activity(
        state,
        &optimized_job,
        operation,
        "queued",
        Some("optimized workspace payload is ready to publish"),
        Some((
            optimized_layout.total_bytes,
            optimized_layout.total_bytes,
            "bytes",
        )),
        Some(&payload),
    );
    Ok(())
}

fn verify_frozen_source_after_workspace_copy(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
    source: &Path,
    expected: &SourceCleanupManifest,
) -> Result<()> {
    let current = match job.library_kind.as_str() {
        "local" => capture_local_cleanup_manifest_metadata(source, snapshot.library.root())?,
        "rclone_mount" => capture_source_cleanup_manifest_metadata(source)?,
        other => bail!("unsupported archive library kind {other:?}"),
    };
    let matches = match snapshot.workspace_transfer_protocol {
        WorkspaceTransferProtocol::CopyV1 => {
            source_cleanup_manifest_metadata_matches(&current, expected)
        }
        WorkspaceTransferProtocol::HardlinkCowV1 => {
            source_cleanup_manifest_hardlink_build_matches(&current, expected)
        }
    };
    if !matches {
        bail!(
            "archive source changed during workspace transfer; copied payload will not be published"
        );
    }
    Ok(())
}

fn transition_or_confirm(
    state: &StateStore,
    hash: &str,
    expected: ArchiveJobState,
    next: ArchiveJobState,
) -> Result<()> {
    if state.transition_archive_state(hash, expected, next)? {
        return Ok(());
    }
    let current = state.archive_job(hash)?.with_context(|| {
        format!(
            "archive job disappeared during {} transition",
            next.as_str()
        )
    })?;
    if current.state == next.as_str() {
        return Ok(());
    }
    bail!(
        "archive state changed while advancing {} -> {}; found {}",
        expected.as_str(),
        next.as_str(),
        current.state
    )
}
