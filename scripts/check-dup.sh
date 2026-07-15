#!/bin/sh
# Runs INSIDE qbittorrent container. Host qb-manager cannot be executed here.
# Queue hash for host-side qb-manager (watches /opt/qbittorrent/downloads/.dup-check-queue).
HASH="$1"
QUEUE="/downloads/.dup-check-queue"
if [ -z "$HASH" ]; then
  echo "usage: check-dup.sh <torrent-hash>" >&2
  exit 1
fi
echo "$HASH" >> "$QUEUE" 2>/dev/null || {
  echo "failed to write queue $QUEUE" >&2
  exit 1
}
echo "queued dup check for $HASH"
exit 0
