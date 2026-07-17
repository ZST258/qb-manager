//! Transactional rclone archive backend.
//!
//! The backend deliberately does not remove the local source and does not manage the
//! rclone mount. A successful return is the caller's durable proof that the remote
//! destination was committed and verified; only the caller may then delete the source.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

use crate::command::{output_with_timeout_limits_allowing, RCLONE_CONFIG_PASS_ENV};

const MOUNTINFO_PATH: &str = "/proc/self/mountinfo";
const RCLONE_FS_TYPE: &str = "fuse.rclone";
const STAGING_DIRECTORY: &str = ".qb-manager-staging";
const CLAIM_MARKER: &str = ".qb-manager-claim.json";
const COMPLETION_MARKER: &str = ".qb-manager-complete.json";
const MARKER_VERSION: u8 = 3;
const MAX_DIAGNOSTIC_BYTES: usize = 4 * 1024;
const MAX_MARKER_BYTES: usize = 64 * 1024;
const MARKER_READ_BYTES: usize = MAX_MARKER_BYTES + 1;
const MAX_RCLONE_STDOUT_BYTES: usize = MARKER_READ_BYTES;
const MAX_RCLONE_STDERR_BYTES: usize = 64 * 1024;

/// Immutable connection information captured when an archive job is planned.
///
/// `remote_root` must use a named rclone remote (for example `Google:media`).
/// Inline backend specifications are intentionally rejected because they commonly
/// contain credentials and are unsafe to persist in job records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RcloneTargetSnapshot {
    pub library_id: String,
    pub catalog_revision: u64,
    pub mount_path: PathBuf,
    pub remote_root: String,
    /// Remote-only transaction workspace. This must be outside `remote_root` while using the
    /// same named rclone remote, so an incomplete upload is never visible in the media library.
    #[serde(default)]
    pub remote_workspace_root: String,
    pub rclone_binary: PathBuf,
    pub rclone_config: PathBuf,
}

/// Low-IO defaults for one synchronous rclone transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RcloneArchiveOptions {
    pub transfers: u32,
    pub checkers: u32,
    pub multi_thread_streams: u32,
    /// Hard deadline for each individual rclone process, not for the whole job.
    pub command_timeout_secs: u64,
}

impl Default for RcloneArchiveOptions {
    fn default() -> Self {
        Self {
            transfers: 1,
            checkers: 2,
            multi_thread_streams: 1,
            command_timeout_secs: 24 * 60 * 60,
        }
    }
}

/// A compact immutable manifest supplied by the archive planner.
///
/// The digest is the SHA-256 digest of the planner's canonical manifest, not a digest
/// of the media bytes. File sizes are verified by `rclone check --size-only` before
/// commit, and the aggregate count/size is verified independently after commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RcloneManifestSnapshot {
    pub digest_sha256: String,
    pub file_count: u64,
    pub total_bytes: u64,
}

/// One archive transaction. `final_relative_path` always names a destination directory.
/// A single-file source is placed inside that directory using its original basename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RcloneArchiveRequest {
    pub job_id: String,
    pub source_path: PathBuf,
    pub final_relative_path: PathBuf,
    pub manifest: RcloneManifestSnapshot,
    /// SHA-256 of the planner's complete source-cleanup capture. Unlike `manifest`, this also
    /// binds the archive transaction to the captured source root and per-path identities.
    pub source_cleanup_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RcloneCommitDisposition {
    Committed,
    AlreadyCommitted,
}

/// Returned only after the completion marker and remote payload have been verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RcloneArchiveResult {
    pub library_id: String,
    pub catalog_revision: u64,
    pub job_id: String,
    pub final_remote_path: String,
    pub completion_marker_remote_path: String,
    pub disposition: RcloneCommitDisposition,
    /// Always true. This is explicit so callers do not infer it from command success.
    pub source_may_be_deleted: bool,
}

/// The matching live mount selected from `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedRcloneMount {
    pub checked_path: PathBuf,
    pub mount_point: PathBuf,
    pub fs_type: String,
}

/// An immutable process invocation passed to [`RcloneCommandRunner`]. Capture limits apply to the
/// retained output while both pipes must continue to be drained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcloneCommand {
    /// Stable transaction step used by status consumers. This is intentionally separate from the
    /// diagnostic description so wording changes do not break monitoring integrations.
    pub operation: RcloneOperation,
    pub description: String,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub timeout: Duration,
    pub stdout_limit_bytes: usize,
    pub stderr_limit_bytes: usize,
}

/// Captured process output. The backend sanitizes it before constructing user-facing errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcloneCommandOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RcloneOperation {
    Probe,
    StagingPrepare,
    StagingUpload,
    StagingVerify,
    Claim,
    FinalCopy,
    FinalVerify,
    CompletionMarker,
    StagingCleanup,
    Command,
}

impl RcloneOperation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "rclone_probe",
            Self::StagingPrepare => "rclone_staging_prepare",
            Self::StagingUpload => "rclone_staging_upload",
            Self::StagingVerify => "rclone_staging_verify",
            Self::Claim => "rclone_claim",
            Self::FinalCopy => "rclone_final_copy",
            Self::FinalVerify => "rclone_final_verify",
            Self::CompletionMarker => "rclone_completion_marker",
            Self::StagingCleanup => "rclone_staging_cleanup",
            Self::Command => "rclone_command",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RcloneEventStatus {
    Running,
    Completed,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcloneEvent {
    pub operation: RcloneOperation,
    pub status: RcloneEventStatus,
    pub description: String,
    pub exit_code: Option<i32>,
    pub detail: Option<String>,
}

pub trait RcloneEventObserver: Send + Sync {
    fn observe(&self, event: &RcloneEvent);
}

impl<F> RcloneEventObserver for F
where
    F: Fn(&RcloneEvent) + Send + Sync,
{
    fn observe(&self, event: &RcloneEvent) {
        self(event);
    }
}

/// A runner adapter that turns every actual process invocation into lifecycle events. It is
/// generic so observers may safely borrow the caller's state store for one synchronous archive.
pub struct ObservedRcloneCommandRunner<R, O> {
    inner: R,
    observer: O,
}

impl<R, O> ObservedRcloneCommandRunner<R, O> {
    pub fn new(inner: R, observer: O) -> Self {
        Self { inner, observer }
    }

    pub fn inner(&self) -> &R {
        &self.inner
    }
}

impl<R, O> RcloneCommandRunner for ObservedRcloneCommandRunner<R, O>
where
    R: RcloneCommandRunner,
    O: RcloneEventObserver,
{
    fn run(&self, command: &RcloneCommand) -> Result<RcloneCommandOutput> {
        self.observer.observe(&RcloneEvent {
            operation: command.operation,
            status: RcloneEventStatus::Running,
            description: command.description.clone(),
            exit_code: None,
            detail: None,
        });
        match self.inner.run(command) {
            Ok(output) => {
                self.observer.observe(&RcloneEvent {
                    operation: command.operation,
                    status: if output.success {
                        RcloneEventStatus::Completed
                    } else {
                        RcloneEventStatus::Error
                    },
                    description: command.description.clone(),
                    exit_code: output.exit_code,
                    detail: (!output.success)
                        .then(|| "rclone command exited unsuccessfully".to_string()),
                });
                Ok(output)
            }
            Err(error) => {
                self.observer.observe(&RcloneEvent {
                    operation: command.operation,
                    status: RcloneEventStatus::Error,
                    description: command.description.clone(),
                    exit_code: None,
                    detail: Some("rclone command could not run".to_string()),
                });
                Err(error)
            }
        }
    }
}

/// Injectable command boundary. Implementations must execute `program` directly, never via a
/// shell. Implementations must enforce the timeout and output limits. The system implementation
/// below does so while always draining and reaping the child.
pub trait RcloneCommandRunner: Send + Sync {
    fn run(&self, command: &RcloneCommand) -> Result<RcloneCommandOutput>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRcloneCommandRunner;

impl RcloneCommandRunner for SystemRcloneCommandRunner {
    fn run(&self, invocation: &RcloneCommand) -> Result<RcloneCommandOutput> {
        let mut command = Command::new(&invocation.program);
        command.args(&invocation.args);
        // `--config` is always present. Removing this variable avoids an accidental
        // environment override while retaining RCLONE_CONFIG_PASS for encrypted configs.
        command.env_remove("RCLONE_CONFIG");
        let additional_environment: Vec<_> = std::env::var_os(RCLONE_CONFIG_PASS_ENV)
            .map(|value| (RCLONE_CONFIG_PASS_ENV, value))
            .into_iter()
            .collect();
        let output = output_with_timeout_limits_allowing(
            &mut command,
            invocation.timeout,
            invocation.stdout_limit_bytes,
            invocation.stderr_limit_bytes,
            &additional_environment,
        )?;
        Ok(RcloneCommandOutput {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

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
        let remote = remote_child(&self.target.remote_root, &relative);
        let parent_relative = relative_parent(&relative).unwrap_or_default();
        let parent = if parent_relative.is_empty() {
            self.target.remote_root.trim_end_matches('/').to_string()
        } else {
            remote_child(&self.target.remote_root, &parent_relative)
        };
        self.remote_exists(&remote, &parent)
    }

    /// Create and remove a unique zero-byte object to prove the selected remote is writable.
    /// The configured external workspace is retained for normal archive transactions.
    pub fn check_writable(&self, probe_id: &str) -> Result<()> {
        if probe_id.is_empty()
            || !probe_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            bail!("rclone write probe id contains unsupported characters");
        }
        self.check_ready()?;
        let staging_root = effective_remote_workspace_root(&self.target);
        self.ensure_remote_directory(&staging_root)?;
        let probe = remote_child(&staging_root, &format!(".write-probe-{probe_id}"));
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

        self.ensure_remote_directory_as(RcloneOperation::Claim, &paths.final_parent)?;
        if self.remote_exists_as(
            RcloneOperation::Claim,
            &paths.final_path,
            &paths.final_parent,
        )? {
            if self
                .read_optional_marker_as(
                    &paths.final_marker,
                    &paths.final_path,
                    RcloneOperation::CompletionMarker,
                )?
                .is_some()
            {
                self.verify_committed(request, &paths)?;
                self.cleanup_staging_best_effort(request, &paths);
                return Ok(self.result(request, &paths, RcloneCommitDisposition::AlreadyCommitted));
            }
            self.require_matching_marker(
                &paths.final_claim,
                &paths.final_path,
                MarkerKind::Claim,
                request,
                &paths,
            )
            .context("partial final destination has no matching qb-manager claim")?;
        }

        self.prepare_staging(request, &paths)?;

        match self.ensure_final_claim(request, &paths)? {
            FinalClaimDisposition::AlreadyCommitted => {
                self.cleanup_staging_best_effort(request, &paths);
                return Ok(self.result(request, &paths, RcloneCommitDisposition::AlreadyCommitted));
            }
            FinalClaimDisposition::Claimed => {}
        }

        self.copy_staging_payload(&paths)?;
        self.check_remote_payload(&paths.staging_path, &paths.final_path)?;
        self.verify_remote_summary_as(
            RcloneOperation::FinalVerify,
            &paths.final_path,
            &request.manifest,
        )?;
        if request.source_path.exists() {
            let source = source_description(request)?;
            self.check_payload_as(RcloneOperation::FinalVerify, &source, &paths.final_path)?;
        }
        self.require_matching_marker(
            &paths.final_claim,
            &paths.final_path,
            MarkerKind::Claim,
            request,
            &paths,
        )?;
        // The completion marker is the final commit mutation. It is never copied from staging,
        // and is written only after the claimed final payload has passed every verification.
        self.upload_and_verify_marker(
            request,
            &paths,
            &paths.final_marker,
            MarkerKind::Completion,
        )?;
        self.cleanup_staging_best_effort(request, &paths);
        Ok(self.result(request, &paths, RcloneCommitDisposition::Committed))
    }

    fn prepare_staging(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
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

        self.ensure_remote_directory(&paths.staging_root)?;
        let staging_exists = self.remote_exists_as(
            RcloneOperation::StagingPrepare,
            &paths.staging_path,
            &paths.staging_root,
        )?;
        let marker = if staging_exists {
            self.read_optional_marker_as(
                &paths.staging_marker,
                &paths.staging_path,
                RcloneOperation::StagingVerify,
            )?
        } else {
            None
        };

        if let Some(marker) = &marker {
            ensure_marker_matches(marker, MarkerKind::Completion, request, paths)?;
        }

        match source.as_ref() {
            Some(source) => {
                // Re-run the idempotent upload even when a matching marker exists. This repairs a
                // job-owned staging tree whose payload became incomplete after its prior check.
                self.upload_payload(source, &paths.staging_path)?;
                self.check_payload(source, &paths.staging_path)?;
            }
            None if marker.is_none() => {
                bail!("local source is missing and remote staging has no completion marker");
            }
            None => {}
        }

        self.verify_remote_summary_as(
            RcloneOperation::StagingVerify,
            &paths.staging_path,
            &request.manifest,
        )?;
        if marker.is_none() {
            self.upload_and_verify_marker_as(
                request,
                paths,
                &paths.staging_marker,
                MarkerKind::Completion,
                RcloneOperation::StagingVerify,
            )?;
        }
        Ok(())
    }

    fn ensure_final_claim(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Result<FinalClaimDisposition> {
        if self.remote_exists_as(
            RcloneOperation::Claim,
            &paths.final_path,
            &paths.final_parent,
        )? {
            if self
                .read_optional_marker_as(
                    &paths.final_marker,
                    &paths.final_path,
                    RcloneOperation::CompletionMarker,
                )?
                .is_some()
            {
                self.verify_committed(request, paths)?;
                return Ok(FinalClaimDisposition::AlreadyCommitted);
            }
            self.require_matching_marker(
                &paths.final_claim,
                &paths.final_path,
                MarkerKind::Claim,
                request,
                paths,
            )
            .context("final destination appeared without a matching qb-manager claim")?;
            return Ok(FinalClaimDisposition::Claimed);
        }

        // `copyto` creates the final parent as needed. Do not `mkdir` first: a crash between an
        // empty-directory creation and claim upload would leave an unowned final path that must be
        // rejected forever. `--immutable` makes concurrent different claims fail closed.
        self.upload_and_verify_marker(request, paths, &paths.final_claim, MarkerKind::Claim)?;

        // If another actor populated the path during the claim race, do not merge into it. A
        // matching claim with zero payload is the ownership proof for a newly-created final.
        self.verify_remote_summary_as(
            RcloneOperation::Claim,
            &paths.final_path,
            &RcloneManifestSnapshot {
                digest_sha256: request.manifest.digest_sha256.clone(),
                file_count: 0,
                total_bytes: 0,
            },
        )?;
        Ok(FinalClaimDisposition::Claimed)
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

    fn upload_payload(&self, source: &SourceDescription, staging: &str) -> Result<()> {
        let (verb, destination) = match source {
            SourceDescription::Directory { .. } => ("copy", staging.to_string()),
            SourceDescription::File { basename, .. } => ("copyto", remote_child(staging, basename)),
        };
        let output = self.run(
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

    fn check_payload(&self, source: &SourceDescription, destination: &str) -> Result<()> {
        self.check_payload_as(RcloneOperation::StagingVerify, source, destination)
    }

    fn check_payload_as(
        &self,
        operation: RcloneOperation,
        source: &SourceDescription,
        destination: &str,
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
        let output = self.run_as(operation, "verify uploaded payload", args, true)?;
        // Keep the exact file list alive until the synchronous child has exited.
        drop(file_list);
        self.require_success("verify uploaded payload", output)
    }

    fn copy_staging_payload(&self, paths: &RemoteTransactionPaths) -> Result<()> {
        let mut args = vec![
            OsString::from("copy"),
            OsString::from(&paths.staging_path),
            OsString::from(&paths.final_path),
        ];
        push_reserved_marker_excludes(&mut args);
        args.push(OsString::from("--immutable"));
        args.push(OsString::from("--size-only"));
        let output = self.run("copy claimed remote payload", args, true)?;
        self.require_success("copy claimed remote payload", output)
    }

    fn check_remote_payload(&self, source: &str, destination: &str) -> Result<()> {
        let mut args = vec![
            OsString::from("check"),
            OsString::from(source),
            OsString::from(destination),
        ];
        push_reserved_marker_excludes(&mut args);
        args.push(OsString::from("--size-only"));
        args.push(OsString::from("--one-way"));
        let output = self.run("verify copied remote payload", args, true)?;
        self.require_success("verify copied remote payload", output)
    }

    fn upload_and_verify_marker(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
        destination: &str,
        kind: MarkerKind,
    ) -> Result<()> {
        let operation = match kind {
            MarkerKind::Claim => RcloneOperation::Claim,
            MarkerKind::Completion => RcloneOperation::CompletionMarker,
        };
        self.upload_and_verify_marker_as(request, paths, destination, kind, operation)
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

    fn require_matching_marker(
        &self,
        marker: &str,
        parent: &str,
        kind: MarkerKind,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Result<()> {
        let operation = match kind {
            MarkerKind::Claim => RcloneOperation::Claim,
            MarkerKind::Completion => RcloneOperation::CompletionMarker,
        };
        self.require_matching_marker_as(marker, parent, kind, request, paths, operation)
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

    fn verify_committed(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Result<()> {
        self.require_matching_marker(
            &paths.final_claim,
            &paths.final_path,
            MarkerKind::Claim,
            request,
            paths,
        )
        .context("final destination has no matching qb-manager claim")?;
        self.require_matching_marker(
            &paths.final_marker,
            &paths.final_path,
            MarkerKind::Completion,
            request,
            paths,
        )
        .context("final destination has no matching qb-manager completion marker")?;
        self.verify_remote_summary(&paths.final_path, &request.manifest)?;

        // The source may already be absent when recovering a crash after the caller deleted it
        // but before the caller persisted the committed state. In that case the immutable marker
        // plus independent remote count/size check is the recovery proof.
        if request.source_path.exists() {
            let source = source_description(request)?;
            self.check_payload_as(RcloneOperation::FinalVerify, &source, &paths.final_path)?;
        }
        Ok(())
    }

    fn verify_remote_summary(&self, remote: &str, expected: &RcloneManifestSnapshot) -> Result<()> {
        self.verify_remote_summary_as(RcloneOperation::FinalVerify, remote, expected)
    }

    fn verify_remote_summary_as(
        &self,
        operation: RcloneOperation,
        remote: &str,
        expected: &RcloneManifestSnapshot,
    ) -> Result<()> {
        let mut args = vec![
            OsString::from("size"),
            OsString::from(remote),
            OsString::from("--json"),
        ];
        push_reserved_marker_excludes(&mut args);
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

    fn cleanup_staging_best_effort(
        &self,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) {
        let exists = match self.remote_exists_as(
            RcloneOperation::StagingCleanup,
            &paths.staging_path,
            &paths.staging_root,
        ) {
            Ok(exists) => exists,
            Err(error) => {
                warn!(
                    library = %self.target.library_id,
                    staging = %paths.staging_path,
                    error = %self.sanitize(&format!("{error:#}")),
                    "could not inspect committed rclone staging; leaving it for later cleanup"
                );
                return;
            }
        };
        if !exists {
            return;
        }
        if let Err(error) = self.require_matching_marker_as(
            &paths.staging_marker,
            &paths.staging_path,
            MarkerKind::Completion,
            request,
            paths,
            RcloneOperation::StagingCleanup,
        ) {
            warn!(
                library = %self.target.library_id,
                staging = %paths.staging_path,
                error = %self.sanitize(&format!("{error:#}")),
                "committed rclone staging is not owned by this job; refusing cleanup"
            );
            return;
        }
        let output = match self.run(
            "remove committed remote staging",
            vec![OsString::from("purge"), OsString::from(&paths.staging_path)],
            false,
        ) {
            Ok(output) => output,
            Err(error) => {
                warn!(
                    library = %self.target.library_id,
                    staging = %paths.staging_path,
                    error = %self.sanitize(&format!("{error:#}")),
                    "could not remove committed rclone staging; final archive remains valid"
                );
                return;
            }
        };
        if let Err(error) = self.require_success("remove committed remote staging", output) {
            warn!(
                library = %self.target.library_id,
                staging = %paths.staging_path,
                error = %self.sanitize(&format!("{error:#}")),
                "could not remove committed rclone staging; final archive remains valid"
            );
        }
    }

    fn ensure_remote_directory(&self, remote: &str) -> Result<()> {
        self.ensure_remote_directory_as(RcloneOperation::StagingPrepare, remote)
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
    fn remote_exists(&self, remote: &str, known_parent: &str) -> Result<bool> {
        self.remote_exists_as(RcloneOperation::Probe, remote, known_parent)
    }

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
        mut args: Vec<OsString>,
        include_low_io_limits: bool,
    ) -> Result<RcloneCommandOutput> {
        args.push(OsString::from("--config"));
        args.push(self.target.rclone_config.as_os_str().to_os_string());
        args.push(OsString::from("--log-level"));
        args.push(OsString::from("ERROR"));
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
            stdout_limit_bytes: MAX_RCLONE_STDOUT_BYTES,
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

fn inferred_rclone_operation(description: &str) -> RcloneOperation {
    match description {
        "probe remote root"
        | "probe remote path"
        | "probe remote parent"
        | "create remote write probe"
        | "remove remote write probe" => RcloneOperation::Probe,
        "create remote directory" => RcloneOperation::StagingPrepare,
        "upload payload" => RcloneOperation::StagingUpload,
        "verify uploaded payload" => RcloneOperation::StagingVerify,
        "upload archive claim marker" => RcloneOperation::Claim,
        "copy claimed remote payload" => RcloneOperation::FinalCopy,
        "verify copied remote payload"
        | "verify remote manifest summary"
        | "read archive marker" => RcloneOperation::FinalVerify,
        "upload archive completion marker" => RcloneOperation::CompletionMarker,
        "remove committed remote staging" => RcloneOperation::StagingCleanup,
        _ => RcloneOperation::Command,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MarkerKind {
    Claim,
    Completion,
}

impl MarkerKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Claim => "archive claim marker",
            Self::Completion => "archive completion marker",
        }
    }

    const fn file_stem(self) -> &'static str {
        match self {
            Self::Claim => "claim-marker",
            Self::Completion => "completion-marker",
        }
    }
}

#[derive(Debug)]
enum FinalClaimDisposition {
    Claimed,
    AlreadyCommitted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompletionMarker {
    version: u8,
    kind: MarkerKind,
    job_id: String,
    manifest_digest_sha256: String,
    manifest_file_count: u64,
    manifest_total_bytes: u64,
    source_cleanup_sha256: String,
    final_relative_path: String,
}

impl CompletionMarker {
    fn new(
        kind: MarkerKind,
        request: &RcloneArchiveRequest,
        paths: &RemoteTransactionPaths,
    ) -> Self {
        Self {
            version: MARKER_VERSION,
            kind,
            job_id: request.job_id.clone(),
            manifest_digest_sha256: request.manifest.digest_sha256.to_ascii_lowercase(),
            manifest_file_count: request.manifest.file_count,
            manifest_total_bytes: request.manifest.total_bytes,
            source_cleanup_sha256: request.source_cleanup_sha256.to_ascii_lowercase(),
            final_relative_path: paths.final_relative.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RemoteSize {
    count: u64,
    bytes: u64,
}

struct RemoteTransactionPaths {
    final_relative: String,
    final_path: String,
    final_parent: String,
    final_claim: String,
    final_marker: String,
    staging_root: String,
    staging_path: String,
    staging_marker: String,
}

impl RemoteTransactionPaths {
    fn new(target: &RcloneTargetSnapshot, request: &RcloneArchiveRequest) -> Result<Self> {
        let final_relative = normalize_relative_remote_path(&request.final_relative_path)?;
        let final_path = remote_child(&target.remote_root, &final_relative);
        let final_parent_relative = relative_parent(&final_relative).unwrap_or_default();
        let final_parent = if final_parent_relative.is_empty() {
            target.remote_root.trim_end_matches('/').to_string()
        } else {
            remote_child(&target.remote_root, &final_parent_relative)
        };
        let final_claim = remote_child(&final_path, CLAIM_MARKER);
        let final_marker = remote_child(&final_path, COMPLETION_MARKER);
        let staging_root = effective_remote_workspace_root(target);
        let staging_key = staging_key(target, request, &final_relative);
        let staging_path = remote_child(&staging_root, &staging_key);
        let staging_marker = remote_child(&staging_path, COMPLETION_MARKER);
        Ok(Self {
            final_relative,
            final_path,
            final_parent,
            final_claim,
            final_marker,
            staging_root,
            staging_path,
            staging_marker,
        })
    }
}

enum SourceDescription {
    File {
        path: PathBuf,
        parent: PathBuf,
        basename: String,
    },
    Directory {
        path: PathBuf,
    },
}

impl SourceDescription {
    fn path(&self) -> &Path {
        match self {
            Self::File { path, .. } | Self::Directory { path } => path,
        }
    }
}

/// Validate source-root names that are reserved for rclone transaction markers. This is exposed
/// so the planner can reject an incompatible torrent before qBittorrent is detached.
pub fn validate_rclone_archive_source_names(source_path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source_path)
        .with_context(|| format!("inspect archive source {}", source_path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("archive source may not be a symbolic link");
    }
    if metadata.is_file() {
        let basename = source_path
            .file_name()
            .and_then(|value| value.to_str())
            .context("single-file archive source has no UTF-8 basename")?;
        if basename.chars().any(char::is_control) {
            bail!("single-file archive source basename contains a control character");
        }
        if matches!(basename, CLAIM_MARKER | COMPLETION_MARKER) {
            bail!("archive source filename conflicts with a reserved archive marker");
        }
        return Ok(());
    }
    if metadata.is_dir() {
        for marker in [CLAIM_MARKER, COMPLETION_MARKER] {
            match fs::symlink_metadata(source_path.join(marker)) {
                Ok(_) => bail!("archive source contains a reserved archive marker at its root"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "inspect reserved archive marker in {}",
                            source_path.display()
                        )
                    })
                }
            }
        }
        return Ok(());
    }
    bail!("archive source must be a regular file or directory")
}

fn source_description(request: &RcloneArchiveRequest) -> Result<SourceDescription> {
    validate_rclone_archive_source_names(&request.source_path)?;
    let metadata = fs::symlink_metadata(&request.source_path)
        .with_context(|| format!("inspect archive source {}", request.source_path.display()))?;
    if metadata.is_file() {
        let basename = request
            .source_path
            .file_name()
            .and_then(|value| value.to_str())
            .context("single-file archive source has no UTF-8 basename")?
            .to_string();
        if request.manifest.file_count != 1 || request.manifest.total_bytes != metadata.len() {
            bail!("single-file source differs from its immutable manifest summary");
        }
        return Ok(SourceDescription::File {
            path: request.source_path.clone(),
            parent: request
                .source_path
                .parent()
                .context("single-file archive source has no parent")?
                .to_path_buf(),
            basename,
        });
    }
    if metadata.is_dir() {
        return Ok(SourceDescription::Directory {
            path: request.source_path.clone(),
        });
    }
    bail!("archive source must be a regular file or directory")
}

fn ensure_marker_matches(
    actual: &CompletionMarker,
    kind: MarkerKind,
    request: &RcloneArchiveRequest,
    paths: &RemoteTransactionPaths,
) -> Result<()> {
    let expected = CompletionMarker::new(kind, request, paths);
    if actual != &expected {
        bail!("remote archive marker belongs to a different archive transaction");
    }
    Ok(())
}

struct TemporaryInput {
    path: PathBuf,
}

impl TemporaryInput {
    fn create(kind: &str, contents: &[u8]) -> Result<Self> {
        let directory = std::env::temp_dir();
        for _ in 0..8 {
            let path = directory.join(format!(
                ".qb-manager-{kind}-{}-{}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(contents).and_then(|_| file.sync_all()) {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(error).context("write temporary rclone input");
                    }
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("create temporary rclone input"),
            }
        }
        bail!("could not allocate a unique temporary rclone input")
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryInput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Verify the configured path against the current process mount namespace.
pub fn verify_live_rclone_mount(path: &Path) -> Result<VerifiedRcloneMount> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("inspect configured rclone mount {}", path.display()))?;
    if !metadata.is_dir() {
        bail!("configured rclone mount is not a directory");
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("canonicalize configured rclone mount {}", path.display()))?;
    let mountinfo = fs::read_to_string(MOUNTINFO_PATH).context("read /proc/self/mountinfo")?;
    verify_rclone_mount_from_mountinfo(&canonical, &mountinfo)
}

/// Pure mountinfo parser used by diagnostics and unit tests.
pub fn verify_rclone_mount_from_mountinfo(
    checked_path: &Path,
    mountinfo: &str,
) -> Result<VerifiedRcloneMount> {
    if !checked_path.is_absolute() {
        bail!("rclone mount check path must be absolute");
    }
    let mut best: Option<PathBuf> = None;
    for line in mountinfo.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let separator = fields
            .iter()
            .position(|field| *field == "-")
            .context("malformed /proc/self/mountinfo entry")?;
        if separator < 6 || fields.len() <= separator + 2 {
            bail!("malformed /proc/self/mountinfo entry");
        }
        if fields[separator + 1] != RCLONE_FS_TYPE {
            continue;
        }
        let mount_point = decode_mountinfo_path(fields[4])?;
        if checked_path.starts_with(&mount_point)
            && best.as_ref().is_none_or(|current| {
                mount_point.components().count() > current.components().count()
            })
        {
            best = Some(mount_point);
        }
    }
    let mount_point = best.with_context(|| {
        format!(
            "{} is not under a live fuse.rclone mount in this process namespace",
            checked_path.display()
        )
    })?;
    Ok(VerifiedRcloneMount {
        checked_path: checked_path.to_path_buf(),
        mount_point,
        fs_type: RCLONE_FS_TYPE.to_string(),
    })
}

fn decode_mountinfo_path(value: &str) -> Result<PathBuf> {
    let input = value.as_bytes();
    let mut decoded = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'\\' {
            if index + 3 >= input.len()
                || !input[index + 1..=index + 3]
                    .iter()
                    .all(|byte| matches!(byte, b'0'..=b'7'))
            {
                bail!("invalid mountinfo path escape");
            }
            let byte = (input[index + 1] - b'0') * 64
                + (input[index + 2] - b'0') * 8
                + (input[index + 3] - b'0');
            decoded.push(byte);
            index += 4;
        } else {
            decoded.push(input[index]);
            index += 1;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let decoded = String::from_utf8(decoded).context("mountinfo path is not UTF-8")?;
        Ok(PathBuf::from(decoded))
    }
}

fn validate_target(target: &RcloneTargetSnapshot) -> Result<()> {
    if target.library_id.trim().is_empty() {
        bail!("rclone library id may not be empty");
    }
    if !target.mount_path.is_absolute() {
        bail!("rclone mount path must be absolute");
    }
    if target.rclone_binary.as_os_str().is_empty() {
        bail!("rclone binary may not be empty");
    }
    if target.rclone_config.as_os_str().is_empty() {
        bail!("rclone config path may not be empty");
    }
    let (remote_name, remote_path) = validate_named_remote(&target.remote_root, "remote root")?;
    // Empty is accepted only for recovery of layout-v1 job snapshots. New catalog-v2 libraries
    // always persist an explicit external remote workspace.
    if target.remote_workspace_root.is_empty() {
        return Ok(());
    }
    let (workspace_name, workspace_path) =
        validate_named_remote(&target.remote_workspace_root, "remote workspace root")?;
    if remote_name != workspace_name {
        bail!("rclone remote workspace must use the same named remote as the media root");
    }
    let remote_path = Path::new(remote_path);
    let workspace_path = Path::new(workspace_path);
    if remote_path == workspace_path
        || remote_path.starts_with(workspace_path)
        || workspace_path.starts_with(remote_path)
    {
        bail!("rclone remote workspace must not overlap the media root");
    }
    Ok(())
}

fn effective_remote_workspace_root(target: &RcloneTargetSnapshot) -> String {
    if target.remote_workspace_root.is_empty() {
        remote_child(&target.remote_root, STAGING_DIRECTORY)
    } else {
        target
            .remote_workspace_root
            .trim_end_matches('/')
            .to_string()
    }
}

fn validate_named_remote<'a>(value: &'a str, label: &str) -> Result<(&'a str, &'a str)> {
    let (remote_name, path) = value
        .split_once(':')
        .with_context(|| format!("rclone {label} must be a named remote such as Google:media"))?;
    let mut remote_name_bytes = remote_name.bytes();
    if !remote_name_bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        || !remote_name_bytes
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!("rclone remote root must use a safe named remote");
    }
    if value.chars().any(char::is_control) {
        bail!("rclone {label} contains a control character");
    }
    if path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|component| matches!(component, "." | ".."))
    {
        bail!("rclone {label} contains an unsafe path");
    }
    Ok((remote_name, path))
}

fn validate_options(options: &RcloneArchiveOptions) -> Result<()> {
    if options.transfers == 0
        || options.checkers == 0
        || options.multi_thread_streams == 0
        || options.command_timeout_secs == 0
    {
        bail!("rclone concurrency and timeout options must be greater than zero");
    }
    Ok(())
}

fn validate_request(request: &RcloneArchiveRequest) -> Result<()> {
    if request.job_id.is_empty()
        || request.job_id.len() > 128
        || !request
            .job_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        bail!("archive job id contains unsupported characters");
    }
    if request.manifest.digest_sha256.len() != 64
        || !request
            .manifest
            .digest_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("manifest digest must be a 64-character SHA-256 hex digest");
    }
    if request.manifest.file_count == 0 {
        bail!("archive manifest may not be empty");
    }
    if request.source_cleanup_sha256.len() != 64
        || !request
            .source_cleanup_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("source cleanup digest must be a 64-character SHA-256 hex digest");
    }
    if !request.source_path.is_absolute() {
        bail!("archive source path must be absolute");
    }
    normalize_relative_remote_path(&request.final_relative_path)?;
    Ok(())
}

fn normalize_relative_remote_path(path: &Path) -> Result<String> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        bail!("final remote path must be a non-empty relative path");
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => {
                let value = value.to_str().context("final remote path must be UTF-8")?;
                if value.chars().any(char::is_control) {
                    bail!("final remote path contains a control character");
                }
                parts.push(value);
            }
            _ => bail!("final remote path contains an unsafe component"),
        }
    }
    if parts.is_empty() || parts[0] == STAGING_DIRECTORY {
        bail!("final remote path conflicts with qb-manager's staging namespace");
    }
    Ok(parts.join("/"))
}

fn relative_parent(relative: &str) -> Option<String> {
    relative
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
}

fn remote_child(parent: &str, child: &str) -> String {
    if parent.ends_with(':') || parent.ends_with('/') {
        format!("{parent}{child}")
    } else {
        format!("{parent}/{child}")
    }
}

fn push_reserved_marker_excludes(args: &mut Vec<OsString>) {
    for marker in [CLAIM_MARKER, COMPLETION_MARKER] {
        args.push(OsString::from("--exclude"));
        args.push(OsString::from(format!("/{marker}")));
    }
}

fn remote_parent(remote: &str) -> Option<String> {
    let colon = remote.find(':')?;
    let slash = remote.rfind('/')?;
    if slash <= colon {
        return Some(remote[..=colon].to_string());
    }
    Some(remote[..slash].to_string())
}

fn staging_key(
    target: &RcloneTargetSnapshot,
    request: &RcloneArchiveRequest,
    final_relative: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(target.library_id.as_bytes());
    hasher.update([0]);
    hasher.update(request.job_id.as_bytes());
    hasher.update([0]);
    hasher.update(
        request
            .manifest
            .digest_sha256
            .to_ascii_lowercase()
            .as_bytes(),
    );
    hasher.update([0]);
    hasher.update(
        request
            .source_cleanup_sha256
            .to_ascii_lowercase()
            .as_bytes(),
    );
    hasher.update([0]);
    hasher.update(final_relative.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sanitize_diagnostic(value: &str, known_values: &[&str]) -> String {
    let mut sanitized = value.to_string();
    for secret in known_values
        .iter()
        .copied()
        .filter(|value| !value.is_empty())
    {
        sanitized = sanitized.replace(secret, "<redacted>");
    }
    let sensitive = sensitive_value_regex();
    sanitized = sensitive
        .replace_all(&sanitized, "$1$2<redacted>")
        .into_owned();
    sanitized = bearer_regex()
        .replace_all(&sanitized, "Bearer <redacted>")
        .into_owned();
    sanitized = url_userinfo_regex()
        .replace_all(&sanitized, "://<redacted>@")
        .into_owned();
    let mut bytes = sanitized.into_bytes();
    if bytes.len() > MAX_DIAGNOSTIC_BYTES {
        bytes.truncate(MAX_DIAGNOSTIC_BYTES);
        while std::str::from_utf8(&bytes).is_err() {
            bytes.pop();
        }
        bytes.extend_from_slice(b"...[truncated]");
    }
    String::from_utf8(bytes).unwrap_or_else(|_| "invalid diagnostic output".to_string())
}

fn sensitive_value_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)\b(token|password|passwd|secret|api[_-]?key|authorization|credential)\b(\s*[:=]\s*)([^\s,;]+)",
        )
        .expect("valid sensitive-value regex")
    })
}

fn bearer_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").expect("valid bearer regex")
    })
}

fn url_userinfo_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"://[^/@\s]+@").expect("valid URL userinfo regex"))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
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
            operation: RcloneOperation::FinalCopy,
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
            .all(|event| event.operation == RcloneOperation::FinalCopy));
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
        for marker in [CLAIM_MARKER, COMPLETION_MARKER] {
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
    fn completed_claim_and_marker_recover_even_after_local_source_is_gone() {
        let request = request(PathBuf::from("/already/deleted"));
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let claim = marker_bytes(MarkerKind::Claim, &request, &paths);
        let completion = marker_bytes(MarkerKind::Completion, &request, &paths);
        let size = size_bytes(request.manifest.file_count, request.manifest.total_bytes);
        let runner = QueueRunner::new(vec![
            success(Vec::new()), // create final parent
            success(Vec::new()), // final stat
            success(Vec::new()), // initial completion marker stat
            success(completion.clone()),
            success(Vec::new()), // claim stat during committed verification
            success(claim),
            success(Vec::new()), // completion stat during committed verification
            success(completion),
            success(size),
            missing(),           // staging stat during best-effort cleanup
            success(Vec::new()), // staging parent exists
        ]);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let result = backend.archive_after_mount_verified(&request).unwrap();
        assert_eq!(
            result.disposition,
            RcloneCommitDisposition::AlreadyCommitted
        );
        assert!(result.source_may_be_deleted);
        assert!(backend.runner.outputs.lock().unwrap().is_empty());
    }

    #[test]
    fn matching_staging_marker_is_repaired_then_claimed_copied_and_completed_last() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.mkv"), b"1234").unwrap();
        fs::write(root.path().join("two.srt"), b"123456").unwrap();
        let mut request = request(root.path().to_path_buf());
        request.manifest.file_count = 2;
        request.manifest.total_bytes = 10;
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let completion = marker_bytes(MarkerKind::Completion, &request, &paths);
        let claim = marker_bytes(MarkerKind::Claim, &request, &paths);
        let size = size_bytes(2, 10);
        let runner = QueueRunner::new(vec![
            success(Vec::new()), // create final parent
            missing(),           // final stat
            success(Vec::new()), // final parent stat: final is absent
            success(Vec::new()), // create staging root
            success(Vec::new()), // staging stat: reusable staging exists
            success(Vec::new()), // staging marker stat
            success(completion.clone()),
            success(Vec::new()), // repair/re-upload source into staging
            success(Vec::new()), // check source against staging
            success(size.clone()),
            missing(),           // second final stat
            success(Vec::new()), // final parent stat
            success(Vec::new()), // upload claim marker
            success(Vec::new()), // claim stat after upload
            success(claim.clone()),
            success(size_bytes(0, 0)), // newly claimed final is empty
            success(Vec::new()),       // remote staging -> final copy
            success(Vec::new()),       // check staging against final
            success(size),
            success(Vec::new()), // check source against final
            success(Vec::new()), // final claim stat before completion
            success(claim),
            success(Vec::new()), // upload final completion marker
            success(Vec::new()), // final completion marker stat
            success(completion),
            success(Vec::new()), // staging exists for best-effort cleanup
            success(Vec::new()), // staging completion marker still exists
            success(marker_bytes(MarkerKind::Completion, &request, &paths)),
            success(Vec::new()), // purge staging
        ]);
        let events = Mutex::new(Vec::new());
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap()
                .with_observer(|event: &RcloneEvent| {
                    events.lock().unwrap().push(event.clone());
                });

        let result = backend.archive_after_mount_verified(&request).unwrap();
        assert_eq!(result.disposition, RcloneCommitDisposition::Committed);
        assert!(backend.runner.inner().outputs.lock().unwrap().is_empty());
        assert!(root.path().join("one.mkv").is_file());
        assert!(root.path().join("two.srt").is_file());
        let commands = backend.runner.inner().commands.lock().unwrap();
        assert!(!commands
            .iter()
            .any(|command| command.args.first().and_then(|arg| arg.to_str()) == Some("moveto")));

        let uploads_to_staging = commands
            .iter()
            .filter(|command| {
                let args = string_args(command);
                matches!(args.first().map(String::as_str), Some("copy" | "copyto"))
                    && args.get(2).is_some_and(|arg| arg == &paths.staging_path)
            })
            .count();
        assert_eq!(
            uploads_to_staging, 1,
            "matching staging marker must be repaired"
        );

        let remote_copy = commands
            .iter()
            .find(|command| {
                let args = string_args(command);
                args.first().is_some_and(|arg| arg == "copy")
                    && args.get(1).is_some_and(|arg| arg == &paths.staging_path)
                    && args.get(2).is_some_and(|arg| arg == &paths.final_path)
            })
            .expect("remote staging payload copy");
        let remote_copy_args = string_args(remote_copy);
        assert!(remote_copy_args
            .windows(2)
            .any(|pair| pair == ["--exclude", "/.qb-manager-claim.json"]));
        assert!(remote_copy_args
            .windows(2)
            .any(|pair| pair == ["--exclude", "/.qb-manager-complete.json"]));

        let completion_upload = commands
            .iter()
            .position(|command| {
                let args = string_args(command);
                args.first().is_some_and(|arg| arg == "copyto")
                    && args.get(2).is_some_and(|arg| arg == &paths.final_marker)
            })
            .expect("final completion marker upload");
        assert!(commands[..completion_upload].iter().any(|command| {
            let args = string_args(command);
            args.first().is_some_and(|arg| arg == "check")
                && args.get(1).is_some_and(|arg| arg == &paths.staging_path)
                && args.get(2).is_some_and(|arg| arg == &paths.final_path)
        }));
        assert!(!commands[completion_upload + 1..].iter().any(|command| {
            matches!(
                command.args.first().and_then(|arg| arg.to_str()),
                Some("copy" | "copyto")
            )
        }));

        let events = events.lock().unwrap();
        for command in commands.iter() {
            let lifecycle = events
                .iter()
                .filter(|event| {
                    event.operation == command.operation && event.description == command.description
                })
                .map(|event| event.status)
                .collect::<Vec<_>>();
            assert!(lifecycle.contains(&RcloneEventStatus::Running));
            assert!(lifecycle.contains(&RcloneEventStatus::Completed));
        }
        let operations = events
            .iter()
            .map(|event| event.operation)
            .collect::<std::collections::HashSet<_>>();
        for operation in [
            RcloneOperation::StagingPrepare,
            RcloneOperation::StagingUpload,
            RcloneOperation::StagingVerify,
            RcloneOperation::Claim,
            RcloneOperation::FinalCopy,
            RcloneOperation::FinalVerify,
            RcloneOperation::CompletionMarker,
            RcloneOperation::StagingCleanup,
        ] {
            assert!(operations.contains(&operation), "missing {operation:?}");
        }
    }

    #[test]
    fn partial_final_with_matching_claim_is_retryable() {
        let request = request(PathBuf::from("/downloads/example"));
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let claim = marker_bytes(MarkerKind::Claim, &request, &paths);
        let runner = QueueRunner::new(vec![
            success(Vec::new()), // final exists
            missing(),           // completion marker is absent
            success(Vec::new()), // final exists as marker parent
            success(Vec::new()), // claim exists
            success(claim),
        ]);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let disposition = backend.ensure_final_claim(&request, &paths).unwrap();
        assert!(matches!(disposition, FinalClaimDisposition::Claimed));
        assert!(backend.runner.outputs.lock().unwrap().is_empty());
    }

    #[test]
    fn partial_final_without_claim_fails_closed_before_any_copy() {
        let request = request(PathBuf::from("/downloads/example"));
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = QueueRunner::new(vec![
            success(Vec::new()), // final exists
            missing(),           // completion marker is absent
            success(Vec::new()), // final exists as marker parent
            missing(),           // claim is absent
            success(Vec::new()), // final exists as claim parent
        ]);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend.ensure_final_claim(&request, &paths).unwrap_err();
        assert!(format!("{error:#}").contains("matching qb-manager claim"));
        let commands = backend.runner.commands.lock().unwrap();
        assert!(!commands.iter().any(|command| {
            matches!(
                command.args.first().and_then(|arg| arg.to_str()),
                Some("copy" | "copyto")
            )
        }));
    }

    #[test]
    fn competing_claim_race_is_detected_before_payload_copy() {
        let archive_request = request(PathBuf::from("/downloads/example"));
        let paths = RemoteTransactionPaths::new(&target(), &archive_request).unwrap();
        let mut competing_request = request(PathBuf::from("/downloads/other"));
        competing_request.job_id = "other-job".to_string();
        let competing = marker_bytes(MarkerKind::Claim, &competing_request, &paths);
        let runner = QueueRunner::new(vec![
            missing(),           // final is initially absent
            success(Vec::new()), // final parent exists
            success(Vec::new()), // claim copy raced with another writer
            success(Vec::new()), // claim path exists after copy
            success(competing),
        ]);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        let error = backend
            .ensure_final_claim(&archive_request, &paths)
            .unwrap_err();
        assert!(format!("{error:#}").contains("different archive transaction"));
        let commands = backend.runner.commands.lock().unwrap();
        assert_eq!(
            commands
                .iter()
                .filter(
                    |command| command.args.first().and_then(|arg| arg.to_str()) == Some("copyto")
                )
                .count(),
            1
        );
        assert!(!commands
            .iter()
            .any(|command| command.args.first().and_then(|arg| arg.to_str()) == Some("copy")));
    }

    #[test]
    fn markers_and_staging_bind_the_captured_source_identity() {
        let original = request(PathBuf::from("/downloads/example"));
        let original_paths = RemoteTransactionPaths::new(&target(), &original).unwrap();
        let claim = CompletionMarker::new(MarkerKind::Claim, &original, &original_paths);

        // The payload layout is deliberately identical. Only the stable cleanup capture (root
        // and per-path identities) differs, so neither a claim nor staging may be reused.
        let mut replaced_source = original.clone();
        replaced_source.source_cleanup_sha256 = "c".repeat(64);
        let replaced_paths = RemoteTransactionPaths::new(&target(), &replaced_source).unwrap();

        assert_eq!(original.manifest, replaced_source.manifest);
        assert_ne!(original_paths.staging_path, replaced_paths.staging_path);
        let error =
            ensure_marker_matches(&claim, MarkerKind::Claim, &replaced_source, &original_paths)
                .unwrap_err();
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
    fn best_effort_cleanup_never_purges_unclaimed_staging() {
        let request = request(PathBuf::from("/already/deleted"));
        let paths = RemoteTransactionPaths::new(&target(), &request).unwrap();
        let runner = QueueRunner::new(vec![
            success(Vec::new()), // staging exists
            missing(),           // staging marker is missing
            success(Vec::new()), // staging is the marker parent
        ]);
        let backend =
            RcloneArchiveBackend::with_runner(target(), RcloneArchiveOptions::default(), runner)
                .unwrap();

        backend.cleanup_staging_best_effort(&request, &paths);

        assert!(backend.runner.outputs.lock().unwrap().is_empty());
        assert!(!backend
            .runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| command.args.first().and_then(|arg| arg.to_str()) == Some("purge")));
    }

    #[test]
    fn destination_path_and_staging_key_are_stable_and_safe() {
        let base_request = request(PathBuf::from("/downloads/example"));
        let first = RemoteTransactionPaths::new(&target(), &base_request).unwrap();
        let second = RemoteTransactionPaths::new(&target(), &base_request).unwrap();
        assert_eq!(first.staging_path, second.staging_path);
        assert!(first
            .staging_path
            .starts_with("Google:qb-manager-archive/cloud-google/"));
        assert_eq!(first.final_path, "Google:media/Movies/Example");

        let mut unsafe_request = request(PathBuf::from("/downloads/example"));
        unsafe_request.final_relative_path = PathBuf::from("../escape");
        assert!(validate_request(&unsafe_request).is_err());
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
    fn target_requires_external_workspace_on_the_same_named_remote() {
        let mut different_remote = target();
        different_remote.remote_workspace_root = "Other:qb-manager-archive".to_string();
        assert!(validate_target(&different_remote).is_err());

        let mut nested = target();
        nested.remote_workspace_root = "Google:media/.workspace".to_string();
        assert!(validate_target(&nested).is_err());
    }
}
