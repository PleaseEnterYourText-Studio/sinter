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
#      `node:path` builtin, cold then warm `--cache-dir`;
#   4. default-deny network policy: fetch without `--allow-net` rejects with
#      `PermissionDenied` and makes zero requests;
#   5. `--allow-net=127.0.0.1:<port>` allows the first hop but blocks a 302
#      redirect to an unauthorized port (`PermissionDenied`, zero requests to
#      the redirected target);
#   6. opt-in `sinter serve` (2 workers, ephemeral port, `--metrics`): serves
#      handler responses, returns 404 for an unknown path, shuts down cleanly
#      on SIGTERM and reports owner-thread/drop invariants.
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
DENIED_SERVER_PID=""
cleanup() {
    if [[ -n "$SERVER_PID" ]]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    if [[ -n "$DENIED_SERVER_PID" ]]; then
        kill "$DENIED_SERVER_PID" 2>/dev/null || true
        wait "$DENIED_SERVER_PID" 2>/dev/null || true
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
import urllib.parse

port_file, request_log = sys.argv[1], sys.argv[2]


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with open(request_log, "a", encoding="utf-8") as log:
            log.write(self.path + "\n")
        parsed = urllib.parse.urlsplit(self.path)
        if parsed.path == "/redirect":
            params = urllib.parse.parse_qs(parsed.query)
            target = params.get("to", [""])[0]
            self.send_response(302)
            self.send_header("Location", target)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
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

DENIED_PORT_FILE="$WORK/denied-port"
DENIED_REQUEST_LOG="$WORK/denied-requests.log"
python3 "$WORK/server.py" "$DENIED_PORT_FILE" "$DENIED_REQUEST_LOG" > "$WORK/denied-server.out" 2>&1 &
DENIED_SERVER_PID=$!

for _ in $(seq 1 200); do
    if [[ -s "$PORT_FILE" && -s "$DENIED_PORT_FILE" ]]; then
        break
    fi
    sleep 0.05
done
if [[ ! -s "$PORT_FILE" ]]; then
    echo "FAIL: local test server did not start" >&2
    cat "$WORK/server.out" >&2 || true
    exit 1
fi
if [[ ! -s "$DENIED_PORT_FILE" ]]; then
    echo "FAIL: denied-target test server did not start" >&2
    cat "$WORK/denied-server.out" >&2 || true
    exit 1
fi
PORT="$(cat "$PORT_FILE")"
DENIED_PORT="$(cat "$DENIED_PORT_FILE")"
URL="http://127.0.0.1:${PORT}"
DENIED_URL="http://127.0.0.1:${DENIED_PORT}"

count_lines() {
    if [[ -f "$1" ]]; then
        wc -l < "$1" | tr -d ' '
    else
        echo 0
    fi
}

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
    metrics="$("$BIN" run --workers 2 --allow-net="127.0.0.1:${PORT}" --metrics "$WORK/fetch/entry.ts")"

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
    requests="$(count_lines "$REQUEST_LOG")"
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

    "$BIN" run --workers 2 --allow-net="127.0.0.1:${PORT}" "$WORK/abort/entry.ts"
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

# ------------------------------------- scenario 4: default-deny network --
scenario_default_deny_network() {
    local before after
    before="$(count_lines "$REQUEST_LOG")"
    mkdir -p "$WORK/deny"
    cat > "$WORK/deny/entry.ts" <<EOF
let caught: any = null;
try {
    await fetch('${URL}/ping');
    throw new Error('fetch should have been denied');
} catch (error) {
    caught = error;
}
if (!caught || caught.name !== 'PermissionDenied') {
    throw new Error('expected PermissionDenied, got ' + caught);
}
if (caught.code !== 'ERR_PERMISSION_DENIED') {
    throw new Error('unexpected code: ' + caught.code);
}
if (!String(caught.message).startsWith('Requires net access to "127.0.0.1:${PORT}"')) {
    throw new Error('unexpected message: ' + caught.message);
}
export const denied = true;
EOF
    "$BIN" run --workers 2 "$WORK/deny/entry.ts"
    after="$(count_lines "$REQUEST_LOG")"
    if [[ "$after" -ne "$before" ]]; then
        echo "denied fetch reached the server (${before} -> ${after})" >&2
        return 1
    fi
}

# ---------------------------------- scenario 5: redirect cross-target -----
scenario_redirect_cross_target_denied() {
    local before_allowed before_denied
    before_allowed="$(count_lines "$REQUEST_LOG")"
    before_denied="$(count_lines "$DENIED_REQUEST_LOG")"
    mkdir -p "$WORK/redirect"
    cat > "$WORK/redirect/entry.ts" <<EOF
let caught: any = null;
try {
    await fetch('${URL}/redirect?to=${DENIED_URL}/secret');
    throw new Error('redirect should have been denied');
} catch (error) {
    caught = error;
}
if (!caught || caught.name !== 'PermissionDenied') {
    throw new Error('expected PermissionDenied, got ' + caught);
}
if (caught.code !== 'ERR_PERMISSION_DENIED') {
    throw new Error('unexpected code: ' + caught.code);
}
const expected = 'Requires net access to "127.0.0.1:${DENIED_PORT}"';
if (!String(caught.message).includes(expected)) {
    throw new Error('unexpected message: ' + caught.message);
}
export const blocked = true;
EOF
    "$BIN" run --workers 1 --allow-net="127.0.0.1:${PORT}" "$WORK/redirect/entry.ts"
    local after_allowed after_denied
    after_allowed="$(count_lines "$REQUEST_LOG")"
    after_denied="$(count_lines "$DENIED_REQUEST_LOG")"
    if [[ "$after_allowed" -ne $((before_allowed + 1)) ]]; then
        echo "expected exactly one request to the allowed server (${before_allowed} -> ${after_allowed})" >&2
        return 1
    fi
    if [[ "$after_denied" -ne "$before_denied" ]]; then
        echo "unauthorized redirect target received a request (${before_denied} -> ${after_denied})" >&2
        return 1
    fi
}

# ------------------------------------------------------- scenario 6: serve --
scenario_serve_http() {
    mkdir -p "$WORK/serve"
    cat > "$WORK/serve/entry.ts" <<'EOF'
export default function handler(request: Request): Response {
    const url = new URL(request.url);
    if (url.pathname === '/ping') {
        return new Response('serve-pong', { headers: { 'x-served-by': 'sinter' } });
    }
    return new Response('not found', { status: 404 });
}
EOF

    local err_log="$WORK/serve/stderr.log"
    local out_log="$WORK/serve/stdout.log"
    local SERVE_PID=""
    trap 'if [[ -n "${SERVE_PID:-}" ]]; then kill "$SERVE_PID" 2>/dev/null || true; wait "$SERVE_PID" 2>/dev/null || true; fi' EXIT

    "$BIN" serve --workers 2 --listen 127.0.0.1:0 --metrics "$WORK/serve/entry.ts" \
        >"$out_log" 2>"$err_log" &
    SERVE_PID=$!

    local addr=""
    for _ in $(seq 1 300); do
        if grep -q 'listening on http://' "$err_log" 2>/dev/null; then
            addr="$(grep -o 'http://[^ ]*' "$err_log" | head -1)"
            break
        fi
        if ! kill -0 "$SERVE_PID" 2>/dev/null; then
            echo "sinter serve exited before listening" >&2
            cat "$err_log" >&2 || true
            return 1
        fi
        sleep 0.05
    done
    if [[ -z "$addr" ]]; then
        echo "sinter serve did not report its listen address" >&2
        cat "$err_log" >&2 || true
        return 1
    fi

    python3 - "$addr" <<'PY'
import sys
import urllib.error
import urllib.request

base = sys.argv[1]
with urllib.request.urlopen(base + "/ping", timeout=5) as response:
    assert response.status == 200, response.status
    assert response.headers.get("x-served-by") == "sinter", response.headers
    body = response.read().decode("utf-8")
    assert body == "serve-pong", body
try:
    urllib.request.urlopen(base + "/missing", timeout=5)
except urllib.error.HTTPError as error:
    assert error.code == 404, error.code
else:
    raise AssertionError("expected 404 for /missing")
PY

    kill -TERM "$SERVE_PID"
    if ! wait "$SERVE_PID"; then
        echo "sinter serve did not exit cleanly on SIGTERM" >&2
        cat "$err_log" >&2 || true
        return 1
    fi
    SERVE_PID=""

    python3 - "$out_log" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    data = json.load(handle)
assert data["schema"] == "sinter-serve-v1", data
assert data["workers"] == 2, data
assert data["requests"] == 2, data
for worker in data["per_worker"]:
    assert worker["handler_thread_owner"] is True, worker
    assert worker["runtime_drop_thread_owner"] is True, worker
PY
}

run_scenario "fetch + --metrics (2 workers)" scenario_fetch_metrics
run_scenario "AbortSignal rejection (2 workers)" scenario_abort_error
run_scenario ".tsx + node builtins + disk cache (2 workers)" scenario_tsx_and_cache
run_scenario "default-deny network permission (2 workers)" scenario_default_deny_network
run_scenario "redirect to unauthorized target blocked" scenario_redirect_cross_target_denied
run_scenario "serve HTTP ingress + graceful SIGTERM (2 workers)" scenario_serve_http

echo
echo "Smoke summary: ${passed} passed, ${failed} failed"
if [[ "$failed" -eq 0 ]]; then
    exit 0
fi
exit 1
