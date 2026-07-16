# Deployment

[简体中文](deployment.zh-CN.md) · English

Use one of the following layouts:

- host `qb-manager` + Docker qBittorrent: simplest access to existing host mounts and systemd;
- both services in Compose: use identical underlying bind mounts and one Docker network.

In either layout, keep the new installation in observe mode through all preflight checks.

## Prepare credentials

Create or rotate credentials before first public deployment. Do not reuse any token that has ever
appeared in Git history or logs.

```bash
sudo install -d -m 0750 -o root -g qb-manager /etc/qb-manager/credentials
sudo sh -c 'umask 077; printf "%s\n" "NEW_QB_API_KEY" > /etc/qb-manager/credentials/qb-api-key'
sudo sh -c 'umask 077; printf "%s\n" "NEW_TELEGRAM_TOKEN" > /etc/qb-manager/credentials/telegram-token'
sudo chown root:qb-manager /etc/qb-manager/credentials/*
sudo chmod 600 /etc/qb-manager/credentials/*
```

Regenerate a Telegram bot token with BotFather; it cannot be rotated through this application.

## systemd manager with Docker qBittorrent

Build or unpack a release, then run:

```bash
cargo build --release
sudo ./scripts/install.sh ./target/release/qb-manager
```

The installer creates a locked-down service user, installs `qb-manager` plus the `qb` symlink,
copies a starter config only when absent, and installs the unit. It deliberately does not start the
service.

Grant the service user traversal and read/write access to only the configured download, archive,
state, and audit locations. Group ACLs are usually preferable to changing ownership of a qB share:

```bash
sudo usermod -aG media qb-manager
# Or use setfacl for the exact directories in your environment.
```

Edit `/etc/qb-manager/config.yaml`. For a qB container returning `/downloads/...`:

```yaml
qbittorrent:
  endpoint: http://127.0.0.1:8080
  auth:
    api_key_file: /etc/qb-manager/credentials/qb-api-key
paths:
  download_dir: /srv/qbittorrent/downloads
  dest_dir: /srv/media/library
  path_map:
    - from: /downloads
      to: /srv/qbittorrent/downloads
```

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

## Compose manager

Copy [deploy/compose.yaml](../deploy/compose.yaml), create its directories, and edit volume paths:

```bash
mkdir -p deploy/state deploy/credentials
chmod 700 deploy/state deploy/credentials
cp config.example.yaml deploy/config.yaml
```

Inside the manager container, use paths matching its mounts:

```yaml
qbittorrent:
  endpoint: http://qbittorrent:8080
  auth:
    api_key_file: /run/credentials/qb-api-key
paths:
  download_dir: /downloads
  dest_dir: /library
  path_map:
    - from: /downloads
      to: /downloads
runtime:
  state_db: /var/lib/qb-manager/state.db
hooks:
  finished:
    inbox_dir: /downloads/.qb-manager/inbox
```

Create the external network if your qB stack does not already provide it:

```bash
docker network create qbittorrent
```

Attach both containers to that network. Set `QB_MANAGER_UID` and `QB_MANAGER_GID` to an identity
that can access both bind mounts. The image runs as UID/GID `10001` unless Compose overrides it.

## Preflight and activation

Do not start the long-running service first. Run these as the exact service/container identity:

```bash
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml doctor
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml run --once --dry-run
sudo -u qb-manager qb --config /etc/qb-manager/config.yaml status
```

For Compose:

```bash
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml doctor
docker compose run --rm qb-manager --config /etc/qb-manager/config.yaml run --once --dry-run
```

Confirm that:

- qB version and both paths pass `doctor`;
- credential files are private;
- container path mapping resolves to the intended host content;
- only intended torrents carry every required tag;
- dry-run reports `side_effects none`;
- Telegram `allowed_user_ids` contains only administrators.

Then enable selected features and set `safety.mode: active`. Run the preflight again before:

```bash
sudo systemctl enable --now qb-manager
sudo journalctl -u qb-manager -f
```

## Upgrade and rollback

1. Read the changelog and back up config plus SQLite database/WAL/SHM while stopped.
2. Run the new binary's `doctor` and pure dry-run against the existing config.
3. Replace the binary or image, then watch `status` and logs through one maintenance interval.
4. To roll back, stop first. Never run two versions against the same state database.

See [Recovery](recovery.md) before touching in-flight staging paths.
