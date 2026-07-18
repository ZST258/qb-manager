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
