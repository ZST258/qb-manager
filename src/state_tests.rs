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

        let tagged_hash = "b".repeat(40);
        let mut tagged_job = archive_job(&tagged_hash, ArchiveJobState::Planned);
        tagged_job.route_source = "tag".to_string();
        store
            .create_archive_job(&tagged_job)
            .unwrap();
        store
            .set_torrent_library_assignment(
                &tagged_hash,
                "local-other",
                0,
                Some("tag override"),
            )
            .unwrap();
        assert!(store
            .claim_archive_detach(&tagged_hash, "local-main", "digest", "tag", 0)
            .unwrap());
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
