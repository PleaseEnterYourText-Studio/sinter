//! Boundary tests for the synchronous/async `bytes` bridge (Week 5 §6.3).
//!
//! Covers: `None` vs empty `Uint8Array`, strict `Uint8Array`-only acceptance
//! (wider buffer sources must be normalized in JS), non-UTF-8 payload bytes,
//! cross-thread `CompletionValue::Bytes`, JS-mutation isolation for sync and
//! async copies, and the `MAX_SYNC_OP_BYTES` size cap.

use sinter_core::{
    CompletionValue, Extension, MAX_SYNC_OP_BYTES, OpDescriptor, OpError, OpInvocation, OpResult,
    OpState, RuntimeCore,
};

fn op_bytes_tag(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let text = match invocation.arg_bytes(0)? {
        None => "none".to_owned(),
        Some(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in &bytes {
                hex.push_str(&format!("{byte:02x}"));
            }
            format!("bytes:{}:{hex}", bytes.len())
        }
    };
    Ok(OpResult::Sync(invocation.string_value(&text)))
}

fn op_bytes_len(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let length = match invocation.arg_bytes(0)? {
        None => -1,
        Some(bytes) => i32::try_from(bytes.len())
            .map_err(|_| OpError::internal("byte length does not fit i32"))?,
    };
    Ok(OpResult::Sync(sinter_core::Value::from_i32(length)))
}

fn op_echo_bytes(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let mut bytes = invocation.arg_bytes(0)?.unwrap_or_default();
    bytes.reverse();
    Ok(OpResult::Sync(invocation.bytes_value(&bytes)?))
}

fn op_fixed_bytes(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    Ok(OpResult::Sync(invocation.bytes_value(&[0x00, 0x80, 0xff])?))
}

fn op_defer(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let promise_id = invocation.create_pending_promise()?;
    let _ = state.set_extension("last_promise_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

struct BytesExtension;

impl Extension for BytesExtension {
    fn name(&self) -> &'static str {
        "bytes-boundary-tests"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::sync("op_bytes_tag", op_bytes_tag),
            OpDescriptor::sync("op_bytes_len", op_bytes_len),
            OpDescriptor::sync("op_echo_bytes", op_echo_bytes),
            OpDescriptor::sync("op_fixed_bytes", op_fixed_bytes),
            OpDescriptor::asynchronous("op_defer", op_defer),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"
        globalThis.bytesApi = {
            tag: (value) => Deno.core.ops.op_bytes_tag(value),
            len: (value) => Deno.core.ops.op_bytes_len(value),
            echoBytes: (value) => Deno.core.ops.op_echo_bytes(value),
            fixed: () => Deno.core.ops.op_fixed_bytes(),
            defer: () => Deno.core.ops.op_defer(),
        };
        "#
    }
}

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(BytesExtension).expect("register");
    core
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = core.eval_script("bytes_test.js", source).expect("eval");
    core.value_to_string(value).expect("to string")
}

fn take_defer(core: &mut RuntimeCore) -> u32 {
    core.eval_script(
        "defer.js",
        "globalThis.deferredValue = null; bytesApi.defer().then((value) => { globalThis.deferredValue = value; });",
    )
    .expect("create deferred promise");
    core.with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("op_defer stored its id")
}

#[test]
fn undefined_and_empty_uint8array_are_distinguishable() {
    let mut core = runtime();
    let summary = eval_string(
        &mut core,
        r#"
        [
            bytesApi.tag(undefined),
            bytesApi.tag(),
            bytesApi.tag(new Uint8Array(0)),
            bytesApi.tag(new Uint8Array(new ArrayBuffer(8), 8, 0)),
            bytesApi.tag(new Uint8Array([0, 255, 128])),
        ].join('|')
        "#,
    );
    assert_eq!(summary, "none|none|bytes:0:|bytes:0:|bytes:3:00ff80");
}

#[test]
fn arg_bytes_rejects_non_uint8array_buffer_sources() {
    let mut core = runtime();
    let summary = eval_string(
        &mut core,
        r#"
        const cases = [
            [1, 2],
            new ArrayBuffer(4),
            new DataView(new ArrayBuffer(4)),
            new Uint16Array(2),
            new Int8Array(2),
            new Uint8ClampedArray(2),
            'abc',
            null,
            42,
            { length: 2, 0: 1 },
        ];
        cases.map((value) => {
            try {
                bytesApi.tag(value);
                return 'no-error';
            } catch (error) {
                const named = error.name === 'TypeError';
                const message = error.message.indexOf('parameter 0 must be a Uint8Array') >= 0;
                return error.name + ':' + (named && message ? 'ok' : error.message);
            }
        }).join('|')
        "#,
    );
    assert_eq!(
        summary,
        "TypeError:ok|TypeError:ok|TypeError:ok|TypeError:ok|TypeError:ok|TypeError:ok|TypeError:ok|TypeError:ok|TypeError:ok|TypeError:ok"
    );
}

#[test]
fn non_utf8_bytes_round_trip_and_sync_results_are_fresh_copies() {
    let mut core = runtime();
    let summary = eval_string(
        &mut core,
        r#"
        const source = new Uint8Array([0, 1, 0x7f, 0x80, 0xc3, 0x28, 0xfe, 0xff]);
        const echoed = bytesApi.echoBytes(source);
        const echoedBytes = Array.from(echoed).join(',');
        // Mutating the input after the call cannot change the copied result.
        source.fill(7);
        // Mutating one returned view cannot change a later result.
        const first = bytesApi.fixed();
        const second = bytesApi.fixed();
        first[0] = 99;
        [
            echoedBytes,
            echoed instanceof Uint8Array,
            echoed.buffer instanceof ArrayBuffer,
            echoed.byteOffset,
            echoed.byteLength,
            bytesApi.tag(echoed),
            Array.from(second).join(','),
        ].join('|')
        "#,
    );
    assert_eq!(
        summary,
        "255,254,40,195,128,127,1,0|true|true|0|8|bytes:8:fffe28c3807f0100|0,128,255"
    );
}

#[test]
fn completion_value_bytes_cross_thread_round_trip_and_mutation_isolation() {
    let mut core = runtime();

    let payload = bytes::Bytes::from_static(&[0x00, 0x7f, 0x80, 0xff]);
    let observer = payload.clone();

    let promise_id = take_defer(&mut core);
    let sender = core.completion_sender();
    let worker_payload = payload.clone();
    std::thread::spawn(move || {
        sender
            .fulfill(promise_id, CompletionValue::Bytes(worker_payload))
            .expect("send bytes completion from worker thread");
    })
    .join()
    .expect("worker thread");

    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);

    let summary = eval_string(
        &mut core,
        r#"
        const view = deferredValue;
        const before = [
            view instanceof Uint8Array,
            view.buffer instanceof ArrayBuffer,
            view.byteOffset,
            view.byteLength,
            Array.from(view).join(','),
        ].join('|');
        view[0] = 0xaa;
        view[3] = 0xbb;
        before
        "#,
    );
    assert_eq!(summary, "true|true|0|4|0,127,128,255");
    // JS mutated its own copy: the sender's Bytes allocation is untouched.
    assert_eq!(&observer[..], &[0x00, 0x7f, 0x80, 0xff]);
    assert_eq!(&payload[..], &[0x00, 0x7f, 0x80, 0xff]);

    // An empty Bytes payload resolves to a zero-length Uint8Array, never
    // undefined/null.
    let promise_id = take_defer(&mut core);
    core.completion_sender()
        .try_fulfill(promise_id, CompletionValue::Bytes(bytes::Bytes::new()))
        .expect("send empty bytes");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    let summary = eval_string(
        &mut core,
        r#"
        [
            deferredValue instanceof Uint8Array,
            deferredValue.byteLength,
            deferredValue.buffer instanceof ArrayBuffer,
        ].join('|')
        "#,
    );
    assert_eq!(summary, "true|0|true");
}

#[test]
fn arg_bytes_enforces_the_max_sync_op_byte_limit() {
    assert_eq!(MAX_SYNC_OP_BYTES, 64 * 1024 * 1024);

    let mut core = runtime();
    // Exactly at the limit is accepted (copy happens, then is dropped).
    let accepted = eval_string(
        &mut core,
        &format!("bytesApi.len(new Uint8Array({MAX_SYNC_OP_BYTES})) + ''"),
    );
    assert_eq!(accepted, MAX_SYNC_OP_BYTES.to_string());

    // One byte over is rejected with a RangeError before any host allocation.
    let rejected = eval_string(
        &mut core,
        &format!(
            r#"
            try {{
                bytesApi.len(new Uint8Array({over}));
                'no-error';
            }} catch (error) {{
                error.name + ':' + error.message;
            }}
            "#,
            over = MAX_SYNC_OP_BYTES + 1
        ),
    );
    assert!(
        rejected.starts_with("RangeError:"),
        "not a RangeError: {rejected}"
    );
    assert!(
        rejected.contains("parameter 0"),
        "names the parameter: {rejected}"
    );
    assert!(
        rejected.contains(&format!("exceeding the {MAX_SYNC_OP_BYTES} byte limit")),
        "names the limit: {rejected}"
    );
}
