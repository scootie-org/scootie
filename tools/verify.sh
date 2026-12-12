#!/usr/bin/env bash
# Host verification gate for the scootie Rust workspace.
#
#   tools/verify.sh
#
# Runs, in order: toolchain check, `cargo fmt --all -- --check`, `cargo clippy
# --workspace --all-targets -- -D warnings`, `cargo check -p scootie-ui
# --features desktop,software`, `cargo build --workspace`, `cargo test
# --workspace` (skipping the corpus test to avoid double execution), then the
# integration scenario corpus via `scootie-harness --record`. Prints one compact
# summary and exits non-zero if any step fails.
#
# Everything is offline (CI/bench hosts have no crates.io access) and
# dependency-free (bash + coreutils, no jq). Logs and the corpus record land
# under target/verify/. See tools/README.md.
set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
SCOOTIE="$ROOT/scootie"
OUT="$ROOT/target/verify"
CORPUS="$OUT/corpus.jsonl"
mkdir -p "$OUT"

fails=0
step_fail() {
    fails=$((fails + 1))
    printf 'FAIL  %s\n' "$1" >&2
}
step_ok() {
    printf 'ok    %s\n' "$1"
}

# ---------------------------------------------------------------- toolchain
if ! command -v cargo >/dev/null 2>&1; then
    echo "FAIL  cargo not on PATH (prepend \$HOME/.cargo/bin)" >&2
    exit 1
fi
printf 'toolchain: %s / %s\n' "$(cargo --version)" "$(rustc --version)"
step_ok "toolchain"

# ------------------------------------------------------------------- rustfmt
echo "== cargo fmt --all -- --check"
if cargo fmt --all --manifest-path "$SCOOTIE/Cargo.toml" -- --check \
        >"$OUT/fmt.log" 2>&1; then
    step_ok "fmt"
else
    step_fail "fmt (see $OUT/fmt.log)"
    tail -n 30 "$OUT/fmt.log" >&2
fi

# ------------------------------------------------------------------- clippy
echo "== cargo clippy --workspace --all-targets"
if cargo clippy --workspace --all-targets --offline --manifest-path "$SCOOTIE/Cargo.toml" -- -D warnings \
        >"$OUT/clippy-workspace.log" 2>&1; then
    step_ok "clippy workspace"
else
    step_fail "clippy workspace (see $OUT/clippy-workspace.log)"
    tail -n 30 "$OUT/clippy-workspace.log" >&2
fi

# -------------------------------------------------------- desktop ui check
echo "== cargo check -p scootie-ui --features desktop,software"
if cargo check -p scootie-ui --features desktop,software --offline --manifest-path "$SCOOTIE/Cargo.toml" \
        >"$OUT/check-ui-desktop.log" 2>&1; then
    step_ok "check scootie-ui (desktop,software)"
else
    step_fail "check scootie-ui (desktop,software) (see $OUT/check-ui-desktop.log)"
    tail -n 30 "$OUT/check-ui-desktop.log" >&2
fi

# -------------------------------------------------------------------- build
echo "== cargo build --workspace"
if cargo build --workspace --offline --manifest-path "$SCOOTIE/Cargo.toml" \
        >"$OUT/build-workspace.log" 2>&1; then
    step_ok "build workspace"
else
    step_fail "build workspace (see $OUT/build-workspace.log)"
    tail -n 30 "$OUT/build-workspace.log" >&2
    # Tests and the harness cannot run without a workspace build.
    echo
    echo "SUMMARY: 0 tests, corpus not run — workspace build failed"
    exit 1
fi

# -------------------------------------------------------------------- tests
echo "== cargo test --workspace"
# `--no-fail-fast`: report every failing target in one run instead of stopping
# at the first one — a gate that hides reds behind an earlier red is useless.
# Skip `corpus_scenarios_all_pass` here because the next step runs the exact
# same corpus via `scootie-harness --record "$CORPUS"`.
cargo test --workspace --offline --no-fail-fast --manifest-path "$SCOOTIE/Cargo.toml" \
    -- --skip corpus_scenarios_all_pass \
    >"$OUT/test-workspace.log" 2>&1
test_rc=$?
# One "test result:" line per test binary (lib, bins, integration, doctests).
test_passed=0
test_failed=0
test_ignored=0
while read -r p f i; do
    test_passed=$((test_passed + p))
    test_failed=$((test_failed + f))
    test_ignored=$((test_ignored + i))
done <<EOF
$(sed -n 's/^test result: [^.]*\. \([0-9][0-9]*\) passed; \([0-9][0-9]*\) failed; \([0-9][0-9]*\) ignored.*/\1 \2 \3/p' "$OUT/test-workspace.log")
EOF
if [ "$test_rc" -ne 0 ] || [ "$test_failed" -ne 0 ]; then
    if [ "$test_failed" -ne 0 ]; then
        step_fail "tests ($test_failed failed, see $OUT/test-workspace.log)"
        grep -E '^(failures:|    [a-zA-Z0-9_:]+$)' "$OUT/test-workspace.log" | head -n 40 >&2
    else
        # Non-zero exit with no "test result:" lines = build/run failure, not
        # a failing test (e.g. a crate's test code does not compile).
        step_fail "tests did not complete (exit $test_rc, see $OUT/test-workspace.log)"
        grep -E '^error(\[|:)' "$OUT/test-workspace.log" | head -n 10 >&2
    fi
else
    step_ok "tests ($test_passed passed, $test_ignored ignored)"
fi

# ---------------------------------------------------- harness build + corpus
echo "== cargo build -p scootie-harness"
harness_ok=0
if cargo build -p scootie-harness --offline --manifest-path "$SCOOTIE/Cargo.toml" \
        >"$OUT/build-harness.log" 2>&1; then
    step_ok "build scootie-harness"
    harness_ok=1
else
    step_fail "build scootie-harness (see $OUT/build-harness.log)"
    tail -n 30 "$OUT/build-harness.log" >&2
fi

corpus_passed=0
corpus_failed=0
corpus_blocked=0
corpus_ids=""
# Never run the corpus from a stale binary when this build failed.
if [ "$harness_ok" -eq 1 ] && [ -x "$SCOOTIE/target/debug/scootie-harness" ]; then
    echo "== scootie-harness"
    rm -f "$CORPUS"
    "$SCOOTIE/target/debug/scootie-harness" --record "$CORPUS" \
        >"$OUT/corpus.log" 2>&1
    corpus_rc=$?
    if [ -f "$CORPUS" ]; then
        corpus_passed=$(grep -c '"result":"passed"' "$CORPUS" || true)
        corpus_failed=$(grep -c '"result":"failed"' "$CORPUS" || true)
        corpus_blocked=$(grep -c '"result":"blocked"' "$CORPUS" || true)
        corpus_ids=$(grep '"result":"failed"' "$CORPUS" \
            | sed -n 's/.*"scenario":"\([^"]*\)".*/\1/p' | paste -sd' ' -)
    fi
    if [ "$corpus_rc" -ne 0 ] || [ "$corpus_failed" -ne 0 ] || [ "$corpus_blocked" -ne 0 ]; then
        step_fail "corpus (exit $corpus_rc, $corpus_failed failed, $corpus_blocked blocked)"
        [ -n "$corpus_ids" ] && echo "      failing: $corpus_ids" >&2
    else
        step_ok "corpus ($corpus_passed passed)"
    fi
else
    step_fail "scootie-harness binary missing"
fi

# -------------------------------------------------------------- host tests
echo "== tools/test-host.sh"
if sh "$ROOT/tools/test-host.sh" >"$OUT/test-host.log" 2>&1; then
    step_ok "host tests"
else
    step_fail "host tests (see $OUT/test-host.log)"
    tail -n 40 "$OUT/test-host.log" >&2
fi

# ------------------------------------------------------------------ summary
total_scenarios=$((corpus_passed + corpus_failed + corpus_blocked))
echo
echo "SUMMARY"
if [ "$test_rc" -ne 0 ] || [ "$test_failed" -ne 0 ]; then
    echo "  tests:    FAILED ($test_passed passed, $test_failed failed) — see test-workspace.log"
else
    echo "  tests:    $test_passed passed, $test_failed failed, $test_ignored ignored"
fi
echo "  corpus:   $corpus_passed/$total_scenarios passed, $corpus_failed failed, $corpus_blocked blocked"
if [ -n "$corpus_ids" ]; then
    echo "  failing:  $corpus_ids"
fi
echo "  logs:     $OUT"
if [ "$fails" -ne 0 ]; then
    exit 1
fi
exit 0
