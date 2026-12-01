#!/bin/sh
# test-installer.sh — host-side unit tests for the factory/installer mechanics.
#
# Runs with the stock POSIX shell, needs no board and no bitbake. Expected
# values are hardcoded board geometry literals checked independently against
# the installer output. Run:  sh files/test-installer.sh
set -u

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
firstboot="$here/scootie-firstboot"
installer="$here/scootie-installer"

pass=0
fail=0
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

ok()   { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad()  { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; }

# assert_eq NAME EXPECTED ACTUAL
assert_eq() {
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want [$2] got [$3])"; fi
}
# assert_contains NAME NEEDLE HAYSTACK
assert_contains() {
    case "$3" in *"$2"*) ok "$1" ;; *) bad "$1 (missing [$2])" ;; esac
}
# assert_status NAME EXPECTED_STATUS ACTUAL_STATUS
assert_status() {
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (want exit $2 got $3)"; fi
}

# ---------------------------------------------------------------- firstboot --
fb_store="$tmp/store"
mkdir -p "$fb_store"

out=$("$firstboot" --store "$fb_store" --run-id run1 --version 1.2.3 2>&1) || true
assert_contains "firstboot dry-run announces no writes" "dry-run, no changes" "$out"
if [ -e "$fb_store/.scootie-first-boot" ]; then
    bad "firstboot dry-run writes nothing"
else
    ok "firstboot dry-run writes nothing"
fi

out=$("$firstboot" --store "$fb_store" --run-id run1 --version 1.2.3 --apply 2>&1) || true
assert_contains "firstboot apply creates the marker" "created" "$out"
[ -f "$fb_store/.scootie-first-boot" ] && ok "firstboot marker exists" || bad "firstboot marker exists"
assert_contains "firstboot marker records the run-id" "run-id=run1" "$(cat "$fb_store/.scootie-first-boot")"
assert_contains "firstboot marker records the version" "version=1.2.3" "$(cat "$fb_store/.scootie-first-boot")"

# Idempotence: a second run — a reboot, or an OTA re-run — must be a no-op and
# must not rewrite the marker.
before=$(cat "$fb_store/.scootie-first-boot")
out=$("$firstboot" --store "$fb_store" --run-id run2 --version 9.9.9 --apply 2>&1); rc=$?
assert_status "firstboot second run exits 0" 0 "$rc"
assert_contains "firstboot second run is a no-op" "already-done" "$out"
assert_eq "firstboot second run leaves the marker untouched" "$before" "$(cat "$fb_store/.scootie-first-boot")"

if ls "$fb_store"/.scootie-first-boot.tmp.* >/dev/null 2>&1; then
    bad "firstboot leaves no temp file behind"
else
    ok "firstboot leaves no temp file behind"
fi

# ---------------------------------------------------------------- installer --
# Fixtures. The DBC's env device/offset/size are the literals of
# installer/assets/tools/fw_env-dbc.config:22.
cat > "$tmp/fw_env-dbc.config" <<'EOF'
# Configuration file for fw_(printenv/setenv)
/dev/mmcblk3		0xE0000		0x2000
EOF
printf 'mender_boot_part=3\nbootcount=0\n' > "$tmp/env-active-b"
printf 'mender_boot_part=2\nbootcount=0\n' > "$tmp/env-active-a"

out=$("$installer" --board dbc --fw-env "$tmp/fw_env-dbc.config" --env "$tmp/env-active-b" 2>&1)
assert_contains "installer reads the DBC env device" "device=/dev/mmcblk3" "$out"
assert_contains "installer reads the fw_env offset" "offset=0xE0000" "$out"
# Active B (mender_boot_part=3) → inactive is A = /dev/mmcblk3p2
# (meta-scootie/conf/machine/scootie-dbc.conf:47).
assert_contains "installer picks active slot B" "active-slot=B (/dev/mmcblk3p3)" "$out"
assert_contains "installer picks inactive slot A" "inactive-slot=A (/dev/mmcblk3p2)" "$out"
assert_contains "installer flips the env to A" "mender_boot_part=2" "$out"
assert_contains "installer transfer is ssh" "transport=ssh, data-server=absent" "$out"
assert_contains "installer drops lsc for DBC power" "lsc=absent" "$out"

# Active A → inactive B = /dev/mmcblk3p3 (scootie-dbc.conf:48).
out=$("$installer" --board dbc --fw-env "$tmp/fw_env-dbc.config" --env "$tmp/env-active-a" 2>&1)
assert_contains "installer picks inactive slot B" "inactive-slot=B (/dev/mmcblk3p3)" "$out"
assert_contains "installer flips the env to B" "mender_boot_part=3" "$out"

# MDB: env device /dev/mmcblk1 (installer/assets/tools/fw_env.config:22,
# meta-scootie/conf/machine/scootie-mdb.conf:37).
cat > "$tmp/fw_env-mdb.config" <<'EOF'
/dev/mmcblk1		0xE0000		0x2000
EOF
out=$("$installer" --board mdb --fw-env "$tmp/fw_env-mdb.config" --env "$tmp/env-active-a" 2>&1)
assert_contains "installer plans the MDB board" "device=/dev/mmcblk1" "$out"

# Safety: an fw_env naming the wrong flash must be refused, not trusted.
cat > "$tmp/fw_env-wrong" <<'EOF'
/dev/mmcblk1		0xE0000		0x2000
EOF
"$installer" --board dbc --fw-env "$tmp/fw_env-wrong" --env "$tmp/env-active-a" >/dev/null 2>&1
assert_status "installer refuses a mismatched fw_env device" 3 "$?"

# Safety: apply on a host (slot partition absent) must refuse.
"$installer" --board dbc --fw-env "$tmp/fw_env-dbc.config" --env "$tmp/env-active-b" --apply >/dev/null 2>&1
assert_status "installer refuses to apply without the slot device" 3 "$?"

# Safety: an env with no mender_boot_part is refused.
printf 'bootcount=0\n' > "$tmp/env-empty"
"$installer" --board dbc --fw-env "$tmp/fw_env-dbc.config" --env "$tmp/env-empty" >/dev/null 2>&1
assert_status "installer refuses an env with no slot" 3 "$?"

# Safety: an implausible slot value is refused.
printf 'mender_boot_part=7\n' > "$tmp/env-bad"
"$installer" --board dbc --fw-env "$tmp/fw_env-dbc.config" --env "$tmp/env-bad" >/dev/null 2>&1
assert_status "installer refuses an implausible slot" 3 "$?"

# ------------------------------------------------------------- absent list --
# The installer must not reintroduce what the new set dropped. The
# names may appear in the prose that records their absence ("lsc=absent"), so an
# invocation is what is checked: a `tool` word in a non-comment line, not
# immediately followed by `=`.
code=$(grep -vE '^[[:space:]]*#' "$installer" "$firstboot")
for tool in lsc data-server valkey redis hiredis; do
    if printf '%s\n' "$code" | grep -Eq "(^|[^-[:alnum:]_])$tool([[:space:]]|\$)"; then
        bad "installer scripts do not invoke $tool"
    else
        ok "installer scripts do not invoke $tool"
    fi
done

# ------------------------------------------------------------------ summary --
printf '\n%s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
