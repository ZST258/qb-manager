# Architecture

[简体中文](architecture.zh-CN.md) · English

`qb-manager` is a single-process Rust service built around a durable SQLite journal. The diagrams
below describe the implementation boundaries and the failure semantics of the current v2 format;
the Rust library crate is an internal boundary, not a promised stable API.

![qb-manager four-layer system architecture](diagrams/system-architecture.en.svg)

[Editable Draw.io source](diagrams/system-architecture.drawio)

Draw.io can open that source directly; both pages remain editable mxGraph XML using built-in
shapes and Helvetica. Suggested figure title/citation: “qb-manager 1.0 four-layer system
architecture,” source: this repository's `docs/diagrams/system-architecture.drawio`.

## Runtime model

The four layers are interaction, adapters, business workers, and persistence/external systems.
qBittorrent state enters through Web API incremental sync or the
optional Docker finished-hook inbox. Library definitions come from `libraries.yaml`; jobs, retries,
actions, observations, and the notification outbox live in SQLite WAL. Local archives use filesystem
operations, while cloud archives write directly through the rclone CLI rather than through the FUSE
mount.

The qB snapshot normally refreshes every 15 seconds and full maintenance normally runs every five
minutes. A finished hook wakes a light pass, but it is an analysis hint rather than archive
authorization. The main loop validates candidates and durably enqueues them; a single archive
worker owns detach through cleanup under the shared disk permit. Telegram `getUpdates`, its
64-entry callback executor, and outbox delivery are separate tasks. A callback is acknowledged
within one second of enqueue and never waits behind archive I/O.

## Module boundaries

| Module | Responsibility |
| --- | --- |
| `config` | Strict versioned schema, credential files, Docker path mapping, and safety gates |
| `library` | Validated catalog, locked atomic updates, and local/rclone backend definitions |
| `qb` | qBittorrent Web API v2 plus qB 4.x/5.x compatibility |
| `snapshot` | All-or-nothing application of qB incremental sync deltas |
| `automation` | Fail-closed new-torrent tagging and exact-hash Force Start normalization |
| `runtime_settings` | Typed hot-setting allow-list, locked atomic overrides, and redacted inspection |
| `hooks` | Atomic inbox watcher, validation, SQLite import, retry, and quarantine |
| `state` | SQLite migrations, instance lock, retries, outbox, observations, actions, assignments, and archive jobs |
| `archive` | Eligibility, route claim, immutable job state, detach, optimization, backend commit, and cleanup |
| `archive_backend` | rclone staging, claim/completion markers, verification, and bounded subprocess execution |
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

The v2 main configuration points to an independently maintained `libraries.yaml`. CLI writers take
an exclusive catalog lock, validate the complete replacement, and publish it with
`write + fsync + rename`; runtime reload retains the last valid snapshot after an invalid manual
replacement. Each entry has a stable ID and either a `local` or `rclone_mount` backend.

Routing uses a current-epoch per-torrent assignment first, otherwise `active_library`:

- `qb lib use <id>` changes the global default and preserves current per-torrent assignments.
- `qb lib use <id> --all` changes the default, advances `assignment_epoch`, and invalidates older
  assignments.
- `qb lib assign <id> <torrent...>` writes an override in the current epoch.

These commands do not move live qB data or already archived media. A persisted `planned` job remains
route-routable, but is not rebuilt wholesale: a changed assignment, active library, route source, or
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
   policy may fail or choose a suffix; it never merges trees. A canonical regular file directly
   below the download root gets an exact media-code/source-stem wrapper directory while preserving
   the media basename; nested files and directory tasks retain normal organizer naming.
2. Validate the live hash, managed tags, stopped-seeding state, and source path before preflight,
   perform backend-specific preflight, then repeat the live GET at the last safe point. Atomically
   claim `planned → detaching`, call qB with `deleteFiles=false`, and record `detached` only after
   an exact follow-up query proves the hash absent.
3. Delete manifest files below `rules.min_file_size_mb` only after path, type, size, and identity
   checks; remove empty directories; then run conditional Faststart and record `optimized`.
4. Capture the optimized layout and cleanup identities durably, require the exact hash to be absent
   from qB before commit, and execute the fixed local or rclone backend.
5. After the destination is durably proven, record `committed`, verify it again, repeat the exact
   qB absence check, claim `cleaning`, remove only authorized source entries, and record `completed`.

Archive-time small-file deletion is independent of `skip_small_files.enabled`. That switch controls
only download-time qB priority-zero filtering. Before detach, a manifest with no file both at or
above `rules.min_file_size_mb` and non-priority-`0` is rejected with the torrent still in qB; set the
threshold to `0` if archive cleanup must retain every file. Faststart runs only when `enabled`,
`on_archive`, and the persisted
`codec_ok` gate are true and a configured extension needs moov placement, stream mapping, or
timestamp work (or `only_if_needed: false` forces processing). When codec checking is enabled, only
an `ok` result sets that job gate; disabling codec checking makes it true. Faststart uses stream
copy, not transcoding. With the default
`map_primary_av_only: true`, any remux maps only the first video and optional first audio stream, so
subtitles, additional audio/video tracks, covers, and attachments can be dropped. A failed file
keeps its original; the job continues unless `fail_archive_on_error` is true.

### Live-qB checks and recovery

The normal first pass performs its final live GET immediately before the detach claim. A 2xx delete
response is not absence proof: an immediate exact GET must return no matching hash before the job
becomes `detached` or any archive filesystem mutation begins. A present hash, lookup error, or
timeout leaves the job `detaching` and preserves the source. Recovery follows the same fail-closed
rule:

- An interrupted `detaching` job queries qB. Hash present returns it to `planned`; hash absent moves
  it to `detached`. A merely `planned` job with a missing qB entry is never assumed detached.
- A durable `detached` job selected by reconciliation must prove the exact hash absent before
  recovered optimization. `optimized`, `committed`, and `cleaning` boundaries also require a
  successful absence GET before commit or source cleanup; a present hash or query error blocks the
  next stage.
- If the same hash is re-added, the current job-owned payload and evidence are preserved. A
  recovered `cleaning` job is parked back at `committed` before retry when absence cannot be proven.

Post-detach failures retain the exact phase and become eligible for retry indefinitely after an
exponential delay capped at 30 minutes. The one-at-a-time background worker attempts them after
their retry deadline. They do not retarget the job. Operator
cancellation is limited to `planned`, `detached`, and `optimized`, the phases that can be stopped
without pretending a partially committed transaction completed.

### Local backend

The job binds the canonical library root, optimized path/length layout, and Unix device/inode
identities where available. Job-owned claim and internal/final markers prevent an unrelated staging
or destination tree from being adopted.

On the same filesystem, the source is renamed into job staging and staging is renamed to the final
destination. The original source path therefore normally disappears during commit; later source
cleanup is usually a verified no-op, not a second deletion of a complete source tree. Across
filesystems, qb-manager checks free space, copies into destination-side staging, syncs and validates
the tree, then renames staging to the final destination; only after the committed/live-qB gates does
it remove the still-present manifest-owned source.

Local markers include the complete relative path/length and directory layout and bind it to the
captured cleanup identities. They do not hash media bytes, so same-length corruption is outside the
proof.

### rclone backend

Cloud data is written with rclone CLI directly to the captured remote. The configured mount is used
only for mount health and media access; search and duplicate indexing also use rclone CLI against
the library's current configured `remote_root`. The backend uploads to job-unique staging, compares
source and staging with `rclone check --size-only`, verifies aggregate file count/bytes, creates an
immutable final claim, copies staging to the final remote path, verifies staging/final (and the
source again when available), then writes the completion marker last. Staging cleanup after commit
is best effort.

The verification strength changes when recovery evidence has disappeared:

- While the local source exists, source-to-staging and source-to-final size-only checks compare the
  original relative paths and lengths, plus an independent aggregate file-count/byte check.
- Once the local source is missing, proof against the original manifest is limited to matching
  job-bound markers and aggregate remote count/bytes, even if staging remains. A surviving staging
  tree can still be compared path-for-path with final during remote copy, but the compact marker
  carries only the planner's manifest digest—not the original path list—so that is not
  original-manifest per-path verification.

No cloud proof hashes media contents. A same-length content change can pass size-only checks, empty
directories and filesystem metadata are not preserved, and a single rclone command timeout is not
an end-to-end transaction deadline.

## Low-IO serialization

![Low-I/O serialization boundaries](diagrams/low-io-serialization.en.svg)

[Editable Draw.io source](diagrams/low-io-serialization.drawio)

The main maintenance loop refreshes the authoritative snapshot, validates a candidate, captures its
manifest, and commits a planned SQLite job. One background archive worker processes ready jobs in
durable order; there is deliberately no pool of torrent archive workers. `LIMIT 1` selection and
`disk_io_concurrency=1` ensure only one archive owns the HDD-heavy lane at a time.

Inside one torrent, `remux_concurrency` controls Faststart file workers; the HDD default is one.
Within one rclone transaction, the library's `transfers`, `checkers`, and `multi_thread_streams`
control rclone, with defaults `1`, `2`, and `1`. Thus the default favors predictable rotational-disk
load over throughput.

A long rclone or cross-filesystem transaction delays later archives and other work requiring the
shared disk permit, but qB snapshot refreshes, filtered hook import, dead checks, Telegram polling,
callback execution, and durable outbox delivery continue. Shutdown stops accepting callbacks and
lets workers exit at a durable phase boundary.

Additional low-IO bounds include incremental qB sync with full-refresh fallback, targeted library
code lookup in SQLite batches of 128, one state-file save per pass, background codec probes that
retain only 64 diagnostics, disk/probe semaphores, ffprobe/remux deadlines,
bounded rclone stdout/stderr capture, and destination-side staged cross-filesystem copy with 1 MiB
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
  concurrent changes are rejected using type, length, path, and device/inode checks where
  available, but the final metadata-check-to-unlink window is not a security boundary against a
  hostile rename.
