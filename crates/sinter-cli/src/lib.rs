//! `sinter-cli` — the `sinter` host binary.
//!
//! # Commands
//!
//! ```text
//! sinter run <entry.ts> [--workers N] [--cache-dir DIR] [--jit on|off] [--metrics]
//! sinter serve <entry.ts> [--listen IP:PORT] [--workers N] [--cache-dir DIR]
//!              [--jit on|off] [--timeout-ms MS] [--metrics] [permission flags]
//! ```
//!
//! `run` compiles the entry module graph once with `sinter-ts`, then spawns
//! `--workers` per-core worker threads (default: available parallelism). Each
//! worker owns one single-threaded [`sinter_core::RuntimeCore`] + event loop
//! for its whole life, registers `sinter-web` (Abort/fetch/URL/streams/crypto)
//! and `sinter-node-lite` (`node:path`, `node:events` via `SyntheticModule`s),
//! evaluates the ESM graph, drains pending async work and drops the runtime on
//! the same thread.
//!
//! `serve` (opt-in, default `--workers 1`, default `--listen 127.0.0.1:8080`)
//! hosts an HTTP/1.1 server with `hyper` on every worker's owner thread. Each
//! worker binds its own `SO_REUSEPORT` socket, evaluates a private copy of the
//! entry module and dispatches requests to the module's default-exported
//! `(Request) => Response | Promise<Response>` handler; `--allow-net` /
//! `--deny-net` / `-A` govern the handler's outbound `fetch()` only. See
//! [`serve`] for the handler contract and shutdown semantics.
//!
//! The process-wide JIT mode is resolved once on the main thread before any
//! worker is spawned (the engine freezes it when the first VM is created) and
//! every worker receives the same [`sinter_core::RuntimeOptions`].
//!
//! `--metrics` prints one JSON object to stdout: for `run` both metric layers
//! stay separate (`lifecycle` with `resolve_transpile_ms` from the main-thread
//! `Loader::load` plus worker sums of `init_bootstrap_ms`, `execute_poll_ms`,
//! `teardown_reclaim_ms`; `runtime` with summed task-level `queue_wait_ms`,
//! `op_marshal_ms`, `js_eval_ms`, `microtask_drain_ms`; `rss_peak_kb` for
//! process `VmHWM` peak RSS after the workers join). For `serve` the report is
//! printed after graceful shutdown with `schema: "sinter-serve-v1"`, per-worker
//! request counts, `handler_thread_owner` / `runtime_drop_thread_owner`
//! invariants and the serving-phase metrics.

#![warn(missing_docs)]

mod args;
mod run;
mod serve;

pub use args::{
    ArgsError, DEFAULT_LISTEN, Invocation, MAX_WORKERS, RunArgs, ServeArgs, USAGE, parse_args,
    parse_args_os,
};
pub use run::{
    CliError, NODE_LITE_BUILTIN_RESOLVER, RunReport, WorkerReport, host_graph_from_module_graph,
    report_json, run,
};
pub use serve::{ServeReport, ServeWorkerReport, serve, serve_report_json};
