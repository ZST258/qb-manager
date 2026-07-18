#!/bin/sh
set -eu
set -f
umask 077
export LC_ALL=C

usage() {
  echo "usage: $0 VERSION COMMIT_12 ARCHIVE EXPECTED_SHA256 [CONFIG]" >&2
  echo "catalog v1 -> v2: set QB_MANAGER_CATALOG_WORKSPACES and optional" >&2
  echo "QB_MANAGER_CATALOG_DISABLE_ARCHIVE; legacy QB_MANAGER_CATALOG_REMOTE_WORKSPACES is accepted" >&2
  exit 2
}

die() {
  echo "$*" >&2
  exit 1
}

config_scalar() {
  section=$1
  key=$2
  # Keep the awk program literal; only -v values are supplied by the shell.
  # shellcheck disable=SC2016
  runuser -u "$SERVICE_USER" -- awk -v wanted_section="$section" -v wanted_key="$key" '
    /^[^[:space:]#][^:]*:[[:space:]]*($|#)/ {
      current=$1
      sub(/:$/, "", current)
      next
    }
    current == wanted_section && $0 ~ "^[[:space:]]+" wanted_key ":[[:space:]]*" {
      value=$0
      sub("^[[:space:]]+" wanted_key ":[[:space:]]*", "", value)
      sub(/[[:space:]]+#.*$/, "", value)
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", value)
      if ((substr(value,1,1) == "\"" && substr(value,length(value),1) == "\"") ||
          (substr(value,1,1) == sprintf("%c",39) && substr(value,length(value),1) == sprintf("%c",39))) {
        value=substr(value,2,length(value)-2)
      }
      print value
      count++
    }
    END { if (count != 1) exit 1 }
  ' "$CONFIG"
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
OBSERVE_SETTLE_SECS=${QB_MANAGER_OBSERVE_SETTLE_SECS:-20}
HOOK_SCRIPT=${QB_MANAGER_HOOK_SCRIPT:-}
# Whitespace-separated CLI mappings. Values must not contain whitespace or shell glob characters.
# Example: QB_MANAGER_CATALOG_WORKSPACES='local-main=/srv/archive/local-main'
CATALOG_WORKSPACES=${QB_MANAGER_CATALOG_WORKSPACES:-}
CATALOG_REMOTE_WORKSPACES=${QB_MANAGER_CATALOG_REMOTE_WORKSPACES:-}
CATALOG_DISABLE_ARCHIVE=${QB_MANAGER_CATALOG_DISABLE_ARCHIVE:-}
SERVICE_USER=qb-manager
SERVICE_GROUP=qb-manager
SERVICE=qb-manager.service
SYSTEM_UNIT_OWNER=root
SYSTEM_UNIT_GROUP=root
SYSTEM_UNIT=/etc/systemd/system/qb-manager.service
VENDOR_UNIT=/usr/lib/systemd/system/qb-manager.service
VENDOR_UNIT_COMPAT=/lib/systemd/system/qb-manager.service
RCLONE_CONFIG_DIR=/etc/qb-manager/rclone
INGRESS_GATE=/etc/qb-manager/.deployment-ingress-gate.yaml
SYSTEMD_DROPIN_DIR=/etc/systemd/system/qb-manager.service.d
START_INHIBITOR=$SYSTEMD_DROPIN_DIR/99-qb-manager-deployment-inhibit.conf
START_ALLOW=/etc/qb-manager/.deployment-service-start-allowed

[ "$(id -u)" -eq 0 ] || die "deploy-atomic.sh must run as root"
printf '%s\n' "$VERSION" | grep -Eq '^[12]\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?$' ||
  die "version must be a safe 1.x or 2.x semantic version"
TARGET_MAJOR=${VERSION%%.*}
case "$COMMIT" in
  *[!0-9a-f]*|'') die "commit must be lowercase hexadecimal" ;;
esac
case "$EXPECTED_SHA256" in
  *[!0-9a-f]*|'') die "SHA-256 must be lowercase hexadecimal" ;;
esac
for value in "$OBSERVE_CYCLES" "$POLL_INTERVAL_SECS" "$OBSERVE_SETTLE_SECS"; do
  case "$value" in
    *[!0-9]*|'') die "observe cycles and intervals must be integers" ;;
  esac
done
[ "${#COMMIT}" -eq 12 ] || die "commit must contain exactly 12 hexadecimal characters"
[ "${#EXPECTED_SHA256}" -eq 64 ] || die "SHA-256 must contain exactly 64 hexadecimal characters"
[ "$OBSERVE_CYCLES" -ge 2 ] || die "at least two observe maintenance cycles are required"
[ "$POLL_INTERVAL_SECS" -ge 300 ] || die "observe maintenance cycles must be at least 300 seconds"
[ "$OBSERVE_SETTLE_SECS" -ge 1 ] || die "observe settle interval must be at least one second"

for path in "$CONFIG" "$RELEASES" "$CURRENT" "$BACKUP_ROOT" "$STATE_DB" "$CATALOG" "$RUNTIME_SETTINGS"; do
  case "$path" in
    /*) ;;
    *) die "deployment paths must be absolute: $path" ;;
  esac
done
if [ ! -f "$ARCHIVE" ] || [ -L "$ARCHIVE" ]; then
  die "archive must be a regular non-symlink file"
fi
id "$SERVICE_USER" >/dev/null 2>&1 || die "service user does not exist: $SERVICE_USER"
for program in awk chmod chown cmp cp date dirname file find grep install ln mktemp mv readlink rm rmdir runuser sed sha256sum sleep sqlite3 sync systemctl systemd-analyze tar; do
  command -v "$program" >/dev/null 2>&1 || die "required deployment command is missing: $program"
done
if [ ! -f "$CONFIG" ] || [ -L "$CONFIG" ]; then
  die "config must be a regular non-symlink file"
fi
if [ ! -f "$CATALOG" ] || [ -L "$CATALOG" ]; then
  die "catalog must be a regular non-symlink file"
fi
[ "$(find /etc/qb-manager -maxdepth 0 -type d -user root ! -perm /022 -print)" = /etc/qb-manager ] ||
  die "/etc/qb-manager must be a real root-owned directory not writable by group or others"
if [ -e "$INGRESS_GATE" ] || [ -L "$INGRESS_GATE" ]; then
  die "stale deployment ingress gate exists; inspect and remove it before retrying: $INGRESS_GATE"
fi
for path in "$START_INHIBITOR" "$START_ALLOW"; do
  if [ -e "$path" ] || [ -L "$path" ]; then
    die "stale deployment start inhibitor state exists; inspect and remove it before retrying: $path"
  fi
done
CONFIG_STATE_DB=$(config_scalar runtime state_db) ||
  die "config must contain exactly one simple runtime.state_db scalar"
CONFIG_CATALOG=$(config_scalar libraries catalog_file) ||
  die "config must contain exactly one simple libraries.catalog_file scalar"
[ "$CONFIG_STATE_DB" = "$STATE_DB" ] ||
  die "QB_MANAGER_STATE_DB does not match config runtime.state_db ($CONFIG_STATE_DB)"
[ "$CONFIG_CATALOG" = "$CATALOG" ] ||
  die "QB_MANAGER_CATALOG_FILE does not match config libraries.catalog_file ($CONFIG_CATALOG)"
STATE_PARENT=${STATE_DB%/*}
[ -n "$STATE_PARENT" ] || STATE_PARENT=/
if [ "$STATE_PARENT" = / ]; then
  EXPECTED_RUNTIME_SETTINGS=/runtime-settings.yaml
else
  EXPECTED_RUNTIME_SETTINGS="$STATE_PARENT/runtime-settings.yaml"
fi
[ "$RUNTIME_SETTINGS" = "$EXPECTED_RUNTIME_SETTINGS" ] ||
  die "QB_MANAGER_RUNTIME_SETTINGS must match the settings file beside runtime.state_db ($EXPECTED_RUNTIME_SETTINGS)"

RUNNING_BINARY=${QB_MANAGER_RUNNING_BINARY:-}
if [ -z "$RUNNING_BINARY" ]; then
  RUNNING_BINARY=$(command -v qb-manager || true)
fi
if [ -z "$RUNNING_BINARY" ] || [ ! -x "$RUNNING_BINARY" ]; then
  die "the installed qb-manager binary is unavailable"
fi
systemctl is-active --quiet "$SERVICE" || die "$SERVICE must be active before an atomic upgrade"
OLD_UNIT_FRAGMENT=$(systemctl show "$SERVICE" -p FragmentPath --value)
HAD_SYSTEM_UNIT=false
[ "$(find /etc/systemd/system -maxdepth 0 -type d -user root ! -perm /022 -print)" = \
  /etc/systemd/system ] ||
  die "/etc/systemd/system must be a real root-owned directory not writable by group or others"
if [ -e "$SYSTEMD_DROPIN_DIR" ] || [ -L "$SYSTEMD_DROPIN_DIR" ]; then
  [ "$(find "$SYSTEMD_DROPIN_DIR" -maxdepth 0 -type d -user root ! -perm /022 -print)" = \
    "$SYSTEMD_DROPIN_DIR" ] ||
    die "$SYSTEMD_DROPIN_DIR must be a real root-owned directory not writable by group or others"
  UNTRUSTED_DROPIN=$(find "$SYSTEMD_DROPIN_DIR" -mindepth 1 -maxdepth 1 \
    \( ! -type f -o ! -user root -o -perm /022 \) -print -quit)
  [ -z "$UNTRUSTED_DROPIN" ] ||
    die "systemd drop-ins must be root-owned, non-writable regular files: $UNTRUSTED_DROPIN"
fi
case "$OLD_UNIT_FRAGMENT" in
  "$SYSTEM_UNIT")
    if [ "$(find "$SYSTEM_UNIT" -maxdepth 0 -type f -user root ! -perm /022 -print)" != "$SYSTEM_UNIT" ] ||
      [ -L "$SYSTEM_UNIT" ]; then
      die "loaded system unit must be a root-owned, non-writable regular file: $SYSTEM_UNIT"
    fi
    HAD_SYSTEM_UNIT=true
    ;;
  "$VENDOR_UNIT"|"$VENDOR_UNIT_COMPAT")
    if [ -e "$SYSTEM_UNIT" ] || [ -L "$SYSTEM_UNIT" ]; then
      die "loaded vendor unit conflicts with an existing system unit: $SYSTEM_UNIT"
    fi
    OLD_UNIT_PARENT=$(dirname "$OLD_UNIT_FRAGMENT")
    if [ "$(find "$OLD_UNIT_PARENT" -maxdepth 0 -type d -user root ! -perm /022 -print)" != "$OLD_UNIT_PARENT" ]; then
      die "loaded vendor unit directory must be root-owned and not writable by group or others: $OLD_UNIT_PARENT"
    fi
    if [ "$(find "$OLD_UNIT_FRAGMENT" -maxdepth 0 -type f -user root ! -perm /022 -print)" != "$OLD_UNIT_FRAGMENT" ] ||
      [ -L "$OLD_UNIT_FRAGMENT" ]; then
      die "loaded vendor unit must be a root-owned, non-writable regular file: $OLD_UNIT_FRAGMENT"
    fi
    ;;
  *) die "unsupported loaded unit source for rollback: $OLD_UNIT_FRAGMENT" ;;
esac
OLD_UNIT_SHA256=$(sha256sum "$OLD_UNIT_FRAGMENT" | awk '{print $1}')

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
DATA_CHANGED=false
CATALOG_MIGRATED=false
CREATED_WORKSPACES=
GATE_INSTALLED=false
COMMITTED=false
GATE_TEMP=
INHIBITOR_INSTALLED=false
ALLOW_INSTALLED=false
INHIBITOR_TEMP=
ALLOW_TEMP=
QB_WRAPPER_NEXT=
SYSTEMD_UNIT_TEMP=
UNIT_CHANGED=false
CREATED_RCLONE_CONFIG_DIR=false
CANDIDATE_UNIT_SHA256=
ORIGINAL_SAFETY_MODE=
SAFETY_MODE_CHANGED=false

install_start_inhibitor() {
  if [ ! -e "$SYSTEMD_DROPIN_DIR" ]; then
    install -d -m 0755 -o root -g root "$SYSTEMD_DROPIN_DIR"
  fi
  [ "$(find "$SYSTEMD_DROPIN_DIR" -maxdepth 0 -type d -user root ! -perm /022 -print)" = "$SYSTEMD_DROPIN_DIR" ] ||
    die "$SYSTEMD_DROPIN_DIR must be a real root-owned directory not writable by group or others"
  INHIBITOR_TEMP=$(mktemp "$SYSTEMD_DROPIN_DIR/.99-qb-manager-deployment-inhibit.XXXXXX")
  {
    echo "# qb-manager atomic deployment start inhibitor"
    echo "# release=$VERSION"
    echo "# commit=$COMMIT"
    echo "[Unit]"
    echo "ConditionPathExists=$START_ALLOW"
  } >"$INHIBITOR_TEMP"
  chown root:root "$INHIBITOR_TEMP"
  chmod 0644 "$INHIBITOR_TEMP"
  sync -f "$INHIBITOR_TEMP"
  mv -T "$INHIBITOR_TEMP" "$START_INHIBITOR"
  INHIBITOR_TEMP=
  INHIBITOR_INSTALLED=true
  sync -f "$SYSTEMD_DROPIN_DIR"
  systemctl daemon-reload
}

install_start_allow() {
  ALLOW_TEMP=$(mktemp /etc/qb-manager/.deployment-service-start-allowed.XXXXXX)
  {
    echo "release=$VERSION"
    echo "commit=$COMMIT"
  } >"$ALLOW_TEMP"
  chown root:root "$ALLOW_TEMP"
  chmod 0600 "$ALLOW_TEMP"
  sync -f "$ALLOW_TEMP"
  mv -T "$ALLOW_TEMP" "$START_ALLOW"
  ALLOW_TEMP=
  ALLOW_INSTALLED=true
  sync -f /etc/qb-manager
}

remove_start_allow() {
  [ "$ALLOW_INSTALLED" = true ] || return 0
  [ -f "$START_ALLOW" ] && [ ! -L "$START_ALLOW" ] || return 1
  grep -Fx "release=$VERSION" "$START_ALLOW" >/dev/null || return 1
  grep -Fx "commit=$COMMIT" "$START_ALLOW" >/dev/null || return 1
  rm -f "$START_ALLOW" || return 1
  ALLOW_INSTALLED=false
  sync -f /etc/qb-manager || return 1
}

remove_start_inhibitor() {
  [ "$INHIBITOR_INSTALLED" = true ] || return 0
  [ -f "$START_INHIBITOR" ] && [ ! -L "$START_INHIBITOR" ] || return 1
  grep -Fx "# release=$VERSION" "$START_INHIBITOR" >/dev/null || return 1
  grep -Fx "# commit=$COMMIT" "$START_INHIBITOR" >/dev/null || return 1
  grep -Fx "ConditionPathExists=$START_ALLOW" "$START_INHIBITOR" >/dev/null || return 1
  rm -f "$START_INHIBITOR" || return 1
  INHIBITOR_INSTALLED=false
  sync -f "$SYSTEMD_DROPIN_DIR" || return 1
  rmdir "$SYSTEMD_DROPIN_DIR" 2>/dev/null || true
  systemctl daemon-reload || return 1
}

verify_start_inhibited() {
  # This function is invoked from an OR-list, which suppresses POSIX `set -e` inside the
  # function body. Propagate a failed start request explicitly so stale ConditionResult state
  # can never make the second (candidate-unit) inhibitor proof pass.
  systemctl start "$SERVICE" || return 1
  if systemctl is-active --quiet "$SERVICE"; then
    systemctl stop "$SERVICE" >/dev/null 2>&1 || true
    return 1
  fi
  CONDITION_RESULT=$(systemctl show "$SERVICE" -p ConditionResult --value)
  case "$CONDITION_RESULT" in
    no|false) ;;
    *) return 1 ;;
  esac
}

prepare_rclone_config_directory() {
  rclone_config_parent=$(dirname "$RCLONE_CONFIG_DIR")
  if [ -e "$RCLONE_CONFIG_DIR" ] || [ -L "$RCLONE_CONFIG_DIR" ]; then
    [ "$(find "$RCLONE_CONFIG_DIR" -maxdepth 0 -type d -user "$SERVICE_USER" \
      -group "$SERVICE_GROUP" -perm 0700 -print)" = "$RCLONE_CONFIG_DIR" ] ||
      die "$RCLONE_CONFIG_DIR must be a real service-owned directory with mode 0700"
    return 0
  fi
  install -d -m 0700 -o "$SERVICE_USER" -g "$SERVICE_GROUP" "$RCLONE_CONFIG_DIR"
  CREATED_RCLONE_CONFIG_DIR=true
  sync -f "$RCLONE_CONFIG_DIR"
  sync -f "$rclone_config_parent"
}

remove_created_rclone_config_directory() {
  [ "$CREATED_RCLONE_CONFIG_DIR" = true ] || return 0
  if rmdir "$RCLONE_CONFIG_DIR" 2>/dev/null; then
    CREATED_RCLONE_CONFIG_DIR=false
    sync -f "$(dirname "$RCLONE_CONFIG_DIR")" || return 1
  else
    echo "preserving nonempty rclone config directory created during deployment: $RCLONE_CONFIG_DIR" >&2
  fi
}

install_candidate_unit() {
  candidate_unit=$STAGE/deploy/qb-manager.service
  system_unit_parent=$(dirname "$SYSTEM_UNIT")
  SYSTEMD_UNIT_TEMP=$(mktemp "$system_unit_parent/.qb-manager.service.XXXXXX")
  install -m 0644 -o "$SYSTEM_UNIT_OWNER" -g "$SYSTEM_UNIT_GROUP" \
    "$candidate_unit" "$SYSTEMD_UNIT_TEMP"
  cmp -s "$candidate_unit" "$SYSTEMD_UNIT_TEMP" ||
    die "staged systemd unit verification failed"
  sync -f "$SYSTEMD_UNIT_TEMP"
  # Set the rollback flag before the atomic replacement. A signal between the rename and the next
  # shell command must still restore the prior /etc unit or reveal the untouched vendor unit.
  UNIT_CHANGED=true
  mv -Tf "$SYSTEMD_UNIT_TEMP" "$SYSTEM_UNIT"
  SYSTEMD_UNIT_TEMP=
  sync -f "$system_unit_parent"
  cmp -s "$candidate_unit" "$SYSTEM_UNIT" || die "installed systemd unit verification failed"
  systemctl daemon-reload
  [ "$(systemctl show "$SERVICE" -p FragmentPath --value)" = "$SYSTEM_UNIT" ] ||
    die "candidate systemd unit did not become the loaded fragment"
  [ "$(systemctl show "$SERVICE" -p ProtectSystem --value)" = full ] ||
    die "candidate systemd unit must keep ProtectSystem=full"
  [ "$(systemctl show "$SERVICE" -p ReadWritePaths --value)" = "$RCLONE_CONFIG_DIR" ] ||
    die "candidate systemd unit must expose only $RCLONE_CONFIG_DIR as writable under /etc"
}

restore_file_from_backup() {
  backup_path=$1
  destination=$2
  restore_path="$destination.rollback.$$"
  [ -e "$backup_path" ] && [ ! -L "$backup_path" ] || return 1
  rm -f "$restore_path" || return 1
  cp -a "$backup_path" "$restore_path" || return 1
  mv -Tf "$restore_path" "$destination" || return 1
  sync -f "$destination" || return 1
  sync -f "$(dirname "$destination")" || return 1
}

restore_previous_unit() {
  [ "$UNIT_CHANGED" = true ] || return 0
  # UNIT_CHANGED is set immediately before the atomic rename so a signal after the rename is
  # rollback-safe. A signal just before the rename is also possible; recognize the untouched
  # prior state instead of needlessly stranding the old service stopped.
  if [ "$HAD_SYSTEM_UNIT" = true ] && [ -f "$SYSTEM_UNIT" ] && [ ! -L "$SYSTEM_UNIT" ] &&
    cmp -s "$BACKUP$SYSTEM_UNIT" "$SYSTEM_UNIT"; then
    UNIT_CHANGED=false
    return 0
  fi
  if [ "$HAD_SYSTEM_UNIT" = false ] && [ ! -e "$SYSTEM_UNIT" ] && [ ! -L "$SYSTEM_UNIT" ]; then
    UNIT_CHANGED=false
    return 0
  fi
  [ -n "$CANDIDATE_UNIT_SHA256" ] && [ -f "$SYSTEM_UNIT" ] && [ ! -L "$SYSTEM_UNIT" ] ||
    return 1
  [ "$(sha256sum "$SYSTEM_UNIT" | awk '{print $1}')" = "$CANDIDATE_UNIT_SHA256" ] || return 1
  if [ "$HAD_SYSTEM_UNIT" = true ]; then
    restore_file_from_backup "$BACKUP$SYSTEM_UNIT" "$SYSTEM_UNIT" || return 1
  else
    rm -f "$SYSTEM_UNIT" || return 1
    sync -f "$(dirname "$SYSTEM_UNIT")" || return 1
  fi
  systemctl daemon-reload || return 1
  [ "$(systemctl show "$SERVICE" -p FragmentPath --value)" = "$OLD_UNIT_FRAGMENT" ] || return 1
  UNIT_CHANGED=false
}

restore_original_safety_mode() {
  [ "$SAFETY_MODE_CHANGED" = true ] || return 0
  [ "$SWITCHED" = false ] && [ "$DATA_CHANGED" = false ] || return 0
  systemctl is-active --quiet "$SERVICE" || return 0
  runuser -u "$SERVICE_USER" -- "$RUNNING_BINARY" --config "$CONFIG" \
    set safety.mode "$ORIGINAL_SAFETY_MODE" >/dev/null || return 1
  SAFETY_MODE_CHANGED=false
}

install_deployment_gate() {
  GATE_TEMP=$(mktemp /etc/qb-manager/.deployment-ingress-gate.XXXXXX)
  {
    echo "gate_version: 1"
    echo "purpose: atomic-observe-upgrade"
    echo "release: $VERSION"
    echo "commit: $COMMIT"
    echo "created_at: $(date -u +%s)"
  } >"$GATE_TEMP"
  chown root:"$SERVICE_USER" "$GATE_TEMP"
  chmod 0640 "$GATE_TEMP"
  sync -f "$GATE_TEMP"
  mv -T "$GATE_TEMP" "$INGRESS_GATE"
  GATE_TEMP=
  GATE_INSTALLED=true
  sync -f /etc/qb-manager
}

remove_deployment_gate() {
  [ "$GATE_INSTALLED" = true ] || return 0
  [ -f "$INGRESS_GATE" ] && [ ! -L "$INGRESS_GATE" ] || return 1
  grep -Fx "purpose: atomic-observe-upgrade" "$INGRESS_GATE" >/dev/null || return 1
  grep -Fx "release: $VERSION" "$INGRESS_GATE" >/dev/null || return 1
  grep -Fx "commit: $COMMIT" "$INGRESS_GATE" >/dev/null || return 1
  rm -f "$INGRESS_GATE" || return 1
  sync -f /etc/qb-manager || return 1
  GATE_INSTALLED=false
}

restore_previous() {
  if [ -n "$OLD_TARGET" ]; then
    ln -s "$OLD_TARGET" "$NEXT_LINK" || return 1
    mv -Tf "$NEXT_LINK" "$CURRENT" || return 1
  else
    rm -f "$CURRENT" || return 1
  fi
  sync -f "$(dirname "$CURRENT")" || return 1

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
    rm -f "$command_restore" || return 1
    if [ "$had_command" = true ]; then
      [ -e "$command_backup" ] || [ -L "$command_backup" ] || return 1
      cp -a "$command_backup" "$command_restore" || return 1
      mv -Tf "$command_restore" "$command_path" || return 1
    else
      rm -f "$command_path" || return 1
    fi
  done
  sync -f /usr/local/bin || return 1
}

restore_pre_migration_data() {
  [ -n "$BACKUP" ] || return 1
  restore_file_from_backup "$BACKUP$CONFIG" "$CONFIG" || return 1
  restore_file_from_backup "$BACKUP$CATALOG" "$CATALOG" || return 1
  if [ -e "$BACKUP$RUNTIME_SETTINGS" ]; then
    restore_file_from_backup "$BACKUP$RUNTIME_SETTINGS" "$RUNTIME_SETTINGS" || return 1
  else
    rm -f "$RUNTIME_SETTINGS" || return 1
    sync -f "$(dirname "$RUNTIME_SETTINGS")" || return 1
  fi

  restored_db="$STATE_DB.rollback.$$"
  rm -f "$restored_db" "$STATE_DB-wal" "$STATE_DB-shm" || return 1
  cp -a "$BACKUP/state.db" "$restored_db" || return 1
  mv -Tf "$restored_db" "$STATE_DB" || return 1
  rm -f "$STATE_DB-wal" "$STATE_DB-shm" || return 1
  sync -f "$STATE_DB" || return 1
  sync -f "$(dirname "$STATE_DB")" || return 1
  [ "$(sqlite3 "$STATE_DB" 'PRAGMA integrity_check;')" = ok ] || return 1
  if [ "$CATALOG_MIGRATED" = true ]; then
    rm -f "$CATALOG.v1.bak" || return 1
    sync -f "$(dirname "$CATALOG")" || return 1
  fi
}

run_catalog_v2_migration() {
  set -- "$STAGE/qb-manager" --config "$CONFIG" lib migrate-catalog
  for mapping in $CATALOG_WORKSPACES; do
    set -- "$@" --workspace "$mapping"
  done
  for mapping in $CATALOG_REMOTE_WORKSPACES; do
    set -- "$@" --remote-workspace "$mapping"
  done
  for library_id in $CATALOG_DISABLE_ARCHIVE; do
    set -- "$@" --disable-archive "$library_id"
  done
  runuser -u "$SERVICE_USER" -- "$@" --dry-run
  runuser -u "$SERVICE_USER" -- "$@"
}

prepare_catalog_workspaces() {
  for mapping in $CATALOG_WORKSPACES; do
    case "$mapping" in
      *=*) library_id=${mapping%%=*}; workspace=${mapping#*=} ;;
      *) die "QB_MANAGER_CATALOG_WORKSPACES entries must use ID=/absolute/path" ;;
    esac
    case "$library_id" in
      ''|*[!A-Za-z0-9._-]*) die "archive workspace library IDs must use letters, digits, dot, underscore, or hyphen" ;;
    esac
    case "$workspace" in
      /*) ;;
      *) die "QB_MANAGER_CATALOG_WORKSPACES entries must use ID=/absolute/path" ;;
    esac
    [ "$workspace" != / ] || die "archive workspace must not be filesystem root"
    if [ -L "$workspace" ] || { [ -e "$workspace" ] && [ ! -d "$workspace" ]; }; then
      die "archive workspace must be a real directory or absent: $workspace"
    fi
    if [ -d "$workspace" ] && find "$workspace" -mindepth 1 -print -quit | grep -q .; then
      die "catalog migration requires an empty external workspace: $workspace"
    fi
    if [ ! -e "$workspace" ]; then
      CREATED_WORKSPACES="$CREATED_WORKSPACES $workspace"
    fi
    install -d -m 0700 -o "$SERVICE_USER" -g "$SERVICE_USER" "$workspace"
    [ "$(readlink -f "$workspace")" = "$workspace" ] ||
      die "archive workspace path must already be canonical: $workspace"
  done
}

remove_created_workspaces() {
  for workspace in $CREATED_WORKSPACES; do
    if [ -d "$workspace" ] && [ ! -L "$workspace" ]; then
      if ! rmdir "$workspace" 2>/dev/null; then
        echo "preserving nonempty workspace created during migration: $workspace" >&2
      fi
    fi
  done
}

cleanup() {
  status=$?
  trap - 0 HUP INT TERM
  rollback_ready=true
  rm -f "$NEXT_LINK"
  rm -f "/usr/local/bin/qb-manager.next.$$" "/usr/local/bin/qb.next.$$"
  [ -z "$QB_WRAPPER_NEXT" ] || rm -f "$QB_WRAPPER_NEXT"
  [ -z "$GATE_TEMP" ] || rm -f "$GATE_TEMP"
  [ -z "$INHIBITOR_TEMP" ] || rm -f "$INHIBITOR_TEMP"
  [ -z "$ALLOW_TEMP" ] || rm -f "$ALLOW_TEMP"
  [ -z "$SYSTEMD_UNIT_TEMP" ] || rm -f "$SYSTEMD_UNIT_TEMP"
  if [ "$SUCCESS" = false ] && [ "$COMMITTED" = true ]; then
    if ! systemctl stop "$SERVICE" >/dev/null 2>&1; then
      echo "post-commit failure: could not stop $SERVICE; immediately isolate Telegram ingress and inspect the service" >&2
    fi
    if systemctl is-active --quiet "$SERVICE"; then
      echo "post-commit failure: $SERVICE is still active and may consume ingress" >&2
    else
      SERVICE_STOPPED=true
    fi
    echo "post-commit deployment failure: preserving current binary and migrated state; automatic rollback is unsafe after ingress was opened" >&2
    echo "repair and restart only $SERVICE; do not restore the pre-migration SQLite backup" >&2
    exit "$status"
  fi
  # Close the persistent systemd activation condition before touching rollback data. This prevents
  # both Restart= and a host reboot from starting the candidate during the data/link restore.
  if [ "$SUCCESS" = false ] && [ "$ALLOW_INSTALLED" = true ]; then
    if ! remove_start_allow; then
      systemctl stop "$SERVICE" >/dev/null 2>&1 || true
      echo "automatic rollback could not close $START_ALLOW; preserving the gated candidate and migrated data" >&2
      echo "stop only $SERVICE, remove the reviewed allow file, then resume recovery" >&2
      exit "$status"
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$SWITCHED" = true ]; then
    systemctl stop "$SERVICE" >/dev/null 2>&1 || true
    if systemctl is-active --quiet "$SERVICE"; then
      echo "automatic rollback could not stop $SERVICE; preserving the gated candidate and migrated data" >&2
      exit "$status"
    fi
    SERVICE_STOPPED=true
  fi
  # Restore v1/v3 data before exposing the previous 1.x links. If power is lost between these
  # boundaries, the candidate 2.x binary remains selected with the persistent ingress gate and
  # fails closed; the old binary is never exposed to catalog v2 / schema v4.
  if [ "$SUCCESS" = false ] && [ "$SERVICE_STOPPED" = true ] && [ "$DATA_CHANGED" = true ]; then
    if restore_pre_migration_data; then
      DATA_CHANGED=false
      remove_created_workspaces
    else
      rollback_ready=false
      echo "automatic rollback could not restore pre-migration config/catalog/SQLite; service remains stopped" >&2
      echo "restore from $BACKUP, remove $STATE_DB-wal and $STATE_DB-shm, verify SQLite, then start $SERVICE" >&2
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$SWITCHED" = true ] && \
    [ "$DATA_CHANGED" = false ] && [ "$rollback_ready" = true ]; then
    if restore_previous; then
      SWITCHED=false
    else
      rollback_ready=false
      echo "automatic rollback could not restore the previous command paths; service remains stopped" >&2
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$UNIT_CHANGED" = true ] && \
    [ "$SWITCHED" = false ] && [ "$DATA_CHANGED" = false ] && [ "$rollback_ready" = true ]; then
    if ! restore_previous_unit; then
      rollback_ready=false
      echo "automatic rollback could not restore the previous systemd unit source; service remains stopped" >&2
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$UNIT_CHANGED" = false ] && \
    [ "$DATA_CHANGED" = false ] && [ "$rollback_ready" = true ]; then
    remove_created_rclone_config_directory ||
      echo "automatic rollback could not fsync rclone config directory cleanup" >&2
  fi
  if [ "$SUCCESS" = false ] && [ "$GATE_INSTALLED" = true ] && \
    [ "$SWITCHED" = false ] && [ "$DATA_CHANGED" = false ] && [ "$rollback_ready" = true ]; then
    if ! remove_deployment_gate; then
      rollback_ready=false
      echo "automatic rollback could not remove $INGRESS_GATE; previous service remains stopped" >&2
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$INHIBITOR_INSTALLED" = true ] && \
    [ "$SWITCHED" = false ] && [ "$DATA_CHANGED" = false ] && [ "$rollback_ready" = true ]; then
    if ! remove_start_inhibitor; then
      rollback_ready=false
      echo "automatic rollback could not remove $START_INHIBITOR; previous service remains stopped" >&2
    fi
  fi
  if [ "$SUCCESS" = false ] && [ "$SERVICE_STOPPED" = true ] && \
    [ "$SWITCHED" = false ] && [ "$rollback_ready" = true ]; then
    if systemctl start "$SERVICE" >/dev/null 2>&1 && systemctl is-active --quiet "$SERVICE"; then
      SERVICE_STOPPED=false
    else
      echo "previous qb-manager service could not be restarted" >&2
    fi
  fi
  if [ "$SUCCESS" = false ]; then
    if ! restore_original_safety_mode; then
      echo "automatic rollback could not restore safety.mode=$ORIGINAL_SAFETY_MODE" >&2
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
if [ ! -f "$STAGE/scripts/qb-wrapper.sh" ] || [ -L "$STAGE/scripts/qb-wrapper.sh" ]; then
  die "staged archive has no regular qb command wrapper"
fi
if [ ! -f "$STAGE/deploy/qb-manager.service" ] || [ -L "$STAGE/deploy/qb-manager.service" ]; then
  die "staged archive has no regular systemd unit"
fi
/bin/sh -n "$STAGE/scripts/qb-wrapper.sh" || die "staged qb command wrapper has invalid shell syntax"
# mktemp creates a root-only directory. After rejecting links/special entries, make the immutable
# release tree traversable so configuration-loading checks can run as the service identity.
chown -R root:root "$STAGE"
find "$STAGE" -type d -exec chmod 0755 {} \;
find "$STAGE" -type f -exec chmod 0644 {} \;
find "$STAGE" -type f -name '*.sh' -exec chmod 0755 {} \;
chmod 0755 "$STAGE/qb-manager"
systemd-analyze verify "$STAGE/deploy/qb-manager.service" ||
  die "staged systemd unit failed verification"
CANDIDATE_UNIT_SHA256=$(sha256sum "$STAGE/deploy/qb-manager.service" | awk '{print $1}')

VERSION_OUTPUT=$("$STAGE/qb-manager" --version)
FIRST_LINE=$(printf '%s\n' "$VERSION_OUTPUT" | sed -n '1p')
[ "$FIRST_LINE" = "qb-manager $VERSION" ] || die "staged version mismatch: $FIRST_LINE"
printf '%s\n' "$VERSION_OUTPUT" | grep -Fx "commit $COMMIT" >/dev/null || die "staged commit mismatch"
printf '%s\n' "$VERSION_OUTPUT" | grep -Fx 'target x86_64-unknown-linux-gnu' >/dev/null ||
  die "staged binary metadata is not the Linux x86_64 GNU target"
file "$STAGE/qb-manager" | grep -Eq 'ELF 64-bit.*x86-64.*GNU/Linux' ||
  die "staged binary is not Linux x86_64 GNU ELF"

# Only a fully inspected artifact is allowed to change the live safety setting. Give the running
# daemon an operator-configurable grace period to observe the hot setting and settle in-flight work,
# then recheck quiescence before stopping it. A major migration never lets the new binary inspect
# old state before this gate.
STATUS=$(runuser -u "$SERVICE_USER" -- "$RUNNING_BINARY" --config "$CONFIG" status --json)
ORIGINAL_SAFETY_MODE=$(printf '%s\n' "$STATUS" | awk -F'"' \
  '$2 == "mode" && ($4 == "active" || $4 == "observe") { print $4; exit }')
case "$ORIGINAL_SAFETY_MODE" in
  active)
    SAFETY_MODE_CHANGED=true
    runuser -u "$SERVICE_USER" -- "$RUNNING_BINARY" --config "$CONFIG" set safety.mode observe
    ;;
  observe) ;;
  *) die "running binary status did not report a valid safety mode" ;;
esac
sleep "$OBSERVE_SETTLE_SECS"
STATUS=$(runuser -u "$SERVICE_USER" -- "$RUNNING_BINARY" --config "$CONFIG" status --json)
printf '%s\n' "$STATUS" | grep -Eq '"mode"[[:space:]]*:[[:space:]]*"observe"' ||
  die "observe transition was not confirmed"
printf '%s\n' "$STATUS" | grep -Eq '"quiescent"[[:space:]]*:[[:space:]]*true' ||
  die "deployment blocked: running binary reports non-quiescent state"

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
chown --reference="$STATE_DB" "$BACKUP/state.db"
chmod --reference="$STATE_DB" "$BACKUP/state.db"

for path in \
  /etc/qb-manager \
  "$CONFIG" \
  "$CATALOG" \
  "$RUNTIME_SETTINGS" \
  "$SYSTEM_UNIT" \
  /etc/systemd/system/qb-manager.service.d \
  "$OLD_UNIT_FRAGMENT" \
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
if [ ! -f "$BACKUP$OLD_UNIT_FRAGMENT" ] || [ -L "$BACKUP$OLD_UNIT_FRAGMENT" ] ||
  ! cmp -s "$OLD_UNIT_FRAGMENT" "$BACKUP$OLD_UNIT_FRAGMENT"; then
  die "loaded systemd unit changed or was not captured faithfully during backup"
fi
[ "$(sha256sum "$OLD_UNIT_FRAGMENT" | awk '{print $1}')" = "$OLD_UNIT_SHA256" ] ||
  die "loaded systemd unit changed during deployment preflight"

# Persistently inhibit every systemd activation before migration. Unlike a runtime mask, this
# survives reboot. Prove the condition actually blocks the still-installed old unit while all
# data is still v1/v3; only the reviewed allow marker may later start the gated 2.x candidate.
install_start_inhibitor
verify_start_inhibited || die "deployment start inhibitor did not block the previous unit"

# The candidate unit is itself rollback-relevant state. Create its one narrowly writable /etc
# directory, atomically install the reviewed unit only after the backup is durable, reload systemd,
# and prove the same persistent condition also blocks the newly loaded fragment.
prepare_rclone_config_directory
install_candidate_unit
verify_start_inhibited || die "deployment start inhibitor did not block the candidate unit"

# No candidate command that loads configuration runs before the old catalog/database are backed
# up. From here on, any failure restores these files before the previous binary may be restarted.
DATA_CHANGED=true
# Keep the awk program literal; the catalog path is the only shell-supplied argument.
# shellcheck disable=SC2016
CATALOG_VERSION=$(runuser -u "$SERVICE_USER" -- awk '
  $1 == "catalog_version:" { value=$2; count++ }
  END { if (count != 1 || value !~ /^[0-9]+$/) exit 1; print value }
' "$CATALOG") || die "catalog must contain exactly one numeric catalog_version"
case "$TARGET_MAJOR:$CATALOG_VERSION" in
  1:1)
    ;;
  2:1)
    if [ -e "$CATALOG.v1.bak" ] || [ -L "$CATALOG.v1.bak" ]; then
      die "catalog migration backup already exists: $CATALOG.v1.bak"
    fi
    CATALOG_MIGRATED=true
    prepare_catalog_workspaces
    run_catalog_v2_migration
    ;;
  2:2)
    ;;
  *)
    die "target major $TARGET_MAJOR cannot open catalog version $CATALOG_VERSION"
    ;;
esac

# `jobs list` is an offline, instance-locked open of StateStore and performs the supported SQLite
# schema migration. It must happen only after catalog migration and while the service is stopped.
runuser -u "$SERVICE_USER" -- "$STAGE/qb-manager" --config "$CONFIG" jobs list --json >/dev/null
runuser -u "$SERVICE_USER" -- "$STAGE/qb-manager" --config "$CONFIG" doctor
runuser -u "$SERVICE_USER" -- "$STAGE/qb-manager" --config "$CONFIG" lib check
runuser -u "$SERVICE_USER" -- "$STAGE/qb-manager" --config "$CONFIG" run --once --dry-run

# From this point until the explicit commit boundary, the candidate daemon may perform read-only
# liveness checks but must not consume or acknowledge hook/Telegram input or deliver notifications.
# The marker lives in persistent root-owned /etc/qb-manager so the service cannot remove it and a
# host reboot during the validation window remains fail-closed.
install_deployment_gate

mv "$STAGE" "$FINAL"
STAGE=$FINAL
sync -f "$RELEASES"
ln -s "$FINAL" "$NEXT_LINK"
mv -Tf "$NEXT_LINK" "$CURRENT"
SWITCHED=true
sync -f "$(dirname "$CURRENT")"

MANAGER_COMMAND=/usr/local/bin/qb-manager
MANAGER_COMMAND_NEXT="$MANAGER_COMMAND.next.$$"
ln -s "$CURRENT/qb-manager" "$MANAGER_COMMAND_NEXT"
QB_WRAPPER_NEXT=$(mktemp /usr/local/bin/.qb-wrapper.XXXXXX)
install -m 0755 "$FINAL/scripts/qb-wrapper.sh" "$QB_WRAPPER_NEXT"
cmp -s "$FINAL/scripts/qb-wrapper.sh" "$QB_WRAPPER_NEXT" ||
  die "installed qb command wrapper verification failed"
sync -f "$QB_WRAPPER_NEXT"
mv -Tf "$MANAGER_COMMAND_NEXT" "$MANAGER_COMMAND"
mv -Tf "$QB_WRAPPER_NEXT" /usr/local/bin/qb
QB_WRAPPER_NEXT=
sync -f /usr/local/bin

systemctl daemon-reload
install_start_allow
systemctl start "$SERVICE"
systemctl is-active --quiet "$SERVICE" || die "$SERVICE failed to become active"
SERVICE_STOPPED=false
START_NRESTARTS=$(systemctl show "$SERVICE" -p NRestarts --value)
case "$START_NRESTARTS" in
  *[!0-9]*|'') die "cannot read $SERVICE restart count" ;;
esac
control_ready=false
control_attempt=0
while [ "$control_attempt" -lt 15 ]; do
  if runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" status --json >/dev/null 2>&1; then
    control_ready=true
    break
  fi
  sleep 1
  control_attempt=$((control_attempt + 1))
done
[ "$control_ready" = true ] || die "candidate daemon control socket did not become ready"
runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" doctor
runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" lib check
runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" run --once --dry-run
STATUS=$(runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" status --json)
printf '%s\n' "$STATUS" | grep -Eq '"deployment_ingress_gated"[[:space:]]*:[[:space:]]*true' ||
  die "candidate daemon does not report the deployment ingress gate"
printf '%s\n' "$STATUS" | grep -F '"release":' | grep -F "$VERSION" >/dev/null ||
  die "candidate daemon reports the wrong deployment ingress gate release"
printf '%s\n' "$STATUS" | grep -F '"commit":' | grep -F "$COMMIT" >/dev/null ||
  die "candidate daemon reports the wrong deployment ingress gate commit"

cycle=0
while [ "$cycle" -lt "$OBSERVE_CYCLES" ]; do
  sleep "$POLL_INTERVAL_SECS"
  systemctl is-active --quiet "$SERVICE" || die "$SERVICE left active state during observe gate"
  CURRENT_NRESTARTS=$(systemctl show "$SERVICE" -p NRestarts --value)
  [ "$CURRENT_NRESTARTS" = "$START_NRESTARTS" ] ||
    die "$SERVICE restarted during the maintenance-cycle gate"
  STATUS=$(runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" status --json)
  printf '%s\n' "$STATUS" | grep -Eq '"mode"[[:space:]]*:[[:space:]]*"observe"' ||
    die "safety mode left observe during the maintenance-cycle gate"
  printf '%s\n' "$STATUS" | grep -Eq '"quiescent"[[:space:]]*:[[:space:]]*true' ||
    die "qb-manager became non-quiescent during the maintenance-cycle gate"
  printf '%s\n' "$STATUS" | grep -Eq '"deployment_ingress_gated"[[:space:]]*:[[:space:]]*true' ||
    die "deployment ingress gate disappeared during rollback-safe validation"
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
  echo "unit=$SYSTEM_UNIT"
  echo "previous_unit_fragment=$OLD_UNIT_FRAGMENT"
  echo "rclone_config_directory=$RCLONE_CONFIG_DIR"
  echo "observe_cycles=$OBSERVE_CYCLES"
  echo "observe_interval_secs=$POLL_INTERVAL_SECS"
  echo "observe_settle_secs=$OBSERVE_SETTLE_SECS"
  echo "ingress_gate=$INGRESS_GATE"
  echo "ingress_gate_scope=hooks,telegram,notifications,stateful-maintenance"
  echo "start_inhibitor=$START_INHIBITOR"
} >"$MANIFEST"
chmod 0600 "$MANIFEST"
sync -f "$MANIFEST"
sync -f "$FINAL"
sync -f "$RELEASES"

# Every rollback-relevant check and persistent write is complete. Stop the lifetime-gated process
# after first removing its systemd allow marker, so Restart= and reboot are blocked. Removing the
# ingress marker is the irreversible boundary: any later failure must preserve current/schema-v4.
GATED_MAINPID=$(systemctl show "$SERVICE" -p MainPID --value)
case "$GATED_MAINPID" in
  *[!0-9]*|'') die "cannot read gated $SERVICE main PID" ;;
esac
remove_start_allow || die "could not close the deployment start allow marker"
systemctl stop "$SERVICE"
SERVICE_STOPPED=true
if systemctl is-active --quiet "$SERVICE"; then
  die "$SERVICE did not stop before the ingress commit boundary"
fi
remove_deployment_gate || die "could not remove deployment ingress gate"
COMMITTED=true
remove_start_inhibitor || die "could not remove deployment start inhibitor after commit"
systemctl start "$SERVICE"
systemctl is-active --quiet "$SERVICE" || die "$SERVICE failed after the ingress commit boundary"
SERVICE_STOPPED=false
FINAL_MAINPID=$(systemctl show "$SERVICE" -p MainPID --value)
case "$FINAL_MAINPID" in
  *[!0-9]*|'') die "cannot read final $SERVICE main PID" ;;
esac
if [ "$FINAL_MAINPID" -le 0 ] || [ "$FINAL_MAINPID" = "$GATED_MAINPID" ]; then
  die "$SERVICE did not start as a fresh ungated process"
fi
sleep "$OBSERVE_SETTLE_SECS"
systemctl is-active --quiet "$SERVICE" || die "$SERVICE left active state after ingress opened"
[ "$(systemctl show "$SERVICE" -p MainPID --value)" = "$FINAL_MAINPID" ] ||
  die "$SERVICE main process changed after ingress opened"
[ "$(systemctl show "$SERVICE" -p NRestarts --value)" = "$START_NRESTARTS" ] ||
  die "$SERVICE restarted abnormally after ingress opened"
STATUS=$(runuser -u "$SERVICE_USER" -- "$CURRENT/qb-manager" --config "$CONFIG" status --json)
printf '%s\n' "$STATUS" | grep -Eq '"mode"[[:space:]]*:[[:space:]]*"observe"' ||
  die "final service did not remain in observe mode"
printf '%s\n' "$STATUS" | grep -Eq '"deployment_ingress_gated"[[:space:]]*:[[:space:]]*false' ||
  die "final service still reports the deployment ingress gate"
SUCCESS=true
trap - 0 HUP INT TERM
echo "deployed $VERSION ($COMMIT) in observe mode; ingress opened after a verified qb-manager-only restart; the 24-hour active soak remains a manual gate"
