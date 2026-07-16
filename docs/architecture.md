# Architecture

[简体中文](architecture.zh-CN.md) · English

## Runtime model

`qb-manager` uses one process and one durable SQLite database. Network polling and Telegram
callbacks are asynchronous; blocking filesystem and media work is bounded and moved off the async
executor where appropriate.

```mermaid
flowchart LR
    QB[qBittorrent Web API] --> SNAP[snapshot]
    HOOK[qB Docker download-complete hook] --> INBOX[atomic inbox]
    INBOX --> HOOKS[hooks]
    HOOKS --> DB[(SQLite WAL)]
    SNAP --> CORE[maintenance pipeline]
    DB --> CORE
    CAT[libraries.yaml] --> ROUTE[library registry / router]
    ROUTE --> CORE
    CORE --> ARCH[archive transaction]
    ARCH --> LOCAL[local filesystem]
    ARCH --> RCLONE[rclone CLI / remote]
    CORE --> MEDIA[codec / duplicate / small-file checks]
    CORE --> OUTBOX[notification outbox]
    OUTBOX --> TG[Telegram HTML]
    TG --> ACTIONS[telegram_actions]
    ACTIONS --> DB
    ACTIONS --> QB
```

The qB snapshot refreshes every 15 seconds by default. Full maintenance runs every five minutes.
A download-complete hook can wake the light path immediately. Telegram long polling has its own
task and channel, so a slow disk operation cannot prevent callback acknowledgement.

## Module boundaries

| Module | Responsibility |
| --- | --- |
| `config` | Strict versioned schema, credentials, path mapping, safety gates |
| `library` | Strict catalog, atomic/locked updates, local and rclone backend definitions |
| `qb` | qBittorrent Web API v2 and qB 4.x/5.x compatibility |
| `snapshot` | Atomic application of qB incremental sync deltas |
| `hooks` | Atomic inbox watcher, validation, import, quarantine |
| `state` | SQLite migrations, lock, retries, outbox, observations, actions, archive jobs |
| `archive` | Route snapshot, manifest capture, detach, backend transfer, commit, reconciliation |
| `notify` | Localized escaped HTML cards and Telegram transport |
| `telegram_actions` | Authorization, two-step state machine, live destructive revalidation |
| `codec` / `faststart` | Bounded media probes and optional copy-remux |
| `dup` / `search` / `code` | Per-library cached indexes, code normalization, duplicate and CLI search |
| `dead` | Continuous unhealthy-signal classification and audit records |
| `skip_small` | qB file-priority filtering for managed torrents |

The binary crate currently orchestrates the maintenance pipeline and CLI; reusable behavior lives
in the library modules. The Rust library is an implementation boundary, not a promised stable API.

## Library routing

The v2 main configuration points to an independently maintained `libraries.yaml`. CLI writers take
an exclusive lock and replace a validated catalog with `write + fsync + rename`; readers never see
a partial update. Runtime reload keeps the last validated snapshot if a manual replacement is
invalid. Every catalog entry has a stable ID and a `local` or `rclone_mount` backend.

The router first checks a current per-torrent assignment and otherwise uses `active_library`.
`qb lib use` changes the global route for all downloading/seeding torrents without an override; it
does not move their live qB data. A normal switch preserves overrides, while `use --all` advances
an assignment epoch so all old overrides become inactive atomically. Once detach begins, the job
keeps a snapshot of the library ID, catalog revision/digest, backend, route source, and destination;
later catalog changes cannot redirect an in-flight transaction.

Health is fail-closed. If the selected library is offline, read-only, disabled, or no longer an
actual rclone mount, the torrent remains in qB and the archive waits. There is no automatic fallback
to another library.

## Archive transaction

An archive is eligible only after the download is complete and qB is in a stopped-seeding state.
Download-complete does not imply `archive_ready`: a torrent that is still uploading remains
`seeding`. The live torrent must have every required tag and its canonical content path must be a
strict descendant of `download_dir`.

1. Resolve and health-check the library, then fetch the exact qB file manifest.
2. Choose a new destination; fail or choose a suffix on conflict. Never merge.
3. Persist the fixed route/backend snapshot, source, destination, staging, manifest, and `planned`.
4. Re-fetch and validate the exact live hash, tags, archive-ready state, and source path before
   preflight, then repeat that live validation immediately before detach. CAS `planned` to
   `detaching`, detach from qB with `deleteFiles=false`, then persist `detached`.
5. Remove configured small files only when the current length still matches qB's manifest;
   optionally faststart; persist `optimized`. Before transfer, durably capture the optimized
   source kind, canonical root, path/length layout, and (on Unix) root/file/directory device+inode.
6. For a local backend, first prove that the existing canonical library root still has the
   device/inode captured by the immutable snapshot. A job-bound hidden claim records the complete
   relative-path/length layout (including directories). Rename on the same filesystem or verify
   space, copy, validate, and sync into destination-side staging across filesystems.
7. For an rclone backend, upload into job-unique remote staging with conservative concurrency and
   verify its tree/lengths. Claim the final directory with a job-bound hidden marker, copy the
   payload remote-to-remote without copying either marker, verify the claimed final payload, and
   write the final completion marker last. An interrupted copy resumes only when the final claim
   belongs to the same immutable job; an unclaimed or differently claimed partial final fails
   closed.
8. After the selected backend proves its final marker/layout, CAS `optimized` to `committed`.
   Re-verify the complete source, CAS to `cleaning`, remove only manifest-owned entries, then CAS
   to `completed`.

Startup reconciliation examines the persisted local/remote snapshot and refuses ambiguous states.
For local jobs, staging can be rebuilt only when its random claim belongs to the same job; a missing
source never authorizes an incomplete staging commit. A `cleaning` retry deletes only remaining
paths whose lengths and captured identities still match the persisted manifest, so replacement or
new files/directories stop cleanup. Interrupted rclone uploads reuse their durable staging key. If
backend completion cannot be proven, the source is retained; recovery never guesses a merge.

After detach, every v2 optimization, commit, and cleanup boundary also requires the exact hash to
remain absent from qB. If the hash is re-added for seeding, recovery preserves the source and
waits; a job already in `cleaning` is returned to `committed` before retry. This prevents a stale
archive journal from mutating data now owned by a new qB session.

The low-I/O cloud proof compares relative paths and lengths (`rclone check --size-only`) plus an
independent file-count/total-byte summary. The marker's payload-manifest SHA-256 hashes that
canonical layout; a separate cleanup SHA-256 binds the captured source identities. Neither hashes
media contents, and size-only verification cannot detect same-length content corruption. Empty
directories and filesystem metadata are not represented by the cloud payload manifest and are not
preserved by the cloud archive backend.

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

## Low-IO performance policy

- Default HDD-heavy concurrency is one.
- qB incremental sync avoids fetching the full list on every tick; a failed delta falls back to a
  full refresh.
- Full maintenance and library reconciliation are separate from the 15-second light sync.
- Each library has an independent cached index and refresh interval (local 30 minutes, rclone 60
  minutes by default). An offline library keeps its last complete snapshot marked `stale`.
- Codec candidates are managed-tag-only, skip cached results before the 32-item batch limit, and
  obey both disk and probe semaphores.
- `ffprobe` has a 120-second default deadline; a copy-remux has a six-hour HDD-oriented deadline.
- Same-filesystem archive uses rename rather than copy. Cross-filesystem copy uses 1 MiB buffers,
  destination-side staging, file-length checks, and `fsync`.

The current daemon has one archive worker and awaits it in the main polling loop. A long rclone or
cross-filesystem transaction therefore delays later qB snapshot refreshes, hook processing, and
maintenance in that daemon. Telegram polling and outbox delivery remain independent. Each rclone
subprocess has a 24-hour timeout, but one transaction can span several commands and retries, so
24 hours is not an end-to-end job limit. Archive phases are durable and resume after a crash; this
is a known availability limitation, not a loss of transaction state.

For a 2-vCPU/6-GiB rotational-disk server, keep `disk_io_concurrency`, `probe_concurrency`, and
`remux_concurrency` at `1` until measurements show otherwise.

## Reliability invariants

- Observe mode is authoritative even if individual features are enabled.
- Active mode cannot load with an empty required-tag list.
- Unknown config fields are errors.
- One instance lock protects a state database.
- Hook files are deleted only after SQLite import.
- Notification delivery is marked only after Telegram success.
- A dead signal must remain continuous for the entire threshold; progress, amount-left, or state
  recovery starts a new episode.
- A Telegram dynamic value is escaped before inclusion in HTML.
- Telegram transport explicitly selects HTML parse mode for localized library and archive cards.
- Media-library deletion removes catalog/cache metadata only, never media paths or remote objects.
- A selected unavailable library never causes implicit fallback or source deletion.
- No destructive callback directly calls `remove_dir_all`.
- Archive cleanup assumes no adversarial process is racing source paths after qB detach. Normal
  concurrent changes are checked by type, length, and device/inode, but this is not a security
  boundary against a hostile rename in the final metadata-check-to-unlink syscall window.
