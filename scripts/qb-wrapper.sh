#!/bin/sh
set -eu

# Keep the one privileged maintenance command privileged. All other commands
# entered through `sudo qb ...` run with the same identity as the daemon, so
# configuration credentials and durable state are opened with service-user
# permissions.
qb_is_uninstall_command() {
    qb_expect_value=none
    for qb_argument in "$@"; do
        case "$qb_expect_value" in
            config)
                case "$qb_argument" in
                    -*) return 1 ;;
                esac
                qb_expect_value=none
                continue
                ;;
            color)
                case "$qb_argument" in
                    auto|always|never) ;;
                    *) return 1 ;;
                esac
                qb_expect_value=none
                continue
                ;;
        esac
        case "$qb_argument" in
            -h|--help|-V|--version)
                return 1
                ;;
            -c|--config)
                qb_expect_value=config
                ;;
            --color)
                qb_expect_value=color
                ;;
            --config=?*|-c?*|--color=auto|--color=always|--color=never)
                ;;
            uninstall)
                return 0
                ;;
            *)
                return 1
                ;;
        esac
    done
    return 1
}

CURRENT_UID=
if [ -x /usr/bin/id ]; then
    CURRENT_UID=$(/usr/bin/id -u)
elif [ -x /bin/id ]; then
    CURRENT_UID=$(/bin/id -u)
else
    echo "qb: cannot determine the current uid safely" >&2
    exit 126
fi

if [ "$CURRENT_UID" -eq 0 ]; then
    if qb_is_uninstall_command "$@"; then
        exec /usr/local/bin/qb-manager "$@"
    fi
    if [ -x /usr/sbin/runuser ]; then
        exec /usr/sbin/runuser -u qb-manager -- /usr/local/bin/qb-manager "$@"
    fi
    if [ -x /sbin/runuser ]; then
        exec /sbin/runuser -u qb-manager -- /usr/local/bin/qb-manager "$@"
    fi
    echo "qb: runuser is unavailable; refusing to run an ordinary command as root" >&2
    exit 126
fi

exec /usr/local/bin/qb-manager "$@"
