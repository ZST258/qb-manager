# Changelog

All notable changes are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and releases use semantic versioning.

## [Unreleased]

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
