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

impl StateStore {
    pub fn open(path: &Path) -> Result<Self> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("create state directory {}", parent.display()))?;
        let mut conn = Connection::open(path)
            .with_context(|| format!("open SQLite state {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA foreign_keys=ON;
             PRAGMA temp_store=MEMORY;",
        )?;
        migrate(&mut conn)?;
        set_private_permissions(path)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    /// Open an initialized database without migrations, WAL changes, or application writes.
    /// Mutating methods must not be called on a read-only store.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("open read-only SQLite state {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA query_only=ON; PRAGMA foreign_keys=ON;")?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite state mutex poisoned"))
    }

    pub fn enqueue_hook_event(&self, id: &str, event_type: &str, hash: &str) -> Result<bool> {
        let now = now_unix();
        let conn = self.connection()?;
        let changed = conn.execute(
            "INSERT OR IGNORE INTO hook_events
             (id, event_type, hash, state, attempts, next_attempt, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'pending', 0, 0, ?4, ?4)",
            params![id, event_type, hash, now],
        )?;
        Ok(changed == 1)
    }

    pub fn pending_hook_events(&self, limit: usize) -> Result<Vec<HookEvent>> {
        let now = now_unix();
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, event_type, hash, state, attempts, next_attempt, last_error, created_at
             FROM hook_events
             WHERE state IN ('pending', 'retry_wait') AND next_attempt <= ?1
             ORDER BY created_at, id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit as i64], |row| {
            Ok(HookEvent {
                id: row.get(0)?,
                event_type: row.get(1)?,
                hash: row.get(2)?,
                state: row.get(3)?,
                attempts: row.get::<_, i64>(4)? as u32,
                next_attempt: row.get(5)?,
                last_error: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read pending hook events")
    }

    /// Return all hook events that still need operator or worker attention.
    pub fn unresolved_hook_events(&self, limit: usize) -> Result<Vec<HookEvent>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, event_type, hash, state, attempts, next_attempt, last_error, created_at
             FROM hook_events
             WHERE state != 'completed'
             ORDER BY created_at, id LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(HookEvent {
                id: row.get(0)?,
                event_type: row.get(1)?,
                hash: row.get(2)?,
                state: row.get(3)?,
                attempts: row.get::<_, i64>(4)? as u32,
                next_attempt: row.get(5)?,
                last_error: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read unresolved hook events")
    }

    /// Requeue a specific hook event immediately, including a dead-letter event.
    pub fn requeue_hook_event(&self, id: &str) -> Result<bool> {
        let conn = self.connection()?;
        let changed = conn.execute(
            "UPDATE hook_events
             SET state='pending', attempts=0, next_attempt=0, last_error=NULL, updated_at=?2
             WHERE id=?1 AND state != 'completed'",
            params![id, now_unix()],
        )?;
        Ok(changed == 1)
    }

    pub fn complete_hook_event(&self, id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE hook_events SET state='completed', updated_at=?2, last_error=NULL WHERE id=?1",
            params![id, now_unix()],
        )?;
        Ok(())
    }

    pub fn retry_hook_event(
        &self,
        event: &HookEvent,
        error: &str,
        max_attempts: u32,
    ) -> Result<()> {
        const BACKOFF: [i64; 8] = [5, 30, 120, 600, 1800, 3600, 7200, 21600];
        let attempts = event.attempts.saturating_add(1);
        let state = if attempts >= max_attempts {
            "dead_letter"
        } else {
            "retry_wait"
        };
        let delay = BACKOFF[(event.attempts as usize).min(BACKOFF.len() - 1)];
        let now = now_unix();
        let conn = self.connection()?;
        conn.execute(
            "UPDATE hook_events
             SET state=?2, attempts=?3, next_attempt=?4, last_error=?5, updated_at=?6
             WHERE id=?1",
            params![
                event.id,
                state,
                attempts as i64,
                now.saturating_add(delay),
                truncate(error, 2000),
                now
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_condition(
        &self,
        hash: &str,
        reason: &str,
        qualifies: bool,
        progress: f64,
        amount_left: i64,
        state: &str,
        now: i64,
        threshold_secs: i64,
        max_gap_secs: i64,
    ) -> Result<Option<i64>> {
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !qualifies {
            tx.execute(
                "DELETE FROM torrent_observations WHERE hash=?1 AND reason=?2",
                params![hash, reason],
            )?;
            tx.commit()?;
            return Ok(None);
        }
        let previous = tx
            .query_row(
                "SELECT first_qualifying_at, progress, amount_left, state, last_seen_at
                 FROM torrent_observations WHERE hash=?1 AND reason=?2",
                params![hash, reason],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        let first = match previous {
            Some((first, old_progress, old_left, old_state, last_seen_at))
                if progress <= old_progress
                    && amount_left >= old_left
                    && state == old_state
                    && now >= last_seen_at
                    && now.saturating_sub(last_seen_at) <= max_gap_secs.max(0) =>
            {
                first
            }
            _ => now,
        };
        tx.execute(
            "INSERT INTO torrent_observations
             (hash, reason, first_qualifying_at, progress, amount_left, state, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(hash, reason) DO UPDATE SET
               first_qualifying_at=excluded.first_qualifying_at,
               progress=excluded.progress,
               amount_left=excluded.amount_left,
               state=excluded.state,
               last_seen_at=excluded.last_seen_at",
            params![hash, reason, first, progress, amount_left, state, now],
        )?;
        tx.commit()?;
        Ok((now.saturating_sub(first) >= threshold_secs).then_some(first))
    }

    pub fn clear_observations(&self, hash: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "DELETE FROM torrent_observations WHERE hash=?1",
            params![hash],
        )?;
        Ok(())
    }

    /// Reconcile one qB snapshot's dead-torrent observations in a single FULL-synchronous SQLite
    /// transaction. The returned value is the qualifying episode start for each hash whose
    /// threshold is currently satisfied.
    pub fn reconcile_torrent_observations(
        &self,
        updates: &[TorrentObservationUpdate],
    ) -> Result<std::collections::HashMap<String, i64>> {
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut qualified = std::collections::HashMap::new();
        for update in updates {
            let Some(reason) = update.reason.as_deref() else {
                tx.execute(
                    "DELETE FROM torrent_observations WHERE hash=?1",
                    params![update.hash],
                )?;
                continue;
            };
            let previous = tx
                .query_row(
                    "SELECT first_qualifying_at, progress, amount_left, state, last_seen_at
                     FROM torrent_observations WHERE hash=?1 AND reason=?2",
                    params![update.hash, reason],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, f64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?;
            let first = match previous {
                Some((first, old_progress, old_left, old_state, last_seen_at))
                    if update.progress <= old_progress
                        && update.amount_left >= old_left
                        && update.state == old_state
                        && update.now >= last_seen_at
                        && update.now.saturating_sub(last_seen_at)
                            <= update.max_gap_secs.max(0) =>
                {
                    first
                }
                _ => update.now,
            };
            tx.execute(
                "INSERT INTO torrent_observations
                 (hash, reason, first_qualifying_at, progress, amount_left, state, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(hash, reason) DO UPDATE SET
                   first_qualifying_at=excluded.first_qualifying_at,
                   progress=excluded.progress,
                   amount_left=excluded.amount_left,
                   state=excluded.state,
                   last_seen_at=excluded.last_seen_at",
                params![
                    update.hash,
                    reason,
                    first,
                    update.progress,
                    update.amount_left,
                    update.state,
                    update.now
                ],
            )?;
            if update.now.saturating_sub(first) >= update.threshold_secs {
                qualified.insert(update.hash.clone(), first);
            }
        }
        tx.commit()?;
        Ok(qualified)
    }

    pub fn observation_started_at(&self, hash: &str, reason: &str) -> Result<Option<i64>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT first_qualifying_at FROM torrent_observations
             WHERE hash=?1 AND reason=?2",
            params![hash, reason],
            |row| row.get(0),
        )
        .optional()
        .context("read dead-torrent observation")
    }

    pub fn enqueue_notification(
        &self,
        event_key: &str,
        kind: &str,
        locale: &str,
        payload: &serde_json::Value,
    ) -> Result<bool> {
        let id = Uuid::new_v4().simple().to_string();
        let now = now_unix();
        let conn = self.connection()?;
        let changed = conn.execute(
            "INSERT OR IGNORE INTO notification_outbox
             (id, event_key, kind, locale, payload_json, state, attempts, next_attempt, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, 0, ?6, ?6)",
            params![id, event_key, kind, locale, payload.to_string(), now],
        )?;
        Ok(changed == 1)
    }

    pub fn pending_notifications(&self, limit: usize) -> Result<Vec<OutboxItem>> {
        let now = now_unix();
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, event_key, kind, locale, payload_json, state, attempts, next_attempt, last_error
             FROM notification_outbox
             WHERE state IN ('pending', 'retry_wait') AND next_attempt <= ?1
             ORDER BY created_at, id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit as i64], |row| {
            let payload: String = row.get(4)?;
            Ok(OutboxItem {
                id: row.get(0)?,
                event_key: row.get(1)?,
                kind: row.get(2)?,
                locale: row.get(3)?,
                payload: serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null),
                state: row.get(5)?,
                attempts: row.get::<_, i64>(6)? as u32,
                next_attempt: row.get(7)?,
                last_error: row.get(8)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read notification outbox")
    }

    pub fn unresolved_notifications(&self, limit: usize) -> Result<Vec<OutboxItem>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, event_key, kind, locale, payload_json, state, attempts, next_attempt, last_error
             FROM notification_outbox
             WHERE state != 'delivered'
             ORDER BY created_at, id LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let payload: String = row.get(4)?;
            Ok(OutboxItem {
                id: row.get(0)?,
                event_key: row.get(1)?,
                kind: row.get(2)?,
                locale: row.get(3)?,
                payload: serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null),
                state: row.get(5)?,
                attempts: row.get::<_, i64>(6)? as u32,
                next_attempt: row.get(7)?,
                last_error: row.get(8)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read unresolved notification outbox")
    }

    pub fn requeue_notification(&self, id: &str) -> Result<bool> {
        let conn = self.connection()?;
        let changed = conn.execute(
            "UPDATE notification_outbox
             SET state='pending', attempts=0, next_attempt=0, last_error=NULL, updated_at=?2
             WHERE id=?1 AND state != 'delivered'",
            params![id, now_unix()],
        )?;
        Ok(changed == 1)
    }

    pub fn mark_notification_delivered(&self, id: &str, message_id: Option<i64>) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE notification_outbox
             SET state='delivered', message_id=?2, last_error=NULL, updated_at=?3 WHERE id=?1",
            params![id, message_id, now_unix()],
        )?;
        Ok(())
    }

    pub fn retry_notification(&self, item: &OutboxItem, error: &str) -> Result<()> {
        const BACKOFF: [i64; 8] = [5, 30, 120, 600, 1800, 3600, 7200, 21600];
        let attempts = item.attempts.saturating_add(1);
        let state = if attempts >= 12 {
            "dead_letter"
        } else {
            "retry_wait"
        };
        let delay = BACKOFF[(item.attempts as usize).min(BACKOFF.len() - 1)];
        let now = now_unix();
        let conn = self.connection()?;
        conn.execute(
            "UPDATE notification_outbox
             SET state=?2, attempts=?3, next_attempt=?4, last_error=?5, updated_at=?6
             WHERE id=?1",
            params![
                item.id,
                state,
                attempts as i64,
                now.saturating_add(delay),
                truncate(error, 2000),
                now
            ],
        )?;
        Ok(())
    }

    pub fn telegram_offset(&self) -> Result<i64> {
        let conn = self.connection()?;
        Ok(conn
            .query_row(
                "SELECT value FROM metadata WHERE key='telegram_offset'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0))
    }

    pub fn set_telegram_offset(&self, offset: i64) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES ('telegram_offset', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![offset.to_string()],
        )?;
        Ok(())
    }

    pub fn create_action(
        &self,
        kind: &str,
        hash: &str,
        allowed_user_id: i64,
        message_id: Option<i64>,
        ttl_secs: i64,
    ) -> Result<String> {
        let id = Uuid::new_v4().simple().to_string();
        let now = now_unix();
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO pending_actions
             (id, kind, hash, state, allowed_user_id, message_id, expires_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'pending_confirmation', ?4, ?5, ?6, ?7, ?7)",
            params![
                id,
                kind,
                hash,
                allowed_user_id,
                message_id,
                now.saturating_add(ttl_secs),
                now
            ],
        )?;
        Ok(id)
    }

    pub fn action(&self, id: &str) -> Result<Option<PendingAction>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT id, kind, hash, state, allowed_user_id, expires_at, message_id
             FROM pending_actions WHERE id=?1",
            params![id],
            |row| {
                Ok(PendingAction {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    hash: row.get(2)?,
                    state: row.get(3)?,
                    allowed_user_id: row.get(4)?,
                    expires_at: row.get(5)?,
                    message_id: row.get(6)?,
                })
            },
        )
        .optional()
        .context("read pending action")
    }

    pub fn transition_action(&self, id: &str, from: &str, to: &str) -> Result<bool> {
        let conn = self.connection()?;
        let changed = conn.execute(
            "UPDATE pending_actions SET state=?3, updated_at=?4 WHERE id=?1 AND state=?2",
            params![id, from, to, now_unix()],
        )?;
        Ok(changed == 1)
    }

    pub fn telegram_group_role(&self, group_id: i64, user_id: i64) -> Result<Option<String>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT role FROM telegram_group_grants
             WHERE group_id=?1 AND user_id=?2 AND revoked_at IS NULL",
            params![group_id, user_id],
            |row| row.get(0),
        )
        .optional()
        .context("read Telegram group role")
    }

    pub fn set_telegram_group_role(
        &self,
        group_id: i64,
        user_id: i64,
        role: Option<&str>,
        admin_user_id: i64,
    ) -> Result<()> {
        if let Some(role) = role {
            if !matches!(role, "reader" | "proposer") {
                bail!("Telegram group role must be reader or proposer");
            }
        }
        let conn = self.connection()?;
        let now = now_unix();
        match role {
            Some(role) => conn.execute(
                "INSERT INTO telegram_group_grants
                 (group_id,user_id,role,granted_by,created_at,updated_at,revoked_at)
                 VALUES (?1,?2,?3,?4,?5,?5,NULL)
                 ON CONFLICT(group_id,user_id) DO UPDATE SET
                   role=excluded.role, granted_by=excluded.granted_by,
                   updated_at=excluded.updated_at, revoked_at=NULL",
                params![group_id, user_id, role, admin_user_id, now],
            )?,
            None => conn.execute(
                "UPDATE telegram_group_grants SET revoked_at=?3,updated_at=?3
                 WHERE group_id=?1 AND user_id=?2",
                params![group_id, user_id, now],
            )?,
        };
        Ok(())
    }

    pub fn create_telegram_proposal(
        &self,
        group_id: i64,
        user_id: i64,
        action: &str,
        payload: &serde_json::Value,
        ttl_secs: i64,
    ) -> Result<String> {
        if ttl_secs != 3600 {
            bail!("Telegram proposal TTL must be exactly one hour");
        }
        let id = Uuid::new_v4().simple().to_string();
        let now = now_unix();
        let payload_json = serde_json::to_string(payload)?;
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE telegram_proposals SET state='expired',updated_at=?1
             WHERE state IN ('pending_admin','approved') AND expires_at<=?1",
            params![now],
        )?;
        let group_pending = tx.query_row(
            "SELECT COUNT(*) FROM telegram_proposals
             WHERE group_id=?1 AND state IN ('pending_admin','approved','executing')",
            params![group_id],
            |row| row.get::<_, i64>(0),
        )?;
        let user_pending = tx.query_row(
            "SELECT COUNT(*) FROM telegram_proposals
             WHERE user_id=?1 AND state IN ('pending_admin','approved','executing')",
            params![user_id],
            |row| row.get::<_, i64>(0),
        )?;
        if group_pending >= 10 || user_pending >= 10 {
            bail!("Telegram proposal limit reached (maximum 10 pending per group and user)");
        }
        tx.execute(
            "INSERT INTO telegram_proposals
             (id,group_id,user_id,action,payload_json,state,expires_at,created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,'pending_admin',?6,?7,?7)",
            params![
                id,
                group_id,
                user_id,
                action,
                payload_json,
                now.saturating_add(ttl_secs),
                now
            ],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn telegram_proposal(&self, id: &str) -> Result<Option<TelegramProposal>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT id,group_id,user_id,action,payload_json,state,expires_at,created_at
             FROM telegram_proposals WHERE id=?1",
            params![id],
            |row| {
                let raw: String = row.get(4)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    raw,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            },
        )
        .optional()?
        .map(
            |(id, group_id, user_id, action, raw, state, expires_at, created_at)| {
                Ok(TelegramProposal {
                    id,
                    group_id,
                    user_id,
                    action,
                    payload: serde_json::from_str(&raw)
                        .context("parse Telegram proposal payload")?,
                    state,
                    expires_at,
                    created_at,
                })
            },
        )
        .transpose()
    }

    pub fn transition_telegram_proposal(&self, id: &str, from: &str, to: &str) -> Result<bool> {
        let allowed = matches!(
            (from, to),
            ("pending_admin", "approved" | "denied" | "expired" | "stale")
                | ("approved", "executing" | "stale" | "denied" | "expired")
                | ("executing", "completed" | "failed" | "stale")
        );
        if !allowed {
            bail!("invalid Telegram proposal transition {from} -> {to}");
        }
        let conn = self.connection()?;
        Ok(conn.execute(
            "UPDATE telegram_proposals SET state=?3,updated_at=?4 WHERE id=?1 AND state=?2",
            params![id, from, to, now_unix()],
        )? == 1)
    }

    pub fn arm_telegram_proposal_final(&self, id: &str) -> Result<bool> {
        let conn = self.connection()?;
        Ok(conn.execute(
            "UPDATE telegram_proposals SET expires_at=?2,updated_at=?1
             WHERE id=?3 AND state='approved'",
            params![now_unix(), now_unix().saturating_add(60), id],
        )? == 1)
    }

    pub fn expire_telegram_proposals(&self) -> Result<u64> {
        let conn = self.connection()?;
        Ok(conn.execute(
            "UPDATE telegram_proposals SET state='expired',updated_at=?1
             WHERE state IN ('pending_admin','approved') AND expires_at<=?1",
            params![now_unix()],
        )? as u64)
    }

    /// Never replay a destructive callback after a process crash. Mark in-flight actions for
    /// manual review and expire stale confirmations instead.
    pub fn recover_actions(&self) -> Result<(u64, u64)> {
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let interrupted = tx.execute(
            "UPDATE pending_actions SET state='interrupted', updated_at=?1
             WHERE state='executing'",
            params![now],
        )?;
        let expired = tx.execute(
            "UPDATE pending_actions SET state='expired', updated_at=?1
             WHERE state='pending_confirmation' AND expires_at <= ?1",
            params![now],
        )?;
        let proposal_interrupted = tx.execute(
            "UPDATE telegram_proposals SET state='stale',updated_at=?1
             WHERE state='executing'",
            params![now],
        )?;
        let proposal_expired = tx.execute(
            "UPDATE telegram_proposals SET state='expired',updated_at=?1
             WHERE state IN ('pending_admin','approved') AND expires_at<=?1",
            params![now],
        )?;
        tx.commit()?;
        Ok((
            interrupted.saturating_add(proposal_interrupted) as u64,
            expired.saturating_add(proposal_expired) as u64,
        ))
    }

    pub fn create_archive_job(&self, job: &ArchiveJobRecord) -> Result<()> {
        let reservation_key = legacy_archive_destination_reservation_key(&job.destination);
        match self.create_archive_job_with_reservation(job, &reservation_key)? {
            ArchiveJobCreateOutcome::Created | ArchiveJobCreateOutcome::ExistingHash => Ok(()),
            ArchiveJobCreateOutcome::DestinationReserved => bail!(
                "archive destination is already reserved by another unfinished job: {}",
                job.destination
            ),
        }
    }

    /// Insert a new job and its destination reservation in one immediate transaction. A caller
    /// using `suffix` may retry another destination only when `DestinationReserved` is returned;
    /// no partially inserted job or reservation is left behind.
    pub fn create_archive_job_with_reservation(
        &self,
        job: &ArchiveJobRecord,
        reservation_key: &str,
    ) -> Result<ArchiveJobCreateOutcome> {
        ArchiveJobState::parse(&job.state)?;
        validate_library_id(&job.library_id)?;
        if job.library_kind.is_empty() || job.route_source.is_empty() {
            bail!("archive library kind and route source cannot be empty");
        }
        if !matches!(job.library_kind.as_str(), "local" | "rclone_mount") {
            bail!("unsupported archive library kind {:?}", job.library_kind);
        }
        if job.next_attempt < 0 {
            bail!("archive next_attempt cannot be negative");
        }
        if !matches!(job.layout_version, 1 | 2) {
            bail!("unsupported archive layout version {}", job.layout_version);
        }
        serde_json::from_str::<serde_json::Value>(&job.target_snapshot_json)
            .context("archive target snapshot must be valid JSON")?;
        validate_archive_destination_reservation(reservation_key, &job.destination)?;
        let catalog_revision = i64::try_from(job.catalog_revision)
            .context("archive catalog revision exceeds SQLite range")?;
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx
            .query_row(
                "SELECT 1 FROM archive_jobs WHERE hash=?1",
                params![job.hash],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .is_some()
        {
            tx.commit()?;
            return Ok(ArchiveJobCreateOutcome::ExistingHash);
        }

        if archive_state_holds_destination(&job.state) {
            let owner = tx
                .query_row(
                    "SELECT hash FROM archive_destination_reservations
                     WHERE reservation_key=?1",
                    params![reservation_key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if owner.as_deref().is_some_and(|hash| hash != job.hash) {
                tx.commit()?;
                return Ok(ArchiveJobCreateOutcome::DestinationReserved);
            }
            // A reservation without its owning job can only be stale residue from a manually
            // interrupted development migration. The immediate transaction makes this repair
            // indivisible from the replacement job insert.
            tx.execute(
                "DELETE FROM archive_destination_reservations WHERE hash=?1",
                params![job.hash],
            )?;
            tx.execute(
                "INSERT INTO archive_destination_reservations
                 (reservation_key, hash, job_id, destination, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![reservation_key, job.hash, job.id, job.destination, now],
            )?;
        }

        let inserted = tx.execute(
            "INSERT INTO archive_jobs
             (id, hash, state, source, destination, staging, manifest_json, codec_ok,
              library_id, library_kind, catalog_revision, catalog_digest, route_source,
              target_snapshot_json, attempts, next_attempt, layout_version, display_name,
              created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                     ?14, ?15, ?16, ?17, ?18, ?19, ?19)",
            params![
                job.id,
                job.hash,
                job.state,
                job.source,
                job.destination,
                job.staging,
                job.manifest_json,
                i64::from(job.codec_ok),
                job.library_id,
                job.library_kind,
                catalog_revision,
                job.catalog_digest,
                job.route_source,
                job.target_snapshot_json,
                i64::from(job.attempts),
                job.next_attempt,
                i64::from(job.layout_version),
                truncate(&job.display_name, 500),
                now
            ],
        )?;
        if inserted != 1 {
            bail!("archive job insert did not create exactly one row");
        }
        tx.commit()?;
        Ok(ArchiveJobCreateOutcome::Created)
    }

    pub fn archive_job(&self, hash: &str) -> Result<Option<ArchiveJobRecord>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT id, hash, state, source, destination, staging, manifest_json, codec_ok,
                    last_error, library_id, library_kind, catalog_revision, catalog_digest,
                    route_source, target_snapshot_json, attempts, next_attempt,
                    layout_version, display_name, created_at, updated_at
             FROM archive_jobs WHERE hash=?1",
            params![hash],
            archive_job_from_row,
        )
        .optional()
        .context("read archive job")
    }

    /// Advance a durable archive phase using a legal compare-and-swap transition. Successful
    /// phase progress clears the prior phase's retry budget and error.
    pub fn transition_archive_state(
        &self,
        hash: &str,
        expected: ArchiveJobState,
        next: ArchiveJobState,
    ) -> Result<bool> {
        if !expected.may_transition_to(next) {
            bail!(
                "illegal archive state transition {} -> {}",
                expected.as_str(),
                next.as_str()
            );
        }
        if expected == ArchiveJobState::Planned && next == ArchiveJobState::Detaching {
            bail!("planned -> detaching requires an atomic archive route claim");
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE archive_jobs
             SET state=?3, attempts=0, next_attempt=0, last_error=NULL, updated_at=?4
             WHERE hash=?1 AND state=?2",
            params![hash, expected.as_str(), next.as_str(), now_unix()],
        )?;
        if changed == 1 && !archive_state_holds_destination(next.as_str()) {
            tx.execute(
                "DELETE FROM archive_destination_reservations WHERE hash=?1",
                params![hash],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Atomically acquire the sole right to invoke qBittorrent's delete-without-files API.
    /// The catalog is separately held under a shared lock by the caller; this immediate SQLite
    /// transaction closes the assignment/claim race.
    pub fn claim_archive_detach(
        &self,
        hash: &str,
        expected_library_id: &str,
        expected_catalog_digest: &str,
        expected_route_source: &str,
        current_assignment_epoch: u64,
    ) -> Result<bool> {
        validate_library_id(expected_library_id)?;
        let hash = normalize_full_torrent_hash(hash)?;
        let current_assignment_epoch = i64::try_from(current_assignment_epoch)
            .context("assignment epoch exceeds SQLite range")?;
        if !matches!(expected_route_source, "assignment" | "global" | "legacy") {
            bail!("unsupported archive route source {expected_route_source:?}");
        }

        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let route_matches = match expected_route_source {
            "assignment" => tx
                .query_row(
                    "SELECT library_id FROM torrent_library_assignments
                     WHERE hash=?1 AND assignment_epoch >= ?2",
                    params![hash, current_assignment_epoch],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .is_some_and(|library_id| library_id == expected_library_id),
            "global" => tx
                .query_row(
                    "SELECT 1 FROM torrent_library_assignments
                     WHERE hash=?1 AND assignment_epoch >= ?2",
                    params![hash, current_assignment_epoch],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_none(),
            "legacy" => true,
            _ => unreachable!(),
        };
        let reservation_matches = tx
            .query_row(
                "SELECT 1
                 FROM archive_destination_reservations r
                 JOIN archive_jobs j ON j.hash=r.hash AND j.id=r.job_id
                 WHERE j.hash=?1 AND j.state='planned' AND r.destination=j.destination",
                params![hash],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .is_some();
        let changed = if route_matches && reservation_matches {
            tx.execute(
                "UPDATE archive_jobs
                 SET state='detaching', attempts=0, next_attempt=0, last_error=NULL, updated_at=?5
                 WHERE hash=?1 AND state='planned' AND library_id=?2
                   AND catalog_digest=?3 AND route_source=?4",
                params![
                    hash,
                    expected_library_id,
                    expected_catalog_digest,
                    expected_route_source,
                    now
                ],
            )? == 1
        } else {
            false
        };
        tx.commit()?;
        Ok(changed)
    }

    pub fn update_archive_target_snapshot_if_state(
        &self,
        hash: &str,
        expected: ArchiveJobState,
        snapshot_json: &str,
    ) -> Result<bool> {
        if expected != ArchiveJobState::Optimized {
            bail!("archive target snapshot can only be extended during optimized phase");
        }
        serde_json::from_str::<serde_json::Value>(snapshot_json)
            .context("archive target snapshot must be valid JSON")?;
        let conn = self.connection()?;
        let changed = conn.execute(
            "UPDATE archive_jobs SET target_snapshot_json=?3, updated_at=?4
             WHERE hash=?1 AND state=?2",
            params![hash, expected.as_str(), snapshot_json, now_unix()],
        )?;
        Ok(changed == 1)
    }

    /// Retarget a job only while qBittorrent is still attached and no filesystem phase started.
    pub fn replan_archive_job(&self, job: &ArchiveJobRecord) -> Result<bool> {
        let reservation_key = legacy_archive_destination_reservation_key(&job.destination);
        match self.replan_archive_job_with_reservation(job, &reservation_key)? {
            ArchiveJobReplanOutcome::Replanned => Ok(true),
            ArchiveJobReplanOutcome::StateChanged => Ok(false),
            ArchiveJobReplanOutcome::DestinationReserved => bail!(
                "archive destination is already reserved by another unfinished job: {}",
                job.destination
            ),
        }
    }

    /// Atomically replace both a planned job's route snapshot and its destination reservation.
    /// The old reservation remains held if the new destination is unavailable or the CAS fails.
    pub fn replan_archive_job_with_reservation(
        &self,
        job: &ArchiveJobRecord,
        reservation_key: &str,
    ) -> Result<ArchiveJobReplanOutcome> {
        validate_library_id(&job.library_id)?;
        serde_json::from_str::<serde_json::Value>(&job.target_snapshot_json)
            .context("archive target snapshot must be valid JSON")?;
        validate_archive_destination_reservation(reservation_key, &job.destination)?;
        let revision = i64::try_from(job.catalog_revision)
            .context("archive catalog revision exceeds SQLite range")?;
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT id, state FROM archive_jobs WHERE hash=?1",
                params![job.hash],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if !current.is_some_and(|(id, state)| id == job.id && state == "planned") {
            tx.commit()?;
            return Ok(ArchiveJobReplanOutcome::StateChanged);
        }
        let owner = tx
            .query_row(
                "SELECT hash FROM archive_destination_reservations
                 WHERE reservation_key=?1",
                params![reservation_key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if owner.as_deref().is_some_and(|hash| hash != job.hash) {
            tx.commit()?;
            return Ok(ArchiveJobReplanOutcome::DestinationReserved);
        }

        tx.execute(
            "DELETE FROM archive_destination_reservations WHERE hash=?1",
            params![job.hash],
        )?;
        tx.execute(
            "INSERT INTO archive_destination_reservations
             (reservation_key, hash, job_id, destination, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![reservation_key, job.hash, job.id, job.destination, now],
        )?;
        let changed = tx.execute(
            "UPDATE archive_jobs SET destination=?2, staging=?3, library_id=?4,
                    library_kind=?5, catalog_revision=?6, catalog_digest=?7,
                    route_source=?8, target_snapshot_json=?9, updated_at=?10
             WHERE hash=?1 AND state='planned'",
            params![
                job.hash,
                job.destination,
                job.staging,
                job.library_id,
                job.library_kind,
                revision,
                job.catalog_digest,
                job.route_source,
                job.target_snapshot_json,
                now
            ],
        )?;
        if changed != 1 {
            bail!("archive job left planned state during its reservation transaction");
        }
        tx.commit()?;
        Ok(ArchiveJobReplanOutcome::Replanned)
    }

    /// Atomically replace an explicitly selected set of cancelled, never-detached jobs with new
    /// planned job identities. This is intentionally batch-shaped so a multi-hash migration is
    /// all-or-nothing after the caller finishes its qB/filesystem checks.
    pub fn replace_cancelled_archive_jobs(
        &self,
        replacements: &[CancelledArchiveJobReplacement],
    ) -> Result<()> {
        if replacements.is_empty() {
            bail!("cancelled archive rebuild requires at least one replacement");
        }
        let mut hashes = std::collections::HashSet::with_capacity(replacements.len());
        let mut ids = std::collections::HashSet::with_capacity(replacements.len());
        for item in replacements {
            let job = &item.replacement;
            crate::qb::validate_full_hash(&job.hash)?;
            validate_library_id(&job.library_id)?;
            if job.state != ArchiveJobState::Planned.as_str() || job.layout_version != 2 {
                bail!("cancelled archive replacement must be a layout-v2 planned job");
            }
            if !hashes.insert(job.hash.clone()) || !ids.insert(job.id.clone()) {
                bail!("cancelled archive replacements contain a duplicate hash or job id");
            }
            serde_json::from_str::<serde_json::Value>(&job.target_snapshot_json)
                .context("replacement archive target snapshot must be valid JSON")?;
            validate_archive_destination_reservation(&item.reservation_key, &job.destination)?;
            if item.audit_event_id.is_empty() || item.audit_message.is_empty() {
                bail!("cancelled archive replacement requires an audit event");
            }
        }

        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for item in replacements {
            let job = &item.replacement;
            let current = tx
                .query_row(
                    "SELECT id, state, target_snapshot_json FROM archive_jobs WHERE hash=?1",
                    params![job.hash],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            if current.as_ref()
                != Some(&(
                    item.expected_job_id.clone(),
                    ArchiveJobState::Cancelled.as_str().to_string(),
                    item.expected_target_snapshot_json.clone(),
                ))
            {
                bail!(
                    "archive job {} is no longer the expected cancelled pre-detach task",
                    job.hash
                );
            }
            let id_owner = tx
                .query_row(
                    "SELECT hash FROM archive_jobs WHERE id=?1 AND hash<>?2",
                    params![job.id, job.hash],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if id_owner.is_some() {
                bail!("replacement archive job id is already in use");
            }
            let reservation_owner = tx
                .query_row(
                    "SELECT hash FROM archive_destination_reservations WHERE reservation_key=?1",
                    params![item.reservation_key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if reservation_owner
                .as_deref()
                .is_some_and(|owner| owner != job.hash)
            {
                bail!(
                    "archive destination is reserved by another job: {}",
                    job.destination
                );
            }
        }

        for item in replacements {
            let job = &item.replacement;
            let catalog_revision = i64::try_from(job.catalog_revision)
                .context("archive catalog revision exceeds SQLite range")?;
            tx.execute(
                "DELETE FROM archive_destination_reservations WHERE hash=?1",
                params![job.hash],
            )?;
            tx.execute(
                "INSERT INTO archive_destination_reservations
                 (reservation_key, hash, job_id, destination, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![item.reservation_key, job.hash, job.id, job.destination, now],
            )?;
            let changed = tx.execute(
                "UPDATE archive_jobs SET id=?2, state='planned', source=?3, destination=?4,
                        staging=?5, manifest_json=?6, codec_ok=?7, last_error=NULL,
                        library_id=?8, library_kind=?9, catalog_revision=?10,
                        catalog_digest=?11, route_source=?12, target_snapshot_json=?13,
                        attempts=0, next_attempt=0, layout_version=2, display_name=?14,
                        created_at=?15, updated_at=?15
                 WHERE hash=?1 AND id=?16 AND state='cancelled' AND target_snapshot_json=?17",
                params![
                    job.hash,
                    job.id,
                    job.source,
                    job.destination,
                    job.staging,
                    job.manifest_json,
                    i64::from(job.codec_ok),
                    job.library_id,
                    job.library_kind,
                    catalog_revision,
                    job.catalog_digest,
                    job.route_source,
                    job.target_snapshot_json,
                    truncate(&job.display_name, 500),
                    now,
                    item.expected_job_id,
                    item.expected_target_snapshot_json,
                ],
            )?;
            if changed != 1 {
                bail!("cancelled archive replacement lost its state/snapshot CAS");
            }
            tx.execute(
                "DELETE FROM archive_activity WHERE hash=?1",
                params![job.hash],
            )?;
            tx.execute(
                "INSERT INTO archive_job_events
                 (id, hash, job_id, phase, operation, level, message, created_at)
                 VALUES (?1, ?2, ?3, 'planned', 'fingerprint_rebuild', 'warning', ?4, ?5)",
                params![
                    item.audit_event_id,
                    job.hash,
                    job.id,
                    truncate(&item.audit_message, 2000),
                    now
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Repair or verify the reservation of an already-persisted unfinished job. This is used at
    /// every destructive recovery boundary so pre-reservation databases fail closed rather than
    /// allowing two historical jobs to publish the same destination.
    pub fn ensure_archive_destination_reservation(
        &self,
        job: &ArchiveJobRecord,
        reservation_key: &str,
    ) -> Result<bool> {
        validate_archive_destination_reservation(reservation_key, &job.destination)?;
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT id, state, destination FROM archive_jobs WHERE hash=?1",
                params![job.hash],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
            .context("archive job disappeared while ensuring its destination reservation")?;
        if current.0 != job.id || current.2 != job.destination {
            bail!("archive job changed while ensuring its destination reservation");
        }
        if !archive_state_holds_destination(&current.1) {
            bail!(
                "terminal archive state {:?} cannot hold a destination reservation",
                current.1
            );
        }
        let owner = tx
            .query_row(
                "SELECT hash FROM archive_destination_reservations
                 WHERE reservation_key=?1",
                params![reservation_key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if owner.as_deref().is_some_and(|hash| hash != job.hash) {
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM archive_destination_reservations WHERE hash=?1",
            params![job.hash],
        )?;
        tx.execute(
            "INSERT INTO archive_destination_reservations
             (reservation_key, hash, job_id, destination, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![reservation_key, job.hash, job.id, job.destination, now],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Schedule a retry without losing the immutable backend snapshot captured by the job.
    pub fn schedule_archive_retry(&self, hash: &str, error: &str, delay_secs: i64) -> Result<bool> {
        let now = now_unix();
        let conn = self.connection()?;
        let changed = conn.execute(
            "UPDATE archive_jobs
             SET attempts=attempts+1, next_attempt=?2, last_error=?3, updated_at=?4
             WHERE hash=?1 AND state IN
               ('planned', 'detaching', 'detached', 'optimized', 'committed', 'cleaning')",
            params![
                hash,
                now.saturating_add(delay_secs.max(0)),
                truncate(error, 2000),
                now
            ],
        )?;
        Ok(changed == 1)
    }

    /// Permanently stop automatic recovery of an uncommitted rclone job created by the legacy
    /// copy-into-final protocol. The destination reservation is deliberately retained: an
    /// operator must inspect the remote staging/final paths before the name can be reused.
    pub fn park_legacy_rclone_archive_needs_attention(
        &self,
        hash: &str,
        expected: ArchiveJobState,
        error: &str,
    ) -> Result<bool> {
        if !matches!(
            expected,
            ArchiveJobState::Planned
                | ArchiveJobState::Detaching
                | ArchiveJobState::Detached
                | ArchiveJobState::Optimized
        ) {
            bail!(
                "only an uncommitted legacy rclone archive may be parked; found {}",
                expected.as_str()
            );
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT state, library_kind, target_snapshot_json
                 FROM archive_jobs WHERE hash=?1",
                params![hash],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((state, library_kind, snapshot_json)) = current else {
            tx.commit()?;
            return Ok(false);
        };
        if state != expected.as_str() {
            tx.commit()?;
            return Ok(false);
        }
        if library_kind != "rclone_mount" {
            bail!("only a legacy rclone archive may be parked as needs_attention");
        }
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot_json)
            .context("parse archive target snapshot before parking legacy rclone job")?;
        let protocol = snapshot
            .get("publish_protocol")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("copy_marker_v1");
        if protocol != "copy_marker_v1" {
            bail!("only a copy_marker_v1 rclone archive may be parked as legacy");
        }
        let changed = tx.execute(
            "UPDATE archive_jobs
             SET state='needs_attention', attempts=0, next_attempt=0, last_error=?3,
                 updated_at=?4
             WHERE hash=?1 AND state=?2 AND library_kind='rclone_mount'",
            params![hash, expected.as_str(), truncate(error, 2000), now_unix()],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Stop automatic processing when an incomplete-rename transaction can no longer prove that
    /// its final directory was published atomically. The destination reservation is retained so
    /// no later job can claim or merge with the path while an operator inspects the remote state.
    pub fn park_rclone_publish_needs_attention(
        &self,
        hash: &str,
        expected: ArchiveJobState,
        error: &str,
    ) -> Result<bool> {
        if !matches!(
            expected,
            ArchiveJobState::Optimized | ArchiveJobState::Committed | ArchiveJobState::Cleaning
        ) {
            bail!(
                "only an active rclone publish may be parked; found {}",
                expected.as_str()
            );
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT state, library_kind, target_snapshot_json
                 FROM archive_jobs WHERE hash=?1",
                params![hash],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((state, library_kind, snapshot_json)) = current else {
            tx.commit()?;
            return Ok(false);
        };
        if state != expected.as_str() {
            tx.commit()?;
            return Ok(false);
        }
        if library_kind != "rclone_mount" {
            bail!("only an rclone archive may be parked after an unsafe publish");
        }
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot_json)
            .context("parse archive target snapshot before parking unsafe rclone publish")?;
        if snapshot
            .get("publish_protocol")
            .and_then(serde_json::Value::as_str)
            != Some("incomplete_rename_v2")
        {
            bail!("only an incomplete_rename_v2 archive may be parked after an unsafe publish");
        }
        let changed = tx.execute(
            "UPDATE archive_jobs
             SET state='needs_attention', attempts=0, next_attempt=0, last_error=?3,
                 updated_at=?4
             WHERE hash=?1 AND state=?2 AND library_kind='rclone_mount'",
            params![hash, expected.as_str(), truncate(error, 2000), now_unix()],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Upgrade only the publish-protocol discriminator of a detached legacy rclone snapshot.
    /// Detached is the last durable phase at which no remote archive command has started.
    pub fn upgrade_detached_legacy_rclone_publish_protocol(
        &self,
        hash: &str,
        expected_snapshot_json: &str,
        replacement_snapshot_json: &str,
    ) -> Result<bool> {
        let mut expected: serde_json::Value = serde_json::from_str(expected_snapshot_json)
            .context("parse expected legacy rclone snapshot")?;
        let mut replacement: serde_json::Value = serde_json::from_str(replacement_snapshot_json)
            .context("parse replacement rclone snapshot")?;
        let expected_object = expected
            .as_object_mut()
            .context("legacy rclone snapshot must be a JSON object")?;
        let expected_protocol = expected_object
            .remove("publish_protocol")
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "copy_marker_v1".to_string());
        let replacement_object = replacement
            .as_object_mut()
            .context("replacement rclone snapshot must be a JSON object")?;
        let replacement_protocol = replacement_object
            .remove("publish_protocol")
            .and_then(|value| value.as_str().map(str::to_string));
        if expected_protocol != "copy_marker_v1"
            || replacement_protocol.as_deref() != Some("incomplete_rename_v2")
            || expected != replacement
        {
            bail!(
                "detached legacy rclone upgrade may only change publish_protocol from copy_marker_v1 to incomplete_rename_v2"
            );
        }
        let conn = self.connection()?;
        let changed = conn.execute(
            "UPDATE archive_jobs SET target_snapshot_json=?3, updated_at=?4
             WHERE hash=?1 AND state='detached' AND library_kind='rclone_mount'
               AND target_snapshot_json=?2",
            params![
                hash,
                expected_snapshot_json,
                replacement_snapshot_json,
                now_unix()
            ],
        )?;
        Ok(changed == 1)
    }

    pub fn reset_archive_retry(&self, hash: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE archive_jobs
             SET attempts=0, next_attempt=0, last_error=NULL, updated_at=?2 WHERE hash=?1",
            params![hash, now_unix()],
        )?;
        Ok(())
    }

    pub fn pending_archive_jobs(&self) -> Result<Vec<ArchiveJobRecord>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, hash, state, source, destination, staging, manifest_json, codec_ok,
                    last_error, library_id, library_kind, catalog_revision, catalog_digest,
                    route_source, target_snapshot_json, attempts, next_attempt,
                    layout_version, display_name, created_at, updated_at
             FROM archive_jobs WHERE state NOT IN ('completed', 'cancelled') ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], archive_job_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read archive jobs")
    }

    /// Jobs eligible for retry now. `pending_archive_jobs` intentionally continues to include
    /// delayed jobs for operator status and backward-compatible reconciliation.
    pub fn ready_archive_jobs(&self) -> Result<Vec<ArchiveJobRecord>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, hash, state, source, destination, staging, manifest_json, codec_ok,
                    last_error, library_id, library_kind, catalog_revision, catalog_digest,
                    route_source, target_snapshot_json, attempts, next_attempt,
                    layout_version, display_name, created_at, updated_at
             FROM archive_jobs
             WHERE state IN
               ('planned', 'detaching', 'detached', 'optimized', 'committed', 'cleaning')
               AND next_attempt <= ?1
             ORDER BY created_at LIMIT 1",
        )?;
        let rows = stmt.query_map(params![now_unix()], archive_job_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read ready archive jobs")
    }

    pub fn set_archive_activity(&self, activity: &ArchiveActivity) -> Result<()> {
        validate_archive_activity(activity)?;
        let (progress_current, progress_total, progress_unit) = match &activity.progress {
            Some(progress) => (
                Some(
                    i64::try_from(progress.current)
                        .context("archive progress exceeds SQLite range")?,
                ),
                Some(
                    i64::try_from(progress.total)
                        .context("archive progress exceeds SQLite range")?,
                ),
                Some(progress.unit.as_str()),
            ),
            None => (None, None, None),
        };
        let now = now_unix();
        let started_at = if activity.started_at > 0 {
            activity.started_at
        } else {
            now
        };
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO archive_activity
             (hash, job_id, name, library_id, phase, operation, status, detail,
              progress_current, progress_total, progress_unit, current_item, started_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(hash) DO UPDATE SET
               job_id=excluded.job_id,
               name=excluded.name,
               library_id=excluded.library_id,
               phase=excluded.phase,
               operation=excluded.operation,
               status=excluded.status,
               detail=excluded.detail,
               progress_current=excluded.progress_current,
               progress_total=excluded.progress_total,
               progress_unit=excluded.progress_unit,
               current_item=excluded.current_item,
               started_at=CASE
                 WHEN archive_activity.operation=excluded.operation THEN archive_activity.started_at
                 ELSE excluded.started_at
               END,
               updated_at=excluded.updated_at",
            params![
                activity.hash,
                activity.job_id,
                truncate(&activity.name, 500),
                activity.library_id,
                activity.phase,
                activity.operation,
                activity.status,
                activity
                    .detail
                    .as_deref()
                    .map(|value| truncate(value, 2000)),
                progress_current,
                progress_total,
                progress_unit,
                activity
                    .current_item
                    .as_deref()
                    .map(|value| truncate(value, 500)),
                started_at,
                now
            ],
        )?;
        Ok(())
    }

    pub fn clear_archive_activity(&self, hash: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute("DELETE FROM archive_activity WHERE hash=?1", params![hash])?;
        Ok(())
    }

    pub fn archive_activities(&self, limit: usize) -> Result<Vec<ArchiveActivity>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT hash, job_id, name, library_id, phase, operation, status, detail,
                    progress_current, progress_total, progress_unit, current_item,
                    started_at, updated_at
             FROM archive_activity
             ORDER BY CASE status
               WHEN 'blocked' THEN 0 WHEN 'retry_wait' THEN 1 WHEN 'running' THEN 2
               WHEN 'queued' THEN 3 ELSE 4 END, updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], archive_activity_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read archive activity")
    }

    pub fn record_archive_event(&self, event: &ArchiveEvent) -> Result<()> {
        validate_archive_operation(&event.operation)?;
        if !matches!(event.level.as_str(), "info" | "warning" | "error") {
            bail!("unsupported archive event level {:?}", event.level);
        }
        let (progress_current, progress_total, progress_unit) = match &event.progress {
            Some(progress) => (
                Some(
                    i64::try_from(progress.current)
                        .context("archive progress exceeds SQLite range")?,
                ),
                Some(
                    i64::try_from(progress.total)
                        .context("archive progress exceeds SQLite range")?,
                ),
                Some(progress.unit.as_str()),
            ),
            None => (None, None, None),
        };
        let created_at = if event.created_at > 0 {
            event.created_at
        } else {
            now_unix()
        };
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO archive_job_events
             (id, hash, job_id, phase, operation, level, message,
              progress_current, progress_total, progress_unit, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                event.id,
                event.hash,
                event.job_id,
                event.phase,
                event.operation,
                event.level,
                truncate(&event.message, 2000),
                progress_current,
                progress_total,
                progress_unit,
                created_at
            ],
        )?;
        tx.execute(
            "DELETE FROM archive_job_events
             WHERE hash=?1 AND id NOT IN (
               SELECT id FROM archive_job_events WHERE hash=?1
               ORDER BY created_at DESC, id DESC LIMIT ?2
             )",
            params![event.hash, ARCHIVE_EVENT_LIMIT_PER_JOB],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn archive_events(&self, hash: Option<&str>, limit: usize) -> Result<Vec<ArchiveEvent>> {
        let conn = self.connection()?;
        let sql = if hash.is_some() {
            "SELECT id, hash, job_id, phase, operation, level, message,
                    progress_current, progress_total, progress_unit, created_at
             FROM archive_job_events WHERE hash=?1
             ORDER BY created_at DESC, id DESC LIMIT ?2"
        } else {
            "SELECT id, hash, job_id, phase, operation, level, message,
                    progress_current, progress_total, progress_unit, created_at
             FROM archive_job_events
             ORDER BY created_at DESC, id DESC LIMIT ?2"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = if let Some(hash) = hash {
            stmt.query_map(params![hash, limit as i64], archive_event_from_row)?
        } else {
            stmt.query_map(params!["", limit as i64], archive_event_from_row)?
        };
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read archive events")
    }

    /// Count distinct archive transactions completed at or after `since`.
    ///
    /// The status dashboard calls this on every refresh, so aggregation stays
    /// inside SQLite instead of loading and deduplicating event history.
    pub fn recent_archive_completion_count(&self, since: i64) -> Result<usize> {
        let conn = self.connection()?;
        let count = conn.query_row(
            "SELECT COUNT(DISTINCT hash) FROM archive_job_events
             WHERE operation='complete' AND created_at >= ?1",
            params![since],
            |row| row.get::<_, i64>(0),
        )?;
        usize::try_from(count).context("recent archive completion count exceeds usize")
    }

    pub fn replace_archive_candidates(&self, candidates: &[ArchiveCandidate]) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM archive_candidates", [])?;
        for candidate in candidates {
            validate_archive_operation(&candidate.operation)?;
            validate_activity_status(&candidate.status)?;
            tx.execute(
                "INSERT INTO archive_candidates
                 (hash, name, library_id, status, operation, detail, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    candidate.hash,
                    truncate(&candidate.name, 500),
                    candidate.library_id,
                    candidate.status,
                    candidate.operation,
                    candidate
                        .detail
                        .as_deref()
                        .map(|value| truncate(value, 2000)),
                    if candidate.updated_at > 0 {
                        candidate.updated_at
                    } else {
                        now_unix()
                    }
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn archive_candidates(&self, limit: usize) -> Result<Vec<ArchiveCandidate>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT hash, name, library_id, status, operation, detail, updated_at
             FROM archive_candidates ORDER BY updated_at DESC, hash LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(ArchiveCandidate {
                hash: row.get(0)?,
                name: row.get(1)?,
                library_id: row.get(2)?,
                status: row.get(3)?,
                operation: row.get(4)?,
                detail: row.get(5)?,
                updated_at: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read archive candidates")
    }

    /// Persist Telegram updates before acknowledging a webhook or advancing polling offset.
    pub fn enqueue_telegram_updates(
        &self,
        updates: &[TelegramUpdateInput],
        next_offset: Option<i64>,
    ) -> Result<usize> {
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut unresolved = tx.query_row(
            "SELECT COUNT(*) FROM telegram_updates
             WHERE state IN ('pending','processing','retry_wait','interrupted','needs_review','dead_letter')",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let mut inserted = 0usize;
        for update in updates {
            if update.update_id < 0 || !matches!(update.kind.as_str(), "read_only" | "mutation") {
                bail!("invalid Telegram update envelope");
            }
            if tx
                .query_row(
                    "SELECT 1 FROM telegram_updates WHERE update_id=?1",
                    params![update.update_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some()
            {
                continue;
            }
            if unresolved >= TELEGRAM_UPDATE_QUEUE_LIMIT {
                bail!("Telegram update queue is full");
            }
            let action_json = serde_json::to_string(&update.action)?;
            if action_json.len() > 256 * 1024 {
                bail!("normalized Telegram update exceeds 256 KiB");
            }
            tx.execute(
                "INSERT INTO telegram_updates
                 (update_id, kind, action_json, state, attempts, next_attempt, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'pending', 0, 0, ?4, ?4)",
                params![update.update_id, update.kind, action_json, now],
            )?;
            inserted += 1;
            unresolved += 1;
        }
        if let Some(offset) = next_offset {
            tx.execute(
                "INSERT INTO metadata(key, value) VALUES ('telegram_offset', ?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![offset.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn claim_next_telegram_update(&self) -> Result<Option<TelegramUpdateRecord>> {
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next = tx
            .query_row(
                "SELECT update_id, kind, action_json, state, attempts, next_attempt,
                        last_error, created_at, updated_at
                 FROM telegram_updates
                 WHERE state IN ('pending','retry_wait') AND next_attempt<=?1
                 ORDER BY update_id LIMIT 1",
                params![now],
                telegram_update_from_row,
            )
            .optional()?;
        let Some(mut update) = next else {
            tx.commit()?;
            return Ok(None);
        };
        let changed = tx.execute(
            "UPDATE telegram_updates SET state='processing', updated_at=?2
             WHERE update_id=?1 AND state IN ('pending','retry_wait')",
            params![update.update_id, now],
        )?;
        if changed != 1 {
            bail!("Telegram update claim lost its state transition");
        }
        tx.commit()?;
        update.state = "processing".to_string();
        update.updated_at = now;
        Ok(Some(update))
    }

    pub fn complete_telegram_update(&self, update_id: i64) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE telegram_updates
             SET state='completed', action_json=NULL, last_error=NULL, updated_at=?2
             WHERE update_id=?1 AND state='processing'",
            params![update_id, now_unix()],
        )?;
        Ok(())
    }

    pub fn fail_telegram_update(
        &self,
        update: &TelegramUpdateRecord,
        error: &str,
        retryable: bool,
    ) -> Result<()> {
        const BACKOFF: [i64; 8] = [1, 5, 30, 120, 600, 1800, 3600, 7200];
        let attempts = update.attempts.saturating_add(1);
        let state = if update.kind == "mutation" {
            "needs_review"
        } else if retryable && attempts < 12 {
            "retry_wait"
        } else {
            "dead_letter"
        };
        let delay = BACKOFF[(update.attempts as usize).min(BACKOFF.len() - 1)];
        let now = now_unix();
        let conn = self.connection()?;
        conn.execute(
            "UPDATE telegram_updates SET state=?2, attempts=?3, next_attempt=?4,
                    last_error=?5, updated_at=?6
             WHERE update_id=?1 AND state='processing'",
            params![
                update.update_id,
                state,
                i64::from(attempts),
                now.saturating_add(delay),
                truncate(error, 2000),
                now
            ],
        )?;
        Ok(())
    }

    /// Read-only commands are safe to replay. Mutating updates interrupted mid-handler must be
    /// reviewed because the external effect may have happened before the crash.
    pub fn recover_telegram_updates(&self) -> Result<(u64, u64)> {
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let replayed = tx.execute(
            "UPDATE telegram_updates SET state='pending', next_attempt=0,
                    last_error='worker interrupted before completion', updated_at=?1
             WHERE state='processing' AND kind='read_only'",
            params![now],
        )?;
        let review = tx.execute(
            "UPDATE telegram_updates SET state='needs_review',
                    last_error='mutation interrupted; external outcome requires review', updated_at=?1
             WHERE state='processing' AND kind='mutation'",
            params![now],
        )?;
        tx.commit()?;
        Ok((replayed as u64, review as u64))
    }

    pub fn unresolved_telegram_updates(&self, limit: usize) -> Result<Vec<TelegramUpdateRecord>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT update_id, kind, action_json, state, attempts, next_attempt,
                    last_error, created_at, updated_at
             FROM telegram_updates WHERE state!='completed'
             ORDER BY CASE state
               WHEN 'needs_review' THEN 0 WHEN 'dead_letter' THEN 1 WHEN 'interrupted' THEN 2
               WHEN 'retry_wait' THEN 3 WHEN 'processing' THEN 4 ELSE 5 END,
               update_id LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], telegram_update_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read Telegram update queue")
    }

    pub fn telegram_update_counts(&self) -> Result<std::collections::BTreeMap<String, u64>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT state, COUNT(*) FROM telegram_updates GROUP BY state ORDER BY state",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        rows.collect::<rusqlite::Result<_>>()
            .context("count Telegram updates")
    }

    pub fn set_telegram_transport_status(&self, status: &TelegramTransportStatus) -> Result<()> {
        if !matches!(status.mode.as_str(), "polling" | "webhook") {
            bail!("unsupported Telegram update mode {:?}", status.mode);
        }
        let remote_pending = i64::try_from(status.remote_pending)
            .context("Telegram remote pending count exceeds SQLite range")?;
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO telegram_transport_status
             (singleton, mode, receiver_state, registration_state, last_success_at,
              last_update_at, last_error_at, last_error, remote_pending, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(singleton) DO UPDATE SET
               mode=excluded.mode,
               receiver_state=excluded.receiver_state,
               registration_state=excluded.registration_state,
               last_success_at=excluded.last_success_at,
               last_update_at=excluded.last_update_at,
               last_error_at=excluded.last_error_at,
               last_error=excluded.last_error,
               remote_pending=excluded.remote_pending,
               updated_at=excluded.updated_at",
            params![
                status.mode,
                status.receiver_state,
                status.registration_state,
                status.last_success_at,
                status.last_update_at,
                status.last_error_at,
                status
                    .last_error
                    .as_deref()
                    .map(|value| truncate(value, 2000)),
                remote_pending,
                if status.updated_at > 0 {
                    status.updated_at
                } else {
                    now_unix()
                }
            ],
        )?;
        Ok(())
    }

    pub fn telegram_transport_status(&self) -> Result<Option<TelegramTransportStatus>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT mode, receiver_state, registration_state, last_success_at,
                    last_update_at, last_error_at, last_error, remote_pending, updated_at
             FROM telegram_transport_status WHERE singleton=1",
            [],
            |row| {
                let remote_pending = row.get::<_, i64>(7)?;
                Ok(TelegramTransportStatus {
                    mode: row.get(0)?,
                    receiver_state: row.get(1)?,
                    registration_state: row.get(2)?,
                    last_success_at: row.get(3)?,
                    last_update_at: row.get(4)?,
                    last_error_at: row.get(5)?,
                    last_error: row.get(6)?,
                    remote_pending: u64::try_from(remote_pending).unwrap_or(0),
                    updated_at: row.get(8)?,
                })
            },
        )
        .optional()
        .context("read Telegram transport status")
    }

    /// Stop automatic reconciliation without touching qBittorrent or any filesystem path.
    pub fn cancel_archive_job(&self, hash: &str) -> Result<bool> {
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE archive_jobs
             SET state='cancelled', attempts=0, next_attempt=0, last_error=NULL, updated_at=?2
             WHERE hash=?1 AND state IN ('planned', 'detached', 'optimized')",
            params![hash, now_unix()],
        )?;
        if changed == 1 {
            tx.execute(
                "DELETE FROM archive_destination_reservations WHERE hash=?1",
                params![hash],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    pub fn set_torrent_library_assignment(
        &self,
        hash: &str,
        library_id: &str,
        assignment_epoch: u64,
        name_snapshot: Option<&str>,
    ) -> Result<()> {
        let assignment = TorrentLibraryAssignmentUpsert {
            hash: hash.to_string(),
            library_id: library_id.to_string(),
            assignment_epoch,
            name_snapshot: name_snapshot.map(str::to_string),
        };
        self.set_torrent_library_assignments(std::slice::from_ref(&assignment))?;
        Ok(())
    }

    /// Set a group of torrent routes in one transaction. Every hash is validated before the
    /// transaction starts, so a malformed prefix cannot leave a partially updated assignment.
    pub fn set_torrent_library_assignments(
        &self,
        assignments: &[TorrentLibraryAssignmentUpsert],
    ) -> Result<usize> {
        let normalized = assignments
            .iter()
            .map(|assignment| {
                validate_library_id(&assignment.library_id)?;
                let epoch = i64::try_from(assignment.assignment_epoch)
                    .context("assignment epoch exceeds SQLite range")?;
                Ok((
                    normalize_full_torrent_hash(&assignment.hash)?,
                    epoch,
                    assignment,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (hash, epoch, assignment) in &normalized {
            ensure_archive_target_mutable(&tx, hash)?;
            tx.execute(
                "INSERT INTO torrent_library_assignments
                 (hash, library_id, assignment_epoch, name_snapshot, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(hash) DO UPDATE SET
                   library_id=excluded.library_id,
                   assignment_epoch=excluded.assignment_epoch,
                   name_snapshot=excluded.name_snapshot,
                   updated_at=excluded.updated_at",
                params![
                    hash,
                    assignment.library_id,
                    epoch,
                    assignment.name_snapshot,
                    now
                ],
            )?;
        }
        tx.commit()?;
        Ok(normalized.len())
    }

    pub fn torrent_library_assignment(
        &self,
        hash: &str,
    ) -> Result<Option<TorrentLibraryAssignment>> {
        self.torrent_library_assignment_at_epoch(hash, 0)
    }

    /// Return an assignment only when it belongs to the current (or a future) global epoch.
    /// Incrementing the catalog epoch therefore invalidates all old exceptions atomically.
    pub fn torrent_library_assignment_at_epoch(
        &self,
        hash: &str,
        current_epoch: u64,
    ) -> Result<Option<TorrentLibraryAssignment>> {
        let hash = normalize_full_torrent_hash(hash)?;
        let current_epoch =
            i64::try_from(current_epoch).context("assignment epoch exceeds SQLite range")?;
        let conn = self.connection()?;
        conn.query_row(
            "SELECT hash, library_id, assignment_epoch, name_snapshot, created_at, updated_at
             FROM torrent_library_assignments
             WHERE hash=?1 AND assignment_epoch >= ?2",
            params![hash, current_epoch],
            torrent_library_assignment_from_row,
        )
        .optional()
        .context("read torrent library assignment")
    }

    pub fn remove_torrent_library_assignment(&self, hash: &str) -> Result<bool> {
        let hashes = [hash.to_string()];
        Ok(self.remove_torrent_library_assignments(&hashes)? == 1)
    }

    /// Remove a group of routes atomically, but only while every corresponding archive target is
    /// still mutable. The immediate transaction serializes this check with detach claims.
    pub fn remove_torrent_library_assignments(&self, hashes: &[String]) -> Result<usize> {
        let normalized = hashes
            .iter()
            .map(|hash| normalize_full_torrent_hash(hash))
            .collect::<Result<Vec<_>>>()?;
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for hash in &normalized {
            ensure_archive_target_mutable(&tx, hash)?;
            if tx
                .query_row(
                    "SELECT 1 FROM torrent_library_assignments WHERE hash=?1",
                    params![hash],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_none()
            {
                bail!("torrent has no assignment: {hash}");
            }
        }
        let mut removed = 0;
        for hash in &normalized {
            removed += tx.execute(
                "DELETE FROM torrent_library_assignments WHERE hash=?1",
                params![hash],
            )?;
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn list_torrent_library_assignments(&self) -> Result<Vec<TorrentLibraryAssignment>> {
        self.list_torrent_library_assignments_at_epoch(0)
    }

    pub fn list_torrent_library_assignments_at_epoch(
        &self,
        current_epoch: u64,
    ) -> Result<Vec<TorrentLibraryAssignment>> {
        let current_epoch =
            i64::try_from(current_epoch).context("assignment epoch exceeds SQLite range")?;
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT hash, library_id, assignment_epoch, name_snapshot, created_at, updated_at
             FROM torrent_library_assignments WHERE assignment_epoch >= ?1
             ORDER BY updated_at DESC, hash",
        )?;
        let rows = stmt.query_map(params![current_epoch], torrent_library_assignment_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("list torrent library assignments")
    }

    pub fn prune_torrent_library_assignments_before(&self, current_epoch: u64) -> Result<u64> {
        let current_epoch =
            i64::try_from(current_epoch).context("assignment epoch exceeds SQLite range")?;
        let conn = self.connection()?;
        let removed = conn.execute(
            "DELETE FROM torrent_library_assignments WHERE assignment_epoch < ?1",
            params![current_epoch],
        )?;
        Ok(removed as u64)
    }

    /// Replace one library's index without ever exposing a partially scanned snapshot.
    pub fn replace_library_index(
        &self,
        library_id: &str,
        entries: &[LibraryIndexEntry],
    ) -> Result<LibrarySnapshotStatus> {
        validate_library_id(library_id)?;
        for entry in entries {
            validate_library_index_entry(library_id, entry)?;
        }
        let now = now_unix();
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM library_index_entries WHERE library_id=?1",
            params![library_id],
        )?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO library_index_entries
                 (library_id, normalized_code, name, search_name, relative_path, entry_kind,
                  size_bytes, modified_at, indexed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for entry in entries {
                insert.execute(params![
                    library_id,
                    normalize_search_text(&entry.normalized_code),
                    entry.name,
                    normalize_search_text(&entry.name),
                    entry.relative_path,
                    entry.entry_kind,
                    entry.size_bytes,
                    entry.modified_at,
                    now
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO library_snapshot_status
             (library_id, health_state, index_state, indexed_at, entry_count,
              snapshot_revision, updated_at)
             VALUES (?1, 'unknown', 'fresh', ?2, ?3, 1, ?2)
             ON CONFLICT(library_id) DO UPDATE SET
               index_state='fresh', index_message=NULL, indexed_at=excluded.indexed_at,
               entry_count=excluded.entry_count,
               snapshot_revision=library_snapshot_status.snapshot_revision+1,
               updated_at=excluded.updated_at",
            params![library_id, now, entries.len() as i64],
        )?;
        let status = query_library_snapshot_status(&tx, library_id)?
            .context("library status missing after index replacement")?;
        tx.commit()?;
        Ok(status)
    }

    /// Incrementally add or update an entry known to exist (for example after a successful
    /// archive). This does not mark a previously stale full snapshot as fresh.
    pub fn upsert_library_index_entry(&self, entry: &LibraryIndexEntry) -> Result<()> {
        validate_library_id(&entry.library_id)?;
        validate_library_index_entry(&entry.library_id, entry)?;
        let now = now_unix();
        let indexed_at = if entry.indexed_at > 0 {
            entry.indexed_at
        } else {
            now
        };
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO library_index_entries
             (library_id, normalized_code, name, search_name, relative_path, entry_kind,
              size_bytes, modified_at, indexed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(library_id, relative_path) DO UPDATE SET
               normalized_code=excluded.normalized_code, name=excluded.name,
               search_name=excluded.search_name, entry_kind=excluded.entry_kind,
               size_bytes=excluded.size_bytes, modified_at=excluded.modified_at,
               indexed_at=excluded.indexed_at",
            params![
                entry.library_id,
                normalize_search_text(&entry.normalized_code),
                entry.name,
                normalize_search_text(&entry.name),
                entry.relative_path,
                entry.entry_kind,
                entry.size_bytes,
                entry.modified_at,
                indexed_at
            ],
        )?;
        let entry_count = tx.query_row(
            "SELECT COUNT(*) FROM library_index_entries WHERE library_id=?1",
            params![entry.library_id],
            |row| row.get::<_, i64>(0),
        )?;
        tx.execute(
            "INSERT INTO library_snapshot_status
             (library_id, health_state, index_state, indexed_at, entry_count,
              snapshot_revision, updated_at)
             VALUES (?1, 'unknown', 'partial', ?2, ?3, 1, ?4)
             ON CONFLICT(library_id) DO UPDATE SET
               entry_count=excluded.entry_count,
               snapshot_revision=library_snapshot_status.snapshot_revision+1,
               updated_at=excluded.updated_at",
            params![entry.library_id, indexed_at, entry_count, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_library_index(&self, library_id: &str) -> Result<Vec<LibraryIndexEntry>> {
        validate_library_id(library_id)?;
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT library_id, normalized_code, name, relative_path, entry_kind,
                    size_bytes, modified_at, indexed_at
             FROM library_index_entries WHERE library_id=?1
             ORDER BY normalized_code, name, relative_path",
        )?;
        let rows = stmt.query_map(params![library_id], library_index_entry_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("list library index")
    }

    /// Search all libraries, or one selected library, using cached data only.
    pub fn query_library_index(
        &self,
        library_id: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<LibraryIndexEntry>> {
        if let Some(library_id) = library_id {
            validate_library_id(library_id)?;
        }
        let query = normalize_search_text(query);
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.connection()?;
        let sql_with_library =
            "SELECT library_id, normalized_code, name, relative_path, entry_kind,
                    size_bytes, modified_at, indexed_at
             FROM library_index_entries
             WHERE library_id=?1
               AND (instr(normalized_code, ?2) > 0 OR instr(search_name, ?2) > 0)
             ORDER BY CASE WHEN normalized_code=?2 THEN 0
                           WHEN instr(normalized_code, ?2)=1 THEN 1 ELSE 2 END,
                      normalized_code, name, relative_path LIMIT ?3";
        let sql_all = "SELECT library_id, normalized_code, name, relative_path, entry_kind,
                    size_bytes, modified_at, indexed_at
             FROM library_index_entries
             WHERE instr(normalized_code, ?1) > 0 OR instr(search_name, ?1) > 0
             ORDER BY CASE WHEN normalized_code=?1 THEN 0
                           WHEN instr(normalized_code, ?1)=1 THEN 1 ELSE 2 END,
                      normalized_code, library_id, name, relative_path LIMIT ?2";
        let rows = if let Some(library_id) = library_id {
            let mut stmt = conn.prepare(sql_with_library)?;
            let mapped = stmt.query_map(
                params![library_id, query, limit as i64],
                library_index_entry_from_row,
            )?;
            mapped
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("query selected library index")?
        } else {
            let mut stmt = conn.prepare(sql_all)?;
            let mapped =
                stmt.query_map(params![query, limit as i64], library_index_entry_from_row)?;
            mapped
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("query library indexes")?
        };
        Ok(rows)
    }

    pub fn library_index_entries_by_code(
        &self,
        normalized_code: &str,
    ) -> Result<Vec<LibraryIndexEntry>> {
        let normalized_code = normalize_search_text(normalized_code);
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT library_id, normalized_code, name, relative_path, entry_kind,
                    size_bytes, modified_at, indexed_at
             FROM library_index_entries WHERE normalized_code=?1
             ORDER BY library_id, name, relative_path",
        )?;
        let rows = stmt.query_map(params![normalized_code], library_index_entry_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("query library index by code")
    }

    /// Query only duplicate codes needed by the current pass. SQLite parameter batches are
    /// deliberately capped at 128 so a large torrent set never turns into one unbounded query or
    /// requires loading the complete media-library index into memory.
    pub fn library_index_entries_by_codes(
        &self,
        normalized_codes: &[String],
    ) -> Result<Vec<LibraryIndexEntry>> {
        let mut codes = normalized_codes
            .iter()
            .map(|code| normalize_search_text(code))
            .filter(|code| !code.is_empty())
            .collect::<Vec<_>>();
        codes.sort_unstable();
        codes.dedup();
        if codes.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.connection()?;
        let mut entries = Vec::new();
        for batch in codes.chunks(128) {
            let placeholders = std::iter::repeat_n("?", batch.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT library_id, normalized_code, name, relative_path, entry_kind,
                        size_bytes, modified_at, indexed_at
                 FROM library_index_entries
                 WHERE normalized_code IN ({placeholders})
                 ORDER BY normalized_code, library_id, name, relative_path"
            );
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map(
                rusqlite::params_from_iter(batch.iter()),
                library_index_entry_from_row,
            )?;
            entries.extend(
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .context("query targeted library index codes")?,
            );
        }
        Ok(entries)
    }

    pub fn set_library_snapshot_status(&self, status: &LibrarySnapshotStatus) -> Result<()> {
        validate_library_id(&status.library_id)?;
        if status.health_state.is_empty() || status.index_state.is_empty() {
            bail!("library health and index state cannot be empty");
        }
        let updated_at = if status.updated_at > 0 {
            status.updated_at
        } else {
            now_unix()
        };
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO library_snapshot_status
             (library_id, health_state, health_message, health_checked_at, index_state,
              index_message, indexed_at, entry_count, snapshot_revision, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(library_id) DO UPDATE SET
               health_state=excluded.health_state,
               health_message=excluded.health_message,
               health_checked_at=excluded.health_checked_at,
               index_state=excluded.index_state,
               index_message=excluded.index_message,
               indexed_at=excluded.indexed_at,
               entry_count=excluded.entry_count,
               snapshot_revision=excluded.snapshot_revision,
               updated_at=excluded.updated_at",
            params![
                status.library_id,
                status.health_state,
                status.health_message,
                status.health_checked_at,
                status.index_state,
                status.index_message,
                status.indexed_at,
                i64::try_from(status.entry_count)
                    .context("library entry count exceeds SQLite range")?,
                i64::try_from(status.snapshot_revision)
                    .context("library snapshot revision exceeds SQLite range")?,
                updated_at
            ],
        )?;
        Ok(())
    }

    pub fn set_library_health_status(
        &self,
        library_id: &str,
        health_state: &str,
        message: Option<&str>,
    ) -> Result<()> {
        validate_library_id(library_id)?;
        if health_state.is_empty() {
            bail!("library health state cannot be empty");
        }
        let now = now_unix();
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO library_snapshot_status
             (library_id, health_state, health_message, health_checked_at, index_state,
              entry_count, snapshot_revision, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'never', 0, 0, ?4)
             ON CONFLICT(library_id) DO UPDATE SET
               health_state=excluded.health_state,
               health_message=excluded.health_message,
               health_checked_at=CASE
                 WHEN library_snapshot_status.health_state=excluded.health_state
                   THEN COALESCE(
                     library_snapshot_status.health_checked_at,
                     excluded.health_checked_at
                   )
                 ELSE excluded.health_checked_at
               END,
               updated_at=excluded.updated_at",
            params![
                library_id,
                health_state,
                message.map(|v| truncate(v, 2000)),
                now
            ],
        )?;
        Ok(())
    }

    pub fn set_library_index_status(
        &self,
        library_id: &str,
        index_state: &str,
        message: Option<&str>,
    ) -> Result<()> {
        validate_library_id(library_id)?;
        if index_state.is_empty() {
            bail!("library index state cannot be empty");
        }
        let now = now_unix();
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO library_snapshot_status
             (library_id, health_state, index_state, index_message, entry_count,
              snapshot_revision, updated_at)
             VALUES (?1, 'unknown', ?2, ?3, 0, 0, ?4)
             ON CONFLICT(library_id) DO UPDATE SET
               index_state=excluded.index_state,
               index_message=excluded.index_message,
               updated_at=excluded.updated_at",
            params![
                library_id,
                index_state,
                message.map(|v| truncate(v, 2000)),
                now
            ],
        )?;
        Ok(())
    }

    pub fn library_snapshot_status(
        &self,
        library_id: &str,
    ) -> Result<Option<LibrarySnapshotStatus>> {
        validate_library_id(library_id)?;
        let conn = self.connection()?;
        query_library_snapshot_status(&conn, library_id)
    }

    pub fn list_library_snapshot_statuses(&self) -> Result<Vec<LibrarySnapshotStatus>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT library_id, health_state, health_message, health_checked_at,
                    index_state, index_message, indexed_at, entry_count,
                    snapshot_revision, updated_at
             FROM library_snapshot_status ORDER BY library_id",
        )?;
        let rows = stmt.query_map([], library_snapshot_status_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("list library snapshot statuses")
    }

    /// Remove cached metadata only; this never touches a media path or remote object.
    pub fn remove_library_cached_state(&self, library_id: &str) -> Result<()> {
        validate_library_id(library_id)?;
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM library_index_entries WHERE library_id=?1",
            params![library_id],
        )?;
        tx.execute(
            "DELETE FROM library_snapshot_status WHERE library_id=?1",
            params![library_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn counts(&self) -> Result<(u64, u64, u64)> {
        let conn = self.connection()?;
        let hooks = conn.query_row(
            "SELECT COUNT(*) FROM hook_events WHERE state NOT IN ('completed')",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let archives = conn.query_row(
            "SELECT COUNT(*) FROM archive_jobs WHERE state NOT IN ('completed', 'cancelled')",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let notifications = conn.query_row(
            "SELECT COUNT(*) FROM notification_outbox WHERE state NOT IN ('delivered')",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        Ok((hooks as u64, archives as u64, notifications as u64))
    }

    pub fn archive_phase_counts(&self) -> Result<std::collections::BTreeMap<String, u64>> {
        let conn = self.connection()?;
        let mut statement = conn.prepare(
            "SELECT state, COUNT(*) FROM archive_jobs
             WHERE state NOT IN ('completed','cancelled') GROUP BY state ORDER BY state",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        rows.collect::<rusqlite::Result<std::collections::BTreeMap<_, _>>>()
            .context("read archive phase counts")
    }

    pub fn executing_action_count(&self) -> Result<u64> {
        let conn = self.connection()?;
        let pending = conn.query_row(
            "SELECT COUNT(*) FROM pending_actions WHERE state='executing'",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let proposals = conn.query_row(
            "SELECT COUNT(*) FROM telegram_proposals WHERE state='executing'",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(pending.saturating_add(proposals) as u64)
    }

    /// Bound durable operational history without touching pending or failed work.
    pub fn prune_history(&self) -> Result<u64> {
        let now = now_unix();
        let month_ago = now.saturating_sub(30 * 24 * 60 * 60);
        let quarter_ago = now.saturating_sub(90 * 24 * 60 * 60);
        let mut conn = self.connection()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed = 0usize;
        removed += tx.execute(
            "DELETE FROM hook_events WHERE state='completed' AND updated_at < ?1",
            params![month_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM notification_outbox WHERE state='delivered' AND updated_at < ?1",
            params![month_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM pending_actions
             WHERE state IN ('completed', 'cancelled', 'expired', 'failed', 'interrupted')
               AND updated_at < ?1",
            params![month_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM telegram_proposals
             WHERE state IN ('completed', 'denied', 'expired', 'failed', 'stale')
               AND updated_at < ?1",
            params![month_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM torrent_observations WHERE last_seen_at < ?1",
            params![month_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM archive_jobs
             WHERE state IN ('completed', 'cancelled') AND updated_at < ?1",
            params![quarter_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM archive_job_events WHERE created_at < ?1",
            params![month_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM telegram_updates
             WHERE state='completed' AND updated_at < ?1",
            params![now.saturating_sub(7 * 24 * 60 * 60)],
        )?;
        removed += tx.execute(
            "DELETE FROM telegram_updates
             WHERE state IN ('dead_letter','interrupted','needs_review') AND updated_at < ?1",
            params![month_ago],
        )?;
        tx.commit()?;
        Ok(removed as u64)
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS metadata (
           key TEXT PRIMARY KEY,
           value TEXT NOT NULL
         );",
    )?;
    let current = tx
        .query_row(
            "SELECT value FROM metadata WHERE key='schema_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    if current > SCHEMA_VERSION {
        bail!("state schema version {current} is newer than supported {SCHEMA_VERSION}");
    }

    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS hook_events (
           id TEXT PRIMARY KEY,
           event_type TEXT NOT NULL,
           hash TEXT NOT NULL,
           state TEXT NOT NULL,
           attempts INTEGER NOT NULL DEFAULT 0,
           next_attempt INTEGER NOT NULL DEFAULT 0,
           last_error TEXT,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS hook_events_pending
           ON hook_events(state, next_attempt, created_at);
         CREATE TABLE IF NOT EXISTS torrent_observations (
           hash TEXT NOT NULL,
           reason TEXT NOT NULL,
           first_qualifying_at INTEGER NOT NULL,
           progress REAL NOT NULL,
           amount_left INTEGER NOT NULL,
           state TEXT NOT NULL,
           last_seen_at INTEGER NOT NULL,
           PRIMARY KEY(hash, reason)
         );
         CREATE TABLE IF NOT EXISTS notification_outbox (
           id TEXT PRIMARY KEY,
           event_key TEXT NOT NULL UNIQUE,
           kind TEXT NOT NULL,
           locale TEXT NOT NULL,
           payload_json TEXT NOT NULL,
           state TEXT NOT NULL,
           attempts INTEGER NOT NULL DEFAULT 0,
           next_attempt INTEGER NOT NULL DEFAULT 0,
           message_id INTEGER,
           last_error TEXT,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS notification_pending
           ON notification_outbox(state, next_attempt, created_at);
         CREATE TABLE IF NOT EXISTS pending_actions (
           id TEXT PRIMARY KEY,
           kind TEXT NOT NULL,
           hash TEXT NOT NULL,
           state TEXT NOT NULL,
           allowed_user_id INTEGER NOT NULL,
           message_id INTEGER,
           expires_at INTEGER NOT NULL,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS telegram_group_grants (
           group_id INTEGER NOT NULL,
           user_id INTEGER NOT NULL,
           role TEXT NOT NULL CHECK(role IN ('reader','proposer')),
           granted_by INTEGER NOT NULL,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL,
           revoked_at INTEGER,
           PRIMARY KEY(group_id,user_id)
         );
         CREATE TABLE IF NOT EXISTS telegram_proposals (
           id TEXT PRIMARY KEY,
           group_id INTEGER NOT NULL,
           user_id INTEGER NOT NULL,
           action TEXT NOT NULL,
           payload_json TEXT NOT NULL,
           state TEXT NOT NULL,
           expires_at INTEGER NOT NULL,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS telegram_proposals_pending
           ON telegram_proposals(state,expires_at,created_at);
         CREATE TABLE IF NOT EXISTS archive_jobs (
           id TEXT PRIMARY KEY,
           hash TEXT NOT NULL UNIQUE,
           state TEXT NOT NULL,
           source TEXT NOT NULL,
           destination TEXT NOT NULL,
           staging TEXT NOT NULL,
           manifest_json TEXT NOT NULL,
           codec_ok INTEGER NOT NULL,
           last_error TEXT,
           library_id TEXT NOT NULL DEFAULT 'legacy-local',
           library_kind TEXT NOT NULL DEFAULT 'local',
           catalog_revision INTEGER NOT NULL DEFAULT 0,
           catalog_digest TEXT NOT NULL DEFAULT '',
           route_source TEXT NOT NULL DEFAULT 'legacy',
           target_snapshot_json TEXT NOT NULL DEFAULT '{}',
           attempts INTEGER NOT NULL DEFAULT 0,
           next_attempt INTEGER NOT NULL DEFAULT 0,
           layout_version INTEGER NOT NULL DEFAULT 1,
           display_name TEXT NOT NULL DEFAULT '',
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS audit_events (
           id TEXT PRIMARY KEY,
           kind TEXT NOT NULL,
           hash TEXT NOT NULL,
           payload_json TEXT NOT NULL,
           created_at INTEGER NOT NULL
         );",
    )?;

    // CREATE TABLE IF NOT EXISTS does not add columns. Inspect every column so upgrades are also
    // safe after an interrupted/manual partial migration, independent of the version marker.
    ensure_column(
        &tx,
        "archive_jobs",
        "library_id",
        "library_id TEXT NOT NULL DEFAULT 'legacy-local'",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "library_kind",
        "library_kind TEXT NOT NULL DEFAULT 'local'",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "catalog_revision",
        "catalog_revision INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "catalog_digest",
        "catalog_digest TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "route_source",
        "route_source TEXT NOT NULL DEFAULT 'legacy'",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "target_snapshot_json",
        "target_snapshot_json TEXT NOT NULL DEFAULT '{}'",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "attempts",
        "attempts INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "next_attempt",
        "next_attempt INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "layout_version",
        "layout_version INTEGER NOT NULL DEFAULT 1",
    )?;
    ensure_column(
        &tx,
        "archive_jobs",
        "display_name",
        "display_name TEXT NOT NULL DEFAULT ''",
    )?;

    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS archive_jobs_ready
           ON archive_jobs(state, next_attempt, created_at);
         CREATE TABLE IF NOT EXISTS archive_destination_reservations (
           reservation_key TEXT PRIMARY KEY,
           hash TEXT NOT NULL UNIQUE,
           job_id TEXT NOT NULL UNIQUE,
           destination TEXT NOT NULL,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS archive_destination_reservations_destination
           ON archive_destination_reservations(destination);
         CREATE TABLE IF NOT EXISTS torrent_library_assignments (
           hash TEXT PRIMARY KEY,
           library_id TEXT NOT NULL,
           assignment_epoch INTEGER NOT NULL,
           name_snapshot TEXT,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS torrent_library_assignments_library
           ON torrent_library_assignments(library_id, assignment_epoch, updated_at);
         CREATE TABLE IF NOT EXISTS library_index_entries (
           library_id TEXT NOT NULL,
           normalized_code TEXT NOT NULL,
           name TEXT NOT NULL,
           search_name TEXT NOT NULL,
           relative_path TEXT NOT NULL,
           entry_kind TEXT NOT NULL,
           size_bytes INTEGER,
           modified_at INTEGER,
           indexed_at INTEGER NOT NULL,
           PRIMARY KEY(library_id, relative_path)
         );
         CREATE INDEX IF NOT EXISTS library_index_code
           ON library_index_entries(normalized_code, library_id);
         CREATE INDEX IF NOT EXISTS library_index_name
           ON library_index_entries(library_id, search_name);
         CREATE TABLE IF NOT EXISTS library_snapshot_status (
           library_id TEXT PRIMARY KEY,
           health_state TEXT NOT NULL DEFAULT 'unknown',
           health_message TEXT,
           health_checked_at INTEGER,
           index_state TEXT NOT NULL DEFAULT 'never',
           index_message TEXT,
           indexed_at INTEGER,
           entry_count INTEGER NOT NULL DEFAULT 0,
           snapshot_revision INTEGER NOT NULL DEFAULT 0,
           updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS archive_candidates (
           hash TEXT PRIMARY KEY,
           name TEXT NOT NULL,
           library_id TEXT,
           status TEXT NOT NULL,
           operation TEXT NOT NULL,
           detail TEXT,
           updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS archive_activity (
           hash TEXT PRIMARY KEY,
           job_id TEXT,
           name TEXT NOT NULL,
           library_id TEXT,
           phase TEXT,
           operation TEXT NOT NULL,
           status TEXT NOT NULL,
           detail TEXT,
           progress_current INTEGER,
           progress_total INTEGER,
           progress_unit TEXT,
           current_item TEXT,
           started_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS archive_activity_status
           ON archive_activity(status, updated_at);
         CREATE TABLE IF NOT EXISTS archive_job_events (
           id TEXT PRIMARY KEY,
           hash TEXT NOT NULL,
           job_id TEXT,
           phase TEXT,
           operation TEXT NOT NULL,
           level TEXT NOT NULL,
           message TEXT NOT NULL,
           progress_current INTEGER,
           progress_total INTEGER,
           progress_unit TEXT,
           created_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS archive_job_events_hash
           ON archive_job_events(hash, created_at DESC);
         CREATE INDEX IF NOT EXISTS archive_job_events_operation
           ON archive_job_events(operation, created_at DESC, hash);
         CREATE TABLE IF NOT EXISTS telegram_updates (
           update_id INTEGER PRIMARY KEY,
           kind TEXT NOT NULL CHECK(kind IN ('read_only','mutation')),
           action_json TEXT,
           state TEXT NOT NULL,
           attempts INTEGER NOT NULL DEFAULT 0,
           next_attempt INTEGER NOT NULL DEFAULT 0,
           last_error TEXT,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS telegram_updates_ready
           ON telegram_updates(state, next_attempt, update_id);
         CREATE TABLE IF NOT EXISTS telegram_transport_status (
           singleton INTEGER PRIMARY KEY CHECK(singleton=1),
           mode TEXT NOT NULL,
           receiver_state TEXT NOT NULL,
           registration_state TEXT NOT NULL,
           last_success_at INTEGER,
           last_update_at INTEGER,
           last_error_at INTEGER,
           last_error TEXT,
           remote_pending INTEGER NOT NULL DEFAULT 0,
           updated_at INTEGER NOT NULL
         );",
    )?;
    // Terminal jobs deliberately release their reservation: the existing filesystem/remote path
    // remains the conflict authority, while a cancelled unpublished target may be reused. Repair
    // old/partial development databases before backfilling pre-reservation unfinished jobs. When
    // historical rows collide, INSERT OR IGNORE deterministically gives the oldest job ownership;
    // every other job will fail closed at its next destructive boundary.
    tx.execute(
        "DELETE FROM archive_destination_reservations
         WHERE NOT EXISTS (
           SELECT 1 FROM archive_jobs j
           WHERE j.hash=archive_destination_reservations.hash
             AND j.id=archive_destination_reservations.job_id
             AND j.destination=archive_destination_reservations.destination
             AND j.state NOT IN ('completed','cancelled')
         )",
        [],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO archive_destination_reservations
           (reservation_key, hash, job_id, destination, created_at, updated_at)
         SELECT 'legacy-destination:' || destination, hash, id, destination,
                created_at, updated_at
         FROM archive_jobs j
         WHERE j.state NOT IN ('completed','cancelled')
           AND NOT EXISTS (
             SELECT 1 FROM archive_destination_reservations r WHERE r.hash=j.hash
           )
         ORDER BY created_at, id",
        [],
    )?;
    tx.execute(
        "INSERT INTO metadata(key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![SCHEMA_VERSION.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> Result<()> {
    let exists = {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut exists = false;
        for name in names {
            if name? == column {
                exists = true;
                break;
            }
        }
        exists
    };
    if exists {
        return Ok(());
    }
    // All callers use compile-time identifiers and definitions above; no user input reaches SQL.
    conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {definition};"))
        .with_context(|| format!("add state column {table}.{column}"))?;
    Ok(())
}

fn archive_job_from_row(row: &Row<'_>) -> rusqlite::Result<ArchiveJobRecord> {
    let catalog_revision = row.get::<_, i64>(11)?;
    let attempts = row.get::<_, i64>(15)?;
    let layout_version = row.get::<_, i64>(17)?;
    Ok(ArchiveJobRecord {
        id: row.get(0)?,
        hash: row.get(1)?,
        state: row.get(2)?,
        source: row.get(3)?,
        destination: row.get(4)?,
        staging: row.get(5)?,
        manifest_json: row.get(6)?,
        codec_ok: row.get::<_, i64>(7)? != 0,
        last_error: row.get(8)?,
        library_id: row.get(9)?,
        library_kind: row.get(10)?,
        catalog_revision: u64::try_from(catalog_revision).unwrap_or(0),
        catalog_digest: row.get(12)?,
        route_source: row.get(13)?,
        target_snapshot_json: row.get(14)?,
        attempts: u32::try_from(attempts).unwrap_or(u32::MAX),
        next_attempt: row.get(16)?,
        layout_version: u32::try_from(layout_version).unwrap_or(1),
        display_name: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

fn progress_from_row(
    row: &Row<'_>,
    current_index: usize,
    total_index: usize,
    unit_index: usize,
) -> rusqlite::Result<Option<ArchiveProgress>> {
    let current = row.get::<_, Option<i64>>(current_index)?;
    let total = row.get::<_, Option<i64>>(total_index)?;
    let unit = row.get::<_, Option<String>>(unit_index)?;
    Ok(match (current, total, unit) {
        (Some(current), Some(total), Some(unit)) => Some(ArchiveProgress {
            current: u64::try_from(current).unwrap_or(0),
            total: u64::try_from(total).unwrap_or(0),
            unit,
        }),
        _ => None,
    })
}

fn archive_activity_from_row(row: &Row<'_>) -> rusqlite::Result<ArchiveActivity> {
    Ok(ArchiveActivity {
        hash: row.get(0)?,
        job_id: row.get(1)?,
        name: row.get(2)?,
        library_id: row.get(3)?,
        phase: row.get(4)?,
        operation: row.get(5)?,
        status: row.get(6)?,
        detail: row.get(7)?,
        progress: progress_from_row(row, 8, 9, 10)?,
        current_item: row.get(11)?,
        started_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

fn archive_event_from_row(row: &Row<'_>) -> rusqlite::Result<ArchiveEvent> {
    Ok(ArchiveEvent {
        id: row.get(0)?,
        hash: row.get(1)?,
        job_id: row.get(2)?,
        phase: row.get(3)?,
        operation: row.get(4)?,
        level: row.get(5)?,
        message: row.get(6)?,
        progress: progress_from_row(row, 7, 8, 9)?,
        created_at: row.get(10)?,
    })
}

fn telegram_update_from_row(row: &Row<'_>) -> rusqlite::Result<TelegramUpdateRecord> {
    let action_json = row.get::<_, Option<String>>(2)?;
    let attempts = row.get::<_, i64>(4)?;
    Ok(TelegramUpdateRecord {
        update_id: row.get(0)?,
        kind: row.get(1)?,
        action: action_json
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or(serde_json::Value::Null),
        state: row.get(3)?,
        attempts: u32::try_from(attempts).unwrap_or(u32::MAX),
        next_attempt: row.get(5)?,
        last_error: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn validate_archive_activity(activity: &ArchiveActivity) -> Result<()> {
    if activity.hash.is_empty() || activity.name.is_empty() {
        bail!("archive activity requires a hash and display name");
    }
    validate_archive_operation(&activity.operation)?;
    validate_activity_status(&activity.status)?;
    if let Some(progress) = &activity.progress {
        if progress.unit.is_empty() || progress.current > progress.total {
            bail!("archive progress must have a unit and cannot exceed its total");
        }
    }
    Ok(())
}

fn validate_archive_operation(operation: &str) -> Result<()> {
    if operation.is_empty()
        || operation.len() > 64
        || !operation
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        bail!("invalid archive operation {operation:?}");
    }
    Ok(())
}

fn validate_activity_status(status: &str) -> Result<()> {
    if !matches!(
        status,
        "waiting" | "queued" | "running" | "retry_wait" | "blocked"
    ) {
        bail!("unsupported archive activity status {status:?}");
    }
    Ok(())
}

fn ensure_archive_target_mutable(conn: &Connection, hash: &str) -> Result<()> {
    let state = conn
        .query_row(
            "SELECT state FROM archive_jobs WHERE hash=?1",
            params![hash],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(state) = state {
        if state != ArchiveJobState::Planned.as_str() {
            bail!("torrent {hash} already entered archive state {state}; its target is immutable");
        }
    }
    Ok(())
}

fn torrent_library_assignment_from_row(
    row: &Row<'_>,
) -> rusqlite::Result<TorrentLibraryAssignment> {
    let assignment_epoch = row.get::<_, i64>(2)?;
    Ok(TorrentLibraryAssignment {
        hash: row.get(0)?,
        library_id: row.get(1)?,
        assignment_epoch: u64::try_from(assignment_epoch).unwrap_or(0),
        name_snapshot: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn library_index_entry_from_row(row: &Row<'_>) -> rusqlite::Result<LibraryIndexEntry> {
    Ok(LibraryIndexEntry {
        library_id: row.get(0)?,
        normalized_code: row.get(1)?,
        name: row.get(2)?,
        relative_path: row.get(3)?,
        entry_kind: row.get(4)?,
        size_bytes: row.get(5)?,
        modified_at: row.get(6)?,
        indexed_at: row.get(7)?,
    })
}

fn library_snapshot_status_from_row(row: &Row<'_>) -> rusqlite::Result<LibrarySnapshotStatus> {
    let entry_count = row.get::<_, i64>(7)?;
    let snapshot_revision = row.get::<_, i64>(8)?;
    Ok(LibrarySnapshotStatus {
        library_id: row.get(0)?,
        health_state: row.get(1)?,
        health_message: row.get(2)?,
        health_checked_at: row.get(3)?,
        index_state: row.get(4)?,
        index_message: row.get(5)?,
        indexed_at: row.get(6)?,
        entry_count: u64::try_from(entry_count).unwrap_or(0),
        snapshot_revision: u64::try_from(snapshot_revision).unwrap_or(0),
        updated_at: row.get(9)?,
    })
}

fn query_library_snapshot_status(
    conn: &Connection,
    library_id: &str,
) -> Result<Option<LibrarySnapshotStatus>> {
    conn.query_row(
        "SELECT library_id, health_state, health_message, health_checked_at,
                index_state, index_message, indexed_at, entry_count,
                snapshot_revision, updated_at
         FROM library_snapshot_status WHERE library_id=?1",
        params![library_id],
        library_snapshot_status_from_row,
    )
    .optional()
    .context("read library snapshot status")
}

fn normalize_full_torrent_hash(hash: &str) -> Result<String> {
    let hash = hash.trim();
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("torrent assignment requires a full 40- or 64-character hexadecimal hash");
    }
    Ok(hash.to_ascii_lowercase())
}

fn validate_library_id(library_id: &str) -> Result<()> {
    if library_id.is_empty()
        || library_id.len() > 64
        || !library_id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        bail!("invalid library ID {library_id:?}");
    }
    Ok(())
}

fn validate_library_index_entry(library_id: &str, entry: &LibraryIndexEntry) -> Result<()> {
    if entry.library_id != library_id {
        bail!(
            "index entry library {:?} does not match replacement library {:?}",
            entry.library_id,
            library_id
        );
    }
    let path = Path::new(&entry.relative_path);
    if entry.relative_path.is_empty()
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        bail!("library index path must be a safe relative path");
    }
    if entry.name.is_empty() || entry.entry_kind.is_empty() {
        bail!("library index entry name and kind cannot be empty");
    }
    if entry.size_bytes.is_some_and(|size| size < 0) {
        bail!("library index entry size cannot be negative");
    }
    Ok(())
}

fn normalize_search_text(value: &str) -> String {
    value.trim().to_lowercase()
}

fn legacy_library_id() -> String {
    LEGACY_LIBRARY_ID.to_string()
}

fn legacy_library_kind() -> String {
    LEGACY_LIBRARY_KIND.to_string()
}

fn legacy_route_source() -> String {
    LEGACY_ROUTE_SOURCE.to_string()
}

fn legacy_archive_layout_version() -> u32 {
    1
}

fn empty_json_object() -> String {
    "{}".to_string()
}

fn archive_state_holds_destination(state: &str) -> bool {
    !matches!(state, "completed" | "cancelled")
}

fn legacy_archive_destination_reservation_key(destination: &str) -> String {
    format!("legacy-destination:{destination}")
}

fn validate_archive_destination_reservation(key: &str, destination: &str) -> Result<()> {
    if key.is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
        bail!("archive destination reservation key is empty, oversized, or contains controls");
    }
    if destination.is_empty() || destination.chars().any(|ch| ch == '\0') {
        bail!("archive destination reservation requires a non-empty NUL-free destination");
    }
    Ok(())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn truncate(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if fs::metadata(path)?.permissions().mode() & 0o777 != 0o600 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination_reservation_key(store: &StateStore, hash: &str) -> Option<String> {
        store
            .connection()
            .unwrap()
            .query_row(
                "SELECT reservation_key FROM archive_destination_reservations WHERE hash=?1",
                params![hash],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    fn archive_job(hash: &str, state: ArchiveJobState) -> ArchiveJobRecord {
        ArchiveJobRecord {
            id: format!("job-{}", hash.get(..8).unwrap_or(hash)),
            hash: hash.to_string(),
            state: state.as_str().to_string(),
            source: format!("/downloads/{hash}"),
            destination: format!("/library/{hash}"),
            staging: format!("/library/.qb-manager.part.{hash}"),
            manifest_json: "{}".to_string(),
            codec_ok: false,
            last_error: None,
            library_id: "local-main".to_string(),
            library_kind: "local".to_string(),
            catalog_revision: 1,
            catalog_digest: "digest".to_string(),
            route_source: "global".to_string(),
            target_snapshot_json: "{}".to_string(),
            attempts: 0,
            next_attempt: 0,
            layout_version: 2,
            display_name: hash.to_string(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn opens_schema_and_retries_events() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        assert!(store
            .enqueue_hook_event("event-1", "torrent_finished", &"a".repeat(40))
            .unwrap());
        assert!(!store
            .enqueue_hook_event("event-1", "torrent_finished", &"a".repeat(40))
            .unwrap());
        let events = store.pending_hook_events(10).unwrap();
        assert_eq!(events.len(), 1);
        store.retry_hook_event(&events[0], "temporary", 12).unwrap();
        assert!(store.pending_hook_events(10).unwrap().is_empty());
    }

    #[test]
    fn archive_activity_events_and_candidates_are_bounded_and_queryable() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let hash = "a".repeat(40);
        store
            .set_archive_activity(&ArchiveActivity {
                hash: hash.clone(),
                job_id: Some("job-1".to_string()),
                name: "Example".to_string(),
                library_id: Some("local-main".to_string()),
                phase: Some("detached".to_string()),
                operation: "faststart_remux".to_string(),
                status: "running".to_string(),
                detail: None,
                progress: Some(ArchiveProgress {
                    current: 1,
                    total: 2,
                    unit: "files".to_string(),
                }),
                current_item: Some("video.mp4".to_string()),
                started_at: 100,
                updated_at: 100,
            })
            .unwrap();
        assert_eq!(store.archive_activities(10).unwrap().len(), 1);
        for index in 0..(ARCHIVE_EVENT_LIMIT_PER_JOB + 5) {
            store
                .record_archive_event(&ArchiveEvent {
                    id: format!("event-{index:04}"),
                    hash: hash.clone(),
                    job_id: Some("job-1".to_string()),
                    phase: Some("detached".to_string()),
                    operation: "faststart_remux".to_string(),
                    level: "info".to_string(),
                    message: format!("file {index}"),
                    progress: None,
                    created_at: index,
                })
                .unwrap();
        }
        assert_eq!(
            store.archive_events(Some(&hash), 1_000).unwrap().len(),
            ARCHIVE_EVENT_LIMIT_PER_JOB as usize
        );
        for (id, event_hash, operation, created_at) in [
            ("complete-a-1", hash.as_str(), "complete", 1_001),
            ("complete-a-2", hash.as_str(), "complete", 1_002),
            ("complete-b", "bbbb", "complete", 1_003),
            ("complete-old", "cccc", "complete", 999),
            ("verify-b", "bbbb", "local_verify", 1_004),
        ] {
            store
                .record_archive_event(&ArchiveEvent {
                    id: id.to_string(),
                    hash: event_hash.to_string(),
                    job_id: None,
                    phase: Some("completed".to_string()),
                    operation: operation.to_string(),
                    level: "info".to_string(),
                    message: id.to_string(),
                    progress: None,
                    created_at,
                })
                .unwrap();
        }
        assert_eq!(store.recent_archive_completion_count(1_000).unwrap(), 2);
        store
            .replace_archive_candidates(&[ArchiveCandidate {
                hash: hash.clone(),
                name: "Example".to_string(),
                library_id: Some("local-main".to_string()),
                status: "waiting".to_string(),
                operation: "waiting_codec".to_string(),
                detail: Some("probe pending".to_string()),
                updated_at: 100,
            }])
            .unwrap();
        assert_eq!(store.archive_candidates(10).unwrap().len(), 1);
        store.clear_archive_activity(&hash).unwrap();
        assert!(store.archive_activities(10).unwrap().is_empty());
    }

    #[test]
    fn telegram_update_queue_is_deduplicated_and_crash_safe_by_kind() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let updates = [
            TelegramUpdateInput {
                update_id: 1,
                kind: "read_only".to_string(),
                action: serde_json::json!({"data":"/status"}),
            },
            TelegramUpdateInput {
                update_id: 2,
                kind: "mutation".to_string(),
                action: serde_json::json!({"data":"tm:start:abc"}),
            },
        ];
        assert_eq!(
            store.enqueue_telegram_updates(&updates, Some(3)).unwrap(),
            2
        );
        assert_eq!(
            store.enqueue_telegram_updates(&updates, Some(3)).unwrap(),
            0
        );
        assert_eq!(store.telegram_offset().unwrap(), 3);
        let first = store.claim_next_telegram_update().unwrap().unwrap();
        assert_eq!(first.update_id, 1);
        let second = store.claim_next_telegram_update().unwrap().unwrap();
        assert_eq!(second.update_id, 2);
        assert_eq!(store.recover_telegram_updates().unwrap(), (1, 1));
        let replay = store.claim_next_telegram_update().unwrap().unwrap();
        assert_eq!(replay.update_id, 1);
        store.complete_telegram_update(replay.update_id).unwrap();
        let unresolved = store.unresolved_telegram_updates(10).unwrap();
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].state, "needs_review");
    }

    #[test]
    fn final_live_observation_resets_after_progress_or_an_excessive_gap() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        assert!(store
            .observe_condition("hash", "stalled", true, 0.1, 90, "stalledDL", 100, 30, 10)
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .observe_condition("hash", "stalled", true, 0.1, 90, "stalledDL", 131, 30, 40)
                .unwrap(),
            Some(100)
        );
        assert!(store
            .observe_condition("hash", "stalled", true, 0.2, 90, "stalledDL", 132, 30, 40)
            .unwrap()
            .is_none());
        assert_eq!(
            store.observation_started_at("hash", "stalled").unwrap(),
            Some(132)
        );

        assert!(store
            .observe_condition(
                "hash-left",
                "stalled",
                true,
                0.1,
                90,
                "stalledDL",
                100,
                30,
                40,
            )
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .observe_condition(
                    "hash-left",
                    "stalled",
                    true,
                    0.1,
                    90,
                    "stalledDL",
                    131,
                    30,
                    40,
                )
                .unwrap(),
            Some(100)
        );
        assert!(store
            .observe_condition(
                "hash-left",
                "stalled",
                true,
                0.1,
                80,
                "stalledDL",
                132,
                30,
                40,
            )
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .observation_started_at("hash-left", "stalled")
                .unwrap(),
            Some(132)
        );

        assert!(store
            .observe_condition("hash", "stalled", true, 0.2, 90, "stalledDL", 200, 30, 40)
            .unwrap()
            .is_none());
        assert_eq!(
            store.observation_started_at("hash", "stalled").unwrap(),
            Some(200)
        );
        assert_eq!(
            store
                .observe_condition("hash", "stalled", true, 0.2, 90, "stalledDL", 231, 30, 40)
                .unwrap(),
            Some(200)
        );
    }

    #[test]
    fn torrent_observation_batch_updates_and_clears_one_snapshot_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let update = |hash: &str, now: i64, reason: Option<&str>| TorrentObservationUpdate {
            hash: hash.to_string(),
            reason: reason.map(str::to_string),
            progress: 0.1,
            amount_left: 90,
            state: "stalledDL".to_string(),
            now,
            threshold_secs: 30,
            max_gap_secs: 40,
        };
        assert!(store
            .reconcile_torrent_observations(&[
                update("one", 100, Some("stalled")),
                update("two", 100, Some("stalled")),
            ])
            .unwrap()
            .is_empty());
        let qualified = store
            .reconcile_torrent_observations(&[
                update("one", 131, Some("stalled")),
                update("two", 131, None),
            ])
            .unwrap();
        assert_eq!(qualified.get("one"), Some(&100));
        assert_eq!(
            store.observation_started_at("two", "stalled").unwrap(),
            None
        );
    }

    #[test]
    fn outbox_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let payload = serde_json::json!({"title":"hello"});
        assert!(store
            .enqueue_notification("key", "test", "en", &payload)
            .unwrap());
        assert!(!store
            .enqueue_notification("key", "test", "en", &payload)
            .unwrap());
        assert_eq!(store.pending_notifications(10).unwrap().len(), 1);
    }

    #[test]
    fn destructive_action_transition_is_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let id = store
            .create_action("dead_delete", &"a".repeat(40), 42, Some(7), 300)
            .unwrap();
        assert!(store
            .transition_action(&id, "pending_confirmation", "executing")
            .unwrap());
        assert!(!store
            .transition_action(&id, "pending_confirmation", "executing")
            .unwrap());
        assert!(store
            .transition_action(&id, "executing", "completed")
            .unwrap());
    }

    #[test]
    fn archive_detach_claim_is_single_owner_and_freezes_assignment() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let hash = "a".repeat(40);
        store
            .create_archive_job(&archive_job(&hash, ArchiveJobState::Planned))
            .unwrap();

        assert!(!store
            .claim_archive_detach(&hash, "local-main", "digest", "assignment", 0)
            .unwrap());
        assert!(store
            .claim_archive_detach(&hash, "local-main", "digest", "global", 0)
            .unwrap());
        assert!(!store
            .claim_archive_detach(&hash, "local-main", "digest", "global", 0)
            .unwrap());

        let assignment = TorrentLibraryAssignmentUpsert {
            hash: hash.clone(),
            library_id: "local-other".to_string(),
            assignment_epoch: 0,
            name_snapshot: None,
        };
        let error = store
            .set_torrent_library_assignments(&[assignment])
            .unwrap_err();
        assert!(error.to_string().contains("state detaching"));
        assert!(error.to_string().contains("target is immutable"));
    }

    #[test]
    fn archive_destination_reservation_create_replan_and_terminal_release_are_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let first_hash = "1".repeat(40);
        let second_hash = "2".repeat(40);
        let mut first = archive_job(&first_hash, ArchiveJobState::Planned);
        let mut second = archive_job(&second_hash, ArchiveJobState::Planned);
        first.destination = "/library/LULU-277".to_string();
        second.destination = "/other-mount/LULU-277".to_string();

        assert_eq!(
            store
                .create_archive_job_with_reservation(&first, "rclone:shared/LULU-277")
                .unwrap(),
            ArchiveJobCreateOutcome::Created
        );
        assert_eq!(
            store
                .create_archive_job_with_reservation(&second, "rclone:shared/LULU-277")
                .unwrap(),
            ArchiveJobCreateOutcome::DestinationReserved
        );
        assert!(store.archive_job(&second_hash).unwrap().is_none());

        assert_eq!(
            store
                .create_archive_job_with_reservation(&second, "rclone:shared/LULU-277-1")
                .unwrap(),
            ArchiveJobCreateOutcome::Created
        );
        let mut conflicting_replan = second.clone();
        conflicting_replan.destination = "/other-mount/LULU-277".to_string();
        assert_eq!(
            store
                .replan_archive_job_with_reservation(&conflicting_replan, "rclone:shared/LULU-277")
                .unwrap(),
            ArchiveJobReplanOutcome::DestinationReserved
        );
        assert_eq!(
            store
                .archive_job(&second_hash)
                .unwrap()
                .unwrap()
                .destination,
            second.destination
        );
        assert_eq!(
            destination_reservation_key(&store, &second_hash).as_deref(),
            Some("rclone:shared/LULU-277-1")
        );

        assert!(store.cancel_archive_job(&first_hash).unwrap());
        assert!(destination_reservation_key(&store, &first_hash).is_none());
        assert_eq!(
            store
                .replan_archive_job_with_reservation(&conflicting_replan, "rclone:shared/LULU-277")
                .unwrap(),
            ArchiveJobReplanOutcome::Replanned
        );

        let completed_hash = "3".repeat(40);
        let mut completed = archive_job(&completed_hash, ArchiveJobState::Cleaning);
        completed.destination = "/library/completed".to_string();
        store
            .create_archive_job_with_reservation(&completed, "local:completed")
            .unwrap();
        assert!(store
            .transition_archive_state(
                &completed_hash,
                ArchiveJobState::Cleaning,
                ArchiveJobState::Completed,
            )
            .unwrap());
        assert!(destination_reservation_key(&store, &completed_hash).is_none());
    }

    #[test]
    fn archive_destination_reservation_survives_restart_and_gates_detach() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let hash = "4".repeat(40);
        let job = archive_job(&hash, ArchiveJobState::Planned);
        {
            let store = StateStore::open(&path).unwrap();
            assert_eq!(
                store
                    .create_archive_job_with_reservation(&job, "local:restart")
                    .unwrap(),
                ArchiveJobCreateOutcome::Created
            );
        }

        let store = StateStore::open(&path).unwrap();
        let persisted = store.archive_job(&hash).unwrap().unwrap();
        assert_eq!(
            destination_reservation_key(&store, &hash).as_deref(),
            Some("local:restart")
        );
        assert!(store
            .ensure_archive_destination_reservation(&persisted, "local:restart")
            .unwrap());
        assert!(store
            .claim_archive_detach(&hash, "local-main", "digest", "global", 0)
            .unwrap());
    }

    #[test]
    fn concurrent_archive_planners_cannot_reserve_one_destination_twice() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        drop(StateStore::open(&path).unwrap());
        let barrier = Arc::new(Barrier::new(3));
        let mut threads = Vec::new();
        for (digit, id) in [('5', "first"), ('6', "second")] {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let store = StateStore::open(&path).unwrap();
                let mut job = archive_job(&digit.to_string().repeat(40), ArchiveJobState::Planned);
                job.id = id.to_string();
                job.destination = "/library/LULU-277".to_string();
                barrier.wait();
                store
                    .create_archive_job_with_reservation(&job, "local:LULU-277")
                    .unwrap()
            }));
        }
        barrier.wait();
        let outcomes = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == ArchiveJobCreateOutcome::Created)
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| { **outcome == ArchiveJobCreateOutcome::DestinationReserved })
                .count(),
            1
        );
    }

    #[test]
    fn archive_job_id_collision_rolls_back_its_destination_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let mut existing = archive_job(&"7".repeat(40), ArchiveJobState::Completed);
        existing.id = "same-job-id".to_string();
        store.create_archive_job(&existing).unwrap();

        let hash = "8".repeat(40);
        let mut candidate = archive_job(&hash, ArchiveJobState::Planned);
        candidate.id = existing.id;
        let error = store
            .create_archive_job_with_reservation(&candidate, "local:must-rollback")
            .unwrap_err();

        assert!(error.to_string().contains("UNIQUE constraint failed"));
        assert!(store.archive_job(&hash).unwrap().is_none());
        assert!(destination_reservation_key(&store, &hash).is_none());
    }

    #[test]
    fn archive_retry_keeps_execution_phase() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let hash = "b".repeat(40);
        store
            .create_archive_job(&archive_job(&hash, ArchiveJobState::Detached))
            .unwrap();

        assert!(store
            .schedule_archive_retry(&hash, "faststart failed", 60)
            .unwrap());
        let job = store.archive_job(&hash).unwrap().unwrap();
        assert_eq!(job.state, ArchiveJobState::Detached.as_str());
        assert_eq!(job.attempts, 1);
        assert!(job.next_attempt > now_unix());
        assert_eq!(job.last_error.as_deref(), Some("faststart failed"));
        assert!(store.ready_archive_jobs().unwrap().is_empty());
    }

    #[test]
    fn only_uncommitted_legacy_rclone_jobs_can_be_parked_and_keep_their_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let hash = "e".repeat(40);
        let mut legacy = archive_job(&hash, ArchiveJobState::Optimized);
        legacy.library_id = "cloud-main".to_string();
        legacy.library_kind = "rclone_mount".to_string();
        // A missing publish_protocol is the persisted copy_marker_v1 representation from the
        // previous release candidate.
        legacy.target_snapshot_json = r#"{"library":{"id":"cloud-main"}}"#.to_string();
        store
            .create_archive_job_with_reservation(&legacy, "rclone:Google:Media/ABC-123")
            .unwrap();

        assert!(store
            .park_legacy_rclone_archive_needs_attention(
                &hash,
                ArchiveJobState::Optimized,
                "legacy protocol requires operator inspection",
            )
            .unwrap());
        let parked = store.archive_job(&hash).unwrap().unwrap();
        assert_eq!(parked.state, ArchiveJobState::NeedsAttention.as_str());
        assert_eq!(
            parked.last_error.as_deref(),
            Some("legacy protocol requires operator inspection")
        );
        assert_eq!(
            destination_reservation_key(&store, &hash).as_deref(),
            Some("rclone:Google:Media/ABC-123")
        );

        let new_hash = "f".repeat(40);
        let mut current = archive_job(&new_hash, ArchiveJobState::Optimized);
        current.library_id = "cloud-main".to_string();
        current.library_kind = "rclone_mount".to_string();
        current.target_snapshot_json = r#"{"publish_protocol":"incomplete_rename_v2"}"#.to_string();
        store.create_archive_job(&current).unwrap();
        let error = store
            .park_legacy_rclone_archive_needs_attention(
                &new_hash,
                ArchiveJobState::Optimized,
                "must not park",
            )
            .unwrap_err();
        assert!(error.to_string().contains("copy_marker_v1"));
        assert_eq!(
            store.archive_job(&new_hash).unwrap().unwrap().state,
            ArchiveJobState::Optimized.as_str()
        );
    }

    #[test]
    fn unsafe_v2_rclone_publish_is_parked_without_releasing_its_destination() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let hash = "7".repeat(40);
        let mut job = archive_job(&hash, ArchiveJobState::Committed);
        job.library_id = "cloud-main".to_string();
        job.library_kind = "rclone_mount".to_string();
        job.target_snapshot_json = r#"{"publish_protocol":"incomplete_rename_v2"}"#.to_string();
        store
            .create_archive_job_with_reservation(&job, "rclone:Google:Media/ABC-124")
            .unwrap();

        assert!(store
            .park_rclone_publish_needs_attention(
                &hash,
                ArchiveJobState::Committed,
                "native directory-move proof is missing",
            )
            .unwrap());
        let parked = store.archive_job(&hash).unwrap().unwrap();
        assert_eq!(parked.state, ArchiveJobState::NeedsAttention.as_str());
        assert_eq!(parked.attempts, 0);
        assert_eq!(parked.next_attempt, 0);
        assert_eq!(
            parked.last_error.as_deref(),
            Some("native directory-move proof is missing")
        );
        assert_eq!(
            destination_reservation_key(&store, &hash).as_deref(),
            Some("rclone:Google:Media/ABC-124")
        );
    }

    #[test]
    fn detached_legacy_rclone_upgrade_can_only_change_the_protocol_discriminator() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let hash = "9".repeat(40);
        let mut job = archive_job(&hash, ArchiveJobState::Detached);
        job.library_id = "cloud-main".to_string();
        job.library_kind = "rclone_mount".to_string();
        job.target_snapshot_json = r#"{"library":{"id":"cloud-main"}}"#.to_string();
        store.create_archive_job(&job).unwrap();
        let replacement =
            r#"{"library":{"id":"cloud-main"},"publish_protocol":"incomplete_rename_v2"}"#;
        assert!(store
            .upgrade_detached_legacy_rclone_publish_protocol(
                &hash,
                &job.target_snapshot_json,
                replacement,
            )
            .unwrap());
        assert_eq!(
            store
                .archive_job(&hash)
                .unwrap()
                .unwrap()
                .target_snapshot_json,
            replacement
        );

        let other_hash = "8".repeat(40);
        let mut other = archive_job(&other_hash, ArchiveJobState::Detached);
        other.library_id = "cloud-main".to_string();
        other.library_kind = "rclone_mount".to_string();
        other.target_snapshot_json = job.target_snapshot_json.clone();
        store.create_archive_job(&other).unwrap();
        let changed_library =
            r#"{"library":{"id":"cloud-other"},"publish_protocol":"incomplete_rename_v2"}"#;
        let error = store
            .upgrade_detached_legacy_rclone_publish_protocol(
                &other_hash,
                &other.target_snapshot_json,
                changed_library,
            )
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("may only change publish_protocol"));
    }

    #[test]
    fn cancel_winner_prevents_commit_and_cannot_cross_commit_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let cancelled_hash = "c".repeat(40);
        store
            .create_archive_job(&archive_job(&cancelled_hash, ArchiveJobState::Optimized))
            .unwrap();
        assert!(store.cancel_archive_job(&cancelled_hash).unwrap());
        assert!(!store
            .transition_archive_state(
                &cancelled_hash,
                ArchiveJobState::Optimized,
                ArchiveJobState::Committed,
            )
            .unwrap());
        assert_eq!(
            store.archive_job(&cancelled_hash).unwrap().unwrap().state,
            ArchiveJobState::Cancelled.as_str()
        );

        let committed_hash = "d".repeat(40);
        store
            .create_archive_job(&archive_job(&committed_hash, ArchiveJobState::Committed))
            .unwrap();
        assert!(!store.cancel_archive_job(&committed_hash).unwrap());
        assert!(store
            .transition_archive_state(
                &committed_hash,
                ArchiveJobState::Committed,
                ArchiveJobState::Cleaning,
            )
            .unwrap());
    }

    #[test]
    fn cancelled_archive_rebuild_is_atomic_and_assigns_a_new_job_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let first_hash = "a".repeat(40);
        let second_hash = "b".repeat(40);
        let first = archive_job(&first_hash, ArchiveJobState::Planned);
        let second = archive_job(&second_hash, ArchiveJobState::Planned);
        store.create_archive_job(&first).unwrap();
        store.create_archive_job(&second).unwrap();
        assert!(store.cancel_archive_job(&first_hash).unwrap());
        assert!(store.cancel_archive_job(&second_hash).unwrap());

        let mut first_replacement = first.clone();
        first_replacement.id = "sampled-first".to_string();
        first_replacement.state = ArchiveJobState::Planned.as_str().to_string();
        let mut second_replacement = second.clone();
        second_replacement.id = "sampled-second".to_string();
        second_replacement.state = ArchiveJobState::Planned.as_str().to_string();
        let replacements = vec![
            CancelledArchiveJobReplacement {
                expected_job_id: first.id.clone(),
                expected_target_snapshot_json: first.target_snapshot_json.clone(),
                replacement: first_replacement.clone(),
                reservation_key: "local:sampled-first".to_string(),
                audit_event_id: "rebuild-first".to_string(),
                audit_message: "first sampled rebuild".to_string(),
            },
            CancelledArchiveJobReplacement {
                expected_job_id: "wrong-old-id".to_string(),
                expected_target_snapshot_json: second.target_snapshot_json.clone(),
                replacement: second_replacement.clone(),
                reservation_key: "local:sampled-second".to_string(),
                audit_event_id: "rebuild-second".to_string(),
                audit_message: "second sampled rebuild".to_string(),
            },
        ];
        assert!(store.replace_cancelled_archive_jobs(&replacements).is_err());
        assert_eq!(
            store.archive_job(&first_hash).unwrap().unwrap().state,
            ArchiveJobState::Cancelled.as_str()
        );

        let mut replacements = replacements;
        replacements[1].expected_job_id = second.id.clone();
        store.replace_cancelled_archive_jobs(&replacements).unwrap();
        let rebuilt = store.archive_job(&first_hash).unwrap().unwrap();
        assert_eq!(rebuilt.id, first_replacement.id);
        assert_eq!(rebuilt.state, ArchiveJobState::Planned.as_str());
        assert_eq!(
            destination_reservation_key(&store, &first_hash).as_deref(),
            Some("local:sampled-first")
        );
        assert!(store
            .archive_events(Some(&first_hash), 10)
            .unwrap()
            .iter()
            .any(|event| event.operation == "fingerprint_rebuild"));
    }

    #[test]
    fn phase_lost_legacy_jobs_are_not_automatically_reconciled() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let hash = "e".repeat(40);
        store
            .create_archive_job(&archive_job(&hash, ArchiveJobState::NeedsAttention))
            .unwrap();
        assert!(store.ready_archive_jobs().unwrap().is_empty());
        assert_eq!(store.pending_archive_jobs().unwrap().len(), 1);
    }

    #[test]
    fn unassign_batch_rolls_back_when_any_target_is_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let mutable_hash = "f".repeat(40);
        let immutable_hash = "1".repeat(40);
        let assignments = [
            TorrentLibraryAssignmentUpsert {
                hash: mutable_hash.clone(),
                library_id: "local-main".to_string(),
                assignment_epoch: 0,
                name_snapshot: None,
            },
            TorrentLibraryAssignmentUpsert {
                hash: immutable_hash.clone(),
                library_id: "local-main".to_string(),
                assignment_epoch: 0,
                name_snapshot: None,
            },
        ];
        store.set_torrent_library_assignments(&assignments).unwrap();
        store
            .create_archive_job(&archive_job(&immutable_hash, ArchiveJobState::Detached))
            .unwrap();

        let error = store
            .remove_torrent_library_assignments(&[mutable_hash.clone(), immutable_hash.clone()])
            .unwrap_err();

        assert!(error.to_string().contains("target is immutable"));
        assert!(store
            .torrent_library_assignment(&mutable_hash)
            .unwrap()
            .is_some());
        assert!(store
            .torrent_library_assignment(&immutable_hash)
            .unwrap()
            .is_some());
    }

    #[test]
    fn migrates_v1_archive_jobs_with_safe_legacy_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO metadata(key, value) VALUES ('schema_version', '1');
             CREATE TABLE archive_jobs (
               id TEXT PRIMARY KEY,
               hash TEXT NOT NULL UNIQUE,
               state TEXT NOT NULL,
               source TEXT NOT NULL,
               destination TEXT NOT NULL,
               staging TEXT NOT NULL,
               manifest_json TEXT NOT NULL,
               codec_ok INTEGER NOT NULL,
               last_error TEXT,
               created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL
             );
             INSERT INTO archive_jobs
               (id, hash, state, source, destination, staging, manifest_json, codec_ok,
                created_at, updated_at)
             VALUES ('job', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'optimized',
                     '/downloads/a', '/library/a', '/library/.part', '{}', 0, 1, 1);",
        )
        .unwrap();
        drop(conn);

        let store = StateStore::open(&path).unwrap();
        let job = store.archive_job(&"a".repeat(40)).unwrap().unwrap();

        assert_eq!(job.library_id, LEGACY_LIBRARY_ID);
        assert_eq!(job.library_kind, LEGACY_LIBRARY_KIND);
        assert_eq!(job.route_source, LEGACY_ROUTE_SOURCE);
        assert_eq!(job.catalog_revision, 0);
        assert_eq!(job.target_snapshot_json, "{}");
        assert_eq!(job.attempts, 0);
        assert_eq!(job.next_attempt, 0);
        assert_eq!(
            store
                .connection()
                .unwrap()
                .query_row(
                    "SELECT value FROM metadata WHERE key='schema_version'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            SCHEMA_VERSION.to_string()
        );
    }

    #[test]
    fn torrent_assignments_are_atomic_and_epoch_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let first_hash = "A".repeat(40);
        let second_hash = "b".repeat(40);
        let assignments = vec![
            TorrentLibraryAssignmentUpsert {
                hash: first_hash.clone(),
                library_id: "local-main".to_string(),
                assignment_epoch: 3,
                name_snapshot: Some("one".to_string()),
            },
            TorrentLibraryAssignmentUpsert {
                hash: second_hash.clone(),
                library_id: "cloud-one".to_string(),
                assignment_epoch: 3,
                name_snapshot: Some("two".to_string()),
            },
        ];
        assert_eq!(
            store.set_torrent_library_assignments(&assignments).unwrap(),
            2
        );
        assert_eq!(
            store
                .torrent_library_assignment_at_epoch(&first_hash, 3)
                .unwrap()
                .unwrap()
                .hash,
            "a".repeat(40)
        );
        assert!(store
            .torrent_library_assignment_at_epoch(&first_hash, 4)
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .list_torrent_library_assignments_at_epoch(3)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            store.prune_torrent_library_assignments_before(4).unwrap(),
            2
        );

        let invalid_batch = vec![
            TorrentLibraryAssignmentUpsert {
                hash: "c".repeat(40),
                library_id: "local-main".to_string(),
                assignment_epoch: 4,
                name_snapshot: None,
            },
            TorrentLibraryAssignmentUpsert {
                hash: "prefix".to_string(),
                library_id: "local-main".to_string(),
                assignment_epoch: 4,
                name_snapshot: None,
            },
        ];
        assert!(store
            .set_torrent_library_assignments(&invalid_batch)
            .is_err());
        assert!(store.list_torrent_library_assignments().unwrap().is_empty());
    }

    #[test]
    fn library_index_replacement_is_atomic_and_tracks_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let entry = |name: &str, code: &str| LibraryIndexEntry {
            library_id: "local-main".to_string(),
            normalized_code: code.to_string(),
            name: name.to_string(),
            relative_path: name.to_string(),
            entry_kind: "directory".to_string(),
            size_bytes: None,
            modified_at: None,
            indexed_at: 0,
        };
        let entries = vec![entry("ABC-001", "abc-001"), entry("XYZ-002", "xyz-002")];
        let first = store.replace_library_index("local-main", &entries).unwrap();
        assert_eq!(first.entry_count, 2);
        assert_eq!(first.index_state, "fresh");
        assert_eq!(first.snapshot_revision, 1);
        assert_eq!(store.query_library_index(None, "ABC", 10).unwrap().len(), 1);

        // A duplicate primary key fails inside the transaction and preserves the prior snapshot.
        let duplicates = vec![entry("DUP", "one"), entry("DUP", "two")];
        assert!(store
            .replace_library_index("local-main", &duplicates)
            .is_err());
        assert_eq!(store.list_library_index("local-main").unwrap().len(), 2);
        assert_eq!(
            store
                .library_snapshot_status("local-main")
                .unwrap()
                .unwrap()
                .snapshot_revision,
            1
        );

        let replacement = vec![entry("NEW-003", "new-003")];
        let second = store
            .replace_library_index("local-main", &replacement)
            .unwrap();
        assert_eq!(second.entry_count, 1);
        assert_eq!(second.snapshot_revision, 2);
        store
            .set_library_health_status("local-main", "offline", Some("mount unavailable"))
            .unwrap();
        let status = store
            .library_snapshot_status("local-main")
            .unwrap()
            .unwrap();
        assert_eq!(status.health_state, "offline");
        assert_eq!(status.index_state, "fresh");
    }

    #[test]
    fn targeted_library_code_queries_span_bounded_sqlite_batches() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let entries = (0..300)
            .map(|index| LibraryIndexEntry {
                library_id: "local-main".to_string(),
                normalized_code: format!("code-{index:03}"),
                name: format!("CODE-{index:03}"),
                relative_path: format!("CODE-{index:03}"),
                entry_kind: "directory".to_string(),
                size_bytes: None,
                modified_at: None,
                indexed_at: 0,
            })
            .collect::<Vec<_>>();
        store.replace_library_index("local-main", &entries).unwrap();
        let requested = (0..260)
            .step_by(2)
            .map(|index| format!("CODE-{index:03}"))
            .chain(std::iter::once("missing".to_string()))
            .collect::<Vec<_>>();
        let matches = store.library_index_entries_by_codes(&requested).unwrap();
        assert_eq!(matches.len(), 130);
        assert!(matches.iter().all(|entry| entry
            .normalized_code
            .chars()
            .last()
            .is_some_and(|ch| ch.is_ascii_digit())));
    }

    #[test]
    fn library_health_episode_is_stable_until_the_state_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        store
            .set_library_snapshot_status(&LibrarySnapshotStatus {
                library_id: "local-main".to_string(),
                health_state: "offline".to_string(),
                health_message: Some("first failure".to_string()),
                health_checked_at: Some(123),
                index_state: "never".to_string(),
                index_message: None,
                indexed_at: None,
                entry_count: 0,
                snapshot_revision: 0,
                updated_at: 123,
            })
            .unwrap();

        store
            .set_library_health_status("local-main", "offline", Some("still unavailable"))
            .unwrap();
        let repeated = store
            .library_snapshot_status("local-main")
            .unwrap()
            .unwrap();
        assert_eq!(repeated.health_checked_at, Some(123));
        assert_eq!(
            repeated.health_message.as_deref(),
            Some("still unavailable")
        );
        assert!(repeated.updated_at > 123);

        store
            .set_library_health_status("local-main", "healthy", None)
            .unwrap();
        let recovered = store
            .library_snapshot_status("local-main")
            .unwrap()
            .unwrap();
        let recovered_episode = recovered.health_checked_at.unwrap();
        assert!(recovered_episode > 123);

        store
            .set_library_health_status("local-main", "healthy", Some("second probe"))
            .unwrap();
        assert_eq!(
            store
                .library_snapshot_status("local-main")
                .unwrap()
                .unwrap()
                .health_checked_at,
            Some(recovered_episode)
        );

        // A status row created by an older index-only path can have no episode timestamp.
        store
            .set_library_snapshot_status(&LibrarySnapshotStatus {
                library_id: "cloud-main".to_string(),
                health_state: "offline".to_string(),
                health_message: None,
                health_checked_at: None,
                index_state: "stale".to_string(),
                index_message: None,
                indexed_at: None,
                entry_count: 0,
                snapshot_revision: 0,
                updated_at: 123,
            })
            .unwrap();
        store
            .set_library_health_status("cloud-main", "offline", Some("still unavailable"))
            .unwrap();
        assert!(store
            .library_snapshot_status("cloud-main")
            .unwrap()
            .unwrap()
            .health_checked_at
            .is_some());
    }

    #[test]
    fn telegram_group_roles_and_proposals_are_scoped_and_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        store
            .set_telegram_group_role(-100, 42, Some("proposer"), 7)
            .unwrap();
        assert_eq!(
            store.telegram_group_role(-100, 42).unwrap().as_deref(),
            Some("proposer")
        );
        assert_eq!(store.telegram_group_role(-101, 42).unwrap(), None);
        let id = store
            .create_telegram_proposal(
                -100,
                42,
                "stop",
                &serde_json::json!({"selector":"abc"}),
                3600,
            )
            .unwrap();
        let proposal = store.telegram_proposal(&id).unwrap().unwrap();
        assert_eq!(proposal.state, "pending_admin");
        assert!(store
            .transition_telegram_proposal(&id, "pending_admin", "approved")
            .unwrap());
        assert!(!store
            .transition_telegram_proposal(&id, "pending_admin", "approved")
            .unwrap());
        store.set_telegram_group_role(-100, 42, None, 7).unwrap();
        assert_eq!(store.telegram_group_role(-100, 42).unwrap(), None);
    }

    #[test]
    fn telegram_proposals_are_bounded_and_crash_recovery_never_replays_execution() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        let mut ids = Vec::new();
        for index in 0..10 {
            ids.push(
                store
                    .create_telegram_proposal(
                        -100,
                        42,
                        "stop",
                        &serde_json::json!({"selector": format!("{index:040x}")}),
                        3600,
                    )
                    .unwrap(),
            );
        }
        assert!(store
            .create_telegram_proposal(
                -100,
                42,
                "stop",
                &serde_json::json!({"selector": "f".repeat(40)}),
                3600,
            )
            .unwrap_err()
            .to_string()
            .contains("maximum 10"));

        let executing = &ids[0];
        assert!(store
            .transition_telegram_proposal(executing, "pending_admin", "approved")
            .unwrap());
        assert!(store
            .transition_telegram_proposal(executing, "approved", "executing")
            .unwrap());
        // A second callback cannot acquire execution ownership.
        assert!(!store
            .transition_telegram_proposal(executing, "approved", "executing")
            .unwrap());

        let expiring = &ids[1];
        store
            .connection()
            .unwrap()
            .execute(
                "UPDATE telegram_proposals SET expires_at=0 WHERE id=?1",
                params![expiring],
            )
            .unwrap();
        let (interrupted, expired) = store.recover_actions().unwrap();
        assert_eq!(interrupted, 1);
        assert_eq!(expired, 1);
        assert_eq!(
            store.telegram_proposal(executing).unwrap().unwrap().state,
            "stale"
        );
        assert_eq!(
            store.telegram_proposal(expiring).unwrap().unwrap().state,
            "expired"
        );
    }
}
