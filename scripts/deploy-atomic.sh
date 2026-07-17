#!/bin/sh
set -eu
umask 077
export LC_ALL=C

usage() {
  echo "usage: $0 VERSION COMMIT_12 ARCHIVE EXPECTED_SHA256 [CONFIG]" >&2
  exit 2
}

die() {
  echo "$*" >&2
  exit 1
}

if [ "$#" -lt 4 ] || [ "$#" -gt 5 ]; then
  usage
fi
VERSION=$1
COMMIT=$2
ARCHIVE=$3
EXPECTED_SHA256=$4
CONFIG=${5:-/etc/qb-manager/config.yaml}
RELEASES=${QB_MANAGER_RELEASES_DIR:-/opt/qb-manager/releases}
CURRENT=${QB_MANAGER_CURRENT_LINK:-/opt/qb-manager/current}
BACKUP_ROOT=${QB_MANAGER_BACKUP_DIR:-/var/backups/qb-manager}
STATE_DB=${QB_MANAGER_STATE_DB:-/var/lib/qb-manager/state.db}
CATALOG=${QB_MANAGER_CATALOG_FILE:-/var/lib/qb-manager/libraries.yaml}
RUNTIME_SETTINGS=${QB_MANAGER_RUNTIME_SETTINGS:-/var/lib/qb-manager/runtime-settings.yaml}
OBSERVE_CYCLES=${QB_MANAGER_OBSERVE_CYCLES:-2}
POLL_INTERVAL_SECS=${QB_MANAGER_POLL_INTERVAL_SECS:-300}
HOOK_SCRIPT=${QB_MANAGER_HOOK_SCRIPT:-}
SERVICE_USER=qb-manager
SERVICE=qb-manager.service

[ "$(id -u)" -eq 0 ] || die "deploy-atomic.sh must run as root"
printf '%s\n' "$VERSION" | grep -Eq '^1\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?$' ||
  die "version must be a safe 1.x semantic version"
case "$COMMIT" in
  *[!0-9a-f]*|'') die "commit must be lowercase hexadecimal" ;;
esac
case "$EXPECTED_SHA256" in
  *[!0-9a-f]*|'') die "SHA-256 must be lowercase hexadecimal" ;;
esac
case "$OBSERVE_CYCLES:$POLL_INTERVAL_SECS" in
  *[!0-9:]*|:*|*:) die "observe cycles and poll interval must be integers" ;;
esac
[ "${#COMMIT}" -eq 12 ] || die "commit must contain exactly 12 hexadecimal characters"
[ "${#EXPECTED_SHA256}" -eq 64 ] || die "SHA-256 must contain exactly 64 hexadecimal characters"
[ "$OBSERVE_CYCLES" -ge 2 ] || die "at least two observe maintenance cycles are required"
[ "$POLL_INTERVAL_SECS" -ge 300 ] || die "observe maintenance cycles must be at least 300 seconds"

for path in "$CONFIG" "$RELEASES" "$CURRENT" "$BACKUP_ROOT" "$STATE_DB" "$CATALOG" "$RUNTIME_SETTINGS"; do
  case "$path" in
    /*) ;;
    *) die "deployment paths must be absolute: $path" ;;
  esac
done
if [ ! -f "$ARCHIVE" ] || [ -L "$ARCHIVE" ]; then
  die "archive must be a regular non-symlink file"
fi
if [ ! -f "$CONFIG" ] || [ -L "$CONFIG" ]; then
  die "config must be a regular non-symlink file"
fi
id "$SERVICE_USER" >/dev/null 2>&1 || die "service user does not exist: $SERVICE_USER"
for program in awk cp file find grep mv readlink runuser sha256sum sqlite3 sync systemctl tar; do
  command -v "$program" >/dev/null 2>&1 || die "required deployment command is missing: $program"
done

RUNNING_BINARY=${QB_MANAGER_RUNNING_BINARY:-}
if [ -z "$RUNNING_BINARY" ]; then
  RUNNING_BINARY=$(command -v qb-manager || true)
fi
if [ -z "$RUNNING_BINARY" ] || [ ! -x "$RUNNING_BINARY" ]; then
  die "the installed qb-manager binary is unavailable"
fi
systemctl is-active --quiet "$SERVICE" || die "$SERVICE must be active before an atomic upgrade"

FINAL="$RELEASES/$VERSION-$COMMIT"
if [ -e "$FINAL" ] || [ -L "$FINAL" ]; then
  die "release directory already exists: $FINAL"
fi

ACTUAL_SHA256=$(sha256sum "$ARCHIVE" | awk '{print $1}')
[ "$ACTUAL_SHA256" = "$EXPECTED_SHA256" ] || die "artifact SHA-256 mismatch"
if [ -n "${QB_MANAGER_ATTEST_REPOSITORY:-}" ]; then
  command -v gh >/dev/null 2>&1 || die "gh is required for attestation verification"
  gh attestation verify "$ARCHIVE" --repo "$QB_MANAGER_ATTEST_REPOSITORY"
fi

# The current binary may predate the additive `quiescent` JSON field. It must still be reachable
# so safety can be changed before the release candidate performs the authoritative read-only check.
runuser -u "$SERVICE_USER" -- "$RUNNING_BINARY" --config "$CONFIG" status --json >/dev/null
runuser -u "$SERVICE_USER" -- "$RUNNING_BINARY" --config "$CONFIG" set safety.mode observe
observed=false
attempts=0
while [ "$attempts" -lt 30 ]; do
  STATUS=$(runuser -u "$SERVICE_USER" -- "$RUNNING_BINARY" --config "$CONFIG" status --json)
  if printf '%s\n' "$STATUS" | grep -Eq '"mode"[[:space:]]*:[[:space:]]*"observe"'; then
    observed=true
    break
  fi
  attempts=$((attempts + 1))
  sleep 1
done
[ "$observed" = true ] || die "observe transition was not confirmed"

install -d -m 0755 -o root -g root "$RELEASES"
install -d -m 0700 -o root -g root "$BACKUP_ROOT"
STAGE=$(mktemp -d "$RELEASES/.stage.$VERSION.$COMMIT.XXXXXX")
NEXT_LINK="$CURRENT.next.$$"
OLD_TARGET=
OLD_RESOLVED=
BACKUP=
SWITCHED=false
SERVICE_STOPPED=false
SUCCESS=false
HAD_QB_MANAGER=false
HAD_QB=false

restore_previous() {
  if [ -n "$OLD_TARGET" ]; then
    ln -s "$OLD_TARGET" "$NEXT_LINK"
    mv -Tf "$NEXT_LINK" "$CURRENT"
  else
    rm -f "$CURRENT"
  fi
  sync -f "$(dirname "$CURRENT")"

  for command_name in qb-manager qb; do
    command_path="/usr/local/bin/$command_name"
    command_backup="$BACKUP$command_path"
    command_restore="$command_path.rollback.$$"
    had_command=false
    if [ "$command_name" = qb-manager ]; then
      had_command=$HAD_QB_MANAGER
    else
      had_command=$HAD_QB
    fi
    rm -f "$command_restore"
    if [ "$had_command" = true ]; then
      cp -a "$command_backup" "$command_restore"
      mv -Tf "$command_restore" "$command_path"
    else
      rm -f "$command_path"
    fi
  done
  sync -f /usr/local/bin
}

cleanup() {
  status=$?
  trap - 0 HUP INT TERM
  rm -f "$NEXT_LINK"
  rm -f "/usr/local/bin/qb-manager.next.$$" "/usr/local/bin/qb.next.$$"
  if [ "$SUCCESS" = false ] && [ "$SWITCHED" = true ]; then
    systemctl stop "$SERVICE" >/dev/null 2>&1 || true
    SERVICE_STOPPED=true
    if restore_previous; then
      SWITCHED=false
    else
      echo "automatic rollback could not restore the previous command links; service remains stopped" >&2
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$SERVICE_STOPPED" = true ] && [ "$SWITCHED" = false ]; then
    if systemctl start "$SERVICE" >/dev/null 2>&1; then
      SERVICE_STOPPED=false
    else
      echo "previous qb-manager service could not be restarted" >&2
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$SWITCHED" = false ]; then
    rm -rf "$STAGE"
  fi
  exit "$status"
}
trap cleanup 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

ARCHIVE_LIST="$STAGE/.archive-list"
ARCHIVE_TYPES="$STAGE/.archive-types"
tar -tzf "$ARCHIVE" >"$ARCHIVE_LIST"
awk -F/ '
  /^\// || /(^|\/)\.\.($|\/)/ { bad=1 }
  NF > 0 && $1 != "" { if (root == "") root=$1; else if ($1 != root) bad=1 }
  END { exit bad || root == "" }
' "$ARCHIVE_LIST" || die "archive contains an unsafe path or multiple top-level roots"
tar -tvzf "$ARCHIVE" >"$ARCHIVE_TYPES"
awk 'substr($1, 1, 1) != "-" && substr($1, 1, 1) != "d" { bad=1 } END { exit bad }' \
  "$ARCHIVE_TYPES" || die "archive may contain only regular files and directories"
rm -f "$ARCHIVE_LIST" "$ARCHIVE_TYPES"
tar -xzf "$ARCHIVE" -C "$STAGE" --strip-components=1 --no-same-owner --no-same-permissions
if find "$STAGE" -type l -print -quit | grep -q .; then
  die "staged archive contains a symbolic link"
fi
if [ ! -f "$STAGE/qb-manager" ] || [ -L "$STAGE/qb-manager" ] || [ ! -x "$STAGE/qb-manager" ]; then
  die "staged archive has no regular executable qb-manager"
fi

VERSION_OUTPUT=$("$STAGE/qb-manager" --version)
FIRST_LINE=$(printf '%s\n' "$VERSION_OUTPUT" | sed -n '1p')
[ "$FIRST_LINE" = "qb-manager $VERSION" ] || die "staged version mismatch: $FIRST_LINE"
printf '%s\n' "$VERSION_OUTPUT" | grep -Fx "commit $COMMIT" >/dev/null || die "staged commit mismatch"
printf '%s\n' "$VERSION_OUTPUT" | grep -Fx 'target x86_64-unknown-linux-gnu' >/dev/null ||
  die "staged binary metadata is not the Linux x86_64 GNU target"
file "$STAGE/qb-manager" | grep -Eq 'ELF 64-bit.*x86-64.*GNU/Linux' ||
  die "staged binary is not Linux x86_64 GNU ELF"

runuser -u "$SERVICE_USER" -- "$STAGE/qb-manager" --config "$CONFIG" run --once --dry-run
STATUS=$(runuser -u "$SERVICE_USER" -- "$STAGE/qb-manager" --config "$CONFIG" status --json)
printf '%s\n' "$STATUS" | grep -Eq '"mode"[[:space:]]*:[[:space:]]*"observe"' ||
  die "staged binary does not see observe mode"
printf '%s\n' "$STATUS" | grep -Eq '"quiescent"[[:space:]]*:[[:space:]]*true' ||
  die "deployment blocked: staged binary reports non-quiescent state"

# Persist every staged file and directory before replacing a live command path.
find "$STAGE" -type f -exec sync -f {} \;
find "$STAGE" -depth -type d -exec sync -f {} \;
sync -f "$RELEASES"

if [ -L "$CURRENT" ]; then
  OLD_TARGET=$(readlink "$CURRENT")
  OLD_RESOLVED=$(readlink -f "$CURRENT")
  [ -d "$OLD_RESOLVED" ] || die "current release symlink is broken: $CURRENT"
elif [ -e "$CURRENT" ]; then
  die "current path exists but is not a symlink: $CURRENT"
fi
[ ! -e /usr/local/bin/qb-manager ] && [ ! -L /usr/local/bin/qb-manager ] || HAD_QB_MANAGER=true
[ ! -e /usr/local/bin/qb ] && [ ! -L /usr/local/bin/qb ] || HAD_QB=true

systemctl stop "$SERVICE"
SERVICE_STOPPED=true
if systemctl is-active --quiet "$SERVICE"; then
  die "$SERVICE did not stop"
fi

STAMP=$(date -u +%Y%m%dT%H%M%SZ)
BACKUP=$(mktemp -d "$BACKUP_ROOT/$STAMP-$VERSION-$COMMIT.XXXXXX")
chmod 0700 "$BACKUP"
if [ ! -f "$STATE_DB" ] || [ -L "$STATE_DB" ]; then
  die "state database must be a regular non-symlink file: $STATE_DB"
fi
sqlite3 "$STATE_DB" 'PRAGMA wal_checkpoint(TRUNCATE);'
[ "$(sqlite3 "$STATE_DB" 'PRAGMA integrity_check;')" = ok ] || die "SQLite integrity check failed"
sqlite3 "$STATE_DB" ".backup '$BACKUP/state.db'"

for path in \
  /etc/qb-manager \
  "$CONFIG" \
  "$CATALOG" \
  "$RUNTIME_SETTINGS" \
  /etc/systemd/system/qb-manager.service \
  /etc/systemd/system/qb-manager.service.d \
  /usr/lib/systemd/system/qb-manager.service \
  /usr/local/bin/qb-manager \
  /usr/local/bin/qb; do
  if [ -e "$path" ] || [ -L "$path" ]; then
    relative=${path#/}
    (cd / && cp -a --parents "$relative" "$BACKUP")
  fi
done
if [ -n "$OLD_RESOLVED" ] && [ -f "$OLD_RESOLVED/qb-manager" ]; then
  install -D -m 0755 "$OLD_RESOLVED/qb-manager" "$BACKUP/previous-release/qb-manager"
fi
if [ -n "$HOOK_SCRIPT" ] && { [ -e "$HOOK_SCRIPT" ] || [ -L "$HOOK_SCRIPT" ]; }; then
  relative=${HOOK_SCRIPT#/}
  (cd / && cp -a --parents "$relative" "$BACKUP")
fi
: >"$BACKUP/permissions.txt"
for path in /etc/qb-manager /var/lib/qb-manager /opt/qb-manager; do
  [ ! -e "$path" ] || find "$path" -maxdepth 3 \
    -printf '%m %u %g %y %p -> %l\n' >>"$BACKUP/permissions.txt"
done
sync -f "$BACKUP/state.db"
sync -f "$BACKUP/permissions.txt"
sync -f "$BACKUP"
sync -f "$BACKUP_ROOT"

mv "$STAGE" "$FINAL"
STAGE=$FINAL
sync -f "$RELEASES"
ln -s "$FINAL" "$NEXT_LINK"
mv -Tf "$NEXT_LINK" "$CURRENT"
SWITCHED=true
sync -f "$(dirname "$CURRENT")"

for command_name in qb-manager qb; do
  command_link="/usr/local/bin/$command_name"
  command_next="$command_link.next.$$"
  ln -s "$CURRENT/qb-manager" "$command_next"
  mv -Tf "$command_next" "$command_link"
done
sync -f /usr/local/bin

systemctl daemon-reload
systemctl start "$SERVICE"
SERVICE_STOPPED=false
runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" doctor
runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" lib check
runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" run --once --dry-run

cycle=0
while [ "$cycle" -lt "$OBSERVE_CYCLES" ]; do
  sleep "$POLL_INTERVAL_SECS"
  STATUS=$(runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" status --json)
  printf '%s\n' "$STATUS" | grep -Eq '"mode"[[:space:]]*:[[:space:]]*"observe"' ||
    die "safety mode left observe during the maintenance-cycle gate"
  printf '%s\n' "$STATUS" | grep -Eq '"quiescent"[[:space:]]*:[[:space:]]*true' ||
    die "qb-manager became non-quiescent during the maintenance-cycle gate"
  cycle=$((cycle + 1))
done

MANIFEST="$FINAL/deployment-manifest.txt"
{
  echo "version=$VERSION"
  echo "commit=$COMMIT"
  echo "target=x86_64-unknown-linux-gnu"
  echo "sha256=$ACTUAL_SHA256"
  echo "artifact=$ARCHIVE"
  echo "deployed_at=$STAMP"
  echo "current=$CURRENT"
  echo "previous=$OLD_TARGET"
  echo "backup=$BACKUP"
  echo "service=$SERVICE"
  echo "observe_cycles=$OBSERVE_CYCLES"
  echo "observe_interval_secs=$POLL_INTERVAL_SECS"
} >"$MANIFEST"
chmod 0600 "$MANIFEST"
sync -f "$MANIFEST"
sync -f "$FINAL"
sync -f "$RELEASES"
SUCCESS=true
trap - 0 HUP INT TERM
echo "deployed $VERSION ($COMMIT) in observe mode; the 24-hour active soak remains a manual gate"
