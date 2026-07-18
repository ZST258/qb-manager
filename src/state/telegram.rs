impl StateStore {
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
}
