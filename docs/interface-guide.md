# Interface guide

[简体中文](interface-guide.zh-CN.md) · English

qb-manager has three human interfaces and one machine interface. The TUI, human CLI, and Telegram
presentation may evolve, but automation must always use stable JSON output.

## TUI

Run `qb status` in an interactive terminal. The dashboard consumes an already collected daemon
snapshot. Changing pages performs no additional qB, SQLite, directory-scan, or rclone request.

- Overview shows connection, transfer, torrent, queue, and health summaries.
- Archive shows the source-to-verify archive rail and current activity.
- Libraries shows route, kind, health, index, entry count, and capacity.
- Issues shows failures, waits, and the next retry time.

Use `Tab`/`Shift+Tab` or left/right to change pages, `1`–`4` to open a page directly, up/down to
select, `PgUp`/`PgDn` to page, `Home`/`End` to jump, and `q`/`Ctrl+C` to exit.

Color is never the only status cue. Monochrome terminals retain `●`, `!`, `×`, headings, and reverse
selection. Very wide Xshell windows center a readable maximum-width dashboard instead of stretching
cards across the entire screen.

## CLI

Human output uses consistent headings, badges, tables, and next-step hints:

```bash
qb doctor
qb status --once
qb lib list
qb torrent list
```

`--color auto` enables color only on a capable terminal. `--color never` and `NO_COLOR=1` disable
it. Redirected output does not leak ANSI control sequences.

Scripts must use the relevant `--json` option rather than parsing styled tables or help text.
Version 2.0 preserves existing JSON meanings; new fields are additive only.

## Telegram

Telegram uses one operational-card hierarchy: title, instance, status, summary, fields, details,
note, and buttons each have one job. Query buttons never bypass the required-tags boundary.

Readers can only inspect. Proposer changes become durable proposals. Admin approval is still
followed by live revalidation. Dangerous actions use a separate button row and final confirmation
card. Ambiguous, expired, or interrupted outcomes require review and never replay deletion.

## Common display problems

- Only red and green appear: inspect the terminal type. Version 2.0 uses a safe 16-color theme for
  plain `xterm` instead of sending RGB blindly.
- CJK borders are misaligned: select a monospace Xshell font and avoid nonstandard CJK widths.
- The TUI does not open: stdin and stdout must both be TTYs, and `TERM` cannot be `dumb`.
- A pipeline contains color: use `--color never` and verify the 2.0.1 binary is running.
- Telegram cards do not update: inspect TUI Issues, Telegram transport, and the durable update queue.
