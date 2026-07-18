//! Temporary fail-closed gate used while an atomic deployment is still rollback-safe.
//!
//! The gate is deliberately not a normal configuration setting.  The root-run deployment helper
//! creates a short-lived root-owned marker under `/etc/qb-manager` before it starts the candidate
//! daemon. The persistent location keeps the candidate-validation window fail-closed across a host
//! reboot. While that
//! marker exists, inbound hook and Telegram work must not be acknowledged, deleted, claimed, or
//! otherwise consumed.  Removing the marker is the deployment's irreversible commit point.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const MARKER_PATH: &str = "/etc/qb-manager/.deployment-ingress-gate.yaml";
const MARKER_PURPOSE: &str = "atomic-observe-upgrade";
const MAX_MARKER_BYTES: u64 = 2_048;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentGateMarker {
    pub gate_version: u32,
    pub purpose: String,
    pub release: String,
    pub commit: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeploymentGateStatus {
    pub active: bool,
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker: Option<DeploymentGateMarker>,
}

/// Explicit capabilities used by daemon construction and the maintenance loop.  Naming every
/// side-effecting ingress family makes omissions visible in review and unit tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeploymentIngressPolicy {
    pub hook_inbox_and_legacy_queues: bool,
    pub telegram_receiver: bool,
    pub telegram_executor: bool,
    pub notification_delivery: bool,
    pub stateful_maintenance: bool,
}

/// A startup-validated deployment gate.  It is latched for the process lifetime: removing the
/// marker never opens an already-running daemon.  The service must be stopped before root removes
/// the marker and starts a fresh, ungated process.
#[derive(Debug, Clone)]
pub struct DeploymentIngressGate {
    path: PathBuf,
    marker: Option<DeploymentGateMarker>,
}

impl DeploymentIngressGate {
    /// Load and validate the marker.  A present gate is valid only in effective observe mode.
    pub fn load(observe: bool) -> Result<Self> {
        Self::load_from(Path::new(MARKER_PATH), observe, true)
    }

    fn load_from(path: &Path, observe: bool, require_root_owner: bool) -> Result<Self> {
        let path = path.to_path_buf();
        let marker = read_marker(&path, require_root_owner)?;
        if marker.is_some() && !observe {
            bail!(
                "deployment ingress gate {} is valid only while safety.mode=observe",
                path.display()
            );
        }
        Ok(Self { path, marker })
    }

    /// Whether this daemon was started under the temporary deployment gate.
    pub fn was_enabled(&self) -> bool {
        self.marker.is_some()
    }

    /// Return true for the full lifetime of a process started with the validated marker.
    pub fn is_active(&self) -> bool {
        self.marker.is_some()
    }

    /// Reject a hot transition to active for as long as the deployment remains rollback-safe.
    pub fn require_observe(&self, observe: bool) -> Result<()> {
        if self.is_active() && !observe {
            bail!(
                "deployment ingress gate {} forbids leaving safety.mode=observe",
                self.path.display()
            );
        }
        Ok(())
    }

    pub fn status(&self) -> DeploymentGateStatus {
        DeploymentGateStatus {
            active: self.is_active(),
            path: self.path.clone(),
            marker: self.marker.clone(),
        }
    }

    pub fn policy(&self) -> DeploymentIngressPolicy {
        let allowed = !self.is_active();
        DeploymentIngressPolicy {
            hook_inbox_and_legacy_queues: allowed,
            telegram_receiver: allowed,
            telegram_executor: allowed,
            notification_delivery: allowed,
            stateful_maintenance: allowed,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn marker(&self) -> Option<&DeploymentGateMarker> {
        self.marker.as_ref()
    }
}

fn read_marker(path: &Path, require_root_owner: bool) -> Result<Option<DeploymentGateMarker>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect deployment gate {}", path.display()))
        }
    };
    if require_root_owner {
        validate_parent(path)?;
    }
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!(
            "deployment ingress gate must be a regular non-symlink file: {}",
            path.display()
        );
    }
    if metadata.len() == 0 || metadata.len() > MAX_MARKER_BYTES {
        bail!(
            "deployment ingress gate has an invalid size: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if require_root_owner && metadata.uid() != 0 {
            bail!(
                "deployment ingress gate must be owned by root: {}",
                path.display()
            );
        }
        let mode = metadata.permissions().mode() & 0o777;
        if require_root_owner && !matches!(mode, 0o600 | 0o640) {
            bail!(
                "deployment ingress gate mode must be 0600 or 0640: {}",
                path.display()
            );
        }
        if !require_root_owner && mode & 0o022 != 0 {
            bail!(
                "deployment ingress gate must not be writable by group or others: {}",
                path.display()
            );
        }
    }
    let bytes = fs::read(path)
        .with_context(|| format!("read deployment ingress gate {}", path.display()))?;
    let marker: DeploymentGateMarker = serde_yaml::from_slice(&bytes)
        .with_context(|| format!("parse deployment ingress gate {}", path.display()))?;
    validate_marker(&marker)?;
    Ok(Some(marker))
}

#[cfg(unix)]
fn validate_parent(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let parent = path
        .parent()
        .context("deployment ingress gate has no parent")?;
    let metadata = fs::symlink_metadata(parent)
        .with_context(|| format!("inspect deployment gate directory {}", parent.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!(
            "deployment ingress gate directory must be a real directory: {}",
            parent.display()
        );
    }
    if metadata.uid() != 0 || metadata.permissions().mode() & 0o022 != 0 {
        bail!(
            "deployment ingress gate directory must be root-owned and not writable by group or others: {}",
            parent.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_parent(_path: &Path) -> Result<()> {
    Ok(())
}

fn validate_marker(marker: &DeploymentGateMarker) -> Result<()> {
    if marker.gate_version != 1 {
        bail!("unsupported deployment ingress gate version");
    }
    if marker.purpose != MARKER_PURPOSE {
        bail!("deployment ingress gate has an invalid purpose");
    }
    if marker.release.is_empty()
        || marker.release.len() > 128
        || !marker
            .release
            .starts_with(|character: char| character.is_ascii_digit())
        || !marker
            .release
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        bail!("deployment ingress gate has an invalid release");
    }
    if marker.commit.len() != 12
        || !marker
            .commit
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        bail!("deployment ingress gate has an invalid commit");
    }
    if marker.created_at <= 0 {
        bail!("deployment ingress gate has an invalid creation time");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_valid(path: &Path) {
        fs::write(
            path,
            "gate_version: 1\npurpose: atomic-observe-upgrade\nrelease: 2.0.0-rc.1\ncommit: 012345abcdef\ncreated_at: 1773705600\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
        }
    }

    #[test]
    fn absent_marker_leaves_ingress_open() {
        let root = tempfile::tempdir().unwrap();
        let gate =
            DeploymentIngressGate::load_from(&root.path().join("gate"), false, false).unwrap();
        assert!(!gate.was_enabled());
        assert!(!gate.is_active());
    }

    #[test]
    fn valid_marker_requires_observe_and_stays_latched_after_removal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gate");
        write_valid(&path);

        let error = DeploymentIngressGate::load_from(&path, false, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("only while safety.mode=observe"), "{error}");

        let gate = DeploymentIngressGate::load_from(&path, true, false).unwrap();
        assert!(gate.was_enabled());
        assert!(gate.is_active());
        assert!(gate.require_observe(false).is_err());
        assert_eq!(
            gate.policy(),
            DeploymentIngressPolicy {
                hook_inbox_and_legacy_queues: false,
                telegram_receiver: false,
                telegram_executor: false,
                notification_delivery: false,
                stateful_maintenance: false,
            }
        );
        fs::remove_file(path).unwrap();
        assert!(gate.is_active());
        assert!(gate.require_observe(false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn marker_rejects_links_and_group_writable_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gate");
        let target = root.path().join("target");
        write_valid(&target);
        symlink(&target, &path).unwrap();
        assert!(DeploymentIngressGate::load_from(&path, true, false).is_err());

        fs::remove_file(&path).unwrap();
        write_valid(&path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(DeploymentIngressGate::load_from(&path, true, false).is_err());
    }

    #[test]
    fn malformed_marker_fails_closed_at_startup() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gate");
        fs::write(
            &path,
            "gate_version: 1\npurpose: wrong\nrelease: 2.0.0\ncommit: 012345abcdef\ncreated_at: 1\n",
        )
        .unwrap();
        assert!(DeploymentIngressGate::load_from(&path, true, false).is_err());
    }
}
