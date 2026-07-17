use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::FinishedHookAccess;
use crate::state::StateStore;

const MAX_HOOK_FILE_BYTES: u64 = 16 * 1024;
const MAX_HOOK_FILES_PER_PASS: usize = 256;
const MAX_HOOK_DIRECTORY_ENTRIES_PER_PASS: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEnvelope {
    pub version: u32,
    pub event: String,
    pub hash: String,
    pub created_at: i64,
}

pub struct HookWatcher {
    _watcher: RecommendedWatcher,
}

impl HookWatcher {
    pub fn start(inbox: &Path, wake: tokio::sync::mpsc::Sender<()>) -> notify::Result<Self> {
        let watched_inbox = inbox.to_path_buf();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event
                    .as_ref()
                    .is_ok_and(|event| is_relevant_event(event, &watched_inbox))
                {
                    let _ = wake.try_send(());
                }
            })?;
        watcher.watch(inbox, RecursiveMode::NonRecursive)?;
        Ok(Self { _watcher: watcher })
    }
}

pub fn ensure_inbox(path: &Path) -> Result<()> {
    ensure_inbox_with_access(path, FinishedHookAccess::Private)
}

pub fn ensure_inbox_with_access(path: &Path, access: FinishedHookAccess) -> Result<()> {
    ensure_real_directory(path, "hook inbox", access)
}

fn is_relevant_event(event: &Event, inbox: &Path) -> bool {
    let kind_matches = matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
            | EventKind::Any
    );
    kind_matches
        && event.paths.iter().any(|path| {
            path.parent() == Some(inbox)
                && path.extension().and_then(|value| value.to_str()) == Some("job")
        })
}

pub fn import_inbox(inbox: &Path, state: &StateStore) -> Result<usize> {
    if !validate_real_directory(inbox, "hook inbox")? {
        return Ok(0);
    }
    let mut imported = 0;
    let mut processed = 0;
    for entry in bounded_directory_entries(inbox)
        .with_context(|| format!("read inbox {}", inbox.display()))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn!(error = %error, "read hook inbox entry failed");
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("job") {
            if should_quarantine_unexpected_entry(&path) {
                warn!(path = %path.display(), "quarantine unexpected hook inbox entry");
                quarantine(&path)?;
            }
            continue;
        }
        if processed >= MAX_HOOK_FILES_PER_PASS {
            break;
        }
        processed += 1;
        match import_one(&path, state) {
            Ok(was_new) => {
                fs::remove_file(&path)
                    .with_context(|| format!("remove imported event {}", path.display()))?;
                imported += usize::from(was_new);
            }
            Err(error) => {
                warn!(path = %path.display(), error = %format!("{error:#}"), "quarantine invalid hook event");
                quarantine(&path)?;
            }
        }
    }
    if imported > 0 {
        info!(imported, "hook events imported into durable state");
    }
    Ok(imported)
}

pub fn import_legacy_inbox(download_dir: &Path, state: &StateStore) -> Result<usize> {
    let legacy = download_dir.join(".qb-manager-queue");
    if !validate_real_directory(&legacy, "legacy hook inbox")? {
        return Ok(0);
    }
    let mut imported = 0;
    let mut processed = 0;
    for entry in bounded_directory_entries(&legacy)? {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(_) => continue,
        };
        if path.extension().and_then(|value| value.to_str()) != Some("job") {
            if should_quarantine_unexpected_entry(&path) {
                warn!(path = %path.display(), "quarantine unexpected legacy hook entry");
                quarantine(&path)?;
            }
            continue;
        }
        if processed >= MAX_HOOK_FILES_PER_PASS {
            break;
        }
        processed += 1;
        let raw = match read_regular_bounded(&path) {
            Ok(raw) => raw,
            Err(error) => {
                warn!(path = %path.display(), error = %format!("{error:#}"), "quarantine invalid legacy hook event");
                quarantine(&path)?;
                continue;
            }
        };
        let hash = raw.lines().next().unwrap_or("").trim().to_ascii_lowercase();
        if !valid_hash(&hash) {
            quarantine(&path)?;
            continue;
        }
        let id = format!(
            "legacy:{}",
            path.file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(&hash)
        );
        if state.enqueue_hook_event(&id, "torrent_finished", &hash)? {
            imported += 1;
        }
        fs::remove_file(path)?;
    }
    Ok(imported)
}

fn bounded_directory_entries(path: &Path) -> std::io::Result<std::iter::Take<fs::ReadDir>> {
    Ok(fs::read_dir(path)?.take(MAX_HOOK_DIRECTORY_ENTRIES_PER_PASS))
}

fn should_quarantine_unexpected_entry(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if name == "quarantine" {
        return false;
    }
    // The producer commits with an atomic .tmp -> .job rename. Do not race a currently written
    // temporary file, but eventually quarantine abandoned temps so they cannot starve later jobs.
    if name.starts_with('.') && path.extension().and_then(|value| value.to_str()) == Some("tmp") {
        return fs::symlink_metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= std::time::Duration::from_secs(5 * 60));
    }
    true
}

fn import_one(path: &Path, state: &StateStore) -> Result<bool> {
    let raw = read_regular_bounded(path)?;
    let envelope: HookEnvelope = serde_json::from_str(&raw).context("parse hook JSON")?;
    if envelope.version != 1 {
        anyhow::bail!("unsupported hook version {}", envelope.version);
    }
    if envelope.event != "torrent_finished" {
        anyhow::bail!("unsupported hook event {}", envelope.event);
    }
    let hash = envelope.hash.to_ascii_lowercase();
    if !valid_hash(&hash) {
        anyhow::bail!("invalid torrent hash");
    }
    let id = path
        .file_stem()
        .and_then(|value| value.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    state.enqueue_hook_event(&id, &envelope.event, &hash)
}

fn read_regular_bounded(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect hook event {}", path.display()))?;
    if !metadata.file_type().is_file() {
        anyhow::bail!("hook event must be a regular file");
    }
    if metadata.len() > MAX_HOOK_FILE_BYTES {
        anyhow::bail!("hook event exceeds {MAX_HOOK_FILE_BYTES} byte limit");
    }

    // Re-check the byte count while reading because a producer can still append after metadata.
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    fs::File::open(path)
        .with_context(|| format!("open hook event {}", path.display()))?
        .take(MAX_HOOK_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read hook event {}", path.display()))?;
    if bytes.len() as u64 > MAX_HOOK_FILE_BYTES {
        anyhow::bail!("hook event exceeds {MAX_HOOK_FILE_BYTES} byte limit");
    }
    String::from_utf8(bytes).context("hook event is not valid UTF-8")
}

pub fn valid_hash(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn quarantine(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let dir = parent.join("quarantine");
    ensure_real_directory(&dir, "hook quarantine", FinishedHookAccess::Private)?;
    // Do not reuse an untrusted filename: a 255-byte source component plus our suffix would be
    // impossible to rename on ext4 and could permanently starve later inbox entries.
    let destination = dir.join(format!("{}.invalid", uuid::Uuid::new_v4().simple()));
    fs::rename(path, &destination)?;
    Ok(destination)
}

fn ensure_real_directory(path: &Path, label: &str, access: FinishedHookAccess) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        anyhow::bail!("{label} must be an absolute normalized path");
    }

    // Check every existing ancestor before create_dir_all so a torrent-controlled symlink under
    // the download directory cannot redirect directory creation or the later chmod.
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    anyhow::bail!(
                        "{label} traverses a symlink or non-directory: {}",
                        current.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect {label} component {}", current.display()))
            }
        }
    }

    fs::create_dir_all(path).with_context(|| format!("create {label} {}", path.display()))?;
    if !validate_real_directory(path, label)? {
        anyhow::bail!("{label} disappeared after creation");
    }
    set_dir_permissions(path, access)?;
    Ok(())
}

fn validate_real_directory(path: &Path, label: &str) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {label} {}", path.display()))
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!("{label} is a symlink or non-directory: {}", path.display());
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("canonicalize {label} {}", path.display()))?;
    if canonical != path {
        anyhow::bail!("{label} must not traverse symlinks: {}", path.display());
    }
    Ok(true)
}

#[cfg(unix)]
fn set_dir_permissions(path: &Path, access: FinishedHookAccess) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let desired = match access {
        FinishedHookAccess::Private => 0o700,
        FinishedHookAccess::SharedGroup => 0o2770,
    };
    let current = fs::metadata(path)?.permissions().mode() & 0o7777;
    if current != desired {
        fs::set_permissions(path, fs::Permissions::from_mode(desired))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_dir_permissions(_path: &Path, _access: FinishedHookAccess) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_v1_and_v2_hash_lengths() {
        assert!(valid_hash(&"a".repeat(40)));
        assert!(valid_hash(&"0".repeat(64)));
        assert!(!valid_hash("../../etc/passwd"));
        assert!(!valid_hash(&"g".repeat(40)));
    }

    #[test]
    fn watcher_only_wakes_for_direct_committed_job_events() {
        use notify::event::{AccessKind, AccessMode, CreateKind, MetadataKind, RemoveKind};

        let inbox = Path::new("/downloads/.qb-manager/inbox");
        let job = inbox.join("event.job");
        let tmp = inbox.join(".event.tmp");
        let nested = inbox.join("nested/event.job");
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            EventKind::Any,
        ] {
            assert!(is_relevant_event(
                &Event::new(kind).add_path(job.clone()),
                inbox
            ));
        }
        for event in [
            Event::new(EventKind::Access(AccessKind::Open(AccessMode::Read))).add_path(job.clone()),
            Event::new(EventKind::Modify(ModifyKind::Metadata(
                MetadataKind::Permissions,
            )))
            .add_path(job.clone()),
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(job.clone()),
            Event::new(EventKind::Create(CreateKind::File)).add_path(tmp),
            Event::new(EventKind::Create(CreateKind::File)).add_path(nested),
            Event::new(EventKind::Any).add_path(inbox.to_path_buf()),
        ] {
            assert!(!is_relevant_event(&event, inbox));
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn watcher_wakes_once_for_tmp_commit_and_not_for_permission_metadata() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let inbox = root.path().join("inbox");
        ensure_inbox(&inbox).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let _watcher = HookWatcher::start(&inbox, tx).unwrap();
        let temporary = inbox.join(".event.tmp");
        let committed = inbox.join("event.job");

        fs::write(&temporary, b"partial").unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
                .await
                .is_err()
        );

        fs::rename(&temporary, &committed).unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .unwrap(),
            Some(())
        );
        while rx.try_recv().is_ok() {}

        fs::set_permissions(&committed, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv())
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn shared_group_inbox_is_setgid_without_other_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let inbox = root.path().join("inbox");
        ensure_inbox_with_access(&inbox, FinishedHookAccess::SharedGroup).unwrap();
        assert_eq!(
            fs::metadata(inbox).unwrap().permissions().mode() & 0o7777,
            0o2770
        );
    }

    #[test]
    fn imports_then_removes_event() {
        let temp = tempfile::tempdir().unwrap();
        let inbox = temp.path().join("inbox");
        ensure_inbox(&inbox).unwrap();
        let state = StateStore::open(&temp.path().join("state.db")).unwrap();
        let hash = "a".repeat(40);
        let envelope = HookEnvelope {
            version: 1,
            event: "torrent_finished".to_string(),
            hash,
            created_at: 1,
        };
        let path = inbox.join("test.job");
        fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        assert_eq!(import_inbox(&inbox, &state).unwrap(), 1);
        assert!(!path.exists());
        assert_eq!(state.pending_hook_events(10).unwrap().len(), 1);
    }

    #[test]
    fn oversized_event_is_quarantined_without_being_loaded() {
        let temp = tempfile::tempdir().unwrap();
        let inbox = temp.path().join("inbox");
        ensure_inbox(&inbox).unwrap();
        let state = StateStore::open(&temp.path().join("state.db")).unwrap();
        let path = inbox.join("oversized.job");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_HOOK_FILE_BYTES + 1).unwrap();

        assert_eq!(import_inbox(&inbox, &state).unwrap(), 0);
        assert!(!path.exists());
        assert_eq!(fs::read_dir(inbox.join("quarantine")).unwrap().count(), 1);
    }

    #[test]
    fn directory_scan_is_bounded_even_when_entries_are_not_jobs() {
        let temp = tempfile::tempdir().unwrap();
        let inbox = temp.path().join("inbox");
        ensure_inbox(&inbox).unwrap();
        for index in 0..=MAX_HOOK_DIRECTORY_ENTRIES_PER_PASS {
            fs::write(inbox.join(format!("ignored-{index}")), []).unwrap();
        }

        assert_eq!(
            bounded_directory_entries(&inbox).unwrap().count(),
            MAX_HOOK_DIRECTORY_ENTRIES_PER_PASS
        );
    }

    #[test]
    fn repeated_bounded_passes_do_not_permanently_starve_a_valid_job() {
        let temp = tempfile::tempdir().unwrap();
        let inbox = temp.path().join("inbox");
        ensure_inbox(&inbox).unwrap();
        let state = StateStore::open(&temp.path().join("state.db")).unwrap();

        for index in 0..(MAX_HOOK_DIRECTORY_ENTRIES_PER_PASS + 32) {
            fs::write(inbox.join(format!("unexpected-{index:04}")), []).unwrap();
        }
        let hash = "a".repeat(40);
        let envelope = HookEnvelope {
            version: 1,
            event: "torrent_finished".to_string(),
            hash,
            created_at: 1,
        };
        fs::write(
            inbox.join("valid.job"),
            serde_json::to_vec(&envelope).unwrap(),
        )
        .unwrap();

        let mut imported = 0;
        for _ in 0..5 {
            imported += import_inbox(&inbox, &state).unwrap();
        }

        assert_eq!(imported, 1);
        assert_eq!(state.pending_hook_events(10).unwrap().len(), 1);
        assert!(!inbox.join("valid.job").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_event_is_quarantined_without_following_it() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let inbox = temp.path().join("inbox");
        ensure_inbox(&inbox).unwrap();
        let state = StateStore::open(&temp.path().join("state.db")).unwrap();
        let target = temp.path().join("target");
        fs::write(&target, "sensitive contents").unwrap();
        let path = inbox.join("link.job");
        symlink(&target, &path).unwrap();

        assert_eq!(import_inbox(&inbox, &state).unwrap(), 0);
        assert_eq!(fs::read_to_string(&target).unwrap(), "sensitive contents");
        assert_eq!(fs::read_dir(inbox.join("quarantine")).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn inbox_rejects_symlinked_directory_components() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();

        let direct = temp.path().join("direct-link");
        symlink(&outside, &direct).unwrap();
        assert!(ensure_inbox(&direct).is_err());

        let parent = temp.path().join("linked-parent");
        symlink(&outside, &parent).unwrap();
        assert!(ensure_inbox(&parent.join("inbox")).is_err());
        assert!(!outside.join("inbox").exists());
    }
}
