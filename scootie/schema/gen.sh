#!/bin/sh
# Regenerate the Rust bindings from scootie/schema/*.capnp.
#
# The generated output IS committed (so `cargo test` needs no Cap'n Proto
# compiler); run this only after a schema change, then commit both the .capnp
# and the regenerated code.
#
# Tooling (adjust the env vars to taste):
#   CAPNP        capnp compiler binary            (default: capnp on PATH)
#   CAPNPC_RUST  capnpc-rust plugin               (cargo install capnpc)
set -eu

here=$(cd "$(dirname "$0")" && pwd)/..           # scootie/
CAPNP=${CAPNP:-capnp}
CAPNPC_RUST=${CAPNPC_RUST:-rust}

files="settings.capnp state-keys.capnp bus.capnp"

( cd "$here" && $CAPNP compile -o "$CAPNPC_RUST:crates/scootie-bus/src/gen" \
    --src-prefix=schema $(for f in $files; do printf 'schema/%s ' "$f"; done) )

echo "regenerated: crates/scootie-bus/src/gen/*.rs"
