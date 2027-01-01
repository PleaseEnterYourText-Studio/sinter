//! `sinter-cli` — the `sinter` host binary.
//!
//! # Commands
//!
//! ```text
//! sinter run <entry.ts> [--workers N] [--cache-dir DIR] [--jit on|off] [--metrics]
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
//! The process-wide JIT mode is resolved once on the main thread before any
//! worker is spawned (the engine freezes it when the first VM is created) and
//! every worker receives the same [`sinter_core::RuntimeOptions`].
//!
//! `--metrics` prints one JSON object to stdout with both metric layers kept
//! separate: `lifecycle` (`resolve_transpile_ms` from the main-thread
//! `Loader::load`, plus the sums over workers of `init_bootstrap_ms`,
//! `execute_poll_ms`, `teardown_reclaim_ms`), `runtime` (summed task-level
//! `queue_wait_ms`, `op_marshal_ms`, `js_eval_ms`, `microtask_drain_ms`) and
//! `rss_peak_kb` (process `VmHWM` peak RSS after the workers join).

#![warn(missing_docs)]

mod args;
mod run;

pub use args::{ArgsError, Invocation, MAX_WORKERS, RunArgs, USAGE, parse_args, parse_args_os};
pub use run::{
    CliError, NODE_LITE_BUILTIN_RESOLVER, RunReport, WorkerReport, host_graph_from_module_graph,
    report_json, run,
};
