# qb-manager

[简体中文](README.zh-CN.md) · English

`qb-manager` is a safety-first qBittorrent archive manager for large, slow disks. It watches a
qBittorrent 4.x/5.x instance, receives download-complete hooks from Docker deployments, and
performs bounded archive, media, duplicate, and dead-torrent workflows across local and
rclone-mounted media libraries.

The default configuration is observe-only. A mutation is allowed only when the service is in
`active` mode and the torrent has every tag in `safety.required_tags` (default: `qb-manager`).

## Why it exists

- Keep qBittorrent responsive on rotational or low-IO storage: incremental API sync, one HDD-heavy
  operation by default, cached library indexes, and bounded media probes.
- Make archive operations recoverable: SQLite WAL state, an exact qBittorrent file manifest,
  atomic same-filesystem rename, staged cross-filesystem copy, and startup reconciliation.
- Route download-complete torrents across multiple local or rclone-mounted libraries, with a
  global target and durable per-torrent overrides. An unavailable target fails closed instead of
  silently using another library.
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
features. A cloud archive additionally needs rclone and an existing host-managed rclone mount.
Prebuilt releases target Linux x86_64 and aarch64; the container image includes rclone.

```bash
# Create a private, observe-only starter config. Existing files are never overwritten.
qb-manager init --output ./config.yaml

# Init also creates ./libraries.yaml. Edit its initial local library, then edit
# endpoint, host paths, path_map, and credential-file paths in config.yaml.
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
qb lib list
```

`qb status` separates `downloading`, `seeding`, and `archive_ready`. A 100%-downloaded torrent
that is still uploading remains `seeding`; it becomes `archive_ready` only after qBittorrent stops
it (`stoppedUP`, or `pausedUP` on qBittorrent 4.x).

Do not change `safety.mode` to `active` until `doctor` and the pure dry-run match your intended
scope. Tag only the torrents that this service should manage.

## Multiple media libraries

The main v2 configuration points to an independently maintained `libraries.yaml` catalog. Local
libraries use normal filesystem archive transactions. An `rclone_mount` library uses its mount for
media access and liveness checks, while the rclone CLI performs indexing, remote staging,
verification, and commit. The mount itself must be started and monitored outside qb-manager.

The low-I/O cloud proof checks paths and lengths rather than media bytes, so it cannot detect
same-length corruption; cloud archives also omit empty directories and filesystem metadata—see the
[rclone integrity boundary](docs/configuration.md#rclone-mounted-libraries).

```bash
qb lib add local local-backup --path /srv/media/backup --name "Local backup"
qb lib add rclone cloud-backup --mount /srv/rclone/backup \
  --remote 'backup:Media' --rclone-config /etc/rclone/rclone.conf --name "Cloud backup"
qb lib list

# Change the eventual archive target for every torrent without an override.
qb lib use cloud-backup

# Route one or more downloading/seeding torrents independently.
qb lib assign local-main <full-hash-or-unique-prefix> [<another-torrent>...]
qb lib assignments
qb lib unassign <full-hash-or-unique-prefix> [<another-torrent>...]

# Also invalidate every existing per-torrent override.
qb lib use local-main --all
```

`use` and `assign` change where eligible torrents will eventually be archived; they never move
their current qBittorrent download or seeding paths. Existing overrides survive a normal `use` and
are invalidated only by `use --all`. Once an archive transaction detaches from qB, its recorded
target is immutable. If that target is offline or read-only, source data is retained and the job
waits for recovery or an operator decision—there is no automatic fallback.

See [Configuration](docs/configuration.md#media-library-catalog-and-routing) for every `qb lib`
command and the remote commit guarantees.

## qBittorrent in Docker

Mount [scripts/on-finished.sh](scripts/on-finished.sh) into the qBittorrent container and share the
configured inbox with `qb-manager`:

```text
qBittorrent → Options → Downloads → Run external program on torrent finished
/scripts/on-finished.sh "%I"
```

The download-complete hook only validates the hash and atomically writes a versioned JSON event. It
does not need the `qb-manager` binary or network access. The default container inbox is
`/downloads/.qb-manager/inbox`; map it to `hooks.finished.inbox_dir` on the manager side.

See [Deployment](docs/deployment.md) for systemd and Compose examples.

## Telegram HTML interface

Telegram messages use `parse_mode: HTML` and a consistent operational-card layout:

- status icon and localized title;
- instance, torrent name, hash, and destination as structured fields;
- library ID/type, remote verification result, and a source-retention safety note on failures;
- escaped `<pre>` details for errors or probe reports;
- a concise risk note and localized inline buttons.

All torrent names, paths, qB responses, and process errors are HTML-escaped. Destructive buttons
are available only to `allowed_user_ids` and lead to a separate confirmation card. Callback state
and Telegram offsets survive restarts; a crash during deletion is marked for review and is never
blindly replayed.

## Features

- Archive after qB stops seeding (`stoppedUP` on qB 5.x, `pausedUP` on qB 4.x).
- Multiple local/rclone-mounted libraries with CLI-managed global and per-torrent routing.
- Durable download-complete hook ingestion with retry, exponential backoff, quarantine, and dead
  letter.
- Continuous dead-torrent observation; progress or state recovery resets the timer.
- Duplicate checks against qB and cached per-library indexes, retaining stale snapshots when a
  cloud library is temporarily offline.
- Optional small-file priority filtering through qB before download.
- Optional Direct Play codec checks and copy-remux faststart, with hard process timeouts.
- Durable Telegram outbox and idempotent notification keys.
- Library-aware output for `find`, `status`, and `doctor`; `jobs list --json` exposes immutable
  library snapshots for recovery, and status/diagnostic commands retain JSON modes.

## Documentation

- [Configuration reference](docs/configuration.md)
- [Media-library catalog example](libraries.example.yaml)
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

`0.2.x` introduces the version 2 multi-library catalog. The project is still pre-1.0 and is not
published as a stable Rust library API. Review [CHANGELOG.md](CHANGELOG.md) before upgrading.

## License

MIT. See [LICENSE](LICENSE).
