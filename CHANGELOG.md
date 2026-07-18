# Changelog

All notable changes are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and releases use semantic versioning.

## [Unreleased]

## [2.0.1] - 2026-07-18

### Fixed

- Invoke Linux `renameat2(RENAME_NOREPLACE)` through the kernel syscall so the release binaries
  retain atomic no-replace publication without requiring a newer glibc wrapper symbol.
- Run the required release-consistency build in the same `cross 0.2.5` glibc environment as the
  tagged Release workflow, preventing host-only CI builds from missing release linker failures.

## [2.0.0] - 2026-07-18

### Added

- Added exact, case-sensitive `qbm-<library-id>` routing for attached torrents, ahead of persisted
  per-torrent assignments and the default archive library, with fail-closed conflict/disabled
  handling and durable de-duplicated Telegram warnings.
- Added a read-only, four-view status dashboard with Overview, Archive, Libraries, and Issues
  pages, keyboard navigation, a compact archive rail, and centered ultra-wide layouts.
- Added truecolor, 256-color, conservative 16-color, and monochrome terminal themes so Xshell and
  other SSH clients retain readable hierarchy without requiring local profile changes.
- Added bilingual first-run and interface guides for operators who are new to qBittorrent archive
  workflows.

### Changed

- Renamed the operator-facing global/active archive destination to “default archive library” while
  preserving `qb lib use`, `active_library`, JSON, SQLite, and recovery compatibility.
- Split the dashboard footer into a live/view anchor and width-aware controls; Ctrl+C remains
  functional without duplicating the visible `q quit` action.
- CLI help, status badges, tables, and Telegram operational cards now share one restrained
  deep-archive visual language while preserving every command, option, JSON field, callback, and
  exit code.
- Split the largest production and test sources by responsibility using same-scope includes. This
  is an organization-only change: archive visibility, dispatch, state transitions, and ordering
  are unchanged.

### Fixed

- Reset every in-memory TUI frame before differential rendering so sparse tabs cannot retain
  progress glyphs from the previously displayed page in Xshell or other terminals.

### Security

- Terminal capability detection no longer sends RGB colors blindly to terminals that advertise
  plain `xterm`; untrusted CLI text and Telegram HTML remain sanitized and bounded.
- Re-audited bounded channels, worker/semaphore ownership, SQLite locks, hook permission events,
  systemd writable paths, secret redaction, and shutdown lifetimes for the stable release.

## [2.0.0-rc.5] - 2026-07-18

### Changed

- New local and rclone workspace jobs automatically use persisted `hardlink_cow_v1` materialization
  when the frozen source and workspace are on one hardlink-capable filesystem, otherwise retaining
  `copy_v1`. Existing jobs never change protocol.
- Hardlinked workspaces preserve Faststart copy-on-write behavior, rclone's seekable retry source,
  sampled content gates, and atomic publication while eliminating the initial full data copy.

### Fixed

- Hardlink-induced ctime changes are bounded by a durable job-owned COW marker and a strict
  post-link source identity; shared inodes are never chmodded, and local permission sanitization is
  deferred until the source links have been removed.
- Workspace cleanup now resumes safely after a crash between removing the COW marker and its empty
  job directory, while still rejecting any unowned residual entry.
- Atomic deployment restores the original `safety.mode` when a pre-commit quiescence check or
  rollback aborts the upgrade, so a failed deployment cannot leave an active service in observe.

## [2.0.0-rc.4] - 2026-07-18

### Changed

- New archives bind file content with `sampled_sha256_100x1m_v1`: files up to 100 MiB are read in
  full, while larger files read 1 MiB from the center of each of 100 equal intervals. Intermediate
  phase checks use frozen path/layout/device/inode/timestamp/mode metadata instead of rehashing.
- Retired full-file SHA-256 execution. Legacy full-hash identities remain recognizable but fail
  closed when content verification is required; an offline, exact-hash `jobs rebuild-planned`
  command can replace cancelled, never-detached jobs with new sampled-baseline job identities.

### Fixed

- Workspace small-file cleanup now authorizes deletion against the verified filesystem snapshot
  instead of qBittorrent's nominal torrent size, allowing safe cleanup of partially materialized
  priority-zero files while still rejecting replacements and post-verification changes.
- Atomic deployment no longer queries the daemon-only control socket while the service is
  intentionally offline; candidate gate/release/commit validation now runs after the gated
  candidate control socket is ready and before the rollback-safe commit boundary.

## [2.0.0-rc.3] - 2026-07-18

### Changed

- Archive, automation, live status, CLI search, and Telegram read paths consume one daemon-owned
  qBittorrent snapshot. The broker initializes only with `sync/maindata?rid=0`, advances on one
  fixed one-second incremental stream, and cannot be refreshed on demand by child modules.
- Idempotent qBittorrent reads retry short transport interruptions before a durable archive retry
  is scheduled; mutation requests remain single-shot.
- The private control socket shares immutable torrent vectors, bounds bulk response concurrency and
  I/O time, and moves blocking catalog/SQLite search work off the async reactor.
- All supplemental qB reads, authentication, and mutations now pass through one bounded broker.
  Configurable global/write pacing limits output frequency; safe read failures cool before
  returning ahead of ordinary queued work, while ambiguous mutations remain single-shot.
- Unix SIGTERM/SIGHUP now use the same phase-boundary shutdown path as SIGINT, so systemd stop does
  not bypass durable archive-worker shutdown.

### Fixed

- High-frequency `qb status` and concurrent `qb find` calls no longer amplify qBittorrent WebAPI
  connection pressure or cause otherwise-ready archive jobs to rotate through exponential backoff.

## [2.0.0-rc.2] - 2026-07-18

### Changed

- Rclone archives now finish all cleanup, Faststart, naming, and verification in the local
  workspace, upload directly to a job-owned `<media-code>.incomplete` directory guarded by
  `.ignore`, and publish with a same-remote server-side directory rename. New jobs no longer use a
  separate remote workspace or copy a partial payload into the final media name.
- Directory publication now requires rclone's structured native-DirMove success evidence and a
  retained job-bound publish-proof marker. A file-move fallback, missing success evidence, or an
  ambiguous final/incomplete result is parked as `needs_attention` and can never be activated by an
  automatic retry.
- The deprecated `remote_workspace_root` catalog field remains readable for recovery compatibility
  but is no longer required or used by new archive jobs. Library indexes, search, duplicate checks,
  and Telegram read views exclude `.incomplete` entries.

### Fixed

- Telegram search and paginated list cards now label their context and separate it from the first
  result, so a query or library name cannot be mistaken for a result row.
- Stable container tag promotion derives the major and minor aliases from the verified release tag
  instead of advancing stale 1.x aliases.
- The terminal dashboard now uses Ratatui 0.30/Crossterm 0.29, removing the unmaintained `paste`
  dependency and the affected older `lru` release from the locked graph while retaining MSRV 1.88.
- OAuth-backed rclone configuration now lives in a dedicated service-owned private directory that
  is the unit's only writable `/etc` exception. Atomic deployment verifies and installs the
  packaged unit after backup, and a pre-commit rollback restores the prior `/etc` or vendor unit.

## [2.0.0-rc.1] - 2026-07-17

### Added

- Added a modern color-aware CLI (`--color auto|always|never`) and a responsive live `qb status`
  dashboard. Interactive terminals refresh until `q`, `Q`, or Ctrl+C; `--once`, `--json`, and
  non-TTY output remain one-shot and automation-safe.
- Added durable archive activity, bounded per-job event history, candidate waiting reasons,
  retry/error aggregation, per-file operation/progress details, and additive `status --json`
  `status_version`, `generated_at`, `archive_pipeline`, `issues`, and Telegram transport/queue
  fields. Existing fields and the meanings of `archive_ready` and `quiescent` are unchanged.
- Added Telegram `/find [--source all|library|qb]`, `/libraries`, `/library <id>`, and paginated
  `/library <id> contents`, backed by cached library indexes with stale/offline reporting and
  managed-only qB scope.
- Added Telegram webhook delivery with a private HTTP listener, secret-header validation, durable
  update insertion before acknowledgement, registration health monitoring, and a polling fallback.
- Added `qb uninstall` with dry-run/JSON reporting, fail-closed ownership and mount boundaries, a
  default data-preserving mode, and an explicitly confirmed internal-data purge mode that never
  targets media, downloads, external workspaces, rclone, qBittorrent, or Docker.

### Changed

- New archive jobs use one destination-folder rule for bare files, nested files, and directory
  torrents: the exact extracted media code (or deterministic source-name fallback), without a
  torrent-hash suffix. Existing library contents are not renamed, and conflicts still obey
  `archive.conflict_policy`. Unfinished jobs reserve destinations in SQLite before detach so equal
  codes cannot race; suffix selection is reserved atomically and fail mode leaves qB attached.
- Catalog v2 requires every archive-enabled library to use an external local `workspace_root`.
  Source identity is frozen before detach; source data is copied into a job-owned workspace, and
  small-file cleanup plus Faststart run only there. The media library is not written until final
  publish.
- Local publish now uses Linux `renameat2(RENAME_NOREPLACE)` and requires the workspace and media
  root on one filesystem. Rclone archives additionally require a non-overlapping
  `remote_workspace_root`; upload/verification happens there before the final cloud publish and
  completion marker.
- SQLite schema v4 stores archive telemetry and a crash-safe Telegram update queue. Read-only
  interrupted Telegram commands are replayable; interrupted mutations require review.

### Fixed

- The installed `qb` command now runs root-invoked ordinary commands as the `qb-manager` service
  account, while preserving root only for a real top-level `qb uninstall`. This keeps direct
  `sudo qb status/find/...` compatible with root-owned, service-group-readable credentials without
  weakening their permissions. Install, atomic deployment, rollback, and uninstall all recognize
  the same exact wrapper asset.

### Security

- Webhook configuration accepts only an HTTPS public URL with a non-root path, an IP socket for the
  private listener, and a 32-256 character secret loaded from a permission-checked file. Direct
  public HTTP exposure is unsupported; terminate TLS in a reverse proxy.
- Archive probes, copies, cleanup, ffprobe, and ffmpeg no longer run inside a media-library tree.
  Conflict handling remains fail-closed and local publication never overwrites an existing path.

### Compatibility and upgrade notes

- This is a major, offline migration: config remains v2, catalog changes from v1 to v2, and SQLite
  changes from schema v3 to v4. First make the old service observe-only and `quiescent=true`, stop
  only qb-manager, checkpoint/integrity-check and back up SQLite/config/catalog, run
  `qb lib migrate-catalog` with reviewed workspace mappings (or disable archive for browse-only
  libraries), then let the new binary migrate SQLite and pass staged doctor/library/dry-run checks.
- The bundled atomic deployment helper implements that ordering and restores the v1 catalog and v3
  database before restarting the prior binary if the observe gate fails. The generic installer
  refuses an in-place cross-major upgrade.
- Webhook mode is opt-in. Existing installations and hosts without reverse-proxy TLS continue to
  use polling.

## [1.0.0-rc.2] - 2026-07-17

### Fixed

- A regular file saved directly under the canonical download root is now archived inside a
  readable wrapper directory named from its extracted media code, such as `LULU-277`, without a
  torrent-hash suffix. The media filename itself is preserved; if no code can be extracted, the
  source file stem is used.
- Nested files and directory torrents retain the configured organizer behavior. Exact-code
  wrapper conflicts continue to obey `archive.conflict_policy` and never overwrite or merge an
  existing directory.

### Compatibility and upgrade notes

- Config v2, catalog v1, SQLite schema v3, existing archive jobs, and completed destinations are
  unchanged. This behavior applies only to archive jobs planned after the upgrade.
- This code change starts a new RC soak; `v1.0.0-rc.1` remains immutable and cannot be promoted as
  the stable release candidate.

## [1.0.0-rc.1] - 2026-07-17

### Added

- Added the first 1.0 release-candidate contract: documented CLI/config/catalog compatibility,
  additive `status --json` archive-phase, executing-action, legacy-review, and `quiescent` fields,
  deterministic Linux GNU archives, CycloneDX/SPDX SBOMs, provenance attestations, and immutable
  container tags.
- Added a generic atomic host deployment script, bilingual release checklists, non-root and shared
  group hook guidance, rollback boundaries, deployment manifests, and explicit soak gates.
- Added a four-layer editable system architecture diagram and bilingual SVG exports describing the
  bounded Telegram executor, durable planner, and single low-I/O archive worker.

### Changed

- `Cargo.toml` is now the sole version source. `--version` retains its standard first line and adds
  reproducible commit, target, and profile metadata without embedding build time.
- Archive execution moved out of the qB snapshot loop. The main loop performs snapshot refresh,
  candidate validation, and durable enqueue only; one background worker owns detach, Faststart,
  local/rclone transfer, verification, and recovery. It advances one durable phase per turn and
  checks shutdown before starting the next phase.
- Telegram uses a separate bounded executor with immediate callback acknowledgement, explicit
  queue-full feedback, in-place result cards, six-item sorted pagination, localized lifecycle
  labels, and role-aware help/input guidance.
- Incremental qB sync now uses typed patches and an explicit uninitialized/authoritative snapshot
  state. Duplicate lookups query SQLite in batches of at most 128 instead of loading the complete
  media index; dead observations reconcile in one transaction. Codec probes and index work run in
  the background under the same single disk permit, retain at most 64 diagnostics, and codec/dup
  state files are each saved at most once per pass. Runtime settings are parsed only after their
  inode/mtime/size fingerprint changes.
- Finished-hook watching ignores metadata/access/remove/temp/quarantine events and wakes only for a
  direct-child `.job` create or committed rename. Shared-group inboxes use mode `2770`; hook jobs
  use `0660` without repeated daemon chmod activity, and the producer repairs an unsafe existing
  inbox mode while accepting an already-correct group-owned directory.

### Fixed

- Observe mode and `runtime.dry_run` now feed one mutation gate enforced by qB client methods,
  torrent control, CLI, Telegram, automation, and archive paths. Read-only torrent list/show remain
  available while the daemon holds its instance lock.
- Failed first synchronization can no longer create an empty automation baseline, attach tags, or
  authorize absence-based recovery. Invalid deltas preserve the last-known-good snapshot.
- Telegram proposals execute only after a successful `approved -> executing` SQLite compare-and-
  swap. Target proposals persist full hash, `added_on`, and path identity and revalidate tags and
  archive ownership at approval; pending proposals are capped at ten per user and group.
- qB detach remains `detaching` after HTTP 2xx until an exact hash lookup proves absence. Query
  failure or a still-present hash preserves source files for retry.
- Faststart now reserves UUID output files with `create_new`, never removes an unknown collision,
  validates and fsyncs output and parent directories, then atomically replaces the media file.
- Canonical destructive paths reject parent traversal, symlink escape, nested mounts/cross-device
  source trees, and rclone remote traversal. qB response hashes and sync map keys are validated at
  the response boundary; unchecked short-hash slicing was removed.

### Security

- Credential files must be non-symlink regular files owned by the service user at `0600` or by
  root and the service group at `0640`; empty credential environment variables correctly fall back
  to files. Unauthenticated localhost and non-loopback plain HTTP require separate explicit flags.
- qB, Telegram, rclone, ffprobe, and ffmpeg diagnostics use bounded generic/known-secret redaction.
  Child processes inherit a small explicit environment allowlist rather than arbitrary
  `QB_MANAGER_*`, cloud, or CI credentials; only rclone invocations may additionally inherit
  `RCLONE_CONFIG_PASS` for encrypted configuration files.
- Legacy JSON archive journals are permanently non-executable and surface only as
  `needs_attention`; SQLite schema v3 is the sole automatic archive protocol.
- GitHub workflows use `ubuntu-24.04`, Rust 1.88.0 for MSRV/release, full action commit pins with
  checkout credentials disabled, RustSec/cargo-deny/gitleaks, shell/action/document/diagram checks,
  multi-architecture container builds, package smoke tests, and post-upload checksum verification.

### Compatibility and upgrade notes

- `config_version: 2`, catalog v1, and SQLite schema v3 remain unchanged. New qB transport/auth and
  hook-access fields have safe defaults; deployments that intentionally use qB localhost bypass
  must set `qbittorrent.auth.allow_unauthenticated_localhost: true`.
- Documented CLI and JSON fields, config v2, and catalog v1 are compatibility surfaces for 1.x.
  Rust crate modules remain internal. Hidden legacy commands remain available with warnings until
  2.0.
- This RC must complete two maintenance cycles in observe mode and a restart-free 24-hour active
  soak before a stable `v1.0.0` may be created. Any code change restarts that clock.

## [0.2.1] - 2026-07-16

### Changed

- `qb status` now reports mutually exclusive `downloading`, `seeding`, and `archive_ready` counts.
  Download-complete torrents that are still uploading remain `seeding`; download-complete hooks
  also wait until qB's Web API confirms that no bytes remain before read-only analysis.
- Incremental qB sync now parses changed torrents before mutating only those snapshot entries,
  avoiding a full map clone on every delta. Codec/duplicate/seen caches and durable SQLite history
  are pruned periodically instead of growing for the process lifetime.
- Telegram callback polling uses bounded exponential backoff, persists offsets only when they
  advance, stops a failed outbox batch before hammering the endpoint, and delivers the outbox from
  a task independent of the main archive loop.
- Documented the current single archive-worker availability limit, per-rclone-command 24-hour
  timeout (not an end-to-end transaction limit), sensitive dead-audit retention, and required
  operator cleanup for quarantine/dead-letter queues.
- Reworked the English and Simplified Chinese guides around the verified v2 behavior, with editable
  Draw.io sources and exported architecture, routing, transaction, low-IO, deployment, and recovery
  diagrams.

### Fixed

- Archive detach now revalidates the exact live hash, required tags, archive-ready state, and source
  path both before expensive preflight and immediately before detach. Post-detach v2 recovery gates
  optimization, commit, and source cleanup on the hash remaining absent from qB, and returns a
  `cleaning` job to `committed` if that torrent was re-added.
- Legacy recovery no longer infers `Prepared` as detached from qB absence, never consumes journals
  in observe mode, and pauses any legacy recovery whose hash is live again.
- Dead-torrent continuity restarts after an excessive observation gap. Automatic and Telegram
  deletion paths re-fetch the exact torrent and revalidate the active safety mode, managed tags,
  current rule/reason, continuous threshold, and canonical path; metadata-less dead torrents never
  authorize `deleteFiles=true`.

### Security

- qBittorrent and Telegram clients reject HTTP redirects so login/API-key bodies and bot-token URLs
  are not forwarded. Response buffering is bounded at 64 KiB/64 MiB for qB and 256 KiB/4 MiB for
  Telegram ordinary/`getUpdates` responses.
- Hook ingestion accepts only regular UTF-8 files up to 16 KiB and bounds each pass to 256 jobs from
  1,024 directory entries. Legacy queues are regular-file checked and bounded to 1 MiB/4,096 hashes
  with 16 KiB event files; symlink/special-file inputs are rejected or quarantined.
- Root installation now rejects symlinked/non-regular targets, preserves existing state/catalog
  ownership and modes during upgrades, and creates an initial catalog only in a new state directory.
- Destructive Telegram paths require an existing canonical content path before file deletion; dead
  audit records remain fail-closed and their magnet/tracker passkey exposure is documented.
- Tag builds now create the GitHub Release before uploading binaries and preserve the `deploy/` and
  `scripts/` directory layout in release archives, so the bundled installer remains usable.

## [0.2.0] - 2026-07-16

### Added

- Safe intent-based CLI: `init`, `run`, `status`, `find`, `check`, `optimize`, `doctor`, and `jobs`.
- Strict versioned configuration with observe-first defaults, tag scoping, credential files, and
  Docker path mapping.
- SQLite WAL state for hooks, continuous dead observations, archive transactions, Telegram outbox,
  callback offsets, and two-step actions.
- Crash-recoverable archive transactions with qB file manifests and staged cross-filesystem copy.
- Bilingual escaped Telegram HTML cards and authorized confirmation workflow.
- Incremental qB snapshots, cached library indexes, bounded HDD work, and external-process timeouts.
- Version 2 multi-library catalog with local and rclone-mounted backends, atomic `qb lib` CRUD,
  global hot switching, and durable per-torrent routing overrides.
- `init --catalog-output` and non-overwriting companion-catalog creation for new installations.
- Fail-closed rclone CLI archive transactions with remote staging/verification, completion markers,
  crash resume, and source retention until the final remote state is proven. Its payload-manifest
  SHA-256 covers only the canonical path/length layout; a separate cleanup digest binds captured
  source identities, but neither hashes media bytes. Size-only verification cannot detect
  same-length content corruption, and cloud archives omit empty directories/filesystem metadata.
- Per-library cached search/duplicate indexes and health/freshness reporting in CLI and localized
  Telegram HTML cards.
- English and Simplified Chinese documentation, systemd/Compose deployment, multi-architecture
  container and release workflows.

### Changed

- New configurations use `config_version: 2` and an independent `libraries.yaml`; v1
  `paths.dest_dir` installations can be migrated with `qb lib migrate` without moving media.
- The runtime container now includes rclone. Compose documents a host-managed, propagated FUSE
  mount and read-only rclone credentials.

### Security

- Removed committed credentials and rewrote reachable Git history.
- Sanitized request errors so Telegram bot tokens in request URLs are not logged.
- Bound post-commit source cleanup to the optimized root and per-entry device/inode identity on
  Unix; replaced entries and small files whose lengths changed are preserved instead of deleted.
- Destructive callbacks re-fetch the live torrent and validate tags and canonical paths.

## [0.1.0] - Unreleased

First planned public release.
