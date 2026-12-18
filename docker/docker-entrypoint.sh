#!/bin/sh
set -eu
cd /home/node/app

# Existing Compose files override the image health check with this exact command.
# Translate the existing container maintenance commands to the Rust CLI.
if [ "${0##*/}" = node ]; then
    case "${1:-}" in
        plugins|plugins.js|./plugins.js|/home/node/app/plugins.js)
            shift
            exec sillytavern-rebuild plugins "$@" ;;
    esac
    if [ "$#" = 1 ]; then
        case "$1" in
            src/healthcheck.js|./src/healthcheck.js|/home/node/app/src/healthcheck.js)
                exec sillytavern-rebuild --healthcheck ;;
        esac
    fi
    echo 'Expected the SillyTavern health check or plugin manager.' >&2
    exit 127
fi

case "${1:-}" in
    plugins|init|recover|--healthcheck|--version|--help) ;;
    *) set -- --listen --browser-launch-enabled=false "$@" ;;
esac

if [ "$(id -u)" = 0 ]; then
    # Docker can initialize the volume root as UID 1000 while develop writes
    # the actual profile as root. Prefer the owner of the account store.
    owner=data
    if [ -d data/_storage ] && [ ! -L data/_storage ]; then
        owner=data/_storage
    fi
    uid=${PUID:-$(stat -c '%u' "$owner")}
    gid=${PGID:-$(stat -c '%g' "$owner")}
    for dir in config data plugins backups public/scripts/extensions/third-party; do
        mkdir -p "$dir"
        if [ "$(stat -c '%u:%g' "$dir")" != "$uid:$gid" ]; then
            if [ -n "${PUID:-}" ] || [ -n "${PGID:-}" ]; then
                chown -R "$uid:$gid" "$dir"
            elif [ -z "$(ls -A "$dir")" ]; then
                chown "$uid:$gid" "$dir"
            fi
        fi
    done
    exec gosu "$uid:$gid" sillytavern-rebuild "$@"
fi
exec sillytavern-rebuild "$@"
