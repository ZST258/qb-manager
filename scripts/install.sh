#!/bin/sh
set -eu
umask 077

if [ "$(id -u)" -ne 0 ]; then
  echo "install.sh must run as root" >&2
  exit 1
fi

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
SOURCE_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd)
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

if ! getent group qb-manager >/dev/null 2>&1; then
  groupadd --system qb-manager
fi
if ! id qb-manager >/dev/null 2>&1; then
  useradd --system --gid qb-manager --home-dir /var/lib/qb-manager \
    --shell /usr/sbin/nologin qb-manager
fi

install -D -m 0755 "$BINARY" /usr/local/bin/qb-manager
ln -sfn /usr/local/bin/qb-manager /usr/local/bin/qb
install -d -m 0750 -o qb-manager -g qb-manager /var/lib/qb-manager /var/log/qb-manager
install -d -m 0750 -o root -g qb-manager /etc/qb-manager /etc/qb-manager/credentials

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

if [ ! -e /var/lib/qb-manager/libraries.yaml ] && \
  { [ "$created_config" = true ] || grep -Eq '^config_version:[[:space:]]*2([[:space:]]|$)' /etc/qb-manager/config.yaml; }; then
  install -m 0600 -o qb-manager -g qb-manager "$SOURCE_ROOT/libraries.example.yaml" \
    /var/lib/qb-manager/libraries.yaml
  echo "created /var/lib/qb-manager/libraries.yaml"
elif [ ! -e /var/lib/qb-manager/libraries.yaml ]; then
  echo "kept catalog absent for v1 migration; run 'qb lib migrate --dry-run'"
else
  echo "kept existing /var/lib/qb-manager/libraries.yaml"
fi
for catalog_file in \
  /var/lib/qb-manager/libraries.yaml \
  /var/lib/qb-manager/libraries.yaml.lock
do
  if [ -e "$catalog_file" ]; then
    chown qb-manager:qb-manager "$catalog_file"
    chmod 0600 "$catalog_file"
  fi
done

install -m 0644 "$SOURCE_ROOT/deploy/qb-manager.service" \
  /etc/systemd/system/qb-manager.service
if command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload
fi

echo "installed qb-manager and qb"
echo "next: configure credentials, paths, and service-user mount permissions"
echo "then: sudo -u qb-manager qb --config /etc/qb-manager/config.yaml doctor"
echo "the service was not enabled or started automatically"
