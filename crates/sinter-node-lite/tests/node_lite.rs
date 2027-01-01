//! Week-4 Step-3 acceptance tests for `sinter-node-lite`.
//!
//! Three layers:
//!
//! * registry surface — `nodeLite.importModule` / `specifiers`, namespace
//!   shape, host errors, and the export-table single source of truth;
//! * Node differential fixtures — `tests/fixtures/path_vectors.json` and
//!   `tests/fixtures/events_vectors.json` were produced against Node 22.22.2
//!   while the modules were written and pin the curated cases so CI stays
//!   hermetic (no Node required);
//! * seams — `sinter-ts` gating feeds the same specifiers the runtime
//!   serves, and `events.once` consumes `sinter-web`'s `AbortSignal`.

use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use sinter_core::{RuntimeCore, Value};
use sinter_node_lite::NodeLiteExtension;
use sinter_ts::{Loader, NODE_LITE_EXPORT_TABLE, TsOptions};
use sinter_web::WebExtension;

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(NodeLiteExtension)
        .expect("register node-lite");
    core
}

fn eval(core: &mut RuntimeCore, source: &str) -> Value {
    core.eval_script("node_lite_test.js", source).expect("eval")
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = eval(core, source);
    core.value_to_string(value).expect("to string")
}

/// Encodes `text` as a JS string literal (also valid JSON string syntax).
fn js_string(text: &str) -> String {
    serde_json::to_string(text).expect("encode js string literal")
}

/// Evaluates `body` inside an async IIFE with tiny test helpers, polls the
/// event loop until it finishes, and returns `globalThis.out` as a string.
fn run(core: &mut RuntimeCore, body: &str) -> String {
    let source = r#"
        globalThis.done = false;
        globalThis.out = undefined;
        globalThis.errText = (error) =>
            error.name + '|' + (error.code === undefined ? '' : error.code) + '|' + error.message;
        (async () => {
            try {
                __BODY__
            } catch (error) {
                globalThis.out = 'THREW:' + globalThis.errText(error);
            } finally {
                globalThis.done = true;
            }
        })();
    "#
    .replace("__BODY__", body);
    eval(core, &source);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = core.poll_event_loop();
        if eval_string(core, "String(globalThis.done)") == "true" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for async script (out={})",
            eval_string(core, "String(globalThis.out)"),
        );
        thread::sleep(Duration::from_millis(5));
    }
    eval_string(core, "String(globalThis.out)")
}

#[test]
fn extension_registers_and_exposes_the_whitelist_registry() {
    let mut core = runtime();
    assert_eq!(core.extension_names(), ["sinter-node-lite"]);

    let out = eval_string(
        &mut core,
        r#"
        const notes = [];
        const errText = (error) =>
            error.name + '|' + (error.code === undefined ? '' : error.code) + '|' + error.message;
        const expected = JSON.parse(__EXPECTED__);
        notes.push('specifiers:' + JSON.stringify(nodeLite.specifiers()));
        notes.push('specifiersMatch:' + (JSON.stringify(nodeLite.specifiers()) === JSON.stringify(expected)));
        const copy = nodeLite.specifiers();
        copy.push('node:fs');
        notes.push('copy:' + (nodeLite.specifiers().length === expected.length));
        notes.push('fresh:' + (nodeLite.specifiers() !== nodeLite.specifiers()));

        const host = Object.getOwnPropertyDescriptor(globalThis, 'nodeLite');
        notes.push('host:' + [host.enumerable, host.writable, host.configurable].join(','));
        notes.push('frozenApi:' + Object.isFrozen(nodeLite));

        const capture = (fn) => {
            try {
                fn();
                return 'no-throw';
            } catch (error) {
                return errText(error);
            }
        };
        notes.push('missing:' + capture(() => nodeLite.importModule('node:fs')));
        notes.push('deep:' + capture(() => nodeLite.importModule('node:path/posix')));
        notes.push('prefix:' + capture(() => nodeLite.importModule('node:')));
        notes.push('bare:' + capture(() => nodeLite.importModule('path')));
        notes.push('number:' + capture(() => nodeLite.importModule(5)));
        notes.push('missingArg:' + capture(() => nodeLite.importModule()));
        notes.push('nullArg:' + capture(() => nodeLite.importModule(null)));

        const path = nodeLite.importModule('node:path');
        const events = nodeLite.importModule('node:events');
        for (const [name, ns] of [['path', path], ['events', events]]) {
            const keys = Object.keys(ns);
            notes.push('ns:' + name + ':' + [
                Object.getPrototypeOf(ns) === null,
                Object.isFrozen(ns),
                Object.prototype.toString.call(ns),
                keys.join(',') === keys.slice().sort().join(','),
                keys.join(','),
                Object.getOwnPropertyDescriptor(ns, Symbol.toStringTag).value,
                Object.getOwnPropertyDescriptor(ns, 'default').writable,
                Object.getOwnPropertyDescriptor(ns, 'default').configurable,
                Object.getOwnPropertyDescriptor(ns, 'default').enumerable,
            ].join('|'));
        }
        notes.push('pathPosix:' + (path.posix === path.default));
        notes.push('pathFields:' + (path.sep === '/' && path.delimiter === ':'));
        notes.push('defaults:' + (typeof path.default.join === 'function') + ':' +
            (typeof events.default === 'function') + ':' + (typeof events.once === 'function'));
        notes.push('sameIdentity:' + (nodeLite.importModule('node:path') === path));
        notes.push('eventsDefault:' + (events.default === events.EventEmitter));
        globalThis.out = notes.join('\n');
        "#
        .replace(
            "__EXPECTED__",
            &js_string(&serde_json::to_string(NODE_LITE_EXPORT_TABLE).expect("encode table")),
        )
        .as_str(),
    );

    let expected = [
        "specifiers:[\"node:path\",\"node:events\"]".to_string(),
        "specifiersMatch:true".to_string(),
        "copy:true".to_string(),
        "fresh:true".to_string(),
        "host:false,false,false".to_string(),
        "frozenApi:true".to_string(),
        "missing:Error|ERR_UNSUPPORTED_MODULE|Unsupported Node builtin module 'node:fs'. sinter-node-lite ships: node:path, node:events".to_string(),
        "deep:Error|ERR_UNSUPPORTED_MODULE|Unsupported Node builtin module 'node:path/posix'. sinter-node-lite ships: node:path, node:events".to_string(),
        "prefix:Error|ERR_UNSUPPORTED_MODULE|Unsupported Node builtin module 'node:'. sinter-node-lite ships: node:path, node:events".to_string(),
        "bare:Error|ERR_UNSUPPORTED_MODULE|Unsupported Node builtin module 'path'. sinter-node-lite ships: node:path, node:events".to_string(),
        "number:TypeError|ERR_INVALID_ARG_TYPE|The \"specifier\" argument must be of type string. Received type number (5)".to_string(),
        "missingArg:TypeError|ERR_INVALID_ARG_TYPE|The \"specifier\" argument must be of type string. Received undefined".to_string(),
        "nullArg:TypeError|ERR_INVALID_ARG_TYPE|The \"specifier\" argument must be of type string. Received null".to_string(),
        "ns:path:true|true|[object Module]|true|basename,default,delimiter,dirname,extname,format,isAbsolute,join,normalize,parse,posix,relative,resolve,sep,toNamespacedPath|Module|false|false|true".to_string(),
        "ns:events:true|true|[object Module]|true|EventEmitter,default,once|Module|false|false|true".to_string(),
        "pathPosix:true".to_string(),
        "pathFields:true".to_string(),
        "defaults:true:true:true".to_string(),
        "sameIdentity:true".to_string(),
        "eventsDefault:true".to_string(),
    ]
    .join("\n");
    assert_eq!(out, expected);
}

#[test]
fn path_vectors_match_node_fixture() {
    let fixture_text = include_str!("fixtures/path_vectors.json");
    let mut core = runtime();
    let script = r#"
        const path = nodeLite.importModule('node:path');
        const vectors = JSON.parse(__VECTORS__);
        const capture = (fn) => {
            try {
                return { v: fn() };
            } catch (error) {
                return {
                    e: {
                        name: error.name,
                        code: error.code,
                        message: error.message,
                    },
                };
            }
        };
        const errorCalls = {
            'normalize(5)': () => path.normalize(5),
            'normalize()': () => path.normalize(),
            'normalize(null)': () => path.normalize(null),
            'normalize({})': () => path.normalize({}),
            'normalize([])': () => path.normalize([]),
            'normalize(true)': () => path.normalize(true),
            'join("a", 5)': () => path.join('a', 5),
            'join("a", undefined)': () => path.join('a', undefined),
            'resolve("a", 5)': () => path.resolve('a', 5),
            'resolve(undefined)': () => path.resolve(undefined),
            'relative(5, "a")': () => path.relative(5, 'a'),
            'relative("a", 5)': () => path.relative('a', 5),
            'basename(5)': () => path.basename(5),
            'basename("a", 5)': () => path.basename('a', 5),
            'dirname(5)': () => path.dirname(5),
            'extname(5)': () => path.extname(5),
            'isAbsolute(5)': () => path.isAbsolute(5),
            'parse(5)': () => path.parse(5),
            'parse(undefined)': () => path.parse(undefined),
            'format(null)': () => path.format(null),
            'format("abc")': () => path.format('abc'),
            'format(5)': () => path.format(5),
            'format([])': () => path.format([]),
            'format(undefined)': () => path.format(undefined),
        };
        const mismatches = [];
        const check = (label, actual, expected) => {
            if (JSON.stringify(actual) !== JSON.stringify(expected)) {
                mismatches.push(label + ': ' + JSON.stringify(actual) + ' != ' + JSON.stringify(expected));
            }
        };
        for (const name of Object.keys(vectors)) {
            if (name === 'errors') continue;
            const entries = vectors[name];
            entries.forEach((entry, index) => {
                const input = entry[0];
                const expected = entry[1];
                const label = name + '[' + index + ']';
                if (name === 'basenameSuffix') {
                    check(label, capture(() => path.basename(input[0], input[1])), expected);
                } else if (name === 'join' || name === 'resolve' || name === 'relative') {
                    check(label, capture(() => path[name](...input)), expected);
                } else {
                    check(label, capture(() => path[name](input)), expected);
                }
            });
        }
        for (const [label, expected] of vectors.errors) {
            check('error ' + label, capture(errorCalls[label]), expected);
        }
        globalThis.out = mismatches.length === 0 ? 'ok' : mismatches.slice(0, 10).join('\n');
        String(globalThis.out)
    "#
    .replace("__VECTORS__", &js_string(fixture_text));
    let out = eval_string(&mut core, &script);
    assert_eq!(
        out, "ok",
        "sinter-node-lite path module must match the Node fixture"
    );
}

#[test]
fn events_scenario_matches_node_fixture() {
    let scenario = include_str!("fixtures/events_scenario.js");
    let fixture_text = include_str!("fixtures/events_vectors.json");
    let mut core = runtime();
    let body = format!(
        r#"
        const events = nodeLite.importModule('node:events');
        const scenario = {scenario};
        const result = await scenario(events.default, events.once);
        globalThis.out = JSON.stringify(result);
        "#
    );
    let out = run(&mut core, &body);
    let actual: Json = serde_json::from_str(&out).expect("decode events results");
    let expected: Json = serde_json::from_str(fixture_text).expect("decode events fixture");
    assert_eq!(actual, expected);
    assert_eq!(
        core.pending_promise_count(),
        0,
        "all events promises must settle"
    );
}

#[test]
fn events_once_interoperates_with_web_abort_signal() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(WebExtension).expect("register web");
    core.register_extension(NodeLiteExtension)
        .expect("register node-lite");

    let out = run(
        &mut core,
        r#"
        const events = nodeLite.importModule('node:events');
        const EventEmitter = events.default;
        const once = events.once;
        const notes = [];

        const first = new EventEmitter();
        const pending = once(first, 'ready');
        notes.push('listenersWhilePending:' + first.listenerCount('ready') + ':' +
            first.listenerCount('error'));
        first.emit('ready', 1, 'two');
        notes.push('resolved:' + JSON.stringify(await pending));
        notes.push('listenersAfterResolve:' + first.listenerCount('ready') + ':' +
            first.listenerCount('error'));

        const rejecting = new EventEmitter();
        const pendingError = once(rejecting, 'never');
        rejecting.emit('error', new Error('boom'));
        notes.push('errorPath:' + await pendingError.then(
            () => 'resolved',
            (error) => error.message + ':' + rejecting.listenerCount('never') + ':' +
                rejecting.listenerCount('error'),
        ));

        const controller = new AbortController();
        const second = new EventEmitter();
        const reason = new Error('cancelled');
        const pendingAbort = once(second, 'never', { signal: controller.signal });
        notes.push('signalListenersWhilePending:' +
            web.__signalListenerCount(controller.signal));
        controller.abort(reason);
        notes.push('aborted:' + await pendingAbort.then(
            () => 'resolved',
            (error) => [error.name, error.code, error.message, error.cause === reason].join('|'),
        ));
        notes.push('signalListenersAfterAbort:' +
            web.__signalListenerCount(controller.signal));
        notes.push('listenersAfterAbort:' + second.listenerCount('never') + ':' +
            second.listenerCount('error'));

        const redundant = new AbortController();
        const third = new EventEmitter();
        const pendingResolvedAbort = once(third, 'tick', { signal: redundant.signal });
        third.emit('tick');
        notes.push('resolvedWithSignal:' + JSON.stringify(await pendingResolvedAbort));
        notes.push('signalListenersAfterResolve:' +
            web.__signalListenerCount(redundant.signal));
        redundant.abort(new Error('late'));
        notes.push('lateAbortIgnored:' + JSON.stringify(await pendingResolvedAbort));

        const pre = new AbortController();
        pre.abort('already');
        notes.push('preAborted:' + await once(new EventEmitter(), 'x', { signal: pre.signal }).then(
            () => 'resolved',
            (error) => error.name + '|' + error.code + '|' + error.cause,
        ));
        notes.push('badSignal:' + await once(new EventEmitter(), 'x', { signal: 5 }).then(
            () => 'resolved',
            (error) => error.name + '|' + error.code + '|' + error.message,
        ));
        globalThis.out = notes.join('\n');
        "#,
    );

    let expected = [
        "listenersWhilePending:1:1",
        "resolved:[1,\"two\"]",
        "listenersAfterResolve:0:0",
        "errorPath:boom:0:0",
        "signalListenersWhilePending:1",
        "aborted:AbortError|ABORT_ERR|The operation was aborted|true",
        "signalListenersAfterAbort:0",
        "listenersAfterAbort:0:0",
        "resolvedWithSignal:[]",
        "signalListenersAfterResolve:0",
        "lateAbortIgnored:[]",
        "preAborted:AbortError|ABORT_ERR|already",
        "badSignal:TypeError|ERR_INVALID_ARG_TYPE|The \"options.signal\" property must be an instance of AbortSignal. Received type number (5)",
    ]
    .join("\n");
    assert_eq!(out, expected);
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn extension_registration_order_is_irrelevant_for_web_interop() {
    // NodeLite's bootstrap never touches AbortSignal; `once` resolves the
    // global at call time, so registering web after node-lite must work too.
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(NodeLiteExtension)
        .expect("register node-lite");
    core.register_extension(WebExtension).expect("register web");
    let out = eval_string(
        &mut core,
        r#"
        (() => {
            const events = nodeLite.importModule('node:events');
            const controller = new AbortController();
            controller.abort('why');
            return typeof events.once + ':' + controller.signal.aborted;
        })()
        "#,
    );
    assert_eq!(out, "function:true");
}

#[test]
fn bootstrap_fails_registration_when_a_listed_module_is_missing() {
    use sinter_core::{Extension, OpDescriptor, OpError, OpInvocation, OpResult, OpState};

    fn op_test_builtin_specifiers(
        _: &mut OpState,
        invocation: &mut OpInvocation<'_>,
    ) -> Result<OpResult, OpError> {
        let manifest = serde_json::to_string(NODE_LITE_EXPORT_TABLE)
            .map_err(|_| OpError::internal("failed to serialize manifest"))?;
        Ok(OpResult::Sync(invocation.string_value(&manifest)))
    }

    // Declares the real manifest but registers no module implementations, so
    // `registry_finalize.js` must reject the extension during registration.
    struct IncompleteExtension;

    impl Extension for IncompleteExtension {
        fn name(&self) -> &'static str {
            "sinter-node-lite-incomplete-test"
        }
        fn ops(&self) -> Vec<OpDescriptor> {
            vec![OpDescriptor::sync(
                "op_node_builtin_specifiers",
                op_test_builtin_specifiers,
            )]
        }
        fn bootstrap_js(&self) -> &'static str {
            concat!(
                include_str!("../src/registry_bootstrap.js"),
                include_str!("../src/registry_finalize.js"),
            )
        }
    }

    let mut core = RuntimeCore::new().expect("runtime");
    let error = core
        .register_extension(IncompleteExtension)
        .expect_err("a manifest entry without a runtime module must fail registration");
    let message = error.to_string();
    assert!(
        message.contains("node:path") && message.contains("has no runtime module"),
        "unexpected error: {message}"
    );
    assert!(
        core.extension_names().is_empty(),
        "failed extension must not be recorded"
    );
}

#[test]
fn allow_listed_specifiers_round_trip_from_ts_graph_to_runtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = r#"
        import * as path from 'node:path';
        import { EventEmitter } from 'node:events';
        export const label: string = path.join('a', 'b');
        export const emitter = new EventEmitter();
    "#;
    std::fs::write(dir.path().join("main.ts"), source).expect("write fixture");

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let graph = loader
        .load(std::path::Path::new("main.ts"))
        .expect("load succeeds");
    assert_eq!(graph.nodes.len(), 1, "builtins never become graph nodes");
    let node = &graph.nodes[graph.entry];
    assert_eq!(node.builtin_dependencies, NODE_LITE_EXPORT_TABLE);
    assert!(node.dependency_paths.is_empty());
    assert!(node.edges.is_empty());

    let mut core = runtime();
    for specifier in &node.builtin_dependencies {
        let keys = eval_string(
            &mut core,
            &format!(
                "String(Object.keys(nodeLite.importModule({})).length)",
                js_string(specifier)
            ),
        );
        assert!(
            keys.parse::<usize>().expect("key count") > 0,
            "{specifier} must be served by the runtime"
        );
    }
}
