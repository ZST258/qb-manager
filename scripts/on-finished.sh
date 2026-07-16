#!/bin/sh
set -eu
umask 077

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
if ! mkdir -p "$QUEUE_DIR"; then
  echo "failed to create hook inbox" >&2
  exit 1
fi
chmod 700 "$QUEUE_DIR" 2>/dev/null || true

CREATED_AT=$(date +%s)
JOB="$QUEUE_DIR/${HASH}.${CREATED_AT}.$$.job"
TMP="$QUEUE_DIR/.${HASH}.${CREATED_AT}.$$.tmp"
trap 'rm -f "$TMP"' EXIT HUP INT TERM
if ! printf '{"version":1,"event":"torrent_finished","hash":"%s","created_at":%s}\n' \
  "$HASH" "$CREATED_AT" >"$TMP"; then
  echo "failed to write hook event" >&2
  exit 1
fi
if ! mv "$TMP" "$JOB"; then
  echo "failed to commit hook event" >&2
  exit 1
fi
trap - EXIT HUP INT TERM
echo "queued torrent_finished event"
exit 0
