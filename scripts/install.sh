#!/bin/sh
set -eu
umask 077

if [ "$(id -u)" -ne 0 ]; then
  echo "install.sh must run as root" >&2
  exit 1
fi

die() {
  echo "$*" >&2
  exit 1
}

require_real_dir_or_absent() {
  if [ -L "$1" ]; then
    die "refusing symlinked installation directory: $1"
  fi
  if [ -e "$1" ] && [ ! -d "$1" ]; then
    die "installation directory path is not a directory: $1"
  fi
}

require_regular_or_absent() {
  if [ -L "$1" ]; then
    die "refusing symlinked installation file: $1"
  fi
  if [ -e "$1" ] && [ ! -f "$1" ]; then
    die "installation file path is not a regular file: $1"
  fi
}

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
SOURCE_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd)
QB_WRAPPER=$SOURCE_ROOT/scripts/qb-wrapper.sh
if [ ! -f "$QB_WRAPPER" ] || [ -L "$QB_WRAPPER" ]; then
  die "qb command wrapper is missing or not a regular file: $QB_WRAPPER"
fi
/bin/sh -n "$QB_WRAPPER" || die "qb command wrapper has invalid shell syntax"
if [ "$#" -gt 0 ]; then
  BINARY=$1
elif [ -x "$SOURCE_ROOT/qb-manager" ]; then
  BINARY=$SOURCE_ROOT/qb-manager
else
  BINARY=$SOURCE_ROOT/target/release/qb-manager
fi

if [ ! -x "$BINARY" ]; then
  echo "binary is missing or not executable: $BINARY" >&2
  echo "build with 'cargo build --release' or pass a release binary path" >&2
  exit 1
fi

NEW_VERSION=$("$BINARY" --version | sed -n '1s/^qb-manager //p')
printf '%s\n' "$NEW_VERSION" | grep -Eq \
  '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?$' ||
  die "cannot determine candidate qb-manager semantic version"
NEW_MAJOR=${NEW_VERSION%%.*}
if [ -x /usr/local/bin/qb-manager ] && [ ! -L /usr/local/bin/qb-manager ]; then
  OLD_VERSION=$(/usr/local/bin/qb-manager --version | sed -n '1s/^qb-manager //p')
  OLD_MAJOR=${OLD_VERSION%%.*}
  if [ -z "$OLD_VERSION" ] || [ "$OLD_MAJOR" != "$NEW_MAJOR" ]; then
    die "cross-major upgrade requires scripts/deploy-atomic.sh; install.sh will not migrate or overwrite live state"
  fi
  if command -v systemctl >/dev/null 2>&1 && systemctl is-active --quiet qb-manager.service; then
    die "stop qb-manager before an in-place same-major install"
  fi
fi
if [ "$NEW_MAJOR" -ge 2 ] && [ -f /var/lib/qb-manager/libraries.yaml ] && \
  grep -Eq '^catalog_version:[[:space:]]*1([[:space:]]|$)' /var/lib/qb-manager/libraries.yaml; then
  die "catalog v1 requires the backed-up, quiescent migrate-catalog flow in scripts/deploy-atomic.sh"
fi

# This script runs as root. Refuse attacker-controlled symlinks before install/chown/chmod can
# follow them into unrelated system files. Existing regular files remain supported for upgrades.
for directory in \
  /etc/qb-manager \
  /etc/qb-manager/credentials \
  /etc/qb-manager/rclone \
  /var/lib/qb-manager \
  /var/log/qb-manager
do
  require_real_dir_or_absent "$directory"
done
for file in \
  /usr/local/bin/qb-manager \
  /etc/qb-manager/config.yaml \
  /var/lib/qb-manager/libraries.yaml \
  /var/lib/qb-manager/libraries.yaml.lock \
  /etc/systemd/system/qb-manager.service
do
  require_regular_or_absent "$file"
done
if [ -e /usr/local/bin/qb ] || [ -L /usr/local/bin/qb ]; then
  [ "$(find /usr/local/bin/qb -maxdepth 0 -user root -print)" = /usr/local/bin/qb ] ||
    die "refusing to replace qb command not owned by root: /usr/local/bin/qb"
  if [ -L /usr/local/bin/qb ]; then
    QB_LINK_TARGET=$(readlink /usr/local/bin/qb) || die "cannot read existing qb command link"
    case "$QB_LINK_TARGET" in
      /usr/local/bin/qb-manager|qb-manager) ;;
      *) die "refusing qb command link with an unknown target: $QB_LINK_TARGET" ;;
    esac
  elif [ ! -f /usr/local/bin/qb ]; then
    die "refusing to replace non-regular qb command: /usr/local/bin/qb"
  elif ! cmp -s "$QB_WRAPPER" /usr/local/bin/qb; then
    die "refusing to replace an unknown regular qb command: /usr/local/bin/qb"
  fi
fi

if ! getent group qb-manager >/dev/null 2>&1; then
  groupadd --system qb-manager
fi
if ! id qb-manager >/dev/null 2>&1; then
  useradd --system --gid qb-manager --home-dir /var/lib/qb-manager \
    --shell /usr/sbin/nologin qb-manager
fi

install -D -m 0755 "$BINARY" /usr/local/bin/qb-manager
QB_COMMAND_TEMP=
cleanup_qb_command_temp() {
  [ -z "$QB_COMMAND_TEMP" ] || rm -f -- "$QB_COMMAND_TEMP"
}
trap cleanup_qb_command_temp 0
QB_COMMAND_TEMP=$(mktemp /usr/local/bin/.qb-wrapper.XXXXXX)
install -m 0755 "$QB_WRAPPER" "$QB_COMMAND_TEMP"
cmp -s "$QB_WRAPPER" "$QB_COMMAND_TEMP" || die "installed qb command wrapper verification failed"
mv -Tf "$QB_COMMAND_TEMP" /usr/local/bin/qb
QB_COMMAND_TEMP=
trap - 0

# Keep a newly created state directory root-owned until its initial catalog is in place. This
# prevents the service identity from swapping a catalog path while this root installer writes or
# changes metadata. Existing state directories and catalogs are upgrade data and are never
# chowned/chmodded by the installer.
state_dir_created=false
if [ ! -d /var/lib/qb-manager ]; then
  install -d -m 0750 -o root -g qb-manager /var/lib/qb-manager
  state_dir_created=true
fi
install -d -m 0750 -o qb-manager -g qb-manager /var/log/qb-manager
install -d -m 0750 -o root -g qb-manager /etc/qb-manager /etc/qb-manager/credentials
install -d -m 0700 -o qb-manager -g qb-manager /etc/qb-manager/rclone

created_config=false
if [ ! -e /etc/qb-manager/config.yaml ]; then
  install -m 0640 -o root -g qb-manager "$SOURCE_ROOT/config.example.yaml" \
    /etc/qb-manager/config.yaml
  created_config=true
  echo "created /etc/qb-manager/config.yaml"
else
  echo "kept existing /etc/qb-manager/config.yaml"
fi
chown root:qb-manager /etc/qb-manager/config.yaml
chmod 0640 /etc/qb-manager/config.yaml

if [ "$state_dir_created" = true ] && \
  [ ! -e /var/lib/qb-manager/libraries.yaml ] && \
  { [ "$created_config" = true ] || grep -Eq '^config_version:[[:space:]]*2([[:space:]]|$)' /etc/qb-manager/config.yaml; }; then
  install -m 0600 -o qb-manager -g qb-manager "$SOURCE_ROOT/libraries.example.yaml" \
    /var/lib/qb-manager/libraries.yaml
  echo "created /var/lib/qb-manager/libraries.yaml"
elif [ ! -e /var/lib/qb-manager/libraries.yaml ] && \
  grep -Eq '^config_version:[[:space:]]*2([[:space:]]|$)' /etc/qb-manager/config.yaml; then
  echo "kept catalog absent in existing state directory; create a reviewed catalog-v2 0600 file"
elif [ ! -e /var/lib/qb-manager/libraries.yaml ]; then
  echo "kept catalog absent for config-v1 migration; run 'qb lib migrate --dry-run' with the old binary"
else
  echo "kept existing /var/lib/qb-manager/libraries.yaml"
fi
if [ "$state_dir_created" = true ]; then
  chown qb-manager:qb-manager /var/lib/qb-manager
  chmod 0750 /var/lib/qb-manager
fi

install -m 0644 "$SOURCE_ROOT/deploy/qb-manager.service" \
  /etc/systemd/system/qb-manager.service
if command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload
fi

echo "installed qb-manager and qb"
echo "next: configure credentials, paths, external archive workspaces, and service-user permissions"
echo "then: sudo qb --config /etc/qb-manager/config.yaml doctor"
echo "the qb wrapper runs ordinary root-invoked commands as qb-manager; uninstall remains root"
echo "the service was not enabled or started automatically"
