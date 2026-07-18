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
}
