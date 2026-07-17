#!/bin/sh
set -eu

# qB AutoRun on torrent finished. Runs inside the qB container and writes one
# durable, versioned event into a bind-mounted inbox consumed by qb-manager.
HASH=${1:-}
case "$HASH" in
  *[!0-9A-Fa-f]*|'')
    echo "invalid torrent hash" >&2
    exit 2
    ;;
esac
case ${#HASH} in
  40|64) ;;
  *)
    echo "invalid torrent hash length" >&2
    exit 2
    ;;
esac

HASH=$(printf '%s' "$HASH" | tr 'A-F' 'a-f')
QUEUE_DIR=${QB_MANAGER_HOOK_DIR:-/downloads/.qb-manager/inbox}
if [ -z "$QUEUE_DIR" ]; then
  echo "QB_MANAGER_HOOK_DIR is empty" >&2
  exit 2
fi
ACCESS=${QB_MANAGER_HOOK_ACCESS:-private}
case "$ACCESS" in
  private)
    umask 077
    DIR_MODE=700
    FILE_MODE=600
    ;;
  shared_group)
    umask 007
    DIR_MODE=2770
    FILE_MODE=660
    ;;
  *)
    echo "QB_MANAGER_HOOK_ACCESS must be private or shared_group" >&2
    exit 2
    ;;
esac
if [ -L "$QUEUE_DIR" ]; then
  echo "hook inbox must not be a symlink" >&2
  exit 1
fi
if [ ! -d "$QUEUE_DIR" ]; then
  if ! mkdir -p "$QUEUE_DIR"; then
    echo "failed to provision hook inbox" >&2
    exit 1
  fi
fi
if [ -L "$QUEUE_DIR" ] || [ ! -d "$QUEUE_DIR" ]; then
  echo "hook inbox must be a real directory" >&2
  exit 1
fi
# Existing directories are not trusted to have been provisioned with a safe umask. Fail closed
# when this identity cannot enforce the selected private/shared-group mode. Avoid chmod when the
# mode is already correct so a non-owner member of a pre-provisioned shared group remains valid.
CURRENT_MODE=$(stat -c '%a' "$QUEUE_DIR") || {
  echo "failed to inspect hook inbox permissions" >&2
  exit 1
}
if [ "$CURRENT_MODE" != "$DIR_MODE" ]; then
  if ! chmod "$DIR_MODE" "$QUEUE_DIR"; then
    echo "failed to enforce hook inbox permissions" >&2
    exit 1
  fi
fi

CREATED_AT=$(date +%s)
JOB="$QUEUE_DIR/${HASH}.${CREATED_AT}.$$.job"
TMP="$QUEUE_DIR/.${HASH}.${CREATED_AT}.$$.tmp"
trap 'rm -f "$TMP"' EXIT HUP INT TERM
if ! printf '{"version":1,"event":"torrent_finished","hash":"%s","created_at":%s}\n' \
  "$HASH" "$CREATED_AT" >"$TMP"; then
  echo "failed to write hook event" >&2
  exit 1
fi
if ! chmod "$FILE_MODE" "$TMP"; then
  echo "failed to set hook event permissions" >&2
  exit 1
fi
if ! mv "$TMP" "$JOB"; then
  echo "failed to commit hook event" >&2
  exit 1
fi
trap - EXIT HUP INT TERM
echo "queued torrent_finished event"
exit 0
