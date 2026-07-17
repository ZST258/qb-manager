# Contributing

[简体中文](CONTRIBUTING.zh-CN.md) · English

Thanks for helping make `qb-manager` safer and easier to operate.

## Before opening a change

- Use a GitHub issue for feature scope or behavior changes.
- Use the private security process in [SECURITY.md](SECURITY.md) for vulnerabilities.
- Never include real qB API keys, Telegram tokens, torrent names, private paths, or production
  SQLite files in tests, commits, screenshots, or logs.
- Preserve observe-first defaults and required-tag boundaries.

## Development

The minimum Rust version is 1.88.

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --all-features --locked
cargo test --doc --all-features --locked
scripts/check-docs.sh
scripts/check-release.sh
cargo run -- --help
```

Use temporary directories and synthetic hashes in tests. Changes to archive, delete, hooks,
credentials, Telegram callbacks, or path mapping require tests for the failure path as well as the
success path. A dry-run must have zero write side effects.

Keep modules focused. qB transport belongs in `qb`, durable transitions in `state`, Telegram
rendering in `notify`, authorization/destructive workflow in `telegram_actions`, and filesystem
transaction logic in `archive`.

No change may weaken the unified mutation gate, authoritative-snapshot requirement, exact-hash
absence checks, or canonical strict-descendant path boundary. Performance changes should include
the 1k/10k or targeted 100k-index benchmark case that they affect.

## Documentation

User-facing behavior should update both English and Simplified Chinese core documents. CLI and
configuration keys remain English. Telegram copy must be added in both languages and all dynamic
content must pass through the HTML card renderer.

## Pull requests

Keep commits reviewable and explain:

- the user-visible outcome;
- safety and recovery implications;
- disk/CPU impact on the default HDD profile;
- tests performed;
- migration or rollback steps.

By contributing, you agree that your contribution is licensed under the repository's MIT license
and to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
