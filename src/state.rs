use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use fs2::FileExt;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 4;
const ARCHIVE_EVENT_LIMIT_PER_JOB: i64 = 256;
const TELEGRAM_UPDATE_QUEUE_LIMIT: i64 = 1_024;

pub const LEGACY_LIBRARY_ID: &str = "legacy-local";
pub const LEGACY_LIBRARY_KIND: &str = "local";
pub const LEGACY_ROUTE_SOURCE: &str = "legacy";

/// Durable archive transaction phases. The value stored in SQLite is part of the recovery
/// protocol: retries must preserve it instead of collapsing execution into a generic error state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveJobState {
    Planned,
    Detaching,
    Detached,
    Optimized,
    Committed,
    Cleaning,
    Completed,
    Cancelled,
    /// Read-only compatibility for v2 development builds that lost their execution phase.
    /// These jobs are intentionally never selected for automatic recovery.
    NeedsAttention,
}

impl ArchiveJobState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Detaching => "detaching",
            Self::Detached => "detached",
            Self::Optimized => "optimized",
            Self::Committed => "committed",
            Self::Cleaning => "cleaning",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::NeedsAttention => "needs_attention",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "planned" => Ok(Self::Planned),
            "detaching" => Ok(Self::Detaching),
            "detached" => Ok(Self::Detached),
            "optimized" => Ok(Self::Optimized),
            "committed" => Ok(Self::Committed),
            "cleaning" => Ok(Self::Cleaning),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            "needs_attention" => Ok(Self::NeedsAttention),
            other => bail!("unsupported archive job state {other:?}"),
        }
    }

    fn may_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Planned, Self::Detaching | Self::Cancelled)
                | (Self::Detaching, Self::Planned | Self::Detached)
                | (Self::Detached, Self::Optimized | Self::Cancelled)
                | (Self::Optimized, Self::Committed | Self::Cancelled)
                | (Self::Committed, Self::Cleaning)
                // Cleaning is claimed before source removal. Recovery may park it back at the
                // verified committed boundary when qBittorrent cannot prove the hash is absent.
                | (Self::Cleaning, Self::Committed | Self::Completed)
        )
    }
}

#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    pub fn acquire(state_db: &Path) -> Result<Self> {
        let parent = state_db.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("create state directory {}", parent.display()))?;
        let path = parent.join("qb-manager.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open instance lock {}", path.display()))?;
        file.try_lock_exclusive()
            .with_context(|| format!("another qb-manager instance holds {}", path.display()))?;
        set_private_permissions(&path)?;
        Ok(Self { _file: file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// System-wide daemon lock, independent of the configured SQLite path. The systemd unit owns
    /// this private runtime directory, so an alternate config cannot create a second broker and
    /// unlink the live control socket.
    pub fn acquire_global_daemon() -> Result<Self> {
        let path = PathBuf::from("/run/qb-manager/instance.lock");
        let parent = path.parent().expect("global daemon lock has a parent");
        if !parent.is_dir() {
            bail!(
                "global daemon runtime directory does not exist: {}; start qb-manager through its systemd unit",
                parent.display()
            );
        }
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let file = options
            .open(&path)
            .with_context(|| format!("open global daemon lock {}", path.display()))?;
        if !file.metadata()?.is_file() {
            bail!(
                "global daemon lock is not a regular file: {}",
                path.display()
            );
        }
        file.try_lock_exclusive()
            .with_context(|| format!("another qb-manager daemon holds {}", path.display()))?;
        set_private_permissions(&path)?;
        Ok(Self { _file: file, path })
    }
}

#[derive(Debug)]
pub struct StateStore {
    conn: Mutex<Connection>,
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookEvent {
    pub id: String,
    pub event_type: String,
    pub hash: String,
    pub state: String,
    pub attempts: u32,
    pub next_attempt: i64,
    pub last_error: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct TorrentObservationUpdate {
    pub hash: String,
    /// `None` clears every active reason for this live torrent.
    pub reason: Option<String>,
    pub progress: f64,
    pub amount_left: i64,
    pub state: String,
    pub now: i64,
    pub threshold_secs: i64,
    pub max_gap_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxItem {
    pub id: String,
    pub event_key: String,
    pub kind: String,
    pub locale: String,
    pub payload: serde_json::Value,
    pub state: String,
    pub attempts: u32,
    pub next_attempt: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAction {
    pub id: String,
    pub kind: String,
    pub hash: String,
    pub state: String,
    pub allowed_user_id: i64,
    pub expires_at: i64,
    pub message_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelegramProposal {
    pub id: String,
    pub group_id: i64,
    pub user_id: i64,
    pub action: String,
    pub payload: serde_json::Value,
    pub state: String,
    pub expires_at: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveJobRecord {
    pub id: String,
    pub hash: String,
    pub state: String,
    pub source: String,
    pub destination: String,
    pub staging: String,
    pub manifest_json: String,
    pub codec_ok: bool,
    pub last_error: Option<String>,
    /// Stable media-library ID selected before qBittorrent is detached.
    #[serde(default = "legacy_library_id")]
    pub library_id: String,
    /// Backend kind captured with the job so catalog edits cannot change recovery semantics.
    #[serde(default = "legacy_library_kind")]
    pub library_kind: String,
    #[serde(default)]
    pub catalog_revision: u64,
    #[serde(default)]
    pub catalog_digest: String,
    /// `assignment`, `global`, or `legacy`.
    #[serde(default = "legacy_route_source")]
    pub route_source: String,
    /// Backend-specific immutable settings required to recover an in-flight transaction.
    #[serde(default = "empty_json_object")]
    pub target_snapshot_json: String,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub next_attempt: i64,
    /// On-disk archive layout. Version 1 is the legacy media-root staging layout; version 2
    /// performs every preparatory write in the library's external workspace.
    #[serde(default = "legacy_archive_layout_version")]
    pub layout_version: u32,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

/// Result of atomically inserting an archive job together with its destination reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveJobCreateOutcome {
    Created,
    ExistingHash,
    DestinationReserved,
}

/// Result of atomically replacing a planned job route and its destination reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveJobReplanOutcome {
    Replanned,
    StateChanged,
    DestinationReserved,
}

/// Offline, fail-closed replacement of a cancelled pre-detach archive job. The caller captures a
/// fresh source baseline before this value reaches the state transaction.
#[derive(Debug, Clone)]
pub struct CancelledArchiveJobReplacement {
    pub expected_job_id: String,
    pub expected_target_snapshot_json: String,
    pub replacement: ArchiveJobRecord,
    pub reservation_key: String,
    pub audit_event_id: String,
    pub audit_message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveProgress {
    pub current: u64,
    pub total: u64,
    pub unit: String,
}

/// Best-effort live telemetry. Durable archive phases remain the sole recovery authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveActivity {
    pub hash: String,
    pub job_id: Option<String>,
    pub name: String,
    pub library_id: Option<String>,
    pub phase: Option<String>,
    pub operation: String,
    pub status: String,
    pub detail: Option<String>,
    pub progress: Option<ArchiveProgress>,
    pub current_item: Option<String>,
    pub started_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveEvent {
    pub id: String,
    pub hash: String,
    pub job_id: Option<String>,
    pub phase: Option<String>,
    pub operation: String,
    pub level: String,
    pub message: String,
    pub progress: Option<ArchiveProgress>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveCandidate {
    pub hash: String,
    pub name: String,
    pub library_id: Option<String>,
    pub status: String,
    pub operation: String,
    pub detail: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TelegramUpdateInput {
    pub update_id: i64,
    /// `read_only` updates may be replayed after a crash; `mutation` updates require review.
    pub kind: String,
    pub action: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TelegramUpdateRecord {
    pub update_id: i64,
    pub kind: String,
    pub action: serde_json::Value,
    pub state: String,
    pub attempts: u32,
    pub next_attempt: i64,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelegramTransportStatus {
    pub mode: String,
    pub receiver_state: String,
    pub registration_state: String,
    pub last_success_at: Option<i64>,
    pub last_update_at: Option<i64>,
    pub last_error_at: Option<i64>,
    pub last_error: Option<String>,
    pub remote_pending: u64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TorrentLibraryAssignment {
    pub hash: String,
    pub library_id: String,
    pub assignment_epoch: u64,
    pub name_snapshot: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Input used by the transactional batch assignment API.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TorrentLibraryAssignmentUpsert {
    pub hash: String,
    pub library_id: String,
    pub assignment_epoch: u64,
    pub name_snapshot: Option<String>,
}

/// A cached top-level media-library entry. Paths are relative to the catalog root so a catalog
/// move does not silently turn cached entries into paths for a different library.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibraryIndexEntry {
    pub library_id: String,
    pub normalized_code: String,
    pub name: String,
    pub relative_path: String,
    pub entry_kind: String,
    pub size_bytes: Option<i64>,
    pub modified_at: Option<i64>,
    pub indexed_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibrarySnapshotStatus {
    pub library_id: String,
    pub health_state: String,
    pub health_message: Option<String>,
    /// Start of the current health episode. Repeated checks in the same state keep this stable;
    /// `updated_at` records the most recent check.
    pub health_checked_at: Option<i64>,
    pub index_state: String,
    pub index_message: Option<String>,
    pub indexed_at: Option<i64>,
    pub entry_count: u64,
    pub snapshot_revision: u64,
    pub updated_at: i64,
}

// Same-scope includes preserve the public StateStore API while separating the
// transactional implementation from schema migration and validation code.
include!("state/store.rs");
include!("state/migrations.rs");

#[cfg(test)]
include!("state_tests.rs");
