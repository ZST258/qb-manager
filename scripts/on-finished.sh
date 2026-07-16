#!/bin/sh
# qB AutoRun on torrent finished. Runs INSIDE container.
# Queues both codec and duplicate checks for host qb-manager.
HASH="$1"
if [ -z "$HASH" ]; then
  echo "usage: on-finished.sh <torrent-hash>" >&2
  exit 1
fi
QUEUE_DIR="/downloads/.qb-manager-queue"
mkdir -p "$QUEUE_DIR" || exit 1
TMP="$QUEUE_DIR/.${HASH}.$$.tmp"
JOB="$QUEUE_DIR/${HASH}.job"
printf '%s\n' "$HASH" > "$TMP" || exit 1
mv -f "$TMP" "$JOB" || exit 1
echo "queued checks for $HASH"
exit 0
