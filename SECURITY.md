# Security policy

## Supported versions

The latest 1.x release receives security fixes. During the release-candidate period, fixes land in
the newest 1.0 RC and are carried into the stable 1.x line; older 0.x versions are unsupported.
The `main` branch may contain unreleased behavior but must retain config v2, catalog v1, and SQLite
schema v3 compatibility throughout 1.x.

## Reporting a vulnerability

Use GitHub's private **Report a vulnerability** security-advisory form for this repository. Do not
open a public issue for credential exposure, path-validation bypasses, unauthorized Telegram
actions, or destructive archive behavior.

Include the affected version, deployment layout, configuration with every secret replaced, a
minimal reproduction, and the expected safety boundary. Do not attach live bot tokens, API keys,
database files, torrent names, or private filesystem paths.

Maintainers will acknowledge a complete report when available, assess impact, and coordinate a
fix and disclosure. There is currently no paid bug-bounty program.

## Operational secret exposure

If a qB API key or Telegram token appears in a repository, command line, support bundle, or log:

1. revoke or regenerate it immediately;
2. stop affected automation until the new credential file is installed;
3. remove it from reachable history and retained logs;
4. verify the old credential no longer authenticates;
5. never paste the replacement into an issue.

Telegram tokens must be regenerated through BotFather. qBittorrent API-key rotation depends on the
deployed qB version.

## Security assumptions

`qb-manager` is an administrative service. Anyone who can modify its config, credential files,
SQLite database, service account, qB Web UI, or shared download mounts is inside the trusted
boundary. Telegram is an approval interface, not a substitute for host access control.
