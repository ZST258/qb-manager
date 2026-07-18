//! Fail-closed Linux/systemd uninstaller.
//!
//! This module intentionally does not load `Config`: a staged v2 binary must
//! be able to remove a broken or partially installed v1 deployment. Only
//! fixed, project-owned paths are eligible for automatic deletion.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

const SERVICE: &str = "qb-manager.service";
const SERVICE_USER: &str = "qb-manager";
const SYSTEMCTL_MANAGER_PROBE: &[&str] = &["show", "--property=Version", "--value"];
const LEGACY_QB_WRAPPER: &str = r#"#!/bin/sh
set -eu

if [ "$(id -u)" -eq 0 ]; then
    exec runuser -u qb-manager -- /usr/local/bin/qb-manager "$@"
fi
exec /usr/local/bin/qb-manager "$@"
"#;
const ROOT_AWARE_QB_WRAPPER: &str = include_str!("../scripts/qb-wrapper.sh");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallOptions {
    pub dry_run: bool,
    pub purge: bool,
    pub yes: bool,
    /// Report-only. Uninstall never parses this file and never deletes a
    /// custom path outside the fixed qb-manager data roots.
    pub config_path: PathBuf,
}

impl Default for UninstallOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            purge: false,
            yes: false,
            config_path: PathBuf::from("/etc/qb-manager/config.yaml"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Planned,
    Completed,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UninstallAction {
    pub operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub status: ActionStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreservedItem {
    pub item: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UninstallReport {
    pub ok: bool,
    pub platform: String,
    pub dry_run: bool,
    pub purge: bool,
    pub service: String,
    pub actions: Vec<UninstallAction>,
    pub preserved: Vec<PreservedItem>,
    pub failures: usize,
    pub manual_cleanup: Vec<String>,
}

impl UninstallReport {
    pub const fn exit_code(&self) -> i32 {
        if self.ok {
            0
        } else {
            2
        }
    }
}

#[derive(Debug, Clone)]
struct UninstallLayout {
    qb_command: PathBuf,
    manager_command: PathBuf,
    system_unit: PathBuf,
    vendor_unit: PathBuf,
    wants_link: PathBuf,
    dropins: PathBuf,
    libexec_root: PathBuf,
    install_root: PathBuf,
    current: PathBuf,
    releases: PathBuf,
    config_root: PathBuf,
    state_root: PathBuf,
    log_root: PathBuf,
    backup_root: PathBuf,
    system_owner_uid: u32,
    linux: bool,
}

impl UninstallLayout {
    fn system() -> Self {
        Self {
            qb_command: PathBuf::from("/usr/local/bin/qb"),
            manager_command: PathBuf::from("/usr/local/bin/qb-manager"),
            system_unit: PathBuf::from("/etc/systemd/system/qb-manager.service"),
            vendor_unit: PathBuf::from("/usr/lib/systemd/system/qb-manager.service"),
            wants_link: PathBuf::from(
                "/etc/systemd/system/multi-user.target.wants/qb-manager.service",
            ),
            dropins: PathBuf::from("/etc/systemd/system/qb-manager.service.d"),
            libexec_root: PathBuf::from("/usr/local/libexec/qb-manager"),
            install_root: PathBuf::from("/opt/qb-manager"),
            current: PathBuf::from("/opt/qb-manager/current"),
            releases: PathBuf::from("/opt/qb-manager/releases"),
            config_root: PathBuf::from("/etc/qb-manager"),
            state_root: PathBuf::from("/var/lib/qb-manager"),
            log_root: PathBuf::from("/var/log/qb-manager"),
            backup_root: PathBuf::from("/var/backups/qb-manager"),
            system_owner_uid: 0,
            linux: cfg!(target_os = "linux"),
        }
    }

    fn internal_data_roots(&self) -> [&Path; 4] {
        [
            &self.config_root,
            &self.state_root,
            &self.log_root,
            &self.backup_root,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommandOutcome {
    /// The systemctl process was started, waited for, and returned an exit
    /// status. Only this variant may carry a trustworthy unit-absence error.
    Exited { success: bool, detail: String },
    /// systemctl was missing, non-executable, could not be spawned/waited for,
    /// timed out, or otherwise failed before a trustworthy exit status existed.
    InvocationFailed { detail: String },
}

trait Host {
    fn effective_uid(&self) -> u32;
    fn service_uid(&self, user: &str) -> Option<u32>;
    fn systemctl(&mut self, args: &[&str]) -> CommandOutcome;
}

struct RealHost;

impl Host for RealHost {
    fn effective_uid(&self) -> u32 {
        // SAFETY: geteuid has no preconditions and does not mutate process state.
        unsafe { libc::geteuid() }
    }

    fn service_uid(&self, user: &str) -> Option<u32> {
        fs::read_to_string("/etc/passwd")
            .ok()?
            .lines()
            .filter_map(|line| {
                let fields = line.split(':').collect::<Vec<_>>();
                (fields.len() >= 4 && fields[0] == user).then_some(fields[2])
            })
            .next()?
            .parse()
            .ok()
    }

    fn systemctl(&mut self, args: &[&str]) -> CommandOutcome {
        let Some(program) = ["/usr/bin/systemctl", "/bin/systemctl"]
            .into_iter()
            .find(|path| {
                fs::metadata(path).is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
        else {
            return CommandOutcome::InvocationFailed {
                detail: "systemctl executable is unavailable; expected an executable regular file at /usr/bin/systemctl or /bin/systemctl".to_string(),
            };
        };
        let mut command = Command::new(program);
        command.args(args);
        crate::command::harden_environment(&mut command);
        let timeout = if args == SYSTEMCTL_MANAGER_PROBE {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(6 * 60 * 60)
        };
        let output = crate::command::output_with_timeout(&mut command, timeout);
        match output {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = format!("{} {}", stdout.trim(), stderr.trim())
                    .trim()
                    .to_string();
                CommandOutcome::Exited {
                    success: output.status.success(),
                    detail,
                }
            }
            Err(error) => CommandOutcome::InvocationFailed {
                detail: error.to_string(),
            },
        }
    }
}

/// Execute the production uninstaller. This function never loads application
/// configuration and can therefore run from a staged binary.
pub fn uninstall(options: &UninstallOptions) -> UninstallReport {
    let mut host = RealHost;
    uninstall_with(&UninstallLayout::system(), &mut host, options)
}

fn uninstall_with<H: Host>(
    layout: &UninstallLayout,
    host: &mut H,
    options: &UninstallOptions,
) -> UninstallReport {
    let mut runner = Runner::new(layout, host, options);
    runner.add_preserved_inventory();

    if !layout.linux {
        runner.fail_precondition("uninstall is supported only on Linux with systemd");
        return runner.finish();
    }
    if runner.host.effective_uid() != 0 {
        runner.fail_precondition("uninstall must run as root");
        return runner.finish();
    }
    if options.purge && !options.yes {
        runner.fail_precondition("--purge requires --yes; nothing was changed");
        return runner.finish();
    }
    if !runner.validate_systemctl_manager() {
        return runner.finish();
    }

    let service_stopped = runner.systemctl_action("stop service", &["stop", SERVICE], true);
    if !service_stopped {
        return runner.finish();
    }
    let service_disabled = runner.systemctl_action("disable service", &["disable", SERVICE], true);

    runner.remove_command(&layout.qb_command, CommandKind::Qb);
    runner.remove_command(&layout.manager_command, CommandKind::Manager);
    runner.remove_enable_link();
    runner.remove_unit(&layout.system_unit);
    runner.remove_unit(&layout.vendor_unit);
    runner.remove_dropins(&layout.dropins);
    runner.inspect_unmanaged_libexec();
    if runner.install_root_is_safe() {
        runner.remove_current_link();
        runner.remove_releases();
        runner.remove_install_root_if_empty();
    }

    let units_reloaded = runner.systemctl_action("reload systemd units", &["daemon-reload"], false);

    if options.purge {
        for path in layout.internal_data_roots() {
            if service_disabled && units_reloaded {
                runner.purge_internal_root(path);
            } else {
                runner.failure(
                    "purge internal data",
                    Some(path),
                    "a required systemctl action failed; internal data was preserved",
                    Some(manual_remove(path, true)),
                );
            }
        }
    }
    runner.finish()
}

#[derive(Debug, Clone, Copy)]
enum CommandKind {
    Qb,
    Manager,
}

struct Runner<'a, H: Host> {
    layout: &'a UninstallLayout,
    host: &'a mut H,
    options: &'a UninstallOptions,
    report: UninstallReport,
    manual: BTreeSet<String>,
}

impl<'a, H: Host> Runner<'a, H> {
    fn new(layout: &'a UninstallLayout, host: &'a mut H, options: &'a UninstallOptions) -> Self {
        Self {
            layout,
            host,
            options,
            report: UninstallReport {
                ok: true,
                platform: if layout.linux {
                    "linux/systemd"
                } else {
                    "unsupported"
                }
                .to_string(),
                dry_run: options.dry_run,
                purge: options.purge,
                service: SERVICE.to_string(),
                actions: Vec::new(),
                preserved: Vec::new(),
                failures: 0,
                manual_cleanup: Vec::new(),
            },
            manual: BTreeSet::new(),
        }
    }

    fn finish(mut self) -> UninstallReport {
        self.report.ok = self.report.failures == 0;
        self.report.manual_cleanup = self.manual.into_iter().collect();
        self.report
    }

    fn add_preserved_inventory(&mut self) {
        if !self.options.purge {
            for (item, path) in [
                ("configuration and credentials", &self.layout.config_root),
                ("durable state and catalogs", &self.layout.state_root),
                ("application logs", &self.layout.log_root),
                ("deployment backups", &self.layout.backup_root),
            ] {
                self.report.preserved.push(PreservedItem {
                    item: item.to_string(),
                    path: Some(path.clone()),
                    reason:
                        "preserved by default; pass --purge --yes to remove this internal data root"
                            .to_string(),
                });
            }
        }
        if !self
            .options
            .config_path
            .starts_with(&self.layout.config_root)
        {
            self.report.preserved.push(PreservedItem {
                item: "custom configuration path".to_string(),
                path: Some(self.options.config_path.clone()),
                reason:
                    "--config is report-only for uninstall and never expands the deletion boundary"
                        .to_string(),
            });
        }
        self.report.preserved.extend([
            PreservedItem {
                item: "service user and group".to_string(),
                path: None,
                reason: format!(
                    "the {SERVICE_USER} identity is always preserved, including purge; only after confirming it owns no remaining files and runs no processes, remove it manually with `sudo userdel {SERVICE_USER}` then `sudo groupdel {SERVICE_USER}`"
                ),
            },
            PreservedItem {
                item: "media, downloads, and external archive workspaces".to_string(),
                path: None,
                reason: "outside the fixed qb-manager internal data roots".to_string(),
            },
            PreservedItem {
                item: "rclone remotes, mounts, and configuration outside /etc/qb-manager"
                    .to_string(),
                path: None,
                reason: "external storage is never an uninstall target".to_string(),
            },
            PreservedItem {
                item: "qBittorrent, Docker, containers, and unrelated systemd services".to_string(),
                path: None,
                reason: "only qb-manager.service is stopped or disabled".to_string(),
            },
        ]);
    }

    fn fail_precondition(&mut self, detail: &str) {
        self.failure("precondition", None, detail, None);
    }

    fn validate_systemctl_manager(&mut self) -> bool {
        if self.options.dry_run {
            self.action(
                "validate systemctl and systemd manager",
                None,
                ActionStatus::Planned,
                "would execute a read-only systemd manager query before making changes",
                None,
            );
            return true;
        }

        match self.host.systemctl(SYSTEMCTL_MANAGER_PROBE) {
            CommandOutcome::Exited { success: true, .. } => {
                self.action(
                    "validate systemctl and systemd manager",
                    None,
                    ActionStatus::Completed,
                    "systemctl executed and the systemd manager answered a read-only query",
                    None,
                );
                true
            }
            CommandOutcome::Exited { detail, .. } => {
                self.failure(
                    "validate systemctl and systemd manager",
                    None,
                    if detail.is_empty() {
                        "the read-only systemd manager query exited unsuccessfully"
                    } else {
                        &detail
                    },
                    Some("sudo systemctl show --property=Version --value".to_string()),
                );
                false
            }
            CommandOutcome::InvocationFailed { detail } => {
                self.failure(
                    "validate systemctl and systemd manager",
                    None,
                    &format!("systemctl could not be invoked reliably: {detail}"),
                    Some("sudo systemctl show --property=Version --value".to_string()),
                );
                false
            }
        }
    }

    fn systemctl_action(
        &mut self,
        operation: &str,
        args: &[&str],
        allow_unit_absent: bool,
    ) -> bool {
        let command = format!("sudo systemctl {}", args.join(" "));
        if self.options.dry_run {
            self.action(
                operation,
                None,
                ActionStatus::Planned,
                &format!("would run systemctl {}", args.join(" ")),
                None,
            );
            return true;
        }
        match self.host.systemctl(args) {
            CommandOutcome::Exited {
                success: true,
                detail,
            } => {
                self.action(
                    operation,
                    None,
                    ActionStatus::Completed,
                    if detail.is_empty() {
                        "systemctl completed"
                    } else {
                        &detail
                    },
                    None,
                );
                true
            }
            CommandOutcome::Exited {
                success: false,
                detail,
            } if allow_unit_absent && systemctl_unit_absence_is_safe(&detail) => {
                self.action(operation, None, ActionStatus::Skipped, &detail, None);
                true
            }
            CommandOutcome::Exited { detail, .. } => {
                self.failure(
                    operation,
                    None,
                    if detail.is_empty() {
                        "systemctl exited unsuccessfully"
                    } else {
                        &detail
                    },
                    Some(command),
                );
                false
            }
            CommandOutcome::InvocationFailed { detail } => {
                self.failure(
                    operation,
                    None,
                    &format!("systemctl could not be invoked reliably: {detail}"),
                    Some(command),
                );
                false
            }
        }
    }

    fn remove_command(&mut self, path: &Path, kind: CommandKind) {
        let Some(metadata) = self.metadata_or_record(path, "remove command") else {
            return;
        };
        if metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "remove command",
                Some(path),
                &format!(
                    "command is not owned by expected uid {}",
                    self.layout.system_owner_uid
                ),
                Some(manual_remove(path, false)),
            );
            return;
        }
        let owned = if metadata.file_type().is_symlink() {
            self.command_symlink_is_owned(path)
        } else if metadata.is_file() {
            self.regular_command_is_owned(path, &metadata, kind)
        } else {
            Err("command path is neither an owned symlink nor a regular file".to_string())
        };
        if let Err(detail) = owned {
            self.failure(
                "remove command",
                Some(path),
                &detail,
                Some(manual_remove(path, false)),
            );
            return;
        }
        self.remove_file(path, "remove command");
    }

    fn command_symlink_is_owned(&self, path: &Path) -> Result<(), String> {
        let target =
            fs::read_link(path).map_err(|error| format!("read command symlink: {error}"))?;
        let resolved = lexical_absolute(path.parent().unwrap_or_else(|| Path::new("/")), &target)
            .ok_or_else(|| "command symlink target contains traversal".to_string())?;
        let current_binary = self.layout.current.join("qb-manager");
        if resolved == self.layout.manager_command
            || resolved == current_binary
            || (resolved.starts_with(&self.layout.releases)
                && resolved.file_name() == Some(OsStr::new("qb-manager")))
        {
            Ok(())
        } else {
            Err(format!(
                "refusing command symlink outside qb-manager installation: {}",
                target.display()
            ))
        }
    }

    fn regular_command_is_owned(
        &self,
        path: &Path,
        metadata: &fs::Metadata,
        kind: CommandKind,
    ) -> Result<(), String> {
        if metadata.uid() != self.layout.system_owner_uid {
            return Err(format!(
                "refusing command not owned by expected uid {}",
                self.layout.system_owner_uid
            ));
        }
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err("refusing non-executable command file".to_string());
        }
        let bytes = read_prefix(path, 4096).map_err(|error| error.to_string())?;
        let elf = bytes.starts_with(b"\x7fELF");
        let known_wrapper = kind_matches_wrapper(kind, &bytes);
        if elf || known_wrapper {
            Ok(())
        } else {
            Err("regular command does not match an ELF binary or a known qb wrapper".to_string())
        }
    }

    fn remove_unit(&mut self, path: &Path) {
        let Some(metadata) = self.metadata_or_record(path, "remove systemd unit") else {
            return;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            self.failure(
                "remove systemd unit",
                Some(path),
                "unit path is not a regular non-symlink file",
                Some(manual_remove(path, false)),
            );
            return;
        }
        if metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "remove systemd unit",
                Some(path),
                "unit is not owned by the expected system uid",
                Some(manual_remove(path, false)),
            );
            return;
        }
        match fs::read_to_string(path) {
            Ok(content)
                if content.contains("qb-manager")
                    && (content.contains("ExecStart=") || content.contains("Alias=")) => {}
            Ok(_) => {
                self.failure(
                    "remove systemd unit",
                    Some(path),
                    "unit content does not identify qb-manager",
                    Some(manual_remove(path, false)),
                );
                return;
            }
            Err(error) => {
                self.failure(
                    "remove systemd unit",
                    Some(path),
                    &format!("read unit: {error}"),
                    Some(manual_remove(path, false)),
                );
                return;
            }
        }
        self.remove_file(path, "remove systemd unit");
    }

    fn remove_enable_link(&mut self) {
        let path = &self.layout.wants_link;
        let Some(metadata) = self.metadata_or_record(path, "remove service enable link") else {
            return;
        };
        if !metadata.file_type().is_symlink() || metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "remove service enable link",
                Some(path),
                "enable path is not an owned symlink",
                Some(manual_remove(path, false)),
            );
            return;
        }
        let target = match fs::read_link(path) {
            Ok(target) => target,
            Err(error) => {
                self.failure(
                    "remove service enable link",
                    Some(path),
                    &error.to_string(),
                    Some(manual_remove(path, false)),
                );
                return;
            }
        };
        let Some(resolved) =
            lexical_absolute(path.parent().unwrap_or_else(|| Path::new("/")), &target)
        else {
            self.failure(
                "remove service enable link",
                Some(path),
                "enable symlink target contains traversal",
                Some(manual_remove(path, false)),
            );
            return;
        };
        if resolved != self.layout.system_unit && resolved != self.layout.vendor_unit {
            self.failure(
                "remove service enable link",
                Some(path),
                &format!(
                    "enable symlink points to unknown unit: {}",
                    target.display()
                ),
                Some(manual_remove(path, false)),
            );
            return;
        }
        self.remove_file(path, "remove service enable link");
    }

    fn remove_dropins(&mut self, path: &Path) {
        let Some(metadata) = self.metadata_or_record(path, "remove systemd drop-ins") else {
            return;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            self.failure(
                "remove systemd drop-ins",
                Some(path),
                "drop-in path is not a real directory",
                Some(manual_remove(path, true)),
            );
            return;
        }
        if metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "remove systemd drop-ins",
                Some(path),
                "drop-in directory is not owned by the expected system uid",
                Some(manual_remove(path, true)),
            );
            return;
        }
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) => {
                self.failure(
                    "remove systemd drop-ins",
                    Some(path),
                    &format!("read drop-in directory: {error}"),
                    Some(manual_remove(path, true)),
                );
                return;
            }
        };
        let mut children = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.failure(
                        "remove systemd drop-ins",
                        Some(path),
                        &format!("read drop-in entry: {error}"),
                        Some(manual_remove(path, true)),
                    );
                    return;
                }
            };
            let child = entry.path();
            let child_metadata = match fs::symlink_metadata(&child) {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.failure(
                        "remove systemd drop-ins",
                        Some(&child),
                        &format!("inspect drop-in: {error}"),
                        Some(manual_remove(&child, false)),
                    );
                    return;
                }
            };
            if child_metadata.file_type().is_symlink()
                || !child_metadata.is_file()
                || child.extension() != Some(OsStr::new("conf"))
                || child_metadata.uid() != self.layout.system_owner_uid
            {
                self.failure(
                    "remove systemd drop-ins",
                    Some(&child),
                    "drop-in is not an owned regular .conf file; directory was preserved",
                    Some(manual_remove(&child, false)),
                );
                return;
            }
            children.push(child);
        }
        if self.options.dry_run {
            self.action(
                "remove systemd drop-ins",
                Some(path),
                ActionStatus::Planned,
                &format!(
                    "would remove {} drop-in file(s) and the directory",
                    children.len()
                ),
                None,
            );
            return;
        }
        for child in &children {
            if let Err(error) = fs::remove_file(child) {
                self.failure(
                    "remove systemd drop-in",
                    Some(child),
                    &error.to_string(),
                    Some(manual_remove(child, false)),
                );
            }
        }
        match fs::remove_dir(path) {
            Ok(()) => self.action(
                "remove systemd drop-ins",
                Some(path),
                ActionStatus::Completed,
                "removed owned drop-in directory",
                None,
            ),
            Err(error) => self.failure(
                "remove systemd drop-ins",
                Some(path),
                &error.to_string(),
                Some(manual_remove(path, true)),
            ),
        }
    }

    fn remove_current_link(&mut self) {
        let path = &self.layout.current;
        let Some(metadata) = self.metadata_or_record(path, "remove current release link") else {
            return;
        };
        if !metadata.file_type().is_symlink() {
            self.failure(
                "remove current release link",
                Some(path),
                "current path is not a symlink",
                Some(manual_remove(path, metadata.is_dir())),
            );
            return;
        }
        if metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "remove current release link",
                Some(path),
                "current symlink is not owned by the expected system uid",
                Some(manual_remove(path, false)),
            );
            return;
        }
        let target = match fs::read_link(path) {
            Ok(target) => target,
            Err(error) => {
                self.failure(
                    "remove current release link",
                    Some(path),
                    &error.to_string(),
                    Some(manual_remove(path, false)),
                );
                return;
            }
        };
        let Some(resolved) =
            lexical_absolute(path.parent().unwrap_or_else(|| Path::new("/")), &target)
        else {
            self.failure(
                "remove current release link",
                Some(path),
                "current symlink contains traversal",
                Some(manual_remove(path, false)),
            );
            return;
        };
        if !resolved.starts_with(&self.layout.releases) {
            self.failure(
                "remove current release link",
                Some(path),
                &format!(
                    "current symlink points outside releases: {}",
                    target.display()
                ),
                Some(manual_remove(path, false)),
            );
            return;
        }
        self.remove_file(path, "remove current release link");
    }

    fn inspect_unmanaged_libexec(&mut self) {
        let path = &self.layout.libexec_root;
        let Some(_metadata) = self.metadata_or_record(path, "inspect legacy libexec") else {
            return;
        };
        self.failure(
            "inspect legacy libexec",
            Some(path),
            "this path was not created by a supported installer and has no ownership manifest; it was preserved for manual review",
            Some(manual_remove(path, true)),
        );
    }

    fn install_root_is_safe(&mut self) -> bool {
        let path = &self.layout.install_root;
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(error) => {
                self.failure(
                    "inspect install root",
                    Some(path),
                    &error.to_string(),
                    Some(manual_remove(path, false)),
                );
                return false;
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            self.failure(
                "inspect install root",
                Some(path),
                "install root is not a real directory; current and releases were preserved",
                Some(manual_remove(path, metadata.is_dir())),
            );
            return false;
        }
        if metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "inspect install root",
                Some(path),
                "install root is not owned by the expected system uid; current and releases were preserved",
                Some(manual_remove(path, true)),
            );
            return false;
        }
        match fs::canonicalize(path) {
            Ok(canonical) if canonical.as_path() == path => {}
            Ok(canonical) => {
                self.failure(
                    "inspect install root",
                    Some(path),
                    &format!("install root resolves elsewhere: {}", canonical.display()),
                    Some(manual_remove(path, true)),
                );
                return false;
            }
            Err(error) => {
                self.failure(
                    "inspect install root",
                    Some(path),
                    &format!("canonicalize install root: {error}"),
                    Some(manual_remove(path, true)),
                );
                return false;
            }
        }
        if is_mount_boundary(path) {
            self.failure(
                "inspect install root",
                Some(path),
                "install root is a filesystem or mount boundary; current and releases were preserved",
                Some(manual_remove(path, true)),
            );
            return false;
        }
        true
    }

    fn remove_releases(&mut self) {
        let path = &self.layout.releases;
        let Some(metadata) = self.metadata_or_record(path, "remove releases") else {
            return;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            self.failure(
                "remove releases",
                Some(path),
                "releases path is not a real directory",
                Some(manual_remove(path, true)),
            );
            return;
        }
        if metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "remove releases",
                Some(path),
                "releases directory is not owned by the expected system uid",
                Some(manual_remove(path, true)),
            );
            return;
        }
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) => {
                self.failure(
                    "remove releases",
                    Some(path),
                    &error.to_string(),
                    Some(manual_remove(path, true)),
                );
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.failure(
                        "remove release",
                        Some(path),
                        &error.to_string(),
                        Some(manual_remove(path, true)),
                    );
                    continue;
                }
            };
            let release = entry.path();
            match self.release_directory_is_owned(&release) {
                Ok(()) => self.remove_owned_tree(&release, "remove release"),
                Err(detail) => self.failure(
                    "remove release",
                    Some(&release),
                    &detail,
                    Some(manual_remove(&release, true)),
                ),
            }
        }
        if self.options.dry_run {
            self.action(
                "remove releases directory",
                Some(path),
                ActionStatus::Planned,
                "would remove the directory after owned releases",
                None,
            );
        } else {
            match fs::remove_dir(path) {
                Ok(()) => self.action(
                    "remove releases directory",
                    Some(path),
                    ActionStatus::Completed,
                    "removed empty releases directory",
                    None,
                ),
                Err(error) => self.failure(
                    "remove releases directory",
                    Some(path),
                    &error.to_string(),
                    Some(manual_remove(path, true)),
                ),
            }
        }
    }

    fn release_directory_is_owned(&self, path: &Path) -> Result<(), String> {
        let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("release entry is not a real directory".to_string());
        }
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| "release name is not UTF-8".to_string())?;
        if !owned_release_name(name) {
            return Err("release name is not a qb-manager VERSION-COMMIT directory".to_string());
        }
        let binary = path.join("qb-manager");
        let binary_metadata = fs::symlink_metadata(&binary)
            .map_err(|_| "release has no qb-manager binary marker".to_string())?;
        if binary_metadata.file_type().is_symlink()
            || !binary_metadata.is_file()
            || binary_metadata.uid() != self.layout.system_owner_uid
            || binary_metadata.permissions().mode() & 0o111 == 0
        {
            return Err(
                "release binary marker is not an owned executable regular file".to_string(),
            );
        }
        let header = read_prefix(&binary, 4).map_err(|error| error.to_string())?;
        if header != b"\x7fELF" {
            return Err("release binary marker is not ELF".to_string());
        }
        self.validate_owned_tree(path, &[self.layout.system_owner_uid])
    }

    fn remove_install_root_if_empty(&mut self) {
        let path = &self.layout.install_root;
        let Some(metadata) = self.metadata_or_record(path, "remove install root") else {
            return;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            self.failure(
                "remove install root",
                Some(path),
                "install root is not a real directory",
                Some(manual_remove(path, true)),
            );
            return;
        }
        if metadata.uid() != self.layout.system_owner_uid {
            self.failure(
                "remove install root",
                Some(path),
                "install root is not owned by the expected system uid",
                Some(manual_remove(path, true)),
            );
            return;
        }
        if self.options.dry_run {
            self.action(
                "remove install root",
                Some(path),
                ActionStatus::Planned,
                "would remove the root if empty after release cleanup",
                None,
            );
            return;
        }
        match fs::remove_dir(path) {
            Ok(()) => self.action(
                "remove install root",
                Some(path),
                ActionStatus::Completed,
                "removed empty install root",
                None,
            ),
            Err(error) => self.failure(
                "remove install root",
                Some(path),
                &format!(
                    "install root was preserved because it is not empty or unavailable: {error}"
                ),
                Some(manual_remove(path, true)),
            ),
        }
    }

    fn purge_internal_root(&mut self, path: &Path) {
        let Some(metadata) = self.metadata_or_record(path, "purge internal data") else {
            return;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            self.failure(
                "purge internal data",
                Some(path),
                "purge target is not a real directory",
                Some(manual_remove(path, true)),
            );
            return;
        }
        let canonical = match fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(error) => {
                self.failure(
                    "purge internal data",
                    Some(path),
                    &format!("canonicalize purge target: {error}"),
                    Some(manual_remove(path, true)),
                );
                return;
            }
        };
        if canonical != path {
            self.failure(
                "purge internal data",
                Some(path),
                &format!("purge target resolves elsewhere: {}", canonical.display()),
                Some(manual_remove(path, true)),
            );
            return;
        }
        if is_mount_boundary(path) {
            self.failure(
                "purge internal data",
                Some(path),
                "purge target is a filesystem or mount boundary",
                Some(manual_remove(path, true)),
            );
            return;
        }
        let mut allowed_uids = vec![self.layout.system_owner_uid];
        if let Some(uid) = self.host.service_uid(SERVICE_USER) {
            if !allowed_uids.contains(&uid) {
                allowed_uids.push(uid);
            }
        }
        if let Err(detail) = self.validate_owned_tree(path, &allowed_uids) {
            self.failure(
                "purge internal data",
                Some(path),
                &detail,
                Some(manual_remove(path, true)),
            );
            return;
        }
        self.remove_owned_tree(path, "purge internal data");
    }

    fn validate_owned_tree(&self, root: &Path, allowed_uids: &[u32]) -> Result<(), String> {
        let root_metadata = fs::symlink_metadata(root)
            .map_err(|error| format!("inspect {}: {error}", root.display()))?;
        let root_device = root_metadata.dev();
        let mount_points = mountinfo_paths()
            .map_err(|error| format!("read process mount table before deletion: {error}"))?;
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlink in owned tree: {}",
                    path.display()
                ));
            }
            if metadata.dev() != root_device || mount_points.contains(&path) {
                return Err(format!(
                    "refusing filesystem or mount boundary in owned tree: {}",
                    path.display()
                ));
            }
            if !allowed_uids.contains(&metadata.uid()) {
                return Err(format!(
                    "refusing uid {} in owned tree: {}",
                    metadata.uid(),
                    path.display()
                ));
            }
            if metadata.is_dir() {
                let entries = fs::read_dir(&path)
                    .map_err(|error| format!("read {}: {error}", path.display()))?;
                for entry in entries {
                    pending.push(
                        entry
                            .map_err(|error| format!("read {}: {error}", path.display()))?
                            .path(),
                    );
                }
            } else if !metadata.is_file() {
                return Err(format!(
                    "refusing non-regular entry in owned tree: {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    fn remove_owned_tree(&mut self, path: &Path, operation: &str) {
        if self.options.dry_run {
            self.action(
                operation,
                Some(path),
                ActionStatus::Planned,
                "would recursively remove verified owned content",
                None,
            );
            return;
        }
        match fs::remove_dir_all(path) {
            Ok(()) => self.action(
                operation,
                Some(path),
                ActionStatus::Completed,
                "removed verified owned content",
                None,
            ),
            Err(error) => self.failure(
                operation,
                Some(path),
                &error.to_string(),
                Some(manual_remove(path, true)),
            ),
        }
    }

    fn metadata_or_record(&mut self, path: &Path, operation: &str) -> Option<fs::Metadata> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.action(
                    operation,
                    Some(path),
                    ActionStatus::Skipped,
                    "path is already absent",
                    None,
                );
                None
            }
            Err(error) => {
                self.failure(
                    operation,
                    Some(path),
                    &error.to_string(),
                    Some(manual_remove(path, false)),
                );
                None
            }
        }
    }

    fn remove_file(&mut self, path: &Path, operation: &str) {
        if self.options.dry_run {
            self.action(
                operation,
                Some(path),
                ActionStatus::Planned,
                "would remove verified owned path",
                None,
            );
            return;
        }
        match fs::remove_file(path) {
            Ok(()) => self.action(
                operation,
                Some(path),
                ActionStatus::Completed,
                "removed verified owned path",
                None,
            ),
            Err(error) => self.failure(
                operation,
                Some(path),
                &error.to_string(),
                Some(manual_remove(path, false)),
            ),
        }
    }

    fn failure(
        &mut self,
        operation: &str,
        path: Option<&Path>,
        detail: &str,
        manual: Option<String>,
    ) {
        self.report.failures += 1;
        if let Some(command) = &manual {
            self.manual.insert(command.clone());
        }
        self.action(
            operation,
            path,
            ActionStatus::Failed,
            if detail.is_empty() {
                "operation failed"
            } else {
                detail
            },
            manual,
        );
    }

    fn action(
        &mut self,
        operation: &str,
        path: Option<&Path>,
        status: ActionStatus,
        detail: &str,
        manual_command: Option<String>,
    ) {
        self.report.actions.push(UninstallAction {
            operation: operation.to_string(),
            path: path.map(Path::to_path_buf),
            status,
            detail: sanitize_line(detail),
            manual_command,
        });
    }
}

fn read_prefix(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn kind_matches_wrapper(kind: CommandKind, bytes: &[u8]) -> bool {
    matches!(kind, CommandKind::Qb)
        && (bytes == LEGACY_QB_WRAPPER.as_bytes() || bytes == ROOT_AWARE_QB_WRAPPER.as_bytes())
}

fn owned_release_name(name: &str) -> bool {
    let Some((version, commit)) = name.rsplit_once('-') else {
        return false;
    };
    version
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_digit())
        && version.contains('.')
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && commit.len() == 12
        && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn lexical_absolute(base: &Path, target: &Path) -> Option<PathBuf> {
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    };
    let mut normalized = PathBuf::from("/");
    for component in joined.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(value) => normalized.push(value),
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(normalized)
}

fn is_mount_boundary(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return true;
    };
    match (fs::metadata(path), fs::metadata(parent)) {
        (Ok(path_metadata), Ok(parent_metadata)) => {
            path_metadata.dev() != parent_metadata.dev()
                || mountinfo_paths()
                    .map(|mount_points| mount_points.contains(path))
                    .unwrap_or(true)
        }
        _ => true,
    }
}

fn mountinfo_paths() -> std::io::Result<BTreeSet<PathBuf>> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    let mut paths = BTreeSet::new();
    for line in mountinfo.lines() {
        let Some(encoded) = line.split_whitespace().nth(4) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "mountinfo row has no mount-point field",
            ));
        };
        let path = decode_mountinfo_path(encoded).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "mountinfo contains an invalid escaped path",
            )
        })?;
        paths.insert(path);
    }
    Ok(paths)
}

fn decode_mountinfo_path(value: &str) -> Option<PathBuf> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            if index + 3 >= bytes.len()
                || !bytes[index + 1..=index + 3]
                    .iter()
                    .all(|byte| matches!(byte, b'0'..=b'7'))
            {
                return None;
            }
            let value = u16::from(bytes[index + 1] - b'0') * 64
                + u16::from(bytes[index + 2] - b'0') * 8
                + u16::from(bytes[index + 3] - b'0');
            decoded.push(u8::try_from(value).ok()?);
            index += 4;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
}

fn systemctl_unit_absence_is_safe(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    [
        format!("unit {SERVICE} not loaded"),
        format!("unit {SERVICE} not found"),
        format!("unit {SERVICE} does not exist"),
        format!("unit {SERVICE} could not be found"),
        format!("unit file {SERVICE} not found"),
        format!("unit file {SERVICE} does not exist"),
        format!("unit file {SERVICE} could not be found"),
    ]
    .iter()
    .any(|needle| detail.contains(needle.as_str()))
}

fn sanitize_line(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn manual_remove(path: &Path, recursive: bool) -> String {
    format!(
        "sudo rm {} -- {}",
        if recursive { "-rf" } else { "-f" },
        shell_quote(path)
    )
}

fn shell_quote(path: &Path) -> String {
    let value = path.to_string_lossy();
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    #[derive(Default)]
    struct FakeHost {
        uid: u32,
        service_uid: Option<u32>,
        calls: Vec<Vec<String>>,
        outcomes: BTreeMap<String, CommandOutcome>,
    }

    impl Host for FakeHost {
        fn effective_uid(&self) -> u32 {
            self.uid
        }

        fn service_uid(&self, _user: &str) -> Option<u32> {
            self.service_uid
        }

        fn systemctl(&mut self, args: &[&str]) -> CommandOutcome {
            self.calls
                .push(args.iter().map(|value| value.to_string()).collect());
            let command = args.join(" ");
            self.outcomes
                .get(&command)
                .cloned()
                .unwrap_or_else(|| CommandOutcome::Exited {
                    success: true,
                    detail: String::new(),
                })
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        layout: UninstallLayout,
        media: PathBuf,
        workspace: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let owner = unsafe { libc::geteuid() };
            let install_root = root.join("opt/qb-manager");
            let releases = install_root.join("releases");
            let current = install_root.join("current");
            let layout = UninstallLayout {
                qb_command: root.join("usr/local/bin/qb"),
                manager_command: root.join("usr/local/bin/qb-manager"),
                system_unit: root.join("etc/systemd/system/qb-manager.service"),
                vendor_unit: root.join("usr/lib/systemd/system/qb-manager.service"),
                wants_link: root
                    .join("etc/systemd/system/multi-user.target.wants/qb-manager.service"),
                dropins: root.join("etc/systemd/system/qb-manager.service.d"),
                libexec_root: root.join("usr/local/libexec/qb-manager"),
                install_root,
                current,
                releases,
                config_root: root.join("etc/qb-manager"),
                state_root: root.join("var/lib/qb-manager"),
                log_root: root.join("var/log/qb-manager"),
                backup_root: root.join("var/backups/qb-manager"),
                system_owner_uid: owner,
                linux: true,
            };
            let media = root.join("media/library");
            let workspace = root.join("external/archive-workspace");
            fs::create_dir_all(&media).unwrap();
            fs::create_dir_all(&workspace).unwrap();
            Self {
                _temp: temp,
                layout,
                media,
                workspace,
            }
        }

        fn install_v2(&self) {
            let release = self.layout.releases.join("2.0.0-rc.1-0123456789ab");
            fs::create_dir_all(&release).unwrap();
            write_executable(&release.join("qb-manager"), b"\x7fELFtest");
            fs::write(release.join("README.md"), "owned release").unwrap();
            symlink(&release, &self.layout.current).unwrap();
            fs::create_dir_all(self.layout.manager_command.parent().unwrap()).unwrap();
            symlink(
                self.layout.current.join("qb-manager"),
                &self.layout.manager_command,
            )
            .unwrap();
            symlink(&self.layout.manager_command, &self.layout.qb_command).unwrap();
            fs::create_dir_all(self.layout.system_unit.parent().unwrap()).unwrap();
            fs::write(
                &self.layout.system_unit,
                "[Service]\nExecStart=/usr/local/bin/qb-manager run\n",
            )
            .unwrap();
            fs::create_dir_all(self.layout.wants_link.parent().unwrap()).unwrap();
            symlink(&self.layout.system_unit, &self.layout.wants_link).unwrap();
            fs::create_dir_all(&self.layout.dropins).unwrap();
            fs::write(
                self.layout.dropins.join("10-storage.conf"),
                "[Unit]\nAfter=storage.mount\n",
            )
            .unwrap();
        }

        fn create_internal_data(&self) {
            for path in self.layout.internal_data_roots() {
                fs::create_dir_all(path).unwrap();
                fs::write(path.join("data"), "preserve").unwrap();
            }
        }

        fn host(&self) -> FakeHost {
            FakeHost {
                uid: 0,
                service_uid: Some(self.layout.system_owner_uid),
                ..FakeHost::default()
            }
        }
    }

    fn write_executable(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn default_removes_only_owned_program_paths_and_preserves_data() {
        let fixture = Fixture::new();
        fixture.install_v2();
        fixture.create_internal_data();
        fs::write(fixture.media.join("movie.mkv"), "media").unwrap();
        fs::write(fixture.workspace.join("payload"), "workspace").unwrap();
        let mut host = fixture.host();

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(report.ok, "{report:#?}");
        assert!(!fixture.layout.qb_command.exists());
        assert!(!fixture.layout.manager_command.exists());
        assert!(!fixture.layout.system_unit.exists());
        assert!(!fixture.layout.wants_link.exists());
        assert!(!fixture.layout.install_root.exists());
        for path in fixture.layout.internal_data_roots() {
            assert!(path.join("data").is_file());
        }
        assert!(fixture.media.join("movie.mkv").is_file());
        assert!(fixture.workspace.join("payload").is_file());
        assert_eq!(
            host.calls,
            vec![
                vec!["show", "--property=Version", "--value"],
                vec!["stop", SERVICE],
                vec!["disable", SERVICE],
                vec!["daemon-reload"],
            ]
        );
        assert!(report
            .preserved
            .iter()
            .any(|item| item.item.contains("service user")));
    }

    #[test]
    fn known_v1_wrapper_and_regular_manager_binary_are_removed() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.layout.qb_command.parent().unwrap()).unwrap();
        write_executable(&fixture.layout.qb_command, LEGACY_QB_WRAPPER.as_bytes());
        write_executable(&fixture.layout.manager_command, b"\x7fELFold-v1");
        let mut host = fixture.host();

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(report.ok, "{report:#?}");
        assert!(!fixture.layout.qb_command.exists());
        assert!(!fixture.layout.manager_command.exists());
    }

    #[test]
    fn root_aware_wrapper_is_removed_but_a_modified_copy_is_preserved() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.layout.qb_command.parent().unwrap()).unwrap();
        write_executable(&fixture.layout.qb_command, ROOT_AWARE_QB_WRAPPER.as_bytes());
        let mut host = fixture.host();

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(report.ok, "{report:#?}");
        assert!(!fixture.layout.qb_command.exists());

        write_executable(
            &fixture.layout.qb_command,
            format!("{ROOT_AWARE_QB_WRAPPER}# modified\n").as_bytes(),
        );
        let mut host = fixture.host();
        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(!report.ok);
        assert!(fixture.layout.qb_command.exists());
        assert!(report
            .manual_cleanup
            .iter()
            .any(|command| command.contains("/usr/local/bin/qb")));
    }

    fn wrapper_parser_selects_uninstall(args: &[&str]) -> bool {
        assert!(ROOT_AWARE_QB_WRAPPER.len() < 4096);
        let parser = ROOT_AWARE_QB_WRAPPER
            .split_once("\nCURRENT_UID=")
            .expect("wrapper parser boundary")
            .0;
        let harness =
            format!("{parser}\nif qb_is_uninstall_command \"$@\"; then exit 0; else exit 1; fi\n");
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(harness)
            .arg("qb-wrapper-test")
            .args(args)
            .status()
            .expect("execute wrapper parser");
        assert!(matches!(status.code(), Some(0 | 1)), "{status:?}");
        status.success()
    }

    #[test]
    fn root_aware_wrapper_identifies_only_a_valid_top_level_uninstall() {
        for args in [
            vec!["uninstall"],
            vec!["uninstall", "--dry-run", "--json"],
            vec!["--config", "/etc/qb-manager/config.yaml", "uninstall"],
            vec!["--config=/etc/qb-manager/config.yaml", "uninstall"],
            vec![
                "-c/etc/qb-manager/config.yaml",
                "--color=never",
                "uninstall",
            ],
            vec![
                "--color",
                "auto",
                "-c",
                "/etc/qb-manager/config.yaml",
                "uninstall",
            ],
            vec!["--color", "always", "uninstall", "--purge", "--yes"],
        ] {
            assert!(wrapper_parser_selects_uninstall(&args), "{args:?}");
        }

        for args in [
            vec![],
            vec!["status"],
            vec!["find", "uninstall"],
            vec!["--config", "uninstall"],
            vec!["--config", "uninstall", "status"],
            vec!["--config=uninstall", "find", "uninstall"],
            vec!["-c", "uninstall", "status"],
            vec!["-cuninstall", "find", "uninstall"],
            vec!["--config", "--color", "uninstall"],
            vec!["-c", "-x", "uninstall"],
            vec!["--color", "bogus", "uninstall"],
            vec!["--color=bogus", "uninstall"],
            vec!["--help", "uninstall"],
            vec!["--bogus", "uninstall"],
            vec!["--", "uninstall"],
        ] {
            assert!(!wrapper_parser_selects_uninstall(&args), "{args:?}");
        }
    }

    fn run_wrapper_dispatch_harness(uid: u32, args: &[&str]) -> String {
        let temp = tempfile::tempdir().unwrap();
        let primary_id = temp.path().join("fake-id-primary");
        let fallback_id = temp.path().join("fake-id-fallback");
        let runuser = temp.path().join("fake-runuser");
        let manager = temp.path().join("fake-manager");
        let wrapper = temp.path().join("qb-wrapper");
        write_executable(&primary_id, b"#!/bin/sh\nprintf '%s\\n' \"$FAKE_UID\"\n");
        write_executable(&fallback_id, b"#!/bin/sh\nprintf '%s\\n' \"$FAKE_UID\"\n");
        write_executable(
            &runuser,
            b"#!/bin/sh\n[ \"$1\" = -u ] && [ \"$2\" = qb-manager ] && [ \"$3\" = -- ] || exit 91\nshift 3\nQB_WRAPPER_VIA=runuser exec \"$@\"\n",
        );
        write_executable(
            &manager,
            b"#!/bin/sh\nprintf 'via=%s\\n' \"${QB_WRAPPER_VIA:-direct}\"\nfor argument in \"$@\"; do printf 'arg=%s\\n' \"$argument\"; done\n",
        );

        let transformed = ROOT_AWARE_QB_WRAPPER
            .replace("/usr/bin/id", primary_id.to_str().unwrap())
            .replace("/bin/id", fallback_id.to_str().unwrap())
            .replace("/usr/sbin/runuser", runuser.to_str().unwrap())
            .replace("/sbin/runuser", runuser.to_str().unwrap())
            .replace("/usr/local/bin/qb-manager", manager.to_str().unwrap());
        write_executable(&wrapper, transformed.as_bytes());
        let output = Command::new("/bin/sh")
            .arg(&wrapper)
            .args(args)
            .env("FAKE_UID", uid.to_string())
            .output()
            .expect("execute wrapper dispatch harness");
        assert!(
            output.status.success(),
            "status={:?} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn root_aware_wrapper_dispatches_with_the_expected_identity_and_argv() {
        assert_eq!(
            run_wrapper_dispatch_harness(0, &["status", "--json"]),
            "via=runuser\narg=status\narg=--json\n"
        );
        assert_eq!(
            run_wrapper_dispatch_harness(
                0,
                &[
                    "--config",
                    "/etc/qb-manager/config.yaml",
                    "uninstall",
                    "--dry-run",
                ],
            ),
            "via=direct\narg=--config\narg=/etc/qb-manager/config.yaml\narg=uninstall\narg=--dry-run\n"
        );
        assert_eq!(
            run_wrapper_dispatch_harness(1000, &["status", "--once"]),
            "via=direct\narg=status\narg=--once\n"
        );
        assert_eq!(
            run_wrapper_dispatch_harness(1000, &["uninstall", "--dry-run"]),
            "via=direct\narg=uninstall\narg=--dry-run\n"
        );
    }

    #[test]
    fn installers_use_and_verify_the_canonical_wrapper_file() {
        let installer = include_str!("../scripts/install.sh");
        assert!(installer.contains("QB_WRAPPER=$SOURCE_ROOT/scripts/qb-wrapper.sh"));
        assert!(installer.contains("cmp -s \"$QB_WRAPPER\" /usr/local/bin/qb"));
        assert!(installer.contains("cmp -s \"$QB_WRAPPER\" \"$QB_COMMAND_TEMP\""));

        let atomic = include_str!("../scripts/deploy-atomic.sh");
        assert!(atomic.contains("$STAGE/scripts/qb-wrapper.sh"));
        assert!(atomic.contains("install -m 0755 \"$FINAL/scripts/qb-wrapper.sh\""));
        assert!(atomic.contains("cmp -s \"$FINAL/scripts/qb-wrapper.sh\""));
    }

    #[test]
    fn legacy_libexec_without_manifest_is_preserved_for_manual_review() {
        let fixture = Fixture::new();
        fs::create_dir_all(&fixture.layout.libexec_root).unwrap();
        fs::write(
            fixture.layout.libexec_root.join("soak-monitor.sh"),
            "#!/bin/sh\n",
        )
        .unwrap();
        let mut host = fixture.host();

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(!report.ok);
        assert!(fixture.layout.libexec_root.exists());
        assert!(report
            .manual_cleanup
            .iter()
            .any(|command| command.contains("/usr/local/libexec/qb-manager")));
    }

    #[test]
    fn unknown_command_and_external_current_link_fail_closed_but_cleanup_continues() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.layout.qb_command.parent().unwrap()).unwrap();
        write_executable(&fixture.layout.qb_command, b"#!/bin/sh\necho unrelated\n");
        fs::create_dir_all(&fixture.layout.install_root).unwrap();
        let external = fixture.media.join("external-binary");
        fs::write(&external, "do not touch").unwrap();
        symlink(&external, &fixture.layout.current).unwrap();
        let mut host = fixture.host();

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(!report.ok);
        assert!(fixture.layout.qb_command.exists());
        assert!(fixture.layout.current.exists());
        assert!(external.exists());
        assert!(host.calls.iter().any(|call| call == &["daemon-reload"]));
        assert!(report
            .manual_cleanup
            .iter()
            .any(|command| command.contains("/usr/local/bin/qb")));
    }

    #[test]
    fn symlinked_install_root_never_traverses_into_an_external_release_tree() {
        let fixture = Fixture::new();
        let external_root = fixture.media.join("external-install-root");
        let external_release = external_root
            .join("releases")
            .join("2.0.0-rc.1-0123456789ab");
        fs::create_dir_all(&external_release).unwrap();
        write_executable(&external_release.join("qb-manager"), b"\x7fELFexternal");
        fs::write(external_release.join("payload"), "must survive").unwrap();
        fs::create_dir_all(fixture.layout.install_root.parent().unwrap()).unwrap();
        symlink(&external_root, &fixture.layout.install_root).unwrap();
        let mut host = fixture.host();

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(!report.ok);
        assert!(fixture.layout.install_root.is_symlink());
        assert!(external_release.join("qb-manager").is_file());
        assert!(external_release.join("payload").is_file());
        assert!(report.actions.iter().any(|action| {
            action.operation == "inspect install root" && action.status == ActionStatus::Failed
        }));
    }

    #[test]
    fn purge_requires_yes_before_any_mutation() {
        let fixture = Fixture::new();
        fixture.install_v2();
        fixture.create_internal_data();
        let mut host = fixture.host();
        let options = UninstallOptions {
            purge: true,
            ..UninstallOptions::default()
        };

        let report = uninstall_with(&fixture.layout, &mut host, &options);

        assert!(!report.ok);
        assert!(host.calls.is_empty());
        assert!(fixture.layout.manager_command.exists());
        assert!(fixture.layout.state_root.exists());
    }

    #[test]
    fn purge_removes_only_internal_roots_and_keeps_external_storage_and_identity() {
        let fixture = Fixture::new();
        fixture.install_v2();
        fixture.create_internal_data();
        fs::write(fixture.media.join("movie.mkv"), "media").unwrap();
        fs::write(fixture.workspace.join("payload"), "workspace").unwrap();
        let mut host = fixture.host();
        let options = UninstallOptions {
            purge: true,
            yes: true,
            ..UninstallOptions::default()
        };

        let report = uninstall_with(&fixture.layout, &mut host, &options);

        assert!(report.ok, "{report:#?}");
        for path in fixture.layout.internal_data_roots() {
            assert!(!path.exists());
        }
        assert!(fixture.media.join("movie.mkv").is_file());
        assert!(fixture.workspace.join("payload").is_file());
        assert!(report
            .preserved
            .iter()
            .any(|item| item.item.contains("service user")));
    }

    #[test]
    fn purge_refuses_symlinked_internal_root_without_touching_target() {
        let fixture = Fixture::new();
        let external = fixture.media.join("external-state");
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("state.db"), "keep").unwrap();
        fs::create_dir_all(fixture.layout.state_root.parent().unwrap()).unwrap();
        symlink(&external, &fixture.layout.state_root).unwrap();
        let mut host = fixture.host();
        let options = UninstallOptions {
            purge: true,
            yes: true,
            ..UninstallOptions::default()
        };

        let report = uninstall_with(&fixture.layout, &mut host, &options);

        assert!(!report.ok);
        assert!(fixture.layout.state_root.is_symlink());
        assert!(external.join("state.db").is_file());
    }

    #[test]
    fn dry_run_plans_without_mutating_and_still_requires_root() {
        let fixture = Fixture::new();
        fixture.install_v2();
        let mut host = fixture.host();
        let options = UninstallOptions {
            dry_run: true,
            ..UninstallOptions::default()
        };

        let report = uninstall_with(&fixture.layout, &mut host, &options);
        assert!(report.ok, "{report:#?}");
        assert!(fixture.layout.manager_command.exists());
        assert!(host.calls.is_empty());
        assert!(report
            .actions
            .iter()
            .any(|action| action.status == ActionStatus::Planned));

        let mut non_root = FakeHost {
            uid: 1000,
            ..fixture.host()
        };
        let report = uninstall_with(&fixture.layout, &mut non_root, &options);
        assert!(!report.ok);
        assert!(non_root.calls.is_empty());
    }

    #[test]
    fn missing_or_custom_config_never_blocks_or_expands_uninstall() {
        let fixture = Fixture::new();
        fixture.install_v2();
        let missing = fixture.media.join("missing-config.yaml");
        let mut host = fixture.host();
        let options = UninstallOptions {
            config_path: missing.clone(),
            ..UninstallOptions::default()
        };

        let report = uninstall_with(&fixture.layout, &mut host, &options);

        assert!(report.ok, "{report:#?}");
        assert!(!missing.exists());
        assert!(report
            .preserved
            .iter()
            .any(|item| item.path.as_ref() == Some(&missing)));
    }

    #[test]
    fn failed_stop_aborts_before_disabling_or_deleting_anything() {
        let fixture = Fixture::new();
        fixture.install_v2();
        fixture.create_internal_data();
        let mut host = fixture.host();
        host.outcomes.insert(
            "stop qb-manager.service".to_string(),
            CommandOutcome::Exited {
                success: false,
                detail: "Failed to connect to bus: connection refused".to_string(),
            },
        );

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(!report.ok);
        assert!(fixture.layout.manager_command.exists());
        assert!(fixture.layout.system_unit.exists());
        assert!(fixture.layout.state_root.exists());
        assert_eq!(
            host.calls,
            vec![
                vec!["show", "--property=Version", "--value"],
                vec!["stop", SERVICE],
            ]
        );
        assert!(report
            .manual_cleanup
            .contains(&"sudo systemctl stop qb-manager.service".to_string()));
    }

    #[test]
    fn systemctl_manager_preflight_failures_abort_before_any_mutation() {
        let failures = [
            CommandOutcome::InvocationFailed {
                detail: "systemctl executable is unavailable".to_string(),
            },
            CommandOutcome::InvocationFailed {
                detail: "spawn external process: permission denied".to_string(),
            },
            CommandOutcome::InvocationFailed {
                detail: "external process timed out after 15s".to_string(),
            },
            CommandOutcome::Exited {
                success: false,
                detail: "Failed to connect to bus: no such file or directory".to_string(),
            },
        ];

        for outcome in failures {
            let fixture = Fixture::new();
            fixture.install_v2();
            fixture.create_internal_data();
            let mut host = fixture.host();
            host.outcomes
                .insert(SYSTEMCTL_MANAGER_PROBE.join(" "), outcome);
            let options = UninstallOptions {
                purge: true,
                yes: true,
                ..UninstallOptions::default()
            };

            let report = uninstall_with(&fixture.layout, &mut host, &options);

            assert!(!report.ok, "{report:#?}");
            assert_eq!(
                host.calls,
                vec![vec!["show", "--property=Version", "--value"]]
            );
            assert!(fixture.layout.manager_command.exists());
            assert!(fixture.layout.system_unit.exists());
            assert!(fixture.layout.current.exists());
            for path in fixture.layout.internal_data_roots() {
                assert!(path.join("data").is_file());
            }
        }
    }

    #[test]
    fn invocation_failure_can_never_impersonate_an_absent_unit() {
        let fixture = Fixture::new();
        fixture.install_v2();
        fixture.create_internal_data();
        let mut host = fixture.host();
        host.outcomes.insert(
            "stop qb-manager.service".to_string(),
            CommandOutcome::InvocationFailed {
                detail: "spawn external process: No such file; Unit qb-manager.service not loaded"
                    .to_string(),
            },
        );
        let options = UninstallOptions {
            purge: true,
            yes: true,
            ..UninstallOptions::default()
        };

        let report = uninstall_with(&fixture.layout, &mut host, &options);

        assert!(!report.ok, "{report:#?}");
        assert!(fixture.layout.manager_command.exists());
        assert!(fixture.layout.system_unit.exists());
        assert!(fixture.layout.state_root.join("data").is_file());
        assert_eq!(
            host.calls,
            vec![
                vec!["show", "--property=Version", "--value"],
                vec!["stop", SERVICE],
            ]
        );
        assert!(report.actions.iter().any(|action| {
            action.operation == "stop service" && action.status == ActionStatus::Failed
        }));
    }

    #[test]
    fn explicit_absence_from_an_executed_systemctl_is_safe() {
        let fixture = Fixture::new();
        fixture.install_v2();
        let mut host = fixture.host();
        host.outcomes.insert(
            "stop qb-manager.service".to_string(),
            CommandOutcome::Exited {
                success: false,
                detail: "Failed to stop qb-manager.service: Unit qb-manager.service not loaded."
                    .to_string(),
            },
        );

        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        assert!(report.ok, "{report:#?}");
        assert!(!fixture.layout.manager_command.exists());
        assert!(report.actions.iter().any(|action| {
            action.operation == "stop service" && action.status == ActionStatus::Skipped
        }));
    }

    #[test]
    fn later_systemctl_invocation_failures_block_purge() {
        for command in ["disable qb-manager.service", "daemon-reload"] {
            let fixture = Fixture::new();
            fixture.install_v2();
            fixture.create_internal_data();
            let mut host = fixture.host();
            host.outcomes.insert(
                command.to_string(),
                CommandOutcome::InvocationFailed {
                    detail: "external process timed out".to_string(),
                },
            );
            let options = UninstallOptions {
                purge: true,
                yes: true,
                ..UninstallOptions::default()
            };

            let report = uninstall_with(&fixture.layout, &mut host, &options);

            assert!(!report.ok, "{report:#?}");
            for path in fixture.layout.internal_data_roots() {
                assert!(path.join("data").is_file(), "{}", path.display());
            }
        }
    }

    #[test]
    fn json_report_is_plain_and_contains_preservation_contract() {
        let fixture = Fixture::new();
        let mut host = fixture.host();
        let report = uninstall_with(&fixture.layout, &mut host, &UninstallOptions::default());

        let json = serde_json::to_string_pretty(&report).unwrap();
        assert!(!json.contains('\u{1b}'));
        assert!(json.contains("media, downloads"));
        assert!(json.contains("service user and group"));
    }

    #[test]
    fn mountinfo_path_decoder_is_lossless_and_rejects_invalid_octal() {
        assert_eq!(
            decode_mountinfo_path(r#"/var/lib/qb\040manager\134state"#),
            Some(PathBuf::from("/var/lib/qb manager\\state"))
        );
        assert_eq!(decode_mountinfo_path(r#"/tmp/bad\777path"#), None);
        assert_eq!(decode_mountinfo_path(r#"/tmp/bad\09xpath"#), None);
    }
}
