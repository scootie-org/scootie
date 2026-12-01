#!/usr/bin/env bash
# Build scootie images on a remote Yocto build host.
#
#   REMOTE=user@build-host tools/build-board.sh [--dry-run] [--no-sync]
#       [--channel nightly|testing] [--version TAG] [--branch NAME] (dbc|mdb|both)
#
# Environment:
#   REMOTE              SSH target (required, e.g. user@build-host)
#   SCOOTIE_BUILD_ROOT  Workspace root on the build host (default: /srv/scootie)
#
# Syncs scootie/, meta-scootie/ and tools/ into the host's sources/, writes a
# sha256 manifest, then passes one version through SSH and Docker into kas:
#
#   cd "$SCOOTIE_BUILD_ROOT" && SCOOTIE_VERSION=<tag> KAS_BUILD_DIR=build-<board> \
#       ./kas-src/kas-container --runtime-args '-e SCOOTIE_VERSION' \
#       build sources/meta-scootie/kas/<board>.yml
#
# After a successful build it publishes exactly two release assets with
# tools/release-publish.py: scootie-<board>-<tag>.swu (sw-description + .zhr)
# and scootie-<board>-<tag>.img.zck (delta header source), plus SHA256SUMS and
# latest.json/<channel>.json under artifacts/ota/<board>/. Deltas are computed
# on the device against the active slot by zchunk; a delta with no matching
# base fetches every chunk. There is no published full-image fallback, no
# per-release predecessor, no Mender artifact and no xdelta3.
#
# `kas` runs via the vendored kas-container (5.5) wrapper driving docker
# (image ghcr.io/siemens/kas/kas:5.5), with the host's workspace bind-mounted
# as /work.
set -euo pipefail

RROOT=${SCOOTIE_BUILD_ROOT:-/srv/scootie}
SSH_OPTS=(-F /dev/null -o BatchMode=yes -o ConnectTimeout=15)
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TS=$(date -u +%Y%m%d%H%M%S)
CHANNEL=${SCOOTIE_CHANNEL:-nightly}
BRANCH=${SCOOTIE_BRANCH:-$(git -C "$HERE" symbolic-ref --quiet --short HEAD || true)}
VERSION_OVERRIDE=${SCOOTIE_VERSION:-}

DRY=0
SYNC=1
BOARDS=()
while (($#)); do
	case $1 in
	--dry-run) DRY=1 ;;
	--no-sync) SYNC=0 ;;
	--delta-from)
		echo 'build-board: --delta-from is gone: the device computes a zchunk delta' >&2
		echo 'against its active slot, so no predecessor artifact or xdelta3 is needed.' >&2
		exit 2
		;;
	--channel | --version | --branch)
		(($# >= 2)) && [[ -n $2 && $2 != --* ]] || { echo "$1 requires a value" >&2; exit 2; }
		case $1 in
		--channel) CHANNEL=$2 ;;
		--version) VERSION_OVERRIDE=$2 ;;
		--branch) BRANCH=$2 ;;
		esac
		shift
		;;
	dbc | mdb) BOARDS+=("$1") ;;
	both) BOARDS=(dbc mdb) ;;
	-h | --help) sed -n '2,28p' "$0"; exit 0 ;;
	*)
		echo "unknown argument: $1" >&2
		exit 2
		;;
	esac
	shift
done
((${#BOARDS[@]})) || {
	echo "usage: REMOTE=user@build-host $0 [--dry-run] [--no-sync] [--channel nightly|testing] [--version TAG] [--branch NAME] (dbc|mdb|both)" >&2
	exit 2
}
if ((DRY)); then
	REMOTE=${REMOTE:-user@build-host}
else
	REMOTE=${REMOTE:?set REMOTE=user@build-host}
fi

# Capture once before either board starts, including when the builds span days.
VERSION=$(SCOOTIE_VERSION="$VERSION_OVERRIDE" "$HERE/tools/build-version.sh" "$CHANNEL" "$BRANCH")

# Run a bash body on the build host (stdin, so no quoting games).
run_remote() {
	if ((DRY)); then
		printf 'ssh %s %s bash -s <<'"'"'EOF'"'"'\n%s\nEOF\n' \
			"${SSH_OPTS[*]}" "$REMOTE" "$1"
	else
		ssh "${SSH_OPTS[@]}" "$REMOTE" bash -s <<<"$1"
	fi
}

say() { printf '\n== %s\n' "$*"; }
say "version $VERSION"

# ---- sync -------------------------------------------------------------------
if ((SYNC)); then
	RSYNC=(rsync -a --delete
		--exclude 'target/' --exclude '*.profraw' --exclude '*.profdata'
		--exclude 'cache.sqlite'
		-e "ssh -F /dev/null -o BatchMode=yes")
	MANIFEST="$RROOT/logs/sync-$TS.sha256"
	for d in scootie meta-scootie tools; do
		say "sync $d -> $REMOTE:$RROOT/sources/$d/"
		if ((DRY)); then
			printf '%q ' "${RSYNC[@]}" "$HERE/$d/" "$REMOTE:$RROOT/sources/$d/"
			printf '\n'
		else
			"${RSYNC[@]}" "$HERE/$d/" "$REMOTE:$RROOT/sources/$d/"
		fi
	done
	say "manifest $MANIFEST"
	if ((DRY)); then
		printf 'ssh %s %s bash -s <<'"'"'EOF'"'"'\ncd %s/sources\nfind scootie meta-scootie tools -type f -print0 | sort -z | xargs -0 sha256sum > %s\nsha256sum %s\nEOF\n' \
			"${SSH_OPTS[*]}" "$REMOTE" "$RROOT" "$MANIFEST" "$MANIFEST"
	else
		run_remote "cd $RROOT/sources
find scootie meta-scootie tools -type f -print0 | sort -z | xargs -0 sha256sum > $MANIFEST
sha256sum $MANIFEST"
	fi
fi

# The publisher needs zchunk's CLI tools on the build host. Fail before the
# long build, never fall back to xdelta3.
say "check $REMOTE publisher tools"
run_remote "for t in zck unzck zstd; do command -v \$t >/dev/null ||
	{ echo \"install zchunk (zck, unzck) and zstd on the build host\" >&2; exit 1; }; done
echo 'publisher tools: zck unzck zstd'"

# ---- build + artifacts ------------------------------------------------------
for b in "${BOARDS[@]}"; do
	dir="$RROOT/build-$b/tmp/deploy/images/scootie-$b"
	log="$RROOT/logs/$b-$TS.log"
	say "$b: build (log $log)"
	run_remote "set -o pipefail
cd $RROOT
SCOOTIE_VERSION='$VERSION' KAS_BUILD_DIR=build-$b ./kas-src/kas-container --runtime-args '-e SCOOTIE_VERSION' build sources/meta-scootie/kas/$b.yml 2>&1 | tee $log"

	# A failed bitbake may leave older artifacts in deploy/; never copy them as
	# success. Gate on the build log's own summary before touching artifacts.
	# A dry run must not contact the host or examine an old build log.
	if ((DRY)); then
		printf 'ssh %s %s bash -s <<'"'"'EOF'"'"'\ncd %s\ncp $dir/<newest>-$stamp.{sdimg,sdimg.bmap,sdimg.sparse,ext4} artifacts/\npython3 sources/tools/release-publish.py --board %s --tag %s --channel %s --slot $dir/<newest>-$stamp.ext4 --out artifacts/ota/%s\ncat artifacts/ota/%s/SHA256SUMS\nEOF\n' \
			"${SSH_OPTS[*]}" "$REMOTE" "$RROOT" "$b" "$VERSION" "$CHANNEL" "$b" "$b"
		continue
	fi
	if ! ssh "${SSH_OPTS[@]}" "$REMOTE" "grep -q 'Tasks Summary:.*all succeeded' $log" ||
		ssh "${SSH_OPTS[@]}" "$REMOTE" "grep -q '^ERROR:' $log"; then
		echo "== $b: BUILD FAILED (see $log) — not copying artifacts" >&2
		exit 1
	fi

	say "$b: artifacts"
	# Newest stamped image set from this build dir -> ~/scootie/artifacts.
	# Filter out the unstamped name symlink that `ls -t` would otherwise pick.
	run_remote "set -euo pipefail
cd $RROOT
newest=\$(ls -t $dir/*.sdimg 2>/dev/null | grep -E -- '-[0-9]{14}\\.sdimg\$' | head -1)
[[ -n \$newest ]] || { echo 'no artifacts for $b' >&2; exit 1; }
stamp=\$(basename \"\$newest\" | sed -E 's/.*-([0-9]{14})\\.sdimg\$/\\1/')
shopt -s nullglob
for f in $dir/*\"\$stamp\".sdimg $dir/*\"\$stamp\".sdimg.bmap $dir/*\"\$stamp\".sdimg.sparse $dir/*\"\$stamp\".ext4; do
	cp -p \"\$f\" artifacts/
done
slot=\$(ls -t $dir/*\"\$stamp\".ext4 2>/dev/null | head -1)
[[ -n \$slot ]] || { echo 'no slot .ext4 for $b' >&2; exit 1; }
mkdir -p artifacts/ota/$b
python3 sources/tools/release-publish.py \\
	--board '$b' --tag '$VERSION' --channel '$CHANNEL' \\
	--slot \"\$slot\" --out artifacts/ota/$b
sha256sum *\"\$stamp\"*.sdimg
cat artifacts/ota/$b/SHA256SUMS"
done
