# Changelog

All notable changes are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and releases use semantic versioning.

## [Unreleased]

### Added

- Safe intent-based CLI: `init`, `run`, `status`, `find`, `check`, `optimize`, `doctor`, and `jobs`.
- Strict versioned configuration with observe-first defaults, tag scoping, credential files, and
  Docker path mapping.
- SQLite WAL state for hooks, continuous dead observations, archive transactions, Telegram outbox,
  callback offsets, and two-step actions.
- Crash-recoverable archive transactions with qB file manifests and staged cross-filesystem copy.
- Bilingual escaped Telegram HTML cards and authorized confirmation workflow.
- Incremental qB snapshots, cached library indexes, bounded HDD work, and external-process timeouts.
- English and Simplified Chinese documentation, systemd/Compose deployment, multi-architecture
  container and release workflows.

### Security

- Removed committed credentials and rewrote reachable Git history.
- Sanitized request errors so Telegram bot tokens in request URLs are not logged.
- Destructive callbacks re-fetch the live torrent and validate tags and canonical paths.

## [0.1.0] - Unreleased

First planned public release.
