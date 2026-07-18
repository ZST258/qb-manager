#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::Mutex;

    use super::*;

    fn target() -> RcloneTargetSnapshot {
        RcloneTargetSnapshot {
            library_id: "cloud-google".to_string(),
            catalog_revision: 7,
            mount_path: PathBuf::from("/mnt/cloud"),
            remote_root: "Google:media".to_string(),
            remote_workspace_root: "Google:qb-manager-archive/cloud-google".to_string(),
            rclone_binary: PathBuf::from("/usr/bin/rclone"),
            rclone_config: PathBuf::from("/run/secrets/rclone.conf"),
        }
    }

    fn request(source: PathBuf) -> RcloneArchiveRequest {
        RcloneArchiveRequest {
            publish_protocol: RclonePublishProtocol::IncompleteRenameV2,
            job_id: "job-123".to_string(),
            source_path: source,
            final_relative_path: PathBuf::from("Movies/Example"),
            manifest: RcloneManifestSnapshot {
                digest_sha256: "a".repeat(64),
                file_count: 2,
                total_bytes: 1234,
            },
            source_cleanup_sha256: "b".repeat(64),
        }
    }

    fn success(stdout: impl Into<Vec<u8>>) -> RcloneCommandOutput {
        RcloneCommandOutput {
            success: true,
            exit_code: Some(0),
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    fn missing() -> RcloneCommandOutput {
        RcloneCommandOutput {
            success: false,
            exit_code: Some(3),
            stdout: Vec::new(),
            stderr: b"not found".to_vec(),
        }
    }

    fn json_log_output(successful: bool, message: Option<&str>) -> RcloneCommandOutput {
        let mut stderr = message
            .map(|message| serde_json::to_vec(&serde_json::json!({"msg": message})).unwrap())
            .unwrap_or_default();
        if !stderr.is_empty() {
            stderr.push(b'\n');
        }
        RcloneCommandOutput {
            success: successful,
            exit_code: Some(if successful { 0 } else { 1 }),
            stdout: Vec::new(),
            stderr,
        }
    }

    fn marker_bytes(
        kind: MarkerKind,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Vec<u8> {
        serde_json::to_vec(&CompletionMarker::new(kind, request, paths)).unwrap()
    }

    fn size_bytes(count: u64, bytes: u64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"count": count, "bytes": bytes})).unwrap()
    }

    fn string_args(command: &RcloneCommand) -> Vec<String> {
        command
            .args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    }

    #[derive(Default)]
    struct RecordingRunner {
        commands: Mutex<Vec<RcloneCommand>>,
    }

    impl RcloneCommandRunner for RecordingRunner {
        fn run(&self, command: &RcloneCommand) -> Result<RcloneCommandOutput> {
            self.commands.lock().unwrap().push(command.clone());
            Ok(success(Vec::new()))
        }
    }

    struct QueueRunner {
        outputs: Mutex<VecDeque<RcloneCommandOutput>>,
        commands: Mutex<Vec<RcloneCommand>>,
    }

    impl QueueRunner {
        fn new(outputs: Vec<RcloneCommandOutput>) -> Self {
            Self {
                outputs: Mutex::new(outputs.into()),
                commands: Mutex::new(Vec::new()),
            }
        }
    }

    impl RcloneCommandRunner for QueueRunner {
        fn run(&self, command: &RcloneCommand) -> Result<RcloneCommandOutput> {
            self.commands.lock().unwrap().push(command.clone());
            self.outputs
                .lock()
                .unwrap()
                .pop_front()
                .context("unexpected rclone command in test")
        }
    }

    #[derive(Default)]
    struct MemoryRemote {
        directories: HashSet<String>,
        files: HashMap<String, Vec<u8>>,
        dir_move: bool,
        fail_activation_delete: bool,
        fail_publish_proof: bool,
        moveto_log_message: Option<String>,
        duplicate_listing_name: Option<String>,
    }

    struct MemoryRunner {
        remote: Mutex<MemoryRemote>,
        commands: Mutex<Vec<RcloneCommand>>,
    }

    impl MemoryRunner {
        fn new() -> Self {
            let mut remote = MemoryRemote {
                dir_move: true,
                moveto_log_message: Some(NATIVE_DIR_MOVE_SUCCESS.to_string()),
                ..MemoryRemote::default()
            };
            remote.directories.insert("Google:media".to_string());
            Self {
                remote: Mutex::new(remote),
                commands: Mutex::new(Vec::new()),
            }
        }

        fn add_directory(&self, path: &str) {
            let mut remote = self.remote.lock().unwrap();
            add_remote_parents(&mut remote.directories, path);
            remote.directories.insert(path.to_string());
        }

        fn add_file(&self, path: &str, contents: impl Into<Vec<u8>>) {
            let mut remote = self.remote.lock().unwrap();
            if let Some(parent) = remote_parent(path) {
                add_remote_parents(&mut remote.directories, &parent);
                remote.directories.insert(parent);
            }
            remote.files.insert(path.to_string(), contents.into());
        }

        fn set_dir_move(&self, supported: bool) {
            self.remote.lock().unwrap().dir_move = supported;
        }

        fn set_fail_activation_delete(&self, fail: bool) {
            self.remote.lock().unwrap().fail_activation_delete = fail;
        }

        fn set_fail_publish_proof(&self, fail: bool) {
            self.remote.lock().unwrap().fail_publish_proof = fail;
        }

        fn set_moveto_log_message(&self, message: Option<&str>) {
            self.remote.lock().unwrap().moveto_log_message = message.map(str::to_string);
        }

        fn set_duplicate_listing_name(&self, name: &str) {
            self.remote.lock().unwrap().duplicate_listing_name = Some(name.to_string());
        }

        fn has_file(&self, path: &str) -> bool {
            self.remote.lock().unwrap().files.contains_key(path)
        }

        fn has_directory(&self, path: &str) -> bool {
            self.remote.lock().unwrap().directories.contains(path)
        }
    }

    fn add_remote_parents(directories: &mut HashSet<String>, path: &str) {
        let Some((remote, suffix)) = path.split_once(':') else {
            return;
        };
        directories.insert(format!("{remote}:"));
        let mut current = format!("{remote}:");
        for component in suffix.trim_start_matches('/').split('/') {
            if component.is_empty() {
                continue;
            }
            current = remote_child(&current, component);
            directories.insert(current.clone());
        }
    }

    fn copy_local_directory(
        source: &Path,
        destination: &str,
        remote: &mut MemoryRemote,
    ) -> Result<()> {
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow!("test source name is not UTF-8"))?;
            let remote_path = remote_child(destination, &name);
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                remote.directories.insert(remote_path.clone());
                copy_local_directory(&entry.path(), &remote_path, remote)?;
            } else {
                remote.files.insert(remote_path, fs::read(entry.path())?);
            }
        }
        Ok(())
    }

    impl RcloneCommandRunner for MemoryRunner {
        fn run(&self, command: &RcloneCommand) -> Result<RcloneCommandOutput> {
            self.commands.lock().unwrap().push(command.clone());
            let args = string_args(command);
            let verb = args
                .first()
                .map(String::as_str)
                .context("missing rclone verb")?;
            let mut remote = self.remote.lock().unwrap();
            match verb {
                "mkdir" => {
                    let path = &args[1];
                    add_remote_parents(&mut remote.directories, path);
                    remote.directories.insert(path.clone());
                    Ok(success(Vec::new()))
                }
                "lsjson" if args.iter().any(|arg| arg == "--stat") => {
                    let path = &args[1];
                    if remote.directories.contains(path) {
                        return Ok(success(serde_json::to_vec(&serde_json::json!({
                            "Name": path.rsplit('/').next().unwrap_or(path),
                            "IsDir": true,
                            "Size": -1
                        }))?));
                    }
                    if let Some(contents) = remote.files.get(path) {
                        return Ok(success(serde_json::to_vec(&serde_json::json!({
                            "Name": path.rsplit('/').next().unwrap_or(path),
                            "IsDir": false,
                            "Size": contents.len()
                        }))?));
                    }
                    Ok(missing())
                }
                "lsjson" => {
                    let parent = args[1].trim_end_matches('/');
                    let prefix = format!("{parent}/");
                    let mut entries = Vec::new();
                    for path in &remote.directories {
                        if let Some(child) = path.strip_prefix(&prefix) {
                            if !child.is_empty() && !child.contains('/') {
                                entries.push(serde_json::json!({"Name": child, "IsDir": true}));
                            }
                        }
                    }
                    for path in remote.files.keys() {
                        if let Some(child) = path.strip_prefix(&prefix) {
                            if !child.is_empty() && !child.contains('/') {
                                entries.push(serde_json::json!({"Name": child, "IsDir": false}));
                            }
                        }
                    }
                    if let Some(name) = &remote.duplicate_listing_name {
                        entries.push(serde_json::json!({"Name": name, "IsDir": true}));
                    }
                    Ok(success(serde_json::to_vec(&entries)?))
                }
                "copyto" => {
                    let source = Path::new(&args[1]);
                    let destination = &args[2];
                    if remote.fail_publish_proof && destination.ends_with(PUBLISH_MARKER) {
                        return Ok(RcloneCommandOutput {
                            success: false,
                            exit_code: Some(1),
                            stdout: Vec::new(),
                            stderr: b"synthetic publish proof failure".to_vec(),
                        });
                    }
                    if args.iter().any(|arg| arg == "--immutable")
                        && remote.files.contains_key(destination)
                    {
                        return Ok(RcloneCommandOutput {
                            success: false,
                            exit_code: Some(1),
                            stdout: Vec::new(),
                            stderr: b"immutable destination exists".to_vec(),
                        });
                    }
                    if let Some(parent) = remote_parent(destination) {
                        add_remote_parents(&mut remote.directories, &parent);
                    }
                    remote.files.insert(destination.clone(), fs::read(source)?);
                    Ok(success(Vec::new()))
                }
                "copy" => {
                    let source = Path::new(&args[1]);
                    let destination = &args[2];
                    add_remote_parents(&mut remote.directories, destination);
                    remote.directories.insert(destination.clone());
                    copy_local_directory(source, destination, &mut remote)?;
                    Ok(success(Vec::new()))
                }
                "check" => Ok(success(Vec::new())),
                "size" => {
                    let root = args[1].trim_end_matches('/');
                    let prefix = format!("{root}/");
                    let excluded = args
                        .windows(2)
                        .filter(|pair| pair[0] == "--exclude")
                        .map(|pair| pair[1].trim_start_matches('/').to_string())
                        .collect::<HashSet<_>>();
                    let mut count = 0_u64;
                    let mut bytes = 0_u64;
                    for (path, contents) in &remote.files {
                        if !path.starts_with(&prefix) {
                            continue;
                        }
                        let basename = path.rsplit('/').next().unwrap_or(path);
                        if excluded.contains(basename) {
                            continue;
                        }
                        count += 1;
                        bytes += contents.len() as u64;
                    }
                    Ok(success(size_bytes(count, bytes)))
                }
                "cat" => remote
                    .files
                    .get(&args[1])
                    .cloned()
                    .map(success)
                    .map(Ok)
                    .unwrap_or_else(|| Ok(missing())),
                "backend" => Ok(success(serde_json::to_vec(&serde_json::json!({
                    "Features": {"DirMove": remote.dir_move}
                }))?)),
                "moveto" => {
                    let source = args[1].trim_end_matches('/').to_string();
                    let destination = args[2].trim_end_matches('/').to_string();
                    if !remote.dir_move || remote.directories.contains(&destination) {
                        return Ok(RcloneCommandOutput {
                            success: false,
                            exit_code: Some(1),
                            stdout: Vec::new(),
                            stderr: b"directory move unavailable or destination exists".to_vec(),
                        });
                    }
                    let source_prefix = format!("{source}/");
                    let moved_directories = remote
                        .directories
                        .iter()
                        .filter(|path| **path == source || path.starts_with(&source_prefix))
                        .cloned()
                        .collect::<Vec<_>>();
                    let moved_files = remote
                        .files
                        .keys()
                        .filter(|path| path.starts_with(&source_prefix))
                        .cloned()
                        .collect::<Vec<_>>();
                    for path in moved_directories {
                        remote.directories.remove(&path);
                        remote
                            .directories
                            .insert(path.replacen(&source, &destination, 1));
                    }
                    for path in moved_files {
                        let contents = remote.files.remove(&path).unwrap();
                        remote
                            .files
                            .insert(path.replacen(&source, &destination, 1), contents);
                    }
                    Ok(json_log_output(true, remote.moveto_log_message.as_deref()))
                }
                "deletefile" => {
                    if remote.fail_activation_delete {
                        return Ok(RcloneCommandOutput {
                            success: false,
                            exit_code: Some(1),
                            stdout: Vec::new(),
                            stderr: b"synthetic activation failure".to_vec(),
                        });
                    }
                    remote.files.remove(&args[1]);
                    Ok(success(Vec::new()))
                }
                other => bail!("unsupported memory rclone command: {other} {args:?}"),
            }
        }
    }

    #[test]
    fn mountinfo_requires_real_fuse_rclone_ancestor() {
        let mountinfo = concat!(
            "20 1 8:1 / / rw,relatime - ext4 /dev/vda1 rw\n",
            "30 20 0:51 / /mnt/cloud rw,nosuid,nodev - fuse.rclone Google: rw\n",
        );
        let verified =
            verify_rclone_mount_from_mountinfo(Path::new("/mnt/cloud/Movies"), mountinfo).unwrap();
        assert_eq!(verified.mount_point, Path::new("/mnt/cloud"));

        let error =
            verify_rclone_mount_from_mountinfo(Path::new("/srv/plain"), mountinfo).unwrap_err();
        assert!(error.to_string().contains("not under a live fuse.rclone"));
    }

    #[test]
    fn mountinfo_decodes_escaped_path_and_selects_longest_mount() {
        let mountinfo = concat!(
            "30 20 0:51 / /mnt/cloud\\040disk rw - fuse.rclone A: rw\n",
            "31 30 0:52 / /mnt/cloud\\040disk/nested rw - fuse.rclone B: rw\n",
        );
        let verified = verify_rclone_mount_from_mountinfo(
            Path::new("/mnt/cloud disk/nested/Movies"),
            mountinfo,
        )
        .unwrap();
        assert_eq!(verified.mount_point, Path::new("/mnt/cloud disk/nested"));
    }

    #[test]
    fn command_boundary_adds_explicit_config_and_low_io_defaults() {
        let backend = RcloneArchiveBackend::with_runner(
            target(),
            RcloneArchiveOptions::default(),
            RecordingRunner::default(),
        )
        .unwrap();
        backend
            .run(
                "test",
                vec![
                    OsString::from("copy"),
                    OsString::from("a"),
                    OsString::from("b"),
                ],
                true,
            )
            .unwrap();
        let commands = backend.runner.commands.lock().unwrap();
        assert_eq!(commands.len(), 1);
        let args: Vec<String> = commands[0]
            .args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "copy");
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--config", "/run/secrets/rclone.conf"]));
        assert!(args.windows(2).any(|pair| pair == ["--transfers", "1"]));
        assert!(args.windows(2).any(|pair| pair == ["--checkers", "2"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--multi-thread-streams", "1"]));
    }

    #[test]
    fn observed_runner_reports_success_nonzero_exit_and_runner_error() {
        struct ErrorRunner;
        impl RcloneCommandRunner for ErrorRunner {
            fn run(&self, _command: &RcloneCommand) -> Result<RcloneCommandOutput> {
                bail!("synthetic runner failure")
            }
        }

        let command = RcloneCommand {
            operation: RcloneOperation::PublishRename,
            description: "copy payload".to_string(),
            program: PathBuf::from("/usr/bin/rclone"),
            args: vec![OsString::from("copy")],
            timeout: Duration::from_secs(1),
            stdout_limit_bytes: 1024,
            stderr_limit_bytes: 1024,
        };
        let events = Mutex::new(Vec::new());
        {
            let runner = ObservedRcloneCommandRunner::new(
                QueueRunner::new(vec![success(Vec::new()), missing()]),
                |event: &RcloneEvent| events.lock().unwrap().push(event.clone()),
            );
            assert!(runner.run(&command).unwrap().success);
            assert!(!runner.run(&command).unwrap().success);
        }
        {
            let runner = ObservedRcloneCommandRunner::new(ErrorRunner, |event: &RcloneEvent| {
                events.lock().unwrap().push(event.clone());
            });
            assert!(runner.run(&command).is_err());
        }

        let events = events.into_inner().unwrap();
        assert_eq!(
            events.iter().map(|event| event.status).collect::<Vec<_>>(),
            [
                RcloneEventStatus::Running,
                RcloneEventStatus::Completed,
                RcloneEventStatus::Running,
                RcloneEventStatus::Error,
                RcloneEventStatus::Running,
                RcloneEventStatus::Error,
            ]
        );
        assert_eq!(events[3].exit_code, Some(3));
        assert_eq!(events[5].exit_code, None);
        assert!(events
            .iter()
            .all(|event| event.operation == RcloneOperation::PublishRename));
    }

    #[test]
    fn completion_marker_command_has_exactly_one_immutable_flag() {
        let backend = RcloneArchiveBackend::with_runner(
            target(),
            RcloneArchiveOptions::default(),
            RecordingRunner::default(),
        )
        .unwrap();
        backend
            .run(
                "upload completion marker",
                vec![
                    OsString::from("copyto"),
                    OsString::from("/tmp/marker"),
                    OsString::from("Google:media/staging/marker"),
                    OsString::from("--immutable"),
                ],
                true,
            )
            .unwrap();
        let commands = backend.runner.commands.lock().unwrap();
        let immutable_count = commands[0]
            .args
            .iter()
            .filter(|argument| *argument == "--immutable")
            .count();
        assert_eq!(immutable_count, 1);
    }

    #[test]
    fn planner_validation_rejects_reserved_rclone_marker_names() {
        let root = tempfile::tempdir().unwrap();
        for marker in [
            IGNORE_MARKER,
            CLAIM_MARKER,
            COMPLETION_MARKER,
            PUBLISH_MARKER,
        ] {
            let single = root.path().join(marker);
            fs::write(&single, b"media").unwrap();
            let error = validate_rclone_archive_source_names(&single).unwrap_err();
            assert!(error.to_string().contains("reserved archive marker"));
            fs::remove_file(&single).unwrap();

            let directory = root.path().join(format!("directory-{}", marker.len()));
            fs::create_dir(&directory).unwrap();
            fs::write(directory.join(marker), b"media").unwrap();
            let error = validate_rclone_archive_source_names(&directory).unwrap_err();
            assert!(error.to_string().contains("reserved archive marker"));
            fs::remove_dir_all(&directory).unwrap();
        }
    }

    #[test]
    fn single_file_check_compares_parent_roots_with_exact_raw_file_list() {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("movie [final].mkv");
        fs::write(&source_path, b"media").unwrap();
        let mut request = request(source_path);
        request.manifest.file_count = 1;
        request.manifest.total_bytes = 5;
        let source = source_description(&request).unwrap();
        let backend = RcloneArchiveBackend::with_runner(
            target(),
            RcloneArchiveOptions::default(),
            RecordingRunner::default(),
        )
        .unwrap();

        backend
            .check_payload(&source, "Google:media/staging/job")
            .unwrap();
        let commands = backend.runner.commands.lock().unwrap();
        let args: Vec<String> = commands[0]
            .args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "check");
        assert_eq!(Path::new(&args[1]), root.path());
        assert_eq!(args[2], "Google:media/staging/job");
        let files_from = args
            .iter()
            .position(|value| value == "--files-from-raw")
            .unwrap();
        assert!(args[files_from + 1].contains("qb-manager-file-list"));
        assert!(args.iter().any(|value| value == "--size-only"));
        assert!(args.iter().any(|value| value == "--one-way"));
    }

    #[test]
    fn completed_final_recovers_without_local_source_or_remote_mutation() {
        let mut request = request(PathBuf::from("/already/deleted"));
        request.publish_protocol = RclonePublishProtocol::CopyMarkerV1;
        // These names were not reserved by copy_marker_v1 and must remain ordinary manifest
        // payload during verification.
        request.manifest.file_count = 4;
        request.manifest.total_bytes = 1241;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.add_directory(&paths.final_path);
        runner.add_file(
            &paths.final_claim,
            marker_bytes(MarkerKind::Claim, &request, &paths),
        );
        runner.add_file(
            &paths.final_marker,
            marker_bytes(MarkerKind::Completion, &request, &paths),
        );
        runner.add_file(&remote_child(&paths.final_path, "one.mkv"), vec![0; 600]);
        runner.add_file(&remote_child(&paths.final_path, "two.srt"), vec![0; 634]);
        runner.add_file(&paths.final_ignore, vec![0; 3]);
        runner.add_file(&paths.final_publish, vec![0; 4]);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let result = backend.archive_after_mount_verified(&request).unwrap();

        assert_eq!(
            result.disposition,
            RcloneCommitDisposition::AlreadyCommitted
        );
        assert!(result.source_may_be_deleted);
        assert!(!backend.runner.has_directory(&paths.incomplete_path));
        let commands = backend.runner.commands.lock().unwrap();
        assert!(!commands.iter().any(|command| {
            matches!(
                command.args.first().and_then(|arg| arg.to_str()),
                Some("mkdir" | "copy" | "copyto" | "moveto" | "deletefile")
            )
        }));
    }

    #[test]
    fn new_archive_uses_incomplete_rename_and_activates_last() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), vec![0; 4]).unwrap();
        fs::write(root.path().join("two.srt"), vec![0; 6]).unwrap();
        let mut request = request(root.path().to_path_buf());
        request.manifest.file_count = 2;
        request.manifest.total_bytes = 10;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let events = Mutex::new(Vec::new());
        let backend = RcloneArchiveBackend::with_runner(
            target(),
            RcloneArchiveOptions::default(),
            MemoryRunner::new(),
        )
        .unwrap()
        .with_observer(|event: &RcloneEvent| events.lock().unwrap().push(event.clone()));

        let result = backend.archive_after_mount_verified(&request).unwrap();

        assert_eq!(result.disposition, RcloneCommitDisposition::Committed);
        assert!(result.source_may_be_deleted);
        assert!(root.path().join("one.mkv").is_file());
        assert!(root.path().join("two.srt").is_file());
        let runner = backend.runner.inner();
        assert!(runner.has_directory(&paths.final_path));
        assert!(!runner.has_directory(&paths.incomplete_path));
        assert!(runner.has_file(&paths.final_claim));
        assert!(runner.has_file(&paths.final_marker));
        assert!(runner.has_file(&paths.final_publish));
        assert!(!runner.has_file(&paths.final_ignore));

        let commands = runner.commands.lock().unwrap();
        let media_mutations = commands
            .iter()
            .filter(|command| {
                matches!(
                    command.args.first().and_then(|arg| arg.to_str()),
                    Some("copy" | "copyto" | "moveto" | "deletefile")
                )
            })
            .collect::<Vec<_>>();
        let first_destination = string_args(media_mutations[0]);
        let second_destination = string_args(media_mutations[1]);
        assert_eq!(first_destination[2], paths.incomplete_claim);
        assert_eq!(second_destination[2], paths.incomplete_ignore);

        let rename = commands
            .iter()
            .find(|command| command.args.first().and_then(|arg| arg.to_str()) == Some("moveto"))
            .expect("server-side directory rename");
        let rename_args = string_args(rename);
        assert_eq!(rename_args[1], paths.incomplete_path);
        assert_eq!(rename_args[2], paths.final_path);
        assert!(rename_args.iter().any(|arg| arg == "--immutable"));
        assert!(rename_args
            .windows(2)
            .any(|pair| pair == ["--log-level", "INFO"]));
        assert!(rename_args.iter().any(|arg| arg == "--use-json-log"));
        assert!(!rename_args
            .windows(2)
            .any(|pair| pair == ["--log-level", "ERROR"]));
        assert!(!rename_args.iter().any(|arg| arg == "--exclude"));
        assert!(!commands.iter().any(|command| {
            let args = string_args(command);
            args.first().is_some_and(|arg| arg == "copy")
                && args.get(1).is_some_and(|arg| arg.starts_with("Google:"))
        }));
        let rename_position = commands
            .iter()
            .position(|command| command.args.first().and_then(|arg| arg.to_str()) == Some("moveto"))
            .unwrap();
        let proof_position = commands
            .iter()
            .position(|command| {
                let args = string_args(command);
                args.first().is_some_and(|arg| arg == "copyto")
                    && args.get(2) == Some(&paths.final_publish)
            })
            .unwrap();
        assert!(proof_position > rename_position);
        for command in commands.iter().filter(|command| {
            matches!(
                command.args.first().and_then(|arg| arg.to_str()),
                Some("check" | "size")
            )
        }) {
            let args = string_args(command);
            assert!(args
                .windows(2)
                .any(|pair| pair == ["--exclude", "/.qb-manager-publish.json"]));
        }
        let delete_position = commands
            .iter()
            .position(|command| {
                command.args.first().and_then(|arg| arg.to_str()) == Some("deletefile")
            })
            .unwrap();
        assert!(delete_position > proof_position);
        let final_verify_position = commands
            .iter()
            .rposition(|command| command.operation == RcloneOperation::FinalVerify)
            .unwrap();
        assert!(delete_position > final_verify_position);

        let operations = events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.operation)
            .collect::<HashSet<_>>();
        for operation in [
            RcloneOperation::IncompletePrepare,
            RcloneOperation::IncompleteUpload,
            RcloneOperation::IncompleteVerify,
            RcloneOperation::PublishRename,
            RcloneOperation::FinalVerify,
            RcloneOperation::Activate,
        ] {
            assert!(operations.contains(&operation), "missing {operation:?}");
        }
    }

    #[test]
    fn sealed_incomplete_recovers_without_local_source() {
        let request = request(PathBuf::from("/already/deleted"));
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.add_directory(&paths.incomplete_path);
        runner.add_file(
            &paths.incomplete_claim,
            marker_bytes(MarkerKind::Claim, &request, &paths),
        );
        runner.add_file(
            &paths.incomplete_marker,
            marker_bytes(MarkerKind::Completion, &request, &paths),
        );
        runner.add_file(&paths.incomplete_ignore, Vec::new());
        runner.add_file(
            &remote_child(&paths.incomplete_path, "one.mkv"),
            vec![0; 600],
        );
        runner.add_file(
            &remote_child(&paths.incomplete_path, "two.srt"),
            vec![0; 634],
        );
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let result = backend.archive_after_mount_verified(&request).unwrap();

        assert_eq!(result.disposition, RcloneCommitDisposition::Committed);
        assert!(backend.runner.has_directory(&paths.final_path));
        assert!(!backend.runner.has_directory(&paths.incomplete_path));
        assert!(!backend.runner.has_file(&paths.final_ignore));
        assert!(!backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| {
                matches!(
                    command.args.first().and_then(|arg| arg.to_str()),
                    Some("copy")
                )
            }));
    }

    #[test]
    fn renamed_but_ignored_final_recovers_activation() {
        let request = request(PathBuf::from("/already/deleted"));
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.add_directory(&paths.final_path);
        runner.add_file(
            &paths.final_claim,
            marker_bytes(MarkerKind::Claim, &request, &paths),
        );
        runner.add_file(
            &paths.final_marker,
            marker_bytes(MarkerKind::Completion, &request, &paths),
        );
        runner.add_file(
            &paths.final_publish,
            marker_bytes(MarkerKind::Publish, &request, &paths),
        );
        runner.add_file(&paths.final_ignore, Vec::new());
        runner.add_file(&remote_child(&paths.final_path, "one.mkv"), vec![0; 600]);
        runner.add_file(&remote_child(&paths.final_path, "two.srt"), vec![0; 634]);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let result = backend.archive_after_mount_verified(&request).unwrap();

        assert_eq!(
            result.disposition,
            RcloneCommitDisposition::AlreadyCommitted
        );
        assert!(!backend.runner.has_file(&paths.final_ignore));
        assert!(backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| {
                command.operation == RcloneOperation::Activate
                    && command.args.first().and_then(|arg| arg.to_str()) == Some("deletefile")
            }));
    }

    #[test]
    fn final_and_incomplete_conflict_fails_before_payload_mutation() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), b"media").unwrap();
        let request = request(root.path().to_path_buf());
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.add_directory(&paths.final_path);
        runner.add_directory(&paths.incomplete_path);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend.archive_after_mount_verified(&request).unwrap_err();

        assert!(format!("{error:#}").contains("both exist"));
        assert!(error
            .downcast_ref::<RcloneArchiveNeedsAttention>()
            .is_some());
        assert!(!backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| {
                matches!(
                    command.args.first().and_then(|arg| arg.to_str()),
                    Some("copy" | "copyto" | "moveto" | "deletefile")
                )
            }));
    }

    #[test]
    fn duplicate_or_non_directory_destination_is_typed_needs_attention() {
        let request = request(PathBuf::from("/already/deleted"));
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();

        let duplicate = MemoryRunner::new();
        duplicate.add_directory(&paths.final_path);
        duplicate.set_duplicate_listing_name(&paths.final_leaf);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), duplicate)
                .unwrap();
        let error = backend.archive_after_mount_verified(&request).unwrap_err();
        assert!(error
            .downcast_ref::<RcloneArchiveNeedsAttention>()
            .is_some());
        assert!(error.to_string().contains("duplicate"));

        let non_directory = MemoryRunner::new();
        non_directory.add_file(&paths.final_path, b"not a directory".to_vec());
        let backend = RcloneArchiveBackend::with_runner(
            target(),
            RcloneArchiveOptions::default(),
            non_directory,
        )
        .unwrap();
        let error = backend.archive_after_mount_verified(&request).unwrap_err();
        assert!(error
            .downcast_ref::<RcloneArchiveNeedsAttention>()
            .is_some());
        assert!(error.to_string().contains("non-directory"));
    }

    #[test]
    fn competing_incomplete_claim_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), b"media").unwrap();
        let request = request(root.path().to_path_buf());
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let mut competitor = request.clone();
        competitor.job_id = "other-job".to_string();
        let runner = MemoryRunner::new();
        runner.add_directory(&paths.incomplete_path);
        runner.add_file(
            &paths.incomplete_claim,
            marker_bytes(MarkerKind::Claim, &competitor, &paths),
        );
        runner.add_file(&paths.incomplete_ignore, Vec::new());
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend.archive_after_mount_verified(&request).unwrap_err();

        assert!(format!("{error:#}").contains("different archive transaction"));
        assert!(!backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| {
                matches!(
                    command.args.first().and_then(|arg| arg.to_str()),
                    Some("copy" | "moveto" | "deletefile")
                )
            }));
    }

    #[test]
    fn missing_native_dir_move_keeps_sealed_incomplete_hidden() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), vec![0; 4]).unwrap();
        let mut request = request(root.path().to_path_buf());
        request.manifest.file_count = 1;
        request.manifest.total_bytes = 4;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.set_dir_move(false);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend.archive_after_mount_verified(&request).unwrap_err();

        assert!(format!("{error:#}").contains("does not advertise"));
        assert!(backend.runner.has_directory(&paths.incomplete_path));
        assert!(backend.runner.has_file(&paths.incomplete_ignore));
        assert!(!backend.runner.has_directory(&paths.final_path));
        assert!(!backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| {
                command.args.first().and_then(|arg| arg.to_str()) == Some("moveto")
            }));
    }

    #[test]
    fn directory_move_evidence_uses_only_json_msg_and_recognizes_stock_rclone_messages() {
        for message in [
            format!("{DIR_MOVE_FALLBACK_FAILED}: directory not found"),
            format!("{DIR_MOVE_FALLBACK_CANT}: directory already exists"),
            "backend-specific fallback to file moves after native rename refusal".to_string(),
        ] {
            let evidence = directory_move_evidence(&json_log_output(true, Some(&message)));
            assert!(evidence.fallback, "missed {message:?}");
            assert!(!evidence.native_success);
        }
        let evidence =
            directory_move_evidence(&json_log_output(true, Some(NATIVE_DIR_MOVE_SUCCESS)));
        assert!(evidence.native_success);
        assert!(!evidence.fallback);

        let spoof = serde_json::to_vec(&serde_json::json!({
            "msg": "unrelated",
            "object": DIR_MOVE_FALLBACK_FAILED,
            "path": NATIVE_DIR_MOVE_SUCCESS,
        }))
        .unwrap();
        let evidence = directory_move_evidence(&RcloneCommandOutput {
            success: true,
            exit_code: Some(0),
            stdout: spoof,
            stderr: DIR_MOVE_FALLBACK_CANT.as_bytes().to_vec(),
        });
        assert_eq!(evidence, DirectoryMoveEvidence::default());
    }

    #[test]
    fn successful_moveto_without_native_success_evidence_requires_attention() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), vec![0; 4]).unwrap();
        let mut request = request(root.path().to_path_buf());
        request.manifest.file_count = 1;
        request.manifest.total_bytes = 4;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.set_moveto_log_message(None);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend.archive_after_mount_verified(&request).unwrap_err();

        assert!(error
            .downcast_ref::<RcloneArchiveNeedsAttention>()
            .is_some());
        assert!(backend.runner.has_directory(&paths.final_path));
        assert!(backend.runner.has_file(&paths.final_ignore));
        assert!(!backend.runner.has_file(&paths.final_publish));
    }

    #[test]
    fn fallback_that_forms_final_stays_needs_attention_on_every_recovery() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), vec![0; 4]).unwrap();
        let mut request = request(root.path().to_path_buf());
        request.manifest.file_count = 1;
        request.manifest.total_bytes = 4;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.set_moveto_log_message(Some(DIR_MOVE_FALLBACK_FAILED));
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let first = backend.archive_after_mount_verified(&request).unwrap_err();
        assert!(first
            .downcast_ref::<RcloneArchiveNeedsAttention>()
            .is_some());
        assert!(backend.runner.has_directory(&paths.final_path));
        assert!(backend.runner.has_file(&paths.final_ignore));
        assert!(!backend.runner.has_file(&paths.final_publish));

        let second = backend.archive_after_mount_verified(&request).unwrap_err();
        assert!(second
            .downcast_ref::<RcloneArchiveNeedsAttention>()
            .is_some());
        assert!(backend.runner.has_file(&paths.final_ignore));
        assert!(!backend.runner.has_file(&paths.final_publish));
        assert!(!backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| {
                command.operation == RcloneOperation::Activate
                    && command.args.first().and_then(|arg| arg.to_str()) == Some("deletefile")
            }));
    }

    #[test]
    fn native_move_with_publish_proof_failure_requires_attention_before_activation() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), vec![0; 4]).unwrap();
        let mut request = request(root.path().to_path_buf());
        request.manifest.file_count = 1;
        request.manifest.total_bytes = 4;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.set_fail_publish_proof(true);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend.archive_after_mount_verified(&request).unwrap_err();

        assert!(error
            .downcast_ref::<RcloneArchiveNeedsAttention>()
            .is_some());
        assert!(backend.runner.has_directory(&paths.final_path));
        assert!(backend.runner.has_file(&paths.final_ignore));
        assert!(!backend.runner.has_file(&paths.final_publish));
    }

    #[test]
    fn legacy_protocol_never_starts_a_new_upload() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), vec![0; 4]).unwrap();
        let mut request = request(root.path().to_path_buf());
        request.publish_protocol = RclonePublishProtocol::CopyMarkerV1;
        request.manifest.file_count = 1;
        request.manifest.total_bytes = 4;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let backend = RcloneArchiveBackend::with_runner(
            target(),
            RcloneArchiveOptions::default(),
            MemoryRunner::new(),
        )
        .unwrap();

        let error = backend.archive_after_mount_verified(&request).unwrap_err();

        assert!(error.to_string().contains("verification-only"));
        assert!(!backend.runner.has_directory(&paths.incomplete_path));
        assert!(!backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| {
                matches!(
                    command.args.first().and_then(|arg| arg.to_str()),
                    Some("copy" | "copyto" | "moveto")
                )
            }));
    }

    #[test]
    fn activation_failure_never_authorizes_source_deletion() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), vec![0; 4]).unwrap();
        let mut request = request(root.path().to_path_buf());
        request.manifest.file_count = 1;
        request.manifest.total_bytes = 4;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = MemoryRunner::new();
        runner.set_fail_activation_delete(true);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend.archive_after_mount_verified(&request).unwrap_err();

        assert!(format!("{error:#}").contains("activate published archive"));
        assert!(root.path().join("one.mkv").is_file());
        assert!(backend.runner.has_directory(&paths.final_path));
        assert!(backend.runner.has_file(&paths.final_ignore));
    }

    #[test]
    fn markers_bind_the_captured_source_identity() {
        let original = request(PathBuf::from("/downloads/example"));
        let paths = RemoteTransactionPaths::new(&target(), &original).unwrap();
        let claim = CompletionMarker::new(MarkerKind::Claim, &original, &paths);
        let mut replaced_source = original.clone();
        replaced_source.source_cleanup_sha256 = "c".repeat(64);

        let error =
            ensure_marker_matches(&claim, MarkerKind::Claim, &replaced_source, &paths).unwrap_err();

        assert!(error.to_string().contains("different archive transaction"));
    }

    #[test]
    fn marker_reads_are_remote_and_memory_bounded() {
        let backend = RcloneArchiveBackend::with_runner(
            target(),
            RcloneArchiveOptions::default(),
            QueueRunner::new(vec![success(vec![b'x'; MARKER_READ_BYTES])]),
        )
        .unwrap();

        let error = backend
            .read_marker_contents("Google:media/marker")
            .unwrap_err();
        assert!(error.to_string().contains("exceeds the safety limit"));
        let commands = backend.runner.commands.lock().unwrap();
        let args = string_args(&commands[0]);
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--count" && pair[1] == MARKER_READ_BYTES.to_string()));
        assert_eq!(commands[0].stdout_limit_bytes, MARKER_READ_BYTES);
        assert_eq!(commands[0].stderr_limit_bytes, MAX_RCLONE_STDERR_BYTES);
    }

    #[test]
    fn destination_and_incomplete_paths_are_stable_and_safe() {
        let base_request = request(PathBuf::from("/downloads/example"));
        let first = RemoteTransactionPaths::new(&target(), &base_request).unwrap();
        let second = RemoteTransactionPaths::new(&target(), &base_request).unwrap();
        assert_eq!(first.incomplete_path, second.incomplete_path);
        assert_eq!(first.final_path, "Google:media/Movies/Example");
        assert_eq!(
            first.incomplete_path,
            "Google:media/Movies/Example.incomplete"
        );

        let mut unsafe_request = request(PathBuf::from("/downloads/example"));
        unsafe_request.final_relative_path = PathBuf::from("../escape");
        assert!(validate_request(&unsafe_request).is_err());

        let mut reserved_request = request(PathBuf::from("/downloads/example"));
        reserved_request.final_relative_path = PathBuf::from("Movies/Example.INCOMPLETE");
        assert!(validate_request(&reserved_request).is_err());
    }

    #[test]
    fn diagnostics_redact_known_and_generic_secrets() {
        let raw = "config=/run/secrets/rclone.conf remote=Google:media token=abc123 \
                   password: hunter2 https://user:pass@example.test Bearer xyz.123";
        let sanitized = sanitize_diagnostic(raw, &["/run/secrets/rclone.conf", "Google:media"]);
        assert!(!sanitized.contains("abc123"));
        assert!(!sanitized.contains("hunter2"));
        assert!(!sanitized.contains("user:pass"));
        assert!(!sanitized.contains("xyz.123"));
        assert!(!sanitized.contains("/run/secrets/rclone.conf"));
        assert!(!sanitized.contains("Google:media"));
    }

    #[test]
    fn target_rejects_inline_remote_with_possible_credentials() {
        let mut inline_target = target();
        inline_target.remote_root = ":sftp,host=example.test,pass=secret:/media".to_string();
        assert!(validate_target(&inline_target).is_err());

        for unsafe_root in ["-config:media", ".hidden:media", "Google:me\ndia"] {
            let mut target = target();
            target.remote_root = unsafe_root.to_string();
            assert!(validate_target(&target).is_err());
        }
    }

    #[test]
    fn legacy_remote_workspace_is_ignored_by_new_transactions() {
        for compatibility_value in [
            "",
            "Other:old-workspace",
            "Google:media/.old-workspace",
            "legacy value no longer interpreted",
        ] {
            let mut snapshot = target();
            snapshot.remote_workspace_root = compatibility_value.to_string();
            assert!(validate_target(&snapshot).is_ok());
            let paths = RemoteTransactionPaths::new(
                &snapshot,
                &request(PathBuf::from("/downloads/example")),
            )
            .unwrap();
            assert_eq!(
                paths.incomplete_path,
                "Google:media/Movies/Example.incomplete"
            );
        }
    }
}
