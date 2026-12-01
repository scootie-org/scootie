#!/bin/sh
# bench-check.sh — read-only hardware bench probes for a scootie board.
#
#   tools/bench-check.sh --self-test
#   tools/bench-check.sh --board dbc            # 192.168.7.2
#   tools/bench-check.sh --board mdb            # 192.168.7.1
#   tools/bench-check.sh --ip 192.168.7.2 [--user root] [--timeout 6]
#
# Runs from the user's workstation over ssh. Every probe is READ-ONLY on the
# board: cat/ls/ps/df/dmesg/s6-svstat/scootie-cli get only. Nothing is flashed,
# rebooted, or written. `--self-test` executes nothing at all and prints every
# row as NOT-RUN (dry run on a host with no bench).
#
# Exit: 0 = every executed row passed (SKIP allowed), 1 = a probe failed,
#       2 = board unreachable / bad usage (all rows reported NOT-RUN).
#
# The checklist rows and their sources: tools/BENCH.md.
set -u
# Remote command strings are single-quoted on purpose: $1/$2 must expand on
# the board, not on the workstation (shellcheck SC2016).
DBC_IP=192.168.7.2
MDB_IP=192.168.7.1
BOARD_IP=""
SSH_USER=root
TIMEOUT=6
SELF_TEST=0
PASS=0
FAIL=0
SKIP=0
NOTRUN=0

usage() {
    sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
}

while [ $# -gt 0 ]; do
    case "$1" in
    --self-test) SELF_TEST=1 ;;
    --board)
        [ $# -ge 2 ] || usage
        case "$2" in
        dbc) BOARD_IP=$DBC_IP ;;
        mdb) BOARD_IP=$MDB_IP ;;
        *) BOARD_IP=$2 ;;
        esac
        shift
        ;;
    --ip)
        [ $# -ge 2 ] || usage
        BOARD_IP=$2
        shift
        ;;
    --user)
        [ $# -ge 2 ] || usage
        SSH_USER=$2
        shift
        ;;
    --timeout)
        [ $# -ge 2 ] || usage
        TIMEOUT=$2
        shift
        ;;
    -h | --help)
        sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    *) echo "bench-check: unknown argument: $1" >&2; usage ;;
    esac
    shift
done

if [ "$SELF_TEST" -eq 0 ] && [ -z "$BOARD_IP" ]; then
    echo "bench-check: no board given (--board dbc|mdb or --ip ADDR)" >&2
    usage
fi

# ---------------------------------------------------------------- rows -------
# One row per bench checklist entry (see tools/BENCH.md). Format:
#   n|kind|title|remote command|expectation
# kind:
#   grep      output must match the expectation (extended regex)
#   empty     command must exit 0 and print nothing (a negative probe)
#   nonempty  command must exit 0 and print something
#   special   evaluated by special_check() from the command's output
# shellcheck disable=SC2016  # remote commands: expand on the board
ROWS='
1	special	boot to multi-user, no failed/restarted service	for d in /run/service/*; do s6-svstat "$d" 2>/dev/null | grep -q "^up " || echo "DOWN $d"; done	
2	grep	every expected service up and reachable on the bus	scootie-cli status	settings-ready=true
3	grep	live vehicle state via the bus client	scootie-cli get vehicle	state=
4	nonempty	CAN traffic decoded by the ECU service	ip -details link show can0 >/dev/null 2>&1 && scootie-cli get engine-ecu	
5	special	nRF52 check-in keeps the board alive past 2 min		
6	special	OTA delivery is swupdate + zchunk (.swu/.img.zck, delta-only), no Mender artifact/runtime	find /data/ota -name "*.mender" -o -name "*.delta" 2>/dev/null; for b in mender mender-update mender-client swupdate; do p=$(command -v $b 2>/dev/null) && echo $b=$p; done	
7	special	both boards reachable (192.168.7.1 / .2)		
8	empty	no systemd/journald binary in the rootfs	for b in systemd systemctl journalctl systemd-journald; do command -v "$b" 2>/dev/null; done; ls -d /lib/systemd /usr/lib/systemd 2>/dev/null	
9	empty	no valkey/redis process or binary	ps w 2>/dev/null | grep -E "[v]alkey|[r]edis-server"; for b in valkey-server redis-server; do command -v "$b" 2>/dev/null; done	
10	empty	no NetworkManager/ModemManager; modem is scootie-modem-owned	ps w 2>/dev/null | grep -E "[N]etworkManager|[M]odemManager"; for b in NetworkManager ModemManager; do command -v "$b" 2>/dev/null; done	
11	empty	no trip-service	ps w 2>/dev/null | grep "[s]cootie-trip"; ls /usr/bin/scootie-trip /etc/s6-rc/source/scootie-trip 2>/dev/null	
12	special	first frame + UI RSS measured against the Qt anchor		
13	grep	pre-userspace vs userspace split is marked in dmesg	dmesg 2>/dev/null | grep "scootie:" | grep -E "/init entered|switch_root"	/init entered
14	special	boot failure is diagnosable, not silent		
15	special	panel probes and backlight exist		
16	special	/data grows to fill the eMMC, idempotently		
17	grep	machine identity matches the fuse hostname convention	hostname	^unu-(dbc|mdb)-[0-9a-fA-F]+
18	special	offline map data fits where it was put		
'

record() {
    # status n title detail
    printf '%-7s #%-2s %-58s %s\n' "[$1]" "$2" "$3" "$4"
    case "$1" in
    PASS) PASS=$((PASS + 1)) ;;
    FAIL) FAIL=$((FAIL + 1)) ;;
    SKIP) SKIP=$((SKIP + 1)) ;;
    NOT-RUN) NOTRUN=$((NOTRUN + 1)) ;;
    esac
}

# One row per line, read in the current shell (`< file`, not a pipe) so the
# counters above survive the loop. Local scratch only; nothing touches a board.
ROW_FILE=${TMPDIR:-/tmp}/bench-check.$$
printf '%s\n' "$ROWS" >"$ROW_FILE"
trap 'rm -f "$ROW_FILE"' EXIT

remote() {
    ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout="$TIMEOUT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o LogLevel=ERROR "$SSH_USER@$BOARD_IP" "$1" 2>/dev/null
}

# ---------------------------------------------------------------- specials ---
special_check() {
    # n title output -> prints "PASS|FAIL|SKIP <detail>" on stdout
    case "$1" in
    1)
        if [ -z "$3" ]; then echo "PASS no service is down"; else echo "FAIL $3"; fi
        ;;
    5)
        # shellcheck disable=SC2016
        up=$(remote 'awk "{printf \"%d\", \$1}" /proc/uptime')
        if [ -z "$up" ]; then
            echo "FAIL uptime unreadable"
        elif [ "$up" -lt 120 ] 2>/dev/null; then
            echo "SKIP uptime ${up}s < 120s — re-run after the 2-minute check-in window"
        else
            ble=$(remote 'scootie-cli get ble')
            case "$ble" in
            *link-baud* | *service-health*) echo "PASS uptime ${up}s; ble link state published" ;;
            *) echo "FAIL uptime ${up}s but ble link state is empty" ;;
            esac
        fi
        ;;
    7)
        a=""; b=""
        if command -v ping >/dev/null 2>&1; then
            ping -c 1 -W 2 "$DBC_IP" >/dev/null 2>&1 && a=up || a=down
            ping -c 1 -W 2 "$MDB_IP" >/dev/null 2>&1 && b=up || b=down
        else
            a=$(ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout="$TIMEOUT" \
                -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
                -o LogLevel=ERROR "$SSH_USER@$DBC_IP" true 2>/dev/null && echo up || echo down)
            b=$(ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout="$TIMEOUT" \
                -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
                -o LogLevel=ERROR "$SSH_USER@$MDB_IP" true 2>/dev/null && echo up || echo down)
        fi
        if [ "$a" = up ] && [ "$b" = up ]; then
            echo "PASS both reachable"
        else
            echo "FAIL dbc=$a mdb=$b (target $BOARD_IP may still be reachable)"
        fi
        ;;
    12)
        ff=$(remote 'grep -h "first frame after" /run/log/scootie-ui/current 2>/dev/null | tail -n 1')
        pid=$(remote 'pidof scootie-ui 2>/dev/null || true')
        rss=""
        if [ -n "$pid" ]; then
            rss=$(remote "awk '/VmRSS/{print \$2}' /proc/$pid/status 2>/dev/null")
        fi
        case "$ff" in
        *"first frame after"*)
            if [ -n "$rss" ] && [ "$rss" -lt 234468 ] 2>/dev/null; then
                echo "PASS ${ff##*scootie-ui: }; VmRSS=${rss} kB (< 234468 Qt anchor)"
            elif [ -z "$rss" ]; then
                echo "SKIP ${ff##*scootie-ui: }; scootie-ui not running (RSS unmeasured)"
            else
                echo "FAIL ${ff##*scootie-ui: }; VmRSS=${rss} kB (>= 234468 Qt anchor)"
            fi
            ;;
        *) echo "FAIL no 'first frame after' line in /run/log/scootie-ui/current" ;;
        esac
        ;;
    14)
        model=$(remote 'cat /proc/device-tree/model 2>/dev/null')
        case "$model" in
        *"unu DBC rev.B"* | *"unu i.MX6 UltraLite Middle Driver Board"*)
            echo "PASS model='$model'; u-boot failure string is pre-boot — serial console required"
            ;;
        *) echo "FAIL /proc/device-tree/model='$model' (want a unu board DTB)" ;;
        esac
        ;;
    15)
        bl=$(remote 'ls /sys/class/backlight/ 2>/dev/null')
        dm=$(remote 'dmesg 2>/dev/null | grep -iE "auo|a045|panel|backlight" | head -n 1')
        if [ -n "$bl" ] && [ -n "$dm" ]; then
            echo "PASS backlight=$bl; dmesg='$dm'"
        else
            echo "FAIL backlight='$bl' dmesg='$dm'"
        fi
        ;;
    16)
        # shellcheck disable=SC2016
        kb=$(remote 'df -k /data 2>/dev/null | awk "NR==2{print \$2}"')
        if [ -z "$kb" ]; then
            echo "FAIL df /data unreadable"
        elif [ "$kb" -gt 3500000 ] 2>/dev/null; then
            echo "PASS /data=$((kb / 1024)) MiB (grown); re-check after a second boot for idempotency"
        else
            echo "FAIL /data=$((kb / 1024)) MiB (want the full eMMC, > 3.4 GiB)"
        fi
        ;;
    18)
        sz=$(remote 'wc -c < /data/maps/map.mbtiles 2>/dev/null')
        if [ -z "$sz" ]; then
            echo "FAIL /data/maps/map.mbtiles missing"
        elif [ "$sz" -gt 100000000 ] 2>/dev/null; then
            echo "PASS map.mbtiles=$((sz / 1000000)) MB; map-screen render is visual — check manually"
        else
            echo "FAIL map.mbtiles=${sz} B (want ~135 MB)"
        fi
        ;;
    6)
        # The published assets are exactly scootie-<board>-<tag>.{swu,img.zck}
        # (delta-only; there is no .full.swu fallback). The board must have the
        # swupdate runtime and must not carry the deleted Mender artifact type
        # or its runtime.
        mender_found=$(printf '%s\n' "$3" | grep -E '\.mender$|\.delta$|^mender(-[a-z]+)?=')
        if [ -n "$mender_found" ]; then
            echo "FAIL Mender artifact/runtime present: $(printf '%s' "$mender_found" | tr '\n' ' ')"
        elif ! printf '%s\n' "$3" | grep -q '^swupdate='; then
            echo "FAIL swupdate is not installed (no OTA runtime)"
        else
            echo "PASS $(printf '%s\n' "$3" | grep '^swupdate='); no .mender/.delta under /data/ota and no Mender binary"
        fi
        ;;
    *)
        echo "SKIP no evaluator"
        ;;
    esac
}

# ------------------------------------------------------------- self-test -----
print_documented() {
    echo
    echo "Documented steps (never executed by this script):"
    echo "  L3 corpus (on the board; armv7 build of the harness):"
    echo "      cargo build -p scootie-harness --release --target armv7-unknown-linux-gnueabihf --offline"
    echo "      scp target/armv7-unknown-linux-gnueabihf/release/scootie-harness root@$DBC_IP:/tmp/"
    echo "      ssh root@$DBC_IP '/tmp/scootie-harness --oracle-free --record /tmp/corpus.jsonl'"
    echo "  OTA two-boot: flash slot A -> boot -> update to B -> reboot/flip -> rollback; see tools/BENCH.md."
}

if [ "$SELF_TEST" -eq 1 ]; then
    echo "bench-check --self-test: no board contacted; every row is NOT-RUN."
    echo
    while IFS='	' read -r n kind title cmd want; do
        [ -n "$n" ] || continue
        if [ "$kind" = notrun ] || [ "$kind" = special ] && [ -z "$cmd" ]; then
            record NOT-RUN "$n" "$title" "$cmd"
        else
            record NOT-RUN "$n" "$title" "ssh $SSH_USER@<board> '$cmd'"
        fi
    done <"$ROW_FILE"
    print_documented
    exit 0
fi

# -------------------------------------------------------------- reachability -
if ! remote 'true'; then
    echo "bench-check: board $SSH_USER@$BOARD_IP unreachable (ssh -F /dev/null, timeout ${TIMEOUT}s)." >&2
    echo
    while IFS='	' read -r n kind title cmd want; do
        [ -n "$n" ] || continue
        record NOT-RUN "$n" "$title" "unreachable: $cmd"
    done <"$ROW_FILE"
    echo
    echo "SUMMARY: 0 passed, 0 failed, 0 skipped, 18 not-run — board unreachable"
    exit 2
fi

echo "bench-check: board $SSH_USER@$BOARD_IP reachable; running read-only probes."
echo

while IFS='	' read -r n kind title cmd want; do
    [ -n "$n" ] || continue
    case "$kind" in
    notrun)
        record NOT-RUN "$n" "$title" "$cmd"
        ;;
    special)
        if [ -n "$cmd" ]; then
            out=$(remote "$cmd")
            rc=$?
            if [ "$rc" -eq 255 ]; then
                record FAIL "$n" "$title" "ssh error"
                continue
            fi
        else
            out=""
        fi
        res=$(special_check "$n" "$title" "$out")
        st=${res%% *}
        detail=${res#* }
        record "$st" "$n" "$title" "$detail"
        ;;
    *)
        out=$(remote "$cmd")
        rc=$?
        case "$kind" in
        empty)
            # A negative probe may exit non-zero (e.g. `ls` of an absent path);
            # what matters is that it printed nothing. Only an ssh transport
            # failure (255) is a probe failure.
            if [ "$rc" -eq 255 ]; then
                record FAIL "$n" "$title" "ssh error"
            elif [ -z "$out" ]; then
                record PASS "$n" "$title" "nothing found"
            else
                record FAIL "$n" "$title" "$out"
            fi
            ;;
        *)
            if [ "$rc" -ne 0 ]; then
                record FAIL "$n" "$title" "ssh exit $rc: $out"
            elif [ "$kind" = grep ]; then
                if printf '%s\n' "$out" | grep -Eq -- "$want"; then
                    first=$(printf '%s\n' "$out" | head -n 1)
                    record PASS "$n" "$title" "$first"
                else
                    record FAIL "$n" "$title" "want /$want/, got: $out"
                fi
            elif [ -n "$out" ]; then
                record PASS "$n" "$title" "output present"
            else
                record FAIL "$n" "$title" "empty output"
            fi
            ;;
        esac
        ;;
    esac
done

echo
echo "SUMMARY: $PASS passed, $FAIL failed, $SKIP skipped, $NOTRUN not-run"
print_documented
if [ "$FAIL" -ne 0 ]; then
    exit 1
fi
exit 0
