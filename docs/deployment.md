# Deployment

[简体中文](deployment.zh-CN.md) · English

Use one of the following layouts:

- host `qb-manager` + Docker qBittorrent: simplest access to existing host/rclone mounts and
  systemd;
- both services in Compose: use identical download binds, host-managed rclone mounts with bind
  propagation, and one Docker network.

In either layout, keep the new installation in observe mode through all preflight checks.
qb-manager invokes the rclone CLI for cloud archive writes but never starts, stops, mounts, or
unmounts a remote. Keep mount lifecycle under systemd, Docker, or your existing rclone supervisor.

[![qb-manager deployment topology](diagrams/deployment-topology.en.svg)](diagrams/deployment-topology.drawio)

The [editable Draw.io source](diagrams/deployment-topology.drawio) includes both English and
Simplified Chinese pages. In this topology, the rclone CLI writes directly to `remote:path`; the
FUSE mount is a separate read-side path used only for health checks and media consumers. Library
indexing also uses the rclone CLI against `remote:path`; qb-manager does not manage the mount's
lifecycle.

## systemd manager with Docker qBittorrent

From a source checkout, build and install with:

```bash
cargo build --release
sudo ./scripts/install.sh ./target/release/qb-manager
```

From an extracted release archive, the binary is already in the archive root:

```bash
sudo ./scripts/install.sh
```

Install rclone separately when using an rclone-mounted archive library:

```bash
sudo apt-get install rclone
```

The installer creates a locked-down service user, installs `qb-manager` plus a root-aware `qb`
wrapper, creates the starter main configuration when absent, creates the starter catalog only with
a newly created state directory, and installs the unit. It deliberately does not start the
service. Root-invoked ordinary `qb` commands automatically run as the service user; only
`qb uninstall` remains root. Non-root calls execute the binary directly. On a same-major upgrade
the installer preserves ownership and modes of an existing state directory/catalog, safely
reinstalls an identical existing wrapper or upgrades its legacy owned symlink, and refuses unknown
command files, symlink targets, and other non-regular installation targets instead of following
them as root. `install.sh` refuses cross-major/state migration; use the atomic helper below for
1.x to 2.x.

### Prepare credentials

The installer has now created the `qb-manager` service account. Create or rotate credentials
before first public deployment. Do not reuse any token that has ever appeared in Git history or
logs.

```bash
sudo install -d -m 0750 -o root -g qb-manager /etc/qb-manager/credentials
sudo install -d -m 0700 -o qb-manager -g qb-manager /etc/qb-manager/rclone
sudo install -m 0640 -o root -g qb-manager /dev/null /etc/qb-manager/credentials/qb-api-key
sudo install -m 0640 -o root -g qb-manager /dev/null /etc/qb-manager/credentials/telegram-token
sudoedit /etc/qb-manager/credentials/qb-api-key
sudoedit /etc/qb-manager/credentials/telegram-token
sudo install -m 0600 -o qb-manager -g qb-manager /path/to/rclone.conf \
  /etc/qb-manager/rclone/rclone.conf
sudo chown root:qb-manager /etc/qb-manager/config.yaml
sudo chmod 0640 /etc/qb-manager/config.yaml
```

Regenerate a Telegram bot token with BotFather; it cannot be rotated through this application.
An OAuth-backed rclone configuration is different from the read-only API and bot credentials:
rclone must be able to atomically persist refreshed access tokens. Keep that file service-owned and
mode `0600` in the dedicated service-owned `0700` directory. The systemd unit exposes only
`/etc/qb-manager/rclone` as writable through `ProtectSystem=full`; `qb lib check` rejects an
archive-enabled cloud library when the file or its parent cannot be replaced safely by the running
service identity.

Create external workspaces before validation. They must not overlap any download or media root.
The local-library workspace must be on the same filesystem as its media root; an rclone local
workspace may use private state storage. Grant the service user access only where needed:

```bash
sudo install -d -m 0700 -o qb-manager -g qb-manager \
  /srv/media/.qb-manager-archive/local-main \
  /var/lib/qb-manager/archive/cloud-main
sudo setfacl -m u:qb-manager:rwx,d:u:qb-manager:rwx /srv/qbittorrent/downloads
sudo setfacl -m u:qb-manager:rwx,d:u:qb-manager:rwx /srv/media/local
```

Apply ACLs only to configured roots and required parents; do not change qB/Jellyfin ownership.
For a read-only source, reduce the access ACL to `r-X` and omit the write default ACL.

Edit `/etc/qb-manager/config.yaml`. For a qB container returning `/downloads/...`:

```yaml
config_version: 2
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key
paths:
  download_dir: /srv/qbittorrent/downloads
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads
libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml
```

Edit the installer-created `/var/lib/qb-manager/libraries.yaml`, which is owned by the service user.
The local library is the initial default archive library; the cloud mount is host-managed and uses rclone CLI
credentials for writes:

```yaml
catalog_version: 2
revision: 1
assignment_epoch: 0
active_library: local-main
libraries:
  - id: local-main
    name: Local library
    kind: local
    root: /srv/media/local
    workspace_root: /srv/media/.qb-manager-archive/local-main
    enabled: true
    archive_enabled: true
    index_interval_secs: 1800
  - id: cloud-main
    name: Cloud library
    kind: rclone_mount
    mount_path: /srv/rclone/cloud
    remote_root: "cloud:Media"
    workspace_root: /var/lib/qb-manager/archive/cloud-main
    rclone_config: /etc/qb-manager/rclone/rclone.conf
    rclone_binary: /usr/bin/rclone
    # Keep a new cloud library out of routing and indexing until all checks below pass.
    enabled: false
    archive_enabled: false
    index_interval_secs: 3600
    transfers: 1
    checkers: 2
    multi_thread_streams: 1
```

Ensure `/srv/rclone/cloud` is a real, healthy rclone FUSE mount before enabling `cloud-main`.
Configure the rclone mount unit independently and order `qb-manager.service` after it in a local
systemd drop-in when cloud availability is required at boot. A vanished mount is treated as
unavailable; qb-manager must not write archive data into the exposed underlying directory.

When rclone and qb-manager use different UIDs, configure the host mount with `--allow-other` and
enable `user_allow_other` in `/etc/fuse.conf`; otherwise the manager/container cannot read the
mount. Keep the mountpoint and remote credentials restricted to the intended media identities.

Verify a new cloud library while it is still disabled. The first check does not write to the
remote, although it records health locally. Then allow archive writes while the library remains
disabled, run an explicit remote create/delete probe, and only then enable it for indexing and
routing:

```bash
findmnt -o TARGET,FSTYPE,PROPAGATION /srv/rclone/cloud
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib check cloud-main
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib edit cloud-main --archive-enabled true
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib check cloud-main --write-test
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib enable cloud-main
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib refresh cloud-main
```

`lib check <id>` checks a selected disabled entry. `--write-test` creates and immediately removes a
hidden probe below `remote_root` only when `archive_enabled` is true; the local processing probe
uses `workspace_root`. Keeping `enabled` false until both probes succeed prevents the daemon from
selecting the library. Enabling it does not make it the default archive library. Use one small canary
assignment before considering `qb lib use cloud-main` or `qb lib use cloud-main --all`.

Telegram defaults to polling and needs no inbound listener. Keep polling when the host has no
public HTTPS name and certificate. Webhook mode must bind privately and sit behind a TLS reverse
proxy; never publish port 8090 directly:

```yaml
notifications:
  enabled: true
  telegram:
    update_mode: webhook
    webhook:
      public_url: https://qb.example.net/telegram/webhook
      listen_addr: 127.0.0.1:8090
      secret_token_file: /etc/qb-manager/credentials/telegram-webhook-secret
```

The secret file must contain 32-256 ASCII letters, digits, `_`, or `-` and follow the same
credential ownership/mode rules as the bot token. A minimal nginx location on the TLS virtual host
is:

```nginx
location = /telegram/webhook {
    proxy_pass http://127.0.0.1:8090/telegram/webhook;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-Proto https;
}
```

Preserve Telegram's `X-Telegram-Bot-Api-Secret-Token` header (nginx does so by default). The
receiver durably inserts a normalized update before HTTP 200 and returns 503 when SQLite/queue
durability is unavailable. Registration, remote pending count, and local queue depth appear in
`qb status`. A webhook-to-polling downgrade must not rely on the next startup to resolve transport
ownership. While the current webhook daemon is still healthy, call Telegram `deleteWebhook` with
`drop_pending_updates=false`, verify `getWebhookInfo.url` is empty, and only then change
`update_mode: polling` and restart **only** qb-manager. Keep the bot token out of shell history and
process arguments; use an authenticated administration client that reads the credential file.

Mount the hook into the qB container, for example:

```yaml
volumes:
  - /path/to/qb-manager/scripts/on-finished.sh:/scripts/on-finished.sh:ro
  - /srv/qbittorrent/downloads:/downloads
```

In qBittorrent, configure:

```text
/scripts/on-finished.sh "%I"
```

For a non-root manager, provision the shared hook once rather than letting either process repair
permissions on every event:

```bash
sudo install -d -m 2770 -o root -g qb-manager \
  /srv/qbittorrent/downloads/.qb-manager/inbox
```

Set `hooks.finished.access: shared_group` in the manager config and
`QB_MANAGER_HOOK_ACCESS=shared_group` in the qB container. The qB identity must be a member of the
same host service group (or use an equivalent exact default ACL); committed jobs are `0660` and
the directory has no other-user permissions. Do not recursively chown the download tree.

## Operational resource bounds

The example configuration is intentionally conservative for a large HDD and a small two-vCPU
host:

- `storage_profile: hdd` with `disk_io_concurrency: 1` admits one high-level disk-heavy operation;
- `probe_concurrency: 1` and `remux_concurrency: 1` run one ffprobe/ffmpeg worker at a time;
- `transfers: 1`, `checkers: 2`, and `multi_thread_streams: 1` upload one rclone file at a time,
  allow two metadata checkers, and avoid multi-streaming a large file.

The main loop refreshes qB, plans candidates, and durably enqueues work. One background archive
worker advances one SQLite phase at a time; codec/index workers use the same disk permit, while the
Telegram executor has its own bounded queue. A long cross-filesystem or rclone phase delays later
disk work but not qB synchronization, hook import, or callback ACK. On shutdown the worker finishes
the current phase and starts no next phase. Increasing a semaphore never creates concurrent
cross-torrent archive workers.

An rclone transaction first copies, filters, Faststart-remuxes when required, and verifies the
source in its external **local** workspace. It then creates a sibling `<media-code>.incomplete`
directory below `remote_root`, writes `.qb-manager-claim.json` and `.ignore` before any media
upload, uploads the complete local payload, verifies paths/sizes plus aggregate file count/bytes,
and writes `.qb-manager-complete.json`. Publication is a same-remote server-side directory rename
to `<media-code>`; there is no remote-to-remote payload copy or remote workspace. The command uses
structured logging, and qb-manager accepts only explicit native-directory-move success with no
file-move fallback. It then persists `.qb-manager-publish.json` in final. The final tree and all
markers are verified again before `.ignore` is removed and source cleanup is authorized. A
final-name conflict, duplicate remote name, missing/mismatched marker or publish proof, unavailable
server-side directory move, fallback, or uncertain command result fails closed and parks the job as
`needs_attention` without merging into the media directory. The remote therefore normally needs one
payload copy rather than the old temporary two-copy peak; provider versioning and trash accounting
remain separate.

`qb status` reports this sequence as `rclone_incomplete_prepare`,
`rclone_incomplete_upload`, `rclone_incomplete_verify`, `rclone_publish_rename`,
`rclone_final_verify`, and `rclone_activate`; failures and retries retain the same operation name in
the archive event/error view.

Each hook import pass examines at most 1,024 directory entries and processes at most 256 `.job`
files; one hook file must be a regular UTF-8 file no larger than 16 KiB. qBittorrent small/error
response bodies are limited to 64 KiB and successful torrent/sync/file-list bodies to 64 MiB.
Telegram ordinary API responses are limited to 256 KiB and `getUpdates` to 4 MiB. An over-limit
input fails that operation; valid hook backlog beyond one pass remains for later passes. These are
specific input/work bounds, not a guarantee that every daemon data structure has a fixed hard
maximum.

Monitor the inbox `quarantine` directory and the job counters from online `qb status`. For detailed
`qb jobs list`/`dead_letter` inspection or retry, first stop the service because every `qb jobs`
subcommand requires the daemon's exclusive instance lock; restart it afterward. Remove quarantined
files only after inspection, and retry a dead-letter item only after fixing its cause.

A single rclone command times out after 24 hours; the durable transaction can span multiple
commands and retries, so there is no 24-hour end-to-end job cap. A crash preserves the recorded
phase for recovery.

## Dead-torrent audit retention

`dead_torrent.audit_log` contains torrent names and paths plus magnet and tracker URLs, which may
embed a private tracker passkey. Treat it as secret-bearing even though a newly created file is
mode `0600` on Unix. Restrict backups and configure rotation, for example
`/etc/logrotate.d/qb-manager`:

```text
/var/log/qb-manager/dead-torrents.jsonl {
    weekly
    rotate 12
    compress
    delaycompress
    missingok
    notifempty
    create 0600 qb-manager qb-manager
}
```

The application opens the audit file for each append, so this rotation does not need
`copytruncate` or a service restart.

## Compose manager

Copy [deploy/compose.yaml](../deploy/compose.yaml), create its directories, and edit volume paths:

```bash
mkdir -p deploy/state deploy/credentials
chmod 700 deploy/state deploy/credentials
cp config.example.yaml deploy/config.yaml
cp libraries.example.yaml deploy/state/libraries.yaml
# Copy API/bot/webhook secrets into deploy/credentials, mode 0600.
# Copy rclone.conf to deploy/rclone.conf; make it service-UID-owned, mode 0600.
```

Set `QB_MANAGER_UID`/`QB_MANAGER_GID` in `deploy/.env` to the host owner of `deploy/state`,
`deploy/credentials`, `deploy/rclone.conf`, the download bind, and the local-media bind.
Alternatively chown all of those paths to the Compose default `10001:10001`. A `0700` directory
owned by another UID will prevent startup.

The Compose file's RC tag is only a review default. For production, verify the released manifest
and set an immutable image reference in `deploy/.env`; do not deploy a floating tag:

```dotenv
QB_MANAGER_IMAGE=ghcr.io/OWNER/qb-manager:2.0.0@sha256:VERIFIED_MANIFEST_DIGEST
```

Inside the manager container, use paths matching its mounts:

```yaml
config_version: 2
qbittorrent:
  endpoint: http://qbittorrent:8080
  # Explicitly accept clear-text control traffic on this private Compose network.
  allow_insecure_remote_http: true
  auth:
    api_key_file: /run/credentials/qb-api-key
paths:
  download_dir: /downloads
  path_map:
    - from: /downloads
      to: /downloads
libraries:
  catalog_file: /var/lib/qb-manager/libraries.yaml
runtime:
  state_db: /var/lib/qb-manager/state.db
hooks:
  finished:
    inbox_dir: /downloads/.qb-manager/inbox
```

Edit `deploy/state/libraries.yaml` for the container paths shown by
[deploy/compose.yaml](../deploy/compose.yaml):

```yaml
active_library: local-main
# Keep catalog_version, revision, assignment_epoch, and the `libraries:` key from the example.
# local-main root: /media/local
# local-main workspace_root: /media/.qb-manager-archive/local-main
# cloud-main mount_path: /media/cloud
# cloud-main remote_root: cloud:Media
# cloud-main workspace_root: use a private writable bind outside /media/cloud
# cloud-main rclone_config: /var/lib/qb-manager/rclone.conf
# Keep cloud-main enabled/archive_enabled false until the mount/config/write checks pass.
```

The Compose example mounts the common `/srv/media` filesystem at `/media` read/write so the local
workspace-to-final rename does not cross separate bind-mount IDs; keep only intended library and
workspace paths below that parent. It imports the host's
`/srv/rclone/cloud` mount read-only with `rslave` propagation and keeps API/bot/webhook credentials
read-only. The OAuth rclone configuration is a separate writable bind at
`/var/lib/qb-manager/rclone.conf`; its host file must be owned by `QB_MANAGER_UID`/
`QB_MANAGER_GID` with mode `0600` so token refreshes persist. The container intentionally does not
receive `/dev/fuse`, `CAP_SYS_ADMIN`, or mount privileges. Start and verify the host rclone mount
first; use `findmnt -o TARGET,FSTYPE,PROPAGATION
/srv/rclone/cloud` to confirm it is `fuse.rclone` and visible after remounts. If your host uses a
private parent mount, configure propagation on that parent before launching Compose.

Create the external network if your qB stack does not already provide it:

```bash
docker network create qbittorrent
```

Attach both containers to that network. Set `QB_MANAGER_UID` and `QB_MANAGER_GID` to an identity
that can access the download/local binds and owns the writable `rclone.conf`. The image runs as
UID/GID `10001` unless Compose overrides it. The image includes the rclone CLI; the FUSE mount
remains a host responsibility.

Run the same staged cloud activation through the one-shot container before starting the daemon:

```bash
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib check cloud-main
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib edit cloud-main --archive-enabled true
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib check cloud-main --write-test
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib enable cloud-main
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib refresh cloud-main
```

## Preflight and activation

Do not start the long-running service first. Run these as the exact service/container identity:

```bash
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml doctor
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml lib check
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml run --once --dry-run
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml status --once
```

For Compose:

```bash
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml doctor
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml lib check
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml run --once --dry-run
```

Confirm that:

- qB version, the download path, catalog, and every library pass `doctor`/`lib check`;
- credential files are private;
- container path mapping resolves to the intended host content;
- the rclone mount is a real propagated FUSE mount and the CLI can read its remote/config;
- only intended torrents carry every required tag;
- dry-run reports `side_effects none`;
- Telegram `allowed_user_ids` contains only administrators.

Then enable selected features and set `safety.mode: active`. Run the preflight again before:

```bash
sudo systemctl enable --now qb-manager
sudo journalctl -u qb-manager -f
```

Use `qb lib check cloud-main --write-test` only when you intentionally want a remote write/delete
probe. For the first cloud archive, assign one small torrent as a canary instead of switching the
default archive library:

```bash
qb lib assign cloud-main <full-hash-or-unique-prefix>
```

## Upgrade and rollback

Production upgrades are manual from a trusted workstation; GitHub Actions has no production SSH
credential. The only service this procedure may stop or start is `qb-manager.service`. Never
restart Docker, qBittorrent, Jellyfin, or rclone; never unmount FUSE or run Docker prune.

Before changing anything, record a dependency baseline and require `quiescent: true`:

```bash
sudo -u qb-manager qb status --json
systemctl show qb-manager.service -p MainPID -p NRestarts -p ActiveEnterTimestamp
docker inspect --format '{{.Id}} {{.State.StartedAt}} {{.RestartCount}}' "$QB_CONTAINER" "$MEDIA_CONTAINER"
ps -o pid,lstart,cmd -p "$RCLONE_PID"
findmnt -o TARGET,SOURCE,FSTYPE,MAJ:MIN /srv/rclone/cloud
```

Copy the release archive and its checksum to the host, then verify the checksum, provenance,
standard version first line, embedded commit, and ELF target. If `gh` is available, provenance can
be verified before deployment:

```bash
sha256sum -c qb-manager-2.0.0-rc.2-x86_64-unknown-linux-gnu.tar.gz.sha256
gh attestation verify qb-manager-2.0.0-rc.2-x86_64-unknown-linux-gnu.tar.gz \
  --repo OWNER/qb-manager
```

For 1.x to 2.x, first require the old binary to report observe and `quiescent=true`. Stop only
qb-manager, checkpoint/integrity-check and back up SQLite plus config, catalog, runtime settings,
units, links, and permissions. Create empty external local workspaces. As `qb-manager`, dry-run then
apply `qb lib migrate-catalog`, supplying a local workspace for every archive-enabled library.
Use `--disable-archive` for a browse/index-only remote. `--remote-workspace` remains accepted only
as optional compatibility metadata for older migration automation; new
`incomplete_rename_v2` jobs never read from or write to that remote path. Only after catalog v2 is
durable may 2.x open SQLite and migrate schema v3 to v4. Still offline and as the service user, run
`jobs list --json`, doctor, `lib check`, strict dry-run, and one-shot JSON status. Root is used only
for directories, backups, symlinks, and systemd; config-loading commands run as root can fail
credential ownership checks.

The atomic helper enforces that ordering. Workspace mappings are whitespace-separated environment
values in `ID=VALUE` form (values cannot contain whitespace or glob characters). It creates mapped
local workspaces as `qb-manager:qb-manager 0700`. On any post-migration failure it restores the
pre-migration config/catalog/runtime settings and database, removes new WAL/SHM, verifies integrity,
then and only then may it restart the 1.x binary:

```bash
sudo QB_MANAGER_ATTEST_REPOSITORY=OWNER/qb-manager \
  QB_MANAGER_CATALOG_WORKSPACES='local-main=/srv/media/.qb-manager-archive/local-main cloud-main=/var/lib/qb-manager/archive/cloud-main' \
  ./scripts/deploy-atomic.sh 2.0.0-rc.2 COMMIT_SHA_12 \
  qb-manager-2.0.0-rc.2-x86_64-unknown-linux-gnu.tar.gz EXPECTED_SHA256
```

For a browse/index-only remote, omit its local workspace mapping and add, for example,
`QB_MANAGER_CATALOG_DISABLE_ARCHIVE='cloud-main'`. Legacy automation may still set
`QB_MANAGER_CATALOG_REMOTE_WORKSPACES`; the helper forwards those values as optional compatibility
fields, but they are not required and new archives never read from or write to those remote paths.
`QB_MANAGER_STATE_DB` and
`QB_MANAGER_CATALOG_FILE`, when used, must exactly match the paths in the selected configuration.
Never start the old binary against catalog v2 or schema v4. The pre-migration runtime-settings
backup is intentionally taken after the observe transition, so an automatically restored old
service remains in observe mode.

After the backup is durable and before any catalog/database change, the helper atomically installs
`/etc/systemd/system/qb-manager.service.d/99-qb-manager-deployment-inhibit.conf`. Its persistent
`ConditionPathExists=/etc/qb-manager/.deployment-service-start-allowed` condition is tested with
the old service still on v1/v3: with no allow file, a reboot, `Restart=`, dependency activation, or
manual start cannot launch either binary. The allow file is created as `root:root 0600` only after
`current` points to the candidate and the ingress marker below has been validated by that exact
binary.

Still behind that inhibitor, the helper ensures the dedicated rclone configuration directory is
service-owned `0700`, verifies the packaged unit, and atomically installs it at
`/etc/systemd/system/qb-manager.service`. This deliberately overrides either a previous `/etc` unit
or a vendor unit loaded from `/usr/lib`; after `daemon-reload`, a second test start must remain
inactive with `ConditionResult=no`. A pre-commit rollback restores the previous `/etc` unit, or
removes the candidate override to reveal the original vendor unit, and verifies the exact prior
`FragmentPath` before removing the inhibitor.

Before the candidate daemon starts, the helper also creates the persistent root-owned
`/etc/qb-manager/.deployment-ingress-gate.yaml` marker and requires the staged binary to report
`deployment_ingress_gated: true`. A gated process is observe-only for its entire lifetime. It may
refresh a read-only qB snapshot, but it does not create, watch, import, or delete the hook inbox;
claim legacy codec/duplicate queues; start Telegram polling or webhook reception; acknowledge
callbacks; execute queued updates; send startup/menu/poll notifications; or flush the notification
outbox. The marker is under a root-owned non-writable directory and survives a host reboot, so the
candidate-validation window remains fail-closed. Its release/commit and gated transport state are
visible in `qb status --json` and the daemon journal. Together, the start inhibitor protects the
offline migration and the ingress marker protects the running candidate.

The helper waits for two 300-second gated observe cycles by default. After every rollback-relevant
check and the deployment manifest are durable, it removes and fsyncs the allow file, stops only
qb-manager, removes the ingress marker, crosses the explicit no-database-rollback commit boundary,
then removes the exact inhibitor and starts a fresh ungated process. Any pre-commit failure first
closes the allow condition and stops the candidate, restores v1/v3 data before old links, removes
the ingress marker and exact inhibitor, reloads systemd, and confirms the prior service is active.
Any post-commit failure stops qb-manager and preserves current/schema-v4 state; restoring the old
database could lose already acknowledged ingress and is forbidden.

Keep the RC in observe after those cycles, then switch to active and begin a continuous 24-hour
soak. Any code/config change or qb-manager abnormal restart resets that clock. Verify idle
five-minute average CPU `<1%` (target
`<0.5%`), idle RSS `<32 MiB`, 24-hour peak `<128 MiB`, callback ACK `<1s`, no unresolved jobs, and
an unchanged dependency baseline. A failed observe phase may restore the saved config/hook/unit and
SQLite backup before restarting the prior symlink. After active creates a new archive job, do not
blindly restore SQLite; inspect its durable phase using [Recovery](recovery.md).

After success, remove only upload/temp/failed release paths recorded by the deployment manifest.
Retain the formal release, its RC, and one root-only backup for seven days. After seven clean days,
remove superseded releases, RCs, old backups, and temporary ACL inventories; never clean Docker,
media, archive workspaces, credentials, mounts, or unrelated logs.

See [Recovery](recovery.md) before touching an in-flight local workspace, `.incomplete` directory,
final directory, or transaction marker.
