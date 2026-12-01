#!/bin/sh
# check-build-host-paths.sh — fail if a rootfs carries a build-host path.
#
#   check-build-host-paths.sh <rootfs> [<this-build tmpdir> ...]
#
# The shipped rootfs must name nothing that exists only on the build host. Two
# defects of exactly this shape have shipped, both from a *build-time* step that
# generated content read on the board:
#
#   * the compiled s6-rc database embedding the native s6-rc-compile's staging
#     libexec path, so every oneshot exited 111 ("unable to spawn
#     /work/build-dbc/tmp/work/x86_64-linux/s6-rc-native/0.7.0.0/recipe-sysroot-native/usr/libexec/s6-rc-oneshot-run")
#     and the default bundle stopped before the UI;
#   * a RUNPATH in the UI binary, baked from the build tree by
#     crates/scootie-ui/build.rs.
#
# One search finds both: an ELF's DT_RUNPATH is an ordinary string in the file's
# .dynstr, so a text search reads it like any other content. (This is stated
# because it is the interesting claim: the check that catches generated *scripts*
# also catches a *binary's* rpath, and it is tested that way.)
#
# What is searched, and why these:
#
#   /work/   the kas-container mount root. Inside the container every build dir on
#            this host lives under it, so this is what catches a path baked from
#            *another* build dir — which is how the s6-rc defect actually spread:
#            the native artefact came out of the shared sstate cache, so a fresh
#            build dir's image carried /work/build-dbc/... A search for this
#            build's own ${TMPDIR} alone finds nothing in that case.
#   <tmpdir> the build's own ${TMPDIR}, passed by the caller, for a build that ran
#            outside the container (there /work means nothing).
#
# Exit: 0 clean; 1 leak(s) found, each printed to stdout; 2 usage error; 3 the
# search could not be proven to work (see the self-test below).

set -u

rootfs=${1:-}
shift || true

if [ -z "$rootfs" ] || [ ! -d "$rootfs" ]; then
    echo "usage: $0 <rootfs> [<build tmpdir> ...]" >&2
    exit 2
fi

# The -e list, built here so the caller's directories are searched too. Word
# splitting is deliberate and the values are paths OE expands (no spaces).
patterns="-e /work/"
for d in "$@"; do
    [ -n "$d" ] && patterns="$patterns -e $d"
done

# The search, as one function so the self-test and the real run are the same
# command. `find -type f` rather than `grep -r`: a rootfs can hold device nodes
# and fifos (reading /dev/zero through a recursive grep never returns) and
# symlinks out of the tree. Only regular files are read. stderr is *not*
# redirected: an unreadable file must show up in the build log, not be swallowed.
search() {
    # shellcheck disable=SC2086
    find "$1" -type f -exec grep -l -F $patterns {} +
}

# This check can legitimately find nothing, so prove it can find something first:
# plant a file carrying the pattern and require the same search to report it. A
# guard that silently searches for nothing is the failure mode it exists to
# prevent.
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
        # Name the file, and show its first offending line (truncated: an ELF
        # match can be a very long line, or binary noise).
        printf '  %s\n' "$f"
        # shellcheck disable=SC2086
        grep -m1 -a -F $patterns "$f" 2>/dev/null | cut -c1-160 | sed 's/^/      /'
    done
    exit 1
fi

echo "check-build-host-paths: $rootfs names no build-host path"
exit 0
