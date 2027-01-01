#!/usr/bin/env bash
# Single reusable quality gate for the sinter workspace.
#
# Runs every check that CI (once it exists) must run, cheap first:
#   1. cargo fmt --check
#   2. cargo clippy --locked --workspace --all-targets -- -D warnings
#   3. vendor/libjs/verify.py            (native archive integrity)
#   4. scripts/check-deps.py             (dependency direction)
#   5. tsc --noEmit over sinter-ts fixtures
#   6. cargo test --locked               (full workspace)
#
# Usage:
#   scripts/gate.sh              # full gate
#   scripts/gate.sh --fast       # fmt + clippy only (skip tsc + tests)
#
# CI environment variables:
#   GATE_REQUIRE_TSC=1   a missing tsc becomes FAIL instead of SKIP, so CI
#                        images that forget `npm ci` in
#                        crates/sinter-ts/fixtures cannot sail through green.
#
# Failure semantics — deliberately strict:
#   * `set -euo pipefail`: unset variables and setup failures (cd, dirname)
#     abort the script immediately; nothing runs half-initialised.
#   * Each step is invoked as `run_step ... || true`. The `|| true` does NOT
#     swallow the failure: `run_step` counts it in `failed` before returning,
#     and the script exits 1 whenever any step failed (the human-readable
#     count lives in the summary line). The guard only exists so one failing
#     step does not stop the remaining steps — the full summary is the point
#     of the gate.
#   * There is no pipe between a step and the script's exit path, so a
#     failing step can never be masked by a downstream filter (the classic
#     `gate.sh | tail` illusion lives in the *caller's* shell; run the script
#     directly or with `set -o pipefail` there).
#
# Every step prints PASS/FAIL/SKIP; the summary line ends the run.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

FAST=0
if [[ "${1:-}" == "--fast" ]]; then
    FAST=1
fi

passed=0
failed=0
skipped=0

run_step() {
    local name="$1"
    shift
    echo "==> ${name}"
    if "$@"; then
        echo "    PASS: ${name}"
        passed=$((passed + 1))
    else
        local status=$?
        echo "    FAIL: ${name} (exit ${status})"
        failed=$((failed + 1))
    fi
    return 0
}

# 1. Formatting.
run_step "cargo fmt --check" cargo fmt --check || true

# 2. Lints with warnings as errors.
run_step "cargo clippy -D warnings" \
    cargo clippy --locked --workspace --all-targets -- -D warnings || true

# 3. Native archive integrity (revision.lock + sha256sums).
run_step "vendor/libjs/verify.py" python3 vendor/libjs/verify.py || true

# 4. Dependency direction.
run_step "scripts/check-deps.py" python3 scripts/check-deps.py || true

# 5. TypeScript fixture type-check.
#    Local convenience: install once with
#      (cd crates/sinter-ts/fixtures && npm ci)
#    (npm ci uses the committed package-lock.json, so CI and local resolve
#    the same pinned typescript version). Set GATE_REQUIRE_TSC=1 in CI so a
#    missing install is a hard failure, not a silent skip.
TSC_BIN="$ROOT/crates/sinter-ts/fixtures/node_modules/.bin/tsc"
echo "==> tsc --noEmit (fixtures)"
if [[ -x "$TSC_BIN" ]]; then
    if "$TSC_BIN" --noEmit -p "$ROOT/crates/sinter-ts/fixtures/tsconfig.json"; then
        echo "    PASS: tsc --noEmit (fixtures)"
        passed=$((passed + 1))
    else
        echo "    FAIL: tsc --noEmit (fixtures)"
        failed=$((failed + 1))
    fi
elif [[ "${GATE_REQUIRE_TSC:-0}" == "1" ]]; then
    echo "    FAIL: tsc not installed but GATE_REQUIRE_TSC=1"
    echo "          run: (cd crates/sinter-ts/fixtures && npm ci)"
    failed=$((failed + 1))
else
    echo "    SKIP: tsc not installed (set GATE_REQUIRE_TSC=1 to make this fatal)"
    skipped=$((skipped + 1))
fi

# 6. Full test suite (skipped with --fast).
if [[ "$FAST" -eq 0 ]]; then
    run_step "cargo test --locked" cargo test --locked || true
fi

echo
echo "Gate summary: ${passed} passed, ${failed} failed, ${skipped} skipped"
# Non-zero-means-failed semantics, immune to the shell's mod-256 exit-status
# truncation (a failure count > 255 would wrap); the human-readable count
# lives in the summary line above.
if [[ "$failed" -eq 0 ]]; then
    exit 0
fi
exit 1
