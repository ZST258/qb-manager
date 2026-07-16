# Configuration reference

[简体中文](configuration.zh-CN.md) · English

Generate the current schema instead of copying an old configuration:

```bash
qb-manager init --output /etc/qb-manager/config.yaml
chmod 600 /etc/qb-manager/config.yaml
```

The top-level `config_version` is currently `1`. Unknown fields are rejected so a typo cannot
silently disable a safety control. Run `doctor` after every change.

## Migrating a pre-release configuration

Generate a separate v1 file and copy values deliberately. The temporary aliases `daemon` →
`runtime` and `notify` → `notifications` exist only to make a safe observe-mode startup possible;
they are not a complete activation migration.

- Move every inline qB/Telegram secret to a credential file and rotate any previously committed
  value.
- Add `config_version`, `instance`, `safety`, `archive`, `hooks`, and `organizer` explicitly.
- An old `daemon.dry_run: false` does **not** activate v1; `safety.mode` still defaults to `observe`.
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

`paths.download_dir` and `paths.dest_dir` are manager-visible host/container paths. qB may return a
different container path; translate the longest matching prefix with `path_map`:

```yaml
paths:
  download_dir: /srv/qbittorrent/downloads
  dest_dir: /srv/media/library
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads
```

For a containerized manager, `to` should be the path inside the manager container. A destructive
path must canonicalize to a strict child of `download_dir`; the root itself, a sibling prefix, and a
symlink escape are rejected.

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
- `storage_profile`: HDD uses a 30-minute library-index reconciliation and 32-probe batch; SSD
  uses five minutes and 128.
- `disk_io_concurrency`: global HDD-heavy permits shared by indexing, probing, and archive.
- `probe_concurrency`: concurrent ffprobe tasks within the disk limit.
- `remux_concurrency`: concurrent files in one faststart tree. Keep `1` on rotational disks.

The process uses one state-database instance lock. `job_dir` is retained for importing pre-0.1 JSON
queues and journals; all new durable work uses SQLite.

## Completion hooks

```yaml
hooks:
  finished:
    enabled: true
    inbox_dir: /srv/qbittorrent/downloads/.qb-manager/inbox
    max_attempts: 12
```

`inbox_dir` must be the manager view of the same directory used by the qB container hook. Relative
paths are resolved under `download_dir`. Invalid JSON is quarantined. Retry exhaustion produces a
dead-letter job visible through `qb jobs list`.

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

Only completed managed torrents are probed by the daemon. Results include a check key containing
the torrent and profile, so unchanged content is not re-probed.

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

Both daemon paths are limited to managed tags. Duplicate checks index only the top-level library
directory. The small-file feature sets qB file priority to zero; it does not delete local paths.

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
or state recovery. `telegram_confirm` is recommended. `auto_delete` still requires active mode,
managed tags, path checks, and a successful audit write.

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
  batch_dead_per_poll: true
  poll_error_threshold: 3
```

In active mode, an empty `allowed_user_ids` list is rejected whenever destructive Telegram buttons
could be shown. Use numeric Telegram user IDs, not usernames. All messages are escaped HTML.
