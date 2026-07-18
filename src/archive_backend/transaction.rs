/// Synchronous backend intended to run inside `tokio::task::spawn_blocking`.
pub struct RcloneArchiveBackend<R = SystemRcloneCommandRunner> {
    target: RcloneTargetSnapshot,
    options: RcloneArchiveOptions,
    runner: R,
}

impl RcloneArchiveBackend<SystemRcloneCommandRunner> {
    pub fn new(target: RcloneTargetSnapshot, options: RcloneArchiveOptions) -> Result<Self> {
        Self::with_runner(target, options, SystemRcloneCommandRunner)
    }
}

impl<R: RcloneCommandRunner> RcloneArchiveBackend<R> {
    pub fn with_runner(
        target: RcloneTargetSnapshot,
        options: RcloneArchiveOptions,
        runner: R,
    ) -> Result<Self> {
        validate_target(&target)?;
        validate_options(&options)?;
        Ok(Self {
            target,
            options,
            runner,
        })
    }

    pub fn target(&self) -> &RcloneTargetSnapshot {
        &self.target
    }

    pub fn options(&self) -> &RcloneArchiveOptions {
        &self.options
    }

    pub fn with_observer<O>(
        self,
        observer: O,
    ) -> RcloneArchiveBackend<ObservedRcloneCommandRunner<R, O>>
    where
        O: RcloneEventObserver,
    {
        RcloneArchiveBackend {
            target: self.target,
            options: self.options,
            runner: ObservedRcloneCommandRunner::new(self.runner, observer),
        }
    }

    /// Read-only readiness probe used before qBittorrent is detached.
    pub fn check_ready(&self) -> Result<VerifiedRcloneMount> {
        if !self.target.rclone_binary.is_file() {
            bail!("rclone binary is not a readable regular file");
        }
        if !self.target.rclone_config.is_file() {
            bail!("rclone configuration is not a readable regular file");
        }
        let mount = verify_live_rclone_mount(&self.target.mount_path)?;
        let output = self.run(
            "probe remote root",
            vec![
                OsString::from("lsjson"),
                OsString::from(&self.target.remote_root),
                OsString::from("--stat"),
            ],
            false,
        )?;
        self.require_success("probe remote root", output)?;
        Ok(mount)
    }

    /// Authoritative remote conflict probe used before an immutable job target is persisted.
    pub fn destination_exists(&self, relative_path: &Path) -> Result<bool> {
        self.check_ready()?;
        let relative = normalize_relative_remote_path(relative_path)?;
        let parent_relative = relative_parent(&relative).unwrap_or_default();
        let parent = if parent_relative.is_empty() {
            self.target.remote_root.trim_end_matches('/').to_string()
        } else {
            remote_child(&self.target.remote_root, &parent_relative)
        };
        let final_leaf = relative
            .rsplit_once('/')
            .map_or(relative.as_str(), |(_, leaf)| leaf);
        let incomplete_leaf = format!("{final_leaf}{INCOMPLETE_SUFFIX}");
        Ok(self.inspect_sibling_names(
            RcloneOperation::Probe,
            &parent,
            final_leaf,
            &incomplete_leaf,
        )? != TransactionPathState::Absent)
    }

    /// Create and remove a unique hidden zero-byte object in the media root to prove the selected
    /// remote is writable. Archive transactions themselves never need a remote workspace.
    pub fn check_writable(&self, probe_id: &str) -> Result<()> {
        if probe_id.is_empty()
            || !probe_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            bail!("rclone write probe id contains unsupported characters");
        }
        self.check_ready()?;
        let probe = remote_child(
            &self.target.remote_root,
            &format!(".qb-manager-write-probe-{probe_id}"),
        );
        let output = self.run(
            "create remote write probe",
            vec![OsString::from("touch"), OsString::from(&probe)],
            false,
        )?;
        self.require_success("create remote write probe", output)?;
        let output = self.run(
            "remove remote write probe",
            vec![OsString::from("deletefile"), OsString::from(&probe)],
            false,
        )?;
        self.require_success("remove remote write probe", output)
    }

    /// Upload, verify and commit one source without ever deleting it.
    pub fn archive(&self, request: &RcloneArchiveRequest) -> Result<RcloneArchiveResult> {
        validate_request(request)?;
        self.check_ready()?;
        self.archive_after_mount_verified(request)
    }

    fn archive_after_mount_verified(
        &self,
        request: &RcloneArchiveRequest,
    ) -> Result<RcloneArchiveResult> {
        let paths = RemoteTransactionPaths::new(&self.target, request)?;

        if request.publish_protocol == RclonePublishProtocol::CopyMarkerV1 {
            // A committed legacy final implies its parent already exists. Recovery is strictly
            // read-only: do not even issue an idempotent mkdir before validating FinalOnly.
            let path_state =
                self.inspect_transaction_paths(RcloneOperation::FinalVerify, &paths)?;
            if path_state != TransactionPathState::FinalOnly {
                bail!(
                    "legacy copy_marker_v1 recovery is verification-only and requires one existing final destination"
                );
            }
            self.verify_final_sealed(request, &paths)?;
            return Ok(self.result(request, &paths, RcloneCommitDisposition::AlreadyCommitted));
        }

        // Creating a category parent is harmless for a new v2 transaction, but the final task
        // leaf must not exist until the one server-side directory rename below. Listing the parent
        // also detects duplicate Google Drive directory names and fails closed.
        self.ensure_remote_directory_as(RcloneOperation::IncompletePrepare, &paths.final_parent)?;
        let path_state =
            self.inspect_transaction_paths(RcloneOperation::IncompletePrepare, &paths)?;

        match path_state {
            TransactionPathState::FinalOnly => {
                self.verify_final_sealed(request, &paths)?;
                self.require_publish_proof_or_attention(request, &paths)?;
                self.activate_final(&paths)?;
                return Ok(self.result(request, &paths, RcloneCommitDisposition::AlreadyCommitted));
            }
            TransactionPathState::IncompleteOnly => {
                self.prepare_incomplete(request, &paths, true)?;
            }
            TransactionPathState::Absent => {
                self.prepare_incomplete(request, &paths, false)?;
            }
            TransactionPathState::Conflicted => {
                return Err(needs_attention(
                    "final and incomplete archive destinations both exist; refusing to merge",
                ));
            }
        }

        self.publish_incomplete(request, &paths)?;
        self.verify_final_sealed(request, &paths)?;
        self.require_publish_proof_or_attention(request, &paths)?;
        self.require_ignore_marker(
            &paths.final_ignore,
            &paths.final_path,
            RcloneOperation::FinalVerify,
        )?;
        self.activate_final(&paths)?;
        Ok(self.result(request, &paths, RcloneCommitDisposition::Committed))
    }

    fn prepare_incomplete(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
        incomplete_exists: bool,
    ) -> Result<()> {
        let source = match fs::symlink_metadata(&request.source_path) {
            Ok(_) => Some(source_description(request)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("inspect archive source {}", request.source_path.display())
                });
            }
        };

        if incomplete_exists {
            self.require_matching_marker_as(
                &paths.incomplete_claim,
                &paths.incomplete_path,
                MarkerKind::Claim,
                request,
                paths,
                RcloneOperation::IncompletePrepare,
            )
            .context("incomplete destination has no matching qb-manager claim")?;
        } else {
            if source.is_none() {
                bail!("local source is missing and remote incomplete destination does not exist");
            }
            // The claim is the first ownership mutation. It creates the `.incomplete` directory;
            // `.ignore` is installed immediately afterwards and before any media payload upload.
            self.upload_and_verify_marker_as(
                request,
                paths,
                &paths.incomplete_claim,
                MarkerKind::Claim,
                RcloneOperation::IncompletePrepare,
            )?;
        }

        self.ensure_ignore_marker(paths)?;
        let completion = self.read_optional_marker_as(
            &paths.incomplete_marker,
            &paths.incomplete_path,
            RcloneOperation::IncompleteVerify,
        )?;
        if let Some(marker) = &completion {
            ensure_marker_matches(marker, MarkerKind::Completion, request, paths)?;
        }

        // Re-inspect after establishing ownership. A competing final destination or duplicate
        // incomplete directory must be detected before a byte of media is uploaded.
        if self.inspect_transaction_paths(RcloneOperation::IncompletePrepare, paths)?
            != TransactionPathState::IncompleteOnly
        {
            bail!("rclone archive destination changed while preparing incomplete upload");
        }

        match source.as_ref() {
            Some(source) => {
                // Re-run the idempotent upload even with a matching completion marker. This repairs
                // an owned incomplete tree whose payload changed after an interrupted verification.
                self.upload_payload(source, &paths.incomplete_path)?;
                self.check_payload_as(
                    RcloneOperation::IncompleteVerify,
                    source,
                    &paths.incomplete_path,
                    request.publish_protocol,
                )?;
            }
            None if completion.is_none() => {
                bail!("local source is missing and remote incomplete destination is not sealed");
            }
            None => {}
        }

        self.verify_remote_summary_as(
            RcloneOperation::IncompleteVerify,
            &paths.incomplete_path,
            &request.manifest,
            request.publish_protocol,
        )?;
        if completion.is_none() {
            self.upload_and_verify_marker_as(
                request,
                paths,
                &paths.incomplete_marker,
                MarkerKind::Completion,
                RcloneOperation::IncompleteVerify,
            )?;
        }
        self.require_matching_marker_as(
            &paths.incomplete_claim,
            &paths.incomplete_path,
            MarkerKind::Claim,
            request,
            paths,
            RcloneOperation::IncompleteVerify,
        )?;
        self.require_matching_marker_as(
            &paths.incomplete_marker,
            &paths.incomplete_path,
            MarkerKind::Completion,
            request,
            paths,
            RcloneOperation::IncompleteVerify,
        )?;
        self.require_ignore_marker(
            &paths.incomplete_ignore,
            &paths.incomplete_path,
            RcloneOperation::IncompleteVerify,
        )?;
        Ok(())
    }

    fn publish_incomplete(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Result<()> {
        if self.inspect_transaction_paths(RcloneOperation::PublishRename, paths)?
            != TransactionPathState::IncompleteOnly
        {
            bail!("rclone archive destination changed before publish rename");
        }
        self.require_matching_marker_as(
            &paths.incomplete_claim,
            &paths.incomplete_path,
            MarkerKind::Claim,
            request,
            paths,
            RcloneOperation::PublishRename,
        )?;
        self.require_matching_marker_as(
            &paths.incomplete_marker,
            &paths.incomplete_path,
            MarkerKind::Completion,
            request,
            paths,
            RcloneOperation::PublishRename,
        )?;
        self.require_ignore_marker(
            &paths.incomplete_ignore,
            &paths.incomplete_path,
            RcloneOperation::PublishRename,
        )?;
        self.require_server_side_directory_move(paths)?;

        // No filters are permitted here: `moveto` must rename the sealed directory as one unit,
        // including claim, completion, and ignore markers. `--immutable` prevents target merging.
        let output = self.run_as(
            RcloneOperation::PublishRename,
            "publish incomplete directory",
            vec![
                OsString::from("moveto"),
                OsString::from(&paths.incomplete_path),
                OsString::from(&paths.final_path),
                OsString::from("--immutable"),
                // INFO is required only here so rclone's explicit DirMove fallback diagnostic can
                // be detected and treated as a failed, non-activatable publish.
                OsString::from("--log-level"),
                OsString::from("INFO"),
                OsString::from("--use-json-log"),
                OsString::from("--checkers"),
                OsString::from("1"),
            ],
            false,
        )?;
        let evidence = directory_move_evidence(&output);
        if evidence.fallback {
            return Err(needs_attention(
                "rclone reported a directory-move fallback; final and incomplete paths must be inspected",
            ));
        }
        if output.success && !evidence.native_success {
            return Err(needs_attention(
                "rclone moveto exited successfully without explicit native server-side directory-move proof",
            ));
        }
        self.require_success("publish incomplete directory", output)?;
        if !evidence.native_success {
            return Err(needs_attention(
                "rclone moveto did not provide native server-side directory-move proof",
            ));
        }
        if self.inspect_transaction_paths(RcloneOperation::PublishRename, paths)?
            != TransactionPathState::FinalOnly
        {
            return Err(needs_attention(
                "native directory move did not leave exactly one final destination",
            ));
        }
        self.upload_and_verify_marker_as(
            request,
            paths,
            &paths.final_publish,
            MarkerKind::Publish,
            RcloneOperation::PublishRename,
        )
        .map_err(|error| {
            needs_attention(format!(
                "native directory move formed the final destination but publish proof could not be persisted: {error:#}"
            ))
        })?;
        Ok(())
    }

    fn require_publish_proof_or_attention(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Result<()> {
        self.require_matching_marker_as(
            &paths.final_publish,
            &paths.final_path,
            MarkerKind::Publish,
            request,
            paths,
            RcloneOperation::FinalVerify,
        )
        .map_err(|error| {
            needs_attention(format!(
                "incomplete_rename_v2 final destination has no matching native publish proof: {error:#}"
            ))
        })
    }

    fn result(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
        disposition: RcloneCommitDisposition,
    ) -> RcloneArchiveResult {
        RcloneArchiveResult {
            library_id: self.target.library_id.clone(),
            catalog_revision: self.target.catalog_revision,
            job_id: request.job_id.clone(),
            final_remote_path: paths.final_path.clone(),
            completion_marker_remote_path: paths.final_marker.clone(),
            disposition,
            source_may_be_deleted: true,
        }
    }

    fn upload_payload(&self, source: &SourceDescription, incomplete: &str) -> Result<()> {
        let (verb, destination) = match source {
            SourceDescription::Directory { .. } => ("copy", incomplete.to_string()),
            SourceDescription::File { basename, .. } => {
                ("copyto", remote_child(incomplete, basename))
            }
        };
        let output = self.run_as(
            RcloneOperation::IncompleteUpload,
            "upload payload",
            vec![
                OsString::from(verb),
                source.path().as_os_str().to_os_string(),
                OsString::from(destination),
                OsString::from("--size-only"),
            ],
            true,
        )?;
        self.require_success("upload payload", output)
    }

    #[cfg(test)]
    fn check_payload(&self, source: &SourceDescription, destination: &str) -> Result<()> {
        self.check_payload_as(
            RcloneOperation::IncompleteVerify,
            source,
            destination,
            RclonePublishProtocol::IncompleteRenameV2,
        )
    }

    fn check_payload_as(
        &self,
        operation: RcloneOperation,
        source: &SourceDescription,
        destination: &str,
        publish_protocol: RclonePublishProtocol,
    ) -> Result<()> {
        let mut args = vec![OsString::from("check")];
        let file_list = match source {
            SourceDescription::Directory { path } => {
                args.push(path.as_os_str().to_os_string());
                args.push(OsString::from(destination));
                None
            }
            SourceDescription::File {
                path,
                parent,
                basename,
            } => {
                // `rclone check` interprets both positional paths as filesystem roots. Passing
                // two file paths would therefore treat the destination filename as a directory.
                // Compare the two parent directories with an exact raw file list instead.
                let file_list =
                    TemporaryInput::create("file-list", format!("{basename}\n").as_bytes())?;
                debug_assert_eq!(path.parent(), Some(parent.as_path()));
                args.push(parent.as_os_str().to_os_string());
                args.push(OsString::from(destination));
                args.push(OsString::from("--files-from-raw"));
                args.push(file_list.path().as_os_str().to_os_string());
                Some(file_list)
            }
        };
        args.push(OsString::from("--size-only"));
        args.push(OsString::from("--one-way"));
        if matches!(source, SourceDescription::Directory { .. }) {
            push_reserved_marker_excludes(&mut args, publish_protocol);
        }
        let output = self.run_as(operation, "verify uploaded payload", args, true)?;
        // Keep the exact file list alive until the synchronous child has exited.
        drop(file_list);
        self.require_success("verify uploaded payload", output)
    }

    fn upload_and_verify_marker_as(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
        destination: &str,
        kind: MarkerKind,
        stable_operation: RcloneOperation,
    ) -> Result<()> {
        let marker = CompletionMarker::new(kind, request, paths);
        let mut marker_bytes = serde_json::to_vec(&marker)?;
        marker_bytes.push(b'\n');
        let operation = match kind {
            MarkerKind::Claim => "upload archive claim marker",
            MarkerKind::Completion => "upload archive completion marker",
            MarkerKind::Publish => "upload archive publish proof",
        };
        let temporary = TemporaryInput::create(kind.file_stem(), &marker_bytes)?;
        let output = self.run_as(
            stable_operation,
            operation,
            vec![
                OsString::from("copyto"),
                temporary.path().as_os_str().to_os_string(),
                OsString::from(destination),
                OsString::from("--immutable"),
            ],
            true,
        )?;
        self.require_success(operation, output)?;
        let parent = remote_parent(destination).context("archive marker has no remote parent")?;
        self.require_matching_marker_as(
            destination,
            &parent,
            kind,
            request,
            paths,
            stable_operation,
        )
        .with_context(|| format!("{} disappeared or changed after upload", kind.label()))
    }

    fn require_matching_marker_as(
        &self,
        marker: &str,
        parent: &str,
        kind: MarkerKind,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
        operation: RcloneOperation,
    ) -> Result<()> {
        let marker = self
            .read_optional_marker_as(marker, parent, operation)?
            .with_context(|| format!("{} is missing", kind.label()))?;
        ensure_marker_matches(&marker, kind, request, paths)
    }

    fn verify_final_sealed(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Result<()> {
        self.require_matching_marker_as(
            &paths.final_claim,
            &paths.final_path,
            MarkerKind::Claim,
            request,
            paths,
            RcloneOperation::FinalVerify,
        )
        .context("final destination has no matching qb-manager claim")?;
        self.require_matching_marker_as(
            &paths.final_marker,
            &paths.final_path,
            MarkerKind::Completion,
            request,
            paths,
            RcloneOperation::FinalVerify,
        )
        .context("final destination has no matching qb-manager completion marker")?;
        self.verify_remote_summary(
            &paths.final_path,
            &request.manifest,
            request.publish_protocol,
        )?;

        // The source may already be absent when recovering a crash after the caller deleted it
        // but before the caller persisted the committed state. In that case the immutable marker
        // plus independent remote count/size check is the recovery proof.
        if request.source_path.exists()
            && request.publish_protocol == RclonePublishProtocol::IncompleteRenameV2
        {
            let source = source_description(request)?;
            self.check_payload_as(
                RcloneOperation::FinalVerify,
                &source,
                &paths.final_path,
                request.publish_protocol,
            )?;
        }
        Ok(())
    }

    fn ensure_ignore_marker(&self, paths: &RemoteTransactionPaths) -> Result<()> {
        if self
            .read_optional_remote_stat_as(
                &paths.incomplete_ignore,
                &paths.incomplete_path,
                RcloneOperation::IncompletePrepare,
            )?
            .is_none()
        {
            let temporary = TemporaryInput::create("ignore-marker", b"")?;
            let output = self.run_as(
                RcloneOperation::IncompletePrepare,
                "create incomplete ignore marker",
                vec![
                    OsString::from("copyto"),
                    temporary.path().as_os_str().to_os_string(),
                    OsString::from(&paths.incomplete_ignore),
                    OsString::from("--immutable"),
                ],
                true,
            )?;
            self.require_success("create incomplete ignore marker", output)?;
        }
        self.require_ignore_marker(
            &paths.incomplete_ignore,
            &paths.incomplete_path,
            RcloneOperation::IncompletePrepare,
        )
    }

    fn require_ignore_marker(
        &self,
        marker: &str,
        parent: &str,
        operation: RcloneOperation,
    ) -> Result<()> {
        let stat = self
            .read_optional_remote_stat_as(marker, parent, operation)?
            .context("archive .ignore marker is missing")?;
        if stat.is_dir || stat.size != 0 {
            bail!("archive .ignore marker must be a zero-byte regular file");
        }
        Ok(())
    }

    fn activate_final(&self, paths: &RemoteTransactionPaths) -> Result<()> {
        let Some(stat) = self.read_optional_remote_stat_as(
            &paths.final_ignore,
            &paths.final_path,
            RcloneOperation::Activate,
        )?
        else {
            // A missing marker is either a previously activated v2 transaction or a verified
            // committed legacy transaction. Both are safe and idempotent.
            return Ok(());
        };
        if stat.is_dir || stat.size != 0 {
            bail!("archive .ignore marker must be a zero-byte regular file");
        }
        let output = self.run_as(
            RcloneOperation::Activate,
            "activate published archive",
            vec![
                OsString::from("deletefile"),
                OsString::from(&paths.final_ignore),
            ],
            false,
        )?;
        self.require_success("activate published archive", output)?;
        if self
            .read_optional_remote_stat_as(
                &paths.final_ignore,
                &paths.final_path,
                RcloneOperation::Activate,
            )?
            .is_some()
        {
            bail!("archive .ignore marker still exists after activation");
        }
        Ok(())
    }

    fn inspect_transaction_paths(
        &self,
        operation: RcloneOperation,
        paths: &RemoteTransactionPaths,
    ) -> Result<TransactionPathState> {
        self.inspect_sibling_names(
            operation,
            &paths.final_parent,
            &paths.final_leaf,
            &paths.incomplete_leaf,
        )
    }

    fn inspect_sibling_names(
        &self,
        operation: RcloneOperation,
        final_parent: &str,
        final_leaf: &str,
        incomplete_leaf: &str,
    ) -> Result<TransactionPathState> {
        let output = self.run_as_with_stdout_limit(
            operation,
            "inspect archive destination siblings",
            vec![
                OsString::from("lsjson"),
                OsString::from(final_parent),
                OsString::from("--max-depth"),
                OsString::from("1"),
                OsString::from("--no-mimetype"),
                OsString::from("--no-modtime"),
            ],
            false,
            MAX_DIRECTORY_LIST_BYTES,
        )?;
        let output = self.require_success_output("inspect archive destination siblings", output)?;
        let entries: Vec<RemoteListEntry> = serde_json::from_slice(&output.stdout)
            .context("parse rclone archive destination listing")?;
        let final_entries = entries
            .iter()
            .filter(|entry| entry.name.eq_ignore_ascii_case(final_leaf))
            .collect::<Vec<_>>();
        let incomplete_entries = entries
            .iter()
            .filter(|entry| entry.name.eq_ignore_ascii_case(incomplete_leaf))
            .collect::<Vec<_>>();
        if final_entries.len() > 1 || incomplete_entries.len() > 1 {
            return Err(needs_attention(
                "duplicate rclone archive destination directories require attention",
            ));
        }
        if final_entries
            .iter()
            .chain(&incomplete_entries)
            .any(|entry| !entry.is_dir)
        {
            return Err(needs_attention(
                "rclone archive destination conflicts with a non-directory object",
            ));
        }
        match (final_entries.is_empty(), incomplete_entries.is_empty()) {
            (true, true) => Ok(TransactionPathState::Absent),
            (false, true) => Ok(TransactionPathState::FinalOnly),
            (true, false) => Ok(TransactionPathState::IncompleteOnly),
            (false, false) => Ok(TransactionPathState::Conflicted),
        }
    }

    fn require_server_side_directory_move(&self, paths: &RemoteTransactionPaths) -> Result<()> {
        debug_assert_eq!(
            named_remote_name(&paths.incomplete_path),
            named_remote_name(&paths.final_path)
        );
        let output = self.run_as(
            RcloneOperation::PublishRename,
            "verify server-side directory move capability",
            vec![
                OsString::from("backend"),
                OsString::from("features"),
                OsString::from(&self.target.remote_root),
            ],
            false,
        )?;
        let output =
            self.require_success_output("verify server-side directory move capability", output)?;
        let features: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("parse rclone backend feature response")?;
        if features
            .pointer("/Features/DirMove")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            bail!("rclone backend does not advertise native server-side directory move support");
        }
        Ok(())
    }

    fn verify_remote_summary(
        &self,
        remote: &str,
        expected: &RcloneManifestSnapshot,
        publish_protocol: RclonePublishProtocol,
    ) -> Result<()> {
        self.verify_remote_summary_as(
            RcloneOperation::FinalVerify,
            remote,
            expected,
            publish_protocol,
        )
    }

    fn verify_remote_summary_as(
        &self,
        operation: RcloneOperation,
        remote: &str,
        expected: &RcloneManifestSnapshot,
        publish_protocol: RclonePublishProtocol,
    ) -> Result<()> {
        let mut args = vec![
            OsString::from("size"),
            OsString::from(remote),
            OsString::from("--json"),
        ];
        push_reserved_marker_excludes(&mut args, publish_protocol);
        let output = self.run_as(operation, "verify remote manifest summary", args, false)?;
        let output = self.require_success_output("verify remote manifest summary", output)?;
        let actual: RemoteSize = serde_json::from_slice(&output.stdout)
            .context("parse sanitized rclone size response")?;
        if actual.count != expected.file_count || actual.bytes != expected.total_bytes {
            bail!(
                "remote manifest summary differs: expected {} file(s)/{} bytes, found {} file(s)/{} bytes",
                expected.file_count,
                expected.total_bytes,
                actual.count,
                actual.bytes
            );
        }
        Ok(())
    }

    fn read_optional_marker_as(
        &self,
        marker: &str,
        parent: &str,
        operation: RcloneOperation,
    ) -> Result<Option<CompletionMarker>> {
        if !self.remote_exists_as(operation, marker, parent)? {
            return Ok(None);
        }
        self.read_marker_contents_as(marker, operation).map(Some)
    }

    fn read_optional_remote_stat_as(
        &self,
        remote: &str,
        known_parent: &str,
        operation: RcloneOperation,
    ) -> Result<Option<RemoteObjectStat>> {
        let output = self.run_as(
            operation,
            "inspect remote object",
            vec![
                OsString::from("lsjson"),
                OsString::from(remote),
                OsString::from("--stat"),
                OsString::from("--no-mimetype"),
                OsString::from("--no-modtime"),
            ],
            false,
        )?;
        if output.success {
            let stat = serde_json::from_slice(&output.stdout)
                .context("parse rclone remote object stat")?;
            return Ok(Some(stat));
        }

        let parent = self.run_as(
            operation,
            "probe remote parent",
            vec![
                OsString::from("lsjson"),
                OsString::from(known_parent),
                OsString::from("--stat"),
            ],
            false,
        )?;
        if parent.success {
            return Ok(None);
        }
        Err(self.command_failure("inspect remote object", &output))
    }

    #[cfg(test)]
    fn read_marker_contents(&self, marker: &str) -> Result<CompletionMarker> {
        self.read_marker_contents_as(marker, RcloneOperation::FinalVerify)
    }

    fn read_marker_contents_as(
        &self,
        marker: &str,
        operation: RcloneOperation,
    ) -> Result<CompletionMarker> {
        let output = self.run_as(
            operation,
            "read archive marker",
            vec![
                OsString::from("cat"),
                OsString::from(marker),
                OsString::from("--count"),
                OsString::from(MARKER_READ_BYTES.to_string()),
            ],
            false,
        )?;
        let output = self.require_success_output("read archive marker", output)?;
        if output.stdout.len() > MAX_MARKER_BYTES {
            bail!("remote archive marker exceeds the safety limit");
        }
        serde_json::from_slice(&output.stdout).context("parse remote archive marker")
    }

    fn ensure_remote_directory_as(&self, operation: RcloneOperation, remote: &str) -> Result<()> {
        // A named remote root already exists conceptually and `mkdir remote:` is not useful.
        if remote == self.target.remote_root.trim_end_matches('/') {
            return Ok(());
        }
        let output = self.run_as(
            operation,
            "create remote directory",
            vec![OsString::from("mkdir"), OsString::from(remote)],
            false,
        )?;
        self.require_success("create remote directory", output)
    }

    /// A failed stat is considered "not found" only when a separate stat of the known parent
    /// succeeds. This prevents network/auth failures from being mistaken for an empty path.
    fn remote_exists_as(
        &self,
        operation: RcloneOperation,
        remote: &str,
        known_parent: &str,
    ) -> Result<bool> {
        let output = self.run_as(
            operation,
            "probe remote path",
            vec![
                OsString::from("lsjson"),
                OsString::from(remote),
                OsString::from("--stat"),
            ],
            false,
        )?;
        if output.success {
            return Ok(true);
        }

        let parent = self.run_as(
            operation,
            "probe remote parent",
            vec![
                OsString::from("lsjson"),
                OsString::from(known_parent),
                OsString::from("--stat"),
            ],
            false,
        )?;
        if parent.success {
            return Ok(false);
        }
        Err(self.command_failure("probe remote path", &output))
    }

    fn run(
        &self,
        operation: &str,
        args: Vec<OsString>,
        include_low_io_limits: bool,
    ) -> Result<RcloneCommandOutput> {
        self.run_as(
            inferred_rclone_operation(operation),
            operation,
            args,
            include_low_io_limits,
        )
    }

    fn run_as(
        &self,
        stable_operation: RcloneOperation,
        operation: &str,
        args: Vec<OsString>,
        include_low_io_limits: bool,
    ) -> Result<RcloneCommandOutput> {
        self.run_as_with_stdout_limit(
            stable_operation,
            operation,
            args,
            include_low_io_limits,
            MAX_RCLONE_STDOUT_BYTES,
        )
    }

    fn run_as_with_stdout_limit(
        &self,
        stable_operation: RcloneOperation,
        operation: &str,
        mut args: Vec<OsString>,
        include_low_io_limits: bool,
        stdout_limit_bytes: usize,
    ) -> Result<RcloneCommandOutput> {
        args.push(OsString::from("--config"));
        args.push(self.target.rclone_config.as_os_str().to_os_string());
        if !args.iter().any(|argument| {
            argument == "--log-level"
                || argument
                    .to_str()
                    .is_some_and(|value| value.starts_with("--log-level="))
        }) {
            args.push(OsString::from("--log-level"));
            args.push(OsString::from("ERROR"));
        }
        args.push(OsString::from("--stats"));
        args.push(OsString::from("0"));
        if include_low_io_limits {
            args.push(OsString::from("--transfers"));
            args.push(OsString::from(self.options.transfers.to_string()));
            args.push(OsString::from("--checkers"));
            args.push(OsString::from(self.options.checkers.to_string()));
            args.push(OsString::from("--multi-thread-streams"));
            args.push(OsString::from(
                self.options.multi_thread_streams.to_string(),
            ));
        }
        let invocation = RcloneCommand {
            operation: stable_operation,
            description: operation.to_string(),
            program: self.target.rclone_binary.clone(),
            args,
            timeout: Duration::from_secs(self.options.command_timeout_secs),
            stdout_limit_bytes,
            stderr_limit_bytes: MAX_RCLONE_STDERR_BYTES,
        };
        self.runner.run(&invocation).map_err(|error| {
            anyhow!(
                "rclone {operation} could not run: {}",
                self.sanitize(&format!("{error:#}"))
            )
        })
    }

    fn require_success(&self, operation: &str, output: RcloneCommandOutput) -> Result<()> {
        self.require_success_output(operation, output).map(|_| ())
    }

    fn require_success_output(
        &self,
        operation: &str,
        output: RcloneCommandOutput,
    ) -> Result<RcloneCommandOutput> {
        if output.success {
            return Ok(output);
        }
        Err(self.command_failure(operation, &output))
    }

    fn command_failure(&self, operation: &str, output: &RcloneCommandOutput) -> anyhow::Error {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let diagnostic = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let diagnostic = if diagnostic.is_empty() {
            "no diagnostic output".to_string()
        } else {
            self.sanitize(diagnostic)
        };
        anyhow!(
            "rclone {operation} failed (exit {:?}): {diagnostic}",
            output.exit_code
        )
    }

    fn sanitize(&self, value: &str) -> String {
        sanitize_diagnostic(
            value,
            &[
                self.target.rclone_config.to_string_lossy().as_ref(),
                self.target.remote_root.as_str(),
            ],
        )
    }
}
