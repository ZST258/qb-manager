# Getting started

[简体中文](getting-started.zh-CN.md) · English

This guide takes a first-time user through a safe installation and initial read-only inspection.
Do not enable `active` or manually move files from the download directory while getting started.

## Understand the three directories

- The download directory belongs to qBittorrent and retains originals while seeding.
- The workspace is qb-manager's private area for archive cleanup and Faststart. It must be outside
  the media library.
- The media library is the final published location, either local or an existing rclone mount.

A local library's workspace and media root must share a filesystem for the final atomic rename.
When the download and workspace also share a filesystem, new jobs can use hardlink COW instead of
copying the entire video first.

## Prepare the host

You need Linux, qBittorrent Web API v2, and a dedicated `qb-manager` service account. Optional
features use:

- `ffprobe` for media compatibility checks.
- `ffmpeg` for stream-copy MP4/MOV Faststart.
- `rclone` for cloud indexing and archives.

The release package installs both `qb-manager` and the short `qb` command. Ordinary `sudo qb`
commands drop to the service account automatically; only uninstall remains privileged.

## Create a safe configuration

Generate templates in an ordinary directory. Existing files are never overwritten:

```bash
qb-manager init --output ./config.yaml --language en
```

Review at least:

1. The qBittorrent endpoint, username, and API-key file.
2. The real host download path in `paths.download_dir`.
3. `safety.required_tags`, which must match only tasks intended for qb-manager.
4. Separate local media-library and external workspace directories.
5. `safety.mode`, which must remain `observe`.

Keep credentials in dedicated files, not YAML or command arguments. A typical configuration is
`root:qb-manager 0640`; credential files must not be readable by unrelated users.

## Run the first checks

These commands do not archive or delete data:

```bash
qb-manager --config ./config.yaml doctor
qb-manager --config ./config.yaml run --once --dry-run
qb-manager --config ./config.yaml status --once
```

Resolve every failed doctor check first. Strict dry-run explains intended work without writing to
qB, SQLite, the filesystem, Telegram, or the hook inbox.

On an interactive terminal, `qb status` opens the read-only TUI:

```bash
qb-manager --config ./config.yaml status
```

Use `Tab` or `1`–`4` for Overview, Archive, Libraries, and Issues; use arrow keys to select rows,
then `q` or `Ctrl+C` to exit. Xshell automatically falls back between truecolor, 256-color,
16-color, and monochrome themes.

## Connect the qBittorrent completion hook

The completion hook submits one small JSON event. It neither moves content nor makes a torrent
immediately eligible for archiving:

```text
/scripts/on-finished.sh "%I"
```

The container inbox and host `hooks.finished.inbox_dir` must map to the same directory. For shared
users, use the documented `shared_group` mode instead of solving permissions with `chmod 777`.

## Enable Telegram

Start with polling and confirm that the bot responds only in the intended private chat. Configure
the token file, chat ID, language, and one Admin, then rerun `doctor`. Control-deck queries are
read-only. Deletion always requires authorization, a separate confirmation card, and final live
revalidation.

Use webhook mode only behind an HTTPS reverse proxy with a private listener. Never expose the
listener directly to the internet.

## Before switching to active

Confirm all of the following:

- `doctor` passes, libraries are healthy, and workspaces are writable.
- The TUI Issues page is clear, the database is READY, and Telegram is healthy or disabled.
- Dry-run lists only expected tagged torrents and destinations.
- Configuration, library catalog, and SQLite state are backed up.
- You understand the small-file threshold and Faststart stream policy.

After changing the runtime safety mode, observe one naturally completed task. Do not manually
delete workspaces, `.incomplete`, `.ignore`, or archive markers. Read [Recovery](recovery.md) first
when anything is unclear.

## Next steps

- [Interface guide](interface-guide.md)
- [Configuration reference](configuration.md)
- [Deployment and permissions](deployment.md)
- [Recovery and troubleshooting](recovery.md)
- [Architecture and low-I/O model](architecture.md)
