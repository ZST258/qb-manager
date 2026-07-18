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

/// A final live qB tag/catalog check no longer matches the attached planned route.
/// This error is intentionally typed so the daemon can emit one de-duplicated Telegram warning.
#[derive(Debug)]
pub struct ArchiveRouteChanged {
    pub hash: String,
    pub tags: String,
}

impl std::fmt::Display for ArchiveRouteChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "archive route or qB tags changed before detach for {}; torrent remains attached",
            self.hash
        )
    }
}

impl std::error::Error for ArchiveRouteChanged {}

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

// Kept as same-scope includes so this readability-only split cannot alter
// visibility, dispatch, ordering, or durable archive semantics.
include!("archive/flow.rs");
include!("archive/worker.rs");
include!("archive/local.rs");
include!("archive/rclone.rs");
include!("archive/identity.rs");
include!("archive/routing.rs");
include!("archive/filesystem.rs");

#[cfg(test)]
include!("archive_tests.rs");
