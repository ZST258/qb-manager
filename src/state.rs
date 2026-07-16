use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 1;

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
                "SELECT first_qualifying_at, progress, amount_left, state
                 FROM torrent_observations WHERE hash=?1 AND reason=?2",
                params![hash, reason],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let first = match previous {
            Some((first, old_progress, old_left, old_state))
                if progress <= old_progress && amount_left >= old_left && state == old_state =>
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
        tx.commit()?;
        Ok((interrupted as u64, expired as u64))
    }

    pub fn create_archive_job(&self, job: &ArchiveJobRecord) -> Result<()> {
        let now = now_unix();
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO archive_jobs
             (id, hash, state, source, destination, staging, manifest_json, codec_ok, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT(hash) DO NOTHING",
            params![
                job.id,
                job.hash,
                job.state,
                job.source,
                job.destination,
                job.staging,
                job.manifest_json,
                i64::from(job.codec_ok),
                now
            ],
        )?;
        Ok(())
    }

    pub fn archive_job(&self, hash: &str) -> Result<Option<ArchiveJobRecord>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT id, hash, state, source, destination, staging, manifest_json, codec_ok, last_error
             FROM archive_jobs WHERE hash=?1",
            params![hash],
            |row| {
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
                })
            },
        )
        .optional()
        .context("read archive job")
    }

    pub fn update_archive_state(&self, hash: &str, state: &str, error: Option<&str>) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE archive_jobs SET state=?2, last_error=?3, updated_at=?4 WHERE hash=?1",
            params![
                hash,
                state,
                error.map(|value| truncate(value, 2000)),
                now_unix()
            ],
        )?;
        Ok(())
    }

    pub fn pending_archive_jobs(&self) -> Result<Vec<ArchiveJobRecord>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, hash, state, source, destination, staging, manifest_json, codec_ok, last_error
             FROM archive_jobs WHERE state NOT IN ('completed', 'cancelled') ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], |row| {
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
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read archive jobs")
    }

    /// Stop automatic reconciliation without touching qBittorrent or any filesystem path.
    pub fn cancel_archive_job(&self, hash: &str) -> Result<bool> {
        let conn = self.connection()?;
        let changed = conn.execute(
            "UPDATE archive_jobs SET state='cancelled', updated_at=?2
             WHERE hash=?1 AND state NOT IN ('completed', 'cancelled')",
            params![hash, now_unix()],
        )?;
        Ok(changed == 1)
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
            "DELETE FROM torrent_observations WHERE last_seen_at < ?1",
            params![month_ago],
        )?;
        removed += tx.execute(
            "DELETE FROM archive_jobs
             WHERE state IN ('completed', 'cancelled') AND updated_at < ?1",
            params![quarter_ago],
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
         );
         CREATE TABLE IF NOT EXISTS hook_events (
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
    tx.execute(
        "INSERT INTO metadata(key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![SCHEMA_VERSION.to_string()],
    )?;
    tx.commit()?;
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
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", path.display()))
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn observation_requires_a_continuous_window() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(&dir.path().join("state.db")).unwrap();
        assert!(store
            .observe_condition("hash", "stalled", true, 0.1, 90, "stalledDL", 100, 30)
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .observe_condition("hash", "stalled", true, 0.1, 90, "stalledDL", 131, 30)
                .unwrap(),
            Some(100)
        );
        assert!(store
            .observe_condition("hash", "stalled", true, 0.2, 80, "stalledDL", 132, 30)
            .unwrap()
            .is_none());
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
}
