# qb-manager

qBittorrent archive manager (Rust).

Seeding/share policy is managed by **qBittorrent** (ratio / seeding time).  
qb-manager only archives when download is complete and qB has stopped seeding:

- qB 5.x: `state=stoppedUP`
- qB 4.x alias: `state=pausedUP`

Then:

1. Remove the torrent from qBittorrent (`deleteFiles=false`)
2. Delete files smaller than 128MB (on-disk cleanup at archive time)
3. Normalize bare video files into a folder named by extracted code (e.g. `SSIS-082`)
4. Move the folder to `dest_dir`

### Skip small files while downloading

Every poll (default 300s), for torrents that already have metadata:

- Files with size **&lt; `rules.min_file_size_mb`** (default 128) get qB **priority 0** (do not download)
- **No Telegram** notification
- Archive-time step 2 above is **kept** as a disk cleanup fallback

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

Requires host `ffprobe`. Target client: **Edge Chromium Direct Play** (Jellyfin Web
with remux/transcode disabled).

Default allowlist:

- video: `h264/avc`, `hevc/h265`
- audio: `aac`, `mp3`, `ac3`, `eac3`, `opus`, `flac`
- containers: `mp4`, `m4v`, `mov`, `mkv`

Codec aliases are normalized (`avc1`→`h264`, `hev1`→`hevc`, `ac-3`→`ac3`, …).

Daemon scans completed torrents and alerts on Telegram when incompatible.

### MP4 faststart (Direct Play open speed)

Many releases ship MP4 with `moov` at the **end** of the file. With remux/transcode
disabled, Edge must fetch the index from EOF before playback starts → long stall on
large files.

After codec check **Ok** and the torrent is **removed from qB** (files still on disk),
archive runs a **copy remux** (`ffmpeg -c copy`):

- `-movflags +faststart` (moov at front)
- `-map 0:v:0 -map 0:a:0` (primary A/V only; drop cover/extra tracks)
- timestamp fix only when `start_time` looks wrong

Never remux while the torrent is still in qB (would break piece hashes).

#### CLI (library backfill)

```bash
qb optimize /emby/pikpak
qb optimize /emby/pikpak/SSIS-708
qb optimize /path/to/file.mp4
qb optimize /emby/pikpak --dry-run
```

Exit: `0` ok/skip · `2` some failures · `1` error

Docker scripts (`on-finished.sh`) only queue codec/dup checks; host daemon does remux.

### Duplicate check

When a new torrent appears (daemon scan every `dup_check.new_torrent_scan_secs`, default **300s**), or via finished-queue / CLI:

1. Extract + normalize code (e.g. `ABP-984-UC` → `ABP-984`)
2. Match against **other qB torrents** and **`paths.dest_dir`** top-level folders
3. If duplicate → Telegram with buttons:
   - `删除任务+文件` — remove **this** torrent + its download files
   - `保留` — keep and stop further alerts for this hash
4. No extractable code → skip (no alert)

#### qBittorrent Docker external program

qB runs **inside Docker** and cannot call host `/usr/local/bin/qb-manager`.

Use the container wrapper (mounted as `/scripts`):

```text
# Options → Downloads → Run external program on torrent finished
/scripts/on-finished.sh "%I"
```

This queues both codec and dup checks (`/downloads/.codec-check-queue`, `/downloads/.dup-check-queue`).  
Host `qb-manager` drains queues and also scans **newly added** hashes every 5 minutes.

#### Host CLI (manual)

```bash
qb --config /etc/qb-manager/config.yaml check <HASH>
qb --config /etc/qb-manager/config.yaml check /path/to/content
qb --config /etc/qb-manager/config.yaml check SSIS-588
qb --config /etc/qb-manager/config.yaml optimize /emby/pikpak
qb --config /etc/qb-manager/config.yaml doctor
```

Exit codes:

- `check-format`: `0` OK · `2` incompatible · `3` no media · `1` error
- `check-dup`: `0` OK · `2` duplicate · `3` no code · `1` error
- `faststart`: `0` ok/skip · `2` some failures · `1` error
## Build

```bash
cargo build --release
```

Binary: `target/release/qb-manager`

The portable release uses fat LTO, one codegen unit, symbol stripping, and
`panic=abort`. To tune the binary for the bigdisk CPU, build on that host with:

```bash
./scripts/build-native.sh
```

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
./target/release/qb-manager --config ./config.yaml run
```

```bash
RUST_LOG=debug ./target/release/qb-manager --config ./config.yaml
```

On the server, config defaults to `/etc/qb-manager/config.yaml` (or `$QB_MANAGER_CONFIG`).  
Short name: `qb` → same binary as `qb-manager`.

### Search (grep)

```bash
qb find SSIS          # list all SSIS* in library + qB
qb find SSIS-522      # exact / normalized code
qb find abp984
qb find SSIS --source library
qb find SSIS -q       # quiet paths only
```

Exit: `0` hits · `1` no match · other = error

### Duplicate check (short)

```bash
qb check SSIS-522
qb check HASH --only duplicate
```

Exit: `0` ok · `2` duplicate · `3` no code · `1` error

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
