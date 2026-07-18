use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use uuid::Uuid;

use crate::code::resolve_folder_name_with_strip;
use crate::config::{Config, ConflictPolicy};
use crate::faststart::{
    faststart_tree_with_observer, FaststartAction, FaststartEvent, FaststartEventKind,
    FaststartSummary,
};
use crate::library::{require_rclone_config_writable, CatalogStore, Library, LibraryBackend};
use crate::qb::{is_eligible, QbClient, Torrent, TorrentFile};
use crate::state::{
    ArchiveActivity, ArchiveEvent, ArchiveJobCreateOutcome, ArchiveJobRecord,
    ArchiveJobReplanOutcome, ArchiveJobState, ArchiveProgress, CancelledArchiveJobReplacement,
    StateStore,
};
use crate::{
    archive_backend::{
        validate_rclone_archive_source_names, RcloneArchiveBackend, RcloneArchiveNeedsAttention,
        RcloneArchiveOptions, RcloneArchiveRequest, RcloneEvent, RcloneEventStatus,
        RcloneManifestSnapshot, RcloneOperation, RclonePublishProtocol, RcloneTargetSnapshot,
    },
    library::{LibraryKind, DEFAULT_LOCAL_INDEX_INTERVAL_SECS},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub files: Vec<TorrentFile>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArchiveFingerprintRebuildResult {
    pub hash: String,
    pub old_job_id: String,
    pub new_job_id: String,
    pub fingerprint_scheme: String,
    pub planned_fingerprint_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveTargetSnapshot {
    library: Library,
    /// Missing in pre-2.0 snapshots. Those jobs are treated as legacy and may never resume the
    /// old copy-into-final publish path.
    #[serde(default)]
    publish_protocol: ArchivePublishProtocol,
    #[serde(default)]
    workspace_transfer_protocol: WorkspaceTransferProtocol,
    #[serde(default)]
    rclone_manifest: Option<RcloneManifestSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_cleanup_manifest: Option<SourceCleanupManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_root_identity: Option<LocalRootIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_root_identity: Option<LocalRootIdentity>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ArchivePublishProtocol {
    #[default]
    CopyMarkerV1,
    IncompleteRenameV2,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkspaceTransferProtocol {
    #[default]
    CopyV1,
    HardlinkCowV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkspaceCowPhase {
    Building,
    Complete,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct WorkspaceCowMarker {
    version: u32,
    job_id: String,
    torrent_hash: String,
    library_id: String,
    source_cleanup_sha256: String,
    phase: WorkspaceCowPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    post_link_source: Option<SourceCleanupManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    optimized_layout: Option<LocalLayoutSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SourceCleanupManifest {
    root_identity: SourceRootIdentity,
    layout: LocalLayoutSummary,
    file_identities: Vec<SourcePathIdentity>,
    directory_identities: Vec<SourcePathIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_same_filesystem: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SourceRootIdentity {
    canonical_path: PathBuf,
    source_is_file: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inode: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtime_sec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtime_nsec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ctime_sec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ctime_nsec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unix_mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SourcePathIdentity {
    relative_path_hex: String,
    /// A content binding is required because inode, length, mtime and ctime can all remain
    /// unchanged on filesystems whose timestamp granularity is coarser than an in-place write.
    /// This stays optional so cleanup manifests persisted by older releases remain readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_sha256: Option<String>,
    /// Missing on manifests written before digest schemes were introduced; those digests are
    /// the historical full-file SHA-256 and must never be silently upgraded in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_digest_scheme: Option<ContentDigestScheme>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inode: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtime_sec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtime_nsec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ctime_sec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ctime_nsec: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unix_mode: Option<u32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ContentDigestScheme {
    #[serde(rename = "full_sha256_v1")]
    /// Wire compatibility only. The full-file implementation is intentionally retired; a live
    /// verification request for this scheme fails closed instead of reading the file.
    FullSha256V1,
    #[serde(rename = "sampled_sha256_100x1m_v1")]
    SampledSha256100x1mV1,
}

const SAMPLED_SHA256_SEGMENTS: u64 = 100;
const SAMPLED_SHA256_SEGMENT_BYTES: u64 = 1024 * 1024;
const SAMPLED_SHA256_FULL_FILE_MAX_BYTES: u64 =
    SAMPLED_SHA256_SEGMENTS * SAMPLED_SHA256_SEGMENT_BYTES;
const SAMPLED_SHA256_PROTOCOL: &[u8] = b"sampled_sha256_100x1m_v1\0";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LocalRootIdentity {
    canonical_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inode: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LocalArchiveMarker {
    version: u32,
    #[serde(default)]
    workspace_transfer_protocol: WorkspaceTransferProtocol,
    job_id: String,
    torrent_hash: String,
    library_id: String,
    catalog_revision: u64,
    destination_relative: PathBuf,
    manifest_sha256: String,
    source_cleanup_sha256: String,
    payload: LocalLayoutSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LocalLayoutSummary {
    digest_sha256: String,
    file_count: u64,
    total_bytes: u64,
    files: Vec<LocalLayoutEntry>,
    directories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LocalLayoutEntry {
    relative_path_hex: String,
    size: u64,
}

struct LocalJobPaths {
    root: PathBuf,
    workspace_root: PathBuf,
    workspace_job: PathBuf,
    source: PathBuf,
    destination: PathBuf,
    staging: PathBuf,
    claim: PathBuf,
}

const LOCAL_MARKER_VERSION_V2: u32 = 2;
const LOCAL_MARKER_VERSION_V3: u32 = 3;
const LOCAL_MARKER_NAME: &str = ".qb-manager-archive.json";
const MAX_LOCAL_MARKER_BYTES: u64 = 16 * 1024 * 1024;
const EXT4_COMPONENT_MAX_BYTES: usize = 255;
const LOCAL_METADATA_RESERVE: u64 = 1024 * 1024;
const WORKSPACE_COW_MARKER_VERSION: u32 = 1;
const WORKSPACE_COW_MARKER_NAME: &str = ".qb-manager-workspace-cow.json";
const MAX_WORKSPACE_COW_MARKER_BYTES: u64 = 32 * 1024 * 1024;

type FileLayout = Vec<(PathBuf, u64)>;
type DirectoryLayout = Vec<PathBuf>;
type UnixMetadataIdentity = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<u32>,
);

fn library_kind_name(kind: LibraryKind) -> &'static str {
    match kind {
        LibraryKind::Local => "local",
        LibraryKind::RcloneMount => "rclone_mount",
    }
}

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
    revalidate_live_torrent_before_detach(cfg, client, &job).await?;
    if !claim_detach_if_route_current(cfg, state, &job.hash, target, catalog_digest, route_source)?
    {
        bail!("archive route or state changed before detach; torrent remains attached");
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
) -> Result<()> {
    let live = crate::control::submodule_torrent(client, &job.hash)
        .await?
        .with_context(|| {
            format!(
                "torrent {} disappeared before the detach safety check",
                job.hash
            )
        })?;
    validate_live_torrent_before_detach(cfg, &live, job)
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

async fn reconcile_job_async(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    job: ArchiveJobRecord,
) -> Result<PathBuf> {
    let hash = job.hash.clone();
    loop {
        let current = state
            .archive_job(&hash)?
            .with_context(|| format!("archive job disappeared during reconciliation: {hash}"))?;
        if let Some(destination) = reconcile_job_step_async(cfg, state, client, current).await? {
            return Ok(destination);
        }
    }
}

/// Advance exactly one durable archive phase. Long copy/rclone/remux work may finish, but the
/// daemon can observe shutdown before starting the next phase.
async fn reconcile_job_step_async(
    cfg: &Config,
    state: &StateStore,
    client: &mut QbClient,
    current: ArchiveJobRecord,
) -> Result<Option<PathBuf>> {
    let hash = current.hash.clone();
    let phase = ArchiveJobState::parse(&current.state)?;
    if matches!(
        phase,
        ArchiveJobState::Detached
            | ArchiveJobState::Optimized
            | ArchiveJobState::Committed
            | ArchiveJobState::Cleaning
    ) {
        require_archive_destination_reservation(state, &current)?;
    }
    match phase {
        ArchiveJobState::Detached => {
            require_qb_hash_absent(client, &current, "before detached optimization").await?;
            run_optimize_phase(cfg, state.path(), current).await?;
            Ok(None)
        }
        ArchiveJobState::Optimized => {
            require_qb_hash_absent(client, &current, "before archive commit").await?;
            run_filesystem_phase(
                cfg,
                state.path(),
                current,
                FilesystemPhaseMode::AdvanceOrVerify,
            )
            .await?;
            Ok(None)
        }
        ArchiveJobState::Committed => {
            require_qb_hash_absent(client, &current, "after archive commit").await?;
            run_filesystem_phase(
                cfg,
                state.path(),
                current.clone(),
                FilesystemPhaseMode::AdvanceOrVerify,
            )
            .await?;
            require_qb_hash_absent(client, &current, "before source cleanup claim").await?;
            if !state.transition_archive_state(
                &hash,
                ArchiveJobState::Committed,
                ArchiveJobState::Cleaning,
            )? {
                let found = state
                    .archive_job(&hash)?
                    .map(|job| job.state)
                    .unwrap_or_else(|| "missing".to_string());
                bail!(
                    "archive cleanup claim lost its committed -> cleaning CAS; found {found}; source preserved"
                );
            }
            let mut cleaning = current;
            cleaning.state = ArchiveJobState::Cleaning.as_str().to_string();
            record_archive_event(
                state,
                &cleaning,
                "source_cleanup",
                "info",
                "live qBittorrent absence verified; source cleanup authorized",
            );
            report_archive_activity(
                state,
                &cleaning,
                "source_cleanup",
                "queued",
                Some("live qBittorrent absence verified; cleanup is ready"),
                None,
                Some(Path::new(&cleaning.source)),
            );
            Ok(None)
        }
        ArchiveJobState::Cleaning => {
            require_cleaning_hash_absent_or_park(
                state,
                client,
                &current,
                "before cleanup verification",
            )
            .await?;
            run_filesystem_phase(
                cfg,
                state.path(),
                current.clone(),
                FilesystemPhaseMode::AdvanceOrVerify,
            )
            .await?;
            require_cleaning_hash_absent_or_park(
                state,
                client,
                &current,
                "immediately before source cleanup",
            )
            .await?;
            let destination = run_filesystem_phase(
                cfg,
                state.path(),
                current,
                FilesystemPhaseMode::CleanupAuthorized,
            )
            .await?;
            let completed = state
                .archive_job(&hash)?
                .is_some_and(|job| job.state == ArchiveJobState::Completed.as_str());
            if !completed {
                bail!("source cleanup worker returned without completing archive job {hash}");
            }
            Ok(Some(destination))
        }
        ArchiveJobState::Completed => run_filesystem_phase(
            cfg,
            state.path(),
            current,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .await
        .map(Some),
        ArchiveJobState::Planned | ArchiveJobState::Detaching => bail!(
            "archive reconciliation cannot bypass live detach state {}",
            current.state
        ),
        ArchiveJobState::Cancelled => bail!("archive job was cancelled by an operator"),
        ArchiveJobState::NeedsAttention => bail!("legacy archive job requires manual attention"),
    }
}

async fn require_qb_hash_absent(
    client: &mut QbClient,
    job: &ArchiveJobRecord,
    boundary: &str,
) -> Result<()> {
    if crate::control::submodule_torrent(client, &job.hash)
        .await
        .with_context(|| format!("query qBittorrent {boundary}"))?
        .is_some()
    {
        bail!(
            "torrent {} is present in qBittorrent {boundary}; source is preserved",
            job.hash
        );
    }
    Ok(())
}

async fn require_cleaning_hash_absent_or_park(
    state: &StateStore,
    client: &mut QbClient,
    job: &ArchiveJobRecord,
    boundary: &str,
) -> Result<()> {
    if let Err(error) = require_qb_hash_absent(client, job, boundary).await {
        // No source removal has run in this invocation. Returning to Committed makes the live
        // authorization boundary explicit and ensures retry scheduling cannot select cleanup.
        transition_or_confirm(
            state,
            &job.hash,
            ArchiveJobState::Cleaning,
            ArchiveJobState::Committed,
        )?;
        return Err(error.context("source cleanup authorization failed; job returned to committed"));
    }
    Ok(())
}

async fn run_optimize_phase(cfg: &Config, state_path: &Path, job: ArchiveJobRecord) -> Result<()> {
    let cfg = cfg.clone();
    let state_path = state_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let state = StateStore::open(&state_path)?;
        optimize_detached_job(&cfg, &state, &job)
    })
    .await
    .context("archive optimization worker panicked")?
}

async fn run_filesystem_phase(
    cfg: &Config,
    state_path: &Path,
    job: ArchiveJobRecord,
    mode: FilesystemPhaseMode,
) -> Result<PathBuf> {
    let cfg = cfg.clone();
    let state_path = state_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let state = StateStore::open(&state_path)?;
        reconcile_job_phase(&cfg, &state, &job, mode)
    })
    .await
    .context("archive filesystem worker panicked")?
}

#[cfg(test)]
pub fn reconcile_pending(cfg: &Config, state: &StateStore) -> Result<usize> {
    let mut completed = 0;
    // Production intentionally selects one ready job at a time.  The synchronous test helper
    // drains that one-at-a-time queue so fault-isolation tests can still exercise more than one
    // transaction in a single call.
    loop {
        let Some(job) = state.ready_archive_jobs()?.into_iter().next() else {
            break;
        };
        let result = (|| -> Result<Option<PathBuf>> {
            let phase = ArchiveJobState::parse(&job.state)?;
            if matches!(phase, ArchiveJobState::Planned | ArchiveJobState::Detaching) {
                return Ok(None);
            }
            if !matches!(
                phase,
                ArchiveJobState::Detached
                    | ArchiveJobState::Optimized
                    | ArchiveJobState::Committed
                    | ArchiveJobState::Cleaning
            ) {
                return Ok(None);
            }

            let current = if phase == ArchiveJobState::Detached {
                optimize_detached_job(cfg, state, &job)?;
                state
                    .archive_job(&job.hash)?
                    .context("archive job disappeared after recovered optimization")?
            } else {
                job.clone()
            };
            reconcile_job(cfg, state, &current).map(Some)
        })();
        match result {
            Ok(Some(_)) => completed += 1,
            // A planned/detaching job cannot be advanced by this filesystem-only helper and
            // remains ready, so stop instead of selecting it forever.
            Ok(None) => break,
            Err(error) => {
                schedule_reconciliation_retry(state, &job, &error, "test_reconcile");
            }
        }
    }
    Ok(completed)
}

pub async fn reconcile_pending_async(cfg: &Config, state_path: &Path) -> Result<usize> {
    let state = StateStore::open(state_path)?;
    let ready = state.ready_archive_jobs()?;
    if ready.is_empty() {
        return Ok(0);
    }
    let mut client = QbClient::new(cfg)?;
    for job in ready
        .iter()
        .filter(|job| job.state == ArchiveJobState::Detaching.as_str())
    {
        if let Err(error) = recover_detaching_job(&state, &mut client, job).await {
            schedule_reconciliation_retry(&state, job, &error, "detach_recovery");
        }
    }

    let mut completed = 0usize;
    for job in state.ready_archive_jobs()? {
        let phase = match ArchiveJobState::parse(&job.state) {
            Ok(phase) => phase,
            Err(error) => {
                schedule_reconciliation_retry(&state, &job, &error, "phase_parse");
                continue;
            }
        };
        if !matches!(
            phase,
            ArchiveJobState::Detached
                | ArchiveJobState::Optimized
                | ArchiveJobState::Committed
                | ArchiveJobState::Cleaning
        ) {
            continue;
        }
        match reconcile_job_async(cfg, &state, &mut client, job.clone()).await {
            Ok(_) => completed += 1,
            Err(error) => schedule_reconciliation_retry(&state, &job, &error, "reconcile"),
        }
    }
    Ok(completed)
}

#[derive(Debug, Clone)]
pub struct ArchiveWorkerOutcome {
    pub hash: String,
    pub name: String,
    pub destination: PathBuf,
    pub library: Library,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ArchiveWorkerStep {
    Idle,
    Advanced { hash: String, phase: String },
    Completed(ArchiveWorkerOutcome),
}

/// Execute at most one ready SQLite archive transaction. The daemon owns exactly one caller of
/// this function, which is the global low-IO archive worker.
pub async fn process_next_archive_job(
    cfg: &Config,
    state_path: &Path,
) -> Result<ArchiveWorkerStep> {
    cfg.require_mutation("archive worker")?;
    let state = StateStore::open(state_path)?;
    let Some(mut job) = state.ready_archive_jobs()?.into_iter().next() else {
        return Ok(ArchiveWorkerStep::Idle);
    };
    let original = job.clone();
    let result = async {
        let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
            .context("parse archive worker target snapshot")?;
        if snapshot.library.id != job.library_id {
            bail!("archive worker target snapshot does not match durable library id");
        }
        let publish_protocol = snapshot.publish_protocol;
        let library = snapshot.library;
        let mut client = QbClient::new(cfg)?;
        let name = Path::new(&job.destination)
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.hash.clone());
        match ArchiveJobState::parse(&job.state)? {
            ArchiveJobState::Planned => {
                let live = crate::control::submodule_torrent(&mut client, &job.hash)
                    .await?
                    .with_context(|| {
                        format!(
                            "planned torrent {} is absent; worker refuses to infer detach",
                            job.hash
                        )
                    })?;
                if job.library_kind == "rclone_mount"
                    && publish_protocol == ArchivePublishProtocol::CopyMarkerV1
                {
                    let catalog_digest = job.catalog_digest.clone();
                    let route_source = job.route_source.clone();
                    replan_attached_job(
                        cfg,
                        &state,
                        &live,
                        &library,
                        job.catalog_revision,
                        &catalog_digest,
                        &route_source,
                        &mut job,
                    )?;
                    job = state
                        .archive_job(&job.hash)?
                        .context("legacy rclone plan disappeared after protocol upgrade")?;
                }
                job = detach_planned_job(
                    cfg,
                    &state,
                    &mut client,
                    &live,
                    &library,
                    job.catalog_revision,
                    &job.catalog_digest,
                    &job.route_source,
                    job.clone(),
                )
                .await?;
                Ok(ArchiveWorkerStep::Advanced {
                    hash: job.hash,
                    phase: job.state,
                })
            }
            ArchiveJobState::Detaching => {
                recover_detaching_job(&state, &mut client, &job).await?;
                job = state
                    .archive_job(&job.hash)?
                    .context("archive job disappeared after detach recovery")?;
                Ok(ArchiveWorkerStep::Advanced {
                    hash: job.hash,
                    phase: job.state,
                })
            }
            ArchiveJobState::Detached
            | ArchiveJobState::Optimized
            | ArchiveJobState::Committed
            | ArchiveJobState::Cleaning => {
                let destination =
                    reconcile_job_step_async(cfg, &state, &mut client, job.clone()).await?;
                if let Some(destination) = destination {
                    Ok(ArchiveWorkerStep::Completed(ArchiveWorkerOutcome {
                        hash: job.hash,
                        name,
                        destination,
                        library,
                    }))
                } else {
                    let advanced = state
                        .archive_job(&job.hash)?
                        .context("archive job disappeared after phase advancement")?;
                    Ok(ArchiveWorkerStep::Advanced {
                        hash: advanced.hash,
                        phase: advanced.state,
                    })
                }
            }
            ArchiveJobState::Completed => {
                let destination = reconcile_job_step_async(cfg, &state, &mut client, job.clone())
                    .await?
                    .context("completed archive verification returned no destination")?;
                Ok(ArchiveWorkerStep::Completed(ArchiveWorkerOutcome {
                    hash: job.hash,
                    name,
                    destination,
                    library,
                }))
            }
            ArchiveJobState::Cancelled | ArchiveJobState::NeedsAttention => {
                Ok(ArchiveWorkerStep::Idle)
            }
        }
    }
    .await;
    if let Err(error) = &result {
        schedule_reconciliation_retry(&state, &original, error, "archive_worker");
    }
    result
}

fn schedule_reconciliation_retry(
    state: &StateStore,
    job: &ArchiveJobRecord,
    error: &anyhow::Error,
    operation: &str,
) {
    let message = format!("{error:#}");
    let retry_job = state
        .archive_job(&job.hash)
        .ok()
        .flatten()
        .unwrap_or_else(|| job.clone());
    let delay = archive_retry_delay(retry_job.attempts);
    match state.schedule_archive_retry(&job.hash, &message, delay) {
        Ok(true) => {
            let detail = format!("{operation} failed: {message}; retry in {delay}s");
            report_archive_activity(
                state,
                &retry_job,
                "retry_wait",
                "retry_wait",
                Some(&detail),
                None,
                None,
            );
            record_archive_event(state, &retry_job, "retry_wait", "error", &detail);
            warn!(
                hash = %job.hash,
                state = %retry_job.state,
                delay_secs = delay,
                error = %message,
                operation,
                "archive phase failed; retry scheduled without losing its safe boundary"
            );
        }
        Ok(false) => {
            if retry_job.state == ArchiveJobState::NeedsAttention.as_str() {
                // The phase itself deliberately parked the job and already recorded the precise
                // blocking operation. Do not replace that status with a generic retry label.
                warn!(
                    hash = %job.hash,
                    error = %message,
                    operation,
                    "archive phase parked for operator attention"
                );
                return;
            }
            let detail = format!("{operation} failed after the job became terminal: {message}");
            report_archive_activity(
                state,
                &retry_job,
                "retry_wait",
                "blocked",
                Some(&detail),
                None,
                None,
            );
            record_archive_event(state, &retry_job, "retry_wait", "error", &detail);
            warn!(
                hash = %job.hash,
                error = %message,
                operation,
                "archive phase failed after job became terminal"
            );
        }
        Err(schedule_error) => {
            let detail = format!(
                "{operation} failed and retry persistence failed: {message}; {schedule_error:#}"
            );
            report_archive_activity(
                state,
                &retry_job,
                "retry_wait",
                "blocked",
                Some(&detail),
                None,
                None,
            );
            record_archive_event(state, &retry_job, "retry_wait", "error", &detail);
            warn!(
                hash = %job.hash,
                error = %message,
                schedule_error = %format!("{schedule_error:#}"),
                operation,
                "archive phase failed and its retry could not be persisted"
            );
        }
    }
}

fn archive_retry_delay(attempts: u32) -> i64 {
    30_i64.saturating_mul(1_i64 << attempts.min(6)).min(30 * 60)
}

fn reconcile_job_phase(
    cfg: &Config,
    state: &StateStore,
    job: &ArchiveJobRecord,
    mode: FilesystemPhaseMode,
) -> Result<PathBuf> {
    match job.library_kind.as_str() {
        "rclone_mount" => reconcile_rclone_job(cfg, state, job, mode),
        "local" => reconcile_local_job(cfg, state, job, mode),
        other => bail!("unsupported archive library kind {other:?}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilesystemPhaseMode {
    AdvanceOrVerify,
    CleanupAuthorized,
}

#[cfg(test)]
fn reconcile_job(cfg: &Config, state: &StateStore, job: &ArchiveJobRecord) -> Result<PathBuf> {
    let hash = job.hash.clone();
    loop {
        let current = state.archive_job(&hash)?.unwrap_or_else(|| job.clone());
        match ArchiveJobState::parse(&current.state)? {
            ArchiveJobState::Detached => optimize_detached_job(cfg, state, &current)?,
            ArchiveJobState::Optimized => {
                reconcile_job_phase(cfg, state, &current, FilesystemPhaseMode::AdvanceOrVerify)?;
            }
            ArchiveJobState::Committed => {
                reconcile_job_phase(cfg, state, &current, FilesystemPhaseMode::AdvanceOrVerify)?;
                transition_or_confirm(
                    state,
                    &hash,
                    ArchiveJobState::Committed,
                    ArchiveJobState::Cleaning,
                )?;
            }
            ArchiveJobState::Cleaning => {
                reconcile_job_phase(cfg, state, &current, FilesystemPhaseMode::AdvanceOrVerify)?;
                return reconcile_job_phase(
                    cfg,
                    state,
                    &current,
                    FilesystemPhaseMode::CleanupAuthorized,
                );
            }
            ArchiveJobState::Completed => {
                return reconcile_job_phase(
                    cfg,
                    state,
                    &current,
                    FilesystemPhaseMode::AdvanceOrVerify,
                );
            }
            other => bail!(
                "test reconciliation cannot run from state {}",
                other.as_str()
            ),
        }
    }
}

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
) -> Result<bool> {
    if !cfg.uses_library_catalog() {
        if expected_source != "legacy" || expected_library.id != "legacy-local" {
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
            let (library, source) = if let Some(assignment) = assignment {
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

fn ensure_manifest_has_content(cfg: &Config, manifest: &ArchiveManifest) -> Result<()> {
    let minimum = cfg.min_file_size_bytes() as i64;
    if manifest.files.is_empty() {
        bail!("qBittorrent returned an empty file manifest");
    }
    if !manifest
        .files
        .iter()
        .any(|file| file.size >= minimum && file.priority != 0)
    {
        bail!("nothing would remain after the configured small-file filter");
    }
    Ok(())
}

fn cleanup_manifest_files(
    cfg: &Config,
    source: &Path,
    manifest: &ArchiveManifest,
) -> Result<usize> {
    cleanup_manifest_files_at(cfg, source, source, manifest, None)
}

fn cleanup_workspace_manifest_files(
    cfg: &Config,
    workspace_payload: &Path,
    logical_source: &Path,
    manifest: &ArchiveManifest,
    frozen_workspace: &SourceCleanupManifest,
) -> Result<usize> {
    cleanup_manifest_files_at(
        cfg,
        workspace_payload,
        logical_source,
        manifest,
        Some(frozen_workspace),
    )
}

fn cleanup_manifest_files_at(
    cfg: &Config,
    source: &Path,
    logical_source: &Path,
    manifest: &ArchiveManifest,
    frozen_workspace: Option<&SourceCleanupManifest>,
) -> Result<usize> {
    validate_archive_tree_root(source, "local archive source")?;
    let _ = tree_layout(source)?;
    if let Some(frozen) = frozen_workspace {
        validate_source_cleanup_manifest(frozen)?;
    }
    let minimum = cfg.min_file_size_bytes();
    let mut removed = 0usize;
    for file in &manifest.files {
        let Ok(size) = u64::try_from(file.size) else {
            continue;
        };
        if size >= minimum {
            continue;
        }
        let Some(path) = manifest_path_for(source, logical_source, &file.name) else {
            warn!(name = %file.name, "skip unsafe manifest path");
            continue;
        };
        if !path_entry_exists(&path)? {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            bail!(
                "manifest cleanup target is a symlink or special file: {}",
                path.display()
            );
        }
        let relative = if fs::symlink_metadata(source)?.is_file() {
            PathBuf::from(
                source
                    .file_name()
                    .context("manifest cleanup file has no name")?,
            )
        } else {
            path.strip_prefix(source)
                .context("manifest cleanup target escaped its workspace root")?
                .to_path_buf()
        };
        let frozen_identity = frozen_workspace.map(|frozen| {
            expected_path_identity(&frozen.file_identities, &relative).with_context(|| {
                format!(
                    "manifest cleanup target is absent from the frozen workspace identity: {}",
                    path.display()
                )
            })
        });
        let frozen_identity = frozen_identity.transpose()?;
        let expected_size = if let Some(frozen) = frozen_workspace {
            let key = hex_encode(os_str_bytes(relative.as_os_str()).as_ref());
            frozen
                .layout
                .files
                .binary_search_by(|entry| entry.relative_path_hex.as_str().cmp(&key))
                .ok()
                .and_then(|index| frozen.layout.files.get(index))
                .map(|entry| entry.size)
                .with_context(|| {
                    format!(
                        "manifest cleanup target is absent from the frozen workspace layout: {}",
                        path.display()
                    )
                })?
        } else {
            size
        };
        let frozen_identity_matches = match frozen_identity {
            Some(expected) => file_matches_identity(&path, &metadata, expected)?,
            None => true,
        };
        if frozen_workspace.is_none() && metadata.len() != expected_size {
            bail!(
                "manifest cleanup target changed size after qBittorrent detach; refusing to delete {} (expected {}, found {})",
                path.display(),
                expected_size,
                metadata.len()
            );
        }
        if metadata.len() != expected_size || !frozen_identity_matches {
            bail!(
                "manifest cleanup target changed after workspace verification; refusing to delete {} (expected size {}, found {})",
                path.display(),
                expected_size,
                metadata.len()
            );
        }
        let initial_identity = metadata_device_inode(&metadata);
        let resolved = fs::canonicalize(&path)?;
        let root = if fs::symlink_metadata(source)?.is_dir() {
            fs::canonicalize(source)?
        } else {
            fs::canonicalize(source.parent().unwrap_or_else(|| Path::new(".")))?
        };
        if resolved != source && !resolved.starts_with(&root) {
            bail!(
                "manifest path escapes archive source: {}",
                resolved.display()
            );
        }
        let rechecked = fs::symlink_metadata(&path)?;
        if rechecked.file_type().is_symlink()
            || !rechecked.is_file()
            || rechecked.len() != expected_size
            || metadata_device_inode(&rechecked) != initial_identity
            || frozen_identity
                .is_some_and(|expected| !metadata_matches_identity(&rechecked, expected))
        {
            bail!(
                "manifest cleanup target changed during verification; refusing to delete {}",
                path.display()
            );
        }
        fs::remove_file(&path)?;
        removed = removed.saturating_add(1);
    }
    if source.is_dir() {
        remove_empty_dirs(source)?;
    }
    Ok(removed)
}

#[cfg(test)]
fn manifest_path(source: &Path, name: &str) -> Option<PathBuf> {
    manifest_path_for(source, source, name)
}

fn manifest_path_for(container: &Path, logical_source: &Path, name: &str) -> Option<PathBuf> {
    if logical_source.is_file() {
        let file_name = logical_source.file_name()?;
        return Some(if container.is_file() {
            container.to_path_buf()
        } else {
            container.join(file_name)
        });
    }
    if container.is_file() {
        return Some(container.to_path_buf());
    }
    let relative = Path::new(name);
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let mut components = relative.components();
    let first = components.next();
    let source_name = logical_source.file_name();
    let relative = match (first, source_name) {
        (Some(Component::Normal(first)), Some(source_name)) if first == source_name => {
            components.as_path()
        }
        _ => relative,
    };
    Some(container.join(relative))
}

fn apply_sanitized_payload_permissions(
    payload: &Path,
    logical_source: &Path,
    library_root: &Path,
    expected: &SourceCleanupManifest,
) -> Result<()> {
    validate_source_cleanup_manifest(expected)?;
    validate_archive_directory_root(payload, "archive payload permission root")?;
    let (files, mut directories) = tree_layout_and_directories_filtered(payload, true)?;
    for (relative, _) in files {
        let identity =
            expected_path_identity(&expected.file_identities, &relative).with_context(|| {
                format!(
                    "archive payload has an unexpected file {}",
                    relative.display()
                )
            })?;
        let payload_path = payload.join(&relative);
        let source_path = if expected.root_identity.source_is_file {
            logical_source.to_path_buf()
        } else {
            logical_source.join(&relative)
        };
        apply_frozen_or_current_mode(&payload_path, &source_path, identity.unix_mode, false)?;
    }
    directories.sort_by(|left, right| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| right.cmp(left))
    });
    for relative in directories {
        let identity = expected_path_identity(&expected.directory_identities, &relative)
            .with_context(|| {
                format!(
                    "archive payload has an unexpected directory {}",
                    relative.display()
                )
            })?;
        apply_frozen_or_current_mode(
            &payload.join(&relative),
            &logical_source.join(&relative),
            identity.unix_mode,
            true,
        )?;
    }
    let (root_fallback, root_mode) = if expected.root_identity.source_is_file {
        (library_root, None)
    } else {
        (logical_source, expected.root_identity.unix_mode)
    };
    apply_frozen_or_current_mode(payload, root_fallback, root_mode, true)
}

#[cfg(unix)]
fn set_private_workspace_root_permissions(payload: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    validate_archive_directory_root(payload, "private hardlink workspace payload")?;
    fs::set_permissions(payload, fs::Permissions::from_mode(0o700))?;
    File::open(payload)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_workspace_root_permissions(payload: &Path) -> Result<()> {
    validate_archive_directory_root(payload, "private hardlink workspace payload")
}

#[cfg(unix)]
fn apply_frozen_or_current_mode(
    destination: &Path,
    source_fallback: &Path,
    frozen_mode: Option<u32>,
    directory: bool,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let source_mode = match frozen_mode {
        Some(mode) => mode,
        None => fs::symlink_metadata(source_fallback)
            .or_else(|_| fs::symlink_metadata(destination))?
            .mode(),
    };
    let mode = sanitized_publish_mode(source_mode, directory);
    let handle = File::open(destination)?;
    let current_mode = fs::symlink_metadata(destination)?.mode() & 0o7777;
    if current_mode != mode {
        fs::set_permissions(destination, fs::Permissions::from_mode(mode)).with_context(|| {
            format!(
                "apply final sanitized archive mode {:o} to {}",
                mode,
                destination.display()
            )
        })?;
    }
    handle.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn apply_frozen_or_current_mode(
    destination: &Path,
    source_fallback: &Path,
    _frozen_mode: Option<u32>,
    _directory: bool,
) -> Result<()> {
    let permissions = fs::symlink_metadata(source_fallback)
        .or_else(|_| fs::symlink_metadata(destination))?
        .permissions();
    fs::set_permissions(destination, permissions)?;
    File::open(destination)?.sync_all()?;
    Ok(())
}

fn copy_tree_contents(source: &Path, destination: &Path) -> Result<()> {
    copy_tree_contents_with_progress(source, destination, &mut |_, _| {})
}

fn copy_tree_contents_with_progress<F>(
    source: &Path,
    destination: &Path,
    progress: &mut F,
) -> Result<()>
where
    F: FnMut(&Path, u64),
{
    validate_archive_directory_root(source, "local archive source directory")?;
    validate_archive_directory_root(destination, "local archive staging directory")?;
    let source_metadata = fs::symlink_metadata(source)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            fs::create_dir(&to)?;
            copy_tree_contents_with_progress(&from, &to, progress)?;
        } else if file_type.is_file() {
            copy_file(&from, &to)?;
            progress(&from, entry.metadata()?.len());
        } else {
            bail!("local archive source contains a symlink or unsupported special file");
        }
    }
    apply_temporary_directory_permissions(destination, &source_metadata)?;
    Ok(())
}

fn copy_file(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!(
            "copy source is a symlink or special file: {}",
            source.display()
        );
    }
    let mut input = File::open(source)?;
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(destination)?;
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
    }
    output.sync_all()?;
    let source_len = input.metadata()?.len();
    let destination_len = output.metadata()?.len();
    if source_len != destination_len {
        bail!("copy length mismatch: {source_len} != {destination_len}");
    }
    apply_sanitized_permissions(destination, &metadata, false)?;
    output.sync_all()?;
    Ok(())
}

fn apply_temporary_directory_permissions(
    destination: &Path,
    source_metadata: &fs::Metadata,
) -> Result<()> {
    apply_sanitized_permissions(destination, source_metadata, true)
}

#[cfg(unix)]
fn apply_sanitized_permissions(
    destination: &Path,
    source_metadata: &fs::Metadata,
    temporary_owner_access: bool,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mut mode = sanitized_publish_mode(source_metadata.mode(), source_metadata.is_dir());
    if temporary_owner_access {
        mode |= 0o700;
    }
    let current_mode = fs::symlink_metadata(destination)?.mode() & 0o7777;
    if current_mode == mode {
        return Ok(());
    }
    fs::set_permissions(destination, fs::Permissions::from_mode(mode)).with_context(|| {
        format!(
            "apply sanitized archive permissions {:o} to {}",
            mode,
            destination.display()
        )
    })
}

#[cfg(not(unix))]
fn apply_sanitized_permissions(
    destination: &Path,
    source_metadata: &fs::Metadata,
    _temporary_owner_access: bool,
) -> Result<()> {
    fs::set_permissions(destination, source_metadata.permissions())
        .with_context(|| format!("copy archive permissions to {}", destination.display()))
}

fn sync_tree(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!(
            "cannot sync a symlink or special archive path: {}",
            path.display()
        );
    }
    if metadata.is_file() {
        File::open(path)?.sync_all()?;
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            sync_tree(&path)?;
        } else if file_type.is_file() {
            File::open(&path)?.sync_all()?;
        } else {
            bail!("archive tree contains a symlink or unsupported special file");
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}

fn sync_directory_tree(path: &Path) -> Result<()> {
    validate_archive_directory_root(path, "archive workspace directory sync root")?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            sync_directory_tree(&child)?;
        } else if !file_type.is_file() {
            bail!("archive tree contains a symlink or unsupported special file");
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}

fn tree_layout(path: &Path) -> Result<FileLayout> {
    tree_layout_filtered(path, false)
}

fn tree_layout_filtered(path: &Path, ignore_root_marker: bool) -> Result<FileLayout> {
    Ok(tree_layout_and_directories_filtered(path, ignore_root_marker)?.0)
}

fn tree_layout_and_directories_filtered(
    path: &Path,
    ignore_root_marker: bool,
) -> Result<(FileLayout, DirectoryLayout)> {
    let root_metadata = fs::symlink_metadata(path)?;
    if root_metadata.file_type().is_symlink()
        || (!root_metadata.is_file() && !root_metadata.is_dir())
    {
        bail!("archive root is a symlink or unsupported special file");
    }
    if root_metadata.is_file() {
        let name = path.file_name().context("archive file has no name")?;
        return Ok((vec![(PathBuf::from(name), root_metadata.len())], Vec::new()));
    }
    #[cfg(unix)]
    let root_device = {
        use std::os::unix::fs::MetadataExt;
        root_metadata.dev()
    };
    let mut layout = Vec::new();
    let mut directories = Vec::new();
    let mut stack = vec![(path.to_path_buf(), PathBuf::new())];
    while let Some((directory, relative)) = stack.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if entry.metadata()?.dev() != root_device {
                    bail!(
                        "archive source contains a nested mount or cross-device entry: {}",
                        entry.path().display()
                    );
                }
            }
            let child_relative = relative.join(entry.file_name());
            if ignore_root_marker
                && relative.as_os_str().is_empty()
                && entry.file_name() == LOCAL_MARKER_NAME
            {
                if !file_type.is_file() {
                    bail!("local archive marker is a symlink or special file");
                }
                continue;
            }
            if file_type.is_dir() {
                directories.push(child_relative.clone());
                stack.push((entry.path(), child_relative));
            } else if file_type.is_file() {
                layout.push((child_relative, entry.metadata()?.len()));
            } else {
                bail!("archive tree contains an unsupported special file");
            }
        }
    }
    layout.sort_by(|left, right| left.0.cmp(&right.0));
    directories.sort();
    Ok((layout, directories))
}

fn sync_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!("refusing to remove a symlink or special archive path");
    }
    if metadata.is_dir() {
        let _ = tree_layout(path)?;
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn cleanup_workspace_job(
    job: &ArchiveJobRecord,
    snapshot: &ArchiveTargetSnapshot,
    cleanup: &SourceCleanupManifest,
    paths: &LocalJobPaths,
) -> Result<()> {
    if !path_entry_exists(&paths.workspace_job)? {
        return Ok(());
    }
    validate_direct_child(
        &paths.workspace_root,
        &paths.workspace_job,
        "archive workspace job cleanup",
    )?;
    validate_archive_directory_root(&paths.workspace_job, "archive workspace job cleanup")?;
    if path_entry_exists(&paths.staging)? || path_entry_exists(&paths.claim)? {
        bail!("archive workspace still contains an active payload or claim");
    }
    remove_matching_cow_marker(job, snapshot, cleanup, &paths.workspace_job)?;
    if fs::read_dir(&paths.workspace_job)?.next().is_some() {
        bail!("archive workspace job contains an unexpected entry; refusing cleanup");
    }
    fs::remove_dir(&paths.workspace_job)?;
    sync_parent(&paths.workspace_job)
}

#[cfg(target_os = "linux")]
fn rename_no_replace(source: &Path, destination: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source.as_os_str().as_bytes())
        .context("local archive staging path contains a NUL byte")?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .context("local archive destination path contains a NUL byte")?;
    // SAFETY: both pointers come from live CStrings and remain valid for the duration of the
    // syscall. AT_FDCWD makes both paths absolute/process-relative exactly as supplied.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()).context(
            "atomic no-replace publish failed; destination is preserved and workspace retained",
        )
    }
}

#[cfg(not(target_os = "linux"))]
fn rename_no_replace(_source: &Path, _destination: &Path) -> Result<()> {
    bail!("layout-v2 local archive publish requires Linux renameat2(RENAME_NOREPLACE)")
}

fn remove_empty_dirs(root: &Path) -> Result<bool> {
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
        bail!("archive cleanup tree contains a symlink or special file");
    }
    if !metadata.is_dir() {
        return Ok(false);
    }
    let mut empty = true;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if remove_empty_dirs(&path)? {
                fs::remove_dir(&path)?;
            } else {
                empty = false;
            }
        } else if file_type.is_file() {
            empty = false;
        } else {
            bail!("archive cleanup tree contains a symlink or special file");
        }
    }
    File::open(root)?.sync_all()?;
    Ok(empty)
}

#[cfg(unix)]
fn same_filesystem(source: &Path, destination_parent: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::symlink_metadata(source)?.dev() == fs::symlink_metadata(destination_parent)?.dev())
}

#[cfg(not(unix))]
fn same_filesystem(_source: &Path, _destination_parent: &Path) -> Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    type MockRequestCount = std::sync::Arc<std::sync::atomic::AtomicUsize>;

    #[test]
    fn sampled_sha256_ranges_are_stable_disjoint_and_span_the_file() {
        let size = 6 * 1024 * 1024 * 1024_u64;
        let ranges = sampled_sha256_ranges(size);
        assert_eq!(ranges.len(), 100);
        assert_eq!(ranges, sampled_sha256_ranges(size));
        for (index, &(offset, length)) in ranges.iter().enumerate() {
            let index = u64::try_from(index).unwrap();
            let interval_start = size * index / SAMPLED_SHA256_SEGMENTS;
            let interval_end = size * (index + 1) / SAMPLED_SHA256_SEGMENTS;
            assert_eq!(length, SAMPLED_SHA256_SEGMENT_BYTES);
            assert!(offset >= interval_start);
            assert!(offset + length <= interval_end);
        }
        assert!(ranges
            .windows(2)
            .all(|pair| pair[0].0 + pair[0].1 <= pair[1].0));
        assert!(ranges[0].0 < size / 100);
        assert!(ranges[99].0 + ranges[99].1 > size * 99 / 100);
        assert_eq!(
            ranges.iter().map(|(_, length)| length).sum::<u64>(),
            100 * 1024 * 1024
        );
    }

    #[test]
    fn sampled_sha256_small_files_read_the_complete_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("small.mkv");
        std::fs::write(&path, b"complete small payload").unwrap();
        let before = std::fs::metadata(&path).unwrap();
        assert_eq!(sampled_sha256_ranges(before.len()), vec![(0, before.len())]);
        let original =
            stable_file_content_digest(&path, &before, ContentDigestScheme::SampledSha256100x1mV1)
                .unwrap();
        std::fs::write(&path, b"Complete small payload").unwrap();
        let after = std::fs::metadata(&path).unwrap();
        let changed =
            stable_file_content_digest(&path, &after, ContentDigestScheme::SampledSha256100x1mV1)
                .unwrap();
        assert_ne!(original, changed);
    }

    #[test]
    fn sampled_sha256_detects_changes_at_the_first_middle_and_last_sample() {
        use std::io::{Seek as _, Write as _};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.mkv");
        let size = SAMPLED_SHA256_FULL_FILE_MAX_BYTES + SAMPLED_SHA256_SEGMENTS;
        let mut file = File::create(&path).unwrap();
        file.set_len(size).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let baseline = stable_file_content_digest(
            &path,
            &metadata,
            ContentDigestScheme::SampledSha256100x1mV1,
        )
        .unwrap();
        let ranges = sampled_sha256_ranges(size);
        for index in [0_usize, 49, 99] {
            let offset = ranges[index].0 + ranges[index].1 / 2;
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&[u8::try_from(index + 1).unwrap()]).unwrap();
            file.sync_all().unwrap();
            let changed_metadata = std::fs::metadata(&path).unwrap();
            let changed = stable_file_content_digest(
                &path,
                &changed_metadata,
                ContentDigestScheme::SampledSha256100x1mV1,
            )
            .unwrap();
            assert_ne!(
                baseline, changed,
                "sample {index} did not affect the digest"
            );
        }
    }

    #[test]
    fn unsampled_change_is_rejected_by_frozen_metadata() {
        use std::io::{Seek as _, Write as _};

        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let path = source.join("large.mkv");
        let size = 200 * 1024 * 1024_u64;
        let file = File::create(&path).unwrap();
        file.set_len(size).unwrap();
        let frozen = capture_source_cleanup_manifest_metadata(&source).unwrap();
        let ranges = sampled_sha256_ranges(size);
        let gap = ranges[0].0 + ranges[0].1;
        assert!(gap < ranges[1].0);
        let replacement = source.join("replacement.tmp");
        let mut replacement_file = File::create(&replacement).unwrap();
        replacement_file.set_len(size).unwrap();
        replacement_file.seek(SeekFrom::Start(gap)).unwrap();
        replacement_file
            .write_all(b"changed outside every sample")
            .unwrap();
        replacement_file.sync_all().unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let current = capture_source_cleanup_manifest_metadata(&source).unwrap();
        assert!(!source_cleanup_manifest_metadata_matches(&current, &frozen));
    }

    #[test]
    fn missing_digest_scheme_is_recognized_but_full_verification_is_retired() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy.mkv");
        std::fs::write(&path, b"legacy full hash").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let mut identity = source_path_identity(Path::new("legacy.mkv"), &metadata);
        identity.content_sha256 = Some(format!(
            "{:x}",
            Sha256::digest(std::fs::read(&path).unwrap())
        ));
        let mut encoded = serde_json::to_value(&identity).unwrap();
        encoded
            .as_object_mut()
            .unwrap()
            .remove("content_digest_scheme");
        let decoded: SourcePathIdentity = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.content_digest_scheme, None);
        let error = file_content_matches_identity(&path, &metadata, &decoded).unwrap_err();
        assert!(error.to_string().contains("full_sha256_v1"));
        assert!(error.to_string().contains("retired"));
    }

    #[test]
    fn new_cleanup_identity_persists_the_sampled_scheme() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();

        let cleanup = capture_source_cleanup_manifest(&source).unwrap();

        assert_eq!(
            cleanup.file_identities[0].content_digest_scheme,
            Some(ContentDigestScheme::SampledSha256100x1mV1)
        );
        assert!(serde_json::to_string(&cleanup)
            .unwrap()
            .contains("sampled_sha256_100x1m_v1"));
        assert!(ensure_cleanup_uses_retired_full_sha256(&cleanup).is_err());

        let mut legacy = cleanup.clone();
        for identity in &mut legacy.file_identities {
            identity.content_digest_scheme = None;
        }
        ensure_cleanup_uses_retired_full_sha256(&legacy).unwrap();
    }

    #[test]
    fn layout_v2_never_regenerates_a_missing_source_baseline() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, _, _, _) = local_test_job(&root, "optimized");
        job.layout_version = 2;
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot.source_cleanup_manifest = None;
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();

        let error = persist_local_cleanup_manifest(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("refusing to regenerate"));
    }

    #[tokio::test]
    async fn offline_rebuild_replaces_cancelled_full_job_with_sampled_new_identity() {
        use std::io::{Read as _, Write as _};

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"payload").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot.publish_protocol = ArchivePublishProtocol::IncompleteRenameV2;
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(snapshot.library.workspace_root()).unwrap());
        let LibraryBackend::Local { root, .. } = &snapshot.library.backend else {
            panic!("expected local library")
        };
        let mut legacy = capture_local_cleanup_manifest(&source, root).unwrap();
        for identity in &mut legacy.file_identities {
            identity.content_digest_scheme = None;
        }
        snapshot.source_cleanup_manifest = Some(legacy);
        job.layout_version = 2;
        job.staging = snapshot
            .library
            .workspace_root()
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();
        assert!(state.cancel_archive_job(&job.hash).unwrap());
        config.archive.enabled = false;
        config.rules.min_file_size_mb = 0;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let hash = job.hash.clone();
        let source_text = source.display().to_string();
        let server = std::thread::spawn(move || {
            for request_index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let read = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let body = if request.contains("/api/v2/torrents/files") {
                    "[{\"index\":0,\"name\":\"source/video.mkv\",\"size\":7,\"priority\":1,\"progress\":1.0}]".to_string()
                } else {
                    assert!(request.contains("/api/v2/torrents/info"), "{request}");
                    serde_json::json!([{
                        "hash": hash,
                        "name": "sampled rebuild",
                        "progress": 1.0,
                        "amount_left": 0,
                        "ratio": 1.0,
                        "state": "stoppedUP",
                        "content_path": source_text,
                        "tags": "qb-manager"
                    }])
                    .to_string()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
                assert!(request_index < 3);
            }
        });
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let rebuilt = rebuild_cancelled_planned_fingerprints(
            &config,
            &state,
            &mut client,
            &[job.hash.clone()],
        )
        .await
        .unwrap();
        server.join().unwrap();

        assert_eq!(rebuilt.len(), 1);
        assert_ne!(rebuilt[0].new_job_id, job.id);
        let current = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(current.state, ArchiveJobState::Planned.as_str());
        assert_eq!(current.id, rebuilt[0].new_job_id);
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&current.target_snapshot_json).unwrap();
        assert!(snapshot
            .source_cleanup_manifest
            .unwrap()
            .file_identities
            .iter()
            .all(|identity| {
                identity.content_digest_scheme == Some(ContentDigestScheme::SampledSha256100x1mV1)
            }));
    }

    fn spawn_qb_presence_sequence(
        hash: String,
        content_path: String,
        presence: Vec<bool>,
    ) -> (String, MockRequestCount, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let captured = count.clone();
        let server = std::thread::spawn(move || {
            for present in presence {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock qB accept failed: {error}"),
                    }
                };
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                captured.fetch_add(1, Ordering::SeqCst);
                let body = if present {
                    serde_json::json!([{
                        "hash": hash.clone(),
                        "name": "re-added",
                        "progress": 1.0,
                        "amount_left": 0,
                        "ratio": 1.0,
                        "state": "uploading",
                        "content_path": content_path.clone(),
                        "tags": "qb-manager"
                    }])
                    .to_string()
                } else {
                    "[]".to_string()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        (endpoint, count, server)
    }

    #[test]
    fn rejects_parent_components_in_manifest() {
        let root = Path::new("/tmp/root");
        assert!(manifest_path(root, "../escape.mkv").is_none());
        assert!(manifest_path(root, "/absolute.mkv").is_none());
        assert_eq!(
            manifest_path(root, "root/video.mkv").unwrap(),
            root.join("video.mkv")
        );
    }

    #[test]
    fn exact_component_never_returns_dot_or_unsafe_separators() {
        assert_eq!(safe_component_without_hash("../"), "archive");
        assert_eq!(safe_component_without_hash("A/B"), "A_B");
    }

    #[test]
    fn exact_component_is_ext4_safe_and_reserves_conflict_suffix() {
        let value = "影".repeat(200);
        let component = safe_component_without_hash(&value);

        assert!(component.len() <= EXT4_COMPONENT_MAX_BYTES - 5);
        assert!(!component.contains("abcdef"));
        assert!(std::str::from_utf8(component.as_bytes()).is_ok());
    }

    #[test]
    fn download_root_file_uses_exact_media_code_wrapper() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, _, _, _, _, _) = local_test_job(&root, "planned");
        config.paths.path_map.push(crate::config::PathMapEntry {
            from: PathBuf::from("/downloads"),
            to: config.paths.download_dir.clone(),
        });
        let source = config.paths.download_dir.join("hhd800.com@LULU-277.mp4");
        std::fs::write(&source, b"media").unwrap();
        let mapped = config
            .validate_download_path(Path::new("/downloads/hhd800.com@LULU-277.mp4"))
            .unwrap();
        let torrent = Torrent {
            hash: "9b464bb4e84e6d257629922bc1e433f3d3caaff4".to_string(),
            name: "+++ [FHD] LULU-277 a very long torrent title".to_string(),
            ..Torrent::default()
        };

        assert_eq!(mapped, source);
        assert_eq!(
            destination_name(&config, &torrent, &mapped).unwrap(),
            "LULU-277"
        );
    }

    #[test]
    fn download_root_file_falls_back_to_its_stem_without_hash() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, _, _, _) = local_test_job(&root, "planned");
        let source = config.paths.download_dir.join("Vacation Movie.mp4");
        std::fs::write(&source, b"media").unwrap();
        let torrent = Torrent {
            hash: "a".repeat(40),
            name: "A title without a media code".to_string(),
            ..Torrent::default()
        };

        assert_eq!(
            destination_name(&config, &torrent, &source).unwrap(),
            "Vacation Movie"
        );
    }

    #[test]
    fn nested_file_and_directory_use_the_same_exact_code_naming_as_bare_files() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, directory, _, _) = local_test_job(&root, "planned");
        let nested_root = config.paths.download_dir.join("existing-wrapper");
        std::fs::create_dir(&nested_root).unwrap();
        let nested_file = nested_root.join("LULU-277.mp4");
        std::fs::write(&nested_file, b"media").unwrap();
        let torrent = Torrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "+++ [FHD] LULU-277 existing torrent title".to_string(),
            ..Torrent::default()
        };

        assert_eq!(
            destination_name(&config, &torrent, &nested_file).unwrap(),
            "LULU-277"
        );
        assert_eq!(
            destination_name(&config, &torrent, &directory).unwrap(),
            "LULU-277"
        );
    }

    #[test]
    fn directory_without_a_code_uses_its_name_without_a_hash_suffix() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, directory, _, _) = local_test_job(&root, "planned");
        let torrent = Torrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "A title without a media code".to_string(),
            ..Torrent::default()
        };

        assert_eq!(
            destination_name(&config, &torrent, &directory).unwrap(),
            directory.file_name().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn exact_media_code_wrapper_obeys_existing_conflict_policy() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, _, _, _, _, _) = local_test_job(&root, "planned");
        let library = root.path().join("library");
        std::fs::create_dir(library.join("LULU-277")).unwrap();

        let error = choose_destination(&config, &library, "LULU-277").unwrap_err();
        assert!(error.to_string().contains("destination already exists"));

        config.archive.conflict_policy = ConflictPolicy::Suffix;
        assert_eq!(
            choose_destination(&config, &library, "LULU-277").unwrap(),
            library.join("LULU-277-1")
        );
    }

    #[test]
    fn destination_selector_applies_fail_and_suffix_to_sqlite_reservation_collisions() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, _, job, _, _, _) = local_test_job(&root, "planned");
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let library_root = snapshot.library.root().to_path_buf();

        let error = select_and_reserve_library_destination(
            &config,
            &snapshot.library,
            job.catalog_revision,
            &library_root,
            "LULU-277",
            |_| Ok(DestinationReservationAttempt::<()>::Collision),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("reserved by another unfinished job"));

        config.archive.conflict_policy = ConflictPolicy::Suffix;
        let mut attempts = 0;
        let (destination, ()) = select_and_reserve_library_destination(
            &config,
            &snapshot.library,
            job.catalog_revision,
            &library_root,
            "LULU-277",
            |_| {
                attempts += 1;
                if attempts == 1 {
                    Ok(DestinationReservationAttempt::Collision)
                } else {
                    Ok(DestinationReservationAttempt::Accepted(()))
                }
            },
        )
        .unwrap();
        assert_eq!(destination, library_root.join("LULU-277-1"));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn rclone_reservation_key_uses_remote_namespace_not_mount_alias() {
        let first = Library {
            id: "cloud-one".to_string(),
            name: "Cloud one".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 1800,
            backend: LibraryBackend::RcloneMount {
                mount_path: PathBuf::from("/mnt/cloud-one"),
                remote_root: "Google:Media/".to_string(),
                workspace_root: PathBuf::from("/workspace/cloud-one"),
                remote_workspace_root: "Google:Workspace/cloud-one".to_string(),
                rclone_config: PathBuf::from("/etc/rclone.conf"),
                rclone_binary: PathBuf::from("/usr/bin/rclone"),
                transfers: 1,
                checkers: 1,
                multi_thread_streams: 1,
            },
        };
        let mut second = first.clone();
        second.id = "cloud-two".to_string();
        if let LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            ..
        } = &mut second.backend
        {
            *mount_path = PathBuf::from("/mnt/cloud-two");
            *remote_root = "Google:Media".to_string();
        }

        let first_key =
            archive_destination_reservation_key(&first, Path::new("/mnt/cloud-one/LULU-277"))
                .unwrap();
        let second_key =
            archive_destination_reservation_key(&second, Path::new("/mnt/cloud-two/LULU-277"))
                .unwrap();
        let suffix_key =
            archive_destination_reservation_key(&second, Path::new("/mnt/cloud-two/LULU-277-1"))
                .unwrap();

        assert_eq!(first_key, second_key);
        assert_ne!(first_key, suffix_key);
    }

    #[test]
    fn local_planned_conflict_is_resuffixed_before_detach_without_touching_existing_media() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        config.archive.conflict_policy = ConflictPolicy::Suffix;
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let library_root = snapshot.library.root().to_path_buf();
        let occupied = library_root.join("LULU-277");
        std::fs::create_dir(&occupied).unwrap();
        std::fs::write(occupied.join("existing.mkv"), b"existing").unwrap();
        job.destination = occupied.to_string_lossy().into_owned();
        job.staging = snapshot
            .library
            .workspace_root()
            .join(&job.id)
            .join("payload")
            .to_string_lossy()
            .into_owned();
        job.layout_version = 2;
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, &library_root).unwrap());
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(snapshot.library.workspace_root()).unwrap());
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();
        let torrent = Torrent {
            hash: job.hash.clone(),
            name: "LULU-277".to_string(),
            content_path: source.to_string_lossy().into_owned(),
            ..Torrent::default()
        };

        ensure_planned_destination_available(
            &config,
            &state,
            &torrent,
            &snapshot.library,
            job.catalog_revision,
            &job.catalog_digest.clone(),
            &job.route_source.clone(),
            &mut job,
        )
        .unwrap();

        assert_eq!(Path::new(&job.destination), library_root.join("LULU-277-1"));
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().destination,
            job.destination
        );
        assert_eq!(
            std::fs::read(occupied.join("existing.mkv")).unwrap(),
            b"existing"
        );
        assert!(source.is_dir());
    }

    #[test]
    fn single_file_source_cannot_collide_with_the_internal_marker_name() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join(LOCAL_MARKER_NAME);
        std::fs::write(&source, b"media").unwrap();

        let error = ensure_source_marker_name_is_free(&source).unwrap_err();

        assert!(error.to_string().contains("reserved marker name"));
        assert_eq!(std::fs::read(&source).unwrap(), b"media");
    }

    #[test]
    fn local_marker_rejects_manifest_over_16_mib() {
        let entry = LocalLayoutEntry {
            relative_path_hex: "61".repeat(64),
            size: 1,
        };
        let marker = LocalArchiveMarker {
            version: LOCAL_MARKER_VERSION_V2,
            workspace_transfer_protocol: WorkspaceTransferProtocol::CopyV1,
            job_id: "jobtest".to_string(),
            torrent_hash: "a".repeat(40),
            library_id: "legacy-local".to_string(),
            catalog_revision: 0,
            destination_relative: PathBuf::from("movie"),
            manifest_sha256: "b".repeat(64),
            source_cleanup_sha256: "d".repeat(64),
            payload: LocalLayoutSummary {
                digest_sha256: "c".repeat(64),
                file_count: 130_000,
                total_bytes: 130_000,
                files: vec![entry; 130_000],
                directories: Vec::new(),
            },
        };

        let error = encode_local_marker(&marker).unwrap_err();

        assert!(error.to_string().contains("16 MiB"));
    }

    #[test]
    fn same_filesystem_preflight_reserves_both_marker_copies() {
        assert_eq!(
            same_filesystem_marker_reserve(MAX_LOCAL_MARKER_BYTES),
            2 * MAX_LOCAL_MARKER_BYTES + LOCAL_METADATA_RESERVE
        );
        assert_eq!(same_filesystem_marker_reserve(u64::MAX), u64::MAX);
    }

    #[test]
    fn same_filesystem_transfer_commits_atomically() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        attach_cleanup_manifest(&mut job, &source);

        state.create_archive_job(&job).unwrap();
        reconcile_job(&config, &state, &job).unwrap();

        assert!(!source.exists());
        assert!(!staging.exists());
        assert_eq!(
            std::fs::read(destination.join("video.mkv")).unwrap(),
            b"payload"
        );
        assert!(destination.join(LOCAL_MARKER_NAME).is_file());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
    }

    #[test]
    fn same_filesystem_transfer_rejects_replacement_after_optimized_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let replacement = source.join("replacement.tmp");
        std::fs::write(&replacement, b"new-bytes").unwrap();
        std::fs::rename(&replacement, &video).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("identity changed"), "{error:#}");
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
        assert!(!destination.exists());
        assert!(!staging.exists());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Optimized.as_str()
        );
    }

    #[test]
    fn transfer_refuses_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        std::fs::create_dir(&destination).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("marker"));
        assert!(source.exists());
    }

    #[test]
    fn tree_layout_detects_equal_size_but_different_content_shape() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("left");
        let right = root.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        std::fs::write(left.join("a.mkv"), b"1234").unwrap();
        std::fs::write(right.join("b.mkv"), b"1234").unwrap();
        let left_layout = tree_layout(&left).unwrap();
        let right_layout = tree_layout(&right).unwrap();
        assert_ne!(left_layout, right_layout);
        assert_eq!(
            left_layout.iter().map(|(_, size)| size).sum::<u64>(),
            right_layout.iter().map(|(_, size)| size).sum::<u64>()
        );
    }

    #[test]
    fn rclone_layout_manifest_does_not_replace_the_cleanup_identity_binding() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("video.mkv"), b"same-layout").unwrap();
        let original = capture_source_cleanup_manifest(&source).unwrap();
        let mut different_identity = original.clone();
        different_identity.root_identity.canonical_path = root.path().join("replacement-source");

        // Layout/count/size alone cannot distinguish a replaced source tree. The separate cleanup
        // digest can, and is what the rclone claim/completion markers bind to.
        assert_eq!(
            rclone_manifest_from_cleanup(&original).unwrap(),
            rclone_manifest_from_cleanup(&different_identity).unwrap()
        );
        assert_ne!(
            source_cleanup_digest(&original).unwrap(),
            source_cleanup_digest(&different_identity).unwrap()
        );
    }

    #[test]
    fn local_write_probe_is_clean_and_non_destructive() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let library = Library {
            id: "local-main".to_string(),
            name: "Local".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 1800,
            backend: LibraryBackend::Local {
                root: root.path().to_path_buf(),
                workspace_root: workspace.path().to_path_buf(),
            },
        };
        verify_target_writable(&library, 1, "job-test").unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn same_device_workspace_selects_hardlink_without_leaving_probe_entries() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.mkv");
        let workspace = root.path().join("workspace");
        std::fs::write(&source, b"media").unwrap();
        std::fs::create_dir(&workspace).unwrap();

        assert_eq!(
            select_workspace_transfer_protocol(&source, &workspace).unwrap(),
            WorkspaceTransferProtocol::HardlinkCowV1
        );
        assert_eq!(std::fs::read_dir(&workspace).unwrap().count(), 0);
        assert_eq!(std::fs::read(&source).unwrap(), b"media");
    }

    #[test]
    fn hardlink_cow_marker_cleanup_recovers_only_an_empty_terminal_job_directory() {
        let root = tempfile::tempdir().unwrap();
        let (_, _, job, source, _, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"media").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let workspace_job = snapshot.library.workspace_root().join(&job.id);
        std::fs::create_dir(&workspace_job).unwrap();

        // This is the exact shape left by a crash after unlinking and syncing the COW marker.
        remove_matching_cow_marker(&job, &snapshot, &cleanup, &workspace_job).unwrap();

        std::fs::write(workspace_job.join("unexpected"), b"do-not-remove").unwrap();
        let error =
            remove_matching_cow_marker(&job, &snapshot, &cleanup, &workspace_job).unwrap_err();
        assert!(error.to_string().contains("has no COW marker"));
        assert_eq!(
            std::fs::read(workspace_job.join("unexpected")).unwrap(),
            b"do-not-remove"
        );
    }

    #[test]
    fn layout_v2_optimizes_in_workspace_and_only_publishes_final_payload() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        let LibraryBackend::Local {
            root: media_root, ..
        } = &snapshot.library.backend
        else {
            panic!("expected local test library");
        };
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, media_root).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(optimized.state, ArchiveJobState::Optimized.as_str());
        let activity = state.archive_activities(10).unwrap().pop().unwrap();
        assert_eq!(activity.operation, "local_publish");
        assert_eq!(activity.status, "queued");
        let optimization_events = state.archive_events(Some(&job.hash), 32).unwrap();
        assert!(optimization_events
            .iter()
            .any(|event| event.operation == "workspace_verify"));
        assert!(optimization_events
            .iter()
            .any(|event| event.operation == "small_file_cleanup"));
        assert!(source.join("video.mkv").is_file());
        let source_video = source.join("video.mkv");
        let workspace_video = Path::new(&optimized.staging).join("video.mkv");
        assert!(workspace_video.is_file());
        assert_eq!(
            metadata_device_inode(&std::fs::symlink_metadata(&source_video).unwrap()),
            metadata_device_inode(&std::fs::symlink_metadata(&workspace_video).unwrap())
        );
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&optimized.target_snapshot_json).unwrap();
        let cow_marker = read_optional_cow_marker(
            &workspace_cow_marker_path(&workspace_root.join(&job.id)).unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cow_marker.phase, WorkspaceCowPhase::Complete);
        assert_eq!(
            snapshot.workspace_transfer_protocol,
            WorkspaceTransferProtocol::HardlinkCowV1
        );
        assert!(!destination.exists());
        assert_eq!(
            std::fs::read_dir(root.path().join("library"))
                .unwrap()
                .count(),
            0
        );

        reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap();
        let committed = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(committed.state, ArchiveJobState::Committed.as_str());
        assert!(destination.join("video.mkv").is_file());
        assert!(source.join("video.mkv").is_file());
        assert_eq!(
            metadata_device_inode(&std::fs::symlink_metadata(source.join("video.mkv")).unwrap()),
            metadata_device_inode(
                &std::fs::symlink_metadata(destination.join("video.mkv")).unwrap()
            )
        );
        assert!(!Path::new(&committed.staging).exists());

        assert!(state
            .transition_archive_state(
                &job.hash,
                ArchiveJobState::Committed,
                ArchiveJobState::Cleaning,
            )
            .unwrap());
        let cleaning = state.archive_job(&job.hash).unwrap().unwrap();
        reconcile_local_job(
            &config,
            &state,
            &cleaning,
            FilesystemPhaseMode::CleanupAuthorized,
        )
        .unwrap();
        assert!(!source.exists());
        assert!(!workspace_root.join(&job.id).exists());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
        assert!(state.archive_activities(10).unwrap().is_empty());
        let completed_events = state.archive_events(Some(&job.hash), 64).unwrap();
        for operation in [
            "local_publish",
            "local_verify",
            "source_cleanup",
            "workspace_cleanup",
            "complete",
        ] {
            assert!(
                completed_events
                    .iter()
                    .any(|event| event.operation == operation),
                "missing {operation} telemetry event"
            );
        }
    }

    #[test]
    fn hardlink_workspace_recovers_an_owned_partial_materialization() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, _, _) = local_test_job(&root, "detached");
        std::fs::write(source.join("one.mkv"), b"one").unwrap();
        std::fs::write(source.join("two.mkv"), b"two").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        let cleanup = capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap();
        snapshot.source_cleanup_manifest = Some(cleanup.clone());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        let workspace_job = workspace_root.join(&job.id);
        let payload = workspace_job.join("payload");
        std::fs::create_dir(&workspace_job).unwrap();
        write_cow_marker_atomic(
            &workspace_cow_marker_path(&workspace_job).unwrap(),
            &expected_building_cow_marker(&job, &cleanup).unwrap(),
        )
        .unwrap();
        std::fs::create_dir(&payload).unwrap();
        hardlink_regular_file(&source.join("one.mkv"), &payload.join("one.mkv")).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();

        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(optimized.state, ArchiveJobState::Optimized.as_str());
        for name in ["one.mkv", "two.mkv"] {
            assert_eq!(
                metadata_device_inode(&std::fs::symlink_metadata(source.join(name)).unwrap()),
                metadata_device_inode(&std::fs::symlink_metadata(payload.join(name)).unwrap())
            );
        }
        let marker = read_optional_cow_marker(&workspace_cow_marker_path(&workspace_job).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(marker.phase, WorkspaceCowPhase::Complete);
    }

    #[cfg(unix)]
    #[test]
    fn hardlink_publish_defers_file_permissions_until_source_is_removed() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"complete").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o3750)).unwrap();
        std::fs::set_permissions(&video, std::fs::Permissions::from_mode(0o6754)).unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(std::fs::metadata(&video).unwrap().mode() & 0o7777, 0o6754);
        reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(destination.join("video.mkv"))
                .unwrap()
                .mode()
                & 0o7777,
            0o6754
        );
        assert_eq!(
            std::fs::metadata(&destination).unwrap().mode() & 0o7777,
            0o700
        );
        assert!(state
            .transition_archive_state(
                &job.hash,
                ArchiveJobState::Committed,
                ArchiveJobState::Cleaning,
            )
            .unwrap());
        let cleaning = state.archive_job(&job.hash).unwrap().unwrap();
        reconcile_local_job(
            &config,
            &state,
            &cleaning,
            FilesystemPhaseMode::CleanupAuthorized,
        )
        .unwrap();

        assert!(!source.exists());
        assert_eq!(
            std::fs::metadata(destination.join("video.mkv"))
                .unwrap()
                .mode()
                & 0o7777,
            0o754
        );
        assert_eq!(
            std::fs::metadata(&destination).unwrap().mode() & 0o7777,
            0o750
        );
    }

    #[cfg(unix)]
    #[test]
    fn hardlink_post_link_metadata_rejects_external_mode_change_before_publish() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"complete").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();
        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        std::fs::set_permissions(&video, std::fs::Permissions::from_mode(0o600)).unwrap();

        let error = reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap_err();

        assert!(error.to_string().contains("source identity"));
        assert!(video.exists());
        assert!(!destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn layout_v2_publish_preserves_sanitized_modes() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        assert_eq!(sanitized_publish_mode(0, false), 0o400);
        assert_eq!(sanitized_publish_mode(0, true), 0o500);
        assert_eq!(sanitized_publish_mode(0o6754, false), 0o754);
        assert_eq!(sanitized_publish_mode(0o3771, true), 0o771);

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        let nested = source.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let video = nested.join("video.mkv");
        std::fs::write(&video, b"complete").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o3750)).unwrap();
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o3771)).unwrap();
        std::fs::set_permissions(&video, std::fs::Permissions::from_mode(0o6754)).unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap();

        assert_eq!(
            std::fs::metadata(&destination).unwrap().mode() & 0o7777,
            0o750
        );
        assert_eq!(
            std::fs::metadata(destination.join("nested"))
                .unwrap()
                .mode()
                & 0o7777,
            0o771
        );
        assert_eq!(
            std::fs::metadata(destination.join("nested/video.mkv"))
                .unwrap()
                .mode()
                & 0o7777,
            0o754
        );
    }

    #[test]
    fn retry_failure_is_exposed_as_durable_activity_and_event() {
        let root = tempfile::tempdir().unwrap();
        let (_, state, job, _, _, _) = local_test_job(&root, "detached");
        state.create_archive_job(&job).unwrap();

        schedule_reconciliation_retry(
            &state,
            &job,
            &anyhow::anyhow!("workspace unavailable"),
            "archive_worker",
        );

        let persisted = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(
            persisted.last_error.as_deref(),
            Some("workspace unavailable")
        );
        assert!(persisted.next_attempt > 0);
        let activity = state.archive_activities(10).unwrap().pop().unwrap();
        assert_eq!(activity.operation, "retry_wait");
        assert_eq!(activity.status, "retry_wait");
        assert!(activity
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("archive_worker failed")));
        let events = state.archive_events(Some(&job.hash), 10).unwrap();
        assert!(events.iter().any(|event| {
            event.operation == "retry_wait"
                && event.level == "error"
                && event.message.contains("workspace unavailable")
        }));
    }

    #[test]
    fn telemetry_validation_failure_does_not_change_archive_state() {
        let root = tempfile::tempdir().unwrap();
        let (_, state, job, _, _, _) = local_test_job(&root, "detached");
        state.create_archive_job(&job).unwrap();

        report_archive_activity(
            &state,
            &job,
            "INVALID OPERATION",
            "running",
            Some("must be ignored"),
            None,
            None,
        );
        record_archive_event(&state, &job, "INVALID OPERATION", "info", "must be ignored");

        assert!(state.archive_activities(10).unwrap().is_empty());
        assert!(state
            .archive_events(Some(&job.hash), 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Detached.as_str()
        );
    }

    #[test]
    fn faststart_summary_exposes_scan_remux_and_file_failure_details() {
        let root = tempfile::tempdir().unwrap();
        let (_, state, job, source, _, _) = local_test_job(&root, "detached");
        state.create_archive_job(&job).unwrap();
        let failed_path = source.join("broken.mp4");
        let summary = FaststartSummary {
            total: 2,
            skipped: 0,
            remuxed: 1,
            failed: 1,
            results: vec![
                crate::faststart::FileResult {
                    path: source.join("ok.mp4"),
                    action: FaststartAction::Remuxed,
                    detail: "remuxed".to_string(),
                },
                crate::faststart::FileResult {
                    path: failed_path.clone(),
                    action: FaststartAction::Failed,
                    detail: "ffmpeg failed".to_string(),
                },
            ],
        };

        report_faststart_summary(&state, &job, &summary);

        let activity = state.archive_activities(10).unwrap().pop().unwrap();
        assert_eq!(activity.operation, "faststart_remux");
        assert_eq!(
            activity.progress,
            Some(ArchiveProgress {
                current: 2,
                total: 2,
                unit: "files".to_string(),
            })
        );
        assert_eq!(
            activity.current_item.as_deref(),
            Some(failed_path.to_string_lossy().as_ref())
        );
        let events = state.archive_events(Some(&job.hash), 10).unwrap();
        assert!(events
            .iter()
            .any(|event| event.operation == "faststart_scan"));
        assert!(events.iter().any(|event| {
            event.operation == "faststart_remux"
                && event.level == "error"
                && event.message.contains("ffmpeg failed")
        }));
    }

    #[test]
    fn layout_v2_rclone_preparation_keeps_mount_and_source_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, _, _) = local_test_job(&root, "detached");
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        let mount_path = root.path().join("library");
        let workspace_root = root.path().join("workspace");
        let library = Library {
            id: "cloud-main".to_string(),
            name: "Cloud".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 3600,
            backend: LibraryBackend::RcloneMount {
                mount_path: mount_path.clone(),
                remote_root: "cloud:media".to_string(),
                workspace_root: workspace_root.clone(),
                remote_workspace_root: "cloud:qb-manager-archive/cloud-main".to_string(),
                rclone_config: root.path().join("rclone.conf"),
                rclone_binary: root.path().join("rclone"),
                transfers: 1,
                checkers: 2,
                multi_thread_streams: 1,
            },
        };
        let snapshot = ArchiveTargetSnapshot {
            library,
            publish_protocol: ArchivePublishProtocol::CopyMarkerV1,
            workspace_transfer_protocol: WorkspaceTransferProtocol::HardlinkCowV1,
            rclone_manifest: None,
            source_cleanup_manifest: Some(capture_source_cleanup_manifest(&source).unwrap()),
            local_root_identity: None,
            workspace_root_identity: Some(current_local_root_identity(&workspace_root).unwrap()),
        };
        job.library_id = "cloud-main".to_string();
        job.library_kind = "rclone_mount".to_string();
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(optimized.state, ArchiveJobState::Optimized.as_str());
        assert_eq!(
            archive_publish_protocol(&optimized).unwrap(),
            ArchivePublishProtocol::IncompleteRenameV2
        );
        assert!(source.join("video.mkv").is_file());
        let workspace_video = Path::new(&optimized.staging).join("video.mkv");
        assert!(workspace_video.is_file());
        assert_eq!(
            metadata_device_inode(&std::fs::symlink_metadata(source.join("video.mkv")).unwrap()),
            metadata_device_inode(&std::fs::symlink_metadata(workspace_video).unwrap())
        );
        assert_eq!(std::fs::read_dir(&mount_path).unwrap().count(), 0);

        let mut legacy_snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&optimized.target_snapshot_json).unwrap();
        legacy_snapshot.publish_protocol = ArchivePublishProtocol::CopyMarkerV1;
        assert!(state
            .update_archive_target_snapshot_if_state(
                &optimized.hash,
                ArchiveJobState::Optimized,
                &serde_json::to_string(&legacy_snapshot).unwrap(),
            )
            .unwrap());
        let legacy = state.archive_job(&optimized.hash).unwrap().unwrap();
        let error = reconcile_job_phase(
            &config,
            &state,
            &legacy,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap_err();
        assert!(error.to_string().contains("copy_marker_v1"));
        assert_eq!(
            state.archive_job(&legacy.hash).unwrap().unwrap().state,
            ArchiveJobState::NeedsAttention.as_str()
        );
        assert_eq!(std::fs::read_dir(&mount_path).unwrap().count(), 0);
    }

    #[test]
    fn missing_snapshot_protocol_deserializes_as_legacy_copy_marker() {
        let root = tempfile::tempdir().unwrap();
        let (_, _, job, _, _, _) = local_test_job(&root, "planned");
        let mut value: serde_json::Value = serde_json::from_str(&job.target_snapshot_json).unwrap();
        value.as_object_mut().unwrap().remove("publish_protocol");
        value
            .as_object_mut()
            .unwrap()
            .remove("workspace_transfer_protocol");
        let snapshot: ArchiveTargetSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(
            snapshot.publish_protocol,
            ArchivePublishProtocol::CopyMarkerV1
        );
        assert_eq!(
            snapshot.workspace_transfer_protocol,
            WorkspaceTransferProtocol::CopyV1
        );
    }

    #[test]
    fn reconciliation_rebuilds_job_owned_partial_staging() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        std::fs::write(staging.join("video.mkv"), b"partial").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let paths = validated_local_job_paths(&config, &job).unwrap();
        let marker =
            expected_local_marker(&job, &paths, local_layout_summary(&source, false).unwrap())
                .unwrap();
        write_marker_create_new(&paths.claim, &marker).unwrap();
        write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), &marker).unwrap();
        state.create_archive_job(&job).unwrap();

        reconcile_job(&config, &state, &job).unwrap();

        assert!(!source.exists());
        assert!(!staging.exists());
        assert_eq!(
            std::fs::read(destination.join("video.mkv")).unwrap(),
            b"complete"
        );
    }

    #[test]
    fn reconciliation_refuses_unverified_staging_when_source_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let paths = validated_local_job_paths(&config, &job).unwrap();
        let marker =
            expected_local_marker(&job, &paths, local_layout_summary(&source, false).unwrap())
                .unwrap();
        std::fs::create_dir(&staging).unwrap();
        write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), &marker).unwrap();
        std::fs::write(staging.join("video.mkv"), b"partial").unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("source is missing"));
        assert!(staging.exists());
        assert!(!destination.exists());
    }

    #[test]
    fn same_filesystem_recovery_rejects_same_layout_staging_with_wrong_identity() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"old-bytes").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let paths = validated_local_job_paths(&config, &job).unwrap();
        let marker =
            expected_local_marker(&job, &paths, local_layout_summary(&source, false).unwrap())
                .unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("video.mkv"), b"new-bytes").unwrap();
        write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), &marker).unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("identity"), "{error:#}");
        assert!(staging.join("video.mkv").is_file());
        assert!(!destination.exists());
    }

    #[test]
    fn cleaning_recovery_removes_only_remaining_manifest_entries() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("first.mkv"), b"first").unwrap();
        std::fs::write(source.join("second.mkv"), b"second").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        std::fs::remove_file(source.join("first.mkv")).unwrap();
        state.create_archive_job(&job).unwrap();

        reconcile_job(&config, &state, &job).unwrap();

        assert!(!source.exists());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
    }

    #[test]
    fn cleaning_recovery_preserves_new_source_directory() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        std::fs::create_dir(source.join("new-empty-directory")).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("new directory"));
        assert!(source.join("video.mkv").exists());
        assert!(source.join("new-empty-directory").exists());
    }

    #[cfg(unix)]
    #[test]
    fn small_file_cleanup_refuses_symlink_and_preserves_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "optimized");
        let outside = root.path().join("outside.nfo");
        std::fs::write(&outside, b"keep-me").unwrap();
        symlink(&outside, source.join("small.nfo")).unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/small.nfo".to_string(),
                size: 7,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 7,
        };

        let error = cleanup_manifest_files(&config, &source, &manifest).unwrap_err();

        assert!(error.to_string().contains("special file"));
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep-me");
        assert!(fs::symlink_metadata(source.join("small.nfo"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn small_file_cleanup_preserves_a_path_whose_size_changed_after_detach() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "optimized");
        let sidecar = source.join("small.nfo");
        std::fs::write(&sidecar, b"replacement-is-larger").unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/small.nfo".to_string(),
                size: 3,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 3,
        };

        let error = cleanup_manifest_files(&config, &source, &manifest).unwrap_err();

        assert!(error.to_string().contains("changed size"));
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"replacement-is-larger");
    }

    #[test]
    fn workspace_cleanup_accepts_partial_small_file_at_its_frozen_actual_size() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, logical_source, _, _) = local_test_job(&root, "detached");
        let workspace = root.path().join("workspace-payload");
        std::fs::create_dir(&workspace).unwrap();
        let partial = workspace.join("partial.mp4");
        std::fs::write(&partial, b"partial-download").unwrap();
        let frozen_workspace = capture_source_cleanup_manifest(&workspace).unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/partial.mp4".to_string(),
                size: 13_890_047,
                priority: 0,
                progress: 0.059,
            }],
            total_bytes: 13_890_047,
        };

        let removed = cleanup_workspace_manifest_files(
            &config,
            &workspace,
            &logical_source,
            &manifest,
            &frozen_workspace,
        )
        .unwrap();

        assert_eq!(removed, 1);
        assert!(!partial.exists());
    }

    #[test]
    fn hardlinked_partial_small_file_cleanup_only_unlinks_the_workspace_entry() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, logical_source, _, _) = local_test_job(&root, "detached");
        let source_sidecar = logical_source.join("partial.mp4");
        std::fs::write(&source_sidecar, b"partial-download").unwrap();
        let workspace = root.path().join("workspace-payload");
        std::fs::create_dir(&workspace).unwrap();
        let workspace_sidecar = workspace.join("partial.mp4");
        hardlink_regular_file(&source_sidecar, &workspace_sidecar).unwrap();
        let frozen_workspace = capture_source_cleanup_manifest(&workspace).unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/partial.mp4".to_string(),
                size: 13_890_047,
                priority: 0,
                progress: 0.059,
            }],
            total_bytes: 13_890_047,
        };

        let removed = cleanup_workspace_manifest_files(
            &config,
            &workspace,
            &logical_source,
            &manifest,
            &frozen_workspace,
        )
        .unwrap();

        assert_eq!(removed, 1);
        assert!(!workspace_sidecar.exists());
        assert_eq!(std::fs::read(&source_sidecar).unwrap(), b"partial-download");
    }

    #[test]
    fn workspace_cleanup_rejects_same_size_replacement_after_verification() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, logical_source, _, _) = local_test_job(&root, "detached");
        let workspace = root.path().join("workspace-payload");
        std::fs::create_dir(&workspace).unwrap();
        let sidecar = workspace.join("small.nfo");
        std::fs::write(&sidecar, b"original").unwrap();
        let frozen_workspace = capture_source_cleanup_manifest(&workspace).unwrap();
        std::fs::remove_file(&sidecar).unwrap();
        std::fs::write(&sidecar, b"replaced").unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/small.nfo".to_string(),
                size: 8,
                priority: 0,
                progress: 0.0,
            }],
            total_bytes: 8,
        };

        let error = cleanup_workspace_manifest_files(
            &config,
            &workspace,
            &logical_source,
            &manifest,
            &frozen_workspace,
        )
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("changed after workspace verification"));
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"replaced");
    }

    #[test]
    fn local_cleaning_rejects_a_replaced_source_root_with_the_same_layout() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"same-size").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let original = source.with_file_name("source-original");
        std::fs::rename(&source, &original).unwrap();
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("video.mkv"), b"same-size").unwrap();
        let paths = validated_local_job_paths(&config, &job).unwrap();

        let error = remove_authorized_local_source(&config, &paths, &cleanup).unwrap_err();

        assert!(error.to_string().contains("root identity changed"));
        assert_eq!(
            std::fs::read(source.join("video.mkv")).unwrap(),
            b"same-size"
        );
        assert!(original.join("video.mkv").is_file());
    }

    #[test]
    fn local_cleaning_rejects_a_replaced_file_with_the_same_size() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "cleaning");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let replacement = source.join("replacement.tmp");
        std::fs::write(&replacement, b"new-bytes").unwrap();
        std::fs::rename(&replacement, &video).unwrap();
        let paths = validated_local_job_paths(&config, &job).unwrap();

        let error = remove_authorized_local_source(&config, &paths, &cleanup).unwrap_err();

        assert!(error.to_string().contains("file identity changed"));
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
    }

    #[cfg(unix)]
    #[test]
    fn local_cleaning_preserves_same_inode_same_size_in_place_mutation() {
        use std::io::{Seek, SeekFrom, Write as _};
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "cleaning");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        let mut cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let original_inode = std::fs::metadata(&video).unwrap().ino();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&video)
            .unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"new-bytes").unwrap();
        file.sync_all().unwrap();
        let current_metadata = std::fs::metadata(&video).unwrap();
        assert_eq!(current_metadata.ino(), original_inode);
        // Model a coarse-timestamp collision explicitly: even if every mutable metadata field
        // equals the frozen values, the durable content digest must still close the cleanup gate.
        let (mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, unix_mode) =
            metadata_unix_identity(&current_metadata);
        let frozen_file = cleanup.file_identities.first_mut().unwrap();
        frozen_file.mtime_sec = mtime_sec;
        frozen_file.mtime_nsec = mtime_nsec;
        frozen_file.ctime_sec = ctime_sec;
        frozen_file.ctime_nsec = ctime_nsec;
        frozen_file.unix_mode = unix_mode;
        assert!(metadata_matches_identity(&current_metadata, frozen_file));
        assert_ne!(
            frozen_file.content_sha256,
            capture_source_cleanup_manifest(&source)
                .unwrap()
                .file_identities[0]
                .content_sha256
        );
        let paths = validated_local_job_paths(&config, &job).unwrap();

        let error = remove_authorized_local_source(&config, &paths, &cleanup).unwrap_err();

        assert!(
            error.to_string().contains("file identity changed"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
    }

    #[cfg(unix)]
    #[test]
    fn workspace_verify_rejects_same_inode_same_size_source_mutation() {
        use std::io::{Seek, SeekFrom, Write as _};
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let (_config, _, mut job, source, destination, _) = local_test_job(&root, "detached");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        let cleanup = capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap();
        snapshot.source_cleanup_manifest = Some(cleanup.clone());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        let (_, workspace_job, payload) = validated_workspace_job_paths(&job, &snapshot).unwrap();
        std::fs::create_dir(&workspace_job).unwrap();
        std::fs::create_dir(&payload).unwrap();
        copy_to_existing_staging(&source, &payload).unwrap();
        let original_inode = std::fs::metadata(&video).unwrap().ino();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&video)
            .unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"new-bytes").unwrap();
        file.sync_all().unwrap();
        assert_eq!(std::fs::metadata(&video).unwrap().ino(), original_inode);

        let error = verify_frozen_source_after_workspace_copy(&job, &snapshot, &source, &cleanup)
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("changed during workspace transfer"));
        assert_eq!(
            std::fs::read(payload.join("video.mkv")).unwrap(),
            b"old-bytes"
        );
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
        assert!(!destination.exists());
    }

    #[test]
    fn cross_filesystem_copy_allows_nested_marker_filename() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(
            source.join("nested").join(LOCAL_MARKER_NAME),
            b"media-sidecar",
        )
        .unwrap();

        copy_tree_contents(&source, &destination).unwrap();

        assert_eq!(
            std::fs::read(destination.join("nested").join(LOCAL_MARKER_NAME)).unwrap(),
            b"media-sidecar"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_archive_rejects_symlink_source_and_destination_roots() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, &destination).unwrap();
        state.create_archive_job(&job).unwrap();
        assert!(reconcile_job(&config, &state, &job).is_err());

        std::fs::remove_file(&destination).unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        symlink(&outside, &source).unwrap();
        job.id = "jobtest2".to_string();
        job.hash = "b".repeat(40);
        job.destination = destination
            .parent()
            .unwrap()
            .join("movie-bbbbbbbbbbbbbbbb")
            .to_string_lossy()
            .into_owned();
        job.staging = root
            .path()
            .join("library/.qb-manager.part.jobtest2")
            .display()
            .to_string();
        state.create_archive_job(&job).unwrap();
        assert!(reconcile_job(&config, &state, &job).is_err());
    }

    #[test]
    fn reconciliation_isolates_manifest_failures_per_job_and_keeps_phase() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut first, _, _, _) = local_test_job(&root, "detached");
        first.manifest_json = "not-json".to_string();
        let mut second = first.clone();
        second.id = "jobsecond".to_string();
        second.hash = "b".repeat(40);
        second.destination = Path::new(&first.destination)
            .parent()
            .unwrap()
            .join("movie-bbbbbbbbbbbbbbbb")
            .to_string_lossy()
            .into_owned();
        state.create_archive_job(&first).unwrap();
        state.create_archive_job(&second).unwrap();

        assert_eq!(reconcile_pending(&config, &state).unwrap(), 0);

        for hash in [&first.hash, &second.hash] {
            let job = state.archive_job(hash).unwrap().unwrap();
            assert_eq!(job.state, ArchiveJobState::Detached.as_str());
            assert_eq!(job.attempts, 1);
            assert!(job.next_attempt > 0);
            assert!(job
                .last_error
                .as_deref()
                .unwrap_or_default()
                .contains("parse archive manifest"));
        }
    }

    #[test]
    fn rclone_cleaning_resumes_only_manifest_authorized_entries() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "cleaning");
        let nested = source.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(source.join("one.mkv"), b"one").unwrap();
        std::fs::write(nested.join("two.mkv"), b"two").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        std::fs::remove_file(source.join("one.mkv")).unwrap();

        remove_authorized_rclone_source(&config, &source, &cleanup).unwrap();

        assert!(!source.exists());
    }

    #[test]
    fn rclone_cleaning_rejects_a_new_empty_directory_before_deleting_files() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "cleaning");
        let payload = source.join("video.mkv");
        std::fs::write(&payload, b"payload").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let unexpected = source.join("added-after-cleaning-claim");
        std::fs::create_dir(&unexpected).unwrap();

        let error = remove_authorized_rclone_source(&config, &source, &cleanup).unwrap_err();

        assert!(error.to_string().contains("new directory"));
        assert!(payload.exists());
        assert!(unexpected.is_dir());
    }

    #[tokio::test]
    async fn detaching_recovery_uses_live_qb_presence_without_guessing_from_planned() {
        use std::io::{Read as _, Write as _};

        for present in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let hash = "a".repeat(40);
            let response_hash = hash.clone();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                let body = if present {
                    format!(
                        "[{{\"hash\":\"{response_hash}\",\"name\":\"example\",\"progress\":1.0,\"ratio\":1.0,\"state\":\"stoppedUP\"}}]"
                    )
                } else {
                    "[]".to_string()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            });

            let root = tempfile::tempdir().unwrap();
            let (mut config, state, mut job, _, _, _) = local_test_job(&root, "detaching");
            config.qbittorrent.endpoint = endpoint;
            state.create_archive_job(&job).unwrap();
            let mut client = QbClient::new(&config).unwrap();

            let next = recover_detaching_job(&state, &mut client, &job)
                .await
                .unwrap();
            server.join().unwrap();

            let expected = if present {
                ArchiveJobState::Planned
            } else {
                ArchiveJobState::Detached
            };
            assert_eq!(next, expected);
            job = state.archive_job(&hash).unwrap().unwrap();
            assert_eq!(job.state, expected.as_str());
        }
    }

    #[tokio::test]
    async fn planned_job_with_missing_qb_torrent_never_becomes_detached() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]"
            )
            .unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let (mut config, state, job, _, _, _) = local_test_job(&root, "planned");
        config.qbittorrent.endpoint = endpoint;
        state.create_archive_job(&job).unwrap();
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let torrent: Torrent = serde_json::from_value(serde_json::json!({
            "hash": job.hash.clone(),
            "name": "example",
            "progress": 1.0,
            "ratio": 1.0,
            "state": "stoppedUP"
        }))
        .unwrap();
        let mut client = QbClient::new(&config).unwrap();

        let error = resume_archive_job(
            &config,
            &state,
            &mut client,
            &torrent,
            &snapshot.library,
            0,
            "",
            "legacy",
            job.clone(),
        )
        .await
        .unwrap_err();
        server.join().unwrap();

        assert!(error.to_string().contains("refusing to infer detach"));
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Planned.as_str()
        );
    }

    #[test]
    fn detach_revalidation_rejects_a_torrent_that_resumed_seeding_or_lost_its_tag() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "planned");
        let live = |state: &str, tags: &str| -> Torrent {
            serde_json::from_value(serde_json::json!({
                "hash": job.hash.clone(),
                "name": "example",
                "progress": 1.0,
                "ratio": 1.0,
                "state": state,
                "content_path": source,
                "tags": tags
            }))
            .unwrap()
        };

        validate_live_torrent_before_detach(&config, &live("stoppedUP", "qb-manager"), &job)
            .unwrap();

        let error =
            validate_live_torrent_before_detach(&config, &live("uploading", "qb-manager"), &job)
                .unwrap_err();
        assert!(
            error.to_string().contains("no longer archive-ready"),
            "unexpected archive error: {error:#}"
        );

        let error =
            validate_live_torrent_before_detach(&config, &live("stoppedUP", ""), &job).unwrap_err();
        assert!(error.to_string().contains("managed tag"));
    }

    #[test]
    fn detach_revalidation_rejects_wrong_hash_progress_and_content_path() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "planned");
        let make_live = |hash: String, progress: f64, content_path: &Path| -> Torrent {
            serde_json::from_value(serde_json::json!({
                "hash": hash,
                "name": "example",
                "progress": progress,
                "ratio": 1.0,
                "state": "stoppedUP",
                "content_path": content_path,
                "tags": "qb-manager"
            }))
            .unwrap()
        };

        let error = validate_live_torrent_before_detach(
            &config,
            &make_live("b".repeat(40), 1.0, &source),
            &job,
        )
        .unwrap_err();
        assert!(error.to_string().contains("returned hash"));

        let error = validate_live_torrent_before_detach(
            &config,
            &make_live(job.hash.clone(), 0.99, &source),
            &job,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("no longer archive-ready"),
            "{error:#}"
        );

        let other = config.paths.download_dir.join("other");
        std::fs::create_dir(&other).unwrap();
        let error = validate_live_torrent_before_detach(
            &config,
            &make_live(job.hash.clone(), 1.0, &other),
            &job,
        )
        .unwrap_err();
        assert!(error.to_string().contains("content path changed"));
    }

    #[tokio::test]
    async fn planned_archive_refreshes_again_after_preflight_and_never_detaches_resumed_seeding() {
        use std::io::{Read as _, Write as _};
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        job.manifest_json = serde_json::to_string(&ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/video.mkv".to_string(),
                size: 7,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 7,
        })
        .unwrap();
        state.create_archive_job(&job).unwrap();
        let target: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        config.qbittorrent.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let hash = job.hash.clone();
        let content_path = source.display().to_string();
        let server = std::thread::spawn(move || {
            for state in ["stoppedUP", "uploading"] {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock qB accept failed: {error}"),
                    }
                };
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request[..count]).into_owned());
                let body = serde_json::json!([{
                    "hash": hash.clone(),
                    "name": "example",
                    "progress": 1.0,
                    "amount_left": 0,
                    "ratio": 1.0,
                    "state": state,
                    "content_path": content_path.clone(),
                    "tags": "qb-manager"
                }])
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let mut client = QbClient::new(&config).unwrap();

        let error = resume_archive_job(
            &config,
            &state,
            &mut client,
            &serde_json::from_value(serde_json::json!({
                "hash": job.hash.clone(),
                "name": "example",
                "progress": 1.0,
                "amount_left": 0,
                "ratio": 1.0,
                "state": "stoppedUP",
                "content_path": source,
                "tags": "qb-manager"
            }))
            .unwrap(),
            &target.library,
            0,
            "",
            "legacy",
            job.clone(),
        )
        .await
        .unwrap_err();
        server.join().unwrap();

        assert!(
            error.to_string().contains("no longer archive-ready"),
            "{error:#}"
        );
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Planned.as_str()
        );
        assert!(source.join("video.mkv").is_file());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }

    #[tokio::test]
    async fn delete_accepted_but_hash_still_present_keeps_detaching_and_preserves_source() {
        use std::io::{Read as _, Write as _};
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        config.safety.mode = crate::config::SafetyMode::Active;
        config.archive.enabled = true;
        config.rules.min_file_size_mb = 0;
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        job.manifest_json = serde_json::to_string(&ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/video.mkv".to_string(),
                size: 7,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 7,
        })
        .unwrap();
        state.create_archive_job(&job).unwrap();
        let target: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        config.qbittorrent.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let hash = job.hash.clone();
        let content_path = source.display().to_string();
        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock qB accept failed: {error}"),
                    }
                };
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]).into_owned();
                let is_delete = request.starts_with("POST /api/v2/torrents/delete ");
                captured.lock().unwrap().push(request);
                let body = if is_delete {
                    String::new()
                } else {
                    serde_json::json!([{
                        "hash": hash.clone(),
                        "name": "example",
                        "progress": 1.0,
                        "amount_left": 0,
                        "ratio": 1.0,
                        "state": "stoppedUP",
                        "content_path": content_path.clone(),
                        "tags": "qb-manager"
                    }])
                    .to_string()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let live: Torrent = serde_json::from_value(serde_json::json!({
            "hash": job.hash.clone(),
            "name": "example",
            "progress": 1.0,
            "amount_left": 0,
            "ratio": 1.0,
            "state": "stoppedUP",
            "content_path": source,
            "tags": "qb-manager"
        }))
        .unwrap();
        let mut client = QbClient::new(&config).unwrap();

        let error = resume_archive_job(
            &config,
            &state,
            &mut client,
            &live,
            &target.library,
            0,
            "",
            "legacy",
            job.clone(),
        )
        .await
        .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("still reports the exact hash"));
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Detaching.as_str()
        );
        assert!(source.join("video.mkv").is_file());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.starts_with("POST /api/v2/torrents/delete "))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn local_readd_after_commit_preserves_source_and_stops_at_committed() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, destination, _) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) = spawn_qb_presence_sequence(
            job.hash.clone(),
            source.display().to_string(),
            vec![false, true],
        );
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let error = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("present in qBittorrent after archive commit"));
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Committed.as_str()
        );
        assert!(source.join("video.mkv").is_file());
        assert!(destination.join("video.mkv").is_file());
    }

    #[tokio::test]
    async fn async_live_gated_local_cleaning_completes_only_after_both_absent_checks() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, destination, _) =
            local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) = spawn_qb_presence_sequence(
            job.hash.clone(),
            source.display().to_string(),
            vec![false; 2],
        );
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let completed = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(completed, destination);
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
        assert!(!source.exists());
        assert!(destination.join("video.mkv").is_file());
    }

    #[tokio::test]
    async fn rclone_committed_recovery_checks_live_hash_before_backend_or_cleanup() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "committed");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        job.library_kind = "rclone_mount".to_string();
        // Deliberately not a usable backend snapshot: the live gate must run before parsing or
        // invoking any rclone backend after a durable remote commit.
        job.target_snapshot_json = "{}".to_string();
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) =
            spawn_qb_presence_sequence(job.hash.clone(), source.display().to_string(), vec![true]);
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let error = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("present in qBittorrent after archive commit"));
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Committed.as_str()
        );
        assert!(source.join("video.mkv").is_file());
    }

    #[tokio::test]
    async fn cleaning_recovery_with_live_hash_rolls_back_before_source_removal() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, destination, _) =
            local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) =
            spawn_qb_presence_sequence(job.hash.clone(), source.display().to_string(), vec![true]);
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let error = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("job returned to committed"));
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Committed.as_str()
        );
        assert!(source.join("video.mkv").is_file());
    }

    fn local_test_job(
        root: &tempfile::TempDir,
        state_name: &str,
    ) -> (
        Config,
        StateStore,
        ArchiveJobRecord,
        PathBuf,
        PathBuf,
        PathBuf,
    ) {
        let download = root.path().join("downloads");
        let library_root = root.path().join("library");
        let workspace_root = root.path().join("workspace");
        std::fs::create_dir_all(&download).unwrap();
        std::fs::create_dir_all(&library_root).unwrap();
        std::fs::create_dir_all(&workspace_root).unwrap();
        let source = download.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let destination = library_root.join("movie-aaaaaaaaaaaaaaaa");
        let staging = library_root.join(".qb-manager.part.jobtest");
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\n",
                download.display(),
                library_root.display()
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let library = Library {
            id: "legacy-local".to_string(),
            name: "Local".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 1800,
            backend: LibraryBackend::Local {
                root: library_root.clone(),
                workspace_root,
            },
        };
        let snapshot = ArchiveTargetSnapshot {
            library,
            publish_protocol: ArchivePublishProtocol::CopyMarkerV1,
            workspace_transfer_protocol: WorkspaceTransferProtocol::CopyV1,
            rclone_manifest: None,
            source_cleanup_manifest: None,
            local_root_identity: Some(current_local_root_identity(&library_root).unwrap()),
            workspace_root_identity: None,
        };
        let job = ArchiveJobRecord {
            id: "jobtest".to_string(),
            hash: "a".repeat(40),
            state: state_name.to_string(),
            source: source.display().to_string(),
            destination: destination.display().to_string(),
            staging: staging.display().to_string(),
            manifest_json: serde_json::to_string(&ArchiveManifest {
                files: Vec::new(),
                total_bytes: 8,
            })
            .unwrap(),
            codec_ok: false,
            last_error: None,
            library_id: "legacy-local".to_string(),
            library_kind: "local".to_string(),
            catalog_revision: 0,
            catalog_digest: String::new(),
            route_source: "legacy".to_string(),
            target_snapshot_json: serde_json::to_string(&snapshot).unwrap(),
            attempts: 0,
            next_attempt: 0,
            layout_version: 1,
            display_name: "test archive".to_string(),
            created_at: 0,
            updated_at: 0,
        };
        let state = StateStore::open(&root.path().join("state.db")).unwrap();
        (config, state, job, source, destination, staging)
    }

    fn install_owned_destination(
        config: &Config,
        job: &mut ArchiveJobRecord,
        source: &Path,
        destination: &Path,
    ) {
        attach_cleanup_manifest(job, source);
        // This helper models a completed cross-filesystem copy while keeping both paths inside
        // one tempfile for the test. Mark the persisted mode accordingly so destination inodes
        // are not expected to equal source inodes.
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot
            .source_cleanup_manifest
            .as_mut()
            .unwrap()
            .local_same_filesystem = Some(false);
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        let paths = validated_local_job_paths(config, job).unwrap();
        let marker =
            expected_local_marker(job, &paths, local_layout_summary(source, false).unwrap())
                .unwrap();
        std::fs::create_dir(destination).unwrap();
        copy_tree_contents(source, destination).unwrap();
        write_marker_create_new(&destination.join(LOCAL_MARKER_NAME), &marker).unwrap();
        verify_final_destination(job, &paths).unwrap();
    }

    fn attach_cleanup_manifest(job: &mut ArchiveJobRecord, source: &Path) {
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let LibraryBackend::Local { root, .. } = &snapshot.library.backend else {
            panic!("test helper expected a local library");
        };
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(source, root).unwrap());
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
    }
}
