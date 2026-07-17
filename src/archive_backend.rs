//! Transactional rclone archive backend.
//!
//! The backend deliberately does not remove the local source and does not manage the
//! rclone mount. A successful return is the caller's durable proof that the remote
//! destination was committed and verified; only the caller may then delete the source.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::command::{output_with_timeout_limits_allowing, RCLONE_CONFIG_PASS_ENV};

const MOUNTINFO_PATH: &str = "/proc/self/mountinfo";
const RCLONE_FS_TYPE: &str = "fuse.rclone";
const INCOMPLETE_SUFFIX: &str = ".incomplete";
const IGNORE_MARKER: &str = ".ignore";
const CLAIM_MARKER: &str = ".qb-manager-claim.json";
const COMPLETION_MARKER: &str = ".qb-manager-complete.json";
const PUBLISH_MARKER: &str = ".qb-manager-publish.json";
const MARKER_VERSION: u8 = 3;
const MAX_DIAGNOSTIC_BYTES: usize = 4 * 1024;
const MAX_MARKER_BYTES: usize = 64 * 1024;
const MARKER_READ_BYTES: usize = MAX_MARKER_BYTES + 1;
const MAX_RCLONE_STDOUT_BYTES: usize = MARKER_READ_BYTES;
const MAX_DIRECTORY_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_RCLONE_STDERR_BYTES: usize = 64 * 1024;
const NATIVE_DIR_MOVE_SUCCESS: &str = "Server side directory move succeeded";
const DIR_MOVE_FALLBACK_FAILED: &str = "Server side directory move failed - fallback to file moves";
const DIR_MOVE_FALLBACK_CANT: &str = "Can't DirMove - falling back to file moves";

/// A fail-closed archive result that requires an operator to inspect the remote final and
/// incomplete paths. Callers should park the durable job instead of scheduling an automatic
/// retry, because a file-move fallback may already have materialized the final directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcloneArchiveNeedsAttention {
    detail: String,
}

impl RcloneArchiveNeedsAttention {
    pub fn detail(&self) -> &str {
        &self.detail
    }

    fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

impl fmt::Display for RcloneArchiveNeedsAttention {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "rclone archive requires operator attention: {}",
            self.detail
        )
    }
}

impl std::error::Error for RcloneArchiveNeedsAttention {}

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
    /// Compatibility-only field retained so pre-v2 job snapshots remain deserializable.
    /// New transactions never read or write this remote workspace.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RclonePublishProtocol {
    CopyMarkerV1,
    IncompleteRenameV2,
}

/// One archive transaction. `final_relative_path` always names a destination directory.
/// A single-file source is placed inside that directory using its original basename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RcloneArchiveRequest {
    pub publish_protocol: RclonePublishProtocol,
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
    IncompletePrepare,
    IncompleteUpload,
    IncompleteVerify,
    PublishRename,
    FinalVerify,
    Activate,
    Command,
}

impl RcloneOperation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "rclone_probe",
            Self::IncompletePrepare => "rclone_incomplete_prepare",
            Self::IncompleteUpload => "rclone_incomplete_upload",
            Self::IncompleteVerify => "rclone_incomplete_verify",
            Self::PublishRename => "rclone_publish_rename",
            Self::FinalVerify => "rclone_final_verify",
            Self::Activate => "rclone_activate",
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

fn inferred_rclone_operation(description: &str) -> RcloneOperation {
    match description {
        "probe remote root"
        | "probe remote path"
        | "probe remote parent"
        | "create remote write probe"
        | "remove remote write probe" => RcloneOperation::Probe,
        "create remote directory" => RcloneOperation::IncompletePrepare,
        "upload payload" => RcloneOperation::IncompleteUpload,
        "verify uploaded payload" | "verify remote manifest summary" | "read archive marker" => {
            RcloneOperation::FinalVerify
        }
        _ => RcloneOperation::Command,
    }
}

fn needs_attention(detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(RcloneArchiveNeedsAttention::new(detail))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DirectoryMoveEvidence {
    native_success: bool,
    fallback: bool,
}

fn directory_move_evidence(output: &RcloneCommandOutput) -> DirectoryMoveEvidence {
    let mut evidence = DirectoryMoveEvidence::default();
    for bytes in [&output.stdout, &output.stderr] {
        for line in bytes.split(|byte| *byte == b'\n') {
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                continue;
            };
            let Some(message) = value.get("msg").and_then(serde_json::Value::as_str) else {
                continue;
            };
            evidence.native_success |= message == NATIVE_DIR_MOVE_SUCCESS;
            let normalized = message.to_ascii_lowercase();
            evidence.fallback |= normalized
                .contains(&DIR_MOVE_FALLBACK_FAILED.to_ascii_lowercase())
                || normalized.contains(&DIR_MOVE_FALLBACK_CANT.to_ascii_lowercase())
                || normalized.contains("fallback to file moves")
                || normalized.contains("falling back to file moves");
        }
    }
    evidence
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MarkerKind {
    Claim,
    Completion,
    Publish,
}

impl MarkerKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Claim => "archive claim marker",
            Self::Completion => "archive completion marker",
            Self::Publish => "archive native publish proof",
        }
    }

    const fn file_stem(self) -> &'static str {
        match self {
            Self::Claim => "claim-marker",
            Self::Completion => "completion-marker",
            Self::Publish => "publish-marker",
        }
    }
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RemoteListEntry {
    name: String,
    is_dir: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RemoteObjectStat {
    size: i64,
    is_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransactionPathState {
    Absent,
    IncompleteOnly,
    FinalOnly,
    Conflicted,
}

struct RemoteTransactionPaths {
    final_relative: String,
    final_path: String,
    final_parent: String,
    final_leaf: String,
    final_claim: String,
    final_marker: String,
    final_publish: String,
    final_ignore: String,
    incomplete_path: String,
    incomplete_leaf: String,
    incomplete_claim: String,
    incomplete_marker: String,
    incomplete_ignore: String,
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
        let final_leaf = final_relative
            .rsplit_once('/')
            .map_or(final_relative.as_str(), |(_, leaf)| leaf)
            .to_string();
        let incomplete_leaf = format!("{final_leaf}{INCOMPLETE_SUFFIX}");
        let incomplete_path = remote_child(&final_parent, &incomplete_leaf);
        let final_claim = remote_child(&final_path, CLAIM_MARKER);
        let final_marker = remote_child(&final_path, COMPLETION_MARKER);
        let final_publish = remote_child(&final_path, PUBLISH_MARKER);
        let final_ignore = remote_child(&final_path, IGNORE_MARKER);
        let incomplete_claim = remote_child(&incomplete_path, CLAIM_MARKER);
        let incomplete_marker = remote_child(&incomplete_path, COMPLETION_MARKER);
        let incomplete_ignore = remote_child(&incomplete_path, IGNORE_MARKER);
        Ok(Self {
            final_relative,
            final_path,
            final_parent,
            final_leaf,
            final_claim,
            final_marker,
            final_publish,
            final_ignore,
            incomplete_path,
            incomplete_leaf,
            incomplete_claim,
            incomplete_marker,
            incomplete_ignore,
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
        if is_reserved_marker_name(basename) {
            bail!("archive source filename conflicts with a reserved archive marker");
        }
        return Ok(());
    }
    if metadata.is_dir() {
        for marker in [
            IGNORE_MARKER,
            CLAIM_MARKER,
            COMPLETION_MARKER,
            PUBLISH_MARKER,
        ] {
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
    validate_named_remote(&target.remote_root, "remote root")?;
    Ok(())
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

fn named_remote_name(value: &str) -> Option<&str> {
    value.split_once(':').map(|(name, _)| name)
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
    let leaf = parts
        .last()
        .context("final remote path must contain a normal component")?;
    if leaf.to_ascii_lowercase().ends_with(INCOMPLETE_SUFFIX) || is_reserved_marker_name(leaf) {
        bail!("final remote path conflicts with qb-manager's incomplete publish protocol");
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

fn is_reserved_marker_name(value: &str) -> bool {
    [
        IGNORE_MARKER,
        CLAIM_MARKER,
        COMPLETION_MARKER,
        PUBLISH_MARKER,
    ]
    .into_iter()
    .any(|marker| value.eq_ignore_ascii_case(marker))
}

fn push_reserved_marker_excludes(
    args: &mut Vec<OsString>,
    publish_protocol: RclonePublishProtocol,
) {
    let markers: &[&str] = match publish_protocol {
        RclonePublishProtocol::CopyMarkerV1 => &[CLAIM_MARKER, COMPLETION_MARKER],
        RclonePublishProtocol::IncompleteRenameV2 => &[
            IGNORE_MARKER,
            CLAIM_MARKER,
            COMPLETION_MARKER,
            PUBLISH_MARKER,
        ],
    };
    for marker in markers {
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
