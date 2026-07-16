# Architecture

[简体中文](architecture.zh-CN.md) · English

## Runtime model

`qb-manager` uses one process and one durable SQLite database. Network polling and Telegram
callbacks are asynchronous; blocking filesystem and media work is bounded and moved off the async
executor where appropriate.

```mermaid
flowchart LR
    QB[qBittorrent Web API] --> SNAP[snapshot]
    HOOK[qB Docker finish hook] --> INBOX[atomic inbox]
    INBOX --> HOOKS[hooks]
    HOOKS --> DB[(SQLite WAL)]
    SNAP --> CORE[maintenance pipeline]
    DB --> CORE
    CORE --> ARCH[archive transaction]
    CORE --> MEDIA[codec / duplicate / small-file checks]
    CORE --> OUTBOX[notification outbox]
    OUTBOX --> TG[Telegram HTML]
    TG --> ACTIONS[telegram_actions]
    ACTIONS --> DB
    ACTIONS --> QB
```

The qB snapshot refreshes every 15 seconds by default. Full maintenance runs every five minutes.
A hook can wake the light path immediately. Telegram long polling has its own task and channel, so
a slow disk operation cannot prevent callback acknowledgement.

## Module boundaries

| Module | Responsibility |
| --- | --- |
| `config` | Strict versioned schema, credentials, path mapping, safety gates |
| `qb` | qBittorrent Web API v2 and qB 4.x/5.x compatibility |
| `snapshot` | Atomic application of qB incremental sync deltas |
| `hooks` | Atomic inbox watcher, validation, import, quarantine |
| `state` | SQLite migrations, lock, retries, outbox, observations, actions, archive jobs |
| `archive` | Manifest capture, detach, cleanup, transfer, commit, reconciliation |
| `notify` | Localized escaped HTML cards and Telegram transport |
| `telegram_actions` | Authorization, two-step state machine, live destructive revalidation |
| `codec` / `faststart` | Bounded media probes and optional copy-remux |
| `dup` / `search` / `code` | Cached indexes, code normalization, duplicate and CLI search |
| `dead` | Continuous unhealthy-signal classification and audit records |
| `skip_small` | qB file-priority filtering for managed torrents |

The binary crate currently orchestrates the maintenance pipeline and CLI; reusable behavior lives
in the library modules. The Rust library is an implementation boundary, not a promised stable API.

## Archive transaction

An archive is eligible only after download completion and qB's stopped-seeding state. The live
torrent must have every required tag and its canonical content path must be a strict descendant of
`download_dir`.

1. Fetch the exact qB file manifest.
2. Choose a new destination; fail or choose a suffix on conflict. Never merge.
3. Persist source, destination, staging path, manifest, and state as `planned`.
4. Detach from qB with `deleteFiles=false`; persist `detached`.
5. Remove configured small files using only manifest paths; optionally faststart; persist
   `optimized`.
6. On the same filesystem, rename source to staging. Across filesystems, verify free space, copy
   and sync every file to destination-side staging.
7. Rename staging to destination, sync the parent, remove any remaining source only after commit,
   then persist `completed`.

Startup reconciliation examines the persisted paths and refuses ambiguous states such as source
and destination with different sizes. It never guesses a merge.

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
which side effects completed before a crash, so an operator must review the live state.

## Low-IO performance policy

- Default HDD-heavy concurrency is one.
- qB incremental sync avoids fetching the full list on every tick; a failed delta falls back to a
  full refresh.
- Full maintenance and library reconciliation are separate from the 15-second light sync.
- Library top-level indexing is cached for 30 minutes and invalidated after archive completion.
- Codec candidates are managed-tag-only, skip cached results before the 32-item batch limit, and
  obey both disk and probe semaphores.
- `ffprobe` has a 120-second default deadline; a copy-remux has a six-hour HDD-oriented deadline.
- Same-filesystem archive uses rename rather than copy. Cross-filesystem copy uses 1 MiB buffers,
  destination-side staging, file-length checks, and `fsync`.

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
- No destructive callback directly calls `remove_dir_all`.
