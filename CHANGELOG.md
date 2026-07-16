# Changelog

All notable changes are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and releases use semantic versioning.

## [Unreleased]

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
