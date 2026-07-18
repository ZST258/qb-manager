impl StateStore {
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
        if !matches!(
            expected_route_source,
            "tag" | "assignment" | "global" | "legacy"
        ) {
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
            // The live qB tag is checked while the catalog lock is held immediately before this
            // transaction. A tag route intentionally overrides any persisted assignment.
            "tag" | "legacy" => true,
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
}
