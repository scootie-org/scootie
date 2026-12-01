#!/usr/bin/env bash
# Build scootie Yocto images and package release artifacts on a self-hosted CI runner.
#
#   tools/ci-build.sh --version TAG --channel CHANNEL --out DIR
#                     [--boards both|dbc|mdb] [--cache-dir DIR] [--dry-run]
#
# Runs kas inside ghcr.io/siemens/kas/kas:5.5 sequentially (one board at a time
# so a single build host never OOMs from parallel bitbake servers). Persistent
# Yocto caches (downloads, sstate-cache, hashserve, upstream layers, and
# per-board build dirs) live under --cache-dir (default: $SCOOTIE_CACHE_DIR,
# /var/cache/scootie if writable, or ${XDG_CACHE_HOME:-$HOME/.cache}/scootie),
# while this checkout's `meta-scootie/` and `scootie/` are bind-mounted
# directly into `/work/sources/` so the image always compiles the exact
# branch/commit checked out by CI.
set -euo pipefail

KAS_IMAGE=${KAS_IMAGE:-ghcr.io/siemens/kas/kas:5.5}
PUBLISH_IMAGE=${PUBLISH_IMAGE:-scootie-publish-tools:trixie}
REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

resolve_default_cache_dir() {
    if [[ -n "${SCOOTIE_CACHE_DIR:-}" ]]; then
        printf '%s\n' "$SCOOTIE_CACHE_DIR"
    elif [[ -d /var/cache/scootie && -w /var/cache/scootie ]] \
        || [[ ! -e /var/cache/scootie && -w /var/cache ]]; then
        printf '%s\n' "/var/cache/scootie"
    else
        printf '%s\n' "${XDG_CACHE_HOME:-${HOME}/.cache}/scootie"
    fi
}

VERSION=""
CHANNEL="nightly"
OUT_DIR=""
BOARDS_ARG="both"
CACHE_DIR="$(resolve_default_cache_dir)"
DRY=0

die() { echo "ci-build: error: $*" >&2; exit 1; }
say() { printf '\n== %s\n' "$*"; }

while (($#)); do
    case "$1" in
        --version)   (($# >= 2)) || die "--version requires a value"; VERSION=$2; shift 2 ;;
        --channel)   (($# >= 2)) || die "--channel requires a value"; CHANNEL=$2; shift 2 ;;
        --out)       (($# >= 2)) || die "--out requires a value"; OUT_DIR=$2; shift 2 ;;
        --boards)    (($# >= 2)) || die "--boards requires a value"; BOARDS_ARG=$2; shift 2 ;;
        --cache-dir) (($# >= 2)) || die "--cache-dir requires a value"; CACHE_DIR=$2; shift 2 ;;
        --dry-run)   DRY=1; shift ;;
        -h|--help)   sed -n '2,15p' "$0"; exit 0 ;;
        *)           die "unknown argument: $1" ;;
    esac
done

[[ -n "$VERSION" ]] || die "--version is required"
[[ -n "$OUT_DIR" ]] || die "--out is required"
if [[ ! "$VERSION" =~ ^[a-zA-Z0-9][a-zA-Z0-9._+-]*$ ]]; then
    die "invalid --version: $VERSION"
fi

case "$BOARDS_ARG" in
    both) BOARDS=(dbc mdb) ;;
    dbc)  BOARDS=(dbc) ;;
    mdb)  BOARDS=(mdb) ;;
    *)    die "--boards must be both, dbc, or mdb (got: $BOARDS_ARG)" ;;
esac

# Resolve paths to absolute form for Docker volume mounts.
mkdir -p "$OUT_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)

if ((DRY)); then
    echo "DRY-RUN: version=$VERSION channel=$CHANNEL boards=${BOARDS[*]} cache=$CACHE_DIR out=$OUT_DIR"
    for b in "${BOARDS[@]}"; do
        echo "docker run --rm --init --user=root -v $CACHE_DIR:/work:rw -v $REPO_ROOT/meta-scootie:/work/sources/meta-scootie:rw -v $REPO_ROOT/scootie:/work/sources/scootie:rw -e KAS_WORK_DIR=/work -e KAS_BUILD_DIR=/work/build-$b -e USER_ID=$(id -u) -e GROUP_ID=$(id -g) -e SCOOTIE_VERSION=$VERSION $KAS_IMAGE build /work/sources/meta-scootie/kas/$b.yml"
    done
    exit 0
fi

command -v docker >/dev/null 2>&1 || die "docker is required on the self-hosted runner"

say "using cache directory: $CACHE_DIR"
mkdir -p \
    "$CACHE_DIR/downloads" \
    "$CACHE_DIR/sstate-cache" \
    "$CACHE_DIR/hashserve" \
    "$CACHE_DIR/sources/meta-scootie" \
    "$CACHE_DIR/sources/scootie" \
    "$CACHE_DIR/logs" \
    || die "cannot create cache subdirectories under $CACHE_DIR (check permissions or set SCOOTIE_CACHE_DIR)"
CACHE_DIR=$(cd "$CACHE_DIR" && pwd)

# A stale sources/poky checkout breaks wrynose's split bitbake/oe-core layout
# (see meta-scootie/kas/scootie.yml).
if [[ -d "$CACHE_DIR/sources/poky" ]]; then
    say "removing stale $CACHE_DIR/sources/poky"
    rm -rf "$CACHE_DIR/sources/poky"
fi

# Ensure zck, unzck, and zstd are available (host binaries or fallback helper image).
USE_PUBLISH_CONTAINER=0
if ! command -v zck >/dev/null 2>&1 || ! command -v unzck >/dev/null 2>&1 || ! command -v zstd >/dev/null 2>&1; then
    USE_PUBLISH_CONTAINER=1
    if ! docker image inspect "$PUBLISH_IMAGE" >/dev/null 2>&1; then
        say "building helper image $PUBLISH_IMAGE (zchunk + zstd + python3)"
        docker build -t "$PUBLISH_IMAGE" - <<'EOF'
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3 zchunk zstd ca-certificates \
 && rm -rf /var/lib/apt/lists/*
EOF
    fi
fi

run_kas_build() {
    local board=$1
    local logfile=$2
    set +e
    docker run --rm --init --user=root \
        -v "${CACHE_DIR}:/work:rw" \
        -v "${REPO_ROOT}/meta-scootie:/work/sources/meta-scootie:rw" \
        -v "${REPO_ROOT}/scootie:/work/sources/scootie:rw" \
        -e KAS_WORK_DIR=/work \
        -e "KAS_BUILD_DIR=/work/build-${board}" \
        -e "USER_ID=$(id -u)" \
        -e "GROUP_ID=$(id -g)" \
        -e "SCOOTIE_VERSION=${VERSION}" \
        "$KAS_IMAGE" \
        build "/work/sources/meta-scootie/kas/${board}.yml" 2>&1 | tee "$logfile"
    local rc=${PIPESTATUS[0]}
    set -e
    return "$rc"
}

recover_pseudo_abort() {
    local board=$1
    local logfile=$2
    if ! grep -qE "abort\(\)ing pseudo client|Pseudo_Abort|^Pseudo log:" "$logfile"; then
        return 1
    fi
    local recipe
    recipe=$(grep -oE '^ERROR: [A-Za-z0-9._+-]+ do_[A-Za-z0-9_]+:' "$logfile" \
        | head -n1 \
        | sed -E 's/^ERROR: //; s/ do_.*$//; s/-[0-9][^ -]*-r[0-9]+$//') || true
    if [[ -z "$recipe" ]]; then
        recipe=$(sed -nE "s|^ERROR: Task \\([^:]+/([A-Za-z0-9._+-]+)\\.bb:do_[A-Za-z0-9_]+\\) failed with exit code '134'.*|\\1|p" "$logfile" \
            | head -n1 | sed -E 's/_[0-9].*$//') || true
    fi
    [[ -n "$recipe" ]] || return 1

    say "$board: detected pseudo abort in $recipe — clearing only its WORKDIR and retrying once"
    find "$CACHE_DIR/build-$board/tmp/work" -mindepth 2 -maxdepth 2 -type d -name "$recipe" -print0 \
        | xargs -0 -r rm -rf
    return 0
}

publish_board_assets() {
    local board=$1
    local slot_file=$2
    local sdimg_file=$3
    local bmap_file=$4
    local sparse_file=$5
    local board_ota="$OUT_DIR/ota/$board"
    mkdir -p "$board_ota"

    if ((USE_PUBLISH_CONTAINER)); then
        docker run --rm --user "$(id -u):$(id -g)" \
            -v "${REPO_ROOT}/tools:/tools:ro" \
            -v "$(dirname "$slot_file"):/deploy:ro" \
            -v "${OUT_DIR}:/out:rw" \
            "$PUBLISH_IMAGE" \
            bash -euo pipefail -c "
                python3 /tools/release-publish.py \
                    --board '$board' --tag '$VERSION' --channel '$CHANNEL' \
                    --slot '/deploy/$(basename "$slot_file")' \
                    --out '/out/ota/$board'
                zstd -T0 -9 --force '/deploy/$(basename "$sdimg_file")' \
                    -o '/out/scootie-${board}-${VERSION}.sdimg.zst'
            "
    else
        python3 "$REPO_ROOT/tools/release-publish.py" \
            --board "$board" --tag "$VERSION" --channel "$CHANNEL" \
            --slot "$slot_file" --out "$board_ota"
        zstd -T0 -9 --force "$sdimg_file" \
            -o "$OUT_DIR/scootie-${board}-${VERSION}.sdimg.zst"
    fi

    # Copy top-level release files for direct upload to GitHub Releases.
    for ext in swu img.zck img.zhr; do
        cp -p "$board_ota/scootie-${board}-${VERSION}.${ext}" "$OUT_DIR/"
    done
    if [[ -f "$bmap_file" ]]; then
        cp -p "$bmap_file" "$OUT_DIR/scootie-${board}-${VERSION}.sdimg.bmap"
    fi
    if [[ -f "$sparse_file" ]]; then
        cp -p "$sparse_file" "$OUT_DIR/scootie-${board}-${VERSION}.sdimg.sparse"
    fi
}

declare -A SLOT_SIZES=()

for b in "${BOARDS[@]}"; do
    log="$CACHE_DIR/logs/${b}-${VERSION}.log"
    say "$b: building version $VERSION (log: $log)"
    if ! run_kas_build "$b" "$log"; then
        if recover_pseudo_abort "$b" "$log"; then
            log="$CACHE_DIR/logs/${b}-${VERSION}-retry.log"
            run_kas_build "$b" "$log" || die "$b: retry after pseudo abort also failed (see $log)"
        else
            die "$b: bitbake failed (see $log)"
        fi
    fi

    if ! grep -q 'Tasks Summary:.*all succeeded' "$log" || grep -q '^ERROR:' "$log"; then
        die "$b: build log did not report clean success (see $log)"
    fi

    deploy_dir="$CACHE_DIR/build-$b/tmp/deploy/images/scootie-$b"
    newest=$(ls -t "$deploy_dir"/scootie-"$b"-image-scootie-"$b"-*.sdimg 2>/dev/null \
        | grep -E -- '-[0-9]{14}\.sdimg$' | head -n1 || true)
    [[ -n "$newest" ]] || die "$b: no stamped scootie-$b-image .sdimg found in $deploy_dir"
    stamp=$(basename "$newest" | sed -E 's/.*-([0-9]{14})\.sdimg$/\1/')

    slot="$deploy_dir/scootie-${b}-image-scootie-${b}-${stamp}.ext4"
    [[ -f "$slot" ]] || die "$b: expected slot ext4 not found: $slot"
    bmap="${newest}.bmap"
    sparse="${newest}.sparse"
    [[ -f "$sparse" ]] || die "$b: expected fastboot sparse image not found: $sparse"

    SLOT_SIZES[$b]=$(stat -Lc%s "$slot")
    say "$b: publishing artifacts (slot=${SLOT_SIZES[$b]} B, stamp=$stamp)"
    publish_board_assets "$b" "$slot" "$newest" "$bmap" "$sparse"
done

# Record exact software versions built from this branch into BUILD-INFO.txt.
say "writing BUILD-INFO.txt and SHA256SUMS"
{
    echo "version=$VERSION"
    echo "channel=$CHANNEL"
    echo "boards=${BOARDS[*]}"
    echo "git_ref=${GITHUB_REF:-$(git -C "$REPO_ROOT" symbolic-ref -q HEAD || echo detached)}"
    echo "git_sha=$(git -C "$REPO_ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
    echo "built_utc=$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
    for b in "${BOARDS[@]}"; do
        echo "slot_ext4_bytes_${b}=${SLOT_SIZES[$b]}"
    done
    echo ""
    echo "[scootie-crates]"
    ws_ver=$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\([^"]*\)"/\1/p;}' "$REPO_ROOT/scootie/Cargo.toml" | head -n1)
    for manifest in "$REPO_ROOT"/scootie/crates/*/Cargo.toml; do
        crate_name=$(sed -n '/^\[package\]/,/^\[/{s/^name *= *"\([^"]*\)"/\1/p;}' "$manifest" | head -n1)
        crate_ver=$(sed -n '/^\[package\]/,/^\[/{s/^version *= *"\([^"]*\)"/\1/p;}' "$manifest" | head -n1)
        [[ -n "$crate_ver" ]] || crate_ver="${ws_ver:-unknown}"
        [[ -n "$crate_name" ]] && echo "  ${crate_name} ${crate_ver}"
    done
    echo ""
    echo "[nrf-firmware]"
    for z in "$REPO_ROOT"/meta-scootie/recipes-core/scootie-bluetooth/files/mdb-nrf52-*.zip; do
        [[ -f "$z" ]] && echo "  $(basename "$z")"
    done
} > "$OUT_DIR/BUILD-INFO.txt"

(
    cd "$OUT_DIR"
    shopt -s nullglob
    files=(scootie-*.swu scootie-*.img.zck scootie-*.img.zhr scootie-*.sdimg.zst scootie-*.sdimg.bmap scootie-*.sdimg.sparse)
    ((${#files[@]})) || die "no release files produced in $OUT_DIR"
    sha256sum "${files[@]}" | sort -k2 > SHA256SUMS
    sha256sum -c SHA256SUMS
)

say "done — artifacts in $OUT_DIR"
ls -lh "$OUT_DIR"
