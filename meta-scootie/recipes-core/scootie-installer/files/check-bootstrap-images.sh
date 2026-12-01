#!/bin/sh
# check-bootstrap-images.sh — the recipe-level assertion for the bootstrap
# (installer) images, runnable on the host with no bitbake.
#
# It checks the two properties the bootstrap image must hold:
#   * common-only placement — a bootstrap image carries the common set
#     (`packagegroup-scootie-base`), never unrelated board-specific services; and
#   * the recipes still hold together structurally (the variables the image
#     class and the mender class read are set, the shared includes are present,
#     and the double-quoted strings are balanced).
#
# It is not a substitute for bitbake's own parse of the resolved recipe graph —
# that runs at image build and is recorded OPEN with its exact command. This is
# the check that can run beside the code, on any host, in a second.
#
# Run:  sh files/check-bootstrap-images.sh [repo-root]
set -u

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=${1:-$(CDPATH= cd -- "$here/../../../.." && pwd)}
imgdir="$root/meta-scootie/recipes-core/images"
pg="$root/meta-scootie/recipes-core/packagegroups/packagegroup-scootie-base.bb"

pass=0
fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; }

# Board-specific services, by package name.
board_services="scootie-vehicle scootie-battery scootie-motion scootie-ecu scootie-keycard \
scootie-modem scootie-uplink scootie-bluetooth scootie-alarm scootie-pm scootie-ui"

# assert_has NAME FILE NEEDLE
assert_has() {
    if grep -q -- "$3" "$2"; then ok "$1"; else bad "$1 (missing in $2: $3)"; fi
}

for b in mdb dbc; do
    f="$imgdir/scootie-$b-bootstrap-image.bb"
    if [ ! -r "$f" ]; then bad "bootstrap recipe exists: $f"; continue; fi
    ok "bootstrap recipe exists: $(basename "$f")"

    # The effective install set: IMAGE_INSTALL lines, comments stripped.
    installs=$(grep -E '^[^#]*IMAGE_INSTALL' "$f")

    case "$installs" in
        *'IMAGE_INSTALL = "packagegroup-scootie-base"'*)
            ok "$b bootstrap installs the common packagegroup" ;;
        *)
            bad "$b bootstrap installs the common packagegroup (common set only)" ;;
    esac

    for svc in $board_services; do
        # MDB bootstrap explicitly requires scootie-bluetooth for the nRF52
        # 2-minute check-in watchdog (BLE-02); DBC has no nRF52.
        if [ "$b" = mdb ] && [ "$svc" = scootie-bluetooth ]; then
            continue
        fi
        case "$installs" in
            *"$svc"*) bad "$b bootstrap installs the board service $svc" ;;
        esac
    done
    if [ "$b" = mdb ]; then
        case "$installs" in
            *scootie-bluetooth*) ok "mdb bootstrap installs scootie-bluetooth for nRF52 2-min check-in" ;;
            *) bad "mdb bootstrap missing scootie-bluetooth for nRF52 2-min check-in" ;;
        esac
        ok "mdb bootstrap installs no other board-specific service"
    else
        ok "$b bootstrap installs no board-specific service"
    fi

    assert_has "$b bootstrap requires the s6-rc inc" "$f" 'require scootie-s6-rc.inc'
    assert_has "$b bootstrap requires the volatile-paths inc" "$f" 'require scootie-volatile-paths.inc'
    assert_has "$b bootstrap inherits core-image" "$f" 'inherit core-image'
    assert_has "$b bootstrap names its artefact" "$f" 'MENDER_ARTIFACT_NAME = "scootie-${MACHINE}-bootstrap-${SCOOTIE_VERSION}"'

    # Structural sanity: bitbake's double-quoted strings must balance.
    n=$(tr -cd '"' < "$f" | wc -c)
    if [ $((n % 2)) -eq 0 ]; then
        ok "$b bootstrap double-quoted strings balance"
    else
        bad "$b bootstrap double-quoted strings balance ($n quotes)"
    fi

    # Absent list: no dropped component sneaks into the installer image.
    if grep -Eq 'valkey|redis|hiredis|lsc|data-server|systemd|journald' "$f"; then
        bad "$b bootstrap mentions a dropped component (absent list)"
    else
        ok "$b bootstrap is clear of the absent list"
    fi
done

# The shared base packagegroup itself is common-only.
if [ -r "$pg" ]; then
    rdeps=$(grep -E '^[^#]*RDEPENDS' "$pg")
    for svc in $board_services; do
        case "$rdeps" in
            *"$svc"*) bad "packagegroup-scootie-base names board service $svc" ;;
        esac
    done
    ok "packagegroup-scootie-base is common-only"
else
    bad "packagegroup-scootie-base exists: $pg"
fi

printf '\n%s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
