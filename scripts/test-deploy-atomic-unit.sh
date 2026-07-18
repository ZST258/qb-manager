#!/bin/sh
set -eu
set -f
umask 077
export LC_ALL=C

fail() {
  echo "deploy-atomic unit mock: $*" >&2
  exit 1
}

assert_equal() {
  assert_expected=$1
  assert_actual=$2
  assert_message=$3
  [ "$assert_actual" = "$assert_expected" ] ||
    fail "$assert_message (expected=$assert_expected actual=$assert_actual)"
}

SCRIPT_DIR=$(CDPATH='' cd -P "$(dirname "$0")" && pwd)
DEPLOY_SCRIPT=$SCRIPT_DIR/deploy-atomic.sh
if [ ! -f "$DEPLOY_SCRIPT" ] || [ -L "$DEPLOY_SCRIPT" ]; then
  fail "deploy-atomic.sh must be a regular non-symlink file"
fi

TEST_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/qb-manager-deploy-unit.XXXXXX")
cleanup_test_root() {
  rm -rf "$TEST_ROOT"
}
trap cleanup_test_root 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Execute the production helper bodies, not a test-side rewrite. Exact unique anchors make a
# missing, duplicated, or reordered boundary fail closed before anything is sourced.
HELPERS=$TEST_ROOT/deploy-atomic-unit-helpers.sh
awk '
  /^verify_start_inhibited\(\) \{$/ {
    starts++
    capture=1
  }
  /^install_deployment_gate\(\) \{$/ {
    ends++
    capture=0
  }
  capture { print }
  END {
    if (starts != 1 || ends != 1 || capture) exit 1
  }
' "$DEPLOY_SCRIPT" >"$HELPERS" || fail "cannot extract unique production helper block"
/bin/sh -n "$HELPERS" || fail "extracted production helper block has invalid shell syntax"
for helper_name in \
  verify_start_inhibited \
  prepare_rclone_config_directory \
  remove_created_rclone_config_directory \
  restore_original_safety_mode \
  install_candidate_unit \
  restore_file_from_backup \
  restore_previous_unit; do
  helper_count=$(grep -c "^$helper_name() {$" "$HELPERS" || true)
  assert_equal 1 "$helper_count" "production helper must appear exactly once: $helper_name"
done

# shellcheck disable=SC1090
. "$HELPERS"

MOCK_BIN=$TEST_ROOT/mock-bin
MOCK_STATE=$TEST_ROOT/mock-systemctl
mkdir -p "$MOCK_BIN" "$MOCK_STATE"
cat >"$MOCK_BIN/systemctl" <<'EOF'
#!/bin/sh
set -eu
printf '%s\n' "$*" >>"$MOCK_SYSTEMCTL_LOG"
systemctl_command=$1
shift
case "$systemctl_command" in
  start)
    start_rc=$(sed -n '1p' "$MOCK_SYSTEMCTL_STATE/start-rc")
    [ "$start_rc" -eq 0 ] || exit "$start_rc"
    condition_result=$(sed -n '1p' "$MOCK_SYSTEMCTL_STATE/condition-result")
    case "$condition_result" in
      no|false) ;;
      *) : >"$MOCK_SYSTEMCTL_STATE/active" ;;
    esac
    ;;
  stop)
    rm -f "$MOCK_SYSTEMCTL_STATE/active"
    ;;
  is-active)
    [ "${1:-}" != --quiet ] || shift
    [ -f "$MOCK_SYSTEMCTL_STATE/active" ]
    ;;
  daemon-reload)
    ;;
  show)
    [ "$#" -ge 4 ] || exit 2
    shift
    [ "$1" = -p ] || exit 2
    systemctl_property=$2
    [ "$3" = --value ] || exit 2
    case "$systemctl_property" in
      FragmentPath)
        if [ -f "$MOCK_SYSTEM_UNIT" ] && [ ! -L "$MOCK_SYSTEM_UNIT" ]; then
          printf '%s\n' "$MOCK_SYSTEM_UNIT"
        else
          printf '%s\n' "$MOCK_OLD_UNIT_FRAGMENT"
        fi
        ;;
      ConditionResult)
        sed -n '1p' "$MOCK_SYSTEMCTL_STATE/condition-result"
        ;;
      ProtectSystem)
        printf '%s\n' full
        ;;
      ReadWritePaths)
        printf '%s\n' "$MOCK_RCLONE_CONFIG_DIR"
        ;;
      *) exit 2 ;;
    esac
    ;;
  *) exit 2 ;;
esac
EOF
chmod 0755 "$MOCK_BIN/systemctl"
cat >"$MOCK_BIN/runuser" <<'EOF'
#!/bin/sh
set -eu
printf '%s\n' "$*" >>"$MOCK_RUNUSER_LOG"
exit "${MOCK_RUNUSER_RC:-0}"
EOF
chmod 0755 "$MOCK_BIN/runuser"
PATH=$MOCK_BIN:$PATH
export PATH
[ "$(command -v systemctl)" = "$MOCK_BIN/systemctl" ] || fail "mock systemctl is not first in PATH"

SERVICE=qb-manager.service
export SERVICE
SERVICE_USER=$(id -un)
SERVICE_GROUP=$(id -gn)
SYSTEM_UNIT_OWNER=$SERVICE_USER
SYSTEM_UNIT_GROUP=$SERVICE_GROUP
MOCK_SYSTEMCTL_STATE=$MOCK_STATE
export MOCK_SYSTEMCTL_STATE

reset_case() {
  case_name=$1
  CASE_ROOT=$TEST_ROOT/cases/$case_name
  rm -rf "$CASE_ROOT"
  mkdir -p \
    "$CASE_ROOT/etc/systemd/system" \
    "$CASE_ROOT/etc/qb-manager" \
    "$CASE_ROOT/stage/deploy" \
    "$CASE_ROOT/backup" \
    "$MOCK_STATE"
  SYSTEM_UNIT=$CASE_ROOT/etc/systemd/system/qb-manager.service
  RCLONE_CONFIG_DIR=$CASE_ROOT/etc/qb-manager/rclone
  STAGE=$CASE_ROOT/stage
  BACKUP=$CASE_ROOT/backup
  MOCK_SYSTEMCTL_LOG=$CASE_ROOT/systemctl.log
  MOCK_RUNUSER_LOG=$CASE_ROOT/runuser.log
  MOCK_SYSTEM_UNIT=$SYSTEM_UNIT
  OLD_UNIT_FRAGMENT=$SYSTEM_UNIT
  MOCK_OLD_UNIT_FRAGMENT=$OLD_UNIT_FRAGMENT
  MOCK_RCLONE_CONFIG_DIR=$RCLONE_CONFIG_DIR
  export MOCK_SYSTEMCTL_LOG MOCK_RUNUSER_LOG MOCK_SYSTEM_UNIT MOCK_OLD_UNIT_FRAGMENT MOCK_RCLONE_CONFIG_DIR
  : >"$MOCK_SYSTEMCTL_LOG"
  : >"$MOCK_RUNUSER_LOG"
  printf '0\n' >"$MOCK_STATE/start-rc"
  printf 'no\n' >"$MOCK_STATE/condition-result"
  rm -f "$MOCK_STATE/active"
  printf 'candidate unit for %s\n' "$case_name" >"$STAGE/deploy/qb-manager.service"
  CANDIDATE_UNIT_SHA256=$(sha256sum "$STAGE/deploy/qb-manager.service" | awk '{print $1}')
  SYSTEMD_UNIT_TEMP=
  UNIT_CHANGED=false
  CREATED_RCLONE_CONFIG_DIR=false
  HAD_SYSTEM_UNIT=false
  # These globals are consumed by the dynamically sourced production helper block.
  export CANDIDATE_UNIT_SHA256 SYSTEMD_UNIT_TEMP UNIT_CHANGED \
    CREATED_RCLONE_CONFIG_DIR HAD_SYSTEM_UNIT
}

test_safety_mode_is_restored_after_precommit_failure() {
  reset_case restore-safety-mode
  : >"$MOCK_STATE/active"
  SAFETY_MODE_CHANGED=true
  SWITCHED=false
  DATA_CHANGED=false
  ORIGINAL_SAFETY_MODE=active
  RUNNING_BINARY=/opt/qb-manager/current/qb-manager
  CONFIG=/etc/qb-manager/config.yaml
  export SWITCHED DATA_CHANGED ORIGINAL_SAFETY_MODE

  restore_original_safety_mode || fail "precommit safety mode restoration failed"

  assert_equal false "$SAFETY_MODE_CHANGED" "successful safety restoration must clear its flag"
  grep -Fx -- "-u $SERVICE_USER -- $RUNNING_BINARY --config $CONFIG set safety.mode active" \
    "$MOCK_RUNUSER_LOG" >/dev/null || fail "safety restoration invoked an unexpected command"
}

set_old_fragment() {
  OLD_UNIT_FRAGMENT=$1
  MOCK_OLD_UNIT_FRAGMENT=$OLD_UNIT_FRAGMENT
  export MOCK_OLD_UNIT_FRAGMENT
}

backup_system_unit() {
  mkdir -p "$(dirname "$BACKUP$SYSTEM_UNIT")"
  cp -a "$SYSTEM_UNIT" "$BACKUP$SYSTEM_UNIT"
}

test_system_unit_rollback() {
  reset_case system-unit-rollback
  printf 'old system unit\n' >"$SYSTEM_UNIT"
  chmod 0644 "$SYSTEM_UNIT"
  HAD_SYSTEM_UNIT=true
  set_old_fragment "$SYSTEM_UNIT"
  backup_system_unit

  install_candidate_unit
  cmp -s "$STAGE/deploy/qb-manager.service" "$SYSTEM_UNIT" ||
    fail "candidate did not replace the virtual /etc system unit"
  restore_previous_unit || fail "old virtual /etc system unit rollback failed"
  cmp -s "$BACKUP$SYSTEM_UNIT" "$SYSTEM_UNIT" ||
    fail "old virtual /etc system unit bytes were not restored"
  assert_equal false "$UNIT_CHANGED" "system unit rollback must clear UNIT_CHANGED"
}

test_vendor_override_deletion() {
  vendor_case=$1
  vendor_relative=$2
  reset_case "$vendor_case"
  vendor_fragment=$CASE_ROOT/$vendor_relative/qb-manager.service
  mkdir -p "$(dirname "$vendor_fragment")" "$(dirname "$BACKUP$vendor_fragment")"
  printf 'old vendor unit for %s\n' "$vendor_case" >"$vendor_fragment"
  cp -a "$vendor_fragment" "$BACKUP$vendor_fragment"
  HAD_SYSTEM_UNIT=false
  set_old_fragment "$vendor_fragment"

  install_candidate_unit
  [ -f "$SYSTEM_UNIT" ] || fail "candidate vendor override was not installed"
  restore_previous_unit || fail "vendor-backed candidate override rollback failed: $vendor_relative"
  if [ -e "$SYSTEM_UNIT" ] || [ -L "$SYSTEM_UNIT" ]; then
    fail "vendor-backed rollback left a system override: $SYSTEM_UNIT"
  fi
  cmp -s "$BACKUP$vendor_fragment" "$vendor_fragment" ||
    fail "vendor unit changed during override rollback: $vendor_relative"
  assert_equal false "$UNIT_CHANGED" "vendor rollback must clear UNIT_CHANGED"
}

test_pre_mv_unchanged_state() {
  reset_case pre-mv-system-unchanged
  printf 'old system unit before rename\n' >"$SYSTEM_UNIT"
  chmod 0644 "$SYSTEM_UNIT"
  HAD_SYSTEM_UNIT=true
  set_old_fragment "$SYSTEM_UNIT"
  backup_system_unit

  # Model a signal after UNIT_CHANGED=true and immediately before mv -T. The old bytes are still
  # present and rollback must recognize that no replacement needs undoing.
  UNIT_CHANGED=true
  : >"$MOCK_SYSTEMCTL_LOG"
  restore_previous_unit || fail "pre-mv unchanged system state was not accepted"
  cmp -s "$BACKUP$SYSTEM_UNIT" "$SYSTEM_UNIT" || fail "pre-mv path changed old system unit"
  assert_equal false "$UNIT_CHANGED" "pre-mv system state must clear UNIT_CHANGED"
  [ ! -s "$MOCK_SYSTEMCTL_LOG" ] || fail "pre-mv unchanged state unnecessarily reloaded systemd"

  reset_case pre-mv-vendor-unchanged
  vendor_fragment=$CASE_ROOT/usr/lib/systemd/system/qb-manager.service
  mkdir -p "$(dirname "$vendor_fragment")"
  printf 'old vendor unit before rename\n' >"$vendor_fragment"
  HAD_SYSTEM_UNIT=false
  set_old_fragment "$vendor_fragment"
  UNIT_CHANGED=true
  restore_previous_unit || fail "pre-mv unchanged vendor state was not accepted"
  if [ -e "$SYSTEM_UNIT" ] || [ -L "$SYSTEM_UNIT" ]; then
    fail "pre-mv vendor state unexpectedly created a system override"
  fi
  assert_equal false "$UNIT_CHANGED" "pre-mv vendor state must clear UNIT_CHANGED"
}

test_failed_start_rejects_stale_condition() {
  reset_case failed-start-stale-condition
  printf '7\n' >"$MOCK_STATE/start-rc"
  printf 'no\n' >"$MOCK_STATE/condition-result"
  if verify_start_inhibited; then
    fail "failed systemctl start passed by reusing stale ConditionResult=no"
  fi
  if grep -F 'ConditionResult' "$MOCK_SYSTEMCTL_LOG" >/dev/null; then
    fail "failed systemctl start must return before reading stale ConditionResult"
  fi
}

test_success_resources_are_retained() {
  reset_case success-retains-unit-and-rclone
  vendor_fragment=$CASE_ROOT/usr/lib/systemd/system/qb-manager.service
  mkdir -p "$(dirname "$vendor_fragment")"
  printf 'old vendor unit for success case\n' >"$vendor_fragment"
  set_old_fragment "$vendor_fragment"

  prepare_rclone_config_directory
  install_candidate_unit
  SUCCESS=true
  [ "$SUCCESS" = true ] || fail "success scenario was not selected"
  cmp -s "$STAGE/deploy/qb-manager.service" "$SYSTEM_UNIT" ||
    fail "successful deployment did not retain the candidate unit"
  [ "$(find "$SYSTEM_UNIT" -maxdepth 0 -type f -user "$SYSTEM_UNIT_OWNER" \
    -group "$SYSTEM_UNIT_GROUP" -perm 0644 -print)" = "$SYSTEM_UNIT" ] ||
    fail "retained candidate unit has unexpected ownership or mode"
  [ "$(find "$RCLONE_CONFIG_DIR" -maxdepth 0 -type d -user "$SERVICE_USER" \
    -group "$SERVICE_GROUP" -perm 0700 -print)" = "$RCLONE_CONFIG_DIR" ] ||
    fail "successful deployment did not retain the service-owned 0700 rclone directory"
  assert_equal true "$UNIT_CHANGED" "successful candidate must remain selected"
  assert_equal true "$CREATED_RCLONE_CONFIG_DIR" "successful rclone directory must remain selected"
}

test_system_unit_rollback
test_vendor_override_deletion vendor-usr-lib usr/lib/systemd/system
test_vendor_override_deletion vendor-lib-compat lib/systemd/system
test_pre_mv_unchanged_state
test_failed_start_rejects_stale_condition
test_safety_mode_is_restored_after_precommit_failure
test_success_resources_are_retained

echo "deploy-atomic unit mock: all scenarios passed"
