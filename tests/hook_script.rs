#![cfg(unix)]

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
