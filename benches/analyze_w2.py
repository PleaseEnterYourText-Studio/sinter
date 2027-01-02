#!/usr/bin/env python3
"""Per-worker analysis for sinter bench JSON (schema ``sinter-bench-v3``).

``sinter --metrics`` reports lifecycle/runtime phases **summed across
workers** (``run.rs::report_json``), so a ``--workers 2`` point looks ~2x a
``--workers 1`` point even with zero contention. This script splits the two
effects apart:

* ``per-worker mean``      = summed median / workers;
* ``contention factor``    = per-worker mean(w2) / median(w1); >1 means the
  second worker's presence slowed each worker down;
* ``per-message queue_wait`` estimate: under the ``op_body_read_all``
  protocol each ``fetch()`` settles with exactly 2 completion messages
  (the ``op_fetch`` headers frame + one merged body frame); route_handler.mjs
  does one io fetch per iteration plus a trailing report POST (headers +
  ``text()``), so messages ≈ iterations * workers * 2 + 2 — the estimate is
  only meaningful for w1 points;
* ``wait share``           = blocked recv_timeout share of execute_poll
  (execute_poll minus counted runtime work), i.e. time the owner thread spent
  waiting on the HTTP server instead of doing runtime work.

Usage:
    python3 benches/analyze_w2.py [bench.json]   # default: results/latest.json
"""

from __future__ import annotations

import json
import statistics
import sys
from pathlib import Path

DEFAULT = Path(__file__).resolve().parent / "results" / "latest.json"

LIFECYCLE = ("resolve_transpile_ms", "init_bootstrap_ms", "execute_poll_ms", "teardown_reclaim_ms")
RUNTIME = ("queue_wait_ms", "op_marshal_ms", "js_eval_ms", "microtask_drain_ms")


def per_sample_series(entry: dict) -> dict[str, list[float]]:
    series: dict[str, list[float]] = {}
    for sample in entry.get("raw", {}).get("metrics_samples", []):
        for group, phases in (("lifecycle", LIFECYCLE), ("runtime", RUNTIME)):
            for phase in phases:
                series.setdefault(phase, []).append(float(sample[group].get(phase, 0.0)))
    return series


def fmt(value: float) -> str:
    return f"{value:.2f}"


def analyze(path: Path) -> None:
    data = json.loads(path.read_text(encoding="utf-8"))
    runtimes = {name: entry for name, entry in data["runtimes"].items() if entry.get("status") == "ok"}
    sinter_points = {
        name: entry for name, entry in runtimes.items() if name.startswith("sinter-")
    }

    print(f"bench: {path}")
    print(f"host: cpu_count={data['host'].get('cpu_count')} generated={data.get('generated_at')}")
    print()

    medians: dict[str, dict[str, float]] = {}
    for name, entry in sinter_points.items():
        workers = entry.get("workers", 1)
        iterations = entry.get("iterations", 50)
        series = per_sample_series(entry)
        med = {phase: statistics.median(values) for phase, values in series.items()}
        medians[name] = med
        print(f"== {name} (workers={workers}, verified={entry.get('requests_verified')})")
        print(f"   request latency p50={entry['request_latency_ms']['p50']} ms  "
              f"p99={entry['request_latency_ms']['p99']} ms  "
              f"cold p50={entry['cold_start_ms']['p50']} ms")
        for phase in (*LIFECYCLE, *RUNTIME):
            summed = med[phase]
            per_worker = summed / workers
            print(f"   {phase:24s} summed={fmt(summed):>8s}  per-worker={fmt(per_worker):>8s}")
        # per-message queue_wait: op_body_read_all protocol settles each
        # fetch with 2 completion messages (headers + merged body frame);
        # route_handler.mjs adds one report POST (headers + text) at the end.
        messages = iterations * workers * 2 + 2
        qw_per_msg = med["queue_wait_ms"] / messages
        drain_per_pass = med["microtask_drain_ms"] / messages
        # counted runtime work overlaps wall time (queue_wait is per-message),
        # so the "wait share" is only a rough lower bound of blocked time.
        counted = med["queue_wait_ms"] + med["microtask_drain_ms"] + med["js_eval_ms"] + med["op_marshal_ms"]
        blocked = med["execute_poll_ms"] - counted
        print(f"   -> queue_wait ≈ {fmt(qw_per_msg)} ms/message "
              f"({messages} messages), microtask_drain ≈ {fmt(drain_per_pass)} ms/drain pass")
        print(f"   -> execute_poll minus counted runtime work ≈ {fmt(blocked)} ms "
              f"(owner blocked on server / uncounted idle)")
        print()

    # w1 vs w2 comparison per (profile, jit) pair.
    print("== w2 vs w1 (contention factor = per-worker mean(w2) / median(w1))")
    header = ["pair", "phase", "w1 med", "w2 summed", "w2 per-worker", "contention"]
    print("   " + "  ".join(header))
    for name, entry in sinter_points.items():
        if entry.get("workers") != 2:
            continue
        base = name.rsplit("-w2", 1)[0]
        w1_name = base if base in sinter_points else base + "-w1"
        if w1_name not in medians:
            continue
        w1 = medians[w1_name]
        w2 = medians[name]
        for phase in ("execute_poll_ms", "init_bootstrap_ms", "queue_wait_ms", "microtask_drain_ms"):
            per_worker_w2 = w2[phase] / 2.0
            factor = per_worker_w2 / w1[phase] if w1[phase] else float("nan")
            print(f"   {base:28s} {phase:22s} {fmt(w1[phase]):>8s} {fmt(w2[phase]):>10s} "
                  f"{fmt(per_worker_w2):>10s}   x{factor:.3f}")
    print()
    print("reading: contention ≈ 1.0 -> w2 regression is a summed-accounting artifact;")
    print("         contention > 1 -> real per-worker slowdown from co-running workers.")


if __name__ == "__main__":
    target = Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT
    analyze(target)
