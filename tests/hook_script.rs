#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn finished_hook_atomically_writes_a_versioned_event() {
    let root = tempfile::tempdir().unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/on-finished.sh");
    let hash = "a".repeat(40);
    let output = Command::new("sh")
        .arg(script)
        .arg(&hash)
        .env("QB_MANAGER_HOOK_DIR", root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let entries: Vec<_> = std::fs::read_dir(root.path()).unwrap().flatten().collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]
            .path()
            .extension()
            .and_then(|value| value.to_str()),
        Some("job")
    );
    let value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(entries[0].path()).unwrap()).unwrap();
    assert_eq!(value["version"], 1);
    assert_eq!(value["event"], "torrent_finished");
    assert_eq!(value["hash"], hash);
    assert!(value["created_at"].as_i64().is_some());
    assert_eq!(
        std::fs::metadata(entries[0].path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn finished_hook_shared_group_commit_is_group_writable_without_other_access() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o2770)).unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/on-finished.sh");
    let output = Command::new("sh")
        .arg(script)
        .arg("b".repeat(40))
        .env("QB_MANAGER_HOOK_DIR", root.path())
        .env("QB_MANAGER_HOOK_ACCESS", "shared_group")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let event = std::fs::read_dir(root.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        std::fs::metadata(event).unwrap().permissions().mode() & 0o777,
        0o660
    );
    assert_eq!(
        std::fs::metadata(root.path()).unwrap().permissions().mode() & 0o7777,
        0o2770
    );
}

#[test]
fn finished_hook_rejects_untrusted_hash_input() {
    let root = tempfile::tempdir().unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/on-finished.sh");
    let output = Command::new("sh")
        .arg(script)
        .arg("abc;touch-pwned")
        .env("QB_MANAGER_HOOK_DIR", root.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}
