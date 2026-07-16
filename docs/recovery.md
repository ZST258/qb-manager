# Recovery and durable jobs

[简体中文](recovery.zh-CN.md) · English

The SQLite database defaults to `/var/lib/qb-manager/state.db`. Keep the database and its WAL/SHM
files on persistent local storage and back them up together while the service is stopped.

## Inspect

```bash
qb status
qb jobs list
qb jobs list --json
```

The three status counts are unresolved completion hooks, unfinished archive transactions, and
undelivered Telegram notifications.

## Hook jobs

Hook events move through `pending`, `retry_wait`, `completed`, and `dead_letter`. Missing qB
metadata or a temporarily unavailable bind mount is retried with bounded exponential backoff.

```bash
qb jobs retry <hook-or-notification-id>
```

Retry resets the attempt count only for an unresolved hook or notification. Fix its last error
first.

Invalid inbox files are moved to an inbox `quarantine` directory. Inspect and remove them manually;
they are never interpreted as torrent hashes after validation fails.

## Archive jobs

Archive states normally progress through `planned`, `detached`, `optimized`, `committed`, and
`completed`. `needs_attention` means reconciliation found an ambiguous or failed state.

Before manual work, stop the service and record all three paths shown by `qb jobs list`:

- `source`: original managed download path;
- `staging`: destination-side private temporary path;
- `destination`: final immutable choice for this transaction.

Typical safe cases:

- destination exists, source and staging do not: restart; reconciliation marks complete;
- staging exists and destination does not: restart; reconciliation commits staging;
- source exists and both destination and staging do not: restart; transfer resumes;
- source and destination both exist with the identical relative-file layout and per-file lengths:
  reconciliation syncs the destination and removes source;
- source and destination differ, or all three paths are missing: preserve the database and paths,
  then investigate manually.

To stop automatic recovery without changing qB or any path:

```bash
qb jobs cancel <full-torrent-hash>
```

The command prints every recorded path. It does not delete staging or source data.

## Telegram jobs

Notification delivery retries up to 12 attempts before `dead_letter`. Confirmation requests expire
after five minutes. An action found in `executing` during startup becomes `interrupted`; it is never
replayed automatically. Re-open the live qB state and request a new review if needed.

## Database failure

Do not delete a damaged database while archive paths are in flight. Stop the service, copy the
database plus `-wal` and `-shm`, and use SQLite recovery tooling on the copy. A fresh database loses
the fixed transaction paths and therefore cannot safely infer old archive intent.
