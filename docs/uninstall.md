# Uninstall qb-manager

`qb uninstall` is a Linux/systemd-only, root-only uninstaller implemented in the binary. It does
not load `config.yaml`, credentials, SQLite, or the library catalog, so a staged v2 binary can
remove a broken or incomplete v1 installation.

The installed `qb` wrapper normally changes root-invoked commands to the `qb-manager` service
identity. It recognizes the real top-level `uninstall` subcommand (without confusing global option
values or later arguments for it) and keeps that command as root. Non-root calls go directly to the
binary.

## Preview

```bash
sudo /path/to/staged/qb-manager uninstall --dry-run
sudo /path/to/staged/qb-manager uninstall --dry-run --json
```

The global `--config` value is report-only during uninstall. A missing, invalid, or inaccessible
configuration never blocks uninstall and never expands its deletion boundary.

## Default uninstall

```bash
sudo qb uninstall
```

Before changing service or filesystem state, the command verifies that an executable systemctl is
available and that a read-only systemd manager query succeeds. A missing/non-executable command,
spawn or wait error, timeout, or unreachable manager aborts uninstall without making changes. The
service stop must then succeed, or an executed systemctl must explicitly report that
`qb-manager.service` is absent; any other stop failure also aborts before disabling the service or
deleting files. An invocation error is never treated as evidence that the unit is absent.

After those safety gates, the command attempts every remaining safe step, then exits non-zero and
prints copyable manual commands for anything unresolved. It:

- stops and disables only `qb-manager.service`;
- removes verified qb-manager command links/binaries and the exact installed `qb` wrapper under
  `/usr/local/bin`;
- removes verified qb-manager units and regular `.conf` drop-ins;
- removes verified release directories and the `current` link under `/opt/qb-manager`;
- runs `systemctl daemon-reload`.

Files are removed only when their type, owner, target, marker, and installation boundary identify
them as qb-manager content. Unknown files, symlinks outside the release tree, non-regular entries,
permission failures, and busy paths are preserved and reported as failures. The historical
`/usr/local/libexec/qb-manager` path was not created by the supported installer and has no ownership
manifest, so it is always preserved for manual review.

The following remain untouched and are listed in the report:

- `/etc/qb-manager`, `/var/lib/qb-manager`, `/var/log/qb-manager`, and
  `/var/backups/qb-manager`;
- the `qb-manager` user and group;
- every media library, qBittorrent download, external local archive workspace, legacy remote
  workspace/staging path, rclone mount/remote, qBittorrent installation, Docker service, and
  container.

## Purge internal data

```bash
sudo qb uninstall --purge --yes
```

`--purge` without `--yes` refuses before making any change. Purge additionally removes only the
four fixed internal data roots above, and only after the manager probe, service stop/absence check,
disable, and daemon reload have all completed safely. A systemctl invocation failure always
preserves every internal data root. Each root must be a real directory on its parent filesystem;
the complete tree may contain only regular files/directories owned by root or the qb-manager
service UID. A symlink, mount boundary, device, socket, FIFO, or unexpected owner blocks that root
without affecting the others.

Purge still never deletes media, downloads, external workspaces, rclone data, or Docker resources.
It also preserves the service identity so external workspace files do not become owned by an
orphaned numeric UID. Only after confirming that no remaining files or processes use it, remove the
identity manually:

```bash
sudo userdel qb-manager
sudo groupdel qb-manager
```

Review every printed manual cleanup command before running it. A non-zero uninstall result means at
least one item was deliberately preserved or could not be removed.
