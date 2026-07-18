impl StateStore {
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
