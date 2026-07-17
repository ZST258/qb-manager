use std::process::Command;

#[test]
fn migrate_dry_run_never_prints_inline_credentials_or_writes_files() {
    let root = tempfile::tempdir().unwrap();
    let downloads = root.path().join("downloads");
    let library = root.path().join("library");
    let catalog = root.path().join("libraries.yaml");
    let config = root.path().join("config.yaml");
    std::fs::create_dir(&downloads).unwrap();
    std::fs::create_dir(&library).unwrap();

    let api_key = "INLINE_QB_API_KEY_MUST_NOT_BE_PRINTED";
    let password = "INLINE_QB_PASSWORD_MUST_NOT_BE_PRINTED";
    let bot_token = "INLINE_TELEGRAM_TOKEN_MUST_NOT_BE_PRINTED";
    let original = format!(
        r#"config_version: 1
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    allow_unauthenticated_localhost: true
  api_key: {api_key}
  username: legacy-user
  password: {password}
paths:
  download_dir: {}
  dest_dir: {}
libraries:
  catalog_file: {}
rules: {{}}
notifications:
  enabled: false
  telegram:
    bot_token: {bot_token}
"#,
        downloads.display(),
        library.display(),
        catalog.display(),
    );
    std::fs::write(&config, &original).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_qb-manager"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "lib",
            "migrate",
            "--dry-run",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "migration preview failed: {stderr}"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("config_body\tomitted"));
    assert!(stdout.contains("--- libraries.yaml"));
    assert!(stdout.contains("side_effects\tnone"));
    assert!(!stdout.contains("--- config.yaml"));
    for secret in [api_key, password, bot_token] {
        assert!(!stdout.contains(secret));
        assert!(!stderr.contains(secret));
    }

    assert!(!catalog.exists());
    assert!(!config.with_extension("yaml.v1.bak").exists());
    assert_eq!(std::fs::read_to_string(config).unwrap(), original);
}
