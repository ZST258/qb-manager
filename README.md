# qb-manager

qBittorrent archive manager (Rust).

Seeding/share policy is managed by **qBittorrent** (ratio / seeding time).  
qb-manager only archives when download is complete and qB has stopped seeding:

- qB 5.x: `state=stoppedUP`
- qB 4.x alias: `state=pausedUP`

Then:

1. Remove the torrent from qBittorrent (`deleteFiles=false`)
2. Delete files smaller than 128MB
3. Normalize bare video files into a folder named by extracted code (e.g. `SSIS-082`)
4. Move the folder to `dest_dir`

### Dead torrents

Separate from archive. When enabled:

- Incomplete download stalled for `download_dead_after_days` (default 3) with 0 seeds and 0 dlspeed → delete
- Magnet without metadata for `meta_dead_after_hours` (default 12) → delete

Before delete, a JSON line is appended to `dead_torrent.audit_log` (magnet, added_on, reason, …).  
If audit write fails, delete is skipped.

### Telegram notify

Optional alerts via Bot API (`notify` section):

- dead torrent removed
- archive / audit errors
- repeated poll failures
- **codec incompatible** (cannot Direct Play): message includes buttons
  - `删除种子+文件` — remove torrent + files from qB
  - `忽略` — stop further alerts for this hash

Set `notify.enabled: true` with `bot_token` and `chat_id`.

### Direct Play codec check

Requires host `ffprobe`. Default allowlist: video `h264/avc`, audio `aac/mp3`.

Daemon scans completed torrents and alerts on Telegram when incompatible.

#### qBittorrent Docker external program

qB runs **inside Docker** and cannot call host `/usr/local/bin/qb-manager`.

Use the container script (mounted as `/scripts`):

```text
# Options → Downloads → Run external program on torrent finished
/scripts/check-format.sh "%I"
```

This appends the hash to `/downloads/.codec-check-queue`.  
Host `qb-manager` drains the queue every few seconds and runs `ffprobe` + Telegram alert.

#### Host CLI (manual)

```bash
qb-manager --config /etc/qb-manager/config.yaml check-format --hash <HASH>
qb-manager --config /etc/qb-manager/config.yaml check-format --path /path/to/content
```

Exit codes: `0` OK · `2` incompatible · `3` no media · `1` error

## Build

```bash
cargo build --release
```

Binary: `target/release/qb-manager`

## Config

Copy and edit:

```bash
cp config.example.yaml /etc/qb-manager/config.yaml
chmod 600 /etc/qb-manager/config.yaml
```

Important fields:

- `qbittorrent.endpoint` — e.g. `http://127.0.0.1:8080`
- `qbittorrent.api_key` — Bearer token (qBittorrent >= 5.2)
- `paths.download_dir` — host path mapped to qB downloads
- `paths.dest_dir` — final library path
- `daemon.dry_run` — `true` to log only

## Run

```bash
./target/release/qb-manager --config ./config.yaml
```

```bash
RUST_LOG=debug ./target/release/qb-manager --config ./config.yaml
```

## systemd

```bash
sudo install -m 755 target/release/qb-manager /usr/local/bin/qb-manager
sudo mkdir -p /etc/qb-manager
sudo cp config.example.yaml /etc/qb-manager/config.yaml
sudo chmod 600 /etc/qb-manager/config.yaml
# edit dest_dir / ReadWritePaths in unit
sudo cp deploy/qb-manager.service /etc/systemd/system/qb-manager.service
sudo systemctl daemon-reload
sudo systemctl enable --now qb-manager
sudo journalctl -u qb-manager -f
```

## Auth

Priority:

1. `api_key` → `Authorization: Bearer ...`
2. else `username`/`password` → cookie login
3. else no auth (localhost bypass)

Verify API key:

```bash
curl -sS -H "Authorization: Bearer <key>" http://127.0.0.1:8080/api/v2/app/version
```
