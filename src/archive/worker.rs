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
    let phase = ArchiveJobState::parse(&current.state)?;
    if matches!(
        phase,
        ArchiveJobState::Detached
            | ArchiveJobState::Optimized
            | ArchiveJobState::Committed
            | ArchiveJobState::Cleaning
    ) {
        require_archive_destination_reservation(state, &current)?;
    }
    match phase {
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
            let mut cleaning = current;
            cleaning.state = ArchiveJobState::Cleaning.as_str().to_string();
            record_archive_event(
                state,
                &cleaning,
                "source_cleanup",
                "info",
                "live qBittorrent absence verified; source cleanup authorized",
            );
            report_archive_activity(
                state,
                &cleaning,
                "source_cleanup",
                "queued",
                Some("live qBittorrent absence verified; cleanup is ready"),
                None,
                Some(Path::new(&cleaning.source)),
            );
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
    if crate::control::submodule_torrent(client, &job.hash)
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
                schedule_reconciliation_retry(state, &job, &error, "test_reconcile");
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
            schedule_reconciliation_retry(&state, job, &error, "detach_recovery");
        }
    }

    let mut completed = 0usize;
    for job in state.ready_archive_jobs()? {
        let phase = match ArchiveJobState::parse(&job.state) {
            Ok(phase) => phase,
            Err(error) => {
                schedule_reconciliation_retry(&state, &job, &error, "phase_parse");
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
            Err(error) => schedule_reconciliation_retry(&state, &job, &error, "reconcile"),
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
#[allow(clippy::large_enum_variant)]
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
        let publish_protocol = snapshot.publish_protocol;
        let library = snapshot.library;
        let mut client = QbClient::new(cfg)?;
        let name = Path::new(&job.destination)
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.hash.clone());
        match ArchiveJobState::parse(&job.state)? {
            ArchiveJobState::Planned => {
                let live = crate::control::submodule_torrent(&mut client, &job.hash)
                    .await?
                    .with_context(|| {
                        format!(
                            "planned torrent {} is absent; worker refuses to infer detach",
                            job.hash
                        )
                    })?;
                if job.library_kind == "rclone_mount"
                    && publish_protocol == ArchivePublishProtocol::CopyMarkerV1
                {
                    let catalog_digest = job.catalog_digest.clone();
                    let route_source = job.route_source.clone();
                    replan_attached_job(
                        cfg,
                        &state,
                        &live,
                        &library,
                        job.catalog_revision,
                        &catalog_digest,
                        &route_source,
                        &mut job,
                    )?;
                    job = state
                        .archive_job(&job.hash)?
                        .context("legacy rclone plan disappeared after protocol upgrade")?;
                }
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
        schedule_reconciliation_retry(&state, &original, error, "archive_worker");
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
        Ok(true) => {
            let detail = format!("{operation} failed: {message}; retry in {delay}s");
            report_archive_activity(
                state,
                &retry_job,
                "retry_wait",
                "retry_wait",
                Some(&detail),
                None,
                None,
            );
            record_archive_event(state, &retry_job, "retry_wait", "error", &detail);
            warn!(
                hash = %job.hash,
                state = %retry_job.state,
                delay_secs = delay,
                error = %message,
                operation,
                "archive phase failed; retry scheduled without losing its safe boundary"
            );
        }
        Ok(false) => {
            if retry_job.state == ArchiveJobState::NeedsAttention.as_str() {
                // The phase itself deliberately parked the job and already recorded the precise
                // blocking operation. Do not replace that status with a generic retry label.
                warn!(
                    hash = %job.hash,
                    error = %message,
                    operation,
                    "archive phase parked for operator attention"
                );
                return;
            }
            let detail = format!("{operation} failed after the job became terminal: {message}");
            report_archive_activity(
                state,
                &retry_job,
                "retry_wait",
                "blocked",
                Some(&detail),
                None,
                None,
            );
            record_archive_event(state, &retry_job, "retry_wait", "error", &detail);
            warn!(
                hash = %job.hash,
                error = %message,
                operation,
                "archive phase failed after job became terminal"
            );
        }
        Err(schedule_error) => {
            let detail = format!(
                "{operation} failed and retry persistence failed: {message}; {schedule_error:#}"
            );
            report_archive_activity(
                state,
                &retry_job,
                "retry_wait",
                "blocked",
                Some(&detail),
                None,
                None,
            );
            record_archive_event(state, &retry_job, "retry_wait", "error", &detail);
            warn!(
                hash = %job.hash,
                error = %message,
                schedule_error = %format!("{schedule_error:#}"),
                operation,
                "archive phase failed and its retry could not be persisted"
            );
        }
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
