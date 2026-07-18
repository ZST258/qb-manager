# Configuration reference

[简体中文](configuration.zh-CN.md) · English

qb-manager v2 deliberately separates operator-owned settings, mutable library routing, and runtime
state:

| Source | Purpose | Normal writer |
|---|---|---|
| `config.yaml` | qB connection, safety gates, feature policy, and runtime limits | administrator |
| `libraries.yaml` | local/rclone libraries and the default archive library | `qb lib ...` |
| `state.db` | per-torrent assignments, archive phases, indexes, hooks, and notification outbox | qb-manager |

The generated schema uses `config_version: 2`. Unknown fields in the main configuration and the
library catalog are rejected, so a misspelled safety option cannot be silently ignored. Treat
[config.example.yaml](../config.example.yaml) and
[libraries.example.yaml](../libraries.example.yaml) as the copyable references; run `doctor` after
every change.

## Create or migrate the configuration

### Create a new v2 configuration

Generate both files instead of copying a configuration from an older release:

```bash
sudo install -d -m 0750 -o qb-manager -g qb-manager /var/lib/qb-manager
sudo qb-manager init --output /etc/qb-manager/config.yaml \
  --catalog-output /var/lib/qb-manager/libraries.yaml
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

`init` refuses to overwrite either output. Without `--catalog-output`, a non-system configuration
gets `libraries.yaml` beside it; `/etc/qb-manager/config.yaml` uses
`/var/lib/qb-manager/libraries.yaml` by default. Omitting `config_version` is not a shortcut to v2:
the compatibility parser treats it as v1 and consequently requires `paths.dest_dir`.

### Migrate config_version 1

v1 has one `paths.dest_dir`. Preview while the old service is running, then stop it before the
write:

```bash
sudo qb --config /etc/qb-manager/config.yaml lib migrate --dry-run
sudo systemctl stop qb-manager
sudo qb --config /etc/qb-manager/config.yaml lib migrate
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

Migration creates an enabled `local-main` entry from `paths.dest_dir`, writes the configured
catalog, saves `config.yaml.v1.bak`, removes `dest_dir`, and atomically replaces the main file. It
does not move media, alter qB paths, or enable archive. Existing durable jobs retain their captured
legacy destinations. `migrate --dry-run` writes nothing and deliberately omits the main YAML body
so inline legacy credentials do not enter logs or terminal history.

For configurations older than v1, generate a separate v2 pair and copy values deliberately. The
temporary `daemon` -> `runtime` and `notify` -> `notifications` aliases do not perform a full
migration. Move inline secrets to files, restore the required tag, configure the atomic completion
hook, and validate in observe mode before activation.

## Credentials and qBittorrent endpoint

Do not place secrets in YAML or command-line arguments:

```yaml
qbittorrent:
  endpoint: http://127.0.0.1:8080
  allow_insecure_remote_http: false
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key
    allow_unauthenticated_localhost: false

notifications:
  enabled: true
  telegram:
    bot_token_file: /etc/qb-manager/credentials/telegram-token
    chat_id: "-1001234567890"
```

Credential paths must exist as non-symlink regular files. Accepted Unix ownership/modes are
service-user-owned `0600`, or `root:<service-group>` `0640`; anything broader fails startup.
qBittorrent 4.x can instead use `auth.username` and `auth.password_file`. Environment-based secret
managers can set:

- `QB_MANAGER_QB_API_KEY`
- `QB_MANAGER_QB_PASSWORD`
- `QB_MANAGER_TELEGRAM_BOT_TOKEN`

A non-empty environment value wins over its credential file; an empty variable deliberately falls
back to the file. Legacy inline `api_key`, `username`,
`password`, and Telegram `bot_token` fields still parse during the compatibility window, but
should be removed and rotated if they were ever committed. qb-manager never prints resolved secret
values.

`qbittorrent.endpoint` must be an absolute HTTP(S) URL with a host. User information, a query, and
a fragment are rejected. Plain HTTP to a non-loopback host is rejected unless
`allow_insecure_remote_http: true` explicitly accepts clear-text control traffic. A loopback
endpoint without an API key or username/password pair is also rejected unless
`auth.allow_unauthenticated_localhost: true` explicitly trusts qBittorrent's localhost bypass.

## Managed paths and safety boundaries

`paths.download_dir` is the download root as seen by qb-manager. If qB runs in Docker, translate the
longest matching container prefix:

```yaml
paths:
  download_dir: /srv/qbittorrent/downloads
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads

libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml

safety:
  mode: observe                 # observe | active
  required_tags: [qb-manager]
  auto_tag_new_torrents: false
  clear_force_start_on_download_complete: false
```

If qb-manager is also containerized, `to` is its in-container path. Before a destructive action,
the mapped content path must canonicalize to a strict child of `download_dir`; the root itself, a
sibling with a similar prefix, a missing path, and a symlink escape are rejected.

Every configured `required_tags` value must exist on the live torrent. Active mode rejects an empty
tag list. `safety.mode: observe` is the normal read-only gate. The legacy/emergency
`runtime.dry_run: true` also forces observe behavior even if `safety.mode` says `active`.

`auto_tag_new_torrents` baselines all currently visible torrents when first enabled, then adds every
required tag only to later torrents whose mapped save path is under `paths.download_dir`. It does
not backfill older torrents or restore tags removed by an operator. State is atomically stored in
`runtime.job_dir/torrent-automation-state.json`.

`clear_force_start_on_download_complete` clears Force Start only after a managed torrent reports
`progress >= 1.0` and `amount_left <= 0`. It returns the torrent to normal qB seeding policy rather
than stopping it immediately. The operation is refused unless qB's share-limit action is **Stop**;
archive eligibility also rejects a torrent while `force_start` remains true.

### Runtime settings CLI

```console
qb set ls
qb set ls --json
qb set safety.auto_tag_new_torrents true
qb set safety.clear_force_start_on_download_complete true
qb set reset safety.auto_tag_new_torrents
```

Overrides are atomically stored in `runtime-settings.yaml` beside `runtime.state_db` and applied at
a daemon safe boundary. `ls` shows values, sources, types, and apply modes. Secrets are redacted and
cannot be passed through this CLI. The hot allow-list is `safety.mode`, `safety.required_tags`, both
automation switches, `archive.enabled`, `skip_small_files.enabled`, and `runtime.dry_run`; other
properties require editing the main YAML and restarting the service.

## Media-library catalog and routing

### Catalog schema and lifecycle

The independent catalog lets CLI routing updates use a lock and atomic replacement without making
the main configuration writable:

```yaml
catalog_version: 2
revision: 1
assignment_epoch: 0
active_library: local-main

libraries:
  - id: local-main
    name: Local media library
    kind: local
    root: /srv/media/local
    workspace_root: /srv/media/.qb-manager-archive/local-main
    enabled: true
    archive_enabled: true
    index_interval_secs: 1800

  - id: cloud-main
    name: Cloud media library
    kind: rclone_mount
    mount_path: /srv/rclone/cloud
    remote_root: "cloud:Media"
    workspace_root: /var/lib/qb-manager/archive/cloud-main
    rclone_config: /etc/qb-manager/rclone/rclone.conf
    rclone_binary: /usr/bin/rclone
    enabled: false
    archive_enabled: false
    index_interval_secs: 3600
    transfers: 1
    checkers: 2
    multi_thread_streams: 1
```

Library IDs are stable lowercase slugs. Every root must be an absolute, non-root path; roots may
not overlap `download_dir` or each other. Every archive-enabled entry also requires an existing,
canonical local `workspace_root` outside all download/media roots and other workspaces. A local
library's workspace must be on the same filesystem as its `root`, because final publish is an
atomic no-replace rename. An archive-enabled rclone entry uploads only after local processing is
complete, using a sibling `<media-code>.incomplete` directory below `remote_root`. The legacy
`remote_workspace_root` key may remain for catalog/snapshot compatibility, but new transactions
never read from or write to that remote path.
`enabled` permits indexing and routing participation, while `archive_enabled` permits new archive
jobs. A browse/index-only entry may set `archive_enabled: false` and omit `workspace_root`.
The default archive library must have both flags enabled. Each CLI mutation increments `revision`; `use
--all` also increments `assignment_epoch`.

The sample cloud library starts disabled. Bring its mount and credentials online, then enable both
roles explicitly:

```bash
qb lib check cloud-main
qb lib check cloud-main --write-test
qb lib edit cloud-main --archive-enabled true
qb lib enable cloud-main
```

Manual edits are supported only with the daemon and every `qb lib` writer stopped. Increment
`revision`, validate with `qb lib check`, and restart. Prefer the CLI in normal operation.

### Library CLI

`qb library` is an alias for `qb lib`. The complete surface is:

```bash
qb lib list [--json]
qb lib show <id> [--json]
qb lib add local <id> --path <absolute-path> --workspace <absolute-path> [--name <name>] [--use]
qb lib add rclone <id> --mount <absolute-path> --remote <remote:path> \
  --workspace <absolute-path> \
  --rclone-config <rclone.conf> [--binary /usr/bin/rclone] [--name <name>] [--use]
qb lib edit <id> [--name <name>] [--path <path>] [--workspace <path>] \
  [--remote <remote:path>] \
  [--rclone-config <file>] [--binary <path>] [--transfers <count>] \
  [--checkers <count>] [--multi-thread-streams <count>] [--index-interval-secs <seconds>] \
  [--archive-enabled true|false]
qb lib enable <id>
qb lib disable <id>
qb lib delete <id>                 # `remove` is an alias
qb lib use <id> [--all]
qb lib assign <id> <hash-or-unique-prefix>...
qb lib unassign <hash-or-unique-prefix>...
qb lib assignments [--json]
qb lib check [<id>] [--write-test] [--json]
qb lib refresh [<id>]
qb lib migrate [--dry-run]
qb lib migrate-catalog [--dry-run] --workspace <id=/absolute/path>... \
  [--disable-archive <id>...]
```

`qb lib migrate` still converts a legacy `config_version: 1` monolithic configuration. The
separate `migrate-catalog` command is the required 1.x-to-2.x catalog migration. It accepts a
local workspace mapping for every archive-enabled library. The deprecated `--remote-workspace`
parser remains available on rclone add/edit and catalog migration only to import or preserve legacy
`remote_workspace_root` metadata. Do not supply it for a current-protocol library: new transactions
never read from or write to that remote path. Use
`--disable-archive` to retain a library for browsing/indexing. Migration requires quiescent SQLite state, no
legacy journal needing review, and the daemon stopped for the real write. `--dry-run` prints the
complete catalog v2 and has no side effects; the real migration creates `libraries.yaml.v1.bak`
and atomically replaces the catalog.

`disable` and `delete` reject the default archive library, active per-torrent assignments, and unfinished
archive jobs. While an unfinished job points to a library, edits to a local root or rclone
`mount_path` (`--path`), `remote_root` (`--remote`), or `rclone_config` are also rejected. The CLI
does allow changes to the rclone binary/concurrency values and `archive_enabled`, but a job already
in `detaching` or later keeps its frozen snapshot and does not adopt them. `delete` removes only
catalog and cached state; it never deletes media.

### Route precedence and the detaching freeze

[![Library routing and freeze boundary](diagrams/library-routing.en.svg)](diagrams/library-routing.drawio)

Editable source: [library-routing.drawio](diagrams/library-routing.drawio)

Routing precedence is `exact qbm-<library-id> tag` -> `active per-torrent assignment` ->
`active_library` (the persisted default archive library):

| Command | Torrents affected | Existing assignments | Existing data |
|---|---|---|---|
| `qb lib use <id>` | Current and future torrents without an override | Preserved | Not moved |
| `qb lib use <id> --all` | All current and future, still-routable torrents | Atomically invalidated by a new epoch | Not moved |
| `qb lib assign <id> <hash...>` | The selected live torrents only | Created/replaced at the current epoch | Not moved |
| `qb lib unassign <hash...>` | Selected live or persisted assignments | Removed; default library applies | Not moved |

Tags are comma-separated by qBittorrent and matched case-sensitively against catalog IDs. Unknown,
empty, or incorrectly cased `qbm-*` tags are ignored and reported once through Telegram. Repeated
tags for one library are harmless. Tags matching different libraries conflict; a tag matching a
disabled or non-archiving library selects that library but blocks detach instead of falling back.
The tag does not delete the SQLite assignment, so removing it restores assignment/default routing.

Switching a route never migrates current download/seeding files and never relocates an already
completed archive. A `planned` job remains attached to qB, and a route change replans only its
library, route/catalog fields, backend snapshot, staging, and destination. Its job ID, source,
original qB file manifest, and captured `codec_ok` are not refreshed; a changed live content path
blocks detach. Immediately before deletion from qB, qb-manager locks the catalog, re-resolves the
route, and atomically claims the job's `detaching` phase. From that successful claim onward the
target fields are frozen for crash recovery. A switch after that boundary cannot retarget the job.
If recovery proves that an interrupted detach never took effect and returns the job to `planned`,
only those route fields become replannable again.

An unavailable selected library never triggers an implicit fallback. Before detach, the torrent
stays attached and waits. From `detaching` onward, the frozen job preserves its current job-owned
payload and evidence while retrying its selected backend.

### rclone-mounted libraries

An `rclone_mount` intentionally has two locations:

- `mount_path` is an existing, supervisor-managed FUSE mount used for liveness checks and media
  access;
- `remote_root` is the named `remote:path` used directly by rclone CLI for indexing and archive
  writes.

qb-manager does not mount or unmount FUSE. Manage it with systemd, Docker, or another supervisor;
container deployments need suitable bind propagation. The rclone configuration must be readable
by the service and should be mounted read-only. Inline rclone backends are rejected because their
URL-like values can contain credentials. qb-manager can validate the mount type and remote
connectivity, but cannot prove that two independently configured paths name the same account.

Search and duplicate indexing use `rclone lsjson` against `remote_root` after the mount passes its
liveness check, avoiding a slow recursive FUSE walk. A successful direct CLI archive may not become
visible through `mount_path` until the separately managed mount cache refreshes.

## Activation and archive eligibility

Use this activation sequence:

1. Keep `safety.mode: observe` and destructive feature `enabled` flags false.
2. Configure credentials, paths, one healthy default archive library, and the Docker completion hook.
3. Run `qb doctor`, then `qb run --once --dry-run`.
4. Add every `required_tags` value only to torrents qb-manager should manage.
5. Enable one feature at a time, review another dry-run, then select `active`.

Archive requires all of the following at the live pre-detach check:

- `archive.enabled: true`, active mode, and every required tag;
- `progress >= 1.0` and `amount_left <= 0`;
- qB 5.x state `stoppedUP`, or the qB 4.x alias `pausedUP`;
- a canonical content path strictly below `download_dir`;
- an enabled, archive-enabled, healthy, writable selected library;
- at least one qB manifest file whose priority is not `0` and whose size is at or above
  `rules.min_file_size_mb`.

`uploading`, `stalledUP`, `forcedUP`, `queuedUP`, and checking states are not archive-ready. qB owns
the ratio/time seeding policy; qb-manager archives only after qB stops seeding.

`archive.enabled: false` and a library's `archive_enabled: false` gate new jobs and pre-detach
`planned` processing; they are not pause switches for an in-flight transaction. In active safety
mode, jobs already in `detaching`, `detached`, `optimized`, `committed`, or `cleaning` continue
recovery with their frozen backend snapshot. Stop the service before intervention; see
[Recovery](recovery.md) for the limited terminal cancellation operation.

## Runtime and the low-IO execution model

```yaml
runtime:
  sync_interval_secs: 15
  poll_interval_secs: 300
  state_db: /var/lib/qb-manager/state.db
  job_dir: /var/lib/qb-manager/legacy-jobs
  storage_profile: hdd       # hdd | ssd
  disk_io_concurrency: 1
  probe_concurrency: 1
  remux_concurrency: 1
```

[![Low-IO serialization and concurrency boundaries](diagrams/low-io-serialization.en.svg)](diagrams/low-io-serialization.drawio)

Editable source: [low-io-serialization.drawio](diagrams/low-io-serialization.drawio)

- `sync_interval_secs` controls incremental qB synchronization and hook fallback cadence.
- `poll_interval_secs` controls full maintenance, recovery, and archive scans.
- `storage_profile` selects HDD/SSD probe batches (32/128) and legacy index-cache cadence. v2
  libraries instead use their own `index_interval_secs` (local default 1800, rclone default 3600).
- `disk_io_concurrency` is the shared permit count for archive and codec-probe paths (plus the
  legacy library scan). It is not an archive-worker count.
- `probe_concurrency` limits concurrent ffprobe processes inside a probe batch and the disk permit.
- `remux_concurrency` limits files processed in parallel inside the one current Faststart tree.

The main loop performs snapshot refresh, validation, manifest capture, and durable enqueue. A
single background archive worker then owns detach, workspace copy, Faststart, publish,
verification, and source
cleanup, stopping at each durable phase boundary during shutdown. Codec probes and due index work
also run off the synchronization loop. Failed jobs keep their durable phase for retry. Raising `disk_io_concurrency` does **not**
create cross-torrent archive workers; ready-job selection remains `LIMIT 1`.

Within that one torrent, `remux_concurrency > 1` may run several ffmpeg processes, and an rclone
command may use its library's own transfer concurrency. For rotational disks and two vCPUs, keep
all three runtime values at `1` and use rclone `1/2/1` as documented below.

A long cross-filesystem or cloud transaction delays later archives and shared-permit probe/index
work, not qB synchronization or Telegram updates. Polling/private-webhook reception, the durable
update queue and single executor, and the notification outbox run independently. Each rclone subprocess has a 24-hour deadline, but a transaction invokes multiple
commands and can retry, so 24 hours is not the whole-job limit. New durable work is stored in
SQLite; `job_dir` remains for compatibility imports. The state database enforces a single running
instance.

## Archive transforms and destination policy

### Organizer and conflict behavior

```yaml
archive:
  enabled: false
  conflict_policy: fail      # fail | suffix

organizer:
  strategy: original_name    # original_name | media_code

rules:
  min_file_size_mb: 128
  video_exts: [.mp4, .mkv, .avi, .wmv, .ts]
  code_strip_patterns: []
```

`original_name` and `media_code` remain available to the legacy organizer path. New archive jobs
use one destination-folder rule for bare files, nested files, and directory torrents: extract the
exact normalized media code from the source basename and then the torrent name, after applying
optional `code_strip_patterns`, and do not append a torrent hash. If extraction fails, the existing
deterministic source-name fallback is used. Media filenames inside the wrapper are preserved. This
applies only to newly planned jobs; existing library contents are never renamed.

`fail` refuses an existing destination. `suffix` chooses a new numbered directory. Neither mode
overwrites or merges existing media. `rules.video_exts` controls media discovery; extensions are
normalized to lowercase with a leading dot.

The active transaction is:

```text
capture immutable qB file manifest
  -> freeze source and workspace identities
  -> claim detaching route
  -> qB deleteFiles=false
  -> copy the unchanged source to <workspace_root>/<job-id>/payload
  -> verify the copy; perform manifest-bound small-file cleanup there
  -> conditional Faststart there; persist the optimized layout
  -> local atomic no-replace publish, or rclone upload to sibling <media-code>.incomplete
  -> prove native same-remote DirMove to final; verify and activate
  -> confirm the same hash is still absent from qB
  -> manifest/identity-authorized original-source and workspace cleanup
```

A qB lookup failure before the successful delete response leaves the torrent attached. Preflight
may create and remove an exact workspace probe, but it neither creates a job workspace nor writes
the media library. After detach, cleanup and Faststart operate only on the verified workspace copy;
the original download tree stays byte-for-byte untouched until a destination is committed.
Recovered `detached` and later phases must prove the exact hash
absent before their next guarded stage; a present hash or lookup error preserves the durable phase
and current job-owned payload/evidence, and a blocked `cleaning` job returns to `committed`.

Failures set `next_attempt` to an earliest retry time using exponential delays from 30 seconds up to
30 minutes. The actual retry runs only at startup or a later maintenance pass and may be delayed by
the default 300-second poll or another serial archive attempt. Source deletion is not authorized
until the destination proof succeeds and a final live qB lookup confirms that the same hash was not
re-added.

### Small-file behavior

`rules.min_file_size_mb` has two separate effects, but only one optional switch:

1. With `skip_small_files.enabled: true`, eligible incomplete downloads have manifest files smaller
   than the threshold set to qB priority `0`. This is a download-time qB setting and does not delete
   a filesystem path.
2. Every active archive deletes captured-manifest files smaller than the threshold from its
   external workspace copy after qB detach, regardless of `skip_small_files.enabled`. The original
   download and media-library trees are not used for this transform. There is **no independent
   archive-cleanup switch**.

When a new job is first planned, before it is persisted, the qB manifest must contain at least one
file whose size is at or above the threshold and whose priority is not `0`. Otherwise archive is
refused and the torrent remains in qB.

During cleanup, an unsafe manifest-relative path, negative size, or missing path is skipped without
deleting that entry. If an existing target is a symlink/special file, has the wrong size, escapes
the validated root, or changes identity between checks, the job aborts in its durable `detached`
phase. On Unix, frozen identity includes device/inode, nanosecond mtime/ctime, mode, path, and
length; it is rechecked after copy, and copied/published modes have special bits removed. Empty
directories are then removed. This rule commonly removes subtitles, NFO files, images,
and samples—not only junk. Set `rules.min_file_size_mb: 0` if every small file must be preserved
during archive.

Do not change `rules.min_file_size_mb` or `faststart.*` while any job remains pre-optimization in
`planned`, `detaching`, or `detached`. A resumed job reads the settings of the current process, while
its original qB manifest and creation-time `codec_ok` stay persisted; route replanning refreshes
neither. Raising the threshold after planning can bypass the original nonempty-payload precheck,
delete every file from the workspace copy, and leave the job unable to optimize or publish. The
frozen original remains untouched for manual recovery.

### Codec gate and Faststart behavior

```yaml
media:
  preset: none               # none | jellyfin_edge | custom

faststart:
  enabled: false
  on_archive: true
  only_if_needed: true
  map_primary_av_only: true
  fix_timestamps_if_needed: true
  ffmpeg_path: ffmpeg
  probe_timeout_secs: 120
  remux_timeout_secs: 21600
  probe_bytes: 2097152
  exts: [.mp4, .m4v, .mov]
  fail_archive_on_error: false
```

Archive Faststart runs only when `faststart.enabled && faststart.on_archive && codec_ok`. If codec
checking is disabled when a job is created, its `codec_ok` is true. If checking is enabled, only the
then-current `ok` report is captured as true; an incompatible, no-media, or failed probe does not
block archive itself, but skips Faststart. Route replanning does not refresh this persisted gate.
`jellyfin_edge` supplies tested codec/container and Faststart extension lists but does not enable
either feature.

Faststart runs after detach and small-file cleanup, solely in the external workspace payload. It
uses stream copy (`-c copy`), writes a sibling temporary file, validates it, and atomically replaces
the workspace file. It never edits a seeding file or a file already visible in the media library.
Only configured extensions are candidates.

`only_if_needed: true` applies only to the `moov`-at-head decision; it does **not** mean that a file
with `moov` already at the front is always skipped. Track mapping or a non-zero timestamp can still
trigger a remux. With `map_primary_av_only: true`, any triggered remux maps only the first video and
optional first audio stream. Extra audio/video, subtitles, cover art, attachments, and data streams
can be dropped. Set it to `false` to map all streams, and test representative media before active
deployment.

File failures preserve that file's original and remove its temporary output. With
`fail_archive_on_error: false`, other files are processed and archive continues. With `true`, the
archive stops before commit after the tree summary reports a failure. Neither setting rolls back
small files already deleted or media already remuxed successfully; Faststart is a per-file,
partially committed optimization. Each concurrent remux can also require space for almost another
copy of its source file.

### Rclone concurrency, verification, and space

For one rclone archive command:

- `transfers` is the number of files rclone may transfer concurrently;
- `checkers` is its metadata/check concurrency;
- `multi_thread_streams` is the stream count within one eligible large-file transfer.

Defaults are `1`, `2`, and `1` for a low-IO two-core host. They apply inside the currently running
torrent only; they do not bypass torrent-level serialization. A multi-file cloud torrent therefore
uploads one file at a time with `transfers: 1`, while up to two metadata checks may overlap, and a
single large file uses one stream.

Cloud commit creates a job-bound `<media-code>.incomplete` directory below `remote_root`, writes a
`.ignore` guard and claim first, uploads the optimized local workspace payload, then verifies the
payload and writes its completion marker. A same-remote server-side directory rename removes the
suffix in one publish operation. qb-manager requires an explicit native-DirMove success event, no
fallback event, and exactly one final directory, then persists the job-bound
`.qb-manager-publish.json` proof. The final payload and proof are verified before `.ignore` is
removed and source cleanup is authorized. An uncertain outcome is parked for manual inspection.
This avoids the prior remote-to-remote duplicate and its temporary two-copy quota requirement.

Upload and verification deliberately use `--size-only`, but proof strength
depends on which evidence remains:

- while the local source exists, source-to-incomplete and source-to-final checks compare original
  relative paths/sizes and independently verify file count/total bytes;
- if source is missing but the incomplete directory remains, matching markers and aggregate
  count/bytes bind the transaction, but its current path list
  cannot be compared back to the original manifest;
- if both source and incomplete paths are missing, recovery has only the job-bound final
  claim/completion/publish-proof markers and final aggregate count/bytes. Current-protocol final
  directories without publish proof are never activated automatically.

The marker's manifest SHA-256 is the planner-recorded digest of canonical path/length metadata;
qb-manager does not recompute it from remote contents. No cloud check hashes media bytes, so
same-length content corruption is undetected. Empty directories and filesystem metadata are not
preserved.

## Completion hooks and bounded inputs

```yaml
hooks:
  finished:
    enabled: true
    inbox_dir: /srv/qbittorrent/downloads/.qb-manager/inbox
    max_attempts: 12
    access: private              # private | shared_group
```

`inbox_dir` must be the manager view of the same shared directory used by the qB container hook;
relative paths resolve under `download_dir`. A completion event accelerates checks but does not
bypass seeding policy or archive eligibility.

`access: private` keeps the inbox at `0700` and committed jobs at `0600`. For a qB container and a
non-root manager sharing one service group, use `shared_group`: provision the inbox once as
`root:<service-group>` `2770`, set `QB_MANAGER_HOOK_ACCESS=shared_group` for the hook, and require
committed `.job` files to be `0660` with no permissions for other users. Ordinary polling never
chmods the inbox; only direct-child `.job` create/rename events wake the importer.

Each import pass examines at most 1,024 directory entries and processes at most 256 `.job` files.
Each event must be a regular UTF-8 file no larger than 16 KiB. Invalid input goes to `quarantine`;
events exhausting retries appear as `dead_letter` in `qb jobs list`. Inspect and remove quarantine
files, and retry a dead letter only after correcting its cause. Stop the service before any
`qb jobs` command because it requires the daemon's exclusive instance lock.

Compatibility imports bound the legacy flat queue to 1 MiB and 4,096 non-empty hashes, and a
legacy event to 16 KiB. qB login/version/mutation/error bodies are capped at 64 KiB; successful
torrent lists, sync responses, single-torrent responses, and file lists at 64 MiB. Telegram normal
responses are capped at 256 KiB and `getUpdates` at 4 MiB. Oversize responses fail instead of being
buffered without limit.

## Media checks, duplicates, and indexes

```yaml
codec_check:
  enabled: false
  allowed_video_codecs: [h264, avc, hevc, h265]
  allowed_audio_codecs: [aac, mp3, ac3, eac3, opus, flac]
  allowed_containers: [mp4, m4v, mov, mkv]
  require_audio: true
  ffprobe_path: ffprobe
  timeout_secs: 120
  state_file: /var/lib/qb-manager/codec-alerts.json
  scan_completed_in_daemon: true
  queue_file: /srv/qbittorrent/downloads/.codec-check-queue

dup_check:
  enabled: false
  state_file: /var/lib/qb-manager/dup-alerts.json
  queue_file: /srv/qbittorrent/downloads/.dup-check-queue
  scan_new_in_daemon: true
  new_torrent_scan_secs: 300
  check_library: true
  check_qb: true

skip_small_files:
  enabled: false
```

Codec daemon scans require completion and managed tags; “completed” can still mean seeding and
does not imply archive readiness. Results are keyed to the torrent and media policy so unchanged
content is not repeatedly probed. `queue_file` fields are compatibility imports; new Docker
deployments should use the atomic hook inbox.

Each enabled library has a cached top-level search/duplicate index. Local defaults refresh every
1,800 seconds and rclone defaults every 3,600 seconds. A failed refresh retains the previous
complete snapshot as `stale`; it is never interpreted as an empty library. Use
`qb lib refresh [<id>]`, `qb find ... --source library`, and `qb status [--json]` to inspect it;
`qb lib check` performs a live health check.

On an interactive terminal, `qb status` is a responsive color dashboard and refreshes every second
with read-only Overview, Archive, Libraries, and Issues pages. Use `Tab` or `1`–`4` to change pages
and `q`, `Q`, or Ctrl+C to exit. Color falls back automatically across truecolor, 256-color,
16-color, and monochrome terminals. Set `--interval 1..60`, or use `--once` for a human snapshot.
JSON and non-TTY output always remain one-shot; global `--color auto|always|never` follows TTY,
`NO_COLOR`, and `TERM=dumb` conventions. Refresh errors retain the last snapshot and mark it stale.

`status --json` preserves all existing fields and meanings, including `archive_ready` and
`quiescent`. Version 2 only adds `status_version`, `generated_at`, `archive_pipeline`, `issues`, and
Telegram transport/queue details. The archive pipeline joins the durable phase with its current
operation, file, byte/file progress, recent events, waiting reasons, retries, and last error.
Quiescence remains true only when hook/archive/executing-action/legacy-review counts are all zero;
atomic deployment must stop if it is false.

## Dead torrents

```yaml
dead_torrent:
  enabled: false
  action: telegram_confirm   # report | telegram_confirm | auto_delete
  download_dead_after_days: 3
  meta_dead_after_hours: 12
  delete_files: true
  audit_log: /var/log/qb-manager/dead-torrents.jsonl
```

The timer begins at the first continuous unhealthy sample. Progress, remaining bytes, or state
recovery resets it; a sampling gap longer than `max(2 * poll_interval_secs, 60)` also restarts the
window. Prefer `telegram_confirm`. `auto_delete` still requires active mode, managed tags,
canonical-path checks, a final live rule/tag/hash revalidation, and a durable audit write.

The JSONL audit includes magnet URI, tracker URL, name, and paths. Magnet/tracker values can contain
private passkeys. Newly created Unix files use `0600`, but backups, retention, and rotation must
also be restricted.

## Telegram notifications

### Telegram management and group approval

`notifications.telegram.management.enabled` activates the 2.x control deck. Configure exactly
one positive `admin_user_id`; when omitted, a positive private `chat_id` is the compatibility
fallback. Group updates fail closed unless Telegram confirms that Admin is currently a member.
Admin grants Reader or Proposer per `(group, user)` in private chat. Reader is read-only; every
Proposer mutation is a durable proposal that expires after the fixed 3600 seconds. Deleting data
adds a second 60-second Admin confirmation. Non-Admin private chats and unauthorized/unsafe groups
receive no response.

```yaml
notifications:
  enabled: false
  telegram:
    bot_token_file: /etc/qb-manager/credentials/telegram-token
    chat_id: ""
    language: en             # en | zh-CN
    allowed_user_ids: []
    message_thread_id: 123   # optional forum topic
    notify_startup: false
    update_mode: polling     # polling | webhook
    webhook:
      public_url: ""         # https://qb.example.net/telegram/webhook
      listen_addr: "127.0.0.1:8090"
      secret_token_file: "" # permission-checked secret, never inline
  events:
    dead_torrent: true
    archive_error: true
    poll_error: true
    archive_success: false
    codec_incompatible: true
    duplicate: true
    library_health: true
  batch_dead_per_poll: true
  poll_error_threshold: 3
```

When active behavior can display destructive Telegram buttons, an empty `allowed_user_ids` list is
rejected. Use numeric Telegram user IDs, not usernames. `telegram_confirm` requires notifications
and the `dead_torrent` event. All outgoing messages explicitly use Telegram HTML parse mode and
escape dynamic values; `message_thread_id` targets an optional forum topic.

The bot supports `/find [--source all|library|qb] <query>`, `/libraries`, `/library <id>`, and
`/library <id> contents`. Library contents and torrent pages contain six rows; cached contents show
stale/offline state instead of pretending that a failed refresh is empty. Telegram qB search is
restricted to managed torrents. Paths and remote names are redacted except in a private Admin
chat. Pagination sessions expire after ten minutes and are bound to the originating chat and user.

Polling is the default and requires only outbound HTTPS. On startup it removes any old webhook,
then atomically stores normalized updates and the advanced offset before execution. Webhook mode
requires an HTTPS `public_url` with a non-root path, a private IP `listen_addr`, and a 32-256 byte
letters/digits/`_`/`-` secret in a permission-checked file. Put the listener behind a TLS reverse
proxy; never expose it directly. The receiver validates `X-Telegram-Bot-Api-Secret-Token`, persists
an update before HTTP 200, returns 503 on queue/database failure, and reports registration/remote
pending health in `qb status`. Keep polling when no public TLS endpoint is available.

Callback data is limited to 64 bytes. After durable insertion, a separate single executor edits the
original card with the result. Read-only work interrupted by a crash is replayed; an interrupted
mutation becomes `needs_review` and is never blindly replayed.

## Validation checklist

After a configuration or catalog change:

```bash
sudo qb --config /etc/qb-manager/config.yaml doctor
sudo qb --config /etc/qb-manager/config.yaml lib list
sudo qb --config /etc/qb-manager/config.yaml lib check
sudo qb --config /etc/qb-manager/config.yaml run --once --dry-run
sudo qb --config /etc/qb-manager/config.yaml status
```

For a cloud library, add `qb lib check <id> --write-test` before routing a torrent to it. The
`archive_ready` value from `qb status` is only a lifecycle count across all qB torrents based on
completeness and stopped upload state; it does not check tags, feature gates, paths, or library
health and does not equal the number of torrents that will actually be archived. Review it alongside
the strict dry-run, selected route, assignment epoch, stale indexes, disk/free remote quota,
small-file threshold, and Faststart stream policy before changing `safety.mode` to `active`.
