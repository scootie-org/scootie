#!/bin/sh
# check-s6-fragments — the static gate over the s6-rc source database.
#
# The image-time `s6-rc-compile` only runs inside a Yocto build (the database
# needs every installed package's fragment, see scootie-s6-rc.inc), so these
# fragment invariants cannot be proven here by compiling. This script proves
# them from the source tree instead, and is cheap enough for CI:
#
#   1. every longrun gets restart pacing via either a custom `finish` or the
#      default `scootie-restart-delay` finish synthesized by
#      `scootie_s6_service.bbclass` / `scootie-s6-rc.inc` (no duplicate 51-byte
#      boilerplate `finish` files);
#   2. every bus client names `scootie-bus-ready` (readiness: a longrun is "up"
#      when spawned, before the broker has bound the socket);
#   3. every `#!/bin/sh` fragment script parses (`sh -n`);
#   4. every `up`/`down` fragment is an **execline** program. s6-rc-compile
#      drops line 1 and parses the rest as execline, so a POSIX shell script in
#      `up` is not run — it is exec'd as an execline command (`sock=...` →
#      "unable to exec"), which fails the oneshot (127) and, for the readiness
#      barrier, stops every bus client from starting. This class was caught by
#      the QEMU gate, not by this script; now it fails here.
#
# The bus-client set is "every fragment except the ones that own no bus
# connection". Listing them explicitly is deliberate: a new service that talks
# to the bus fails the gate until it depends on the barrier, which is the point.
#
# usage: tools/check-s6-fragments.sh [--root DIR] [--self-test]
#   --self-test also exercises the readiness probe against a real listening
#   Unix socket (and a stale one), which is the half a static read cannot prove.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
self_test=0
while [ $# -gt 0 ]; do
    case "$1" in
        --root) [ -n "${2:-}" ] || { echo "--root needs a directory" >&2; exit 2; }; root=$2; shift 2 ;;
        --self-test) self_test=1; shift ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
meta=$root/meta-scootie

# Fragments that legitimately do not use the bus. `scootie-bus` is the broker
# itself, `scootie-bus-ready` is the barrier; the rest are boot infrastructure
# (mounts, devices, network, clock, console, ssh), the GPS daemon, and the
# display holder/prefetch/routing daemon. D-Bus and ModemManager do not use
# the scootie bus; neither does the supervised pppd process.
non_bus="default scootie-bus scootie-bus-ready scootie-early scootie-maps scootie-netcfg scootie-chrony scootie-clock-stamp \
scootie-getty scootie-ssh scootie-udev scootie-udev-trigger scootie-udhcpd gpsd scootie-drm-holder \
scootie-ui-prefetch scootie-valhalla scootie-ppp dbus-system modemmanager"

is_non_bus() {
    for n in $non_bus; do
        [ "$n" = "$1" ] && return 0
    done
    return 1
}

frags=0
longruns=0
oneshots=0
buses=0
fail=0

fail() {
    echo "FAIL: $*" >&2
    fail=1
}

# `find` over the fragment directories, not a fixed list of recipes: a new
# service recipe's fragment is covered without editing this script.
for typefile in $(find "$meta/recipes-core" -type f -name type -path '*/files/s6-rc/*' | sort); do
    dir=${typefile%/*}
    name=${dir##*/}
    type=$(cat "$typefile") || { fail "$dir: unreadable type"; continue; }
    case "$type" in
        bundle) continue ;;
        longrun) longruns=$((longruns + 1)) ;;
        oneshot) oneshots=$((oneshots + 1)) ;;
        *) fail "$dir: unknown type '$type'"; continue ;;
    esac
    frags=$((frags + 1))

    deps=
    if [ -f "$dir/dependencies" ]; then
        deps=$(cat "$dir/dependencies")
    fi

    # 1. restart pacing: longruns either ship a custom `finish` or rely on the
    #    default `scootie-restart-delay` synthesized by scootie_s6_service.bbclass
    #    (or the recipe's own do_install) and scootie-s6-rc.inc.
    if [ "$type" = longrun ]; then
        recipe_dir=${dir%/files/s6-rc/*}
        recipe_bb="$recipe_dir/${recipe_dir##*/}.bb"
        if [ -f "$dir/finish" ]; then
            canonical=$(printf '#!/bin/sh\nexec /usr/bin/scootie-restart-delay "$@"')
            if [ "$(cat "$dir/finish")" = "$canonical" ]; then
                fail "$name: redundant default finish script (synthesized automatically; remove $dir/finish)"
            fi
        elif [ -f "$recipe_bb" ]; then
            if ! grep -qE 'inherit[[:space:]].*scootie_s6_service|scootie-restart-delay' "$recipe_bb"; then
                fail "$name: longrun has no finish and $recipe_bb neither inherits scootie_s6_service nor synthesizes scootie-restart-delay"
            fi
        else
            fail "$name: longrun has no finish and no matching recipe $recipe_bb"
        fi
    fi

    # 2. readiness: every bus client waits for the barrier.
    if ! is_non_bus "$name"; then
        buses=$((buses + 1))
        case " $(echo "$deps" | tr '\n' ' ') " in
            *" scootie-bus-ready "*) ;;
            *) fail "$name: bus client does not name scootie-bus-ready in dependencies" ;;
        esac
    fi

    # 3. shell fragments parse. execline scripts are not sh and are skipped.
    for script in run up finish; do
        [ -f "$dir/$script" ] || continue
        first=$(head -n 1 "$dir/$script" 2>/dev/null || true)
        case "$first" in
            '#!/bin/sh'|'#!/usr/bin/env sh'|'#!/bin/bash')
                sh -n "$dir/$script" || fail "$name: $script does not parse (sh -n)"
                ;;
        esac
    done

    # 4. `up`/`down` are execline, never shell. s6-rc-compile stores line 1 as
    #    the interpreter and parses the rest as execline; a shell body therefore
    #    becomes an attempt to exec its first word.
    for script in up down; do
        [ -f "$dir/$script" ] || continue
        first=$(head -n 1 "$dir/$script" 2>/dev/null || true)
        case "$first" in
            '#!/usr/bin/execlineb'|'#!/usr/bin/execlineb -P') ;;
            *) fail "$name: $script does not start with #!/usr/bin/execlineb (first line: '$first'); s6-rc compiles it as execline and a shell script fails the boot" ;;
        esac
        # Column-0 shell constructs are the fatal shape. Indented shell inside a
        # quoted `sh -c "..."` argument is legal execline and must not be flagged.
        if awk 'NR == 1 { next }
                /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
                /^[A-Za-z_][A-Za-z0-9_]*=/ { print; exit 1 }
                /^(if|then|else|elif|fi|while|do|done|for|case|esac|until)([[:space:]]|$)/ { print; exit 1 }
                /^\[/ { print; exit 1 }' "$dir/$script" >/dev/null 2>&1; then
            :
        else
            fail "$name: $script contains POSIX-shell syntax at column 0 (e.g. '$(awk 'NR>1 && /^[A-Za-z_][A-Za-z0-9_]*=/ {print; exit}' "$dir/$script")')"
        fi
    done
done

# The barrier itself: an oneshot that depends on the broker and nothing depends
# on accidentally. Without this file the readiness edge above is unenforceable.
ready=$meta/recipes-core/scootie-supervisor/files/s6-rc/source/scootie-bus-ready
[ -f "$ready/type" ] || fail "scootie-bus-ready fragment is missing"
[ -f "$ready/up" ] || fail "scootie-bus-ready has no up script"
[ "$(cat "$ready/type" 2>/dev/null)" = oneshot ] || fail "scootie-bus-ready must be an oneshot"
grep -qx 'scootie-bus' "$ready/dependencies" 2>/dev/null ||
    fail "scootie-bus-ready must depend on scootie-bus"
grep -qx 'scootie-early' "$meta/recipes-core/scootie-supervisor/files/s6-rc/source/scootie-bus/dependencies" 2>/dev/null ||
    fail "the broker fragment must still depend on scootie-early (the /data mount)"
[ -x "$meta/recipes-core/scootie-supervisor/files/bin/scootie-restart-delay" ] ||
    fail "the shared finish helper is missing or not executable"
grep -q 'scootie-restart-delay' "$meta/classes/scootie_s6_service.bbclass" 2>/dev/null ||
    fail "scootie_s6_service.bbclass does not synthesize the default scootie-restart-delay finish"
grep -q 'scootie-restart-delay' "$meta/recipes-core/images/scootie-s6-rc.inc" 2>/dev/null ||
    fail "scootie-s6-rc.inc does not synthesize the default scootie-restart-delay finish"
[ -x "$meta/recipes-core/scootie-supervisor/files/bin/scootie-bus-ready" ] ||
    fail "the bus-readiness helper is missing or not executable (its up wrapper execs it)"

# The readiness probe itself. A static read cannot tell a live listening
# socket from a stale file left by a crashed broker; this can.
if [ "$self_test" -eq 1 ]; then
    if ! command -v python3 >/dev/null 2>&1; then
        echo "skip: python3 absent; the readiness probe was not exercised" >&2
    else
        tmp=$(mktemp -d)
        python3 - "$tmp/bus.sock" <<'PROBE' &
import socket, sys, time
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen(1)
time.sleep(10)
PROBE
        pid=$!
        i=0
        while [ ! -e "$tmp/bus.sock" ] && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
        helper=$meta/recipes-core/scootie-supervisor/files/bin/scootie-bus-ready
        SCOOTIE_BUS_SOCKET=$tmp/bus.sock SCOOTIE_BUS_READY_TRIES=2 sh "$helper" ||
            fail "the readiness probe did not see a live listening socket"
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
        # The socket file is deliberately left behind (a crash does that): the
        # probe must reject it because nothing is listening, not accept the path.
        if [ -e "$tmp/bus.sock" ]; then
            if SCOOTIE_BUS_SOCKET=$tmp/bus.sock SCOOTIE_BUS_READY_TRIES=1 sh "$helper" 2>/dev/null; then
                fail "the readiness probe accepted a stale socket file"
            fi
        fi
        # Timeout: no socket at all, one tick, must fail (the bounded-wait path).
        if SCOOTIE_BUS_SOCKET=$tmp/absent.sock SCOOTIE_BUS_READY_TRIES=1 sh "$helper" 2>/dev/null; then
            fail "the readiness probe reported ready for a socket that never existed"
        fi
        rm -rf "$tmp"
    fi
fi

[ "$fail" -eq 0 ] || exit 1
echo "ok: $frags fragments ($longruns longruns, $oneshots oneshots), $buses bus clients behind scootie-bus-ready"
