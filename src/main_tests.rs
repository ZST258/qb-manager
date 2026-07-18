#[cfg(test)]
mod cli_tests {
    use super::*;

    type CapturedRequests = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    #[test]
    fn machine_output_detection_covers_json_and_quiet_commands() {
        for arguments in [
            vec!["qb", "status", "--json"],
            vec!["qb", "doctor", "--json"],
            vec!["qb", "find", "example", "--quiet"],
            vec!["qb", "torrent", "list", "--json"],
            vec!["qb", "jobs", "list", "--json"],
            vec!["qb", "lib", "assignments", "--json"],
            vec!["qb", "set", "ls", "--json"],
            vec!["qb", "uninstall", "--dry-run", "--json"],
        ] {
            let cli = Cli::try_parse_from(arguments).unwrap();
            assert!(command_uses_machine_output(&cli.command));
        }

        let cli = Cli::try_parse_from(["qb", "torrent", "list"]).unwrap();
        assert!(!command_uses_machine_output(&cli.command));
    }

    #[test]
    fn state_tones_encode_operator_meaning() {
        assert_eq!(tone_for_state("downloading"), Tone::Transfer);
        assert_eq!(tone_for_state("archive_copy"), Tone::Archive);
        assert_eq!(tone_for_state("retry_wait"), Tone::Warning);
        assert_eq!(tone_for_state("dead_letter"), Tone::Error);
        assert_eq!(tone_for_state("completed"), Tone::Success);
    }

    #[test]
    fn route_alert_tracker_suppresses_active_poll_repeats_and_rearms_after_resolution() {
        let mut tracker = RouteAlertTracker::default();
        let tags = vec!["qbm-missing".to_string()];
        let mut first = tracker.begin_poll();
        assert!(tracker.should_notify(&mut first, &"a".repeat(40), "ignored", &tags));
        assert!(!tracker.should_notify(&mut first, &"a".repeat(40), "ignored", &tags));
        tracker.finish_poll(first);

        let mut repeated = tracker.begin_poll();
        assert!(!tracker.should_notify(
            &mut repeated,
            &"a".repeat(40),
            "ignored",
            &tags
        ));
        tracker.finish_poll(repeated);
        let resolved = tracker.begin_poll();
        tracker.finish_poll(resolved);

        let mut recurred = tracker.begin_poll();
        assert!(tracker.should_notify(
            &mut recurred,
            &"a".repeat(40),
            "ignored",
            &tags
        ));
        tracker.retry_after_failure(&mut recurred, &"a".repeat(40), "ignored", &tags);
        tracker.finish_poll(recurred);
        let mut retry = tracker.begin_poll();
        assert!(tracker.should_notify(&mut retry, &"a".repeat(40), "ignored", &tags));
    }

    #[tokio::test]
    async fn interactive_status_fails_fast_when_daemon_control_socket_is_offline() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let media = root.path().join("media");
        let workspace = root.path().join("archive-workspace");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let catalog_path = root.path().join("libraries.yaml");
        CatalogStore::new(&catalog_path)
            .create(
                &LibraryCatalog {
                    catalog_version: CATALOG_VERSION,
                    revision: 1,
                    assignment_epoch: 0,
                    active_library: "local-main".to_string(),
                    libraries: vec![Library {
                        id: "local-main".to_string(),
                        name: "Local main".to_string(),
                        enabled: true,
                        archive_enabled: true,
                        index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                        backend: LibraryBackend::Local {
                            root: media,
                            workspace_root: workspace,
                        },
                    }],
                },
                &downloads,
            )
            .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                root.path().join("state.db").display(),
                root.path().join("jobs").display(),
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();

        let error = collect_status_view(&config).await.unwrap_err();
        assert!(format!("{error:#}").contains("control socket"));
    }

    fn spawn_read_only_qb_server() -> (String, CapturedRequests, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = requests.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0_u8; 4096];
                let count = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..count]);
                captured
                    .lock()
                    .unwrap()
                    .push(request.lines().next().unwrap_or_default().to_string());
                let body = if request.contains("/api/v2/app/version") {
                    "5.2.3"
                } else {
                    "[]"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        (endpoint, requests, server)
    }

    fn local_library(root: PathBuf) -> Library {
        let workspace_root = root
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .join("archive-workspace-local-test");
        let _ = std::fs::create_dir_all(&workspace_root);
        Library {
            id: "local-test".to_string(),
            name: "Local test".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
            backend: LibraryBackend::Local {
                root,
                workspace_root,
            },
        }
    }

    #[test]
    fn library_health_notifications_only_follow_state_transitions() {
        assert_eq!(
            library_health_notification(None, "offline"),
            LibraryHealthNotification::Waiting
        );
        assert_eq!(
            library_health_notification(Some("healthy"), "offline"),
            LibraryHealthNotification::Waiting
        );
        assert_eq!(
            library_health_notification(Some("unknown"), "offline"),
            LibraryHealthNotification::Waiting
        );
        assert_eq!(
            library_health_notification(Some("offline"), "offline"),
            LibraryHealthNotification::None
        );
        assert_eq!(
            library_health_notification(Some("offline"), "healthy"),
            LibraryHealthNotification::Recovered
        );
        assert_eq!(
            library_health_notification(Some("healthy"), "healthy"),
            LibraryHealthNotification::None
        );
    }

    #[test]
    fn torrent_lifecycle_distinguishes_seeding_from_archive_ready() {
        assert_eq!(
            torrent_lifecycle(0.80, 20, "stalledDL"),
            TorrentLifecycle::Downloading
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "uploading"),
            TorrentLifecycle::Seeding
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "stalledUP"),
            TorrentLifecycle::Seeding
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "stoppedUP"),
            TorrentLifecycle::ArchiveReady
        );
        assert_eq!(
            torrent_lifecycle(1.0, 0, "pausedUP"),
            TorrentLifecycle::ArchiveReady
        );
        assert_eq!(
            torrent_lifecycle(1.0, 1, "stoppedUP"),
            TorrentLifecycle::Downloading
        );
    }

    #[test]
    fn local_library_check_requires_a_canonical_real_directory() {
        let root = tempfile::tempdir().unwrap();
        let library = local_library(root.path().to_path_buf());
        assert!(check_one_library(&library, false).is_ok());

        let noncanonical = root.path().join("child/..");
        std::fs::create_dir(root.path().join("child")).unwrap();
        let error = check_one_library(&local_library(noncanonical), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("must already be canonical"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn local_library_check_rejects_a_symlink_root() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let link = root.path().join("library-link");
        symlink(root.path(), &link).unwrap();
        let error = check_one_library(&local_library(link), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("must not be a symlink"), "{error}");
    }

    #[test]
    fn torrent_assignment_rejects_archive_targets_after_detach() {
        let root = tempfile::tempdir().unwrap();
        let state = qb_manager::state::StateStore::open(&root.path().join("state.db")).unwrap();
        let hash = "a".repeat(40);
        let assignments = [qb_manager::state::TorrentLibraryAssignmentUpsert {
            hash: hash.clone(),
            library_id: "local-main".to_string(),
            assignment_epoch: 0,
            name_snapshot: Some("example".to_string()),
        }];

        state.set_torrent_library_assignments(&assignments).unwrap();
        state
            .create_archive_job(&qb_manager::state::ArchiveJobRecord {
                id: "job-test".to_string(),
                hash: hash.clone(),
                state: "planned".to_string(),
                source: "/downloads/example".to_string(),
                destination: "/library/example".to_string(),
                staging: "/library/.qb-manager.part.job-test".to_string(),
                manifest_json: "{}".to_string(),
                codec_ok: false,
                last_error: None,
                library_id: "local-main".to_string(),
                library_kind: "local".to_string(),
                catalog_revision: 1,
                catalog_digest: "digest".to_string(),
                route_source: "assignment".to_string(),
                target_snapshot_json: "{}".to_string(),
                attempts: 0,
                next_attempt: 0,
                layout_version: 1,
                display_name: "example".to_string(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();

        state.set_torrent_library_assignments(&assignments).unwrap();
        assert!(state
            .claim_archive_detach(&hash, "local-main", "digest", "assignment", 0)
            .unwrap());
        assert!(state
            .transition_archive_state(
                &hash,
                qb_manager::state::ArchiveJobState::Detaching,
                qb_manager::state::ArchiveJobState::Detached,
            )
            .unwrap());
        let error = state
            .set_torrent_library_assignments(&assignments)
            .unwrap_err();
        assert!(error.to_string().contains(&hash));
        assert!(error.to_string().contains("state detached"));
        assert!(error.to_string().contains("target is immutable"));
    }

    #[test]
    fn archive_failure_notification_uses_durable_job_context_without_assuming_telemetry() {
        let root = tempfile::tempdir().unwrap();
        let state = qb_manager::state::StateStore::open(&root.path().join("state.db")).unwrap();
        assert!(latest_archive_failure_notification(&state)
            .unwrap()
            .is_none());
        let hash = "c".repeat(40);
        state
            .create_archive_job(&qb_manager::state::ArchiveJobRecord {
                id: "job-notification".to_string(),
                hash: hash.clone(),
                state: "detached".to_string(),
                source: "/downloads/example".to_string(),
                destination: "/library/example".to_string(),
                staging: "/workspace/job-notification/payload".to_string(),
                manifest_json: "{}".to_string(),
                codec_ok: false,
                last_error: None,
                library_id: "local-main".to_string(),
                library_kind: "local".to_string(),
                catalog_revision: 1,
                catalog_digest: "digest".to_string(),
                route_source: "global".to_string(),
                target_snapshot_json: r#"{"library":{"id":"local-main","name":"Main archive"}}"#
                    .to_string(),
                attempts: 0,
                next_attempt: 0,
                layout_version: 2,
                display_name: "Example title".to_string(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();

        let notification = latest_archive_failure_notification(&state)
            .unwrap()
            .unwrap();
        assert_eq!(notification.hash, hash);
        assert_eq!(notification.name, "Example title");
        assert_eq!(notification.library_id, "local-main");
        assert_eq!(notification.library_label, "Main archive (local-main)");
        assert_eq!(notification.library_kind, "local");
    }

    #[test]
    fn parses_intent_based_commands() {
        let cli = Cli::try_parse_from(["qb", "find", "SSIS", "--source", "library"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Find {
                source: SearchSource::Library,
                ..
            })
        ));
        let cli = Cli::try_parse_from(["qb", "check", "abc123", "--only", "duplicate"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Check {
                only: Some(CheckKind::Duplicate),
                ..
            })
        ));
        let cli = Cli::try_parse_from(["qb", "optimize", "/tmp/video.mp4", "--dry-run"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Optimize { dry_run: true, .. })
        ));
        let cli = Cli::try_parse_from(["qb", "run", "--once", "--dry-run"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Run {
                once: true,
                dry_run: true
            })
        ));
        let cli = Cli::try_parse_from(["qb", "jobs", "list", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Jobs {
                command: JobsCommand::List { json: true }
            })
        ));
        let cli = Cli::try_parse_from([
            "qb",
            "jobs",
            "rebuild-planned",
            "--hash",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--hash",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "--yes",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Jobs {
                command: JobsCommand::RebuildPlanned {
                    hashes,
                    yes: true,
                    ..
                }
            }) if hashes.len() == 2
        ));
        let cli = Cli::try_parse_from(["qb", "lib", "use", "cloud-main", "--all"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Lib {
                command: LibCommand::Use { all: true, .. }
            })
        ));
        let cli = Cli::try_parse_from([
            "qb",
            "lib",
            "add",
            "rclone",
            "cloud-main",
            "--mount",
            "/media/cloud",
            "--remote",
            "Google:Media",
            "--workspace",
            "/archive/cloud-main",
            "--rclone-config",
            "/etc/qb-manager/credentials/rclone.conf",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Lib {
                command: LibCommand::Add {
                    command: LibAddCommand::Rclone {
                        remote_workspace: None,
                        ..
                    }
                }
            })
        ));
        let cli = Cli::try_parse_from([
            "qb",
            "lib",
            "assign",
            "cloud-main",
            "0123456789ab",
            "abcdef012345",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Lib {
                command: LibCommand::Assign { torrents, .. }
            }) if torrents.len() == 2
        ));
        let cli =
            Cli::try_parse_from(["qb", "set", "safety.auto_tag_new_torrents", "true"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Set { args, json: false })
                if args == ["safety.auto_tag_new_torrents", "true"]
        ));
        let cli = Cli::try_parse_from(["qb", "set", "ls", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Set { args, json: true }) if args == ["ls"]
        ));
    }

    #[test]
    fn combined_check_exit_code_prefers_findings() {
        assert_eq!(combine_check_codes(0, 0), 0);
        assert_eq!(combine_check_codes(3, 3), 3);
        assert_eq!(combine_check_codes(3, 2), 2);
        assert_eq!(combine_check_codes(1, 2), 1);
    }

    #[tokio::test]
    async fn pure_dry_run_does_not_create_local_state() {
        let (endpoint, requests, server) = spawn_read_only_qb_server();

        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.yaml");
        let state_db = root.path().join("state/state.db");
        let job_dir = root.path().join("jobs");
        let hook_dir = root.path().join("downloads/.qb-manager/inbox");
        std::fs::create_dir(root.path().join("downloads")).unwrap();
        std::fs::create_dir(root.path().join("library")).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\nhooks:\n  finished:\n    inbox_dir: {}\n",
                root.path().join("downloads").display(),
                root.path().join("library").display(),
                state_db.display(),
                job_dir.display(),
                hook_dir.display(),
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();

        run_once_dry(&config).await.unwrap();
        server.join().unwrap();

        assert!(!state_db.exists());
        assert!(!job_dir.exists());
        assert!(!hook_dir.exists());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }

    #[tokio::test]
    async fn deployment_gate_poll_preserves_every_external_input_queue() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let count = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..count]);
            assert!(request.starts_with("GET /api/v2/sync/maindata?rid=0 "));
            let body = r#"{"rid":1,"full_update":true,"torrents":{},"torrents_removed":[]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let library = root.path().join("library");
        let inbox = downloads.join(".qb-manager/inbox");
        let codec_queue = root.path().join("codec.queue");
        let dup_queue = root.path().join("dup.queue");
        let codec_state_path = root.path().join("codec-state.json");
        let dup_state_path = root.path().join("dup-state.json");
        let state_path = root.path().join("state.db");
        let job_dir = root.path().join("jobs");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::create_dir_all(&library).unwrap();
        let hook_path = inbox.join("finished.job");
        std::fs::write(
            &hook_path,
            serde_json::json!({
                "version": 1,
                "event": "torrent_finished",
                "hash": "a".repeat(40),
                "created_at": 1
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(&codec_queue, format!("{}\n", "b".repeat(40))).unwrap();
        std::fs::write(&dup_queue, format!("{}\n", "c".repeat(40))).unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\nhooks:\n  finished:\n    enabled: true\n    inbox_dir: {}\ncodec_check:\n  enabled: true\n  state_file: {}\n  queue_file: {}\ndup_check:\n  enabled: true\n  state_file: {}\n  queue_file: {}\n",
                downloads.display(),
                library.display(),
                state_path.display(),
                job_dir.display(),
                inbox.display(),
                codec_state_path.display(),
                codec_queue.display(),
                dup_state_path.display(),
                dup_queue.display(),
            ),
        )
        .unwrap();
        let cfg = Config::load(&config_path).unwrap();
        let state = Arc::new(qb_manager::state::StateStore::open(&state_path).unwrap());
        state
            .enqueue_notification(
                "deployment-test",
                "generic",
                "en",
                &serde_json::json!({"html":"pending"}),
            )
            .unwrap();
        state
            .enqueue_telegram_updates(
                &[
                    qb_manager::state::TelegramUpdateInput {
                        update_id: 42,
                        kind: "read_only".to_string(),
                        action: serde_json::json!({"data":"/status"}),
                    },
                    qb_manager::state::TelegramUpdateInput {
                        update_id: 43,
                        kind: "mutation".to_string(),
                        action: serde_json::json!({"data":"tm:start:abc"}),
                    },
                ],
                None,
            )
            .unwrap();
        assert_eq!(
            state
                .claim_next_telegram_update()
                .unwrap()
                .unwrap()
                .update_id,
            42
        );
        assert_eq!(
            state
                .claim_next_telegram_update()
                .unwrap()
                .unwrap()
                .update_id,
            43
        );
        let proposal = state
            .create_telegram_proposal(
                -100,
                42,
                "stop",
                &serde_json::json!({"selector":"a".repeat(40)}),
                3600,
            )
            .unwrap();
        assert!(state
            .transition_telegram_proposal(&proposal, "pending_admin", "approved")
            .unwrap());
        assert!(state
            .transition_telegram_proposal(&proposal, "approved", "executing")
            .unwrap());
        state
            .record_archive_event(&qb_manager::state::ArchiveEvent {
                id: "deployment-old-history".to_string(),
                hash: "d".repeat(40),
                job_id: None,
                phase: Some("completed".to_string()),
                operation: "complete".to_string(),
                level: "info".to_string(),
                message: "must survive the deployment gate".to_string(),
                progress: None,
                created_at: 1,
            })
            .unwrap();

        recover_runtime_state(&state, false).unwrap();

        let mut client = QbClient::new(&cfg).unwrap();
        let notifier = Notifier::from_config(&cfg);
        let mut codec_state = CodecState::default();
        let mut dup_state = DupState::default();
        let mut skip_state = SkipSmallState::default();
        let mut secs_since_dup_scan = cfg.dup_check.new_torrent_scan_secs;
        let mut snapshot = qb_manager::snapshot::TorrentSnapshot::default();
        let mut automation_state = qb_manager::automation::TorrentAutomationState::uninitialized();
        let automation_path = root.path().join("automation.json");
        let disk_io = Arc::new(tokio::sync::Semaphore::new(1));
        let mut library_cache = LibraryIndexCache::default();
        let mut route_alerts = RouteAlertTracker::default();

        poll_once(
            &cfg,
            &mut client,
            &notifier,
            &mut codec_state,
            &mut dup_state,
            &mut skip_state,
            &mut secs_since_dup_scan,
            &mut snapshot,
            None,
            &mut automation_state,
            &automation_path,
            &state,
            &disk_io,
            None,
            &mut library_cache,
            None,
            &mut route_alerts,
            false,
            true,
        )
        .await
        .unwrap();
        server.join().unwrap();

        assert!(hook_path.is_file());
        assert!(state.pending_hook_events(10).unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(codec_queue).unwrap(),
            format!("{}\n", "b".repeat(40))
        );
        assert_eq!(
            std::fs::read_to_string(dup_queue).unwrap(),
            format!("{}\n", "c".repeat(40))
        );
        assert!(!codec_state_path.exists());
        assert!(!dup_state_path.exists());
        assert!(!automation_path.exists());
        assert_eq!(state.pending_notifications(10).unwrap().len(), 1);
        let telegram = state.unresolved_telegram_updates(10).unwrap();
        assert_eq!(telegram.len(), 2);
        assert!(telegram.iter().all(|update| update.state == "processing"));
        assert_eq!(state.executing_action_count().unwrap(), 1);
        assert_eq!(
            state
                .archive_events(Some(&"d".repeat(40)), 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn version_two_pure_dry_run_never_touches_catalog_lock_or_runtime_paths() {
        let (endpoint, requests, server) = spawn_read_only_qb_server();
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let library_root = root.path().join("library");
        let catalog_dir = root.path().join("catalog");
        let catalog_path = catalog_dir.join("libraries.yaml");
        let config_path = root.path().join("config.yaml");
        let state_db = root.path().join("state/state.db");
        let job_dir = root.path().join("jobs");
        let hook_dir = root.path().join("downloads/.qb-manager/inbox");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&library_root).unwrap();
        std::fs::create_dir_all(&catalog_dir).unwrap();
        let catalog = LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: "local-main".to_string(),
            libraries: vec![Library {
                id: "local-main".to_string(),
                name: "Local".to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                backend: LibraryBackend::Local {
                    root: library_root,
                    workspace_root: root.path().join("workspace/local-main"),
                },
            }],
        };
        std::fs::write(&catalog_path, serde_yaml::to_string(&catalog).unwrap()).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: {endpoint}\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\nhooks:\n  finished:\n    inbox_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                state_db.display(),
                job_dir.display(),
                hook_dir.display(),
            ),
        )
        .unwrap();
        let config_before = std::fs::read(&config_path).unwrap();
        let catalog_before = std::fs::read(&catalog_path).unwrap();
        let store = CatalogStore::new(&catalog_path);
        assert!(!store.lock_path().exists());
        let config = Config::load(&config_path).unwrap();

        run_once_dry(&config).await.unwrap();
        server.join().unwrap();

        assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
        assert_eq!(std::fs::read(&catalog_path).unwrap(), catalog_before);
        assert!(!store.lock_path().exists());
        assert!(!state_db.exists());
        assert!(!state_db.parent().unwrap().exists());
        assert!(!job_dir.exists());
        assert!(!hook_dir.exists());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }

    #[test]
    fn route_epoch_preserves_then_invalidates_per_torrent_assignment() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        std::fs::create_dir(&downloads).unwrap();
        let catalog_path = root.path().join("libraries.yaml");
        let state_path = root.path().join("state.db");
        let config_path = root.path().join("config.yaml");
        let libraries = ["local-a", "local-b", "local-c"]
            .into_iter()
            .map(|id| Library {
                id: id.to_string(),
                name: id.to_string(),
                enabled: true,
                archive_enabled: true,
                index_interval_secs: 1800,
                backend: LibraryBackend::Local {
                    root: root.path().join(id),
                    workspace_root: root.path().join("workspace").join(id),
                },
            })
            .collect();
        let catalog = LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: "local-a".to_string(),
            libraries,
        };
        let store = CatalogStore::new(&catalog_path);
        store.create(&catalog, &downloads).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                state_path.display(),
                root.path().join("jobs").display(),
            ),
        )
        .unwrap();
        let cfg = Config::load(&config_path).unwrap();
        let state = qb_manager::state::StateStore::open(&state_path).unwrap();
        let hash = "a".repeat(40);
        state
            .set_torrent_library_assignment(&hash, "local-b", 0, Some("example"))
            .unwrap();

        let route = resolve_archive_route(&cfg, &state, &hash, "managed").unwrap();
        assert_eq!(route.library.id, "local-b");
        assert_eq!(route.source, "assignment");

        store
            .update(&downloads, |catalog| {
                catalog.active_library = "local-c".to_string();
                Ok(())
            })
            .unwrap();
        let route = resolve_archive_route(&cfg, &state, &hash, "qbm-local-a").unwrap();
        assert_eq!(route.library.id, "local-a");
        assert_eq!(route.source, "tag");

        let route = resolve_archive_route(&cfg, &state, &hash, "qbm-missing, managed").unwrap();
        assert_eq!(route.library.id, "local-b");
        assert_eq!(route.source, "assignment");
        assert_eq!(route.ignored_tags, vec!["qbm-missing"]);

        let conflict = resolve_archive_route(
            &cfg,
            &state,
            &hash,
            "qbm-local-b, qbm-local-a, qbm-local-b",
        )
        .unwrap_err();
        let conflict = conflict.downcast_ref::<ArchiveTagRouteError>().unwrap();
        assert_eq!(conflict.kind, "conflicting qbm tags");
        assert_eq!(conflict.tags, vec!["qbm-local-a", "qbm-local-b"]);

        store
            .update(&downloads, |catalog| {
                catalog
                    .libraries
                    .iter_mut()
                    .find(|library| library.id == "local-a")
                    .unwrap()
                    .archive_enabled = false;
                Ok(())
            })
            .unwrap();
        let unavailable =
            resolve_archive_route(&cfg, &state, &hash, "qbm-local-a").unwrap_err();
        assert_eq!(
            unavailable
                .downcast_ref::<ArchiveTagRouteError>()
                .unwrap()
                .kind,
            "unavailable qbm library"
        );

        store
            .update(&downloads, |catalog| {
                catalog.assignment_epoch += 1;
                Ok(())
            })
            .unwrap();
        let route = resolve_archive_route(&cfg, &state, &hash, "managed").unwrap();
        assert_eq!(route.library.id, "local-c");
        assert_eq!(route.source, "global");
    }

    #[test]
    fn guarded_library_mutations_serialize_assignment_and_recheck_unfinished_jobs() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let local_a = root.path().join("local-a");
        let local_b = root.path().join("local-b");
        std::fs::create_dir(&downloads).unwrap();
        std::fs::create_dir(&local_a).unwrap();
        std::fs::create_dir(&local_b).unwrap();
        let catalog_path = root.path().join("libraries.yaml");
        let state_path = root.path().join("state.db");
        let config_path = root.path().join("config.yaml");
        let catalog = LibraryCatalog {
            catalog_version: CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: "local-a".to_string(),
            libraries: vec![
                Library {
                    id: "local-a".to_string(),
                    name: "Local A".to_string(),
                    enabled: true,
                    archive_enabled: true,
                    index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                    backend: LibraryBackend::Local {
                        root: local_a,
                        workspace_root: root.path().join("workspace/local-a"),
                    },
                },
                Library {
                    id: "local-b".to_string(),
                    name: "Local B".to_string(),
                    enabled: true,
                    archive_enabled: true,
                    index_interval_secs: DEFAULT_LOCAL_INDEX_INTERVAL_SECS,
                    backend: LibraryBackend::Local {
                        root: local_b.clone(),
                        workspace_root: root.path().join("workspace/local-b"),
                    },
                },
            ],
        };
        let store = CatalogStore::new(&catalog_path);
        store.create(&catalog, &downloads).unwrap();
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                state_path.display(),
                root.path().join("jobs").display(),
            ),
        )
        .unwrap();
        let cfg = Config::load(&config_path).unwrap();
        qb_manager::state::StateStore::open(&state_path).unwrap();

        // Hold the same shared catalog lock used by `qb lib assign`, but pause immediately before
        // its SQLite write. A delete/disable guard must wait for this lock and then observe the
        // newly committed assignment instead of checking SQLite before acquiring its own lock.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let assignment_store = store.clone();
        let assignment_downloads = downloads.clone();
        let assignment_state_path = state_path.clone();
        let assignment_hash = "a".repeat(40);
        let assignment_hash_for_thread = assignment_hash.clone();
        let assignment = std::thread::spawn(move || {
            let state =
                qb_manager::state::StateStore::open(&assignment_state_path).expect("open state");
            assignment_store.with_locked_catalog(&assignment_downloads, |catalog| {
                let library = catalog.find("local-b").context("local-b must exist")?;
                if !library.enabled || !library.archive_enabled {
                    bail!("local-b is not assignable");
                }
                locked_tx.send(()).expect("announce shared lock");
                continue_rx.recv().expect("continue assignment");
                state.set_torrent_library_assignment(
                    &assignment_hash_for_thread,
                    "local-b",
                    catalog.assignment_epoch,
                    Some("example"),
                )
            })
        });
        locked_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();

        let delete_store = store.clone();
        let delete_cfg = cfg.clone();
        let (delete_started_tx, delete_started_rx) = std::sync::mpsc::channel();
        let delete = std::thread::spawn(move || {
            delete_started_tx.send(()).unwrap();
            guarded_library_update(
                &delete_cfg,
                &delete_store,
                "local-b",
                LibraryMutationGuard::Unreferenced,
                |catalog| {
                    catalog.libraries.retain(|library| library.id != "local-b");
                    Ok(())
                },
            )
        });
        delete_started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let delete_was_blocked = !delete.is_finished();
        continue_tx.send(()).unwrap();
        assignment.join().unwrap().unwrap();
        let delete_error = delete.join().unwrap().unwrap_err().to_string();

        assert!(
            delete_was_blocked,
            "exclusive catalog update bypassed a shared assignment lock"
        );
        assert!(
            delete_error.contains("per-torrent assignments"),
            "{delete_error}"
        );
        assert!(store.load(&downloads).unwrap().find("local-b").is_some());
        let state = qb_manager::state::StateStore::open(&state_path).unwrap();
        assert_eq!(
            state
                .torrent_library_assignment(&assignment_hash)
                .unwrap()
                .unwrap()
                .library_id,
            "local-b"
        );

        state
            .create_archive_job(&qb_manager::state::ArchiveJobRecord {
                id: "job-edit-guard".to_string(),
                hash: "b".repeat(40),
                state: "planned".to_string(),
                source: downloads.join("example").display().to_string(),
                destination: local_b.join("example").display().to_string(),
                staging: local_b
                    .join(".qb-manager.part.job-edit-guard")
                    .display()
                    .to_string(),
                manifest_json: "{}".to_string(),
                codec_ok: false,
                last_error: None,
                library_id: "local-b".to_string(),
                library_kind: "local".to_string(),
                catalog_revision: 1,
                catalog_digest: "digest".to_string(),
                route_source: "assignment".to_string(),
                target_snapshot_json: "{}".to_string(),
                attempts: 0,
                next_attempt: 0,
                layout_version: 1,
                display_name: "example".to_string(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();
        let replacement = root.path().join("replacement");
        let edit_error = guarded_library_update(
            &cfg,
            &store,
            "local-b",
            LibraryMutationGuard::NoUnfinishedJobs,
            |catalog| {
                let LibraryBackend::Local { root, .. } = &mut catalog
                    .libraries
                    .iter_mut()
                    .find(|library| library.id == "local-b")
                    .unwrap()
                    .backend
                else {
                    unreachable!();
                };
                *root = replacement.clone();
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            edit_error.contains("unfinished archive jobs"),
            "{edit_error}"
        );
        assert_eq!(
            store
                .load(&downloads)
                .unwrap()
                .find("local-b")
                .unwrap()
                .root(),
            local_b
        );
    }

    fn catalog_v1_migration_fixture() -> (tempfile::TempDir, Config, String) {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let local_root = root.path().join("media/local-main");
        let cloud_mount = root.path().join("media/cloud-google");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&local_root).unwrap();
        std::fs::create_dir_all(&cloud_mount).unwrap();
        let catalog_path = root.path().join("libraries.yaml");
        let raw = format!(
            r#"catalog_version: 1
revision: 7
assignment_epoch: 2
active_library: local-main
libraries:
  - id: local-main
    name: Local Main
    enabled: true
    archive_enabled: true
    kind: local
    root: {}
  - id: cloud-google
    name: Google Cloud
    enabled: true
    archive_enabled: true
    kind: rclone_mount
    mount_path: {}
    remote_root: "Google:"
    rclone_config: /etc/rclone/rclone.conf
    rclone_binary: /usr/bin/rclone
"#,
            local_root.display(),
            cloud_mount.display(),
        );
        std::fs::write(&catalog_path, &raw).unwrap();
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "config_version: 2\nqbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\nlibraries:\n  catalog_file: {}\nrules: {{}}\nruntime:\n  state_db: {}\n  job_dir: {}\n",
                downloads.display(),
                catalog_path.display(),
                root.path().join("state/state.db").display(),
                root.path().join("jobs").display(),
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        (root, config, raw)
    }

    #[test]
    fn catalog_v1_production_shape_dry_run_then_migrates_under_lock() {
        let (root, config, raw) = catalog_v1_migration_fixture();
        let workspace = root.path().join("archive/local-main");
        let workspace_mapping = format!("local-main={}", workspace.display());
        let store = CatalogStore::new(&config.libraries.catalog_file);
        let backup = PathBuf::from(format!(
            "{}.v1.bak",
            config.libraries.catalog_file.display()
        ));

        migrate_library_catalog_v2(
            &config,
            true,
            std::slice::from_ref(&workspace_mapping),
            &[],
            &["cloud-google".to_string()],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config.libraries.catalog_file).unwrap(),
            raw
        );
        assert!(!backup.exists());
        assert!(!store.lock_path().exists());
        assert!(!config.runtime.state_db.exists());

        migrate_library_catalog_v2(
            &config,
            false,
            &[workspace_mapping],
            &[],
            &["cloud-google".to_string()],
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(&backup).unwrap(), raw);
        let migrated: LibraryCatalog =
            serde_yaml::from_str(&std::fs::read_to_string(&config.libraries.catalog_file).unwrap())
                .unwrap();
        assert_eq!(migrated.catalog_version, CATALOG_VERSION);
        assert_eq!(migrated.revision, 8);
        let local = migrated.find("local-main").unwrap();
        assert!(local.archive_enabled);
        assert_eq!(local.workspace_root(), workspace);
        let cloud = migrated.find("cloud-google").unwrap();
        assert!(!cloud.archive_enabled);
        assert_eq!(cloud.workspace_root(), Path::new(""));
        let LibraryBackend::RcloneMount {
            remote_root,
            remote_workspace_root,
            ..
        } = &cloud.backend
        else {
            panic!("expected cloud rclone library");
        };
        assert_eq!(remote_root, "Google:");
        assert!(remote_workspace_root.is_empty());
        assert!(store.lock_path().is_file());
    }

    #[test]
    fn catalog_v1_migration_rejects_active_disable_and_non_quiescent_state() {
        let (_root, config, raw) = catalog_v1_migration_fixture();
        let workspace_mapping = format!(
            "local-main={}",
            config
                .libraries
                .catalog_file
                .parent()
                .unwrap()
                .join("archive/local-main")
                .display()
        );
        let active_error = migrate_library_catalog_v2(
            &config,
            true,
            std::slice::from_ref(&workspace_mapping),
            &[],
            &["local-main".to_string(), "cloud-google".to_string()],
        )
        .unwrap_err()
        .to_string();
        assert!(
            active_error.contains("default archive library"),
            "{active_error}"
        );

        let state = qb_manager::state::StateStore::open(&config.runtime.state_db).unwrap();
        state
            .enqueue_hook_event("migration-blocker", "finished", &"a".repeat(40))
            .unwrap();
        drop(state);
        let error = migrate_library_catalog_v2(
            &config,
            false,
            &[workspace_mapping],
            &[],
            &["cloud-google".to_string()],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("requires quiescent state"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&config.libraries.catalog_file).unwrap(),
            raw
        );
        assert!(!PathBuf::from(format!(
            "{}.v1.bak",
            config.libraries.catalog_file.display()
        ))
        .exists());
    }
}
