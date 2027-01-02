//! Opt-in HTTP/1.1 ingress for `sinter serve`.
//!
//! # Threading model
//!
//! The main thread compiles the module graph once, freezes the JIT mode and
//! permission snapshot, then binds one `SO_REUSEPORT` listening socket per
//! worker. Each worker thread owns:
//!
//! * one single-threaded [`RuntimeCore`] (created, used and dropped on that
//!   thread — the `!Send + !Sync` VM never crosses threads);
//! * one `tokio` current-thread runtime + `LocalSet` that accepts HTTP/1.1
//!   connections with `hyper` and drives every request handler on the same
//!   owner thread;
//! * one evaluator of the entry module graph (private to that worker), so
//!   module-level state is per-worker; requests are spread across workers by
//!   the kernel's `SO_REUSEPORT` hash.
//!
//! # Handler contract
//!
//! The entry module must default-export a function:
//!
//! ```js
//! export default async function handler(request: Request): Promise<Response> {
//!   return new Response("ok");
//! }
//! ```
//!
//! The handler receives a web `Request` built from the incoming HTTP request
//! (method, `http://<Host><path?query>` URL, headers, UTF-8 body) and may
//! return a `Response`, a `string` (200 `text/plain`), or a plain
//! `{ status, headers, body }` object. The returned value may be synchronous
//! or a promise; asynchronous work (`fetch`, timers, microtasks) is advanced
//! by the runtime's event loop while the worker thread waits.
//!
//! # Concurrency and shutdown boundaries
//!
//! * One request is processed at a time per worker (the runtime core is
//!   single-threaded and handler execution blocks the owner thread while it
//!   polls/wires completions); scale with `--workers` rather than concurrent
//!   requests within one worker.
//! * Responses use `Connection: close` (HTTP/1.1 keep-alive is disabled), so
//!   every request is a fresh TCP connection: this makes `SO_REUSEPORT`
//!   distribution observable per request and makes graceful drain bounded.
//! * On `SIGINT`/`SIGTERM` the accept loops stop, in-flight connections get a
//!   bounded grace period to finish, then tasks, the tokio runtime and finally
//!   the `RuntimeCore` are dropped on the owner thread.
//! * Request bodies are limited to 1 MiB and must be valid UTF-8; responses
//!   are UTF-8 text. Binary bodies, keep-alive, TLS and WebSocket are outside
//!   this slice.

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::io::Write;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value as JsonValue, json};
use sinter_core::{
    BuiltinModules, HostModule, HostModuleGraph, RuntimeCore, RuntimeMetrics, RuntimeOptions,
};
use sinter_node_lite::NodeLiteExtension;
use sinter_web::WebExtension;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::task::LocalSet;

use crate::args::{MAX_WORKERS, ServeArgs};
use crate::run::{
    CliError, NODE_LITE_BUILTIN_RESOLVER, load_host_graph, panic_message, process_rss_peak_kb,
};

/// Maximum accepted request body size (1 MiB).
const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// How long a shutdown waits for in-flight connections to finish before
/// aborting remaining tasks.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Poll interval used by accept loops to notice shutdown between accepts.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Filename of the synthetic wrapper module appended to the entry graph.
const SERVE_WRAPPER_FILENAME: &str = "<sinter-serve-entry>";

/// Synthetic wrapper module: imports the entry's default export and installs
/// it into the serve harness before normal evaluation returns.
const SERVE_WRAPPER_JS: &str = "\
import handler from 'sinter:entry';
globalThis.__sinterServeHarness.install(handler);
";

/// Harness evaluated once per worker after extensions are registered and
/// before the entry graph. It owns the installed handler, bridges the plain
/// JSON request/reply protocol with web `Request`/`Response`, and exposes a
/// generation counter so a timed-out request cannot settle a later one.
const SERVE_HARNESS_JS: &str = r#"
(() => {
  const state = {
    handler: null,
    generation: 0,
    pending: false,
    result: '',
  };

  function install(handler) {
    if (typeof handler !== 'function') {
      throw new TypeError(
        'sinter serve: entry module must default-export a handler function',
      );
    }
    state.handler = handler;
  }

  function reset() {
    state.generation += 1;
    state.pending = false;
    state.result = '';
  }

  function replyFromResponse(response) {
    const headers = {};
    for (const [name, value] of response.headers) {
      headers[name] = value;
    }
    return response.text().then((body) => ({
      ok: true,
      status: response.status,
      headers,
      body,
    }));
  }

  function toReply(value) {
    if (typeof value === 'string') {
      return {
        ok: true,
        status: 200,
        headers: { 'content-type': 'text/plain; charset=utf-8' },
        body: value,
      };
    }
    if (
      value !== null &&
      typeof value === 'object' &&
      typeof value.status === 'number' &&
      typeof value.body === 'string'
    ) {
      const headers = {};
      if (value.headers !== null && typeof value.headers === 'object') {
        for (const [name, headerValue] of Object.entries(value.headers)) {
          headers[String(name).toLowerCase()] = String(headerValue);
        }
      }
      return { ok: true, status: value.status, headers, body: value.body };
    }
    throw new TypeError(
      'sinter serve: handler must return a Response, a string, or an object with numeric status and string body',
    );
  }

  function describeError(error) {
    if (error !== null && typeof error === 'object') {
      return {
        name: typeof error.name === 'string' ? error.name : 'Error',
        code: typeof error.code === 'string' ? error.code : '',
        message: typeof error.message === 'string' ? error.message : String(error),
      };
    }
    return { name: 'Error', code: '', message: String(error) };
  }

  function start(requestJson) {
    if (state.handler === null) {
      throw new TypeError('sinter serve: handler is not installed');
    }
    if (state.pending) {
      throw new Error('sinter serve: a request is already in flight on this worker');
    }
    state.pending = true;
    state.result = '';
    const generation = state.generation;
    const spec = JSON.parse(requestJson);
    const init = { method: spec.method, headers: spec.headers };
    if (
      spec.body !== null &&
      spec.body !== undefined &&
      spec.method !== 'GET' &&
      spec.method !== 'HEAD'
    ) {
      init.body = spec.body;
    }
    Promise.resolve()
      .then(() => state.handler(new Request(spec.url, init)))
      .then((value) => {
        if (value instanceof Response) {
          return replyFromResponse(value);
        }
        return toReply(value);
      })
      .then(
        (reply) => {
          if (state.generation !== generation) {
            return;
          }
          state.result = JSON.stringify(reply);
          state.pending = false;
        },
        (error) => {
          if (state.generation !== generation) {
            return;
          }
          state.result = JSON.stringify({ ok: false, error: describeError(error) });
          state.pending = false;
        },
      );
  }

  function takeResult() {
    if (state.pending) {
      return '';
    }
    const result = state.result;
    state.result = '';
    return result;
  }

  globalThis.__sinterServeHarness = { install, start, takeResult, reset };
})();
"#;

/// Lifecycle and accounting report of one `sinter serve` worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeWorkerReport {
    /// Zero-based worker index.
    pub worker: usize,
    /// Requests dispatched to this worker (including requests that ended in
    /// an error response).
    pub requests: u64,
    /// Whether every handler invocation observed its worker owner thread
    /// (asserted at each dispatch).
    pub handler_thread_owner: bool,
    /// Whether the worker's `RuntimeCore` was dropped on its owner thread.
    pub runtime_drop_thread_owner: bool,
    /// Runtime creation, extension registration, harness evaluation and
    /// entry-module evaluation.
    pub startup: Duration,
    /// Dropping the runtime after the serve loop exits.
    pub teardown_reclaim: Duration,
    /// Task-level runtime metrics collected while serving requests (the
    /// bootstrap/startup counters are reset before the accept loop starts).
    pub runtime_metrics: RuntimeMetrics,
}

/// Aggregated report printed by `sinter serve --metrics` after shutdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeReport {
    /// Actual bound listen address (resolves port 0 to the chosen port).
    pub listen: SocketAddr,
    /// Number of workers that served the entry graph.
    pub workers: usize,
    /// Sum of requests handled by all workers.
    pub requests: u64,
    /// Process peak resident set size (kB, `VmHWM`) sampled after workers
    /// joined; `None` when unavailable.
    pub rss_peak_kb: Option<u64>,
    /// Sum of workers' startup durations.
    pub startup: Duration,
    /// Sum of workers' teardown durations.
    pub teardown_reclaim: Duration,
    /// Sum of workers' task-level runtime metrics.
    pub runtime_metrics: RuntimeMetrics,
    /// Per-worker breakdown in worker-index order.
    pub per_worker: Vec<ServeWorkerReport>,
}

/// Formats a serve report as a single-line JSON object
/// (`schema: "sinter-serve-v1"`).
#[must_use]
pub fn serve_report_json(report: &ServeReport) -> String {
    let per_worker: Vec<JsonValue> = report
        .per_worker
        .iter()
        .map(|worker| {
            json!({
                "worker": worker.worker,
                "requests": worker.requests,
                "handler_thread_owner": worker.handler_thread_owner,
                "runtime_drop_thread_owner": worker.runtime_drop_thread_owner,
                "startup_ms": millis(worker.startup),
                "teardown_reclaim_ms": millis(worker.teardown_reclaim),
                "runtime": runtime_json(&worker.runtime_metrics),
            })
        })
        .collect();
    json!({
        "schema": "sinter-serve-v1",
        "listen": report.listen.to_string(),
        "workers": report.workers,
        "requests": report.requests,
        "lifecycle": {
            "startup_ms": millis(report.startup),
            "teardown_reclaim_ms": millis(report.teardown_reclaim),
        },
        "runtime": runtime_json(&report.runtime_metrics),
        "rss_peak_kb": report.rss_peak_kb,
        "per_worker": per_worker,
    })
    .to_string()
}

fn runtime_json(metrics: &RuntimeMetrics) -> JsonValue {
    json!({
        "queue_wait_ms": millis(metrics.queue_wait),
        "op_marshal_ms": millis(metrics.op_marshal),
        "js_eval_ms": millis(metrics.js_eval),
        "microtask_drain_ms": millis(metrics.microtask_drain),
    })
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Runs `sinter serve`: compiles the entry graph once, starts `workers`
/// per-core HTTP/1.1 workers sharing the listen address with `SO_REUSEPORT`,
/// and blocks until `SIGINT`/`SIGTERM`, then shuts down gracefully and returns
/// the aggregated report.
///
/// # Errors
///
/// Returns [`CliError::Load`] when `sinter-ts` rejects the graph,
/// [`CliError::Config`] for invalid worker/timeout configuration,
/// [`CliError::Bind`] when a listening socket cannot be bound,
/// [`CliError::Io`] when the current directory cannot be read or a worker
/// thread cannot be spawned, and [`CliError::WorkerFailures`] when any worker
/// fails startup or teardown (for example a missing default export or a
/// startup exception).
pub fn serve(args: &ServeArgs) -> Result<ServeReport, CliError> {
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

    let jit_mode = args.jit.unwrap_or_else(sinter_core::JitMode::from_env);
    // Freeze the process-wide JIT mode on the main thread before any worker
    // thread exists, exactly like `sinter run`.
    let runtime_options = RuntimeOptions::new()
        .with_jit(jit_mode)
        .with_permissions(args.permissions.clone())
        .prepare()
        .map_err(|error| CliError::Config(format!("failed to configure JIT mode: {error}")))?;

    let root = std::env::current_dir().map_err(|source| CliError::Io {
        context: "read the current working directory",
        source,
    })?;
    let host_graph = load_host_graph(&root, &args.entry, args.cache_dir.as_deref())?;
    let serve_graph = wrap_graph_for_serve(&host_graph);

    let (sockets, listen) = bind_worker_sockets(args.listen, args.workers)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (events_tx, events_rx) = mpsc::channel();

    thread::scope(|scope| -> Result<ServeReport, CliError> {
        let mut handles = Vec::with_capacity(args.workers);
        let mut spawn_error = None;
        for (index, socket) in sockets.into_iter().enumerate() {
            let setup = WorkerSetup {
                index,
                graph: &serve_graph,
                options: runtime_options.clone(),
                timeout: args.timeout,
                socket,
                listen,
                stop: Arc::clone(&stop),
                events: events_tx.clone(),
            };
            match thread::Builder::new()
                .name(format!("sinter-serve-{index}"))
                .spawn_scoped(scope, move || serve_worker_main(setup))
            {
                Ok(handle) => handles.push(handle),
                Err(source) => {
                    spawn_error = Some(CliError::Io {
                        context: "spawn a serve worker thread",
                        source,
                    });
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }
        drop(events_tx);

        if let Some(error) = spawn_error {
            for handle in handles {
                let _ = handle.join();
            }
            return Err(error);
        }

        let mut ready = 0usize;
        let mut startup_failures = Vec::new();
        while ready + startup_failures.len() < args.workers {
            match events_rx.recv() {
                Ok(WorkerEvent::Ready) => ready += 1,
                Ok(WorkerEvent::Failed(message)) => startup_failures.push(message),
                Err(_) => break,
            }
        }
        if !startup_failures.is_empty() {
            stop.store(true, Ordering::SeqCst);
            for handle in handles {
                let _ = handle.join();
            }
            return Err(CliError::WorkerFailures(startup_failures));
        }
        if ready != args.workers {
            stop.store(true, Ordering::SeqCst);
            for handle in handles {
                let _ = handle.join();
            }
            return Err(CliError::Config(format!(
                "only {ready} of {} serve workers became ready",
                args.workers
            )));
        }

        eprintln!(
            "sinter serve listening on http://{listen} (workers={})",
            args.workers
        );
        let _ = std::io::stderr().flush();

        let signal_outcome = wait_for_shutdown_signal();
        stop.store(true, Ordering::SeqCst);

        let mut per_worker = Vec::with_capacity(args.workers);
        let mut failures = Vec::new();
        for (index, handle) in handles.into_iter().enumerate() {
            match handle.join() {
                Ok(Ok(report)) => per_worker.push(report),
                Ok(Err(message)) => failures.push(message),
                Err(payload) => failures.push(format!(
                    "worker {index}: panicked: {}",
                    panic_message(payload.as_ref())
                )),
            }
        }
        if let Err(source) = signal_outcome {
            return Err(CliError::Io {
                context: "install or wait for shutdown signals",
                source,
            });
        }
        if !failures.is_empty() {
            return Err(CliError::WorkerFailures(failures));
        }
        per_worker.sort_by_key(|worker| worker.worker);
        let mut report = ServeReport {
            listen,
            workers: args.workers,
            requests: 0,
            rss_peak_kb: process_rss_peak_kb(),
            startup: Duration::ZERO,
            teardown_reclaim: Duration::ZERO,
            runtime_metrics: RuntimeMetrics::default(),
            per_worker,
        };
        for worker in &report.per_worker {
            report.requests += worker.requests;
            report.startup += worker.startup;
            report.teardown_reclaim += worker.teardown_reclaim;
            let metrics = &worker.runtime_metrics;
            report.runtime_metrics.queue_wait += metrics.queue_wait;
            report.runtime_metrics.op_marshal += metrics.op_marshal;
            report.runtime_metrics.js_eval += metrics.js_eval;
            report.runtime_metrics.microtask_drain += metrics.microtask_drain;
        }
        Ok(report)
    })
}

/// Appends a synthetic wrapper module that installs the entry's default export
/// into the serve harness, keeping the compiled graph plain data.
fn wrap_graph_for_serve(graph: &HostModuleGraph) -> HostModuleGraph {
    let mut wrapped = graph.clone();
    let entry = wrapped.entry;
    let wrapper = wrapped.modules.len();
    wrapped.modules.push(HostModule {
        filename: SERVE_WRAPPER_FILENAME.to_owned(),
        code: SERVE_WRAPPER_JS.to_owned(),
        dependencies: vec!["sinter:entry".to_owned()],
        edges: vec![entry],
        builtin_dependencies: Vec::new(),
    });
    wrapped.entry = wrapper;
    wrapped
}

/// Binds one `SO_REUSEPORT` TCP listener per worker. The first socket resolves
/// an ephemeral port (`:0`) and the resolved address is reused by the others.
fn bind_worker_sockets(
    listen: SocketAddr,
    workers: usize,
) -> Result<(Vec<std::net::TcpListener>, SocketAddr), CliError> {
    let domain = match listen {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let mut sockets = Vec::with_capacity(workers);
    let mut address = listen;
    for _ in 0..workers {
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
            .map_err(|source| CliError::Bind { address, source })?;
        socket
            .set_reuse_address(true)
            .map_err(|source| CliError::Bind { address, source })?;
        #[cfg(unix)]
        socket
            .set_reuse_port(true)
            .map_err(|source| CliError::Bind { address, source })?;
        socket
            .set_nonblocking(true)
            .map_err(|source| CliError::Bind { address, source })?;
        socket
            .bind(&address.into())
            .map_err(|source| CliError::Bind { address, source })?;
        socket
            .listen(1024)
            .map_err(|source| CliError::Bind { address, source })?;
        let listener: std::net::TcpListener = socket.into();
        if sockets.is_empty() {
            address = listener
                .local_addr()
                .map_err(|source| CliError::Bind { address, source })?;
        }
        sockets.push(listener);
    }
    Ok((sockets, address))
}

/// Waits for `SIGINT` or `SIGTERM` (Unix) / Ctrl-C (other platforms).
fn wait_for_shutdown_signal() -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await
        }
    })
}

enum WorkerEvent {
    Ready,
    Failed(String),
}

struct WorkerSetup<'a> {
    index: usize,
    graph: &'a HostModuleGraph,
    options: RuntimeOptions,
    timeout: Option<Duration>,
    socket: std::net::TcpListener,
    listen: SocketAddr,
    stop: Arc<AtomicBool>,
    events: Sender<WorkerEvent>,
}

/// Owner-thread state shared only between the worker's accept loop and its
/// `LocalSet` connection tasks (both run on the same thread).
struct ServeRuntime {
    core: RuntimeCore,
    owner: ThreadId,
    worker: usize,
    timeout: Option<Duration>,
    requests: u64,
    handler_thread_violations: u64,
}

enum HandlerOutcome {
    Reply(String),
    Timeout,
}

impl ServeRuntime {
    fn dispatch_script(&mut self, script: &str) -> Result<HandlerOutcome, String> {
        if thread::current().id() != self.owner {
            self.handler_thread_violations += 1;
            return Err("handler invoked off its owner thread".to_owned());
        }
        self.requests += 1;
        self.core
            .eval_script("<serve:start>", script)
            .map_err(|error| format!("failed to start handler: {error}"))?;
        let deadline = self
            .timeout
            .and_then(|limit| Instant::now().checked_add(limit));
        loop {
            self.core.poll_event_loop();
            let taken = self
                .core
                .eval_script(
                    "<serve:result>",
                    "globalThis.__sinterServeHarness.takeResult()",
                )
                .map_err(|error| format!("failed to read handler result: {error}"))
                .and_then(|value| {
                    self.core
                        .value_to_string(value)
                        .map_err(|error| format!("failed to decode handler result: {error}"))
                })?;
            if !taken.is_empty() {
                return Ok(HandlerOutcome::Reply(taken));
            }
            let wait = match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = self.core.eval_script(
                            "<serve:timeout>",
                            "globalThis.__sinterServeHarness.reset()",
                        );
                        return Ok(HandlerOutcome::Timeout);
                    }
                    deadline
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20))
                }
                None => Duration::from_millis(50),
            };
            if !wait.is_zero() {
                let _ = self.core.wait_for_progress(wait);
            }
        }
    }
}

/// Decrements the active connection count when a connection task ends (also
/// when the task is aborted during `LocalSet` teardown).
struct ActiveGuard {
    active: Rc<Cell<usize>>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let current = self.active.get();
        self.active.set(current.saturating_sub(1));
    }
}

fn serve_worker_main(setup: WorkerSetup<'_>) -> Result<ServeWorkerReport, String> {
    let WorkerSetup {
        index,
        graph,
        options,
        timeout,
        socket,
        listen,
        stop,
        events,
    } = setup;
    let owner = thread::current().id();
    let startup_start = Instant::now();

    let fail_startup = |message: String| -> Result<ServeWorkerReport, String> {
        let _ = events.send(WorkerEvent::Failed(message.clone()));
        Err(message)
    };

    let mut core = match RuntimeCore::with_options(options) {
        Ok(core) => core,
        Err(error) => {
            return fail_startup(format!("worker {index}: runtime init failed: {error}"));
        }
    };
    if let Err(error) = core.register_extension(WebExtension) {
        drop(core);
        return fail_startup(format!(
            "worker {index}: failed to register sinter-web: {error}"
        ));
    }
    if let Err(error) = core.register_extension(NodeLiteExtension) {
        drop(core);
        return fail_startup(format!(
            "worker {index}: failed to register sinter-node-lite: {error}"
        ));
    }
    if let Err(error) = core
        .eval_script("<serve:harness>", SERVE_HARNESS_JS)
        .and_then(|_| {
            core.eval_module_graph_with_timeout(
                graph,
                BuiltinModules::JsFunction(NODE_LITE_BUILTIN_RESOLVER),
                timeout,
            )
        })
    {
        drop(core);
        return fail_startup(format!("worker {index}: startup failed: {error}"));
    }
    let startup = startup_start.elapsed();
    // Serving metrics cover the request phase only, like `sinter run` resets
    // bootstrap metrics before evaluating the entry module.
    let _startup_metrics = core.take_metrics();

    let tokio_rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            drop(core);
            return fail_startup(format!(
                "worker {index}: failed to build tokio runtime: {error}"
            ));
        }
    };
    let listener = {
        let _guard = tokio_rt.enter();
        match TcpListener::from_std(socket) {
            Ok(listener) => listener,
            Err(error) => {
                drop(tokio_rt);
                drop(core);
                return fail_startup(format!(
                    "worker {index}: failed to adopt listen socket: {error}"
                ));
            }
        }
    };

    let shared = Rc::new(RefCell::new(ServeRuntime {
        core,
        owner,
        worker: index,
        timeout,
        requests: 0,
        handler_thread_violations: 0,
    }));
    let _ = events.send(WorkerEvent::Ready);

    let active = Rc::new(Cell::new(0usize));
    let local = LocalSet::new();
    let shared_for_block = Rc::clone(&shared);
    let active_for_block = Rc::clone(&active);
    let stop_for_block = Arc::clone(&stop);
    local.block_on(&tokio_rt, async move {
        loop {
            if stop_for_block.load(Ordering::SeqCst) {
                break;
            }
            match tokio::time::timeout(ACCEPT_POLL_INTERVAL, listener.accept()).await {
                Err(_elapsed) => continue,
                Ok(Err(error)) => {
                    if stop_for_block.load(Ordering::SeqCst) {
                        break;
                    }
                    eprintln!("sinter serve worker {index}: accept error: {error}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(Ok((stream, _peer))) => {
                    if stop_for_block.load(Ordering::SeqCst) {
                        drop(stream);
                        break;
                    }
                    active_for_block.set(active_for_block.get() + 1);
                    let guard = ActiveGuard {
                        active: Rc::clone(&active_for_block),
                    };
                    let runtime_for_conn = Rc::clone(&shared_for_block);
                    tokio::task::spawn_local(async move {
                        let _guard = guard;
                        let service = service_fn(move |request: Request<Incoming>| {
                            let runtime = Rc::clone(&runtime_for_conn);
                            async move {
                                Ok::<_, Infallible>(handle_request(runtime, request, listen).await)
                            }
                        });
                        let io = TokioIo::new(stream);
                        if let Err(error) = http1::Builder::new()
                            .keep_alive(false)
                            .serve_connection(io, service)
                            .await
                            && !(error.is_incomplete_message()
                                || error.is_closed()
                                || error.is_canceled())
                        {
                            eprintln!("sinter serve worker {index}: connection error: {error}");
                        }
                    });
                }
            }
        }
        // Graceful drain: let in-flight connections finish within the grace
        // window before `LocalSet` teardown aborts whatever remains.
        let drain_deadline = Instant::now() + SHUTDOWN_GRACE;
        while active_for_block.get() > 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });

    // Fixed teardown order on the owner thread: local tasks -> tokio runtime
    // -> runtime core. `drop(local)` drops connection tasks and their Rc
    // clones, so `Rc::try_unwrap` can move the core out and drop it here.
    drop(local);
    drop(tokio_rt);
    let requests = shared.borrow().requests;
    let handler_thread_owner = shared.borrow().handler_thread_violations == 0;
    let runtime_metrics = shared.borrow().core.metrics();
    let teardown_start = Instant::now();
    let shared = Rc::try_unwrap(shared)
        .map_err(|_| format!("worker {index}: runtime still shared at teardown"))?;
    let ServeRuntime { core, .. } = shared.into_inner();
    let drop_thread_owner = thread::current().id() == owner;
    drop(core);
    let teardown_reclaim = teardown_start.elapsed();

    Ok(ServeWorkerReport {
        worker: index,
        requests,
        handler_thread_owner,
        runtime_drop_thread_owner: drop_thread_owner,
        startup,
        teardown_reclaim,
        runtime_metrics,
    })
}

async fn handle_request(
    runtime: Rc<RefCell<ServeRuntime>>,
    request: Request<Incoming>,
    listen: SocketAddr,
) -> Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    let body_bytes = match Limited::new(body, MAX_REQUEST_BODY_BYTES).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => {
            if error.downcast_ref::<LengthLimitError>().is_some() {
                return plain_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
            }
            return plain_response(StatusCode::BAD_REQUEST, "failed to read request body");
        }
    };
    let body_text = match std::str::from_utf8(&body_bytes) {
        Ok("") => None,
        Ok(text) => Some(text.to_owned()),
        Err(_) => {
            return plain_response(StatusCode::BAD_REQUEST, "request body is not valid UTF-8");
        }
    };

    let fallback_host = listen.to_string();
    let host = match parts.headers.get(HOST) {
        Some(value) => match value.to_str() {
            Ok(host) if !host.is_empty() => host,
            _ => return plain_response(StatusCode::BAD_REQUEST, "invalid Host header"),
        },
        None => fallback_host.as_str(),
    };
    let url = if parts.uri.scheme().is_some() {
        parts.uri.to_string()
    } else {
        let Some(path) = parts.uri.path_and_query().map(|path| path.as_str()) else {
            return plain_response(StatusCode::BAD_REQUEST, "invalid request target");
        };
        if !path.starts_with('/') {
            return plain_response(StatusCode::BAD_REQUEST, "unsupported request target");
        }
        format!("http://{host}{path}")
    };

    let mut headers = serde_json::Map::new();
    for (name, value) in &parts.headers {
        let Ok(value_str) = value.to_str() else {
            return plain_response(
                StatusCode::BAD_REQUEST,
                "request header value is not valid text",
            );
        };
        match headers.get_mut(name.as_str()) {
            Some(JsonValue::String(existing)) => {
                if !existing.is_empty() {
                    existing.push_str(", ");
                }
                existing.push_str(value_str);
            }
            _ => {
                headers.insert(
                    name.as_str().to_owned(),
                    JsonValue::String(value_str.to_owned()),
                );
            }
        }
    }

    let spec = json!({
        "method": parts.method.as_str(),
        "url": url,
        "headers": JsonValue::Object(headers),
        "body": body_text,
    });
    let spec_text = spec.to_string();
    let literal = js_string_literal(&spec_text);
    let script = format!("globalThis.__sinterServeHarness.start({literal})");

    let worker = runtime.borrow().worker;
    let outcome = runtime.borrow_mut().dispatch_script(&script);
    match outcome {
        Ok(HandlerOutcome::Reply(reply_text)) => response_from_reply(worker, &reply_text),
        Ok(HandlerOutcome::Timeout) => {
            plain_response(StatusCode::GATEWAY_TIMEOUT, "request timed out")
        }
        Err(message) => {
            eprintln!("sinter serve worker {worker}: {message}");
            plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
        }
    }
}

/// Encodes `value` as a JS string literal (JSON string syntax, with the two
/// ECMAScript line-separator code points escaped even though ES2019 allows
/// them literally).
fn js_string_literal(value: &str) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn response_from_reply(worker: usize, reply_text: &str) -> Response<Full<Bytes>> {
    let reply: JsonValue = match serde_json::from_str(reply_text) {
        Ok(reply) => reply,
        Err(error) => {
            eprintln!("sinter serve worker {worker}: invalid handler reply: {error}");
            return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
        }
    };
    if reply.get("ok").and_then(JsonValue::as_bool) != Some(true) {
        let error = reply.get("error");
        let name = error
            .and_then(|error| error.get("name"))
            .and_then(JsonValue::as_str)
            .unwrap_or("Error");
        let code = error
            .and_then(|error| error.get("code"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let message = error
            .and_then(|error| error.get("message"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        if name == "PermissionDenied" || code == "ERR_PERMISSION_DENIED" {
            return plain_response(StatusCode::FORBIDDEN, "permission denied");
        }
        eprintln!("sinter serve worker {worker}: handler error: {name}: {message}");
        return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
    }

    let Some(status) = reply
        .get("status")
        .and_then(JsonValue::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| (200..=599).contains(status))
        .and_then(|status| StatusCode::from_u16(status).ok())
    else {
        eprintln!("sinter serve worker {worker}: handler returned an invalid status");
        return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
    };
    let Some(body) = reply.get("body").and_then(JsonValue::as_str) else {
        eprintln!("sinter serve worker {worker}: handler reply is missing a string body");
        return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
    };
    let body_allowed = !matches!(status.as_u16(), 204 | 304);
    let mut response = Response::builder().status(status);
    if let Some(headers) = reply.get("headers").and_then(JsonValue::as_object) {
        for (name, value) in headers {
            if is_hop_by_hop(name) {
                continue;
            }
            let Some(value) = value.as_str() else {
                eprintln!("sinter serve worker {worker}: header `{name}` is not a string");
                return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                eprintln!("sinter serve worker {worker}: invalid response header name `{name}`");
                return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            let Ok(value) = HeaderValue::from_str(value) else {
                eprintln!(
                    "sinter serve worker {worker}: invalid value for response header `{name}`"
                );
                return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            response = response.header(name, value);
        }
    }
    let body = if body_allowed {
        Bytes::from(body.to_owned())
    } else {
        Bytes::new()
    };
    response.body(Full::new(body)).unwrap_or_else(|_| {
        plain_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    })
}

fn is_hop_by_hop(name: &str) -> bool {
    [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "content-length",
    ]
    .iter()
    .any(|hop| name.eq_ignore_ascii_case(hop))
}

fn plain_response(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap_or_else(|_| {
            let mut fallback =
                Response::new(Full::new(Bytes::from_static(b"internal server error")));
            *fallback.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            fallback
        })
}
