# qb-manager

[简体中文](README.zh-CN.md) · English

`qb-manager` is a safety-first archive orchestrator for qBittorrent 4.x/5.x. It is designed for
large rotational disks and low-IO servers, and manages recoverable archive workflows across local
and rclone-backed media libraries without interrupting active seeding.

New installations are observe-only. Mutations require `safety.mode: active` and every tag in
`safety.required_tags` (default: `qb-manager`).

The current source is `2.0.0`. Version 2 makes the archive workspace boundary explicit and
requires a catalog v1 to v2 migration before an existing installation is started with this binary.

New to qb-manager? Start with [Getting started](docs/getting-started.md). It walks through an
observe configuration, doctor, strict dry-run, and the read-only TUI without assuming knowledge of
the archive state machine.

## System overview

![qb-manager system architecture](docs/diagrams/system-architecture.en.svg)

[Open the editable Draw.io source](docs/diagrams/system-architecture.drawio)

- qBittorrent is synchronized incrementally through Web API v2; qB 4.x and 5.x state names are
  normalized at the boundary.
- The daemon coordinates library routing, archive recovery, media analysis, duplicate checks,
  dead-torrent observation, and Telegram notifications.
- SQLite WAL stores durable hooks, archive jobs, phase/file telemetry, retries, Telegram updates,
  actions, and notification delivery.
- Local libraries use filesystem transactions. `rclone_mount` libraries use the mount for media
  access and health checks, but use the rclone CLI for indexing and archive writes.

The default HDD profile permits one heavy disk operation at a time. The synchronization loop only
plans durable work; one archive worker and bounded background probe/index work share that disk
permit. Every archive phase is recoverable after restart.

## Safety and archive semantics

A torrent is eligible for archive only when all of these conditions hold:

1. Download is complete (`progress >= 1.0` and `amount_left <= 0`).
2. qBittorrent has stopped seeding it: `stoppedUP` on qB 5.x or `pausedUP` on qB 4.x.
3. The live torrent has every required management tag.
4. Its canonical mapped content path is strictly inside `paths.download_dir`.
5. Its selected library is enabled, archive-enabled, healthy, and writable.
6. Its qB file manifest has at least one file at or above `rules.min_file_size_mb` whose priority
   is not `0`.

`uploading`, `stalledUP`, `forcedUP`, `queuedUP`, and `checkingUP` are seeding states, not archive
completion. A Docker download-complete hook does not change that rule.

Before detach, qb-manager freezes the source identity and verifies the selected external workspace.
After detach, all workspace materialization, small-file cleanup, probing, and Faststart work happens below
`<workspace_root>/<job-id>/payload`; the media library is untouched until final publish:

```text
validate/freeze source → detach from qB (deleteFiles=false) → hardlink/copy to external workspace
  → verify → manifest small-file cleanup → conditional Faststart → verify
  → publish to media library → verify → identity-bound source/workspace cleanup
```

Local publish is a Linux atomic no-replace rename and requires the workspace and library root to be
on the same filesystem. Rclone archives upload the verified local payload directly to a sibling
`<media-code>.incomplete` directory. A `.ignore` guard keeps media scanners out until verification,
then a positively authenticated same-remote server-side directory rename publishes the complete
directory. qb-manager persists a native-publish proof before activation removes the guard. Recovery
remains bound to the job claim, completion marker, and publish proof; an uncertain rename is parked
for operator inspection and is never activated by an automatic retry. New transactions never read
from or write to a remote workspace; `remote_workspace_root` is retained only as compatibility
metadata for legacy catalogs and job snapshots.

Important destructive settings:

- `rules.min_file_size_mb` always controls exact-manifest deletion during archive. The separate
  `skip_small_files.enabled` flag only controls download-time qB priority filtering. Set
  `rules.min_file_size_mb: 0` to preserve every file during archive. If the captured manifest has
  no file both at/above the threshold and non-priority-`0`, archive is refused before detach and the
  torrent remains in qB.
- Faststart runs after detach only when `faststart.enabled`, `faststart.on_archive`, and its codec
  gate pass. If codec checks are enabled, the compatibility result must be `ok`.
- The default Faststart extensions are MP4/M4V/MOV. It performs stream copy, not transcoding.
  With `map_primary_av_only: true`, a remux keeps only the primary video and audio streams; extra
  audio tracks, subtitles, cover art, and attachments may be dropped.
- Archive conflicts fail by default and never merge directories. Before detach, an unavailable
  selected library leaves the torrent attached to qB. From `detaching` onward, the job preserves
  its current job-owned payload and evidence while retrying the captured backend; qb-manager never
  silently falls back to another library.

Read [Architecture](docs/architecture.md) for the transaction invariants and concurrency model.

## Quick start

Requirements: Linux, qBittorrent Web API v2, and optionally `ffprobe`/`ffmpeg` for media features.
Cloud archives additionally require rclone and an existing host-managed mount. Release binaries
target Linux x86_64 and aarch64; the container image includes rclone.

```bash
# Create private observe-only config and catalog files; existing files are not overwritten.
qb-manager init --output ./config.yaml

# Edit endpoint, host paths, path_map, credentials, and the initial library first.
qb-manager --config ./config.yaml doctor

# Strictly read-only: no qB, SQLite, hook, Telegram, or filesystem writes.
qb-manager --config ./config.yaml run --once --dry-run

qb-manager --config ./config.yaml status       # live TUI on a terminal; q/Ctrl+C exits
qb-manager --config ./config.yaml status --once
qb-manager --config ./config.yaml status --json
qb-manager --config ./config.yaml run
```

The release installer also creates the short `qb` command. When root invokes `qb`, the wrapper runs
ordinary commands as the `qb-manager` service account so credentials and state use the same access
rules as the daemon. Only the root-only `qb uninstall` command stays privileged; non-root calls run
the binary directly.

```bash
qb find SSIS-522
qb check <torrent-hash>
qb optimize /srv/media/incoming --dry-run
qb jobs list
qb lib list
qb set ls
sudo qb uninstall --dry-run
```

Runtime safety switches can be changed without restarting the daemon:

```console
qb set safety.auto_tag_new_torrents true
qb set safety.clear_force_start_on_download_complete true
```

Automatic tagging first creates a fail-closed baseline and then manages only new torrents. Force
Start clearing happens after download completion and returns the torrent to qB's normal ratio/time
policy. `qb set ls` shows values and apply modes; credentials are never printed or accepted on argv.

Every `qb jobs` subcommand is an offline administrative operation: it takes the same exclusive
state lock as the daemon, so stop the service before running it and restart afterward. `qb status`
can run online, but its mutually exclusive `downloading`, `seeding`, and `archive_ready` values are
lifecycle counts for all qB torrents. `archive_ready` checks only completeness and the stopped
upload state; it does not check archive enablement, required tags, path safety, or library health.
Do not switch to `active` until `doctor` and the strict dry-run show exactly the intended scope.

`qb torrent list|show` are online read-only commands. Every `qb torrent` mutation takes the daemon
instance lock and therefore refuses to run while the service is active; stop only qb-manager, run
the command, and start it again. Observe mode and `runtime.dry_run` reject all qB mutations before
network or local-state writes.

## Media-library routing

The catalog-v2 `libraries.yaml` is maintained independently from the main config and can be safely
managed through the CLI:

```bash
qb lib add local local-backup --path /srv/media/backup \
  --workspace /srv/media/.qb-manager-archive/local-backup --name "Local backup"
qb lib add rclone cloud-backup --mount /srv/rclone/backup \
  --remote 'backup:Media' --workspace /var/lib/qb-manager/archive/cloud-backup \
  --rclone-config /etc/qb-manager/rclone/rclone.conf --name "Cloud backup"
qb lib list

# Change the default archive library; existing per-torrent assignments survive.
qb lib use cloud-backup

# Give one or more live torrents their own destination.
qb lib assign local-main <full-hash-or-unique-prefix> [<another-torrent>...]
qb lib assignments
qb lib unassign <full-hash-or-unique-prefix> [<another-torrent>...]

# Change the default archive library and atomically invalidate all existing assignments.
qb lib use local-main --all
```

`use`, `use --all`, and `assign` change only the eventual archive route; they never relocate a
torrent's current download or seeding data. Once the atomic `planned -> detaching` claim succeeds,
the job's target is frozen for recovery. If that target becomes unavailable, the job preserves its
current job-owned payload and evidence while retrying; there is no automatic fallback.

Before detach, an exact, case-sensitive qBittorrent tag `qbm-<library-id>` overrides both the
per-torrent assignment and the default archive library. For example, `qbm-local-main` selects the
catalog entry whose ID is `local-main`. Unknown tags are ignored with a de-duplicated Telegram
warning. Tags selecting different libraries conflict, and tags selecting a disabled/non-archiving
library keep the torrent attached until corrected. Removing the tag restores the persisted
assignment or default route; detaching and later phases keep their already-frozen target.

See [Configuration](docs/configuration.md#media-library-catalog-and-routing) for the complete
`qb lib` interface and rclone integrity boundary.

## qBittorrent Docker hook

Mount [scripts/on-finished.sh](scripts/on-finished.sh) into the qBittorrent container and share its
inbox with qb-manager:

```text
qBittorrent → Options → Downloads → Run external program on torrent finished
/scripts/on-finished.sh "%I"
```

The script validates the hash and atomically writes a versioned JSON event; it needs neither the
qb-manager binary nor network access. The event triggers read-only completion analysis such as
codec and duplicate checks. It does not stop seeding, detach a torrent, move content, or grant
archive eligibility. Archiving remains exclusive to the normal stopped-seeding maintenance path.

The default container inbox is `/downloads/.qb-manager/inbox`; map it to
`hooks.finished.inbox_dir`. See [Deployment](docs/deployment.md) for systemd and Compose examples.
The default hook access is private. A qB container and non-root manager may instead use
`hooks.finished.access: shared_group`, a service-group `2770` inbox, and `0660` committed jobs.

## Telegram and operations

Version 2 adds `/find [--source all|library|qb]`, `/libraries`, `/library <id>`, and paginated
`/library <id> contents` to the opt-in HTML control deck. Exactly one private Admin is configured. In groups,
the bot first verifies with `getChatMember` that the Admin is still present; failures and absent
Admins are completely silent. Admin grants each member Reader or Proposer access in private chat.
Every Proposer mutation becomes a durable one-hour proposal and touches qB only after Admin
approval. Torrent views and actions are always restricted to all `safety.required_tags`.

Local task management uses `qb torrent list|show|add|start|stop|recheck|reannounce|manage|unmanage|delete`.

Telegram uses escaped `parse_mode: HTML` operational cards. Destructive callbacks require an
allowed user, a separate confirmation card, and final live revalidation. Callback state, offsets,
and the notification outbox survive restarts; an interrupted deletion is marked for review rather
than replayed blindly.

Telegram updates default to outbound long polling. Webhook mode durably stores each normalized
update before returning HTTP 200, binds only to a private IP listener, validates Telegram's secret
header, and requires an HTTPS reverse proxy. Polling remains the safe fallback when public TLS is
not available.

Other operational features include continuous dead-torrent observation, per-library duplicate
indexes with stale-state reporting, bounded Direct Play checks, idempotent notifications, and a
live `status` dashboard that unifies archive operations, per-file progress, retry/error queues,
library health, and Telegram transport/queue state. Existing `status --json` meanings, including
`archive_ready` and `quiescent`, are unchanged; versioned telemetry fields are additive.

## Documentation

- [Getting started](docs/getting-started.md)
- [TUI, CLI, and Telegram interface guide](docs/interface-guide.md)
- [Configuration reference](docs/configuration.md)
- [Media-library catalog example](libraries.example.yaml)
- [Deployment with systemd and Docker Compose](docs/deployment.md)
- [Architecture and low-IO performance model](docs/architecture.md)
- [Recovery and durable jobs](docs/recovery.md)
- [Safe uninstall and purge boundaries](docs/uninstall.md)
- [2.0 release checklist](docs/release-checklist.md)
- [Security policy](SECURITY.md)
- [Contributing](CONTRIBUTING.md)

Chinese versions are linked from each core document.

## Build and project status

The minimum supported Rust version is 1.88.

```bash
cargo build --release
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

For a deployment-specific native build, run `./scripts/build-native.sh`.

The 2.x compatibility surface covers documented CLI behavior, `config_version: 2`, catalog v2,
and the existing meanings of `status --json` fields. New status fields are additive. A 1.x upgrade
must be quiescent, backed up, and migrated with `qb lib migrate-catalog` before SQLite schema v4 is
opened; use the atomic deployment helper or follow the offline procedure in
[Deployment](docs/deployment.md). Rust crate APIs remain internal.

## License

MIT. See [LICENSE](LICENSE).
