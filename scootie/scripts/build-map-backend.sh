#!/usr/bin/env bash
# Run on the build host. Reuses the same pinned MapLibre Native revision and
# patches as the device recipe; builds only mbgl-core and its vendored archives.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
cache=${SCOOTIE_MAP_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/scootie-map}
export SCOOTIE_MAP_MLN_ROOT=${SCOOTIE_MAP_MLN_ROOT:-$cache/maplibre-native}
export SCOOTIE_MAP_MLN_BUILD=${SCOOTIE_MAP_MLN_BUILD:-$cache/build}

mln_rev=b50faeb9a24e65ed93699a610fbf6f3e45f69512

checkout() {
    local url=$1 rev=$2 destination=$3
    if [[ ! -f $destination/CMakeLists.txt ]]; then
        git clone --no-checkout "$url" "$destination"
        git -C "$destination" checkout --detach "$rev"
    fi
    local actual
    actual=$(git -C "$destination" rev-parse HEAD)
    if [[ $actual != "$rev" ]]; then
        echo "Native source pin mismatch in $destination: expected $rev, got $actual" >&2
        exit 1
    fi
}

mkdir -p "$(dirname "$SCOOTIE_MAP_MLN_ROOT")"
checkout https://github.com/maplibre/maplibre-native.git "$mln_rev" "$SCOOTIE_MAP_MLN_ROOT"
if [[ ! -f $SCOOTIE_MAP_MLN_ROOT/vendor/mapbox-base/deps/geometry.hpp/include/mapbox/geometry.hpp ]]; then
    git -C "$SCOOTIE_MAP_MLN_ROOT" submodule update --init --recursive
fi

SCOOTIE_MAP_MLN_ROOT=$(realpath "$SCOOTIE_MAP_MLN_ROOT")
mkdir -p "$SCOOTIE_MAP_MLN_BUILD"
SCOOTIE_MAP_MLN_BUILD=$(realpath "$SCOOTIE_MAP_MLN_BUILD")
patch_dir=$repo/meta-scootie/recipes-graphics/maplibre-native-slint/files
stamp_dir=$SCOOTIE_MAP_MLN_ROOT/.scootie-patches
mkdir -p "$stamp_dir"
for patch in "$patch_dir"/*.patch; do
    [[ -f $patch ]] || continue
    checksum=$(sha256sum "$patch" | cut -d ' ' -f 1)
    stamp=$stamp_dir/$(basename "$patch")
    if [[ -f $stamp && $(<"$stamp") == "$checksum" ]]; then
        continue
    fi
    if git -C "$SCOOTIE_MAP_MLN_ROOT" apply --recount --check "$patch" 2>/dev/null; then
        git -C "$SCOOTIE_MAP_MLN_ROOT" apply --recount "$patch"
    elif ! git -C "$SCOOTIE_MAP_MLN_ROOT" apply --recount --reverse --check "$patch" 2>/dev/null; then
        echo "Cannot apply native backend patch: $patch" >&2
        exit 1
    fi
    printf '%s\n' "$checksum" > "$stamp"
done

# Ubuntu prerequisites: cmake ninja-build pkg-config libcurl4-openssl-dev
# libicu-dev libpng-dev libjpeg-dev libwebp-dev libuv1-dev zlib1g-dev
# libegl1-mesa-dev libgles2-mesa-dev libgl-dev.
cmake -S "$SCOOTIE_MAP_MLN_ROOT" -B "$SCOOTIE_MAP_MLN_BUILD" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DMLN_WITH_OPENGL=ON -DMLN_WITH_EGL=ON \
    -DMLN_WITH_X11=OFF -DMLN_WITH_WAYLAND=OFF -DMLN_WITH_GLFW=OFF \
    -DMLN_WITH_QT=OFF -DMLN_WITH_NODE=OFF -DMLN_WITH_WERROR=OFF \
    -DBUILD_TESTING=OFF
cmake --build "$SCOOTIE_MAP_MLN_BUILD" \
    --target mbgl-core mbgl-vendor-parsedate mbgl-vendor-csscolorparser \
             mbgl-vendor-nunicode mbgl-vendor-sqlite \
    --parallel "${SCOOTIE_MAP_BUILD_JOBS:-12}"
printf 'Native map backend ready: %s\n' "$SCOOTIE_MAP_MLN_BUILD"
