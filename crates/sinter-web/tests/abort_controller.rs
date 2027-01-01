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

/// Evaluates several JS expressions and compares each to an expected string.
fn assert_all(core: &mut RuntimeCore, cases: &[(&str, &str)]) {
    for (expression, expected) in cases {
        let actual = eval_string(core, expression);
        assert_eq!(actual, *expected, "expression: {expression}");
    }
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
    let rid = signal_rid(&mut core, "web.__signalRid(c.signal)");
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
    let rid = signal_rid(&mut core, "web.__signalRid(c.signal)");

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
    let rid = signal_rid(&mut core, "web.__signalRid(c.signal)");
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

/// Default Request signals stay lazy (no native rid), and dependent
/// listeners are removed from a shared source signal when it aborts.
#[test]
fn lazy_signal_rid_and_dependent_listener_cleanup() {
    let mut core = runtime();
    let before = core
        .with_op_state(|state| state.allocated_count())
        .expect("op state");
    eval(
        &mut core,
        r#"
        globalThis.requests = [];
        // Parsing the URL once (1 Url rid) then passing the URL object to
        // every Request: the only possible other native resource would be a
        // per-Request AbortHandle for the default signal.
        globalThis.baseUrl = new URL('https://example.com/');
        for (let i = 0; i < 20; i += 1) {
            requests.push(new Request(baseUrl));
        }
        "#,
    );
    let after_requests = core
        .with_op_state(|state| state.allocated_count())
        .expect("op state");
    assert_eq!(
        before + 1,
        after_requests,
        "only the URL parse may allocate a rid; default Request signals must be lazy"
    );
    assert_eq!(
        eval_string(
            &mut core,
            "requests.every((r) => r.signal.aborted === false)"
        ),
        "true"
    );

    // Materializing a signal rid is explicit and idempotent.
    eval(
        &mut core,
        r#"
        globalThis.ridA = web.__signalRid(requests[0].signal);
        globalThis.ridB = web.__signalRid(requests[0].signal);
        "#,
    );
    let after_rid = core
        .with_op_state(|state| state.allocated_count())
        .expect("op state");
    assert_eq!(
        after_requests + 1,
        after_rid,
        "materializing one signal allocates exactly one AbortHandle"
    );
    assert_eq!(eval_string(&mut core, "ridA === ridB"), "true");

    eval(
        &mut core,
        r#"
        globalThis.source = new AbortController();
        globalThis.deps = [1, 2, 3].map(
            () => new Request('https://example.com/', { signal: source.signal }),
        );
        globalThis.beforeCount = web.__signalListenerCount(source.signal);
        source.abort('done');
        globalThis.afterCount = web.__signalListenerCount(source.signal);
        globalThis.depsAborted = deps.every(
            (r) => r.signal.aborted && r.signal.reason === 'done',
        );
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("beforeCount", "3"),
            ("afterCount", "0"),
            ("depsAborted", "true"),
        ],
    );
}

#[test]
fn abort_signal_any_validates_sources_and_detaches_listeners() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => AbortSignal.any({}));
        check(() => AbortSignal.any(5));
        check(() => AbortSignal.any(null));
        check(() => AbortSignal.any([{}]));
        globalThis.empty = AbortSignal.any([]);
        globalThis.emptyAborted = empty.aborted;

        globalThis.shared = new AbortController();
        globalThis.derived = [1, 2, 3].map(() => AbortSignal.any([shared.signal]));
        globalThis.listenersBefore = web.__signalListenerCount(shared.signal);
        shared.abort('stop');
        globalThis.listenersAfter = web.__signalListenerCount(shared.signal);
        globalThis.allAborted = derived.every(
            (signal) => signal.aborted && signal.reason === 'stop',
        );
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "TypeError,TypeError,TypeError,TypeError,"
    );
    assert_all(
        &mut core,
        &[
            ("emptyAborted", "false"),
            ("listenersBefore", "3"),
            ("listenersAfter", "0"),
            ("allAborted", "true"),
        ],
    );
}

#[test]
fn listener_options_once_and_signal_are_honoured() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.c = new AbortController();
        globalThis.calls = [];
        const first = () => { calls.push('once'); };
        const second = () => { calls.push('removed'); };
        c.signal.addEventListener('abort', first, { once: true });
        c.signal.addEventListener('abort', second);
        c.signal.removeEventListener('abort', second);
        const cancel = new AbortController();
        const third = () => { calls.push('cancelled'); };
        c.signal.addEventListener('abort', third, { signal: cancel.signal });
        cancel.abort();
        c.abort('x');
        globalThis.collapsed = calls.join(',');
        "#,
    );
    assert_eq!(eval_string(&mut core, "collapsed"), "once");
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
