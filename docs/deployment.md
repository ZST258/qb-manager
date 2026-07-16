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

The installer creates a locked-down service user, installs `qb-manager` plus the `qb` symlink,
creates the starter main configuration when absent, creates the starter catalog only with a newly
created state directory, and installs the unit. It deliberately does not start the service. On an
upgrade it preserves ownership and modes of an existing state directory/catalog, and refuses
symlinked or non-regular installation targets instead of following them as root.

### Prepare credentials

The installer has now created the `qb-manager` service account. Create or rotate credentials
before first public deployment. Do not reuse any token that has ever appeared in Git history or
logs.

```bash
sudo install -d -m 0750 -o root -g qb-manager /etc/qb-manager/credentials
sudo sh -c 'umask 077; printf "%s\n" "NEW_QB_API_KEY" > /etc/qb-manager/credentials/qb-api-key'
sudo sh -c 'umask 077; printf "%s\n" "NEW_TELEGRAM_TOKEN" > /etc/qb-manager/credentials/telegram-token'
sudo install -m 0600 -o qb-manager -g qb-manager /path/to/rclone.conf \
  /etc/qb-manager/credentials/rclone.conf
sudo chown qb-manager:qb-manager /etc/qb-manager/credentials/*
sudo chmod 600 /etc/qb-manager/credentials/*
```

Regenerate a Telegram bot token with BotFather; it cannot be rotated through this application.

Grant the service user traversal and read/write access to only the configured download, archive,
state, and audit locations. Group ACLs are usually preferable to changing ownership of a qB share:

```bash
sudo usermod -aG media qb-manager
# Or use setfacl for the exact directories in your environment.
```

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
The local library is the initial global target; the cloud mount is host-managed and uses rclone CLI
credentials for writes:

```yaml
catalog_version: 1
revision: 1
assignment_epoch: 0
active_library: local-main
libraries:
  - id: local-main
    name: Local library
    kind: local
    root: /srv/media/local
    enabled: true
    archive_enabled: true
    index_interval_secs: 1800
  - id: cloud-main
    name: Cloud library
    kind: rclone_mount
    mount_path: /srv/rclone/cloud
    remote_root: "cloud:Media"
    rclone_config: /etc/qb-manager/credentials/rclone.conf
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

`lib check <id>` checks a selected disabled entry. `--write-test` creates and removes a probe only
when `archive_enabled` is true; keeping `enabled` false until the probe succeeds prevents the
daemon from selecting the library. Enabling it does not make it the global target. Use one small
canary assignment before considering `qb lib use cloud-main` or `qb lib use cloud-main --all`.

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

The qB process must be able to create `/downloads/.qb-manager/inbox`; the `qb-manager` service user
must be able to read, rename, and remove files in that inbox.

## Operational resource bounds

The example configuration is intentionally conservative for a large HDD and a small two-vCPU
host:

- `storage_profile: hdd` with `disk_io_concurrency: 1` admits one high-level disk-heavy operation;
- `probe_concurrency: 1` and `remux_concurrency: 1` run one ffprobe/ffmpeg worker at a time;
- `transfers: 1`, `checkers: 2`, and `multi_thread_streams: 1` upload one rclone file at a time,
  allow two metadata checkers, and avoid multi-streaming a large file.

Archive attempts themselves are awaited sequentially by the main maintenance loop. One torrent's
detach, small-file cleanup, conditional Faststart, backend commit, verification, and source cleanup
must either complete or return an error before the next torrent starts. A failure keeps its durable
phase for a later retry; it does not hold the loop forever. Increasing a semaphore does not create
a pool of concurrent archive jobs. This protects a shared HDD, but a long cross-filesystem or
rclone attempt delays later qB refresh, hook processing, dead-torrent work, and archive jobs.
Telegram polling and notification outbox tasks remain independent.

An rclone transaction first uploads a complete payload beneath
`remote_root/.qb-manager-staging/`, then copies it to a claimed final path. Budget close to two
times the payload size on the remote during finalization, in addition to the retained local source.
The staging purge occurs only after the final claim, payload checks, and completion marker succeed,
and is best-effort; a failed purge can leave the hidden duplicate until an operator verifies and
removes it. This temporary double-space rule is separate from rclone provider-side accounting and
versioning overhead.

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
# Copy rclone.conf and other credential files into deploy/credentials, mode 0600.
```

Set `QB_MANAGER_UID`/`QB_MANAGER_GID` in `deploy/.env` to the host owner of `deploy/state`,
`deploy/credentials`, the download bind, and the local-media bind. Alternatively chown all of
those paths to the Compose default `10001:10001`. A `0700` directory owned by another UID will
prevent startup.

Inside the manager container, use paths matching its mounts:

```yaml
config_version: 2
qbittorrent:
  endpoint: http://qbittorrent:8080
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
# cloud-main mount_path: /media/cloud
# cloud-main remote_root: cloud:Media
# cloud-main rclone_config: /run/credentials/rclone.conf
# Keep cloud-main enabled/archive_enabled false until the mount/config/write checks pass.
```

The Compose example mounts `/srv/media/local` read/write, imports the host's
`/srv/rclone/cloud` mount read-only with `rslave` propagation, and mounts the credentials directory
read-only. It intentionally does not grant `/dev/fuse`, `CAP_SYS_ADMIN`, or mount privileges. Start
and verify the host rclone mount first; use `findmnt -o TARGET,FSTYPE,PROPAGATION
/srv/rclone/cloud` to confirm it is `fuse.rclone` and visible after remounts. If your host uses a
private parent mount, configure propagation on that parent before launching Compose.

Create the external network if your qB stack does not already provide it:

```bash
docker network create qbittorrent
```

Attach both containers to that network. Set `QB_MANAGER_UID` and `QB_MANAGER_GID` to an identity
that can access the download/local binds and read `rclone.conf`. The image runs as UID/GID `10001`
unless Compose overrides it. The image includes the rclone CLI; the FUSE mount remains a host
responsibility.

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
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml status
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
global target:

```bash
qb lib assign cloud-main <full-hash-or-unique-prefix>
```

## Upgrade and rollback

1. Read the changelog and back up config, `libraries.yaml`, and SQLite database/WAL/SHM while
   stopped.
2. For a v1 single-library install, follow the [version 1 migration](configuration.md#migrate-config_version-1)
   while stopped, including the ownership checks.
3. Run the new binary's `doctor`, `lib check`, and pure dry-run against the resulting configuration.
4. Replace the binary or image, then watch `status` and logs through one maintenance interval.
5. To roll back, stop first. Never run two versions against the same database or catalog.

See [Recovery](recovery.md) before touching in-flight staging paths.
