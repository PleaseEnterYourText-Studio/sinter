//! Week-4 Step 1 acceptance tests: the JS-visible `AbortController`/
//! `AbortSignal` wired to the core `AbortHandle`.
//!
//! Order mirrors `docs/handoff-week4.md` §3 (seven items).

use sinter_core::{AbortHandle, CompletionValue, RuntimeCore, SinterError, Value};

use sinter_web::{LAST_DEFERRED_PROMISE_ID, WebExtension};

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(WebExtension).expect("register web");
    core
}

fn eval(core: &mut RuntimeCore, source: &str) -> Value {
    core.eval_script("abort_test.js", source).expect("eval")
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = eval(core, source);
    core.value_to_string(value).expect("to string")
}

/// Reads the rid of the native `AbortHandle` resource behind a signal.
fn signal_rid(core: &mut RuntimeCore, expression: &str) -> u32 {
    let value = eval(core, expression);
    let rid = value.as_i32();
    assert!(rid > 0, "expected a positive rid, got {rid}");
    u32::try_from(rid).expect("rid fits u32")
}

/// Takes a clone of the native `AbortHandle` behind a signal.
fn signal_handle(core: &mut RuntimeCore, rid: u32) -> AbortHandle {
    core.with_op_state(|state| state.get::<AbortHandle>(rid).cloned())
        .expect("op state")
        .unwrap_or_else(|| panic!("no AbortHandle resource for rid {rid}"))
}

/// 1. `controller.abort()` dispatches 'abort' listeners synchronously and
///    exactly once; a later poll does not dispatch again.
#[test]
fn abort_dispatches_synchronously_exactly_once() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.count = 0;
        globalThis.c = new AbortController();
        globalThis.c.signal.addEventListener('abort', () => { globalThis.count++; });
        globalThis.c.abort();
        "#,
    );
    // Synchronous: already counted before any poll. Signals are real
    // AbortSignal instances (factory-built on the class prototype).
    assert_eq!(eval(&mut core, "count").as_i32(), 1);
    assert_eq!(
        eval_string(&mut core, "c.signal instanceof AbortSignal"),
        "true"
    );
    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 0);
    assert_eq!(report.promises_settled, 0);
    // No duplicate dispatch from the poll.
    assert_eq!(eval(&mut core, "count").as_i32(), 1);
}

/// 2. After a JS `abort()`, the native `AbortHandle` in `OpState` is aborted.
#[test]
fn js_abort_flips_the_native_handle() {
    let mut core = runtime();
    eval(
        &mut core,
        "globalThis.c = new AbortController(); globalThis.c.abort();",
    );
    let rid = signal_rid(&mut core, "c.signal.__rid");
    let handle = signal_handle(&mut core, rid);
    assert!(handle.is_aborted());
}

/// 3. `AbortSignal.any`: the child signal receives the parent's abort
///    synchronously exactly once; a deferred promise bound to the child runs
///    its `.catch` reaction in the poll's microtask drain; a second parent
///    aborting afterwards is a no-op.
#[test]
fn any_cascades_to_child_once_and_later_parents_are_noops() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.fired = 0;
        globalThis.caught = '';
        globalThis.c1 = new AbortController();
        globalThis.c2 = new AbortController();
        globalThis.combined = AbortSignal.any([globalThis.c1.signal, globalThis.c2.signal]);
        globalThis.combined.addEventListener('abort', () => { globalThis.fired++; });
        web.deferWithSignal(globalThis.combined).catch(e => {
            globalThis.caught = e.name + ':' + e.message;
        });
        globalThis.c1.abort();
        "#,
    );
    // Child dispatch is synchronous, exactly once.
    assert_eq!(eval(&mut core, "fired").as_i32(), 1);
    // The reaction has not run yet (the promise is only reaped at a poll).
    assert_eq!(eval_string(&mut core, "caught"), "");

    // One poll reaps the aborted deferred promise and then drains
    // microtasks, running the catch reaction.
    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 1);
    assert_eq!(report.promises_settled, 0);
    assert_eq!(
        eval_string(&mut core, "caught"),
        "AbortError:The operation was aborted"
    );

    // The second parent aborting afterwards must not dispatch again.
    eval(&mut core, "globalThis.c2.abort();");
    assert_eq!(eval(&mut core, "fired").as_i32(), 1);
    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 0);
}

/// 4. Bridge first-settlement-wins: `controller.abort()` followed by a late
///    completion queued before the next poll — a single poll reports the
///    abort, not the completion, and the catch sees an `AbortError`.
#[test]
fn bridge_abort_wins_over_late_completion() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.c = new AbortController();
        globalThis.out = '';
        web.deferWithSignal(globalThis.c.signal).catch(e => {
            globalThis.out = e.name + ':' + e.message;
        });
        "#,
    );
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>(LAST_DEFERRED_PROMISE_ID).copied())
        .expect("op state")
        .expect("op_defer_with_signal recorded the promise id");

    // 1. JS-side abort flips the handle.
    eval(&mut core, "globalThis.c.abort();");
    // 2. A late completion is queued BEFORE the next poll.
    core.completion_sender()
        .try_fulfill(promise_id, CompletionValue::String("late".to_owned()))
        .expect("queue has room");

    // 3. One poll reaps first (abort wins), then drains (nothing settled).
    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 1);
    assert_eq!(report.promises_settled, 0);
    assert_eq!(
        eval_string(&mut core, "out"),
        "AbortError:The operation was aborted"
    );
}

/// 5. Native-side aborts are visible through the JS `aborted` getter.
#[test]
fn native_abort_is_visible_through_the_js_getter() {
    let mut core = runtime();
    eval(&mut core, "globalThis.c = new AbortController();");
    let rid = signal_rid(&mut core, "c.signal.__rid");

    assert_eq!(eval_string(&mut core, "c.signal.aborted"), "false");
    let handle = signal_handle(&mut core, rid);
    handle.abort();
    // The getter consults the native side, so this is true without any JS
    // involvement and without dispatching listeners.
    assert_eq!(eval_string(&mut core, "c.signal.aborted"), "true");
}

/// 6. Destructive drop safety: after abort + reap, dropping the runtime
///    releases the resource exactly once (no Drop side effects on the
///    handle) and the cloned handle stays aborted.
#[test]
fn drop_after_abort_leaves_the_handle_aborted_without_double_release() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.count = 0;
        globalThis.c = new AbortController();
        globalThis.c.signal.addEventListener('abort', () => { globalThis.count++; });
        globalThis.c.abort();
        "#,
    );
    let rid = signal_rid(&mut core, "c.signal.__rid");
    let handle = signal_handle(&mut core, rid);
    assert_eq!(eval(&mut core, "count").as_i32(), 1);

    // Reap the (no pending promise) abort, then drop the runtime. `drop`
    // runs no JavaScript, so the listener count cannot change; the Week-2
    // rid-leak mechanism covers "destructor runs exactly once".
    let _ = core.poll_event_loop();
    assert_eq!(eval(&mut core, "count").as_i32(), 1);
    drop(core);
    assert!(handle.is_aborted());
}

/// 7. `throwIfAborted()` throws the recorded reason: the default AbortError
///    when aborting without one, the custom reason otherwise.
#[test]
fn throw_if_aborted_throws_the_recorded_reason() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.t1 = '';
        globalThis.t2 = '';
        globalThis.c1 = new AbortController();
        globalThis.c2 = new AbortController();
        globalThis.c1.abort();
        globalThis.c2.abort('custom reason');
        try { globalThis.c1.signal.throwIfAborted(); } catch (e) {
            globalThis.t1 = e.name + ':' + e.message;
        }
        try { globalThis.c2.signal.throwIfAborted(); } catch (e) {
            globalThis.t2 = String(e);
        }
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "t1"),
        "AbortError:The operation was aborted"
    );
    assert_eq!(eval_string(&mut core, "t2"), "custom reason");
}

/// Registering `WebExtension` twice on one runtime fails cleanly (op names
/// must stay unique across extensions).
#[test]
fn duplicate_registration_is_rejected() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(WebExtension).expect("first");
    let err = core.register_extension(WebExtension).unwrap_err();
    assert!(matches!(err, SinterError::DuplicateExtension { .. }));
}
