#!/usr/bin/env bash
# Week 5 smoke test for the `sinter` binary (`sinter run`).
#
# Deliberately NOT part of scripts/gate.sh: it binds a local TCP port, waits
# on wall-clock delays and exercises async fetch/abort timing, which would
# make the regular gate slower and more flaky than the deterministic tests.
#
# Scenarios (each entry exits non-zero on any failed assertion, so a zero
# exit status of `sinter run` is the pass signal):
#   1. top-level-await fetch across 2 workers + `--metrics` JSON shape;
#   2. AbortController/AbortSignal rejection propagated as `signal.reason`;
#   3. multi-file `.tsx` classic JSX + `./util` vs `./util.ts` dedup +
#      `node:path` builtin, cold then warm `--cache-dir`.
#
# Usage:
#   scripts/smoke-cli.sh
#   SINTER_BIN=/path/to/sinter scripts/smoke-cli.sh   # skip the build check
#
# Environment: honours CARGO_TARGET_DIR (default `<repo>/target`) and uses
# `cargo build --locked -p sinter-cli --bin sinter` only when the binary is
# missing; offline builds are controlled by the caller's CARGO_* variables.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BIN="${SINTER_BIN:-${CARGO_TARGET_DIR:-$ROOT/target}/debug/sinter}"
if [[ ! -x "$BIN" ]]; then
    echo "==> building sinter-cli (no binary at $BIN)"
    cargo build --locked -p sinter-cli --bin sinter --quiet
fi
if [[ ! -x "$BIN" ]]; then
    echo "FAIL: sinter binary not found at $BIN" >&2
    exit 1
fi
echo "==> using $BIN"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/sinter-smoke.XXXXXX")"
SERVER_PID=""
cleanup() {
    if [[ -n "$SERVER_PID" ]]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

# --------------------------------------------------------------- server ----
# Minimal threading HTTP server: records every request path to a log, answers
# 200 with body "pong", and sleeps for paths under /slow (used to make the
# fetch abort win the race). Port 0 lets the OS pick a free port; the port is
# published atomically enough via a file the script polls.
cat > "$WORK/server.py" <<'PY'
import http.server
import socketserver
import sys
import time

port_file, request_log = sys.argv[1], sys.argv[2]


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with open(request_log, "a", encoding="utf-8") as log:
            log.write(self.path + "\n")
        if self.path.startswith("/slow"):
            time.sleep(0.25)
        body = b"pong"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


server = Server(("127.0.0.1", 0), Handler)
with open(port_file, "w", encoding="utf-8") as handle:
    handle.write(str(server.server_address[1]))
server.serve_forever()
PY

PORT_FILE="$WORK/port"
REQUEST_LOG="$WORK/requests.log"
python3 "$WORK/server.py" "$PORT_FILE" "$REQUEST_LOG" > "$WORK/server.out" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 200); do
    if [[ -s "$PORT_FILE" ]]; then
        break
    fi
    sleep 0.05
done
if [[ ! -s "$PORT_FILE" ]]; then
    echo "FAIL: local test server did not start" >&2
    cat "$WORK/server.out" >&2 || true
    exit 1
fi
PORT="$(cat "$PORT_FILE")"
URL="http://127.0.0.1:${PORT}"

passed=0
failed=0

run_scenario() {
    local name="$1"
    shift
    echo "==> ${name}"
    # Run the scenario in a subshell with `set -e` active: inside a plain
    # `if fn; then`, bash disables errexit for the whole function body, so
    # only the last command's status would decide the result. The subshell
    # exits non-zero on the first failing command (and preserves the outer
    # counters because they are updated here).
    local status=0
    # Do not put the subshell in an `||` / `if` context: bash then ignores
    # `set -e` inside it for the whole subshell. Temporarily disable the
    # outer errexit instead, let the subshell run with `set -e` active, and
    # capture its status directly.
    set +e
    ( set -e; "$@" )
    status=$?
    set -e
    if [[ "$status" -eq 0 ]]; then
        echo "    PASS: ${name}"
        passed=$((passed + 1))
    else
        echo "    FAIL: ${name} (exit ${status})"
        failed=$((failed + 1))
    fi
    return 0
}

# ------------------------------------------------------- scenario 1: fetch --
scenario_fetch_metrics() {
    mkdir -p "$WORK/fetch"
    cat > "$WORK/fetch/entry.ts" <<EOF
const response = await fetch('${URL}/ping');
const body = await response.text();
if (body !== 'pong') {
    throw new Error('unexpected body: ' + body);
}
export const ok = true;
EOF

    local metrics
    metrics="$("$BIN" run --workers 2 --metrics "$WORK/fetch/entry.ts")"

    python3 - "$metrics" <<'PY'
import json
import sys

data = json.loads(sys.argv[1])
assert data["workers"] == 2, data
for key in (
    "resolve_transpile_ms",
    "init_bootstrap_ms",
    "execute_poll_ms",
    "teardown_reclaim_ms",
):
    value = data["lifecycle"][key]
    assert isinstance(value, (int, float)) and value >= 0, (key, data)
for key in ("queue_wait_ms", "op_marshal_ms", "js_eval_ms", "microtask_drain_ms"):
    value = data["runtime"][key]
    assert isinstance(value, (int, float)) and value >= 0, (key, data)
assert data["runtime"]["js_eval_ms"] > 0, data
rss = data["rss_peak_kb"]
assert rss is None or (isinstance(rss, int) and rss > 0), data
PY

    local requests
    requests="$(wc -l < "$REQUEST_LOG" | tr -d ' ')"
    if [[ "$requests" -ne 2 ]]; then
        echo "expected 2 fetch requests (one per worker), saw ${requests}" >&2
        return 1
    fi
}

# ------------------------------------------------------- scenario 2: abort --
scenario_abort_error() {
    mkdir -p "$WORK/abort"
    cat > "$WORK/abort/entry.ts" <<EOF
const controller = new AbortController();
const pending = fetch('${URL}/slow', { signal: controller.signal });
controller.abort();
let caught: unknown = null;
try {
    await pending;
    throw new Error('fetch should have rejected');
} catch (error) {
    caught = error;
}
if (!caught || (caught as any).name !== 'AbortError') {
    throw new Error('expected AbortError, got ' + caught);
}
if (caught !== controller.signal.reason) {
    throw new Error('rejection must be signal.reason');
}
export const aborted = true;
EOF

    "$BIN" run --workers 2 "$WORK/abort/entry.ts"
}

# --------------------------------------------------------- scenario 3: tsx --
scenario_tsx_and_cache() {
    mkdir -p "$WORK/tsx/src"
    cat > "$WORK/tsx/src/util.ts" <<'EOF'
import { join } from 'node:path';

(globalThis as any).__utilLoads = ((globalThis as any).__utilLoads || 0) + 1;

export function loads(): number {
    return (globalThis as any).__utilLoads;
}

export function normalize(...parts: string[]): string {
    return join('/root', ...parts);
}
EOF
    cat > "$WORK/tsx/src/entry.tsx" <<'EOF'
import { loads as loadsDirect, normalize } from './util';
import { loads as loadsExplicit } from './util.ts';
import * as eventsNs from 'node:events';

const React = {
    createElement(
        type: string,
        props: Record<string, string> | null,
        ...children: unknown[]
    ): string {
        const attrs = props
            ? Object.keys(props).map((key) => ` ${key}="${props[key]}"`).join('')
            : '';
        return `<${type}${attrs}>${children.join('')}</${type}>`;
    },
};

const view = <div class="x">hi</div>;
if (view !== '<div class="x">hi</div>') {
    throw new Error('bad tsx output: ' + view);
}
if (normalize('a', '..', 'b') !== '/root/b') {
    throw new Error('bad node:path join: ' + normalize('a', '..', 'b'));
}
if (loadsDirect() !== 1 || loadsExplicit() !== 1) {
    throw new Error('shared module evaluated more than once');
}
const emitter = new eventsNs.EventEmitter();
let seen = 0;
emitter.on('tick', (value: number) => {
    seen = value;
});
emitter.emit('tick', 9);
if (seen !== 9) {
    throw new Error('node:events bridge broken');
}
export default view;
EOF

    local cache="$WORK/cache"
    "$BIN" run --workers 2 --cache-dir "$cache" "$WORK/tsx/src/entry.tsx"
    if [[ -z "$(ls -A "$cache" 2>/dev/null)" ]]; then
        echo "expected the disk cache to be populated under $cache" >&2
        return 1
    fi
    # Second run is a warm cache hit; it must keep the same semantics.
    "$BIN" run --workers 2 --cache-dir "$cache" "$WORK/tsx/src/entry.tsx"
}

run_scenario "fetch + --metrics (2 workers)" scenario_fetch_metrics
run_scenario "AbortSignal rejection (2 workers)" scenario_abort_error
run_scenario ".tsx + node builtins + disk cache (2 workers)" scenario_tsx_and_cache

echo
echo "Smoke summary: ${passed} passed, ${failed} failed"
if [[ "$failed" -eq 0 ]]; then
    exit 0
fi
exit 1
