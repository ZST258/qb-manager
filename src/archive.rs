use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use uuid::Uuid;

use crate::code::resolve_folder_name_with_strip;
use crate::config::{Config, ConflictPolicy, OrganizerStrategy};
use crate::faststart::faststart_tree;
use crate::library::{CatalogStore, Library, LibraryBackend};
use crate::qb::{is_eligible, QbClient, Torrent, TorrentFile};
use crate::state::{ArchiveJobRecord, ArchiveJobState, StateStore};
use crate::{
    archive_backend::{
        validate_rclone_archive_source_names, RcloneArchiveBackend, RcloneArchiveOptions,
        RcloneArchiveRequest, RcloneManifestSnapshot, RcloneTargetSnapshot,
    },
    library::{LibraryKind, DEFAULT_LOCAL_INDEX_INTERVAL_SECS},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub files: Vec<TorrentFile>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveTargetSnapshot {
    library: Library,
    #[serde(default)]
    rclone_manifest: Option<RcloneManifestSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_cleanup_manifest: Option<SourceCleanupManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_root_identity: Option<LocalRootIdentity>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SourcePathIdentity {
    relative_path_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inode: Option<u64>,
}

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
    source: PathBuf,
    destination: PathBuf,
    staging: PathBuf,
    claim: PathBuf,
}

const LOCAL_MARKER_VERSION: u32 = 2;
const LOCAL_MARKER_NAME: &str = ".qb-manager-archive.json";
const MAX_LOCAL_MARKER_BYTES: u64 = 16 * 1024 * 1024;
const EXT4_COMPONENT_MAX_BYTES: usize = 255;
const LOCAL_METADATA_RESERVE: u64 = 1024 * 1024;

type FileLayout = Vec<(PathBuf, u64)>;
type DirectoryLayout = Vec<PathBuf>;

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
        if existing.state == ArchiveJobState::Planned.as_str()
            && (existing.library_id != target.id
                || existing.catalog_digest != catalog_digest
                || existing.route_source != route_source)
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
    let destination = choose_library_destination(
        cfg,
        target,
        catalog_revision,
        &destination_root,
        &folder_name,
    )?;
    let id = Uuid::new_v4().simple().to_string();
    let staging = match target.kind() {
        LibraryKind::Local => destination_root.join(format!(".qb-manager.part.{id}")),
        LibraryKind::RcloneMount => destination_root.join(".qb-manager-staging").join(&id),
    };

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
    let target_snapshot = ArchiveTargetSnapshot {
        library: library_with_canonical_root(target, &destination_root),
        rclone_manifest: None,
        source_cleanup_manifest: None,
        local_root_identity: local_root_identity_for_target(target, &destination_root)?,
    };
    let record = ArchiveJobRecord {
        id,
        hash: torrent.hash.clone(),
        state: "planned".to_string(),
        source: source.to_string_lossy().into_owned(),
        destination: destination.to_string_lossy().into_owned(),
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
    };
    state.create_archive_job(&record)?;
    let persisted = state
        .archive_job(&torrent.hash)?
        .context("archive job disappeared after creation")?;
    if persisted.id != record.id {
        bail!(
            "another archive transaction already owns torrent {}",
            torrent.hash
        );
    }
    Ok(persisted)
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
    let live = client.torrent_by_hash(&job.hash).await?.with_context(|| {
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

    client
        .delete_torrent(&job.hash, false, false)
        .await
        .context("detach torrent before archive filesystem changes")?;
    match client.torrent_by_hash(&job.hash).await {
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
    state
        .archive_job(&job.hash)?
        .context("archive job disappeared after qBittorrent detach")
}

async fn revalidate_live_torrent_before_detach(
    cfg: &Config,
    client: &mut QbClient,
    job: &ArchiveJobRecord,
) -> Result<()> {
    let live = client.torrent_by_hash(&job.hash).await?.with_context(|| {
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
    let destination = choose_library_destination(
        cfg,
        target,
        catalog_revision,
        &destination_root,
        &folder_name,
    )?;
    let staging = match target.kind() {
        LibraryKind::Local => destination_root.join(format!(".qb-manager.part.{}", job.id)),
        LibraryKind::RcloneMount => destination_root.join(".qb-manager-staging").join(&job.id),
    };
    job.destination = destination.display().to_string();
    job.staging = staging.display().to_string();
    job.library_id = target.id.clone();
    job.library_kind = library_kind_name(target.kind()).to_string();
    job.catalog_revision = catalog_revision;
    job.catalog_digest = catalog_digest.to_string();
    job.route_source = route_source.to_string();
    job.target_snapshot_json = serde_json::to_string(&ArchiveTargetSnapshot {
        library: library_with_canonical_root(target, &destination_root),
        rclone_manifest: None,
        source_cleanup_manifest: None,
        local_root_identity: local_root_identity_for_target(target, &destination_root)?,
    })?;
    if !state.replan_archive_job(job)? {
        bail!("archive job left planned state while it was being retargeted");
    }
    info!(
        hash = %torrent.hash,
        library = %target.id,
        "replanned attached archive job after route change"
    );
    Ok(())
}

async fn recover_detaching_job(
    state: &StateStore,
    client: &mut QbClient,
    job: &ArchiveJobRecord,
) -> Result<ArchiveJobState> {
    let next = if client.torrent_by_hash(&job.hash).await?.is_some() {
        ArchiveJobState::Planned
    } else {
        ArchiveJobState::Detached
    };
    if state.transition_archive_state(&job.hash, ArchiveJobState::Detaching, next)? {
        info!(hash = %job.hash, state = next.as_str(), "recovered interrupted qBittorrent detach");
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
    cleanup_manifest_files(cfg, &source, &manifest)?;
    if cfg.faststart.enabled && cfg.faststart.on_archive && job.codec_ok && source.exists() {
        let summary = faststart_tree(cfg, &source, false)?;
        if summary.failed > 0 && cfg.faststart.fail_archive_on_error {
            bail!("faststart failed for {} file(s)", summary.failed);
        }
    }
    transition_or_confirm(
        state,
        &job.hash,
        ArchiveJobState::Detached,
        ArchiveJobState::Optimized,
    )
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
    match ArchiveJobState::parse(&current.state)? {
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
    if client
        .torrent_by_hash(&job.hash)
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
                let message = format!("{error:#}");
                let retry_job = state
                    .archive_job(&job.hash)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| job.clone());
                let delay = archive_retry_delay(retry_job.attempts);
                match state.schedule_archive_retry(&job.hash, &message, delay) {
                    Ok(true) => warn!(
                        hash = %job.hash,
                        state = %retry_job.state,
                        delay_secs = delay,
                        error = %message,
                        "archive phase failed; retry scheduled without losing phase"
                    ),
                    Ok(false) => warn!(
                        hash = %job.hash,
                        error = %message,
                        "archive phase failed after job became terminal"
                    ),
                    Err(schedule_error) => warn!(
                        hash = %job.hash,
                        error = %message,
                        schedule_error = %format!("{schedule_error:#}"),
                        "archive phase failed and its retry could not be persisted"
                    ),
                }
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
            schedule_reconciliation_retry(&state, job, &error, "live detach recovery");
        }
    }

    let mut completed = 0usize;
    for job in state.ready_archive_jobs()? {
        let phase = match ArchiveJobState::parse(&job.state) {
            Ok(phase) => phase,
            Err(error) => {
                schedule_reconciliation_retry(&state, &job, &error, "archive phase parsing");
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
            Err(error) => {
                schedule_reconciliation_retry(&state, &job, &error, "archive reconciliation")
            }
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
        let library = snapshot.library;
        let mut client = QbClient::new(cfg)?;
        let name = Path::new(&job.destination)
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.hash.clone());
        match ArchiveJobState::parse(&job.state)? {
            ArchiveJobState::Planned => {
                let live = client.torrent_by_hash(&job.hash).await?.with_context(|| {
                    format!(
                        "planned torrent {} is absent; worker refuses to infer detach",
                        job.hash
                    )
                })?;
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
        schedule_reconciliation_retry(&state, &original, error, "single archive worker");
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
        Ok(true) => warn!(
            hash = %job.hash,
            state = %retry_job.state,
            delay_secs = delay,
            error = %message,
            operation,
            "archive phase failed; retry scheduled without losing its safe boundary"
        ),
        Ok(false) => warn!(
            hash = %job.hash,
            error = %message,
            operation,
            "archive phase failed after job became terminal"
        ),
        Err(schedule_error) => warn!(
            hash = %job.hash,
            error = %message,
            schedule_error = %format!("{schedule_error:#}"),
            operation,
            "archive phase failed and its retry could not be persisted"
        ),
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
    cfg: &Config,
    state: &StateStore,
    job: &ArchiveJobRecord,
) -> Result<ArchiveJobRecord> {
    let mut persisted = job.clone();
    let mut snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)
        .context("parse immutable local archive target snapshot")?;
    if let Some(cleanup) = &snapshot.source_cleanup_manifest {
        validate_source_cleanup_manifest(cleanup)?;
        return Ok(persisted);
    }
    let source = PathBuf::from(&job.source);
    validate_local_source(cfg, &source)?;
    let LibraryBackend::Local { root } = &snapshot.library.backend else {
        bail!("local archive job contains a non-local target snapshot");
    };
    let cleanup = capture_local_cleanup_manifest(&source, root)?;
    if cleanup.root_identity.canonical_path != source {
        bail!("local cleanup manifest source path does not match its archive job");
    }
    snapshot.source_cleanup_manifest = Some(cleanup);
    let encoded = encode_archive_target_snapshot(&snapshot)?;
    if !state.update_archive_target_snapshot_if_state(
        &job.hash,
        ArchiveJobState::Optimized,
        &encoded,
    )? {
        bail!("local cleanup manifest persistence lost its optimized state CAS; source preserved");
    }
    persisted.target_snapshot_json = encoded;
    Ok(persisted)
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
        validate_archive_directory_root(&paths.destination, "local archive destination")?;
        let marker = read_required_local_marker(&paths.destination.join(LOCAL_MARKER_NAME))?;
        ensure_local_marker_binding(&marker, &job, &paths)?;
        remove_matching_claim(&job, &paths, &marker)?;
        remove_authorized_local_source(cfg, &paths, &cleanup)?;
        if !state.transition_archive_state(
            &job.hash,
            ArchiveJobState::Cleaning,
            ArchiveJobState::Completed,
        )? {
            bail!("local archive cleanup lost its cleaning -> completed state CAS");
        }
        return Ok(paths.destination);
    }

    if path_entry_exists(&paths.source)? {
        validate_local_source(cfg, &paths.source)?;
    }

    if phase == ArchiveJobState::Completed {
        if staging_present {
            bail!("completed local archive job still has a staging directory");
        }
        let marker = verify_final_destination(&job, &paths)?;
        remove_matching_claim(&job, &paths, &marker)?;
        return Ok(paths.destination);
    }

    if phase == ArchiveJobState::Optimized {
        let marker = prepare_or_recover_local_destination(
            &job,
            &paths,
            staging_present,
            destination_present,
        )?;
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
        // Stop at the durable commit boundary. The async orchestrator must refresh qBittorrent
        // after a potentially long copy before it can authorize any source cleanup.
        return Ok(paths.destination);
    }

    if phase == ArchiveJobState::Committed {
        let marker = verify_final_destination(&job, &paths)?;
        remove_matching_claim(&job, &paths, &marker)?;
        if path_entry_exists(&paths.source)? {
            validate_local_source(cfg, &paths.source)?;
            let current_cleanup = capture_local_cleanup_manifest(&paths.source, &paths.root)?;
            if current_cleanup != cleanup || current_cleanup.layout != marker.payload {
                bail!(
                    "committed destination is valid but source identity/layout changed; cleanup not authorized"
                );
            }
        }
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
    let marker = verify_final_destination(&job, &paths)?;
    remove_matching_claim(&job, &paths, &marker)?;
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
        if source_present {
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
    let current_cleanup = capture_local_cleanup_manifest(&paths.source, &paths.root)?;
    if current_cleanup != expected_cleanup {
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

fn commit_local_staging(
    job: &ArchiveJobRecord,
    paths: &LocalJobPaths,
    marker: &LocalArchiveMarker,
) -> Result<LocalArchiveMarker> {
    if path_entry_exists(&paths.destination)? {
        bail!("destination appeared while local staging was being committed");
    }
    require_exact_internal_marker(job, paths, &paths.staging, marker)?;
    let layout = local_layout_summary(&paths.staging, true)?;
    if layout != marker.payload {
        bail!("refusing to commit an incomplete local staging tree");
    }
    let cleanup = source_cleanup_manifest_from_job(job)?;
    verify_renamed_local_payload_identity(paths, &paths.staging, &cleanup)?;
    fs::rename(&paths.staging, &paths.destination).with_context(|| {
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
    verify_renamed_local_payload_identity(paths, &paths.destination, &cleanup)?;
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
        rclone_config,
        rclone_binary,
        transfers,
        checkers,
        multi_thread_streams,
    ) = match &snapshot.library.backend {
        LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            rclone_config,
            rclone_binary,
            transfers,
            checkers,
            multi_thread_streams,
        } => (
            mount_path.clone(),
            remote_root.clone(),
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
        && (snapshot.rclone_manifest.is_none() || snapshot.source_cleanup_manifest.is_none())
    {
        validate_rclone_cleanup_source(cfg, &source)?;
        // One stable cleanup capture is the source of truth for both manifests. Scanning once for
        // the rclone summary and again for cleanup could otherwise bind a job to two different
        // source trees if a same-size replacement raced between the scans.
        let cleanup = capture_source_cleanup_manifest(&source)?;
        if cleanup.layout.file_count == 0 {
            bail!("optimized archive source is empty");
        }
        let manifest = rclone_manifest_from_cleanup(&cleanup)?;
        if snapshot
            .rclone_manifest
            .as_ref()
            .is_some_and(|existing| existing != &manifest)
        {
            bail!("persisted rclone manifest no longer matches the optimized source");
        }
        if snapshot
            .source_cleanup_manifest
            .as_ref()
            .is_some_and(|existing| existing != &cleanup)
        {
            bail!("persisted rclone cleanup identity no longer matches the optimized source");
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
    if manifest != rclone_manifest_from_cleanup(cleanup)? {
        bail!("persisted rclone manifest is not bound to its source cleanup identity");
    }
    if mode == FilesystemPhaseMode::CleanupAuthorized {
        if phase != ArchiveJobState::Cleaning {
            bail!(
                "rclone source cleanup authorization is invalid in state {}",
                phase.as_str()
            );
        }
        remove_authorized_rclone_source(cfg, &source, cleanup)?;
        if !state.transition_archive_state(
            &job.hash,
            ArchiveJobState::Cleaning,
            ArchiveJobState::Completed,
        )? {
            bail!("rclone cleanup lost its cleaning -> completed state CAS");
        }
        return Ok(destination);
    }
    let source_cleanup_sha256 = source_cleanup_digest(cleanup)?;
    if phase == ArchiveJobState::Optimized && path_entry_exists(&source)? {
        // Re-scan after the durable snapshot CAS. The manifest is derived from one capture, while
        // this second pass proves the live tree did not change before rclone starts reading it.
        verify_complete_rclone_cleanup_source(cfg, &source, cleanup)
            .context("optimized rclone source changed before upload; source preserved")?;
    }

    let target = RcloneTargetSnapshot {
        library_id: job.library_id.clone(),
        catalog_revision: job.catalog_revision,
        mount_path,
        remote_root,
        rclone_binary,
        rclone_config,
    };
    let options = RcloneArchiveOptions {
        transfers,
        checkers,
        multi_thread_streams,
        ..RcloneArchiveOptions::default()
    };
    let backend = RcloneArchiveBackend::new(target, options)?;
    let result = backend.archive(&RcloneArchiveRequest {
        job_id: job.id.clone(),
        source_path: source.clone(),
        final_relative_path: final_relative_path.to_path_buf(),
        manifest,
        source_cleanup_sha256,
    })?;
    if !result.source_may_be_deleted {
        bail!("rclone backend did not authorize source cleanup");
    }

    if phase == ArchiveJobState::Completed {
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
        // The remote marker is committed, but source cleanup requires a fresh async qB check.
        return Ok(destination);
    }
    if phase == ArchiveJobState::Committed {
        match &snapshot.source_cleanup_manifest {
            Some(cleanup) if path_entry_exists(&source)? => {
                verify_complete_rclone_cleanup_source(cfg, &source, cleanup)?;
            }
            Some(_) => {}
            None if path_entry_exists(&source)? => {
                bail!("committed rclone job has no cleanup manifest; source preserved")
            }
            None => {}
        }
        return Ok(destination);
    }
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
    if capture_source_cleanup_manifest(source)? != *expected {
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
    verify_source_root_identity(source, &expected.root_identity)?;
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
            || !metadata_matches_identity(&metadata, identity)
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
        if !metadata.is_file() || !metadata_matches_identity(&metadata, identity) {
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
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() != expected_size
            || !expected_path_identity(&expected.file_identities, &relative)
                .is_some_and(|identity| metadata_matches_identity(&metadata, identity))
        {
            bail!(
                "rclone cleanup file changed after verification; refusing to remove {}",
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
            .is_some_and(|identity| metadata_matches_identity(&metadata, identity))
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
    verify_source_root_identity(source, &expected.root_identity)?;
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
    let LibraryBackend::Local { root } = &snapshot.library.backend else {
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
    let expected_staging = root.join(format!(".qb-manager.part.{}", job.id));
    if staging != expected_staging {
        bail!(
            "local staging path {} does not match immutable job layout {}",
            staging.display(),
            expected_staging.display()
        );
    }
    validate_direct_child(root, &staging, "local archive staging")?;
    Ok(LocalJobPaths {
        root: root.clone(),
        source,
        destination,
        staging,
        claim: root.join(format!(".qb-manager.claim.{}.json", job.id)),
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
    Ok(SourceRootIdentity {
        canonical_path,
        source_is_file: metadata.is_file(),
        device,
        inode,
    })
}

fn source_path_identity(relative: &Path, metadata: &fs::Metadata) -> SourcePathIdentity {
    let (device, inode) = metadata_device_inode(metadata);
    SourcePathIdentity {
        relative_path_hex: hex_encode(os_str_bytes(relative.as_os_str()).as_ref()),
        device,
        inode,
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

fn capture_source_cleanup_manifest(source: &Path) -> Result<SourceCleanupManifest> {
    capture_source_cleanup_manifest_filtered(source, false)
}

fn capture_source_cleanup_manifest_filtered(
    source: &Path,
    ignore_root_marker: bool,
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
        file_identities.push(source_path_identity(relative, &metadata));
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

fn validate_source_cleanup_manifest(manifest: &SourceCleanupManifest) -> Result<()> {
    validate_layout_summary_integrity(&manifest.layout)?;
    validate_identity_pair(
        manifest.root_identity.device,
        manifest.root_identity.inode,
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

fn cleanup_manifest_upper_bound(mut manifest: SourceCleanupManifest) -> SourceCleanupManifest {
    manifest.layout = cleanup_manifest_encoding_upper_bound(manifest.layout);
    if manifest.root_identity.device.is_some() {
        manifest.root_identity.device = Some(u64::MAX);
        manifest.root_identity.inode = Some(u64::MAX);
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

fn verify_source_root_identity(source: &Path, expected: &SourceRootIdentity) -> Result<()> {
    let current = current_source_root_identity(source)?;
    if current != *expected {
        bail!(
            "archive source root identity changed since optimization; source preserved: {}",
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
    device == expected.device && inode == expected.inode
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
        capture_source_cleanup_manifest(&container.join(file_name))?
    } else {
        capture_source_cleanup_manifest_filtered(container, true)?
    };
    // A same-filesystem rename preserves device/inode identities but intentionally changes the
    // canonical path from the download root to staging/final. Compare against the logical source
    // path captured at optimization after normalizing only that expected path component.
    current.root_identity.canonical_path = expected.root_identity.canonical_path.clone();
    current.local_same_filesystem = expected.local_same_filesystem;
    if current != *expected {
        bail!("renamed local payload identity no longer matches the optimized source");
    }
    Ok(())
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
    if payload != cleanup.layout {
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
    Ok(LocalArchiveMarker {
        version: LOCAL_MARKER_VERSION,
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
    verify_source_root_identity(&paths.source, &expected.root_identity)?;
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
            || !metadata_matches_identity(&metadata, identity)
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
        if !metadata_matches_identity(&source_metadata, identity) {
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
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() != expected_size
            || !expected_path_identity(&expected.file_identities, &relative)
                .is_some_and(|identity| metadata_matches_identity(&metadata, identity))
        {
            bail!(
                "cleanup file changed after verification; refusing to remove {}",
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
            .is_some_and(|identity| metadata_matches_identity(&metadata, identity))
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
    verify_source_root_identity(&paths.source, &expected.root_identity)?;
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
    match &target.backend {
        LibraryBackend::Local { root } => {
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
        LibraryBackend::Local { root: local_root } => *local_root = root.to_path_buf(),
        LibraryBackend::RcloneMount { mount_path, .. } => *mount_path = root.to_path_buf(),
    }
    target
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
        LibraryBackend::Local { root } => {
            let probe = root.join(format!(".qb-manager-write-probe-{probe_id}"));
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
                    .with_context(|| format!("create write probe in {}", root.display()))?;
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
        LibraryBackend::RcloneMount { .. } => {
            rclone_backend_for_target(target, catalog_revision)?.check_writable(probe_id)
        }
    }
}

/// Local-only pre-detach checks. This deliberately creates and removes the exact final/staging
/// components so an invalid ext4 filename, ACL denial, read-only filesystem, or existing race is
/// discovered while qBittorrent still owns the task.
fn preflight_local_archive(cfg: &Config, job: &ArchiveJobRecord) -> Result<()> {
    let paths = validated_local_job_paths(cfg, job)?;
    if path_entry_exists(&paths.destination)? {
        bail!(
            "local archive destination appeared before detach: {}",
            paths.destination.display()
        );
    }
    if path_entry_exists(&paths.staging)? {
        bail!(
            "local archive staging appeared before detach: {}",
            paths.staging.display()
        );
    }
    if path_entry_exists(&paths.claim)? {
        bail!(
            "local archive claim appeared before detach: {}",
            paths.claim.display()
        );
    }
    validate_local_source(cfg, &paths.source)?;
    let cleanup = capture_local_cleanup_manifest(&paths.source, &paths.root)?;
    let pre_optimization_layout = cleanup.layout.clone();
    if pre_optimization_layout.file_count == 0 {
        bail!("local archive source is empty during preflight");
    }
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
    let available = fs2::available_space(&paths.root)?;
    if same_filesystem(&paths.source, &paths.root)? {
        // Claim and internal/final markers coexist until commit, and a completely full ext4
        // filesystem cannot durably create the rename metadata either.
        let required = same_filesystem_marker_reserve(marker_bytes);
        if available < required {
            bail!(
                "insufficient destination space for local marker and rename metadata: need {required} bytes, have {available}"
            );
        }
    } else {
        let margin = manifest.total_bytes / 20 + 64 * 1024 * 1024;
        let required = manifest.total_bytes.saturating_add(margin);
        if available < required {
            bail!(
                "insufficient destination space: need {} bytes plus margin, have {available}",
                manifest.total_bytes
            );
        }
    }

    probe_exact_directory(&paths.destination)?;
    probe_exact_directory(&paths.staging)?;
    probe_exact_file(&paths.claim)?;

    // Catch a mount/root replacement that happened during the probes themselves.
    let snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    let expected = snapshot
        .local_root_identity
        .context("local archive target snapshot has no root identity")?;
    if current_local_root_identity(&paths.root)? != expected {
        bail!("local library root changed during archive preflight");
    }
    Ok(())
}

fn same_filesystem_marker_reserve(marker_bytes: u64) -> u64 {
    marker_bytes
        .saturating_mul(2)
        .saturating_add(LOCAL_METADATA_RESERVE)
}

fn preflight_rclone_cleanup_manifest(cfg: &Config, job: &ArchiveJobRecord) -> Result<()> {
    let source = PathBuf::from(&job.source);
    validate_rclone_cleanup_source(cfg, &source)?;
    let cleanup = capture_source_cleanup_manifest(&source)?;
    if cleanup.layout.file_count == 0 {
        bail!("rclone archive source is empty during cleanup-manifest preflight");
    }
    let manifest_upper_bound = RcloneManifestSnapshot {
        digest_sha256: "f".repeat(64),
        // Optimization can only remove entries, so the current count has at least as many JSON
        // digits as the eventual count. The byte total uses the widest possible u64 encoding.
        file_count: cleanup.layout.file_count,
        total_bytes: u64::MAX,
    };
    let mut snapshot: ArchiveTargetSnapshot = serde_json::from_str(&job.target_snapshot_json)?;
    snapshot.source_cleanup_manifest = Some(cleanup_manifest_upper_bound(cleanup));
    snapshot.rclone_manifest = Some(manifest_upper_bound);
    let _ = encode_archive_target_snapshot(&snapshot)?;
    Ok(())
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

fn choose_library_destination(
    cfg: &Config,
    target: &Library,
    catalog_revision: u64,
    local_root: &Path,
    name: &str,
) -> Result<PathBuf> {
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
    if target.kind() == LibraryKind::Local {
        return choose_destination(cfg, local_root, name);
    }
    let backend = rclone_backend_for_target(target, catalog_revision)?;
    let base = PathBuf::from(name);
    if !backend.destination_exists(&base)? {
        return Ok(local_root.join(&base));
    }
    match cfg.archive.conflict_policy {
        ConflictPolicy::Fail => bail!("archive destination already exists: {name}"),
        ConflictPolicy::Suffix => {
            for suffix in 1..10_000 {
                let relative = PathBuf::from(format!("{name}-{suffix}"));
                if !backend.destination_exists(&relative)? {
                    return Ok(local_root.join(relative));
                }
            }
            bail!("could not find a free remote destination for {name}")
        }
    }
}

fn destination_name(cfg: &Config, torrent: &Torrent, source: &Path) -> Result<String> {
    let download_root = fs::canonicalize(&cfg.paths.download_dir).with_context(|| {
        format!(
            "canonicalize download root {} while choosing archive name",
            cfg.paths.download_dir.display()
        )
    })?;
    let source_metadata = fs::symlink_metadata(source).with_context(|| {
        format!(
            "inspect archive source {} while choosing name",
            source.display()
        )
    })?;

    // A qB single-file task saved directly in the download root has no containing directory of
    // its own. Give the archive transaction a readable wrapper directory derived from the media
    // code (or the source stem when no code can be extracted). Nested files and directory tasks
    // retain the configured organizer behavior.
    if source_metadata.file_type().is_file()
        && source
            .parent()
            .is_some_and(|parent| parent == download_root)
    {
        let raw =
            resolve_folder_name_with_strip(source, &torrent.name, &cfg.rules.code_strip_patterns);
        return Ok(safe_component_without_hash(&raw));
    }

    let raw = match cfg.organizer.strategy {
        OrganizerStrategy::MediaCode => {
            resolve_folder_name_with_strip(source, &torrent.name, &cfg.rules.code_strip_patterns)
        }
        OrganizerStrategy::OriginalName => Path::new(&torrent.name)
            .file_stem()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| torrent.name.clone()),
    };
    Ok(safe_component(&raw, &torrent.hash))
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

fn safe_component(value: &str, hash: &str) -> String {
    let mut hash_token: String = hash
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .take(16)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if hash_token.is_empty() {
        hash_token = format!("{:x}", Sha256::digest(hash.as_bytes()))[..16].to_string();
    }
    let suffix = format!("-{hash_token}");
    // Reserve five bytes for the largest conflict suffix (`-9999`). This remains safely below
    // ext4's 255-byte component limit while retaining the hash even after UTF-8 truncation.
    let max_human_bytes = EXT4_COMPONENT_MAX_BYTES
        .saturating_sub(5)
        .saturating_sub(suffix.len());
    let human = cleaned_component(value, max_human_bytes);
    format!("{human}{suffix}")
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

fn cleanup_manifest_files(cfg: &Config, source: &Path, manifest: &ArchiveManifest) -> Result<()> {
    validate_archive_tree_root(source, "local archive source")?;
    let _ = tree_layout(source)?;
    let minimum = cfg.min_file_size_bytes();
    for file in &manifest.files {
        let Ok(size) = u64::try_from(file.size) else {
            continue;
        };
        if size >= minimum {
            continue;
        }
        let Some(path) = manifest_path(source, &file.name) else {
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
        if metadata.len() != size {
            bail!(
                "manifest cleanup target changed size after qBittorrent detach; refusing to delete {} (expected {}, found {})",
                path.display(),
                size,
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
            || rechecked.len() != size
            || metadata_device_inode(&rechecked) != initial_identity
        {
            bail!(
                "manifest cleanup target changed during verification; refusing to delete {}",
                path.display()
            );
        }
        fs::remove_file(&path)?;
    }
    if source.is_dir() {
        remove_empty_dirs(source)?;
    }
    Ok(())
}

fn manifest_path(source: &Path, name: &str) -> Option<PathBuf> {
    if source.is_file() {
        return Some(source.to_path_buf());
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
    let source_name = source.file_name();
    let relative = match (first, source_name) {
        (Some(Component::Normal(first)), Some(source_name)) if first == source_name => {
            components.as_path()
        }
        _ => relative,
    };
    Some(source.join(relative))
}

fn copy_tree_contents(source: &Path, destination: &Path) -> Result<()> {
    validate_archive_directory_root(source, "local archive source directory")?;
    validate_archive_directory_root(destination, "local archive staging directory")?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            fs::create_dir(&to)?;
            copy_tree_contents(&from, &to)?;
        } else if file_type.is_file() {
            copy_file(&from, &to)?;
        } else {
            bail!("local archive source contains a symlink or unsupported special file");
        }
    }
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
    Ok(())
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
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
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
    fn safe_component_never_returns_dot() {
        assert_eq!(safe_component("../", "abcdef"), "archive-abcdef");
        assert_eq!(safe_component("A/B", "abcdef"), "A_B-abcdef");
    }

    #[test]
    fn safe_component_is_ext4_byte_safe_and_keeps_hash() {
        let value = "影".repeat(200);
        let component = safe_component(&value, "ABCDEF0123456789abcdef");
        assert!(component.len() <= EXT4_COMPONENT_MAX_BYTES - 5);
        assert!(component.ends_with("-abcdef0123456789"));
        assert!(std::str::from_utf8(component.as_bytes()).is_ok());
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
    fn nested_file_and_directory_keep_existing_hash_naming() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, directory, _, _) = local_test_job(&root, "planned");
        let nested_root = config.paths.download_dir.join("existing-wrapper");
        std::fs::create_dir(&nested_root).unwrap();
        let nested_file = nested_root.join("LULU-277.mp4");
        std::fs::write(&nested_file, b"media").unwrap();
        let torrent = Torrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "Existing torrent title".to_string(),
            ..Torrent::default()
        };
        let expected = safe_component(&torrent.name, &torrent.hash);

        assert_eq!(
            destination_name(&config, &torrent, &nested_file).unwrap(),
            expected
        );
        assert_eq!(
            destination_name(&config, &torrent, &directory).unwrap(),
            expected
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
            version: LOCAL_MARKER_VERSION,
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
        let (config, state, job, source, destination, staging) = local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();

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
        let (config, state, job, source, destination, _) = local_test_job(&root, "optimized");
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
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
        let library = Library {
            id: "local-main".to_string(),
            name: "Local".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 1800,
            backend: LibraryBackend::Local {
                root: root.path().to_path_buf(),
            },
        };
        verify_target_writable(&library, 1, "job-test").unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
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
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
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
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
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
        std::fs::create_dir_all(&download).unwrap();
        std::fs::create_dir_all(&library_root).unwrap();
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
            },
        };
        let snapshot = ArchiveTargetSnapshot {
            library,
            rclone_manifest: None,
            source_cleanup_manifest: None,
            local_root_identity: Some(current_local_root_identity(&library_root).unwrap()),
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
        let LibraryBackend::Local { root } = &snapshot.library.backend else {
            panic!("test helper expected a local library");
        };
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(source, root).unwrap());
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
    }
}
