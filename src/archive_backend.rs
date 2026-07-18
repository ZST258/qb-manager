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

// Same-scope includes keep the backend generic types and transaction behavior
// unchanged while separating command execution from validation helpers.
include!("archive_backend/transaction.rs");
include!("archive_backend/validation.rs");

#[cfg(test)]
include!("archive_backend_tests.rs");
