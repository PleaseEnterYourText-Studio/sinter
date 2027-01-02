//! Execution pipeline for `sinter run`: one compiled graph, N per-core workers.
//!
//! # Threading model
//!
//! The main thread only does host-side work that is safe to share:
//!
//! 1. `resolve_transpile` — `sinter_ts::Loader::load(entry)` compiles the graph
//!    once (memory / disk cache hits included) and maps it into the plain-data
//!    [`HostModuleGraph`] (`Send + Sync`, strings and indices only);
//! 2. it spawns `workers` scoped threads. Each worker owns its own
//!    [`RuntimeCore`] and `EventLoop` for its whole life: attaches one VM,
//!    registers [`WebExtension`] and [`NodeLiteExtension`], evaluates the
//!    module graph (`BuiltinModules::JsFunction("nodeLite.importModule")`),
//!    polls until `pending_promise_count() == 0`, then drops the runtime on the
//!    same thread (fixed drop order lives inside `RuntimeCore`);
//! 3. the main thread joins every worker and aggregates the lifecycle timings.
//!
//! Every worker needs its own `SourceTextModule` instances because the engine's
//! GC belongs to the worker's VM; the host graph only carries source text, so
//! each worker parses its own copy inside `eval_module_graph`.
//!
//! # JIT mode
//!
//! The engine freezes `LIBJS_JIT` when the first VM is created, so the mode is
//! resolved once on the main thread (`--jit`, else `LIBJS_JIT`, else the engine
//! default) and the same [`RuntimeOptions`] is cloned into every worker before
//! any thread is spawned.

use std::path::Path;
use std::time::{Duration, Instant};

use sinter_core::{
    BuiltinModules, HostModule, HostModuleGraph, JitMode, RuntimeCore, RuntimeMetrics,
    RuntimeOptions, SinterError,
};
use sinter_node_lite::NodeLiteExtension;
use sinter_ts::{Loader, LoaderError, ModuleGraph, TsOptions};
use sinter_web::WebExtension;

use crate::args::{MAX_WORKERS, RunArgs};

/// Name of the JS builtin resolver exposed by `sinter-node-lite`.
///
/// `globalThis.nodeLite.importModule(specifier)` returns the frozen namespace
/// object for an allow-listed `node:*` specifier; the executor wraps it in a
/// `SyntheticModule` per imported builtin.
pub const NODE_LITE_BUILTIN_RESOLVER: &str = "nodeLite.importModule";

/// Error returned by `sinter run`.
#[derive(Debug)]
pub enum CliError {
    /// A host I/O operation outside the loader failed (for example reading the
    /// current working directory).
    Io {
        /// What was being attempted.
        context: &'static str,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// `sinter-ts` refused to resolve/compile the module graph.
    Load(LoaderError),
    /// `sinter serve` could not bind its listening socket.
    Bind {
        /// Address that failed to bind.
        address: std::net::SocketAddr,
        /// Underlying socket error.
        source: std::io::Error,
    },
    /// Invalid runtime configuration (for example zero workers).
    Config(String),
    /// One or more workers failed; messages are prefixed with the worker index.
    WorkerFailures(Vec<String>),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { context, source } => {
                write!(formatter, "failed to {context}: {source}")
            }
            Self::Load(error) => write!(formatter, "failed to load modules: {error}"),
            Self::Bind { address, source } => {
                write!(formatter, "failed to bind {address}: {source}")
            }
            Self::Config(message) => write!(formatter, "invalid configuration: {message}"),
            Self::WorkerFailures(messages) => {
                write!(formatter, "worker failures: {}", messages.join("; "))
            }
        }
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::Bind { source, .. } => Some(source),
            Self::Load(error) => Some(error),
            Self::Config(_) | Self::WorkerFailures(_) => None,
        }
    }
}

impl From<LoaderError> for CliError {
    fn from(error: LoaderError) -> Self {
        Self::Load(error)
    }
}

/// Lifecycle timings of one worker (`RunReport` layer, wall clock).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerReport {
    /// Zero-based worker index.
    pub worker: usize,
    /// `RuntimeCore::with_options` + extension registration (including
    /// bootstrap JS execution).
    pub init_bootstrap: Duration,
    /// Module graph evaluation plus polling the event loop until
    /// `pending_promise_count() == 0`.
    pub execute_poll: Duration,
    /// Dropping the runtime (realm context, roots, VM detach, event loop).
    pub teardown_reclaim: Duration,
    /// Task-level `RuntimeMetrics` accumulated by this worker's runtime
    /// (queue_wait / op_marshal / js_eval / microtask_drain).
    pub runtime_metrics: RuntimeMetrics,
}

/// Aggregated run report (`RunReport` layer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    /// Number of workers that ran the entry graph.
    pub workers: usize,
    /// Main-thread `Loader::load` (resolve + transpile + graph build).
    pub resolve_transpile: Duration,
    /// Sum of all workers' `init_bootstrap` durations.
    pub init_bootstrap: Duration,
    /// Sum of all workers' `execute_poll` durations.
    pub execute_poll: Duration,
    /// Sum of all workers' `teardown_reclaim` durations.
    pub teardown_reclaim: Duration,
    /// Sum of all workers' task-level `RuntimeMetrics` (same phase names as
    /// `RuntimeCore::metrics`, kept separate from the lifecycle durations).
    pub runtime_metrics: RuntimeMetrics,
    /// Process peak resident set size (kB, `VmHWM`) read from
    /// `/proc/self/status` on Linux after all workers joined; `None` when
    /// unavailable.
    pub rss_peak_kb: Option<u64>,
    /// Per-worker breakdown in worker-index order.
    pub per_worker: Vec<WorkerReport>,
}

/// Formats a run report as a single-line JSON object (used by `--metrics`).
///
/// The two metric layers stay in separate groups with distinct names:
///
/// * `lifecycle` — the `RunReport` wall-clock phases:
///   `resolve_transpile_ms`, `init_bootstrap_ms`, `execute_poll_ms`,
///   `teardown_reclaim_ms` (the three worker phases are summed over workers);
/// * `runtime` — summed task-level `RuntimeMetrics`:
///   `queue_wait_ms`, `op_marshal_ms`, `js_eval_ms`, `microtask_drain_ms`;
/// * `rss_peak_kb` — process peak RSS (`VmHWM`) read after the workers joined
///   (`null` when unavailable).
///
/// All durations are milliseconds with sub-microsecond precision.
#[must_use]
pub fn report_json(report: &RunReport) -> String {
    let body = serde_json::json!({
        "workers": report.workers,
        "lifecycle": {
            "resolve_transpile_ms": millis(report.resolve_transpile),
            "init_bootstrap_ms": millis(report.init_bootstrap),
            "execute_poll_ms": millis(report.execute_poll),
            "teardown_reclaim_ms": millis(report.teardown_reclaim),
        },
        "runtime": {
            "queue_wait_ms": millis(report.runtime_metrics.queue_wait),
            "op_marshal_ms": millis(report.runtime_metrics.op_marshal),
            "js_eval_ms": millis(report.runtime_metrics.js_eval),
            "microtask_drain_ms": millis(report.runtime_metrics.microtask_drain),
        },
        "rss_peak_kb": report.rss_peak_kb,
    });
    body.to_string()
}

/// Process peak resident set size in kB (`VmHWM`), read from
/// `/proc/self/status` on Linux.
///
/// `VmHWM` is the kernel-tracked high-water mark of the resident set, so it
/// captures worker peaks even though it is sampled after they joined.
pub(crate) fn process_rss_peak_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmHWM:")?;
        let value = rest.split_whitespace().next()?;
        value.parse().ok()
    })
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Runs `sinter run`: loads the entry graph once and evaluates it in `workers`
/// independent per-core runtimes.
///
/// # Errors
///
/// Returns [`CliError::Load`] when `sinter-ts` rejects the graph,
/// [`CliError::Config`] for zero workers, and [`CliError::WorkerFailures`]
/// when any worker fails initialization or module evaluation.
pub fn run(args: &RunArgs) -> Result<RunReport, CliError> {
    if args.workers == 0 {
        return Err(CliError::Config(
            "`--workers` must be at least 1".to_owned(),
        ));
    }
    if args.workers > MAX_WORKERS {
        return Err(CliError::Config(format!(
            "`--workers` must be at most {MAX_WORKERS}"
        )));
    }

    let jit_mode = args.jit.unwrap_or_else(JitMode::from_env);
    // Freeze the process-wide JIT mode on the main thread before any worker
    // thread exists, so `LIBJS_JIT` is written while the process is still
    // single-threaded. The permission snapshot is immutable plain data and is
    // cloned into each worker's own `RuntimeOptions`; workers never share
    // mutable permission state.
    let runtime_options = RuntimeOptions::new()
        .with_jit(jit_mode)
        .with_permissions(args.permissions.clone())
        .prepare()
        .map_err(|error| CliError::Config(format!("failed to configure JIT mode: {error}")))?;

    let resolve_start = Instant::now();
    let root = std::env::current_dir().map_err(|source| CliError::Io {
        context: "read the current working directory",
        source,
    })?;
    let host_graph = load_host_graph(&root, &args.entry, args.cache_dir.as_deref())?;
    let resolve_transpile = resolve_start.elapsed();

    let workers = args.workers;
    let timeout = args.timeout;
    let outcomes = std::thread::scope(
        |scope| -> Result<Vec<Result<WorkerReport, String>>, CliError> {
            let mut handles = Vec::with_capacity(workers);
            for index in 0..workers {
                let graph = &host_graph;
                let worker_options = runtime_options.clone();
                let handle = std::thread::Builder::new()
                    .name(format!("sinter-worker-{index}"))
                    .spawn_scoped(scope, move || {
                        worker_main(index, graph, worker_options, timeout)
                    })
                    .map_err(|source| CliError::Io {
                        context: "spawn a worker thread",
                        source,
                    })?;
                handles.push(handle);
            }
            Ok(handles
                .into_iter()
                .enumerate()
                .map(|(index, handle)| {
                    handle.join().unwrap_or_else(|payload| {
                        Err(format!(
                            "worker {index}: panicked: {}",
                            panic_message(payload.as_ref())
                        ))
                    })
                })
                .collect())
        },
    )?;

    let mut failures = Vec::new();
    let mut reports = Vec::new();
    for outcome in outcomes {
        match outcome {
            Ok(report) => reports.push(report),
            Err(message) => failures.push(message),
        }
    }
    if !failures.is_empty() {
        return Err(CliError::WorkerFailures(failures));
    }

    let mut report = RunReport {
        workers,
        resolve_transpile,
        init_bootstrap: Duration::ZERO,
        execute_poll: Duration::ZERO,
        teardown_reclaim: Duration::ZERO,
        runtime_metrics: RuntimeMetrics::default(),
        rss_peak_kb: process_rss_peak_kb(),
        per_worker: reports,
    };
    for worker in &report.per_worker {
        report.init_bootstrap += worker.init_bootstrap;
        report.execute_poll += worker.execute_poll;
        report.teardown_reclaim += worker.teardown_reclaim;
        let metrics = &worker.runtime_metrics;
        report.runtime_metrics.queue_wait += metrics.queue_wait;
        report.runtime_metrics.op_marshal += metrics.op_marshal;
        report.runtime_metrics.js_eval += metrics.js_eval;
        report.runtime_metrics.microtask_drain += metrics.microtask_drain;
    }
    Ok(report)
}

/// Compiles the entry graph with `sinter-ts` and maps it into plain host data.
pub(crate) fn load_host_graph(
    root: &Path,
    entry: &Path,
    cache_dir: Option<&Path>,
) -> Result<HostModuleGraph, LoaderError> {
    let mut loader = Loader::new(root, TsOptions::new(), cache_dir.map(Path::to_path_buf));
    let graph = loader.load(entry)?;
    Ok(host_graph_from_module_graph(&graph))
}

/// Maps a compiled `sinter-ts` graph node-for-node into a [`HostModuleGraph`].
///
/// Node indices (canonical paths) carry over unchanged, so `./a` and `./a.ts`
/// still share one node and one engine module instance per worker.
#[must_use]
pub fn host_graph_from_module_graph(graph: &ModuleGraph) -> HostModuleGraph {
    HostModuleGraph {
        entry: graph.entry,
        modules: graph
            .nodes
            .iter()
            .map(|node| HostModule {
                filename: node.path.to_string_lossy().into_owned(),
                code: node.module.code.clone(),
                dependencies: node.module.dependencies.clone(),
                edges: node.edges.clone(),
                builtin_dependencies: node.builtin_dependencies.clone(),
            })
            .collect(),
    }
}

fn worker_main(
    index: usize,
    graph: &HostModuleGraph,
    options: RuntimeOptions,
    timeout: Option<Duration>,
) -> Result<WorkerReport, String> {
    let init_start = Instant::now();
    let mut core = match RuntimeCore::with_options(options) {
        Ok(core) => core,
        Err(error) => return Err(format!("worker {index}: runtime init failed: {error}")),
    };
    if let Err(error) = core.register_extension(WebExtension) {
        drop(core);
        return Err(format!(
            "worker {index}: failed to register sinter-web: {error}"
        ));
    }
    if let Err(error) = core.register_extension(NodeLiteExtension) {
        drop(core);
        return Err(format!(
            "worker {index}: failed to register sinter-node-lite: {error}"
        ));
    }
    let init_bootstrap = init_start.elapsed();
    // Discard bootstrap metrics so `runtime.*` reports only the execution
    // phase (matching `execute_poll`, not `init_bootstrap`).
    let _bootstrap_metrics = core.take_metrics();

    let execute_start = Instant::now();
    let outcome = execute_graph(&mut core, graph, timeout);
    let execute_poll = execute_start.elapsed();
    let runtime_metrics = core.take_metrics();

    let teardown_start = Instant::now();
    drop(core);
    let teardown_reclaim = teardown_start.elapsed();

    outcome.map_err(|error| format!("worker {index}: {error}"))?;
    Ok(WorkerReport {
        worker: index,
        init_bootstrap,
        execute_poll,
        teardown_reclaim,
        runtime_metrics,
    })
}

/// Evaluates the module graph and drains asynchronous work started at module
/// top level until no pending async-op promises remain.
fn execute_graph(
    core: &mut RuntimeCore,
    graph: &HostModuleGraph,
    timeout: Option<Duration>,
) -> Result<(), SinterError> {
    let deadline = timeout.and_then(|limit| Instant::now().checked_add(limit));
    let remaining = |deadline: Option<Instant>| {
        deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()))
    };
    if remaining(deadline).is_some_and(|left| left.is_zero()) {
        return Err(timeout_error());
    }
    let eval_timeout = remaining(deadline);
    let _entry_namespace = core.eval_module_graph_with_timeout(
        graph,
        BuiltinModules::JsFunction(NODE_LITE_BUILTIN_RESOLVER),
        eval_timeout,
    )?;

    // Top-level awaits are already resolved by `eval_module_graph`; this loop
    // drains work kicked off without awaiting it (for example a bare
    // `fetch(...).then(...)` at module top level).
    loop {
        if core.pending_promise_count() == 0 {
            break;
        }
        if remaining(deadline).is_some_and(|left| left.is_zero()) {
            return Err(timeout_error());
        }
        let report = core.poll_event_loop();
        if core.pending_promise_count() == 0 {
            break;
        }
        if report.is_idle() {
            let mut wait = Duration::from_millis(50);
            if let Some(left) = remaining(deadline) {
                wait = wait.min(left);
                if wait.is_zero() {
                    return Err(timeout_error());
                }
            }
            core.wait_for_progress(wait);
        }
    }
    core.drain_microtasks();
    Ok(())
}

fn timeout_error() -> SinterError {
    SinterError::Timeout {
        message: "execution did not settle before the configured timeout".to_owned(),
    }
}

pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}
