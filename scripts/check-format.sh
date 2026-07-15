#!/bin/sh
# Runs INSIDE qbittorrent container. Host qb-manager cannot be executed here.
# Queue hash for host-side qb-manager (watches /opt/qbittorrent/downloads/.codec-check-queue).
HASH="$1"
QUEUE="/downloads/.codec-check-queue"
if [ -z "$HASH" ]; then
  echo "usage: check-format.sh <torrent-hash>" >&2
  exit 1
fi
# append atomically-ish
echo "$HASH" >> "$QUEUE" 2>/dev/null || {
  echo "failed to write queue $QUEUE" >&2
  exit 1
}
echo "queued codec check for $HASH"
exit 0
