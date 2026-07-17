# Recovery and durable jobs

[简体中文](recovery.zh-CN.md) · English

The SQLite database defaults to `/var/lib/qb-manager/state.db`. Keep the database and its WAL/SHM
files on persistent local storage and back them up together while the service is stopped.

[![Archive recovery decision flow](diagrams/recovery-decision.en.svg)](diagrams/recovery-decision.drawio)

The [editable Draw.io source](diagrams/recovery-decision.drawio) includes English and Simplified
Chinese pages. Use the decision flow together with the persisted job state; a directory that merely
looks complete is never sufficient recovery evidence.

## Inspect

These online checks do not require the daemon's exclusive instance lock:

```bash
qb status                  # live on a terminal; q/Ctrl+C exits
qb status --once           # one human snapshot
qb status --json           # one machine snapshot
qb lib list
qb lib assignments
qb lib check
```

The dashboard also joins archive phase, current operation/file/progress, recent events, candidate
waiting reasons, retries/errors, library health, and Telegram transport/update queues. A refresh
failure keeps the previous snapshot and marks it stale. The three legacy `qb status` job counts are
unresolved download-complete hooks, unfinished archive transactions, and undelivered Telegram
notifications. Its torrent lifecycle counts are separate and mutually exclusive: `downloading`,
`seeding`, and `archive_ready`. `archive_ready` is computed for all qB torrents from completeness
and the stopped upload state only; it does not check required tags, archive gates, path safety, or
library health, and does not equal the number of torrents that will actually be archived.
Download-complete seeding is not archive-ready. Literal `completed` values below are persisted
job-state names, not torrent lifecycle labels.

Every `qb jobs` subcommand acquires the same exclusive instance lock as the daemon. Stop the service
before listing, retrying, or cancelling jobs, and keep it stopped while inspecting paths:

```bash
sudo systemctl stop qb-manager
qb jobs list
qb jobs list --json
```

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

The durable state machine is:

```text
planned -> detaching -> detached -> optimized -> committed -> cleaning -> completed
```

- `planned`: qB still owns the torrent. Its job ID, source, original qB file manifest, and captured
  `codec_ok` are fixed; a changed global route or per-torrent assignment can replan only the
  library, route/catalog fields, backend snapshot, staging, and destination.
- `detaching`: those target-route fields have been atomically claimed and frozen before qB is asked
  to remove the torrent with `deleteFiles=false`.
- `detached`: qB removal is proven, but the frozen source may not yet have been copied and verified
  in its external job workspace.
- `optimized`: the workspace payload has been copied, verified, small-file-filtered, and
  conditionally Faststart-remuxed. The original download tree is still preserved.
- `committed`: the final destination is verified, but source deletion is not yet authorized.
- `cleaning`: destination checks and live-qB gates permit only the captured source entries to be
  removed.
- `completed`: commit and authorized cleanup are durable. `cancelled` is a separate terminal
  operator state.

An interrupted `detaching` job is resolved with an exact qB hash lookup: if the hash is still live,
the state returns to `planned` and only its route fields can be replanned; if absent, it advances to
`detached` with the frozen target. A qB query error leaves it in `detaching` for retry rather than
guessing either outcome. `qb lib use` and `qb lib assign` never move current qB data. Once
`detaching` has successfully claimed the route, changing the catalog cannot redirect that
transaction and there is no automatic library fallback. Repair the recorded target instead. The
job stores its library ID/type, route source, catalog revision, immutable backend snapshot, and all
three paths; inspect them offline with `qb jobs list --json`.

Archive failures keep the current safe phase and persist `last_error`, `attempts`, and
`next_attempt`. Delays of 30, 60, 120, 240, 480, 960, then 1,800 seconds set the **earliest** next
eligibility; attempts continue without a limit at 1,800-second eligibility intervals. Actual
recovery runs only at startup or a maintenance pass, so the default 300-second poll and a long
backoff can delay it further. The single worker advances one ready phase at a time. Archive jobs do
not enter `dead_letter`. `needs_attention` is a
quarantined compatibility state from pre-release builds that lost their execution phase and is
never resumed automatically. A library-wait health event before detach keeps the torrent in qB and
is checked again on later maintenance passes.

Legacy JSON archive journals under `runtime.job_dir` are never executed in 2.x, regardless of qB
presence or safety mode. They are counted as `legacy_needs_attention` and force
`status --json.quiescent` false until an operator inspects them. SQLite schema v4 is the only
automatic archive transaction source of truth.

Do not change archive small-file or Faststart policy while any job is still pre-optimization in
`planned`, `detaching`, or `detached`. A process that later resumes it uses its current
`rules.min_file_size_mb` and `faststart.*` settings, while the original qB manifest and
creation-time `codec_ok` remain persisted; route replanning refreshes neither. Archive cleanup is
independent of `skip_small_files.enabled`. Layout-v2 deletion/remux happens only in the external
workspace copy. Raising the threshold after planning can bypass the initial nonempty-payload
precheck, produce an empty workspace payload, and strand the job. Let every
such job reach `optimized`, or cancel a cancellable phase and take permanent manual ownership,
before changing these settings.

The initial path performs its last live GET before claiming `detaching`; after qB returns 2xx for
delete, an exact query must prove the hash absent before the job becomes `detached`. A still-present
hash, query error, or timeout leaves it `detaching` and preserves every source file. `detached` and
later stages again prove the exact hash absent before their next guarded mutation, commit, or cleanup.
A re-added hash—or a qB query error that cannot prove absence—stops progress and preserves the
current job-owned payload/evidence at its durable phase. A blocked `cleaning` job returns to
`committed` before retry. Resolve qB availability or ownership of the live task first; never bypass
this gate by editing SQLite or deleting markers. A merely `planned` job whose qB entry is missing is
never inferred to have detached.

`archive.enabled: false` stops new jobs and normal `planned` scanning, not recovery after the target
route has been claimed. In active safety mode, `detaching` through `cleaning` continue automatically
with their frozen snapshot; changing a library's `archive_enabled` has the same new-job/pre-detach
boundary. Stop the service when an in-flight transaction must not advance.

With the service still stopped, record all three paths, `layout_version`, and the immutable target
snapshot from `qb jobs list --json`:

- `source`: original managed download path;
- `staging`: in layout v2, `<workspace_root>/<job-id>/payload` outside every media/download root;
- `destination`: final immutable choice for this transaction.

For a layout-v2 local job, the job directory is `<workspace_root>/<job-id>`, the payload is its
`payload` child, and the sibling claim is `.qb-manager-claim.json`. The payload/final directory
contains `.qb-manager-archive.json`. Claim and marker bind the job ID, torrent hash,
library/revision, relative destination, exact path/length/directory layout, and captured cleanup
identity. They are ownership/layout evidence, not media-content checksums. Local publish is an
atomic no-replace rename, so a workspace payload and final destination existing together is
ambiguous and stops recovery. Layout-v1 media-root staging is supported only for pre-migration jobs.

The persisted phase is authoritative; a path layout alone never authorizes skipping a phase. Apply
these local-library rules in order:

- Layout-v2 `detached` must still have the frozen source. Restart may discard only an incomplete,
  provably job-owned workspace payload, then recopies and verifies the unchanged source and runs
  cleanup/Faststart in that copy. A destination cannot replace a missing source at this phase.
- Layout-v2 `optimized` requires a complete matching workspace payload or an already verified final
  destination. It publishes with atomic no-replace rename and never rebuilds from or mutates the
  original source in this phase.
- `committed` and `cleaning` require a verified final destination. Source-only and staging-only
  layouts cannot resume these phases. If source remains, its persisted identity and layout gates
  controlled cleanup; a missing source is accepted only after the final destination proves the
  completed archive.
- `completed` revalidates the final marker/layout and refuses a leftover job workspace.
- At every phase, workspace and destination existing together, a missing/different claim or marker,
  incomplete workspace without the frozen source, or all required evidence missing preserves the
  database and every path for manual investigation.

The immutable local snapshot includes canonical identities for both library and workspace roots.
qb-manager does not recreate a missing root and refuses recovery if either mount/root changed; a
local workspace must remain on the library filesystem. On Unix the frozen source/root entries bind
device, inode, nanosecond mtime/ctime, mode, path, and length. Copy completion rechecks those values,
and published modes have special bits removed. During `cleaning`, only entries whose full identity
still matches are eligible for deletion; a replaced, new, or changed entry stops recovery.

For a layout-v2 rclone job, SQLite `staging` is the external local workspace payload and
`destination` is a bookkeeping path in the mount namespace. The JSON target snapshot freezes
`remote_root` and the non-overlapping `remote_workspace_root`; the backend derives a remote job path
below the latter. A matching
`.qb-manager-complete.json` binds that staging tree to the job and the planner-recorded digest,
count, and byte total; it does not contain the original path list. The final path first receives
`.qb-manager-claim.json`; payload is copied only under that exact claim, and the final
`.qb-manager-complete.json` is written last as the commit mutation. Unlike a local transaction,
remote staging and final payloads normally coexist during this copy.

Do not delete a local workspace, partial remote staging tree, claim marker, or completion marker
while the service is running. After mount/remote recovery, restart normally: the job repairs and
rechecks its staging tree, then resumes a partial final only when the hidden claim belongs to that
exact job. A final path without a matching claim is deliberately ambiguous and requires operator
review; qb-manager never adopts or purges it.

Verification degrades with the available evidence:

- while the optimized local workspace exists, rclone compares its relative paths/sizes with remote
  staging and final, then qb-manager checks count/total bytes independently;
- if the local workspace is missing but remote staging remains, markers and aggregate values bind
  the job, and staging can be compared path-for-path with final, but neither tree can be compared
  back to the original manifest path list;
- if local and remote workspaces are both missing, only matching final claim/completion markers and
  final count/total bytes remain.

Original-source cleanup requires matching final markers, a successful local-workspace-to-final
path/size check, matching aggregates, and the separately frozen original-source identity. The
recorded payload SHA-256 is the planner's canonical path/length digest; it is not recomputed from
remote contents. A separate cleanup SHA-256 binds captured source identities, and neither digest
hashes media bytes. The low-I/O default does not detect same-length content corruption. Empty
directories and filesystem metadata are outside the cloud payload manifest. If the remote is
delayed, offline, or differs from the available proof, preserving current payload/evidence is the
expected safe result. After logical commit, a failed best-effort staging purge leaves a hidden
duplicate and logs its deterministic path. Stop the service and verify the final markers before
removing that staging path manually; the valid final archive does not depend on this cleanup.

To end automatic recovery and take permanent manual ownership without changing qB or any path:

```bash
qb jobs cancel <full-torrent-hash>
```

Cancellation is deliberately limited to `planned`, `detached`, and `optimized`. It is an atomic
state change, so it loses safely if a worker has already crossed into `detaching`, `committed`, or
`cleaning`. A `detaching` outcome must first be reconciled against qB; `committed` and `cleaning`
have crossed the destination commit boundary and must retain their verification/cleanup duties.
Other terminal or compatibility states are also not cancellable. The command prints every
recorded path and changes no qB or filesystem data. After cancelling `detached` or `optimized`, the
operator owns any partially cleaned/remuxed source and any staging path; qb-manager will not
reconcile them automatically. `cancelled` is a terminal state, not a pause: there is currently no
archive-job resume/retry CLI, and normal scans do not restart that archive record, including a
cancelled `planned` job for the same hash.

## Library catalog failure

The catalog defaults to `/var/lib/qb-manager/libraries.yaml`; its lock file is adjacent. Keep both
the catalog and SQLite state on persistent local storage and include `libraries.yaml` in backups.
An invalid manual edit is rejected rather than partially loaded. Stop the daemon before restoring a
catalog backup, run `qb lib check`, then compare unfinished jobs against their recorded library
snapshots. Deleting or disabling a referenced library is intentionally refused and never deletes
media.

## Telegram jobs

Polling and webhook updates first enter the bounded SQLite `telegram_updates` queue. Duplicate
`update_id` values are ignored. Polling stores its batch and new offset atomically; webhook returns
HTTP 200 only after insertion and 503 when durability is unavailable. Interrupted read-only
commands are replayed after restart, while interrupted mutations become `needs_review`. Completed
receipts are retained seven days and failed/review receipts 30 days. Queue and transport health
appear in `qb status`.

When downgrading from webhook to polling, first call Telegram `deleteWebhook` with
`drop_pending_updates=false` while the webhook service is healthy and confirm that
`getWebhookInfo.url` is empty. Only then change the configuration and restart qb-manager. Starting
polling before that explicit handoff risks ambiguous update ownership.

The atomic helper protects an offline cross-major migration with two persistent, root-owned gates:
the systemd `99-qb-manager-deployment-inhibit.conf` condition blocks every activation while its
allow file is absent, and the ingress marker latches a running candidate into read-only gated mode.
After a power loss, do not delete either file or try to start the service. First inspect the exact
inhibitor and allow contents, current link, ingress marker, catalog version, SQLite schema/integrity,
and latest backup. Continue only one reviewed sequence: complete the candidate, or close the allow
condition and keep the service stopped, restore data first and old links second, then remove the
reviewed ingress marker/inhibitor and start the old observe-mode service. A mismatched or unknown
gate file is evidence to preserve, not permission to bypass it.

Notification delivery retries up to 12 attempts before `dead_letter`. Group proposals expire after
one hour and a data-deletion final confirmation after 60 seconds; each group and requester may have
at most ten pending proposals. Approval executes only after the `approved -> executing` SQLite CAS
returns true. A proposal found `executing` during startup becomes `stale`, while the older deletion
action becomes `interrupted`; neither is replayed automatically. Terminal proposal/action history is
pruned after 30 days. Re-open live qB state and request a new review if needed.

## Database failure

Do not delete a damaged database while archive paths are in flight. Stop the service, copy the
database plus `-wal` and `-shm`, and use SQLite recovery tooling on the copy. A fresh database loses
the fixed transaction paths, library assignments, remote staging keys, and verification records;
it therefore cannot safely infer old archive intent.
