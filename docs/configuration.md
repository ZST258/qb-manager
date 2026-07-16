# Configuration reference

[简体中文](configuration.zh-CN.md) · English

Generate the current schema instead of copying an old configuration:

```bash
sudo install -d -m 0750 -o qb-manager -g qb-manager /var/lib/qb-manager
sudo qb-manager init --output /etc/qb-manager/config.yaml \
  --catalog-output /var/lib/qb-manager/libraries.yaml
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

`init` creates both files and refuses to overwrite either one. Without `--catalog-output`, a local
config gets a `libraries.yaml` beside it; `/etc/qb-manager/config.yaml` defaults to the persistent
path shown above.

The top-level `config_version` is currently `2`. Unknown fields in both the main configuration and
the library catalog are rejected so a typo cannot silently disable a safety control. Run `doctor`
after every change.

## Migrating config_version 1

Version 1 uses one `paths.dest_dir`. Preview the migration while the old service is still running,
then stop it before applying the change:

```bash
sudo qb --config /etc/qb-manager/config.yaml lib migrate --dry-run
sudo systemctl stop qb-manager
sudo qb --config /etc/qb-manager/config.yaml lib migrate
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 640 /etc/qb-manager/config.yaml
sudo chown qb-manager:qb-manager /var/lib/qb-manager/libraries.yaml{,.lock}
sudo chmod 600 /var/lib/qb-manager/libraries.yaml{,.lock}
```

The migration creates a `local-main` catalog entry from `paths.dest_dir`, writes the catalog named
by `libraries.catalog_file`, saves the original main configuration as `config.yaml.v1.bak`, removes
`dest_dir`, and atomically replaces the main file with v2. It does not move media, change qB paths,
or activate archive. Existing durable archive jobs retain their fixed legacy destinations. All
other `qb lib` mutations require v2. The explicit ownership commands keep the main config
root-managed/group-readable while leaving the independent catalog writable by the service CLI.

`migrate --dry-run` prints only the version/path summary and generated catalog. It deliberately
omits the main configuration body so legacy inline API keys, passwords, or Telegram tokens cannot
leak into terminal scrollback or captured logs. It does not write the config, catalog, or backup.

For configurations older than version 1, generate a separate current file and copy values
deliberately. The temporary aliases `daemon` → `runtime` and `notify` → `notifications` only make a
safe observe-mode startup possible; they are not a complete activation migration.

- Move every inline qB/Telegram secret to a credential file and rotate any previously committed
  value.
- Add `config_version`, `instance`, `safety`, `archive`, `hooks`, and `organizer` explicitly.
- An old `daemon.dry_run: false` does **not** activate v2; `safety.mode` still defaults to `observe`.
- Archive no longer follows implicit old behavior; set `archive.enabled` only after dry-run review.
- Add the required tag to intended torrents before activation.
- Replace legacy queue scripts with the atomic `on-finished.sh` inbox hook.

Keep the old service stopped while comparing `doctor` and `run --once --dry-run` output.

## Credentials

Do not put secrets in YAML or command-line arguments. Use private files:

```yaml
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key

notifications:
  enabled: true
  telegram:
    bot_token_file: /etc/qb-manager/credentials/telegram-token
    chat_id: "-1001234567890"
```

Files should be owned by the service user with mode `0600`. qBittorrent 4.x can use
`auth.username` and `auth.password_file`. Environment overrides are available for secret managers:

- `QB_MANAGER_QB_API_KEY`
- `QB_MANAGER_QB_PASSWORD`
- `QB_MANAGER_TELEGRAM_BOT_TOKEN`

Legacy inline `api_key`, `username`, `password`, and Telegram `bot_token` fields still parse during
the 0.1 migration window but are not recommended. Secret values are never printed by the program.

## Paths and Docker mapping

`paths.download_dir` is the manager-visible download root. Media destinations live in the separate
library catalog. qB may return a different container path; translate the longest matching prefix
with `path_map`:

```yaml
paths:
  download_dir: /srv/qbittorrent/downloads
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads

libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml
```

For a containerized manager, `to` should be the path inside the manager container. A destructive
path must canonicalize to a strict child of `download_dir`; the root itself, a sibling prefix, and a
symlink escape are rejected.

## Media-library catalog and routing

The catalog is separate from `config.yaml` so the CLI can atomically update routing while the main
configuration stays read-only. The complete two-backend reference is
[libraries.example.yaml](../libraries.example.yaml):

```yaml
catalog_version: 1
revision: 1
assignment_epoch: 0
active_library: local-main

libraries:
  - id: local-main
    name: Local media library
    kind: local
    root: /srv/media/local
    enabled: true
    archive_enabled: true
    index_interval_secs: 1800

  - id: cloud-main
    name: Cloud media library
    kind: rclone_mount
    mount_path: /srv/rclone/cloud
    remote_root: "cloud:Media"
    rclone_config: /etc/rclone/rclone.conf
    rclone_binary: /usr/bin/rclone
    enabled: false
    archive_enabled: false
    index_interval_secs: 3600
    transfers: 1
    checkers: 2
    multi_thread_streams: 1
```

Library IDs are stable lowercase slugs. Roots must be absolute, non-root paths that do not overlap
`download_dir` or another library. `enabled` controls participation; `archive_enabled` permits new
archive routing. The active library must have both enabled. The revision is increased by CLI
updates; do not decrement or hand-edit it while the daemon or another CLI process is writing.

The reference cloud entry is disabled so a fresh local-only installation does not depend on a
placeholder mount. After its check succeeds, enable both roles explicitly:

```bash
qb lib check cloud-main
qb lib edit cloud-main --archive-enabled true
qb lib enable cloud-main
```

Manual catalog management is supported: stop the daemon, ensure no `qb lib` writer is running,
edit the file, increment `revision`, and run `qb lib check` before restarting. The CLI is preferred
for routine changes because it takes the catalog lock and performs an atomic replacement.

The complete CLI surface is:

```bash
qb lib list [--json]
qb lib show <id> [--json]
qb lib add local <id> --path <absolute-path> [--name <name>] [--use]
qb lib add rclone <id> --mount <absolute-path> --remote <remote:path> \
  --rclone-config <rclone.conf> [--binary /usr/bin/rclone] [--name <name>] [--use]
qb lib edit <id> [--name <name>] [--path <path>] [--remote <remote:path>] \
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
```

`qb library` is an alias for `qb lib`. `use <id>` changes the eventual destination of all current
and future torrents that do not have an override. It preserves per-torrent assignments. `use
<id> --all` changes the global target and atomically invalidates every existing override. `assign`
accepts one or more live torrents by full hash or an unambiguous hash prefix. `unassign` uses the
same selectors and can also resolve a persisted assignment after a torrent leaves qB.

These commands never relocate a torrent's current download/seeding data. Routing is resolved when
an archive is planned; after the torrent is detached from qB, the job's library, catalog revision,
backend details, and destination are fixed for crash recovery. A selected library that is offline,
read-only, or disabled causes the task to wait with its source retained. qb-manager never silently
falls back to another library.

`disable` and `delete` reject the active library and any library referenced by assignments or
unfinished archive jobs. `delete` removes only catalog/cached metadata—it never deletes media.
Changing a library path or remote is also rejected while unfinished jobs point to it.

### rclone-mounted libraries

An `rclone_mount` has two deliberately separate paths:

- `mount_path` is an already-mounted filesystem used by media consumers and liveness checks;
- `remote_root` is the `remote:path` used by the rclone CLI for archive writes.

Search and duplicate indexing also use `rclone lsjson` against `remote_root`, after verifying that
the configured mount is live. This avoids walking a slow FUSE tree while still refusing to treat a
disconnected mount as a healthy library.

`remote_root` must name a configured remote (for example `cloud:Media`). Inline rclone backends
are rejected because their URL-like values can contain credentials that must not enter catalog,
SQLite, logs, or Telegram.

qb-manager does not mount or unmount FUSE. Manage the mount with systemd, Docker, or another
supervisor and pass its mount/unmount events into a container with bind propagation. The rclone
config must be readable by the service but should remain read-only and private.

`mount_path` must expose `remote_root` (or its configured parent); the process can verify the
FUSE type and remote connectivity, but it cannot prove that two independently configured paths
refer to the same account.

Cloud archive uses a conservative rclone worker. It uploads into a job-unique hidden staging path,
verifies paths and lengths, creates a job-bound hidden claim in an empty final path, and copies the
payload remote-to-remote while excluding both reserved markers. It then verifies the final payload
and writes the completion marker last. A partial final is resumed only if its claim matches the
same immutable job; a missing or different claim is treated as a conflict and the local source is
retained. After a verified commit, staging cleanup first revalidates the job-bound staging marker
and is otherwise best effort: a transient purge failure can leave a safe hidden duplicate and emits
its path for operator cleanup without invalidating the final archive.

The HDD default deliberately uses `rclone check --size-only`: the marker's payload-manifest
SHA-256 hashes the canonical relative-path/length manifest, not the media bytes. A separate cleanup
SHA-256 binds the captured source root and path identities; it is also not a media-content hash.
The independent final proof is the layout plus file count and total bytes. This avoids a second
full media read but cannot detect same-length content corruption in a pre-existing object. Cloud
archive also omits empty directories and filesystem metadata. `transfers`, `checkers`, and
`multi_thread_streams` default to `1`, `2`, and `1` for low-IO/two-core hosts.

The remote CLI is the commit authority. A successful archive may appear through `mount_path` only
after rclone's directory-cache interval; tune or refresh that host-managed mount separately.

## Scope and activation

```yaml
safety:
  mode: observe       # observe | active
  required_tags: [qb-manager]
```

Every required tag must be present on the live qB torrent. Active mode with an empty list is an
invalid configuration. `runtime.dry_run: true` is a legacy/emergency override that also forces
observe behavior; prefer `safety.mode` for normal operation.

Recommended activation sequence:

1. Keep `observe` and all feature `enabled` flags false.
2. Configure paths, credentials, and the Docker hook.
3. Run `doctor`, then `run --once --dry-run`.
4. Add `qb-manager` only to intended torrents.
5. Enable one feature, review another dry-run, then set `mode: active`.

## Runtime and low-IO tuning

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

- `sync_interval_secs`: incremental qB refresh and hook fallback cadence.
- `poll_interval_secs`: full maintenance cadence.
- `storage_profile`: controls legacy/default reconciliation and probe batches; each v2 library can
  set its own `index_interval_secs` (30 minutes local and 60 minutes rclone by default).
- `disk_io_concurrency`: global HDD-heavy permits shared by indexing, probing, and archive.
- `probe_concurrency`: concurrent ffprobe tasks within the disk limit.
- `remux_concurrency`: concurrent files in one faststart tree. Keep `1` on rotational disks.

The process uses one state-database instance lock. `job_dir` is retained for importing pre-0.1 JSON
queues and journals; all new durable work uses SQLite. The legacy flat queue importer accepts at
most 1 MiB and 4,096 non-empty hash entries, and each legacy event file is limited to 16 KiB.

The current single archive worker is awaited by the daemon's main polling loop. A long rclone or
cross-filesystem transaction can therefore delay later qB refreshes, hook imports, and maintenance;
Telegram polling and outbox delivery run independently. Each rclone subprocess has a 24-hour
timeout, but a transaction may use multiple commands and retries, so this is not a 24-hour limit on
the whole archive job. Durable phases allow recovery after a crash.

## Download-complete hooks

```yaml
hooks:
  finished:
    enabled: true
    inbox_dir: /srv/qbittorrent/downloads/.qb-manager/inbox
    max_attempts: 12
```

`inbox_dir` must be the manager view of the same directory used by the qB container hook. Relative
paths are resolved under `download_dir`. Each import pass examines at most 1,024 directory entries,
processes at most 256 `.job` files, and accepts only regular UTF-8 event files no larger than
16 KiB. These are per-pass limits, not a total backlog limit; remaining valid events are handled on
later passes.

Invalid events are moved to `quarantine`, and retry exhaustion produces a `dead_letter` job visible
through `qb jobs list`. Neither is blindly replayed or treated as routine success: inspect and
remove quarantined files, and explicitly retry a dead-letter job only after correcting its cause.

## Internal HTTP response bounds

qBittorrent login, version, mutation, and error response bodies are limited to 64 KiB; successful
torrent-list, sync-delta, per-hash torrent, and file-list bodies are limited to 64 MiB. Ordinary
Telegram API responses are limited to 256 KiB, while `getUpdates` is limited to 4 MiB. Exceeding a
limit fails that request instead of buffering the rest of the body. These are specific HTTP/import
work bounds, not a claim that every runtime or persisted collection has a fixed hard maximum.

## Archive and organizer

```yaml
archive:
  enabled: false
  conflict_policy: fail      # fail | suffix

organizer:
  strategy: original_name    # original_name | media_code
```

`original_name` is generic. `media_code` uses the built-in normalized-code extractor. `suffix`
chooses a new numbered directory; neither policy merges existing content.

`rules.min_file_size_mb` controls both the optional qB priority filter and exact-manifest cleanup
during archive. `rules.video_exts` controls media discovery. `rules.code_strip_patterns` accepts
extra regular expressions removed before code extraction; invalid expressions fail when used.

## Media presets and checks

```yaml
media:
  preset: none               # none | jellyfin_edge | custom
```

`jellyfin_edge` applies the project's tested H.264/HEVC, common audio, MP4/MKV Direct Play profile
and faststart extensions. It does not enable a feature. Select `custom` when editing codec and
container lists yourself.

```yaml
codec_check:
  enabled: false
  allowed_video_codecs: [h264, hevc]
  allowed_audio_codecs: [aac, mp3, ac3, eac3, opus, flac]
  allowed_containers: [mp4, m4v, mov, mkv]
  require_audio: true
  ffprobe_path: ffprobe
  timeout_secs: 120
  state_file: /var/lib/qb-manager/codec-alerts.json
  scan_completed_in_daemon: true
```

Only download-complete managed torrents are probed by the daemon. The compatibility field name
`scan_completed_in_daemon` means download-complete, including torrents that are still `seeding`;
it does not make them `archive_ready`. Results include a check key containing the torrent and
profile, so unchanged content is not re-probed.

```yaml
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

Faststart is a stream copy, not an encode, and runs only after qB detach. A temporary output is
validated before replacement. With `fail_archive_on_error: false`, the original media remains and
archive can continue.

## Duplicate and small-file checks

```yaml
dup_check:
  enabled: false
  scan_new_in_daemon: true
  new_torrent_scan_secs: 300
  check_library: true
  check_qb: true
  state_file: /var/lib/qb-manager/dup-alerts.json

skip_small_files:
  enabled: false
```

Both daemon paths are limited to managed tags. Duplicate/search indexes contain top-level entries
and are maintained separately for every enabled library. If a library is offline, its last complete
snapshot remains available but is marked `stale`; an incomplete refresh is never interpreted as
“no duplicate.” Use `qb lib refresh [<id>]`, `qb find ... --source library`, and the library sections
of `qb status [--json]` to inspect freshness; `qb lib check` performs a live health check. Torrent
counts are mutually exclusive: `downloading`, `seeding`, and `archive_ready`. A fully downloaded
torrent remains `seeding` while qB is uploading it and becomes `archive_ready` only in
`stoppedUP`/`pausedUP`. The small-file feature sets qB file priority to zero; it does not delete
paths.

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

The timer starts when an unhealthy signal is first observed and resets on progress, amount-left,
or state recovery. An observation gap longer than `max(2 * poll_interval_secs, 60)` also starts a
new episode because continuity was not observed. `telegram_confirm` is recommended. `auto_delete`
still requires active mode, managed tags, canonical path checks, a final live rule/tag/hash check,
and a successful audit write.

The JSONL audit records the magnet URI, tracker URL, torrent name, and paths. Magnet/tracker values
may contain a private tracker passkey. Newly created audit files use mode `0600` on Unix, but they
still need restricted backups, retention, and log rotation; see the deployment guide.

## Telegram notifications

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

In active mode, an empty `allowed_user_ids` list is rejected whenever destructive Telegram buttons
could be shown. Use numeric Telegram user IDs, not usernames. All messages explicitly use Telegram
HTML parse mode, and every dynamic value is escaped. Library wait/recovery, remote verification
failure, and archive completion use the same localized HTML-card layout.
