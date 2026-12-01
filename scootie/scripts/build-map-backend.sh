#!/usr/bin/env bash
# Run on the build host. Reuses the same pinned native engine and patches as
# the device recipe; builds only the headless backend, never example windows.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
cache=${SCOOTIE_MAP_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/scootie-map}
export SCOOTIE_MAP_MLN_ROOT=${SCOOTIE_MAP_MLN_ROOT:-$cache/mln-slint}
export SCOOTIE_MAP_MLN_BUILD=${SCOOTIE_MAP_MLN_BUILD:-$cache/build}
export SCOOTIE_MAP_SLINT_SRC=${SCOOTIE_MAP_SLINT_SRC:-$cache/slint-src}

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
mkdir -p "$(dirname "$SCOOTIE_MAP_MLN_ROOT")" "$(dirname "$SCOOTIE_MAP_SLINT_SRC")"
checkout https://github.com/maplibre/maplibre-native-slint.git aac49b8fe3c1798e2b276f7c38a43e57e54f604f "$SCOOTIE_MAP_MLN_ROOT"
checkout https://github.com/maplibre/maplibre-native.git b50faeb9a24e65ed93699a610fbf6f3e45f69512 "$SCOOTIE_MAP_MLN_ROOT/vendor/maplibre-native"
if [[ ! -f $SCOOTIE_MAP_MLN_ROOT/vendor/maplibre-native/vendor/mapbox-base/deps/geometry.hpp/include/mapbox/geometry.hpp ]]; then
    git -C "$SCOOTIE_MAP_MLN_ROOT/vendor/maplibre-native" submodule update --init --recursive
fi
checkout https://github.com/libcpr/cpr.git 2fa29cb5bd13ef696108beb6e40828fdaeb31f0a "$SCOOTIE_MAP_MLN_ROOT/vendor/cpr"
checkout https://github.com/slint-ui/slint.git 372cf0ee5577c3dfec309a45e7b778ba4e81b734 "$SCOOTIE_MAP_SLINT_SRC"

SCOOTIE_MAP_MLN_ROOT=$(realpath "$SCOOTIE_MAP_MLN_ROOT")
SCOOTIE_MAP_SLINT_SRC=$(realpath "$SCOOTIE_MAP_SLINT_SRC")
mkdir -p "$SCOOTIE_MAP_MLN_BUILD"
SCOOTIE_MAP_MLN_BUILD=$(realpath "$SCOOTIE_MAP_MLN_BUILD")
patch_dir=$repo/meta-scootie/recipes-graphics/maplibre-native-slint/files
# Later patches may replace earlier hunks, so reverse-checking every old patch
# stops working once the full stack is applied. Record verified patch content.
stamp_dir=$SCOOTIE_MAP_MLN_ROOT/.scootie-patches
mkdir -p "$stamp_dir"
for patch in "$patch_dir"/*.patch; do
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
# libssl-dev libicu-dev libpng-dev libjpeg-dev libwebp-dev libuv1-dev
# libsqlite3-dev zlib1g-dev libfreetype6-dev libharfbuzz-dev libegl1-mesa-dev
# libgles2-mesa-dev libgl-dev. Rust/Cargo must already be on PATH.
cmake -S "$SCOOTIE_MAP_MLN_ROOT" -B "$SCOOTIE_MAP_MLN_BUILD" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DMLN_WITH_WEBGPU=OFF -DMLN_WITH_OPENGL=ON -DMLN_WITH_EGL=ON \
    -DMLN_WITH_X11=OFF -DMLN_WITH_WAYLAND=OFF -DMLN_WITH_GLFW=OFF \
    -DMLN_WITH_QT=OFF -DMLN_WITH_NODE=OFF -DMLN_WITH_WERROR=OFF \
    -DMLN_WITH_TESTS=OFF -DMLN_WITH_RENDER_TESTS=OFF -DMLN_WITH_BENCHMARKS=OFF \
    -DMLN_SLINT_USE_SYSTEM=OFF -DMLN_SLINT_BUILD_EXAMPLES=OFF \
    -DFETCHCONTENT_SOURCE_DIR_SLINT="$SCOOTIE_MAP_SLINT_SRC" \
    -DSLINT_FEATURE_COMPILER=OFF -DSLINT_FEATURE_INTERPRETER=OFF \
    -DSLINT_FEATURE_BACKEND_WINIT=OFF -DSLINT_FEATURE_RENDERER_FEMTOVG=OFF \
    -DSLINT_FEATURE_RENDERER_SOFTWARE=ON -DSLINT_FEATURE_ACCESSIBILITY=OFF \
    -DSLINT_FEATURE_SYSTEM_TRAY=OFF -DSLINT_FEATURE_TESTING=OFF \
    -DCPR_BUILD_TESTS=OFF -DCPR_BUILD_TESTS_SSL=OFF -DBUILD_TESTING=OFF
cmake --build "$SCOOTIE_MAP_MLN_BUILD" --target mbgl-slint --parallel "${SCOOTIE_MAP_BUILD_JOBS:-12}"
printf 'Native map backend ready: %s\n' "$SCOOTIE_MAP_MLN_BUILD"
