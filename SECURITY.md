# Security policy

## Supported versions

The latest 2.x release receives security fixes. During the release-candidate period, fixes land in
the newest 2.0 RC and are carried into the stable 2.x line; 0.x and 1.x are unsupported after the
2.0 stable release. The 2.x compatibility surface is config v2, catalog v2, SQLite schema v4, and
the documented meanings of existing status JSON fields; new fields may be additive.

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
