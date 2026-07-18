# Architecture

[简体中文](architecture.zh-CN.md) · English

`qb-manager` is a single-process Rust service built around a durable SQLite journal. The diagrams
below describe the implementation boundaries and the failure semantics of the current v2 format;
the Rust library crate is an internal boundary, not a promised stable API.

![qb-manager four-layer system architecture](diagrams/system-architecture.en.svg)

[Editable Draw.io source](diagrams/system-architecture.drawio)

Draw.io can open that source directly; both pages remain editable mxGraph XML using built-in
shapes and Helvetica. Suggested figure title/citation: “qb-manager 2.0 four-layer system
architecture,” source: this repository's `docs/diagrams/system-architecture.drawio`.

## Runtime model

The four layers are interaction, adapters, business workers, and persistence/external systems.
qBittorrent state enters through Web API incremental sync or the
optional Docker finished-hook inbox. Library definitions come from `libraries.yaml`; jobs, retries,
actions, observations, archive activity/events, normalized Telegram updates, and the notification
outbox live in SQLite WAL. Every archive transforms an external local workspace. Local libraries
receive one final filesystem publish; cloud libraries publish through rclone CLI rather than FUSE.

One daemon-owned broker initializes qB state only with `sync/maindata?rid=0`, applies incremental
diffs on one fixed one-second stream, and publishes an immutable shared snapshot. CLI, Telegram,
archive, and automation reads consume that snapshot; they cannot wake the broker or open their own
live-list request. qB data absent from `maindata`, authentication, and mutations pass through the
same broker's bounded, rate-limited serial output queue. Safe read failures enter a cooldown lane
and return ahead of ordinary waiting work; an ambiguously completed mutation is never replayed.
Full maintenance normally runs every five minutes. A finished hook wakes a light pass, but it is an analysis hint rather than archive
authorization. The main loop validates candidates and durably enqueues them; a single archive
worker owns detach through cleanup under the shared disk permit. Telegram polling or the private
webhook receiver only normalizes and durably inserts updates; one executor consumes that queue,
while outbox delivery is a separate task. Archive I/O therefore does not block update reception.

Media-library tag routing follows the same ownership rule: the maintenance decision reads `tags`
from the daemon snapshot, and the pre-detach safety check reads the current/next daemon-published
snapshot through `control`. The archive and library modules only interpret those supplied values;
they never start another qB list stream. The direct-client fallback exists only for the explicitly
single-process `run --once` recovery path and isolated tests where the daemon model is absent.

## Module boundaries

| Module | Responsibility |
| --- | --- |
| `config` | Strict versioned schema, credential files, Docker path mapping, and safety gates |
| `library` | Validated catalog, locked atomic updates, and local/rclone backend definitions |
| `qb` | The sole bounded/rate-limited qB request broker plus Web API 4.x/5.x compatibility |
| `snapshot` | All-or-nothing application and immutable publication of qB incremental sync deltas |
| `automation` | Fail-closed new-torrent tagging and exact-hash Force Start normalization |
| `runtime_settings` | Typed hot-setting allow-list, locked atomic overrides, and redacted inspection |
| `hooks` | Atomic inbox watcher, validation, SQLite import, retry, and quarantine |
| `state` | SQLite migrations, instance lock, archive telemetry, Telegram update queue, retries, outbox, actions, assignments, and jobs |
| `archive` | Eligibility, source/workspace identity freeze, detach, workspace transforms, publish, and cleanup |
| `archive_backend` | Local no-replace publish, rclone incomplete-directory publish, claim/completion/native-publish markers, verification, and bounded subprocess execution |
| `notify` / `telegram_actions` | Localized escaped HTML, transport, authorization, confirmation, and live destructive checks |
| `telegram_management` / `torrent_control` | Single-Admin group approval, modern control cards, required-tag task commands, and final live revalidation |
| `codec` / `faststart` | Bounded media probes and optional stream-copy remux |
| `dup` / `search` / `code` | Per-library indexes, code normalization, duplicate detection, and CLI search |
| `dead` / `skip_small` | Continuous dead-signal classification and download-time qB priority filtering |

The binary crate owns CLI and daemon orchestration. The modules keep policy, external adapters, and
durable state separate so each boundary can be documented and tested independently.

## Media-library routing

![Media-library routing and immutable detach boundary](diagrams/library-routing.en.svg)

[Editable Draw.io source](diagrams/library-routing.drawio)

The v2 main configuration points to an independently maintained catalog-v2 `libraries.yaml`. CLI writers take
an exclusive catalog lock, validate the complete replacement, and publish it with
`write + fsync + rename`; runtime reload retains the last valid snapshot after an invalid manual
replacement. Each entry has a stable ID and either a `local` or `rclone_mount` backend.

Before detach, routing uses an exact `qbm-<library-id>` tag first, then a current-epoch
per-torrent assignment, and otherwise `active_library` (the default archive library):

- `qb lib use <id>` changes the default archive library and preserves current per-torrent assignments.
- `qb lib use <id> --all` changes the default, advances `assignment_epoch`, and invalidates older
  assignments.
- `qb lib assign <id> <torrent...>` writes an override in the current epoch.

These commands do not move live qB data or already archived media. A persisted `planned` job remains
route-routable, but is not rebuilt wholesale: a changed tag override, assignment, default library, route source, or
catalog digest updates only its library, route/catalog fields, backend snapshot, staging, and
destination. Its job ID, source, original qB file manifest, and captured `codec_ok` never refresh; a
changed live content path blocks detach. The atomic `planned → detaching` claim is therefore the
**target-route** freeze point. Under the catalog lock, an immediate SQLite transaction confirms that
the route and job still match, then records `detaching`; from that CAS onward all captured target
fields are immutable, while the other job fields were already fixed at creation.

Availability behavior depends on that boundary:

- Before detach, disabled, read-only, unhealthy, unwritable, or invalid rclone targets fail closed.
  The torrent stays attached to qB and no other library is selected automatically.
- From `detaching` onward, the job never follows later routing changes and never falls back. It
  retries the captured backend and preserves any source, staging, destination, and marker evidence
  that can still be proven to belong to the job.

## Durable archive transaction

![Durable archive transaction and safety gates](diagrams/archive-transaction.en.svg)

[Editable Draw.io source](diagrams/archive-transaction.drawio)

A torrent is eligible only when the download is complete, every required tag is present, its
canonical mapped content path is a strict descendant of `download_dir`, qB reports `stoppedUP`
(qB 5.x) or `pausedUP` (qB 4.x), and its file manifest contains at least one non-priority-`0` file
at or above the small-file threshold. `uploading`, `stalledUP`, `forcedUP`, `queuedUP`, and
`checkingUP` are seeding states, not archive completion.

The durable state path is:

```text
planned → detaching → detached → optimized → committed → cleaning → completed
```

The transaction executes as follows:

1. Resolve the selected library, check enablement/health and destination conflict, capture the exact
   qB file manifest, require at least one kept non-priority-`0` file, and persist `planned`. Conflict
   policy may fail or choose a suffix; it never merges trees. Bare files, nested files, and
   directory tasks all get the same exact media-code/source-name-fallback wrapper without a hash
   suffix, while preserving media basenames. Existing library contents are not renamed.
2. Validate and freeze the live source identity plus the external workspace/root identities,
   managed tags, stopped-seeding state, and source path before preflight. Preflight may create and
   remove an exact workspace probe, but it creates no job payload and never probes the media root.
   Recheck the current fresh broker snapshot at the last safe point. Atomically
   claim `planned → detaching`, call qB with `deleteFiles=false`, and record `detached` only after
   the next natural incremental generation proves the hash absent.
3. Materialize the unchanged frozen source in `<workspace_root>/<job-id>/payload` with the job's
   persisted `hardlink_cow_v1` or `copy_v1` protocol and verify its complete
   layout. Delete manifest files below `rules.min_file_size_mb` from that copy only; remove empty
   directories; then run conditional Faststart there, verify it, and record `optimized`.
4. Persist the optimized layout, require the exact hash to be absent from qB before publish, and
   execute the fixed local or rclone backend. Until this step the media library has not been written.
5. After the destination is durably proven, record `committed`, verify it again, repeat the exact
   qB absence check, claim `cleaning`, remove only authorized source entries, and record `completed`.

Archive-time small-file deletion is independent of `skip_small_files.enabled`. That switch controls
only download-time qB priority-zero filtering. Before detach, a manifest with no file both at or
above `rules.min_file_size_mb` and non-priority-`0` is rejected with the torrent still in qB; set the
threshold to `0` if archive cleanup must retain every file. The deletion and Faststart transforms
run only in the external workspace, never in the download or media-library tree. Faststart runs
only when `enabled`,
`on_archive`, and the persisted
`codec_ok` gate are true and a configured extension needs moov placement, stream mapping, or
timestamp work (or `only_if_needed: false` forces processing). When codec checking is enabled, only
an `ok` result sets that job gate; disabling codec checking makes it true. Faststart uses stream
copy, not transcoding. With the default
`map_primary_av_only: true`, any remux maps only the first video and optional first audio stream, so
subtitles, additional audio/video tracks, covers, and attachments can be dropped. A failed file
keeps its original; the job continues unless `fail_archive_on_error` is true.

### Broker-snapshot checks and recovery

The normal first pass performs its final fresh-snapshot check immediately before the detach claim.
A 2xx delete response is not absence proof: the next natural broker generation must contain no
matching hash before the job becomes `detached` or its external job workspace is created. A
present hash, stale/error snapshot, or timeout leaves the job `detaching`, preserves the source,
and leaves the media root untouched.
Recovery follows the same fail-closed rule:

- An interrupted `detaching` job reads the fresh snapshot. Hash present returns it to `planned`;
  hash absent moves it to `detached`. A merely `planned` job with a missing qB entry is never
  assumed detached.
- A durable `detached` job selected by reconciliation must prove the exact hash absent before
  recovered optimization. `optimized`, `committed`, and `cleaning` boundaries also require a fresh
  absence snapshot before commit or source cleanup; a present hash or stale/error snapshot blocks
  the next stage.
- If the same hash is re-added, the current job-owned payload and evidence are preserved. A
  recovered `cleaning` job is parked back at `committed` before retry when absence cannot be proven.

Post-detach failures retain the exact phase and become eligible for retry indefinitely after an
exponential delay capped at 30 minutes. The one-at-a-time background worker attempts them after
their retry deadline. They do not retarget the job. Operator
cancellation is limited to `planned`, `detached`, and `optimized`, the phases that can be stopped
without pretending a partially committed transaction completed.

### Local backend

The job binds the canonical library and workspace roots, their mount identities, the frozen source,
and optimized path/length layout. On Unix, source/root identity includes device, inode,
nanosecond mtime/ctime, mode, path, and length. The workspace must
be outside every download/media root and on the same filesystem as the selected local library.

The original source is materialized in a job-owned workspace before transformation. Same-device
new jobs use hardlinks; Faststart writes a temporary file and atomically replaces only the workspace
link when remux is required. After materialization, cleanup, Faststart, and verification finish,
Linux `renameat2(RENAME_NOREPLACE)` moves the
workspace payload directly to the final destination. This is the first and only media-root write;
an existing destination is never overwritten or merged. Only after the committed/live-qB gates does
identity-bound cleanup remove the still-present original source and empty workspace job directory.

Local markers include the complete relative path/length and directory layout and bind it to the
captured cleanup identities. They do not hash media bytes, so same-length corruption is outside the
proof.

### rclone backend

Cloud data is written with rclone CLI directly to the captured remote. The configured mount is used
only for mount health and media access; search and duplicate indexing also use rclone CLI against
the library's current configured `remote_root`. The backend writes `.ignore` and a job-bound claim
inside a sibling `<media-code>.incomplete` directory, uploads the optimized local workspace there,
compares it with `rclone check --size-only`, verifies aggregate file count/bytes, and seals it with
a completion marker. A same-remote directory rename is accepted only when rclone's structured log
explicitly proves native `DirMove` success and contains no file-move fallback. qb-manager then writes
the job-bound `.qb-manager-publish.json` proof inside final. The final payload and all three markers
are rechecked before `.ignore` is removed. No new transaction copies a partial payload into the
final media name; an uncertain outcome is durably parked as `needs_attention`. No new transaction
reads from or writes to a remote workspace; `remote_workspace_root` remains only as compatibility
metadata for legacy catalogs and snapshots.

The verification strength changes when recovery evidence has disappeared:

- While the local source exists, source-to-incomplete and source-to-final size-only checks compare the
  original relative paths and lengths, plus an independent aggregate file-count/byte check.
- Once the local source is missing, proof against the original manifest is limited to matching
  job-bound markers and aggregate remote count/bytes. A surviving incomplete tree can still be
  published after revalidation, but the compact marker carries only the planner's manifest
  digest—not the original path list—so that is not original-manifest per-path verification.

No cloud proof hashes media contents. A same-length content change can pass size-only checks, empty
directories and filesystem metadata are not preserved, and a single rclone command timeout is not
an end-to-end transaction deadline.

## Low-IO serialization

![Low-I/O serialization boundaries](diagrams/low-io-serialization.en.svg)

[Editable Draw.io source](diagrams/low-io-serialization.drawio)

The one-second broker stream refreshes the authoritative snapshot independently. The main maintenance loop validates a candidate, captures its
manifest, and commits a planned SQLite job. One background archive worker processes ready jobs in
durable order; there is deliberately no pool of torrent archive workers. `LIMIT 1` selection and
`disk_io_concurrency=1` ensure only one archive owns the HDD-heavy lane at a time.

Inside one torrent, `remux_concurrency` controls Faststart file workers; the HDD default is one.
Within one rclone transaction, the library's `transfers`, `checkers`, and `multi_thread_streams`
control rclone, with defaults `1`, `2`, and `1`. Thus the default favors predictable rotational-disk
load over throughput.

A long rclone or workspace-copy transaction delays later archives and other work requiring the
shared disk permit, but qB snapshot refreshes, filtered hook import, dead checks, Telegram polling,
Telegram update reception/execution, and durable outbox delivery continue. Shutdown stops the
receivers and lets workers exit at a durable phase boundary.

Additional low-IO bounds include strict incremental qB sync without an online full-list fallback,
targeted library code lookup in SQLite batches of 128, one state-file save per pass, background codec probes that
retain only 64 diagnostics, disk/probe semaphores, ffprobe/remux deadlines,
bounded rclone stdout/stderr capture, and frozen-source-to-workspace copy with 1 MiB
buffers and `fsync`.

For a 2-vCPU/6-GiB rotational-disk server, keep `disk_io_concurrency`, `probe_concurrency`, and
`remux_concurrency` at `1` until measurements justify a change.

## Destructive Telegram state machine

```mermaid
stateDiagram-v2
    [*] --> pending_confirmation: Review deletion
    pending_confirmation --> cancelled: Cancel
    pending_confirmation --> expired: 5 minutes
    pending_confirmation --> executing: Confirm, same allowed user
    executing --> completed: Live checks + qB delete succeed
    executing --> cancelled: Dead torrent recovered
    executing --> failed: Tag, path, audit, or API check fails
    executing --> interrupted: Process restarted
```

`interrupted` is deliberately not replayed. qB delete is idempotent, but the process cannot prove
which side effects took effect before a crash, so an operator must review the live state.

Group proposals use a second durable state machine:
`pending_admin → approved → executing → completed|failed`; denial/expiry/stale are terminal.
Execution starts only when the `approved → executing` CAS returns true. Double-clicks, SQLite
errors, and crash-recovered `stale` proposals therefore make zero duplicate qB writes. Targeted
proposals persist full hash, `added_on`, path, and name, and approval rechecks requester role,
required tags, path identity, and unfinished archive ownership.

## Reliability invariants

- Observe mode remains authoritative even when individual features are enabled; active mode cannot
  load with an empty required-tag list.
- Unknown configuration fields are errors, credential-file/environment resolution is centralized,
  and one instance lock protects each state database.
- Hook files are removed only after SQLite import; notification delivery is marked only after
  Telegram success.
- A dead signal must stay continuous for the full threshold; progress, amount-left, or state
  recovery starts a new episode.
- Dynamic Telegram values are escaped before HTML rendering, and destructive callbacks require the
  configured user plus live qB/tag/path/audit revalidation.
- Deleting a media-library entry removes catalog/cache metadata only, never local media or remote
  objects.
- Before detach, an unavailable selected library cannot cause fallback or source mutation. After
  detach, the immutable selected backend is retried and failure cannot authorize source deletion.
- Local and remote commits require matching job ownership evidence; ambiguous or differently owned
  partial destinations fail closed and are never merged.
- No destructive callback directly calls `remove_dir_all`.
- Source cleanup assumes no adversarial actor races path replacement after the final checks. Normal
  concurrent changes are rejected using type, length, path, device/inode, nanosecond mtime/ctime,
  and mode checks where available. Copied/published modes have special bits removed, but the final
  metadata-check-to-unlink window is not a security boundary against a
  hostile rename.
