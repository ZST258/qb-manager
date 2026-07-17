use std::process::Command;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_qb-manager")
}

#[test]
fn missing_config_is_not_loaded_before_dry_run_json() {
    let output = Command::new(binary())
        .args([
            "--config",
            "/definitely/missing/qb-manager-config.yaml",
            "--color",
            "always",
            "uninstall",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    assert!(report["preserved"].is_array());
    assert!(!stdout.contains('\u{1b}'));
    assert!(!stderr.contains('\u{1b}'));
    assert!(!stderr.contains("load config"), "{stderr}");
}

#[test]
fn purge_without_yes_refuses_before_actions() {
    let output = Command::new(binary())
        .args(["uninstall", "--dry-run", "--purge", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["failures"], 1);
    assert_eq!(report["actions"][0]["operation"], "precondition");
    let detail = report["actions"][0]["detail"].as_str().unwrap();
    assert!(
        detail.contains("--purge requires --yes") || detail.contains("must run as root"),
        "{detail}"
    );
}

#[test]
fn help_documents_linux_safety_and_purge_confirmation() {
    let output = Command::new(binary())
        .args(["uninstall", "--help"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "Linux/systemd",
        "--dry-run",
        "--json",
        "--purge",
        "--yes",
        "without touching media",
    ] {
        assert!(stdout.contains(expected), "missing {expected:?}: {stdout}");
    }
}
