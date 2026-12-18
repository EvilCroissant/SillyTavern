#!/bin/sh
set -eu
cd /app

# Commands such as init, recover and plugins operate on the mounted instance too.
case "${1:-}" in
    plugins|--healthcheck|--version|--help) ;;
    init|recover) set -- --config-path config/config.yaml "$@" ;;
    *) set -- --config-path config/config.yaml --listen --browser-launch-enabled=false "$@" ;;
esac

if [ "$(id -u)" = 0 ]; then
    uid=${PUID:-1000}
    gid=${PGID:-1000}
    for dir in config data plugins backups public/scripts/extensions/third-party; do
        mkdir -p "$dir"
        if [ "$(stat -c '%u:%g' "$dir")" != "$uid:$gid" ]; then
            chown -R "$uid:$gid" "$dir"
        fi
    done
    exec gosu "$uid:$gid" sillytavern-rebuild "$@"
fi
exec sillytavern-rebuild "$@"
