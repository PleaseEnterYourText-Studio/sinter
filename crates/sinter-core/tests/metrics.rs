//! Task-level `RuntimeMetrics` tests (Week 5 §6.2): each phase shows up for a
//! known workload, phases stay separable, and `take_metrics` resets to zero.

use std::time::Duration;

use sinter_core::{
    BuiltinModules, CompletionValue, Extension, HostModule, HostModuleGraph, OpDescriptor, OpError,
    OpInvocation, OpResult, OpState, RuntimeCore,
};

fn op_defer(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let promise_id = invocation.create_pending_promise()?;
    let _ = state.set_extension("last_promise_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

fn op_echo_bytes(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let bytes = invocation.arg_bytes(0)?.unwrap_or_default();
    Ok(OpResult::Sync(invocation.bytes_value(&bytes)?))
}

struct MetricsExtension;

impl Extension for MetricsExtension {
    fn name(&self) -> &'static str {
        "metrics-tests"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::asynchronous("op_defer", op_defer),
            OpDescriptor::sync("op_echo_bytes", op_echo_bytes),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"
        const ops = Deno.core.ops;
        globalThis.metricsApi = {
            defer: () => ops.op_defer(),
            echoBytes: (bytes) => ops.op_echo_bytes(bytes),
        };
        "#
    }
}

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(MetricsExtension).expect("register");
    core
}

fn eval_echo_length(core: &mut RuntimeCore, source: &str) -> i32 {
    core.eval_script("metrics.js", source)
        .expect("eval")
        .as_i32()
}

#[test]
fn metrics_start_zero_and_take_resets() {
    {
        let fresh = RuntimeCore::new().expect("runtime");
        assert!(
            fresh.metrics().is_zero(),
            "a fresh runtime has no recorded work: {:?}",
            fresh.metrics()
        );
    }

    let mut core = runtime();
    let after_bootstrap = core.metrics();
    assert!(
        after_bootstrap.js_eval > Duration::ZERO,
        "extension bootstrap JS counts as js_eval: {after_bootstrap:?}"
    );
    assert!(!after_bootstrap.is_zero());

    // Snapshotting does not reset; take_metrics returns the accumulated
    // values and zeroes the counters.
    assert_eq!(core.metrics(), after_bootstrap);
    let taken = core.take_metrics();
    assert_eq!(taken, after_bootstrap);
    assert!(
        core.metrics().is_zero(),
        "take_metrics must reset every phase: {:?}",
        core.metrics()
    );
    assert!(core.take_metrics().is_zero());
}

#[test]
fn js_eval_and_microtask_drain_are_distinguishable() {
    let mut core = runtime();
    let _ = core.take_metrics();

    // A plain synchronous script: JS runs, no microtask queue was populated.
    eval_echo_length(&mut core, "1 + 1");
    let eval_only = core.take_metrics();
    assert!(
        eval_only.js_eval > Duration::ZERO,
        "eval_script must record js_eval: {eval_only:?}"
    );
    assert_eq!(eval_only.queue_wait, Duration::ZERO);
    assert_eq!(eval_only.op_marshal, Duration::ZERO);

    // A script that queues many promise reactions: the microtask checkpoint
    // work is visible separately.
    eval_echo_length(
        &mut core,
        r#"
        let count = 0;
        for (let i = 0; i < 200; i++) {
            Promise.resolve(i).then(() => { count++; });
        }
        count;
        "#,
    );
    let microtasks = core.take_metrics();
    assert!(
        microtasks.js_eval > Duration::ZERO,
        "script execution recorded: {microtasks:?}"
    );
    assert!(
        microtasks.microtask_drain > Duration::ZERO,
        "draining 200 promise reactions must record microtask_drain: {microtasks:?}"
    );
    assert_eq!(microtasks.queue_wait, Duration::ZERO);
    assert_eq!(microtasks.op_marshal, Duration::ZERO);
}

#[test]
fn op_marshal_records_byte_copies_and_completion_decode() {
    let mut core = runtime();
    let _ = core.take_metrics();

    let length = eval_echo_length(
        &mut core,
        "metricsApi.echoBytes(new Uint8Array(1024).fill(7)).byteLength",
    );
    assert_eq!(length, 1024);
    let sync_bytes = core.take_metrics();
    assert!(
        sync_bytes.op_marshal > Duration::ZERO,
        "arg_bytes + bytes_value copies must record op_marshal: {sync_bytes:?}"
    );
    assert!(sync_bytes.js_eval > Duration::ZERO);
    assert_eq!(sync_bytes.queue_wait, Duration::ZERO);

    // Async completion with a Bytes payload: waiting in the queue and
    // decoding the result frame are separate phases.
    core.eval_script(
        "metrics-defer.js",
        "globalThis.metricsOut = null; metricsApi.defer().then((value) => { globalThis.metricsOut = value; });",
    )
    .expect("create deferred promise");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("op_defer stored its id");
    let _ = core.take_metrics();

    core.completion_sender()
        .try_fulfill(
            promise_id,
            CompletionValue::Bytes(bytes::Bytes::from(vec![5u8; 64])),
        )
        .expect("enqueue completion");
    std::thread::sleep(Duration::from_millis(8));
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);

    let async_bytes = core.take_metrics();
    assert!(
        async_bytes.queue_wait >= Duration::from_millis(4),
        "completion waited in the queue before the poll: {async_bytes:?}"
    );
    assert!(
        async_bytes.op_marshal > Duration::ZERO,
        "decoding CompletionValue::Bytes records op_marshal: {async_bytes:?}"
    );
    assert!(
        async_bytes.microtask_drain > Duration::ZERO,
        "poll_event_loop records event-loop poll + microtask drain: {async_bytes:?}"
    );

    let length = eval_echo_length(&mut core, "metricsOut.byteLength");
    assert_eq!(length, 64);
}

#[test]
fn batched_poll_settles_each_queued_completion_and_sums_queue_wait() {
    let mut core = runtime();
    core.eval_script(
        "metrics-batch.js",
        "globalThis.order = []; for (let i = 0; i < 2; i++) metricsApi.defer().then(v => { order.push(v); });",
    )
    .expect("create deferred promises");
    let _ = core.take_metrics();
    assert_eq!(core.pending_promise_count(), 2);

    let sender = core.completion_sender();
    sender
        .try_fulfill(1, CompletionValue::Int(11))
        .expect("queue first");
    std::thread::sleep(Duration::from_millis(4));
    sender
        .try_fulfill(2, CompletionValue::Int(22))
        .expect("queue second");
    std::thread::sleep(Duration::from_millis(4));

    // One poll drains both queued messages (batch boundary) and settles both
    // promises in FIFO order.
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 2);
    assert_eq!(core.pending_promise_count(), 0);

    let metrics = core.take_metrics();
    // queue_wait is a per-message sum: the first message waited ~8 ms and
    // the second ~4 ms, so the total is well above the single-message wait.
    assert!(
        metrics.queue_wait >= Duration::from_millis(6),
        "both messages' queue residence adds up: {metrics:?}"
    );
    assert!(
        metrics.microtask_drain > Duration::ZERO,
        "batched settlement drains their reactions: {metrics:?}"
    );

    let order = core
        .eval_script("metrics-read.js", "order.join(',')")
        .expect("eval");
    assert_eq!(core.value_to_string(order).expect("string"), "11,22");
}

#[test]
fn module_evaluation_counts_as_js_eval() {
    let mut core = RuntimeCore::new().expect("runtime");
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![HostModule {
            filename: "entry.ts".to_owned(),
            code: "export const answer = 42;".to_owned(),
            dependencies: Vec::new(),
            edges: Vec::new(),
            builtin_dependencies: Vec::new(),
        }],
    };
    let _ = core.take_metrics();
    core.eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("module evaluates");

    let metrics = core.take_metrics();
    assert!(
        metrics.js_eval > Duration::ZERO,
        "module load/link/evaluate records js_eval: {metrics:?}"
    );
    assert_eq!(metrics.queue_wait, Duration::ZERO);
    assert_eq!(metrics.op_marshal, Duration::ZERO);
}
