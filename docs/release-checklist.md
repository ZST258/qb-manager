# Release checklist

[简体中文](release-checklist.zh-CN.md) · English

This checklist is a hard gate. A failed security check, unresolved Critical/High finding, changed
production dependency baseline, or missed soak target blocks promotion to stable 2.0.1.

## Repository and source gate

- [ ] `Cargo.toml`, the qb-manager entry in `Cargo.lock`, the tag, CLI first version line, and the
      Changelog heading are identical. Run `scripts/check-release.sh v2.0.0-rc.2` for the soak
      candidate and `scripts/check-release.sh v2.0.1` for stable promotion.
- [ ] The tag points at the reviewed `main` commit and cannot be moved or deleted.
- [ ] `cargo fmt --all --check`, Clippy with `-D warnings`, all target/doc/integration tests, MSRV
      1.88.0, stable forward-compatibility, and the benchmark job pass.
- [ ] RustSec, cargo-deny, full-history and PR-diff gitleaks, ShellCheck, `sh -n`, actionlint,
      Markdown/diagram/bilingual checks, systemd/Compose validation, package smoke tests, and both
      container architectures pass.
- [ ] Every workflow action is pinned to a full commit SHA and checkout uses
      `persist-credentials: false`.

## GitHub security gate

- [ ] The `main` ruleset requires a pull request, an up-to-date branch, and every named required
      check; force-push and deletion are disabled. A single-maintainer repository does not require
      a second approval.
- [ ] A `v*` tag ruleset prevents update and deletion.
- [ ] Actions SHA pinning and the third-party action allowlist are enabled. Dependabot, secret
      scanning, push protection, and private vulnerability reporting are enabled.
- [ ] Full reachable history passes gitleaks and a maintainer has reviewed prior configuration,
      examples, issue text, binaries, and diagrams before making the repository or GHCR public.
- [ ] GitHub Actions has no production SSH key, hostname, or deploy credential.

## Artifact gate

- [ ] The release workflow builds x86_64 and aarch64 Linux GNU archives with Rust 1.88.0 from the
      tag, normalized timestamps/owners/modes, and a leading directory.
- [ ] `SHA256SUMS`, CycloneDX JSON, SPDX JSON, GitHub build provenance, and keyless OCI provenance
      exist. The draft Release was created only after every artifact finished.
- [ ] The workflow downloaded every uploaded asset again and verified checksums and SBOM bytes
      before publishing.
- [ ] RC images have only the immutable RC tag. `2.0`, `2`, and `latest` move only after a stable
      Release is published; production records the immutable `2.0.1@sha256:…` digest.

## Deployment and soak gate

- [ ] Record qb-manager status/resources and the qBittorrent/Jellyfin container IDs, StartedAt,
      RestartCount, rclone PID/start time, and mount identity. Abort unless `quiescent=true` and all
      dependencies are healthy.
- [ ] Switch safety to observe and verify the downloaded checksum, attestation, version, commit,
      and x86_64 GNU ELF before staging.
- [ ] Safely inspect, normalize, and fsync the complete release stage. Do not let a 2.x staged
      binary load catalog v1 or schema v3 before the old service has stopped and backups exist.
- [ ] Stop only `qb-manager.service`. Checkpoint/integrity-check SQLite and back up config, catalog,
      state, runtime settings, unit/drop-ins, hook, old binary, and an ownership/mode manifest.
- [ ] Before any migration write, verify the persistent systemd start inhibitor is root-owned,
      its allow file is absent, and a test start remains inactive with `ConditionResult=no`. Create
      the allow file only after `current` is 2.x and that binary reports the matching persistent
      ingress marker. At commit/rollback, close allow before stopping and preserve the documented
      data → links → marker → inhibitor ordering.
- [ ] After the backup and behind the inhibitor, atomically install the verified packaged unit at
      `/etc/systemd/system/qb-manager.service`; require its only writable `/etc` exception to be the
      service-owned `0700` `/etc/qb-manager/rclone` directory. Reload, repeat the inhibited-start
      proof, and prove rollback restores the prior `/etc` or `/usr/lib` `FragmentPath`.
- [ ] For 1.x → 2.x, dry-run then apply `qb lib migrate-catalog` as `qb-manager`, providing an
      external local workspace for every archive-enabled library. Rclone libraries publish through
      a guarded `.incomplete` sibling; legacy remote-workspace metadata is compatibility-only and
      current transactions never access that remote path. Then open SQLite
      through the supported v3 → v4 migration.
- [ ] In an isolated remote prefix, prove that the installed rclone emits structured
      `Server side directory move succeeded` for native rename. Also force its real fallback
      message and verify qb-manager parks the job, retains `.ignore` and the reservation, writes no
      publish proof, and never activates final on restart.
- [ ] Still offline and as `qb-manager`, run staged `jobs list --json`, doctor, library check,
      strict dry-run, and one-shot JSON status; require observe and `quiescent=true`.
- [ ] Run as the `qb-manager` user. State/log directories are `0700`; config/credentials are
      `root:qb-manager 0640`; the hook inbox is `root:qb-manager 2770`; source/destination ACLs are
      precise and no service owns files that previously belonged to qBittorrent or the media
      server.
- [ ] Atomically replace only `/opt/qb-manager/current`, reload systemd, and start qb-manager. Do
      not restart Docker, qBittorrent, Jellyfin, or rclone; do not unmount FUSE or prune Docker.
- [ ] As the service user, run doctor, library check, status, and strict dry-run. Observe two full
      300-second maintenance cycles before switching active.
- [ ] RC active soak is continuous for 24 hours. Any runtime-code/config change or qb-manager
      abnormal restart restarts the clock. Stable promotion may change only version/release
      metadata after an allow-list diff review; stable deployment repeats the two-cycle observe gate.

## Acceptance and cleanup

- [ ] Idle five-minute CPU average is below 1% (target below 0.5%); idle RSS is below 32 MiB,
      24-hour peak below 128 MiB, and post-warm-up growth below 10%.
- [ ] No metadata/chmod hook storm occurs for 60 seconds. Callback ACK is below one second and
      ordinary result p95 below two seconds; slow archive work does not delay qB sync beyond 30
      seconds.
- [ ] Effective service user/group is `qb-manager`; no restart loop, executing action, unresolved
      archive, or legacy journal remains.
- [ ] qBittorrent/Jellyfin container identity and restart counters, rclone PID, and mount identity
      are unchanged; the media server remains healthy.
- [ ] Version, commit, binary SHA, Release attestation, image digest, and deployment manifest match.
- [ ] Delete only files named by the deployment manifest immediately. Retain stable, RC, and one
      root-only backup for seven days; after seven healthy days remove 0.x, RC, old backup, and
      temporary ACL manifests. Never clean media, Docker, rclone staging, credentials, mounts, or
      other services' logs.

Rollback from observe stops only qb-manager, atomically restores the old symlink plus pre-migration
config, catalog, runtime settings, and SQLite database, removes the new WAL/SHM, verifies database
integrity, then starts the old service. A 1.x binary must never be started against catalog v2 or
schema v4. Once active created a new archive job, inspect its
durable phase offline; never blindly restore an older database.
