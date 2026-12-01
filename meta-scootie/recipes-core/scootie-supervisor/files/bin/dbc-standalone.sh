#!/bin/sh
# Explicit bench mode; the normal supervised broker still owns the socket/logs.
set -eu
marker=/run/scootie/dbc-standalone
service=/run/service/scootie-bus
action=${1:-start}
case "$action" in
    start|stop|status|run-broker) ;;
    -h|--help|help)
        echo 'Usage: dbc-standalone.sh [start|stop|status]'
        echo 'start: local bench broker; stop: restore MDB bridge; reboot also restores it.'
        exit 0 ;;
    *) echo "Unknown action: $action" >&2; exit 2 ;;
esac
[ "$#" -le 1 ] || { echo 'Expected one action' >&2; exit 2; }
. /etc/scootie/netcfg
[ "$SCOOTIE_ROLE" = dbc ] || { echo 'DBC only' >&2; exit 1; }

# Called by the DBC s6 run script, under its existing resource limits/logger.
if [ "$action" = run-broker ]; then
    if [ -f "$marker" ]; then
        exec /usr/bin/scootie-broker --socket /run/scootie/bus.sock \
            --settings-file /run/scootie/dbc-bench-settings.toml
    fi
    exec /usr/bin/scootie-broker --socket /run/scootie/bus.sock \
        --settings-file /data/settings.toml --bridge-connect 192.168.7.1:7379
fi
if [ "$action" = status ]; then
    if [ -f "$marker" ]; then echo 'standalone bench broker'; else echo 'MDB bridge'; fi
    exit 0
fi
[ "$(id -u)" = 0 ] || { echo 'Run as root' >&2; exit 1; }
mkdir -p /run/scootie
# Refuse overlapping switches; never race two brokers onto the same socket.
mkdir /run/scootie/dbc-standalone-switch 2>/dev/null || {
    echo 'Another broker switch is in progress' >&2; exit 1;
}
trap 'rmdir /run/scootie/dbc-standalone-switch' EXIT
s6-svc -d "$service"
if ! s6-svwait -d -t 5000 "$service"; then
    s6-svc -u "$service"
    echo 'Broker did not stop; mode unchanged' >&2
    exit 1
fi
if [ "$action" = start ]; then
    touch "$marker"
else
    rm -f "$marker"
fi
s6-svc -u "$service"
if [ "$action" = start ]; then
    # Check the protocol, not a potentially stale socket pathname.
    tries=0
    until scootie-cli broker status >/dev/null 2>&1; do
        tries=$((tries + 1))
        if [ "$tries" -ge 20 ]; then
            echo 'Bench broker not ready; see /run/log/scootie-bus/current' >&2
            exit 1
        fi
        sleep 0.1
    done
    scootie-cli push vehicle state=parked brake:left=off brake:right=off >/dev/null
    echo 'Standalone bench broker active. Use scootie-cli button; stop restores the MDB bridge.'
else
    echo 'MDB bridge restored; it will reconnect when the MDB is available.'
fi
