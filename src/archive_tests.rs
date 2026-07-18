#[cfg(test)]
mod tests {
    use super::*;

    type MockRequestCount = std::sync::Arc<std::sync::atomic::AtomicUsize>;

    #[test]
    fn sampled_sha256_ranges_are_stable_disjoint_and_span_the_file() {
        let size = 6 * 1024 * 1024 * 1024_u64;
        let ranges = sampled_sha256_ranges(size);
        assert_eq!(ranges.len(), 100);
        assert_eq!(ranges, sampled_sha256_ranges(size));
        for (index, &(offset, length)) in ranges.iter().enumerate() {
            let index = u64::try_from(index).unwrap();
            let interval_start = size * index / SAMPLED_SHA256_SEGMENTS;
            let interval_end = size * (index + 1) / SAMPLED_SHA256_SEGMENTS;
            assert_eq!(length, SAMPLED_SHA256_SEGMENT_BYTES);
            assert!(offset >= interval_start);
            assert!(offset + length <= interval_end);
        }
        assert!(ranges
            .windows(2)
            .all(|pair| pair[0].0 + pair[0].1 <= pair[1].0));
        assert!(ranges[0].0 < size / 100);
        assert!(ranges[99].0 + ranges[99].1 > size * 99 / 100);
        assert_eq!(
            ranges.iter().map(|(_, length)| length).sum::<u64>(),
            100 * 1024 * 1024
        );
    }

    #[test]
    fn sampled_sha256_small_files_read_the_complete_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("small.mkv");
        std::fs::write(&path, b"complete small payload").unwrap();
        let before = std::fs::metadata(&path).unwrap();
        assert_eq!(sampled_sha256_ranges(before.len()), vec![(0, before.len())]);
        let original =
            stable_file_content_digest(&path, &before, ContentDigestScheme::SampledSha256100x1mV1)
                .unwrap();
        std::fs::write(&path, b"Complete small payload").unwrap();
        let after = std::fs::metadata(&path).unwrap();
        let changed =
            stable_file_content_digest(&path, &after, ContentDigestScheme::SampledSha256100x1mV1)
                .unwrap();
        assert_ne!(original, changed);
    }

    #[test]
    fn sampled_sha256_detects_changes_at_the_first_middle_and_last_sample() {
        use std::io::{Seek as _, Write as _};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.mkv");
        let size = SAMPLED_SHA256_FULL_FILE_MAX_BYTES + SAMPLED_SHA256_SEGMENTS;
        let mut file = File::create(&path).unwrap();
        file.set_len(size).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let baseline = stable_file_content_digest(
            &path,
            &metadata,
            ContentDigestScheme::SampledSha256100x1mV1,
        )
        .unwrap();
        let ranges = sampled_sha256_ranges(size);
        for index in [0_usize, 49, 99] {
            let offset = ranges[index].0 + ranges[index].1 / 2;
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&[u8::try_from(index + 1).unwrap()]).unwrap();
            file.sync_all().unwrap();
            let changed_metadata = std::fs::metadata(&path).unwrap();
            let changed = stable_file_content_digest(
                &path,
                &changed_metadata,
                ContentDigestScheme::SampledSha256100x1mV1,
            )
            .unwrap();
            assert_ne!(
                baseline, changed,
                "sample {index} did not affect the digest"
            );
        }
    }

    #[test]
    fn unsampled_change_is_rejected_by_frozen_metadata() {
        use std::io::{Seek as _, Write as _};

        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let path = source.join("large.mkv");
        let size = 200 * 1024 * 1024_u64;
        let file = File::create(&path).unwrap();
        file.set_len(size).unwrap();
        let frozen = capture_source_cleanup_manifest_metadata(&source).unwrap();
        let ranges = sampled_sha256_ranges(size);
        let gap = ranges[0].0 + ranges[0].1;
        assert!(gap < ranges[1].0);
        let replacement = source.join("replacement.tmp");
        let mut replacement_file = File::create(&replacement).unwrap();
        replacement_file.set_len(size).unwrap();
        replacement_file.seek(SeekFrom::Start(gap)).unwrap();
        replacement_file
            .write_all(b"changed outside every sample")
            .unwrap();
        replacement_file.sync_all().unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let current = capture_source_cleanup_manifest_metadata(&source).unwrap();
        assert!(!source_cleanup_manifest_metadata_matches(&current, &frozen));
    }

    #[test]
    fn missing_digest_scheme_is_recognized_but_full_verification_is_retired() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy.mkv");
        std::fs::write(&path, b"legacy full hash").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let mut identity = source_path_identity(Path::new("legacy.mkv"), &metadata);
        identity.content_sha256 = Some(format!(
            "{:x}",
            Sha256::digest(std::fs::read(&path).unwrap())
        ));
        let mut encoded = serde_json::to_value(&identity).unwrap();
        encoded
            .as_object_mut()
            .unwrap()
            .remove("content_digest_scheme");
        let decoded: SourcePathIdentity = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.content_digest_scheme, None);
        let error = file_content_matches_identity(&path, &metadata, &decoded).unwrap_err();
        assert!(error.to_string().contains("full_sha256_v1"));
        assert!(error.to_string().contains("retired"));
    }

    #[test]
    fn new_cleanup_identity_persists_the_sampled_scheme() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();

        let cleanup = capture_source_cleanup_manifest(&source).unwrap();

        assert_eq!(
            cleanup.file_identities[0].content_digest_scheme,
            Some(ContentDigestScheme::SampledSha256100x1mV1)
        );
        assert!(serde_json::to_string(&cleanup)
            .unwrap()
            .contains("sampled_sha256_100x1m_v1"));
        assert!(ensure_cleanup_uses_retired_full_sha256(&cleanup).is_err());

        let mut legacy = cleanup.clone();
        for identity in &mut legacy.file_identities {
            identity.content_digest_scheme = None;
        }
        ensure_cleanup_uses_retired_full_sha256(&legacy).unwrap();
    }

    #[test]
    fn layout_v2_never_regenerates_a_missing_source_baseline() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, _, _, _) = local_test_job(&root, "optimized");
        job.layout_version = 2;
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot.source_cleanup_manifest = None;
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();

        let error = persist_local_cleanup_manifest(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("refusing to regenerate"));
    }

    #[tokio::test]
    async fn offline_rebuild_replaces_cancelled_full_job_with_sampled_new_identity() {
        use std::io::{Read as _, Write as _};

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"payload").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot.publish_protocol = ArchivePublishProtocol::IncompleteRenameV2;
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(snapshot.library.workspace_root()).unwrap());
        let LibraryBackend::Local { root, .. } = &snapshot.library.backend else {
            panic!("expected local library")
        };
        let mut legacy = capture_local_cleanup_manifest(&source, root).unwrap();
        for identity in &mut legacy.file_identities {
            identity.content_digest_scheme = None;
        }
        snapshot.source_cleanup_manifest = Some(legacy);
        job.layout_version = 2;
        job.staging = snapshot
            .library
            .workspace_root()
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();
        assert!(state.cancel_archive_job(&job.hash).unwrap());
        config.archive.enabled = false;
        config.rules.min_file_size_mb = 0;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let hash = job.hash.clone();
        let source_text = source.display().to_string();
        let server = std::thread::spawn(move || {
            for request_index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let read = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let body = if request.contains("/api/v2/torrents/files") {
                    "[{\"index\":0,\"name\":\"source/video.mkv\",\"size\":7,\"priority\":1,\"progress\":1.0}]".to_string()
                } else {
                    assert!(request.contains("/api/v2/torrents/info"), "{request}");
                    serde_json::json!([{
                        "hash": hash,
                        "name": "sampled rebuild",
                        "progress": 1.0,
                        "amount_left": 0,
                        "ratio": 1.0,
                        "state": "stoppedUP",
                        "content_path": source_text,
                        "tags": "qb-manager"
                    }])
                    .to_string()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
                assert!(request_index < 3);
            }
        });
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let rebuilt = rebuild_cancelled_planned_fingerprints(
            &config,
            &state,
            &mut client,
            &[job.hash.clone()],
        )
        .await
        .unwrap();
        server.join().unwrap();

        assert_eq!(rebuilt.len(), 1);
        assert_ne!(rebuilt[0].new_job_id, job.id);
        let current = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(current.state, ArchiveJobState::Planned.as_str());
        assert_eq!(current.id, rebuilt[0].new_job_id);
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&current.target_snapshot_json).unwrap();
        assert!(snapshot
            .source_cleanup_manifest
            .unwrap()
            .file_identities
            .iter()
            .all(|identity| {
                identity.content_digest_scheme == Some(ContentDigestScheme::SampledSha256100x1mV1)
            }));
    }

    fn spawn_qb_presence_sequence(
        hash: String,
        content_path: String,
        presence: Vec<bool>,
    ) -> (String, MockRequestCount, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let captured = count.clone();
        let server = std::thread::spawn(move || {
            for present in presence {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock qB accept failed: {error}"),
                    }
                };
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                captured.fetch_add(1, Ordering::SeqCst);
                let body = if present {
                    serde_json::json!([{
                        "hash": hash.clone(),
                        "name": "re-added",
                        "progress": 1.0,
                        "amount_left": 0,
                        "ratio": 1.0,
                        "state": "uploading",
                        "content_path": content_path.clone(),
                        "tags": "qb-manager"
                    }])
                    .to_string()
                } else {
                    "[]".to_string()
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
        (endpoint, count, server)
    }

    #[test]
    fn rejects_parent_components_in_manifest() {
        let root = Path::new("/tmp/root");
        assert!(manifest_path(root, "../escape.mkv").is_none());
        assert!(manifest_path(root, "/absolute.mkv").is_none());
        assert_eq!(
            manifest_path(root, "root/video.mkv").unwrap(),
            root.join("video.mkv")
        );
    }

    #[test]
    fn exact_component_never_returns_dot_or_unsafe_separators() {
        assert_eq!(safe_component_without_hash("../"), "archive");
        assert_eq!(safe_component_without_hash("A/B"), "A_B");
    }

    #[test]
    fn exact_component_is_ext4_safe_and_reserves_conflict_suffix() {
        let value = "影".repeat(200);
        let component = safe_component_without_hash(&value);

        assert!(component.len() <= EXT4_COMPONENT_MAX_BYTES - 5);
        assert!(!component.contains("abcdef"));
        assert!(std::str::from_utf8(component.as_bytes()).is_ok());
    }

    #[test]
    fn download_root_file_uses_exact_media_code_wrapper() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, _, _, _, _, _) = local_test_job(&root, "planned");
        config.paths.path_map.push(crate::config::PathMapEntry {
            from: PathBuf::from("/downloads"),
            to: config.paths.download_dir.clone(),
        });
        let source = config.paths.download_dir.join("hhd800.com@LULU-277.mp4");
        std::fs::write(&source, b"media").unwrap();
        let mapped = config
            .validate_download_path(Path::new("/downloads/hhd800.com@LULU-277.mp4"))
            .unwrap();
        let torrent = Torrent {
            hash: "9b464bb4e84e6d257629922bc1e433f3d3caaff4".to_string(),
            name: "+++ [FHD] LULU-277 a very long torrent title".to_string(),
            ..Torrent::default()
        };

        assert_eq!(mapped, source);
        assert_eq!(
            destination_name(&config, &torrent, &mapped).unwrap(),
            "LULU-277"
        );
    }

    #[test]
    fn download_root_file_falls_back_to_its_stem_without_hash() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, _, _, _) = local_test_job(&root, "planned");
        let source = config.paths.download_dir.join("Vacation Movie.mp4");
        std::fs::write(&source, b"media").unwrap();
        let torrent = Torrent {
            hash: "a".repeat(40),
            name: "A title without a media code".to_string(),
            ..Torrent::default()
        };

        assert_eq!(
            destination_name(&config, &torrent, &source).unwrap(),
            "Vacation Movie"
        );
    }

    #[test]
    fn nested_file_and_directory_use_the_same_exact_code_naming_as_bare_files() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, directory, _, _) = local_test_job(&root, "planned");
        let nested_root = config.paths.download_dir.join("existing-wrapper");
        std::fs::create_dir(&nested_root).unwrap();
        let nested_file = nested_root.join("LULU-277.mp4");
        std::fs::write(&nested_file, b"media").unwrap();
        let torrent = Torrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "+++ [FHD] LULU-277 existing torrent title".to_string(),
            ..Torrent::default()
        };

        assert_eq!(
            destination_name(&config, &torrent, &nested_file).unwrap(),
            "LULU-277"
        );
        assert_eq!(
            destination_name(&config, &torrent, &directory).unwrap(),
            "LULU-277"
        );
    }

    #[test]
    fn directory_without_a_code_uses_its_name_without_a_hash_suffix() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, directory, _, _) = local_test_job(&root, "planned");
        let torrent = Torrent {
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            name: "A title without a media code".to_string(),
            ..Torrent::default()
        };

        assert_eq!(
            destination_name(&config, &torrent, &directory).unwrap(),
            directory.file_name().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn exact_media_code_wrapper_obeys_existing_conflict_policy() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, _, _, _, _, _) = local_test_job(&root, "planned");
        let library = root.path().join("library");
        std::fs::create_dir(library.join("LULU-277")).unwrap();

        let error = choose_destination(&config, &library, "LULU-277").unwrap_err();
        assert!(error.to_string().contains("destination already exists"));

        config.archive.conflict_policy = ConflictPolicy::Suffix;
        assert_eq!(
            choose_destination(&config, &library, "LULU-277").unwrap(),
            library.join("LULU-277-1")
        );
    }

    #[test]
    fn destination_selector_applies_fail_and_suffix_to_sqlite_reservation_collisions() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, _, job, _, _, _) = local_test_job(&root, "planned");
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let library_root = snapshot.library.root().to_path_buf();

        let error = select_and_reserve_library_destination(
            &config,
            &snapshot.library,
            job.catalog_revision,
            &library_root,
            "LULU-277",
            |_| Ok(DestinationReservationAttempt::<()>::Collision),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("reserved by another unfinished job"));

        config.archive.conflict_policy = ConflictPolicy::Suffix;
        let mut attempts = 0;
        let (destination, ()) = select_and_reserve_library_destination(
            &config,
            &snapshot.library,
            job.catalog_revision,
            &library_root,
            "LULU-277",
            |_| {
                attempts += 1;
                if attempts == 1 {
                    Ok(DestinationReservationAttempt::Collision)
                } else {
                    Ok(DestinationReservationAttempt::Accepted(()))
                }
            },
        )
        .unwrap();
        assert_eq!(destination, library_root.join("LULU-277-1"));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn rclone_reservation_key_uses_remote_namespace_not_mount_alias() {
        let first = Library {
            id: "cloud-one".to_string(),
            name: "Cloud one".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 1800,
            backend: LibraryBackend::RcloneMount {
                mount_path: PathBuf::from("/mnt/cloud-one"),
                remote_root: "Google:Media/".to_string(),
                workspace_root: PathBuf::from("/workspace/cloud-one"),
                remote_workspace_root: "Google:Workspace/cloud-one".to_string(),
                rclone_config: PathBuf::from("/etc/rclone.conf"),
                rclone_binary: PathBuf::from("/usr/bin/rclone"),
                transfers: 1,
                checkers: 1,
                multi_thread_streams: 1,
            },
        };
        let mut second = first.clone();
        second.id = "cloud-two".to_string();
        if let LibraryBackend::RcloneMount {
            mount_path,
            remote_root,
            ..
        } = &mut second.backend
        {
            *mount_path = PathBuf::from("/mnt/cloud-two");
            *remote_root = "Google:Media".to_string();
        }

        let first_key =
            archive_destination_reservation_key(&first, Path::new("/mnt/cloud-one/LULU-277"))
                .unwrap();
        let second_key =
            archive_destination_reservation_key(&second, Path::new("/mnt/cloud-two/LULU-277"))
                .unwrap();
        let suffix_key =
            archive_destination_reservation_key(&second, Path::new("/mnt/cloud-two/LULU-277-1"))
                .unwrap();

        assert_eq!(first_key, second_key);
        assert_ne!(first_key, suffix_key);
    }

    #[test]
    fn local_planned_conflict_is_resuffixed_before_detach_without_touching_existing_media() {
        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        config.archive.conflict_policy = ConflictPolicy::Suffix;
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let library_root = snapshot.library.root().to_path_buf();
        let occupied = library_root.join("LULU-277");
        std::fs::create_dir(&occupied).unwrap();
        std::fs::write(occupied.join("existing.mkv"), b"existing").unwrap();
        job.destination = occupied.to_string_lossy().into_owned();
        job.staging = snapshot
            .library
            .workspace_root()
            .join(&job.id)
            .join("payload")
            .to_string_lossy()
            .into_owned();
        job.layout_version = 2;
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, &library_root).unwrap());
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(snapshot.library.workspace_root()).unwrap());
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();
        let torrent = Torrent {
            hash: job.hash.clone(),
            name: "LULU-277".to_string(),
            content_path: source.to_string_lossy().into_owned(),
            ..Torrent::default()
        };

        ensure_planned_destination_available(
            &config,
            &state,
            &torrent,
            &snapshot.library,
            job.catalog_revision,
            &job.catalog_digest.clone(),
            &job.route_source.clone(),
            &mut job,
        )
        .unwrap();

        assert_eq!(Path::new(&job.destination), library_root.join("LULU-277-1"));
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().destination,
            job.destination
        );
        assert_eq!(
            std::fs::read(occupied.join("existing.mkv")).unwrap(),
            b"existing"
        );
        assert!(source.is_dir());
    }

    #[test]
    fn single_file_source_cannot_collide_with_the_internal_marker_name() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join(LOCAL_MARKER_NAME);
        std::fs::write(&source, b"media").unwrap();

        let error = ensure_source_marker_name_is_free(&source).unwrap_err();

        assert!(error.to_string().contains("reserved marker name"));
        assert_eq!(std::fs::read(&source).unwrap(), b"media");
    }

    #[test]
    fn local_marker_rejects_manifest_over_16_mib() {
        let entry = LocalLayoutEntry {
            relative_path_hex: "61".repeat(64),
            size: 1,
        };
        let marker = LocalArchiveMarker {
            version: LOCAL_MARKER_VERSION_V2,
            workspace_transfer_protocol: WorkspaceTransferProtocol::CopyV1,
            job_id: "jobtest".to_string(),
            torrent_hash: "a".repeat(40),
            library_id: "legacy-local".to_string(),
            catalog_revision: 0,
            destination_relative: PathBuf::from("movie"),
            manifest_sha256: "b".repeat(64),
            source_cleanup_sha256: "d".repeat(64),
            payload: LocalLayoutSummary {
                digest_sha256: "c".repeat(64),
                file_count: 130_000,
                total_bytes: 130_000,
                files: vec![entry; 130_000],
                directories: Vec::new(),
            },
        };

        let error = encode_local_marker(&marker).unwrap_err();

        assert!(error.to_string().contains("16 MiB"));
    }

    #[test]
    fn same_filesystem_preflight_reserves_both_marker_copies() {
        assert_eq!(
            same_filesystem_marker_reserve(MAX_LOCAL_MARKER_BYTES),
            2 * MAX_LOCAL_MARKER_BYTES + LOCAL_METADATA_RESERVE
        );
        assert_eq!(same_filesystem_marker_reserve(u64::MAX), u64::MAX);
    }

    #[test]
    fn same_filesystem_transfer_commits_atomically() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        attach_cleanup_manifest(&mut job, &source);

        state.create_archive_job(&job).unwrap();
        reconcile_job(&config, &state, &job).unwrap();

        assert!(!source.exists());
        assert!(!staging.exists());
        assert_eq!(
            std::fs::read(destination.join("video.mkv")).unwrap(),
            b"payload"
        );
        assert!(destination.join(LOCAL_MARKER_NAME).is_file());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
    }

    #[test]
    fn same_filesystem_transfer_rejects_replacement_after_optimized_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let replacement = source.join("replacement.tmp");
        std::fs::write(&replacement, b"new-bytes").unwrap();
        std::fs::rename(&replacement, &video).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("identity changed"), "{error:#}");
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
        assert!(!destination.exists());
        assert!(!staging.exists());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Optimized.as_str()
        );
    }

    #[test]
    fn transfer_refuses_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        std::fs::create_dir(&destination).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("marker"));
        assert!(source.exists());
    }

    #[test]
    fn tree_layout_detects_equal_size_but_different_content_shape() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("left");
        let right = root.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        std::fs::write(left.join("a.mkv"), b"1234").unwrap();
        std::fs::write(right.join("b.mkv"), b"1234").unwrap();
        let left_layout = tree_layout(&left).unwrap();
        let right_layout = tree_layout(&right).unwrap();
        assert_ne!(left_layout, right_layout);
        assert_eq!(
            left_layout.iter().map(|(_, size)| size).sum::<u64>(),
            right_layout.iter().map(|(_, size)| size).sum::<u64>()
        );
    }

    #[test]
    fn rclone_layout_manifest_does_not_replace_the_cleanup_identity_binding() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("video.mkv"), b"same-layout").unwrap();
        let original = capture_source_cleanup_manifest(&source).unwrap();
        let mut different_identity = original.clone();
        different_identity.root_identity.canonical_path = root.path().join("replacement-source");

        // Layout/count/size alone cannot distinguish a replaced source tree. The separate cleanup
        // digest can, and is what the rclone claim/completion markers bind to.
        assert_eq!(
            rclone_manifest_from_cleanup(&original).unwrap(),
            rclone_manifest_from_cleanup(&different_identity).unwrap()
        );
        assert_ne!(
            source_cleanup_digest(&original).unwrap(),
            source_cleanup_digest(&different_identity).unwrap()
        );
    }

    #[test]
    fn local_write_probe_is_clean_and_non_destructive() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let library = Library {
            id: "local-main".to_string(),
            name: "Local".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 1800,
            backend: LibraryBackend::Local {
                root: root.path().to_path_buf(),
                workspace_root: workspace.path().to_path_buf(),
            },
        };
        verify_target_writable(&library, 1, "job-test").unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn same_device_workspace_selects_hardlink_without_leaving_probe_entries() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.mkv");
        let workspace = root.path().join("workspace");
        std::fs::write(&source, b"media").unwrap();
        std::fs::create_dir(&workspace).unwrap();

        assert_eq!(
            select_workspace_transfer_protocol(&source, &workspace).unwrap(),
            WorkspaceTransferProtocol::HardlinkCowV1
        );
        assert_eq!(std::fs::read_dir(&workspace).unwrap().count(), 0);
        assert_eq!(std::fs::read(&source).unwrap(), b"media");
    }

    #[test]
    fn hardlink_cow_marker_cleanup_recovers_only_an_empty_terminal_job_directory() {
        let root = tempfile::tempdir().unwrap();
        let (_, _, job, source, _, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"media").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let workspace_job = snapshot.library.workspace_root().join(&job.id);
        std::fs::create_dir(&workspace_job).unwrap();

        // This is the exact shape left by a crash after unlinking and syncing the COW marker.
        remove_matching_cow_marker(&job, &snapshot, &cleanup, &workspace_job).unwrap();

        std::fs::write(workspace_job.join("unexpected"), b"do-not-remove").unwrap();
        let error =
            remove_matching_cow_marker(&job, &snapshot, &cleanup, &workspace_job).unwrap_err();
        assert!(error.to_string().contains("has no COW marker"));
        assert_eq!(
            std::fs::read(workspace_job.join("unexpected")).unwrap(),
            b"do-not-remove"
        );
    }

    #[test]
    fn layout_v2_optimizes_in_workspace_and_only_publishes_final_payload() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        let LibraryBackend::Local {
            root: media_root, ..
        } = &snapshot.library.backend
        else {
            panic!("expected local test library");
        };
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, media_root).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(optimized.state, ArchiveJobState::Optimized.as_str());
        let activity = state.archive_activities(10).unwrap().pop().unwrap();
        assert_eq!(activity.operation, "local_publish");
        assert_eq!(activity.status, "queued");
        let optimization_events = state.archive_events(Some(&job.hash), 32).unwrap();
        assert!(optimization_events
            .iter()
            .any(|event| event.operation == "workspace_verify"));
        assert!(optimization_events
            .iter()
            .any(|event| event.operation == "small_file_cleanup"));
        assert!(source.join("video.mkv").is_file());
        let source_video = source.join("video.mkv");
        let workspace_video = Path::new(&optimized.staging).join("video.mkv");
        assert!(workspace_video.is_file());
        assert_eq!(
            metadata_device_inode(&std::fs::symlink_metadata(&source_video).unwrap()),
            metadata_device_inode(&std::fs::symlink_metadata(&workspace_video).unwrap())
        );
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&optimized.target_snapshot_json).unwrap();
        let cow_marker = read_optional_cow_marker(
            &workspace_cow_marker_path(&workspace_root.join(&job.id)).unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cow_marker.phase, WorkspaceCowPhase::Complete);
        assert_eq!(
            snapshot.workspace_transfer_protocol,
            WorkspaceTransferProtocol::HardlinkCowV1
        );
        assert!(!destination.exists());
        assert_eq!(
            std::fs::read_dir(root.path().join("library"))
                .unwrap()
                .count(),
            0
        );

        reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap();
        let committed = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(committed.state, ArchiveJobState::Committed.as_str());
        assert!(destination.join("video.mkv").is_file());
        assert!(source.join("video.mkv").is_file());
        assert_eq!(
            metadata_device_inode(&std::fs::symlink_metadata(source.join("video.mkv")).unwrap()),
            metadata_device_inode(
                &std::fs::symlink_metadata(destination.join("video.mkv")).unwrap()
            )
        );
        assert!(!Path::new(&committed.staging).exists());

        assert!(state
            .transition_archive_state(
                &job.hash,
                ArchiveJobState::Committed,
                ArchiveJobState::Cleaning,
            )
            .unwrap());
        let cleaning = state.archive_job(&job.hash).unwrap().unwrap();
        reconcile_local_job(
            &config,
            &state,
            &cleaning,
            FilesystemPhaseMode::CleanupAuthorized,
        )
        .unwrap();
        assert!(!source.exists());
        assert!(!workspace_root.join(&job.id).exists());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
        assert!(state.archive_activities(10).unwrap().is_empty());
        let completed_events = state.archive_events(Some(&job.hash), 64).unwrap();
        for operation in [
            "local_publish",
            "local_verify",
            "source_cleanup",
            "workspace_cleanup",
            "complete",
        ] {
            assert!(
                completed_events
                    .iter()
                    .any(|event| event.operation == operation),
                "missing {operation} telemetry event"
            );
        }
    }

    #[test]
    fn hardlink_workspace_recovers_an_owned_partial_materialization() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, _, _) = local_test_job(&root, "detached");
        std::fs::write(source.join("one.mkv"), b"one").unwrap();
        std::fs::write(source.join("two.mkv"), b"two").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        let cleanup = capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap();
        snapshot.source_cleanup_manifest = Some(cleanup.clone());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        let workspace_job = workspace_root.join(&job.id);
        let payload = workspace_job.join("payload");
        std::fs::create_dir(&workspace_job).unwrap();
        write_cow_marker_atomic(
            &workspace_cow_marker_path(&workspace_job).unwrap(),
            &expected_building_cow_marker(&job, &cleanup).unwrap(),
        )
        .unwrap();
        std::fs::create_dir(&payload).unwrap();
        hardlink_regular_file(&source.join("one.mkv"), &payload.join("one.mkv")).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();

        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(optimized.state, ArchiveJobState::Optimized.as_str());
        for name in ["one.mkv", "two.mkv"] {
            assert_eq!(
                metadata_device_inode(&std::fs::symlink_metadata(source.join(name)).unwrap()),
                metadata_device_inode(&std::fs::symlink_metadata(payload.join(name)).unwrap())
            );
        }
        let marker = read_optional_cow_marker(&workspace_cow_marker_path(&workspace_job).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(marker.phase, WorkspaceCowPhase::Complete);
    }

    #[cfg(unix)]
    #[test]
    fn hardlink_publish_defers_file_permissions_until_source_is_removed() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"complete").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o3750)).unwrap();
        std::fs::set_permissions(&video, std::fs::Permissions::from_mode(0o6754)).unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(std::fs::metadata(&video).unwrap().mode() & 0o7777, 0o6754);
        reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(destination.join("video.mkv"))
                .unwrap()
                .mode()
                & 0o7777,
            0o6754
        );
        assert_eq!(
            std::fs::metadata(&destination).unwrap().mode() & 0o7777,
            0o700
        );
        assert!(state
            .transition_archive_state(
                &job.hash,
                ArchiveJobState::Committed,
                ArchiveJobState::Cleaning,
            )
            .unwrap());
        let cleaning = state.archive_job(&job.hash).unwrap().unwrap();
        reconcile_local_job(
            &config,
            &state,
            &cleaning,
            FilesystemPhaseMode::CleanupAuthorized,
        )
        .unwrap();

        assert!(!source.exists());
        assert_eq!(
            std::fs::metadata(destination.join("video.mkv"))
                .unwrap()
                .mode()
                & 0o7777,
            0o754
        );
        assert_eq!(
            std::fs::metadata(&destination).unwrap().mode() & 0o7777,
            0o750
        );
    }

    #[cfg(unix)]
    #[test]
    fn hardlink_post_link_metadata_rejects_external_mode_change_before_publish() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"complete").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.workspace_transfer_protocol = WorkspaceTransferProtocol::HardlinkCowV1;
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();
        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        std::fs::set_permissions(&video, std::fs::Permissions::from_mode(0o600)).unwrap();

        let error = reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap_err();

        assert!(error.to_string().contains("source identity"));
        assert!(video.exists());
        assert!(!destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn layout_v2_publish_preserves_sanitized_modes() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        assert_eq!(sanitized_publish_mode(0, false), 0o400);
        assert_eq!(sanitized_publish_mode(0, true), 0o500);
        assert_eq!(sanitized_publish_mode(0o6754, false), 0o754);
        assert_eq!(sanitized_publish_mode(0o3771, true), 0o771);

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "detached");
        let nested = source.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let video = nested.join("video.mkv");
        std::fs::write(&video, b"complete").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o3750)).unwrap();
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o3771)).unwrap();
        std::fs::set_permissions(&video, std::fs::Permissions::from_mode(0o6754)).unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        reconcile_local_job(
            &config,
            &state,
            &optimized,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap();

        assert_eq!(
            std::fs::metadata(&destination).unwrap().mode() & 0o7777,
            0o750
        );
        assert_eq!(
            std::fs::metadata(destination.join("nested"))
                .unwrap()
                .mode()
                & 0o7777,
            0o771
        );
        assert_eq!(
            std::fs::metadata(destination.join("nested/video.mkv"))
                .unwrap()
                .mode()
                & 0o7777,
            0o754
        );
    }

    #[test]
    fn retry_failure_is_exposed_as_durable_activity_and_event() {
        let root = tempfile::tempdir().unwrap();
        let (_, state, job, _, _, _) = local_test_job(&root, "detached");
        state.create_archive_job(&job).unwrap();

        schedule_reconciliation_retry(
            &state,
            &job,
            &anyhow::anyhow!("workspace unavailable"),
            "archive_worker",
        );

        let persisted = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(
            persisted.last_error.as_deref(),
            Some("workspace unavailable")
        );
        assert!(persisted.next_attempt > 0);
        let activity = state.archive_activities(10).unwrap().pop().unwrap();
        assert_eq!(activity.operation, "retry_wait");
        assert_eq!(activity.status, "retry_wait");
        assert!(activity
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("archive_worker failed")));
        let events = state.archive_events(Some(&job.hash), 10).unwrap();
        assert!(events.iter().any(|event| {
            event.operation == "retry_wait"
                && event.level == "error"
                && event.message.contains("workspace unavailable")
        }));
    }

    #[test]
    fn telemetry_validation_failure_does_not_change_archive_state() {
        let root = tempfile::tempdir().unwrap();
        let (_, state, job, _, _, _) = local_test_job(&root, "detached");
        state.create_archive_job(&job).unwrap();

        report_archive_activity(
            &state,
            &job,
            "INVALID OPERATION",
            "running",
            Some("must be ignored"),
            None,
            None,
        );
        record_archive_event(&state, &job, "INVALID OPERATION", "info", "must be ignored");

        assert!(state.archive_activities(10).unwrap().is_empty());
        assert!(state
            .archive_events(Some(&job.hash), 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Detached.as_str()
        );
    }

    #[test]
    fn faststart_summary_exposes_scan_remux_and_file_failure_details() {
        let root = tempfile::tempdir().unwrap();
        let (_, state, job, source, _, _) = local_test_job(&root, "detached");
        state.create_archive_job(&job).unwrap();
        let failed_path = source.join("broken.mp4");
        let summary = FaststartSummary {
            total: 2,
            skipped: 0,
            remuxed: 1,
            failed: 1,
            results: vec![
                crate::faststart::FileResult {
                    path: source.join("ok.mp4"),
                    action: FaststartAction::Remuxed,
                    detail: "remuxed".to_string(),
                },
                crate::faststart::FileResult {
                    path: failed_path.clone(),
                    action: FaststartAction::Failed,
                    detail: "ffmpeg failed".to_string(),
                },
            ],
        };

        report_faststart_summary(&state, &job, &summary);

        let activity = state.archive_activities(10).unwrap().pop().unwrap();
        assert_eq!(activity.operation, "faststart_remux");
        assert_eq!(
            activity.progress,
            Some(ArchiveProgress {
                current: 2,
                total: 2,
                unit: "files".to_string(),
            })
        );
        assert_eq!(
            activity.current_item.as_deref(),
            Some(failed_path.to_string_lossy().as_ref())
        );
        let events = state.archive_events(Some(&job.hash), 10).unwrap();
        assert!(events
            .iter()
            .any(|event| event.operation == "faststart_scan"));
        assert!(events.iter().any(|event| {
            event.operation == "faststart_remux"
                && event.level == "error"
                && event.message.contains("ffmpeg failed")
        }));
    }

    #[test]
    fn layout_v2_rclone_preparation_keeps_mount_and_source_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, _, _) = local_test_job(&root, "detached");
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        let mount_path = root.path().join("library");
        let workspace_root = root.path().join("workspace");
        let library = Library {
            id: "cloud-main".to_string(),
            name: "Cloud".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 3600,
            backend: LibraryBackend::RcloneMount {
                mount_path: mount_path.clone(),
                remote_root: "cloud:media".to_string(),
                workspace_root: workspace_root.clone(),
                remote_workspace_root: "cloud:qb-manager-archive/cloud-main".to_string(),
                rclone_config: root.path().join("rclone.conf"),
                rclone_binary: root.path().join("rclone"),
                transfers: 1,
                checkers: 2,
                multi_thread_streams: 1,
            },
        };
        let snapshot = ArchiveTargetSnapshot {
            library,
            publish_protocol: ArchivePublishProtocol::CopyMarkerV1,
            workspace_transfer_protocol: WorkspaceTransferProtocol::HardlinkCowV1,
            rclone_manifest: None,
            source_cleanup_manifest: Some(capture_source_cleanup_manifest(&source).unwrap()),
            local_root_identity: None,
            workspace_root_identity: Some(current_local_root_identity(&workspace_root).unwrap()),
        };
        job.library_id = "cloud-main".to_string();
        job.library_kind = "rclone_mount".to_string();
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        state.create_archive_job(&job).unwrap();

        optimize_detached_job(&config, &state, &job).unwrap();
        let optimized = state.archive_job(&job.hash).unwrap().unwrap();
        assert_eq!(optimized.state, ArchiveJobState::Optimized.as_str());
        assert_eq!(
            archive_publish_protocol(&optimized).unwrap(),
            ArchivePublishProtocol::IncompleteRenameV2
        );
        assert!(source.join("video.mkv").is_file());
        let workspace_video = Path::new(&optimized.staging).join("video.mkv");
        assert!(workspace_video.is_file());
        assert_eq!(
            metadata_device_inode(&std::fs::symlink_metadata(source.join("video.mkv")).unwrap()),
            metadata_device_inode(&std::fs::symlink_metadata(workspace_video).unwrap())
        );
        assert_eq!(std::fs::read_dir(&mount_path).unwrap().count(), 0);

        let mut legacy_snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&optimized.target_snapshot_json).unwrap();
        legacy_snapshot.publish_protocol = ArchivePublishProtocol::CopyMarkerV1;
        assert!(state
            .update_archive_target_snapshot_if_state(
                &optimized.hash,
                ArchiveJobState::Optimized,
                &serde_json::to_string(&legacy_snapshot).unwrap(),
            )
            .unwrap());
        let legacy = state.archive_job(&optimized.hash).unwrap().unwrap();
        let error = reconcile_job_phase(
            &config,
            &state,
            &legacy,
            FilesystemPhaseMode::AdvanceOrVerify,
        )
        .unwrap_err();
        assert!(error.to_string().contains("copy_marker_v1"));
        assert_eq!(
            state.archive_job(&legacy.hash).unwrap().unwrap().state,
            ArchiveJobState::NeedsAttention.as_str()
        );
        assert_eq!(std::fs::read_dir(&mount_path).unwrap().count(), 0);
    }

    #[test]
    fn missing_snapshot_protocol_deserializes_as_legacy_copy_marker() {
        let root = tempfile::tempdir().unwrap();
        let (_, _, job, _, _, _) = local_test_job(&root, "planned");
        let mut value: serde_json::Value = serde_json::from_str(&job.target_snapshot_json).unwrap();
        value.as_object_mut().unwrap().remove("publish_protocol");
        value
            .as_object_mut()
            .unwrap()
            .remove("workspace_transfer_protocol");
        let snapshot: ArchiveTargetSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(
            snapshot.publish_protocol,
            ArchivePublishProtocol::CopyMarkerV1
        );
        assert_eq!(
            snapshot.workspace_transfer_protocol,
            WorkspaceTransferProtocol::CopyV1
        );
    }

    #[test]
    fn reconciliation_rebuilds_job_owned_partial_staging() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        std::fs::write(staging.join("video.mkv"), b"partial").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let paths = validated_local_job_paths(&config, &job).unwrap();
        let marker =
            expected_local_marker(&job, &paths, local_layout_summary(&source, false).unwrap())
                .unwrap();
        write_marker_create_new(&paths.claim, &marker).unwrap();
        write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), &marker).unwrap();
        state.create_archive_job(&job).unwrap();

        reconcile_job(&config, &state, &job).unwrap();

        assert!(!source.exists());
        assert!(!staging.exists());
        assert_eq!(
            std::fs::read(destination.join("video.mkv")).unwrap(),
            b"complete"
        );
    }

    #[test]
    fn reconciliation_refuses_unverified_staging_when_source_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"complete").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let paths = validated_local_job_paths(&config, &job).unwrap();
        let marker =
            expected_local_marker(&job, &paths, local_layout_summary(&source, false).unwrap())
                .unwrap();
        std::fs::create_dir(&staging).unwrap();
        write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), &marker).unwrap();
        std::fs::write(staging.join("video.mkv"), b"partial").unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("source is missing"));
        assert!(staging.exists());
        assert!(!destination.exists());
    }

    #[test]
    fn same_filesystem_recovery_rejects_same_layout_staging_with_wrong_identity() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, staging) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"old-bytes").unwrap();
        attach_cleanup_manifest(&mut job, &source);
        let paths = validated_local_job_paths(&config, &job).unwrap();
        let marker =
            expected_local_marker(&job, &paths, local_layout_summary(&source, false).unwrap())
                .unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("video.mkv"), b"new-bytes").unwrap();
        write_marker_create_new(&staging.join(LOCAL_MARKER_NAME), &marker).unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("identity"), "{error:#}");
        assert!(staging.join("video.mkv").is_file());
        assert!(!destination.exists());
    }

    #[test]
    fn cleaning_recovery_removes_only_remaining_manifest_entries() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("first.mkv"), b"first").unwrap();
        std::fs::write(source.join("second.mkv"), b"second").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        std::fs::remove_file(source.join("first.mkv")).unwrap();
        state.create_archive_job(&job).unwrap();

        reconcile_job(&config, &state, &job).unwrap();

        assert!(!source.exists());
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
    }

    #[test]
    fn cleaning_recovery_preserves_new_source_directory() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        std::fs::create_dir(source.join("new-empty-directory")).unwrap();
        state.create_archive_job(&job).unwrap();

        let error = reconcile_job(&config, &state, &job).unwrap_err();

        assert!(error.to_string().contains("new directory"));
        assert!(source.join("video.mkv").exists());
        assert!(source.join("new-empty-directory").exists());
    }

    #[cfg(unix)]
    #[test]
    fn small_file_cleanup_refuses_symlink_and_preserves_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "optimized");
        let outside = root.path().join("outside.nfo");
        std::fs::write(&outside, b"keep-me").unwrap();
        symlink(&outside, source.join("small.nfo")).unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/small.nfo".to_string(),
                size: 7,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 7,
        };

        let error = cleanup_manifest_files(&config, &source, &manifest).unwrap_err();

        assert!(error.to_string().contains("special file"));
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep-me");
        assert!(fs::symlink_metadata(source.join("small.nfo"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn small_file_cleanup_preserves_a_path_whose_size_changed_after_detach() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "optimized");
        let sidecar = source.join("small.nfo");
        std::fs::write(&sidecar, b"replacement-is-larger").unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/small.nfo".to_string(),
                size: 3,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 3,
        };

        let error = cleanup_manifest_files(&config, &source, &manifest).unwrap_err();

        assert!(error.to_string().contains("changed size"));
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"replacement-is-larger");
    }

    #[test]
    fn workspace_cleanup_accepts_partial_small_file_at_its_frozen_actual_size() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, logical_source, _, _) = local_test_job(&root, "detached");
        let workspace = root.path().join("workspace-payload");
        std::fs::create_dir(&workspace).unwrap();
        let partial = workspace.join("partial.mp4");
        std::fs::write(&partial, b"partial-download").unwrap();
        let frozen_workspace = capture_source_cleanup_manifest(&workspace).unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/partial.mp4".to_string(),
                size: 13_890_047,
                priority: 0,
                progress: 0.059,
            }],
            total_bytes: 13_890_047,
        };

        let removed = cleanup_workspace_manifest_files(
            &config,
            &workspace,
            &logical_source,
            &manifest,
            &frozen_workspace,
        )
        .unwrap();

        assert_eq!(removed, 1);
        assert!(!partial.exists());
    }

    #[test]
    fn hardlinked_partial_small_file_cleanup_only_unlinks_the_workspace_entry() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, logical_source, _, _) = local_test_job(&root, "detached");
        let source_sidecar = logical_source.join("partial.mp4");
        std::fs::write(&source_sidecar, b"partial-download").unwrap();
        let workspace = root.path().join("workspace-payload");
        std::fs::create_dir(&workspace).unwrap();
        let workspace_sidecar = workspace.join("partial.mp4");
        hardlink_regular_file(&source_sidecar, &workspace_sidecar).unwrap();
        let frozen_workspace = capture_source_cleanup_manifest(&workspace).unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/partial.mp4".to_string(),
                size: 13_890_047,
                priority: 0,
                progress: 0.059,
            }],
            total_bytes: 13_890_047,
        };

        let removed = cleanup_workspace_manifest_files(
            &config,
            &workspace,
            &logical_source,
            &manifest,
            &frozen_workspace,
        )
        .unwrap();

        assert_eq!(removed, 1);
        assert!(!workspace_sidecar.exists());
        assert_eq!(std::fs::read(&source_sidecar).unwrap(), b"partial-download");
    }

    #[test]
    fn workspace_cleanup_rejects_same_size_replacement_after_verification() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, logical_source, _, _) = local_test_job(&root, "detached");
        let workspace = root.path().join("workspace-payload");
        std::fs::create_dir(&workspace).unwrap();
        let sidecar = workspace.join("small.nfo");
        std::fs::write(&sidecar, b"original").unwrap();
        let frozen_workspace = capture_source_cleanup_manifest(&workspace).unwrap();
        std::fs::remove_file(&sidecar).unwrap();
        std::fs::write(&sidecar, b"replaced").unwrap();
        let manifest = ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/small.nfo".to_string(),
                size: 8,
                priority: 0,
                progress: 0.0,
            }],
            total_bytes: 8,
        };

        let error = cleanup_workspace_manifest_files(
            &config,
            &workspace,
            &logical_source,
            &manifest,
            &frozen_workspace,
        )
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("changed after workspace verification"));
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"replaced");
    }

    #[test]
    fn local_cleaning_rejects_a_replaced_source_root_with_the_same_layout() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"same-size").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let original = source.with_file_name("source-original");
        std::fs::rename(&source, &original).unwrap();
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("video.mkv"), b"same-size").unwrap();
        let paths = validated_local_job_paths(&config, &job).unwrap();

        let error = remove_authorized_local_source(&config, &paths, &cleanup).unwrap_err();

        assert!(error.to_string().contains("root identity changed"));
        assert_eq!(
            std::fs::read(source.join("video.mkv")).unwrap(),
            b"same-size"
        );
        assert!(original.join("video.mkv").is_file());
    }

    #[test]
    fn local_cleaning_rejects_a_replaced_file_with_the_same_size() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "cleaning");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let replacement = source.join("replacement.tmp");
        std::fs::write(&replacement, b"new-bytes").unwrap();
        std::fs::rename(&replacement, &video).unwrap();
        let paths = validated_local_job_paths(&config, &job).unwrap();

        let error = remove_authorized_local_source(&config, &paths, &cleanup).unwrap_err();

        assert!(error.to_string().contains("file identity changed"));
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
    }

    #[cfg(unix)]
    #[test]
    fn local_cleaning_preserves_same_inode_same_size_in_place_mutation() {
        use std::io::{Seek, SeekFrom, Write as _};
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "cleaning");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        let mut cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let original_inode = std::fs::metadata(&video).unwrap().ino();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&video)
            .unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"new-bytes").unwrap();
        file.sync_all().unwrap();
        let current_metadata = std::fs::metadata(&video).unwrap();
        assert_eq!(current_metadata.ino(), original_inode);
        // Model a coarse-timestamp collision explicitly: even if every mutable metadata field
        // equals the frozen values, the durable content digest must still close the cleanup gate.
        let (mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, unix_mode) =
            metadata_unix_identity(&current_metadata);
        let frozen_file = cleanup.file_identities.first_mut().unwrap();
        frozen_file.mtime_sec = mtime_sec;
        frozen_file.mtime_nsec = mtime_nsec;
        frozen_file.ctime_sec = ctime_sec;
        frozen_file.ctime_nsec = ctime_nsec;
        frozen_file.unix_mode = unix_mode;
        assert!(metadata_matches_identity(&current_metadata, frozen_file));
        assert_ne!(
            frozen_file.content_sha256,
            capture_source_cleanup_manifest(&source)
                .unwrap()
                .file_identities[0]
                .content_sha256
        );
        let paths = validated_local_job_paths(&config, &job).unwrap();

        let error = remove_authorized_local_source(&config, &paths, &cleanup).unwrap_err();

        assert!(
            error.to_string().contains("file identity changed"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
    }

    #[cfg(unix)]
    #[test]
    fn workspace_verify_rejects_same_inode_same_size_source_mutation() {
        use std::io::{Seek, SeekFrom, Write as _};
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let (_config, _, mut job, source, destination, _) = local_test_job(&root, "detached");
        let video = source.join("video.mkv");
        std::fs::write(&video, b"old-bytes").unwrap();
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let workspace_root = snapshot.library.workspace_root().to_path_buf();
        snapshot.workspace_root_identity =
            Some(current_local_root_identity(&workspace_root).unwrap());
        let cleanup = capture_local_cleanup_manifest(&source, snapshot.library.root()).unwrap();
        snapshot.source_cleanup_manifest = Some(cleanup.clone());
        job.layout_version = 2;
        job.staging = workspace_root
            .join(&job.id)
            .join("payload")
            .display()
            .to_string();
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        let (_, workspace_job, payload) = validated_workspace_job_paths(&job, &snapshot).unwrap();
        std::fs::create_dir(&workspace_job).unwrap();
        std::fs::create_dir(&payload).unwrap();
        copy_to_existing_staging(&source, &payload).unwrap();
        let original_inode = std::fs::metadata(&video).unwrap().ino();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&video)
            .unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"new-bytes").unwrap();
        file.sync_all().unwrap();
        assert_eq!(std::fs::metadata(&video).unwrap().ino(), original_inode);

        let error = verify_frozen_source_after_workspace_copy(&job, &snapshot, &source, &cleanup)
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("changed during workspace transfer"));
        assert_eq!(
            std::fs::read(payload.join("video.mkv")).unwrap(),
            b"old-bytes"
        );
        assert_eq!(std::fs::read(&video).unwrap(), b"new-bytes");
        assert!(!destination.exists());
    }

    #[test]
    fn cross_filesystem_copy_allows_nested_marker_filename() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(
            source.join("nested").join(LOCAL_MARKER_NAME),
            b"media-sidecar",
        )
        .unwrap();

        copy_tree_contents(&source, &destination).unwrap();

        assert_eq!(
            std::fs::read(destination.join("nested").join(LOCAL_MARKER_NAME)).unwrap(),
            b"media-sidecar"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_archive_rejects_symlink_source_and_destination_roots() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let (config, state, mut job, source, destination, _) = local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, &destination).unwrap();
        state.create_archive_job(&job).unwrap();
        assert!(reconcile_job(&config, &state, &job).is_err());

        std::fs::remove_file(&destination).unwrap();
        std::fs::remove_dir_all(&source).unwrap();
        symlink(&outside, &source).unwrap();
        job.id = "jobtest2".to_string();
        job.hash = "b".repeat(40);
        job.destination = destination
            .parent()
            .unwrap()
            .join("movie-bbbbbbbbbbbbbbbb")
            .to_string_lossy()
            .into_owned();
        job.staging = root
            .path()
            .join("library/.qb-manager.part.jobtest2")
            .display()
            .to_string();
        state.create_archive_job(&job).unwrap();
        assert!(reconcile_job(&config, &state, &job).is_err());
    }

    #[test]
    fn reconciliation_isolates_manifest_failures_per_job_and_keeps_phase() {
        let root = tempfile::tempdir().unwrap();
        let (config, state, mut first, _, _, _) = local_test_job(&root, "detached");
        first.manifest_json = "not-json".to_string();
        let mut second = first.clone();
        second.id = "jobsecond".to_string();
        second.hash = "b".repeat(40);
        second.destination = Path::new(&first.destination)
            .parent()
            .unwrap()
            .join("movie-bbbbbbbbbbbbbbbb")
            .to_string_lossy()
            .into_owned();
        state.create_archive_job(&first).unwrap();
        state.create_archive_job(&second).unwrap();

        assert_eq!(reconcile_pending(&config, &state).unwrap(), 0);

        for hash in [&first.hash, &second.hash] {
            let job = state.archive_job(hash).unwrap().unwrap();
            assert_eq!(job.state, ArchiveJobState::Detached.as_str());
            assert_eq!(job.attempts, 1);
            assert!(job.next_attempt > 0);
            assert!(job
                .last_error
                .as_deref()
                .unwrap_or_default()
                .contains("parse archive manifest"));
        }
    }

    #[test]
    fn rclone_cleaning_resumes_only_manifest_authorized_entries() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "cleaning");
        let nested = source.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(source.join("one.mkv"), b"one").unwrap();
        std::fs::write(nested.join("two.mkv"), b"two").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        std::fs::remove_file(source.join("one.mkv")).unwrap();

        remove_authorized_rclone_source(&config, &source, &cleanup).unwrap();

        assert!(!source.exists());
    }

    #[test]
    fn rclone_cleaning_rejects_a_new_empty_directory_before_deleting_files() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, _, source, _, _) = local_test_job(&root, "cleaning");
        let payload = source.join("video.mkv");
        std::fs::write(&payload, b"payload").unwrap();
        let cleanup = capture_source_cleanup_manifest(&source).unwrap();
        let unexpected = source.join("added-after-cleaning-claim");
        std::fs::create_dir(&unexpected).unwrap();

        let error = remove_authorized_rclone_source(&config, &source, &cleanup).unwrap_err();

        assert!(error.to_string().contains("new directory"));
        assert!(payload.exists());
        assert!(unexpected.is_dir());
    }

    #[tokio::test]
    async fn detaching_recovery_uses_live_qb_presence_without_guessing_from_planned() {
        use std::io::{Read as _, Write as _};

        for present in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let hash = "a".repeat(40);
            let response_hash = hash.clone();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                let body = if present {
                    format!(
                        "[{{\"hash\":\"{response_hash}\",\"name\":\"example\",\"progress\":1.0,\"ratio\":1.0,\"state\":\"stoppedUP\"}}]"
                    )
                } else {
                    "[]".to_string()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            });

            let root = tempfile::tempdir().unwrap();
            let (mut config, state, mut job, _, _, _) = local_test_job(&root, "detaching");
            config.qbittorrent.endpoint = endpoint;
            state.create_archive_job(&job).unwrap();
            let mut client = QbClient::new(&config).unwrap();

            let next = recover_detaching_job(&state, &mut client, &job)
                .await
                .unwrap();
            server.join().unwrap();

            let expected = if present {
                ArchiveJobState::Planned
            } else {
                ArchiveJobState::Detached
            };
            assert_eq!(next, expected);
            job = state.archive_job(&hash).unwrap().unwrap();
            assert_eq!(job.state, expected.as_str());
        }
    }

    #[tokio::test]
    async fn planned_job_with_missing_qb_torrent_never_becomes_detached() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]"
            )
            .unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let (mut config, state, job, _, _, _) = local_test_job(&root, "planned");
        config.qbittorrent.endpoint = endpoint;
        state.create_archive_job(&job).unwrap();
        let snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let torrent: Torrent = serde_json::from_value(serde_json::json!({
            "hash": job.hash.clone(),
            "name": "example",
            "progress": 1.0,
            "ratio": 1.0,
            "state": "stoppedUP"
        }))
        .unwrap();
        let mut client = QbClient::new(&config).unwrap();

        let error = resume_archive_job(
            &config,
            &state,
            &mut client,
            &torrent,
            &snapshot.library,
            0,
            "",
            "legacy",
            job.clone(),
        )
        .await
        .unwrap_err();
        server.join().unwrap();

        assert!(error.to_string().contains("refusing to infer detach"));
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Planned.as_str()
        );
    }

    #[test]
    fn detach_revalidation_rejects_a_torrent_that_resumed_seeding_or_lost_its_tag() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "planned");
        let live = |state: &str, tags: &str| -> Torrent {
            serde_json::from_value(serde_json::json!({
                "hash": job.hash.clone(),
                "name": "example",
                "progress": 1.0,
                "ratio": 1.0,
                "state": state,
                "content_path": source,
                "tags": tags
            }))
            .unwrap()
        };

        validate_live_torrent_before_detach(&config, &live("stoppedUP", "qb-manager"), &job)
            .unwrap();

        let error =
            validate_live_torrent_before_detach(&config, &live("uploading", "qb-manager"), &job)
                .unwrap_err();
        assert!(
            error.to_string().contains("no longer archive-ready"),
            "unexpected archive error: {error:#}"
        );

        let error =
            validate_live_torrent_before_detach(&config, &live("stoppedUP", ""), &job).unwrap_err();
        assert!(error.to_string().contains("managed tag"));
    }

    #[test]
    fn detach_revalidation_rejects_wrong_hash_progress_and_content_path() {
        let root = tempfile::tempdir().unwrap();
        let (config, _, job, source, _, _) = local_test_job(&root, "planned");
        let make_live = |hash: String, progress: f64, content_path: &Path| -> Torrent {
            serde_json::from_value(serde_json::json!({
                "hash": hash,
                "name": "example",
                "progress": progress,
                "ratio": 1.0,
                "state": "stoppedUP",
                "content_path": content_path,
                "tags": "qb-manager"
            }))
            .unwrap()
        };

        let error = validate_live_torrent_before_detach(
            &config,
            &make_live("b".repeat(40), 1.0, &source),
            &job,
        )
        .unwrap_err();
        assert!(error.to_string().contains("returned hash"));

        let error = validate_live_torrent_before_detach(
            &config,
            &make_live(job.hash.clone(), 0.99, &source),
            &job,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("no longer archive-ready"),
            "{error:#}"
        );

        let other = config.paths.download_dir.join("other");
        std::fs::create_dir(&other).unwrap();
        let error = validate_live_torrent_before_detach(
            &config,
            &make_live(job.hash.clone(), 1.0, &other),
            &job,
        )
        .unwrap_err();
        assert!(error.to_string().contains("content path changed"));
    }

    #[tokio::test]
    async fn planned_archive_refreshes_again_after_preflight_and_never_detaches_resumed_seeding() {
        use std::io::{Read as _, Write as _};
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        job.manifest_json = serde_json::to_string(&ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/video.mkv".to_string(),
                size: 7,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 7,
        })
        .unwrap();
        state.create_archive_job(&job).unwrap();
        let target: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        config.qbittorrent.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let hash = job.hash.clone();
        let content_path = source.display().to_string();
        let server = std::thread::spawn(move || {
            for state in ["stoppedUP", "uploading"] {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock qB accept failed: {error}"),
                    }
                };
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request[..count]).into_owned());
                let body = serde_json::json!([{
                    "hash": hash.clone(),
                    "name": "example",
                    "progress": 1.0,
                    "amount_left": 0,
                    "ratio": 1.0,
                    "state": state,
                    "content_path": content_path.clone(),
                    "tags": "qb-manager"
                }])
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let mut client = QbClient::new(&config).unwrap();

        let error = resume_archive_job(
            &config,
            &state,
            &mut client,
            &serde_json::from_value(serde_json::json!({
                "hash": job.hash.clone(),
                "name": "example",
                "progress": 1.0,
                "amount_left": 0,
                "ratio": 1.0,
                "state": "stoppedUP",
                "content_path": source,
                "tags": "qb-manager"
            }))
            .unwrap(),
            &target.library,
            0,
            "",
            "legacy",
            job.clone(),
        )
        .await
        .unwrap_err();
        server.join().unwrap();

        assert!(
            error.to_string().contains("no longer archive-ready"),
            "{error:#}"
        );
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Planned.as_str()
        );
        assert!(source.join("video.mkv").is_file());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
    }

    #[test]
    fn final_catalog_claim_rejects_changed_qbm_route_and_accepts_exact_override() {
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("downloads");
        let catalog_path = root.path().join("libraries.yaml");
        let state_path = root.path().join("state.db");
        std::fs::create_dir(&downloads).unwrap();
        let libraries = ["local-a", "local-b"]
            .into_iter()
            .map(|id| {
                let media = root.path().join("media").join(id);
                let workspace = root.path().join("workspace").join(id);
                std::fs::create_dir_all(&media).unwrap();
                std::fs::create_dir_all(&workspace).unwrap();
                Library {
                    id: id.to_string(),
                    name: id.to_string(),
                    enabled: true,
                    archive_enabled: true,
                    index_interval_secs: 1800,
                    backend: LibraryBackend::Local {
                        root: media,
                        workspace_root: workspace,
                    },
                }
            })
            .collect::<Vec<_>>();
        let catalog = crate::library::LibraryCatalog {
            catalog_version: crate::library::CATALOG_VERSION,
            revision: 1,
            assignment_epoch: 0,
            active_library: "local-b".to_string(),
            libraries,
        };
        CatalogStore::new(&catalog_path)
            .create(&catalog, &downloads)
            .unwrap();
        let config_path = root.path().join("config.yaml");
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
        let config = Config::load(&config_path).unwrap();
        let state = StateStore::open(&state_path).unwrap();
        let hash = "c".repeat(40);
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_yaml::to_string(&catalog).unwrap().as_bytes())
        );
        let mut job = ArchiveJobRecord {
            id: "tag-claim".to_string(),
            hash: hash.clone(),
            state: ArchiveJobState::Planned.as_str().to_string(),
            source: downloads.join("source").display().to_string(),
            destination: root.path().join("media/local-a/title").display().to_string(),
            staging: root.path().join("workspace/local-a/tag-claim/payload").display().to_string(),
            manifest_json: "{}".to_string(),
            codec_ok: false,
            last_error: None,
            library_id: "local-a".to_string(),
            library_kind: "local".to_string(),
            catalog_revision: 1,
            catalog_digest: digest.clone(),
            route_source: "tag".to_string(),
            target_snapshot_json: "{}".to_string(),
            attempts: 0,
            next_attempt: 0,
            layout_version: 2,
            display_name: "tag claim".to_string(),
            created_at: 0,
            updated_at: 0,
        };
        state.create_archive_job(&job).unwrap();
        state
            .set_torrent_library_assignment(&hash, "local-b", 0, Some("tag claim"))
            .unwrap();
        let local_a = catalog.find("local-a").unwrap();

        assert!(!claim_detach_if_route_current(
            &config,
            &state,
            &hash,
            local_a,
            &digest,
            "tag",
            "managed,qbm-local-b",
        )
        .unwrap());
        assert_eq!(
            state.archive_job(&hash).unwrap().unwrap().state,
            ArchiveJobState::Planned.as_str()
        );

        assert!(claim_detach_if_route_current(
            &config,
            &state,
            &hash,
            local_a,
            &digest,
            "tag",
            "qbm-local-a,managed",
        )
        .unwrap());
        job.state = ArchiveJobState::Detaching.as_str().to_string();
        assert_eq!(state.archive_job(&hash).unwrap().unwrap().state, job.state);
    }

    #[tokio::test]
    async fn delete_accepted_but_hash_still_present_keeps_detaching_and_preserves_source() {
        use std::io::{Read as _, Write as _};
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "planned");
        config.safety.mode = crate::config::SafetyMode::Active;
        config.archive.enabled = true;
        config.rules.min_file_size_mb = 0;
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        job.manifest_json = serde_json::to_string(&ArchiveManifest {
            files: vec![TorrentFile {
                index: Some(0),
                name: "source/video.mkv".to_string(),
                size: 7,
                priority: 1,
                progress: 1.0,
            }],
            total_bytes: 7,
        })
        .unwrap();
        state.create_archive_job(&job).unwrap();
        let target: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        config.qbittorrent.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let hash = job.hash.clone();
        let content_path = source.display().to_string();
        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock qB accept failed: {error}"),
                    }
                };
                let mut request = [0_u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]).into_owned();
                let is_delete = request.starts_with("POST /api/v2/torrents/delete ");
                captured.lock().unwrap().push(request);
                let body = if is_delete {
                    String::new()
                } else {
                    serde_json::json!([{
                        "hash": hash.clone(),
                        "name": "example",
                        "progress": 1.0,
                        "amount_left": 0,
                        "ratio": 1.0,
                        "state": "stoppedUP",
                        "content_path": content_path.clone(),
                        "tags": "qb-manager"
                    }])
                    .to_string()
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
        let live: Torrent = serde_json::from_value(serde_json::json!({
            "hash": job.hash.clone(),
            "name": "example",
            "progress": 1.0,
            "amount_left": 0,
            "ratio": 1.0,
            "state": "stoppedUP",
            "content_path": source,
            "tags": "qb-manager"
        }))
        .unwrap();
        let mut client = QbClient::new(&config).unwrap();

        let error = resume_archive_job(
            &config,
            &state,
            &mut client,
            &live,
            &target.library,
            0,
            "",
            "legacy",
            job.clone(),
        )
        .await
        .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("still reports the exact hash"));
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Detaching.as_str()
        );
        assert!(source.join("video.mkv").is_file());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.starts_with("POST /api/v2/torrents/delete "))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn local_readd_after_commit_preserves_source_and_stops_at_committed() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, destination, _) =
            local_test_job(&root, "optimized");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) = spawn_qb_presence_sequence(
            job.hash.clone(),
            source.display().to_string(),
            vec![false, true],
        );
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let error = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("present in qBittorrent after archive commit"));
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Committed.as_str()
        );
        assert!(source.join("video.mkv").is_file());
        assert!(destination.join("video.mkv").is_file());
    }

    #[tokio::test]
    async fn async_live_gated_local_cleaning_completes_only_after_both_absent_checks() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, destination, _) =
            local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) = spawn_qb_presence_sequence(
            job.hash.clone(),
            source.display().to_string(),
            vec![false; 2],
        );
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let completed = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(completed, destination);
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Completed.as_str()
        );
        assert!(!source.exists());
        assert!(destination.join("video.mkv").is_file());
    }

    #[tokio::test]
    async fn rclone_committed_recovery_checks_live_hash_before_backend_or_cleanup() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, _, _) = local_test_job(&root, "committed");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        job.library_kind = "rclone_mount".to_string();
        // Deliberately not a usable backend snapshot: the live gate must run before parsing or
        // invoking any rclone backend after a durable remote commit.
        job.target_snapshot_json = "{}".to_string();
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) =
            spawn_qb_presence_sequence(job.hash.clone(), source.display().to_string(), vec![true]);
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let error = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("present in qBittorrent after archive commit"));
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Committed.as_str()
        );
        assert!(source.join("video.mkv").is_file());
    }

    #[tokio::test]
    async fn cleaning_recovery_with_live_hash_rolls_back_before_source_removal() {
        use std::sync::atomic::Ordering;

        let root = tempfile::tempdir().unwrap();
        let (mut config, state, mut job, source, destination, _) =
            local_test_job(&root, "cleaning");
        std::fs::write(source.join("video.mkv"), b"payload").unwrap();
        install_owned_destination(&config, &mut job, &source, &destination);
        state.create_archive_job(&job).unwrap();
        let (endpoint, request_count, server) =
            spawn_qb_presence_sequence(job.hash.clone(), source.display().to_string(), vec![true]);
        config.qbittorrent.endpoint = endpoint;
        let mut client = QbClient::new(&config).unwrap();

        let error = reconcile_job_async(&config, &state, &mut client, job.clone())
            .await
            .unwrap_err();
        server.join().unwrap();

        assert!(format!("{error:#}").contains("job returned to committed"));
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.archive_job(&job.hash).unwrap().unwrap().state,
            ArchiveJobState::Committed.as_str()
        );
        assert!(source.join("video.mkv").is_file());
    }

    fn local_test_job(
        root: &tempfile::TempDir,
        state_name: &str,
    ) -> (
        Config,
        StateStore,
        ArchiveJobRecord,
        PathBuf,
        PathBuf,
        PathBuf,
    ) {
        let download = root.path().join("downloads");
        let library_root = root.path().join("library");
        let workspace_root = root.path().join("workspace");
        std::fs::create_dir_all(&download).unwrap();
        std::fs::create_dir_all(&library_root).unwrap();
        std::fs::create_dir_all(&workspace_root).unwrap();
        let source = download.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let destination = library_root.join("movie-aaaaaaaaaaaaaaaa");
        let staging = library_root.join(".qb-manager.part.jobtest");
        let config_path = root.path().join("config.yaml");
        std::fs::write(
            &config_path,
            format!(
                "qbittorrent:\n  endpoint: http://127.0.0.1:8080\n  auth:\n    allow_unauthenticated_localhost: true\npaths:\n  download_dir: {}\n  dest_dir: {}\nrules: {{}}\n",
                download.display(),
                library_root.display()
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let library = Library {
            id: "legacy-local".to_string(),
            name: "Local".to_string(),
            enabled: true,
            archive_enabled: true,
            index_interval_secs: 1800,
            backend: LibraryBackend::Local {
                root: library_root.clone(),
                workspace_root,
            },
        };
        let snapshot = ArchiveTargetSnapshot {
            library,
            publish_protocol: ArchivePublishProtocol::CopyMarkerV1,
            workspace_transfer_protocol: WorkspaceTransferProtocol::CopyV1,
            rclone_manifest: None,
            source_cleanup_manifest: None,
            local_root_identity: Some(current_local_root_identity(&library_root).unwrap()),
            workspace_root_identity: None,
        };
        let job = ArchiveJobRecord {
            id: "jobtest".to_string(),
            hash: "a".repeat(40),
            state: state_name.to_string(),
            source: source.display().to_string(),
            destination: destination.display().to_string(),
            staging: staging.display().to_string(),
            manifest_json: serde_json::to_string(&ArchiveManifest {
                files: Vec::new(),
                total_bytes: 8,
            })
            .unwrap(),
            codec_ok: false,
            last_error: None,
            library_id: "legacy-local".to_string(),
            library_kind: "local".to_string(),
            catalog_revision: 0,
            catalog_digest: String::new(),
            route_source: "legacy".to_string(),
            target_snapshot_json: serde_json::to_string(&snapshot).unwrap(),
            attempts: 0,
            next_attempt: 0,
            layout_version: 1,
            display_name: "test archive".to_string(),
            created_at: 0,
            updated_at: 0,
        };
        let state = StateStore::open(&root.path().join("state.db")).unwrap();
        (config, state, job, source, destination, staging)
    }

    fn install_owned_destination(
        config: &Config,
        job: &mut ArchiveJobRecord,
        source: &Path,
        destination: &Path,
    ) {
        attach_cleanup_manifest(job, source);
        // This helper models a completed cross-filesystem copy while keeping both paths inside
        // one tempfile for the test. Mark the persisted mode accordingly so destination inodes
        // are not expected to equal source inodes.
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        snapshot
            .source_cleanup_manifest
            .as_mut()
            .unwrap()
            .local_same_filesystem = Some(false);
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
        let paths = validated_local_job_paths(config, job).unwrap();
        let marker =
            expected_local_marker(job, &paths, local_layout_summary(source, false).unwrap())
                .unwrap();
        std::fs::create_dir(destination).unwrap();
        copy_tree_contents(source, destination).unwrap();
        write_marker_create_new(&destination.join(LOCAL_MARKER_NAME), &marker).unwrap();
        verify_final_destination(job, &paths).unwrap();
    }

    fn attach_cleanup_manifest(job: &mut ArchiveJobRecord, source: &Path) {
        let mut snapshot: ArchiveTargetSnapshot =
            serde_json::from_str(&job.target_snapshot_json).unwrap();
        let LibraryBackend::Local { root, .. } = &snapshot.library.backend else {
            panic!("test helper expected a local library");
        };
        snapshot.source_cleanup_manifest =
            Some(capture_local_cleanup_manifest(source, root).unwrap());
        job.target_snapshot_json = serde_json::to_string(&snapshot).unwrap();
    }
}
