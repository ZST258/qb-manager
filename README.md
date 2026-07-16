# qb-manager

[简体中文](README.zh-CN.md) · English

`qb-manager` is a safety-first qBittorrent archive manager for large, slow disks. It watches a
qBittorrent 4.x/5.x instance, receives completion hooks from Docker deployments, and performs
bounded archive, media, duplicate, and dead-torrent workflows.

The default configuration is observe-only. A mutation is allowed only when the service is in
`active` mode and the torrent has every tag in `safety.required_tags` (default: `qb-manager`).

## Why it exists

- Keep qBittorrent responsive on rotational or low-IO storage: incremental API sync, one HDD-heavy
  operation by default, cached library indexes, and bounded media probes.
- Make archive operations recoverable: SQLite WAL state, an exact qBittorrent file manifest,
  atomic same-filesystem rename, staged cross-filesystem copy, and startup reconciliation.
- Make destructive actions reviewable: escaped Telegram HTML cards, an allowed-user list,
  immediate callback acknowledgement, five-minute two-step confirmation, and live revalidation.
- Keep Docker hooks reliable: qBittorrent writes one atomic event file to a shared inbox; the host
  or manager container imports it into SQLite before removing the file.

## Safety model

New installations cannot mutate qBittorrent or files.

1. `safety.mode` starts as `observe`.
2. Archive, dead-torrent, codec, duplicate, skip-small-file, and faststart features start disabled.
3. Active mutations require all configured tags on the live torrent.
4. Telegram never deletes a local directory directly. It re-fetches the torrent, validates its
   tags and canonical path, then asks qBittorrent to delete it.
5. Archive destination conflicts fail by default; directories are never merged.
6. Dead-torrent deletion is audited before the qBittorrent API call.

Read [Architecture](docs/architecture.md) for the invariants and failure model.

## Quick start

Requirements: Linux, qBittorrent with Web API v2, and optionally `ffprobe`/`ffmpeg` for media
features. Prebuilt releases target Linux x86_64 and aarch64.

```bash
# Create a private, observe-only starter config. Existing files are never overwritten.
qb-manager init --output ./config.yaml

# Edit endpoint, host paths, path_map, and credential-file paths.
qb-manager --config ./config.yaml doctor

# Pure read-only plan: no SQLite, hooks, Telegram, qB writes, or filesystem writes.
qb-manager --config ./config.yaml run --once --dry-run

qb-manager --config ./config.yaml status
qb-manager --config ./config.yaml run
```

The release installer also creates the short `qb` command:

```bash
qb find SSIS-522
qb check <torrent-hash>
qb optimize /srv/media/incoming --dry-run
qb jobs list
```

Do not change `safety.mode` to `active` until `doctor` and the pure dry-run match your intended
scope. Tag only the torrents that this service should manage.

## qBittorrent in Docker

Mount [scripts/on-finished.sh](scripts/on-finished.sh) into the qBittorrent container and share the
configured inbox with `qb-manager`:

```text
qBittorrent → Options → Downloads → Run external program on torrent finished
/scripts/on-finished.sh "%I"
```

The hook only validates the hash and atomically writes a versioned JSON event. It does not need the
`qb-manager` binary or network access. The default container inbox is
`/downloads/.qb-manager/inbox`; map it to `hooks.finished.inbox_dir` on the manager side.

See [Deployment](docs/deployment.md) for systemd and Compose examples.

## Telegram HTML interface

Telegram messages use `parse_mode: HTML` and a consistent operational-card layout:

- status icon and localized title;
- instance, torrent name, hash, and destination as structured fields;
- escaped `<pre>` details for errors or probe reports;
- a concise risk note and localized inline buttons.

All torrent names, paths, qB responses, and process errors are HTML-escaped. Destructive buttons
are available only to `allowed_user_ids` and lead to a separate confirmation card. Callback state
and Telegram offsets survive restarts; a crash during deletion is marked for review and is never
blindly replayed.

## Features

- Archive after qB stops seeding (`stoppedUP` on qB 5.x, `pausedUP` on qB 4.x).
- Durable completion-hook ingestion with retry, exponential backoff, quarantine, and dead letter.
- Continuous dead-torrent observation; progress or state recovery resets the timer.
- Duplicate checks against qB and a cached top-level library index.
- Optional small-file priority filtering through qB before download.
- Optional Direct Play codec checks and copy-remux faststart, with hard process timeouts.
- Durable Telegram outbox and idempotent notification keys.
- Human and JSON output for `status`, `doctor`, and `jobs list`.

## Documentation

- [Configuration reference](docs/configuration.md)
- [Deployment: systemd and Docker Compose](docs/deployment.md)
- [Architecture and performance model](docs/architecture.md)
- [Recovery and durable jobs](docs/recovery.md)
- [Security policy](SECURITY.md)
- [Contributing](CONTRIBUTING.md)

Chinese versions are linked from each document.

## Build

The minimum supported Rust version is 1.88.

```bash
cargo build --release
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

For a deployment-specific native build:

```bash
./scripts/build-native.sh
```

## Project status

`0.1.x` is the first public release line. Configuration is versioned, but the application is not
published as a stable Rust library API. Review [CHANGELOG.md](CHANGELOG.md) before upgrading.

## License

MIT. See [LICENSE](LICENSE).
