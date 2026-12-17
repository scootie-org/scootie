#!/bin/sh
# test-host.sh — run all host-side meta-scootie and tooling test scripts.
#
# Usage: tools/test-host.sh [--strict]
#   --strict  fail instead of skipping when external host tools (zck, busybox,
#             e2fsprogs) are absent (used in CI).
set -u

strict=0
while [ $# -gt 0 ]; do
    case "$1" in
        --strict) strict=1; shift ;;
        *) echo "usage: $0 [--strict]" >&2; exit 2 ;;
    esac
done

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT" || exit 1

passed=0
skipped=0
failed=0

run_test() {
    name=$1
    shift
    printf '== %s\n' "$name"
    if "$@"; then
        passed=$((passed + 1))
        printf 'ok    %s\n' "$name"
    else
        failed=$((failed + 1))
        printf 'FAIL  %s\n' "$name" >&2
    fi
}

require_cmds() {
    missing=
    for cmd in "$@"; do
        if ! command -v "$cmd" >/dev/null 2>&1; then
            missing="$missing $cmd"
        fi
    done
    if [ -n "$missing" ]; then
        printf '%s\n' "${missing# }"
        return 1
    fi
    return 0
}

run_if_cmds() {
    name=$1
    cmds=$2
    shift 2
    # shellcheck disable=SC2086
    if missing=$(require_cmds $cmds); then
        run_test "$name" "$@"
    elif [ "$strict" -eq 1 ]; then
        failed=$((failed + 1))
        printf 'FAIL  %s (missing required host tools: %s)\n' "$name" "$missing" >&2
    else
        skipped=$((skipped + 1))
        printf 'SKIP  %s (missing host tools: %s)\n' "$name" "$missing"
    fi
}

# Shell syntax checks
run_test "shell syntax checks" sh -c '
    bash -n ./tools/ci-build.sh ./tools/build-version.sh ./tools/verify.sh &&
    sh -n ./tools/test-host.sh ./tools/check-s6-fragments.sh
'

# 1-6: existing CI host tests
run_test "check-s6-fragments" ./tools/check-s6-fragments.sh --self-test
run_test "test-build-version" python3 ./tools/test-build-version.py -v
run_if_cmds "test-mkfs-slot" "mkfs.ext4 debugfs" python3 ./tools/test-mkfs-slot.py -v
run_test "test-update-release-index" python3 ./tools/test-update-release-index.py -v
run_test "test_chrony_conf" python3 ./meta-scootie/recipes-support/chrony/tests/test_chrony_conf.py -v
run_test "test-swupdate-config" python3 ./meta-scootie/recipes-support/swupdate/test-swupdate-config.py -v

# 7-14: previously unwired host tests
run_if_cmds "test-release-publish" "zck unzck mkfs.ext4 debugfs" python3 ./tools/test-release-publish.py -v
run_test "test_applets" python3 ./meta-scootie/recipes-core/scootie-applets/tests/test_applets.py -v
run_test "test_maps" python3 ./meta-scootie/recipes-core/scootie-maps/tests/test_maps.py -v
run_test "test_device" python3 ./meta-scootie/recipes-core/scootie-gpsd/tests/test_device.py -v
run_test "test_ppp_service" python3 ./meta-scootie/recipes-core/scootie-link/tests/test_ppp_service.py -v
run_if_cmds "test_dbc_standalone" "busybox" python3 ./meta-scootie/recipes-core/scootie-supervisor/tests/test_dbc_standalone.py -v
run_if_cmds "test_hwclock" "busybox" python3 ./meta-scootie/recipes-core/scootie-supervisor/tests/test_hwclock.py -v

if [ "$(id -u)" -eq 0 ]; then
    run_test "test-grow-data (root)" sh ./meta-scootie/recipes-core/scootie-supervisor/files/test-grow-data.sh
elif [ -e /dev/loop-control ] && command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
    run_test "test-grow-data (sudo)" sudo -n sh ./meta-scootie/recipes-core/scootie-supervisor/files/test-grow-data.sh
else
    run_test "test-grow-data (non-root)" sh ./meta-scootie/recipes-core/scootie-supervisor/files/test-grow-data.sh
fi

run_test "test-installer" sh ./meta-scootie/recipes-core/scootie-installer/files/test-installer.sh

echo
printf 'HOST TESTS SUMMARY: %d passed, %d skipped, %d failed\n' "$passed" "$skipped" "$failed"
[ "$failed" -eq 0 ]
