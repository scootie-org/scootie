#!/usr/bin/env bash
# Build on a remote build host, then launch locally with a private broker.
#
# Required environment:
#   BUILD_HOST=user@build-host
# Optional environment:
#   SCOOTIE_SIM_REMOTE=/srv/scootie/simulator
#   SCOOTIE_MAP_MBTILES=/path/to/map.mbtiles
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
host=${BUILD_HOST:?set BUILD_HOST=user@build-host}
remote=${SCOOTIE_SIM_REMOTE:-/srv/scootie/simulator}
runtime="$root/target/simulator"
patches=meta-scootie/recipes-graphics/maplibre-native-slint/files

ssh "$host" "mkdir -p '$remote/scootie' '$remote/$patches'"
rsync -az --delete --exclude target/ --exclude .git/ "$root/" "$host:$remote/scootie/"
rsync -az --delete "$root/../$patches/" "$host:$remote/$patches/"
ssh "$host" "base='$remote' bash -s" <<'BUILD'
set -euo pipefail
# Reuse the build host's prepared toolchain and caches under $base.
if [[ ! -x "$base/cargo/bin/cargo" || ! -d "$base/rustup" ]]; then
    echo "Simulator Rust toolchain missing under $base/{cargo,rustup}" >&2
    exit 1
fi
export CARGO_HOME="$(realpath "$base/cargo")" RUSTUP_HOME="$(realpath "$base/rustup")" CARGO_TARGET_DIR="$(realpath "$base/target")"
export PATH="$CARGO_HOME/bin:$PATH"
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=6
export SCOOTIE_MAP_MLN_ROOT="$base/native-map/mln-slint"
export SCOOTIE_MAP_MLN_BUILD="$base/native-map/build"
export SCOOTIE_MAP_SLINT_SRC="$base/native-map/slint-src"
cd "$base/scootie"
scripts/build-map-backend.sh
cargo build --locked -p scootie-ui --features desktop,map --bin scootie-ui --bin scootie-sim
BUILD
mkdir -p "$runtime"
rsync -az "$host:$remote/target/debug/scootie-ui" "$host:$remote/target/debug/scootie-sim" "$runtime/"
rsync -az "$host:$remote/native-map/build/_deps/slint-build/libslint_cpp.so" \
    "$host:$remote/native-map/build/vendor/cpr/cpr/libcpr.so*" "$runtime/"
# Match Ubuntu's ICU ABI and MapLibre's strict libpng version check.
rsync -az "$host:/lib/x86_64-linux-gnu/libicuuc.so.70*" \
    "$host:/lib/x86_64-linux-gnu/libicui18n.so.70*" \
    "$host:/lib/x86_64-linux-gnu/libicudata.so.70*" \
    "$host:/lib/x86_64-linux-gnu/libpng16.so.16*" "$runtime/"
export LD_LIBRARY_PATH="$runtime${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export SCOOTIE_MAP_MBTILES="${SCOOTIE_MAP_MBTILES:-$root/map.mbtiles}"
if [[ ! -f "$SCOOTIE_MAP_MBTILES" ]]; then
    printf 'Offline map not found: %s\nSet SCOOTIE_MAP_MBTILES to your .mbtiles file.\n' "$SCOOTIE_MAP_MBTILES" >&2
    exit 1
fi
exec "$runtime/scootie-sim" "$@"
