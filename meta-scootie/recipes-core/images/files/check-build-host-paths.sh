#!/bin/sh
# check-build-host-paths.sh — fail if any regular file in a rootfs contains
# build-host paths (/work/ or caller-supplied TMPDIRs, including ELF DT_RUNPATH).
# Usage: check-build-host-paths.sh <rootfs> [<build tmpdir> ...]
# Exit: 0 clean, 1 leaks found, 2 usage error, 3 self-test failed.

set -u

rootfs=${1:-}
shift || true

if [ -z "$rootfs" ] || [ ! -d "$rootfs" ]; then
    echo "usage: $0 <rootfs> [<build tmpdir> ...]" >&2
    exit 2
fi

patterns="-e /work/"
for d in "$@"; do
    [ -n "$d" ] && patterns="$patterns -e $d"
done

# Search only regular files (avoid device nodes, fifos, and out-of-tree symlinks).
search() {
    # shellcheck disable=SC2086
    find "$1" -type f -exec grep -l -F $patterns {} +
}

# Self-test the search against a planted match before scanning the rootfs.
probe=$(mktemp -d) || exit 3
trap 'rm -rf "$probe"' EXIT
printf 'nothing to see here\nRUNPATH=/work/build-self-test/tmp/lib\n' > "$probe/probe"
if [ -z "$(search "$probe")" ]; then
    echo "check-build-host-paths: self-test FAILED — the search did not find a planted /work/ path" >&2
    exit 3
fi
rm -rf "$probe"
trap - EXIT

hits=$(search "$rootfs")

if [ -n "$hits" ]; then
    echo "build-host path(s) in $rootfs:"
    printf '%s\n' "$hits" | while IFS= read -r f; do
        [ -n "$f" ] || continue
        printf '  %s\n' "$f"
        # shellcheck disable=SC2086
        grep -m1 -a -F $patterns "$f" 2>/dev/null | cut -c1-160 | sed 's/^/      /'
    done
    exit 1
fi

echo "check-build-host-paths: $rootfs names no build-host path"
exit 0
