# Recovery and durable jobs

[简体中文](recovery.zh-CN.md) · English

The SQLite database defaults to `/var/lib/qb-manager/state.db`. Keep the database and its WAL/SHM
files on persistent local storage and back them up together while the service is stopped.

## Inspect

```bash
qb status
qb jobs list
qb jobs list --json
qb lib list
qb lib assignments
qb lib check
```

The three job counts are unresolved download-complete hooks, unfinished archive transactions, and
undelivered Telegram notifications. Torrent lifecycle counts are separate and mutually exclusive:
`downloading`, `seeding`, and `archive_ready`; download-complete seeding is not archive-ready.
Literal `completed` values below are persisted job-state names, not torrent lifecycle labels.

## Download-complete hook jobs

Hook events move through `pending`, `retry_wait`, `completed`, and `dead_letter`. Missing qB
metadata or a temporarily unavailable bind mount is retried with bounded exponential backoff.

```bash
qb jobs retry <hook-or-notification-id>
```

Retry resets the attempt count only for an unresolved hook or notification. Fix its last error
first.

Invalid inbox files are moved to an inbox `quarantine` directory. Inspect and remove them manually;
they are never interpreted as torrent hashes after validation fails.

Hook quarantine and `dead_letter` are operator queues, not automatic garbage collection. Monitor
both: remove quarantined files after inspection, and use `qb jobs retry` for a dead-letter item only
after fixing its recorded cause. Each current hook event is limited to 16 KiB; one import pass
examines 1,024 directory entries and processes 256 jobs. The pre-0.1 flat queue importer is limited
to 1 MiB/4,096 hashes and each legacy event file to 16 KiB.

## Archive jobs

Archive states normally progress through `planned`, `detaching`, `detached`, `optimized`,
`committed`, `cleaning`, and `completed`. Retries keep the current phase and record their error and
backoff separately. A library-wait notification/health status means the selected target is
unavailable before a job detaches. `needs_attention` is a quarantined compatibility state from
pre-release builds that lost the execution phase; it is never resumed automatically.
The recorded job also contains its library ID/type, route source, and catalog revision; use
`qb jobs list --json` to see those fields.

`qb lib use` or `qb lib assign` can redirect a downloading/seeding torrent before its archive
transaction detaches. They do not move current qB data. Once detached, the job's backend snapshot
and destination are immutable; repair that selected library instead of changing the catalog in an
attempt to redirect it. There is no automatic library fallback.

The v2 recovery path checks qB again before optimization and commit, after commit, and on both
sides of the final cleanup authorization. If the exact hash has been re-added—commonly for
seeding—the job preserves the source and waits for operator review. A detected re-add while
`cleaning` returns the job to `committed` before retry. Resolve ownership of the live qB task first;
never bypass this gate by editing SQLite or deleting markers.

Before manual work, stop the service and record all three paths from `qb jobs list --json`:

- `source`: original managed download path;
- `staging`: destination-side private temporary path;
- `destination`: final immutable choice for this transaction.

Typical safe cases for local-library jobs:

- destination exists, source and staging do not: restart only if its hidden marker belongs to this
  job and its complete path/length layout verifies;
- staging exists and destination does not: restart only with the matching job claim/marker; an
  incomplete job-owned staging tree is rebuilt while source exists;
- source exists and both destination and staging do not: restart; transfer resumes;
- source and destination both exist: cleanup starts only when the destination marker matches and
  both complete layouts agree;
- staging and destination both exist, a marker/claim is absent or different, staging is incomplete
  while source is missing, or all three paths are missing: preserve the database and paths, then
  investigate manually.

The immutable local snapshot includes the canonical library-root identity. qb-manager does not
recreate a missing root and refuses recovery if a mount/root was replaced. After optimization it
also persists the source kind and, on Unix, the device/inode of the source root and every file and
directory. During `cleaning`, only remaining entries whose path, length, and identity still match
are eligible for deletion; a replaced, new, or changed source entry is retained and stops recovery.

For an rclone job, the SQLite `staging` and `destination` strings are bookkeeping paths in the
configured mount namespace; they are not the authoritative rclone remote staging names. The JSON
`target_snapshot_json` captures the immutable `remote_root`, and the backend deterministically
derives its private remote staging key. Do not delete a partial remote staging tree, claim marker,
or completion marker while the service is running. After mount/remote recovery, restart normally:
the job repairs and rechecks its staging tree, then resumes a partial final only when the hidden
claim belongs to that exact job. A final path without a matching claim is deliberately ambiguous
and requires operator review; qb-manager never adopts or purges it.

Source cleanup is allowed only after the final claim and completion marker both match, the remote
path/length check succeeds, and file count/total bytes match independently. While the source exists,
rclone also checks it against the final paths and sizes. The recorded payload SHA-256 identifies
the canonical path/length layout, while a separate cleanup SHA-256 binds captured source
identities; neither hashes media contents. The low-I/O default does not detect same-length content
corruption. Empty directories and filesystem metadata are outside the cloud payload manifest. If
the remote is delayed, offline, or differs from the manifest, retaining the local source is the
expected safe result. After logical commit, a failed best-effort staging purge leaves only a hidden
duplicate and logs its deterministic path. Stop the service and verify the final markers before
removing that staging path manually; the valid final archive does not depend on this cleanup.

To stop automatic recovery without changing qB or any path:

```bash
qb jobs cancel <full-torrent-hash>
```

The command prints every recorded path. It does not delete staging or source data.

## Library catalog failure

The catalog defaults to `/var/lib/qb-manager/libraries.yaml`; its lock file is adjacent. Keep both
the catalog and SQLite state on persistent local storage and include `libraries.yaml` in backups.
An invalid manual edit is rejected rather than partially loaded. Stop the daemon before restoring a
catalog backup, run `qb lib check`, then compare unfinished jobs against their recorded library
snapshots. Deleting or disabling a referenced library is intentionally refused and never deletes
media.

## Telegram jobs

Notification delivery retries up to 12 attempts before `dead_letter`. Confirmation requests expire
after five minutes. An action found in `executing` during startup becomes `interrupted`; it is never
replayed automatically. Re-open the live qB state and request a new review if needed.

## Database failure

Do not delete a damaged database while archive paths are in flight. Stop the service, copy the
database plus `-wal` and `-shm`, and use SQLite recovery tooling on the copy. A fresh database loses
the fixed transaction paths, library assignments, remote staging keys, and verification records;
it therefore cannot safely infer old archive intent.
