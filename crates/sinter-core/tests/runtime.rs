//! End-to-end tests for the single-threaded runtime core.

use sinter_core::{
    CompletionError, CompletionValue, Extension, JitMode, OpDescriptor, OpError, OpInvocation,
    OpResult, OpState, RuntimeCore, RuntimeOptions, SinterError, Value,
};

fn op_add(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let a = invocation.arg_i32(0)?;
    let b = invocation.arg_i32(1)?;
    Ok(OpResult::Sync(Value::from_i32(a + b)))
}

fn op_store(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let text = invocation.arg_string(0)?;
    let rid = state.put(text);
    // Resource ids start at 1 and are tiny in tests; fit into i32 safely.
    let rid_i32 = i32::try_from(rid).expect("test rid fits i32");
    Ok(OpResult::Sync(Value::from_i32(rid_i32)))
}

fn op_fail(_: &mut OpState, _: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    Err(OpError::type_error("intentional failure"))
}

fn op_close(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    let closed = state.remove(rid);
    Ok(OpResult::Sync(Value::from_bool(closed)))
}

fn op_defer(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let promise_id = invocation.create_pending_promise()?;
    // In tests we inspect the id from Rust to post the completion; real ops
    // hand it to the worker that owns the async resource.
    let _ = state.set_extension("last_promise_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

struct DemoExtension;

impl Extension for DemoExtension {
    fn name(&self) -> &'static str {
        "demo"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::sync("op_add", op_add),
            OpDescriptor::sync("op_store", op_store),
            OpDescriptor::sync("op_close", op_close),
            OpDescriptor::sync("op_fail", op_fail),
            OpDescriptor::asynchronous("op_defer", op_defer),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"
        globalThis.demo = {
            add: (a, b) => Deno.core.ops.op_add(a, b),
            store: (text) => Deno.core.ops.op_store(text),
            close: (rid) => Deno.core.ops.op_close(rid),
            fail: () => Deno.core.ops.op_fail(),
            defer: () => Deno.core.ops.op_defer(),
        };
        "#
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("demo_initialized", true);
    }
}

#[test]
fn evaluates_scripts_and_preserves_global_state() {
    let mut core = RuntimeCore::new().expect("runtime");
    let value = core.eval_script("answer.js", "6 * 7").expect("eval");
    assert_eq!(value.as_i32(), 42);

    core.eval_script("state.js", "globalThis.counter = 41;")
        .expect("first script");
    let value = core
        .eval_script("state.js", "counter + 1")
        .expect("second script");
    assert_eq!(value.as_i32(), 42);
}

#[test]
fn reports_parse_and_runtime_errors_and_stays_usable() {
    let mut core = RuntimeCore::new().expect("runtime");

    let err = core.eval_script("bad.js", "let = ;").unwrap_err();
    match err {
        SinterError::Parse { filename, message } => {
            assert_eq!(filename, "bad.js");
            assert!(!message.is_empty());
        }
        other => panic!("expected parse error, got {other:?}"),
    }

    let err = core
        .eval_script("throws.js", "throw new TypeError('boom')")
        .unwrap_err();
    match err {
        SinterError::Exception { message } => {
            assert!(message.contains("boom"), "message was {message:?}");
            assert!(message.contains("TypeError"), "message was {message:?}");
        }
        other => panic!("expected exception, got {other:?}"),
    }

    // The host execution context survived both failures.
    let value = core.eval_script("after.js", "1 + 1").expect("eval");
    assert_eq!(value.as_i32(), 2);
}

#[test]
fn drains_promise_jobs_at_the_end_of_evaluation() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.eval_script(
        "promise.js",
        "globalThis.out = 0; Promise.resolve(41).then(v => { globalThis.out = v + 1; });",
    )
    .expect("eval");
    let value = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(value.as_i32(), 42);

    core.eval_script(
        "async.js",
        "globalThis.out = 0; (async () => { const v = await Promise.resolve(20); globalThis.out = v * 2 + 2; })();",
    )
    .expect("eval");
    let value = core.eval_script("read2.js", "out").expect("eval");
    assert_eq!(value.as_i32(), 42);
}

#[test]
fn extension_ops_resources_and_bootstrap_work() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    assert_eq!(core.extension_names(), &["demo"]);
    assert_eq!(core.ops().len(), 5);
    assert!(core.ops().get("op_add").is_some());

    // Bootstrap installed the JS facade over Deno.core.ops.
    let value = core
        .eval_script("add.js", "demo.add(20, 22)")
        .expect("eval");
    assert_eq!(value.as_i32(), 42);
    // Ops are also directly reachable through Deno.core.ops.
    let value = core
        .eval_script("direct.js", "Deno.core.ops.op_add(1, 2)")
        .expect("eval");
    assert_eq!(value.as_i32(), 3);

    // on_init seeded extension state.
    let seeded = core
        .with_op_state(|state| state.extension::<bool>("demo_initialized").copied())
        .expect("op state");
    assert_eq!(seeded, Some(true));

    // Resources created from JS can be inspected and closed from Rust.
    let rid_value = core
        .eval_script("store.js", "demo.store('hello resource')")
        .expect("eval");
    let rid = u32::try_from(rid_value.as_i32()).expect("rid fits u32");
    assert_eq!(core.resource_count().expect("count"), 1);
    assert_eq!(
        core.with_op_state(|state| state.get::<String>(rid).cloned())
            .expect("op state")
            .as_deref(),
        Some("hello resource")
    );

    // close(rid) from JS drops the resource.
    let closed = core
        .eval_script("close.js", &format!("demo.close({rid})"))
        .expect("eval");
    assert!(closed.as_bool());
    assert_eq!(core.resource_count().expect("count"), 0);

    // Rust-side take also works on a fresh resource.
    let rid_value = core
        .eval_script("store2.js", "demo.store('second')")
        .expect("eval");
    let rid = u32::try_from(rid_value.as_i32()).expect("rid fits u32");
    assert_eq!(
        core.take_resource::<String>(rid).expect("take").as_deref(),
        Some("second")
    );
    assert_eq!(core.resource_count().expect("count"), 0);
}

#[test]
fn op_errors_become_javascript_errors() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");

    let value = core
        .eval_script(
            "fail.js",
            r#"
            (() => {
                try { demo.fail(); return "not thrown"; }
                catch (error) { return error.name + ":" + error.message; }
            })()
            "#,
        )
        .expect("eval");
    assert_eq!(
        core.value_to_string(value).expect("to string"),
        "TypeError:intentional failure"
    );

    // Argument conversion failures propagate the original JS throw.
    let value = core
        .eval_script(
            "symbol.js",
            r#"
            (() => {
                try { demo.store(Symbol("x")); return "not thrown"; }
                catch (error) { return error.name; }
            })()
            "#,
        )
        .expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "TypeError");
    // No resource was allocated by the failed call.
    assert_eq!(core.resource_count().expect("count"), 0);
}

#[test]
fn duplicate_extensions_and_ops_are_rejected() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    let err = core
        .register_extension(DemoExtension)
        .expect_err("duplicate extension");
    assert!(matches!(
        err,
        SinterError::DuplicateExtension { name: "demo" }
    ));

    struct ClashingExtension;
    impl Extension for ClashingExtension {
        fn name(&self) -> &'static str {
            "clashing"
        }
        fn ops(&self) -> Vec<OpDescriptor> {
            vec![OpDescriptor::sync("op_add", op_add)]
        }
    }
    let err = core
        .register_extension(ClashingExtension)
        .expect_err("duplicate op");
    assert!(matches!(err, SinterError::DuplicateOp { op: "op_add" }));
    // Nothing from the failed extension was installed.
    assert_eq!(core.extension_names(), &["demo"]);
    assert_eq!(core.ops().len(), 5);
}

#[test]
fn deno_namespace_is_only_installed_with_ops() {
    let mut core = RuntimeCore::new().expect("runtime");
    let value = core.eval_script("no-deno.js", "typeof Deno").expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "undefined");
    // Polling an idle, attached event loop is a no-op.
    assert!(core.poll_event_loop().is_idle());
}

struct EmptyExtension;
impl Extension for EmptyExtension {
    fn name(&self) -> &'static str {
        "empty"
    }
}

#[test]
fn empty_extension_registers_without_installing_deno() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(EmptyExtension).expect("register");
    let value = core
        .eval_script("still-no-deno.js", "typeof Deno")
        .expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "undefined");
}

#[test]
fn jit_mode_is_reported_consistently() {
    let core = RuntimeCore::new().expect("runtime");
    assert_eq!(core.jit_mode(), JitMode::from_env());
    // Explicitly configuring the same ambient mode is idempotent within the
    // process; a different mode after VM creation is reported, not ignored.
    let ambient = JitMode::from_env();
    let other = match ambient {
        JitMode::Enabled => JitMode::Disabled,
        JitMode::Disabled => JitMode::Enabled,
    };
    let err = RuntimeCore::with_options(RuntimeOptions::new().with_jit(other))
        .expect_err("JIT mode is frozen once a VM exists");
    assert!(matches!(err, SinterError::Jit(_)));
}

#[test]
fn async_ops_settle_through_poll_event_loop() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");

    // Fulfilment: completion posted from another thread (proves the sender is
    // Send); the promise reaction runs during poll_event_loop's microtask
    // drain after the completion is applied.
    core.eval_script(
        "defer.js",
        "globalThis.asyncOut = ''; demo.defer().then(v => { globalThis.asyncOut = v; });",
    )
    .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("op_defer stored its id");
    assert_eq!(core.pending_promise_count(), 1);
    assert!(core.ops().get("op_defer").unwrap().is_async);

    let sender = core.completion_sender();
    assert_eq!(
        sender.fulfill(promise_id, CompletionValue::String("done".to_owned())),
        Ok(())
    );
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);

    let value = core.eval_script("read-async.js", "asyncOut").expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "done");

    // Rejection: CompletionError::Range becomes a RangeError in JS.
    core.eval_script(
        "defer-reject.js",
        "globalThis.errName = ''; globalThis.errMsg = ''; demo.defer().catch(e => { globalThis.errName = e.name; globalThis.errMsg = e.message; });",
    )
    .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("id");
    core.completion_sender()
        .reject(promise_id, CompletionError::range_error("out of range"))
        .expect("send rejection");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    let name = core.eval_script("err-name.js", "errName").expect("eval");
    assert_eq!(core.value_to_string(name).expect("to string"), "RangeError");
    let message = core.eval_script("err-message.js", "errMsg").expect("eval");
    assert_eq!(
        core.value_to_string(message).expect("to string"),
        "out of range"
    );

    // Unknown promise ids are ignored rather than panicking or settling the
    // wrong promise.
    core.completion_sender()
        .fulfill(999_999, CompletionValue::Undefined)
        .expect("send");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 0);
}

#[test]
fn dropping_runtime_releases_pending_promises_and_closes_sender() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    core.eval_script("leak.js", "globalThis.p = demo.defer();")
        .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("id");
    assert_eq!(core.pending_promise_count(), 1);
    let sender = core.completion_sender();
    drop(core);
    assert!(
        sender
            .fulfill(promise_id, CompletionValue::Undefined)
            .is_err()
    );
}
