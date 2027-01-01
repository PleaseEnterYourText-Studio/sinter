//! Week-4 Step 2d acceptance tests: `ReadableStream` and stream bodies on
//! `Request`/`Response`.
//!
//! Local streams resolve within the eval microtask drain (no polling), so
//! these tests drive everything with promise chains.

use sinter_core::{RuntimeCore, Value};
use sinter_web::WebExtension;

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(WebExtension).expect("register web");
    core
}

fn eval(core: &mut RuntimeCore, source: &str) -> Value {
    core.eval_script("streams_test.js", source).expect("eval")
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = eval(core, source);
    core.value_to_string(value).expect("to string")
}

fn assert_all(core: &mut RuntimeCore, cases: &[(&str, &str)]) {
    for (expression, expected) in cases {
        let actual = eval_string(core, expression);
        assert_eq!(actual, *expected, "expression: {expression}");
    }
}

#[test]
fn readable_stream_controller_enqueue_close_error_and_desired_size() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        globalThis.log = [];
        let ctrl;
        const s = new ReadableStream({
            start(c) {
                ctrl = c;
                log.push('start:' + c.desiredSize);
                c.enqueue('a');
                log.push('afterEnqueue:' + c.desiredSize);
                c.close();
                log.push('afterClose:' + c.desiredSize);
            },
        });
        globalThis.stream = s;
        globalThis.controller = ctrl;
        out.log = log.join(',');
        // On a controller whose close already completed (empty queue), all
        // three mutators throw TypeError.
        let closedCtrl;
        new ReadableStream({ start(c) { closedCtrl = c; c.close(); } });
        const errors = [];
        for (const fn of [
            () => closedCtrl.enqueue('x'),
            () => closedCtrl.close(),
            () => closedCtrl.error(new Error('late')),
        ]) {
            try { fn(); errors.push('no-throw'); } catch (e) { errors.push(e.name); }
        }
        out.errors = errors.join(',');
        // Window size strategy: size counts string length.
        let sized;
        const s2 = new ReadableStream(
            { start(c) { sized = c; } },
            { highWaterMark: 5, size: (chunk) => chunk.length },
        );
        sized.enqueue('abc');
        out.sizedAfter3 = sized.desiredSize;
        sized.enqueue('de');
        out.sizedAfter5 = sized.desiredSize;
        globalThis.sizedCtrl = sized;
        // Reading the first stream in order.
        const reader = s.getReader();
        reader.read().then((r1) => {
            out.r1 = r1.value + ':' + r1.done;
            return reader.read();
        }).then((r2) => {
            out.r2 = r2.value + ':' + r2.done;
            out.locked = s.locked;
        });
        // Errored stream: read rejects with the stored error.
        const boom = new RangeError('boom');
        const bad = new ReadableStream({ start(c) { c.error(boom); } });
        const badReader = bad.getReader();
        badReader.read().then(
            () => { out.badRead = 'resolved'; },
            (e) => { out.badRead = e.name + ':' + e.message + ':' + (e === boom); },
        );
        badReader.closed.then(
            () => { out.badClosed = 'resolved'; },
            (e) => { out.badClosed = e === boom ? 'same-error' : 'other'; },
        );
        out.badDesiredSize = (() => {
            let c;
            new ReadableStream({ start(x) { x.error(boom); c = x; } });
            return String(c.desiredSize);
        })();
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.log", "start:1,afterEnqueue:0,afterClose:0"),
            ("out.errors", "TypeError,TypeError,TypeError"),
            ("out.sizedAfter3", "2"),
            ("out.sizedAfter5", "0"),
            ("out.r1", "a:false"),
            ("out.r2", "undefined:true"),
            ("out.locked", "true"),
            ("out.badRead", "RangeError:boom:true"),
            ("out.badClosed", "same-error"),
            ("out.badDesiredSize", "null"),
        ],
    );
}

#[test]
fn readable_stream_constructor_validation() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.errors = [];
        function check(fn) {
            try { fn(); errors.push('ok'); } catch (e) { errors.push(e.name); }
        }
        check(() => new ReadableStream({ type: 'bytes' }));
        check(() => new ReadableStream({ type: 'other' }));
        check(() => new ReadableStream({ start: 1 }));
        check(() => new ReadableStream({ pull: 'x' }));
        check(() => new ReadableStream({ cancel: {} }));
        check(() => new ReadableStream({}, { highWaterMark: -1 }));
        check(() => new ReadableStream({}, { highWaterMark: NaN }));
        check(() => new ReadableStream({}, { size: 5 }));
        check(() => new ReadableStream(null));
        check(() => new ReadableStream(5));
        check(() => new ReadableStream({}, 5));
        globalThis.errors = errors.join(',');
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "TypeError,TypeError,TypeError,TypeError,TypeError,RangeError,RangeError,TypeError,ok,TypeError,TypeError"
    );
}

#[test]
fn readable_stream_reader_locking_release_and_cancel() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        let ctrl;
        globalThis.cancelled = [];
        const s = new ReadableStream({
            start(c) { ctrl = c; },
            cancel(reason) { cancelled.push(reason); },
        });
        globalThis.s = s;
        const reader = s.getReader();
        out.locked = s.locked;
        const second = (() => {
            try { s.getReader(); return 'no-throw'; } catch (e) { return e.name; }
        })();
        out.second = second;
        const byob = (() => {
            try { s.getReader({ mode: 'byob' }); return 'no-throw'; } catch (e) { return e.name; }
        })();
        out.byob = byob;
        s.cancel('nope').then(
            () => { out.lockedCancel = 'resolved'; },
            (e) => { out.lockedCancel = e.name; },
        );
        // Pending read is resolved done by reader.cancel (works while locked).
        const pending = reader.read();
        reader.cancel('stop').then(
            (v) => { out.cancelResult = String(v); },
            (e) => { out.cancelResult = 'rejected:' + e.name; },
        );
        pending.then((r) => {
            out.pendingRead = r.done + ':' + r.value;
            out.lockedAfterCancel = s.locked;
            reader.releaseLock();
            out.lockedAfterRelease = s.locked;
            out.cancelled = cancelled.join('|');
        });

        // releaseLock rejects a pending read and the closed promise.
        const s2 = new ReadableStream({ pull() {} });
        const rd2 = s2.getReader();
        const read2 = rd2.read().then(
            () => { out.releaseRead = 'resolved'; },
            (e) => { out.releaseRead = e.name; },
        );
        rd2.closed.then(
            () => { out.releaseClosed = 'resolved'; },
            (e) => { out.releaseClosed = 'rejected:' + e.name; },
        );
        rd2.releaseLock();
        out.locked2 = s2.locked;
        // A released reader refuses further reads.
        rd2.read().then(
            () => { out.readAfterRelease = 'resolved'; },
            (e) => { out.readAfterRelease = e.name; },
        );
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.locked", "true"),
            ("out.second", "TypeError"),
            ("out.byob", "TypeError"),
            ("out.lockedCancel", "TypeError"),
            ("out.cancelResult", "undefined"),
            ("out.pendingRead", "true:undefined"),
            ("out.lockedAfterCancel", "true"),
            ("out.lockedAfterRelease", "false"),
            ("out.cancelled", "stop"),
            ("out.releaseRead", "TypeError"),
            ("out.releaseClosed", "rejected:TypeError"),
            ("out.locked2", "false"),
            ("out.readAfterRelease", "TypeError"),
        ],
    );
}

#[test]
fn readable_stream_pull_scheduling_backpressure_and_source_errors() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        // Default high-water mark 1: one pull fills the queue on startup,
        // then pull stops until a read creates capacity again.
        let pulls = 0;
        let ctrl;
        const s = new ReadableStream({
            start(c) { ctrl = c; },
            pull(c) {
                pulls += 1;
                c.enqueue('chunk' + pulls);
            },
        });
        globalThis.s = s;
        Promise.resolve().then(() => { out.pullsAfterStart = pulls; });
        const reader = s.getReader();
        reader.read().then((r1) => {
            out.first = r1.value;
            out.pullsWhileReading = pulls;
            return reader.read();
        }).then((r2) => {
            out.second = r2.value;
            out.pullsAfterSecond = pulls;
            return reader.cancel('done');
        }).then(() => {
            out.pullsAfterCancel = pulls;
        });
        // A pull returning a promise is awaited; rejection errors the stream.
        let step = 0;
        const asyncSource = new ReadableStream({
            pull(c) {
                step += 1;
                return Promise.resolve().then(() => {
                    if (step <= 2) { c.enqueue(step); } else { c.close(); }
                });
            },
        });
        globalThis.asyncSource = asyncSource;
        const ar = asyncSource.getReader();
        ar.read().then((r1) => {
            out.async1 = r1.value;
            return ar.read();
        }).then((r2) => {
            out.async2 = r2.value;
            return ar.read();
        }).then((r3) => {
            out.asyncDone = r3.done;
        });
        // Synchronous throw in pull errors the stream.
        const throwSource = new ReadableStream({
            pull() { throw new RangeError('pull-boom'); },
        });
        throwSource.getReader().read().then(
            () => { out.throwPull = 'resolved'; },
            (e) => { out.throwPull = e.name + ':' + e.message; },
        );
        // Rejected promise in pull errors the stream.
        const rejectSource = new ReadableStream({
            pull() { return Promise.reject(new TypeError('pull-reject')); },
        });
        rejectSource.getReader().read().then(
            () => { out.rejectPull = 'resolved'; },
            (e) => { out.rejectPull = e.name + ':' + e.message; },
        );
        // Throwing size algorithm errors the stream and throws from enqueue.
        let sizedCtrl;
        const sized = new ReadableStream(
            { start(c) { sizedCtrl = c; } },
            { size() { throw new RangeError('bad-size'); } },
        );
        globalThis.sized = sized;
        globalThis.sizedCtrl = sizedCtrl;
        try {
            sizedCtrl.enqueue('x');
            out.sizeThrow = 'no-throw';
        } catch (e) {
            out.sizeThrow = e.name + ':' + e.message;
        }
        sized.getReader().read().then(
            () => { out.sizedRead = 'resolved'; },
            (e) => { out.sizedRead = e.name + ':' + e.message; },
        );
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.pullsAfterStart", "1"),
            ("out.first", "chunk1"),
            ("out.pullsWhileReading", "1"),
            ("out.second", "chunk2"),
            ("out.pullsAfterSecond", "3"),
            ("out.pullsAfterCancel", "3"),
            ("out.async1", "1"),
            ("out.async2", "2"),
            ("out.asyncDone", "true"),
            ("out.throwPull", "RangeError:pull-boom"),
            ("out.rejectPull", "TypeError:pull-reject"),
            ("out.sizeThrow", "RangeError:bad-size"),
            ("out.sizedRead", "RangeError:bad-size"),
        ],
    );
}

#[test]
fn readable_stream_tee_copies_uint8array_chunks_and_cancels_both() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        const chunks = [new Uint8Array([1, 2]), new Uint8Array([3]), new Uint8Array([4, 5])];
        let index = 0;
        const src = new ReadableStream({
            pull(c) {
                if (index < chunks.length) {
                    c.enqueue(chunks[index]);
                    index += 1;
                } else {
                    c.close();
                }
            },
        });
        const branches = src.tee();
        const b1 = branches[0];
        const b2 = branches[1];
        out.sourceLocked = src.locked;
        out.branchTypes = (b1 instanceof ReadableStream) + ',' + (b2 instanceof ReadableStream);
        const r1 = b1.getReader();
        const r2 = b2.getReader();
        const got1 = [];
        const got2 = [];
        function readBranch(reader, store) {
            return reader.read().then((r) => {
                if (r.done) { return store; }
                store.push(r.value);
                return readBranch(reader, store);
            });
        }
        Promise.all([readBranch(r1, got1), readBranch(r2, got2)]).then((result) => {
            const a = result[0];
            const b = result[1];
            out.len1 = a.length;
            out.len2 = b.length;
            out.join1 = a.map((v) => Array.from(v).join('')).join('|');
            out.join2 = b.map((v) => Array.from(v).join('')).join('|');
            out.copied = a[0] !== b[0] && a[1] !== b[1] && a[2] !== b[2];
            out.values = a[0][0] + ',' + b[0][0];
            out.distinctBuffers = a[0].buffer !== b[0].buffer;
        });

        // Cancelling one branch leaves the other readable; cancelling both
        // cancels the source reader with the pair of reasons.
        const cancelLog = [];
        const src2 = new ReadableStream({
            start(c) { c.enqueue(new Uint8Array([9])); },
            cancel(reason) { cancelLog.push(JSON.stringify(reason)); },
        });
        const [c1, c2] = src2.tee();
        const cr1 = c1.getReader();
        const cr2 = c2.getReader();
        cr1.cancel('first').then(() => {
            out.oneCancelled = cancelLog.length;
            return cr2.read();
        }).then((r) => {
            out.otherStillReads = r.done + ':' + [...r.value].join('');
            return cr2.cancel('second');
        }).then(() => {
            out.bothCancelled = cancelLog.join(',');
        });
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.sourceLocked", "true"),
            ("out.branchTypes", "true,true"),
            ("out.len1", "3"),
            ("out.len2", "3"),
            ("out.join1", "12|3|45"),
            ("out.join2", "12|3|45"),
            ("out.copied", "true"),
            ("out.values", "1,1"),
            ("out.distinctBuffers", "true"),
            ("out.oneCancelled", "0"),
            ("out.otherStillReads", "false:9"),
            ("out.bothCancelled", r#"["first","second"]"#),
        ],
    );
}

#[test]
fn response_accepts_stream_body_and_mixin_consumes_it() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        function byteStream(parts) {
            return new ReadableStream({
                start(c) {
                    for (const part of parts) { c.enqueue(part); }
                    c.close();
                },
            });
        }
        const res = new Response(byteStream([
            new Uint8Array([104, 101]),
            new Uint8Array([108, 108, 111]),
        ]));
        out.contentType = res.headers.get('content-type') === null ? 'null' : 'set';
        out.isStream = res.body instanceof ReadableStream;
        out.sameBody = res.body === res.body;
        out.usedBefore = res.bodyUsed;
        res.text().then((text) => {
            out.text = text;
            out.usedAfter = res.bodyUsed;
            return res.text();
        }).then(
            () => { out.second = 'resolved'; },
            (e) => { out.second = e.name; },
        );
        // Non-Uint8Array chunk rejects the body mixin with TypeError.
        const badChunk = new Response(new ReadableStream({
            start(c) { c.enqueue('string-chunk'); c.close(); },
        }));
        badChunk.text().then(
            () => { out.badChunk = 'resolved'; },
            (e) => { out.badChunk = e.name + ':' + e.message; },
        );
        // Errored stream propagates the stored error.
        const boom = new RangeError('stream-boom');
        const errored = new Response(new ReadableStream({
            start(c) { c.error(boom); },
        }));
        errored.bytes().then(
            () => { out.errored = 'resolved'; },
            (e) => { out.errored = (e === boom ? 'same' : 'other') + ':' + e.name; },
        );
        // A locked stream rejects consuming mixin calls.
        const lockedRes = new Response(byteStream([new Uint8Array([65])]));
        lockedRes.body.getReader();
        lockedRes.text().then(
            () => { out.lockedConsume = 'resolved'; },
            (e) => { out.lockedConsume = e.name; },
        );
        // JSON from stream chunks.
        const jsonRes = new Response(byteStream([
            new Uint8Array([123, 34, 97, 34, 58, 49, 125]),
        ]));
        jsonRes.json().then((value) => { out.json = value.a; });
        // arrayBuffer / bytes from stream chunks.
        const bufRes = new Response(byteStream([
            new Uint8Array([1, 2]),
            new Uint8Array([255]),
        ]));
        bufRes.arrayBuffer().then((buffer) => {
            out.buffer = [...new Uint8Array(buffer)].join(',');
        });
        // Stream body on a null-body status is rejected by the constructor.
        let nullBodyStatus = 'ok';
        try {
            new Response(byteStream([]), { status: 204 });
        } catch (e) {
            nullBodyStatus = e.name;
        }
        out.nullBodyStatus = nullBodyStatus;
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.contentType", "null"),
            ("out.isStream", "true"),
            ("out.sameBody", "true"),
            ("out.usedBefore", "false"),
            ("out.text", "hello"),
            ("out.usedAfter", "true"),
            ("out.second", "TypeError"),
            ("out.badChunk", "TypeError:Received non-Uint8Array chunk"),
            ("out.errored", "same:RangeError"),
            ("out.lockedConsume", "TypeError"),
            ("out.json", "1"),
            ("out.buffer", "1,2,255"),
            ("out.nullBodyStatus", "TypeError"),
        ],
    );
}

#[test]
fn response_clone_tees_stream_bodies() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        const res = new Response(new ReadableStream({
            start(c) {
                c.enqueue(new Uint8Array([111, 110, 101]));
                c.enqueue(new Uint8Array([33]));
                c.close();
            },
        }));
        const copy = res.clone();
        out.distinct = res.body !== copy.body;
        out.used = res.bodyUsed + ',' + copy.bodyUsed;
        Promise.all([res.text(), copy.text()]).then((texts) => {
            out.texts = texts.join('|');
            out.usedAfter = res.bodyUsed + ',' + copy.bodyUsed;
        });
        // Clone after reading the stream rejects.
        const consumed = new Response(new ReadableStream({
            start(c) { c.enqueue(new Uint8Array([65])); c.close(); },
        }));
        consumed.body.getReader().read();
        let cloneConsumed;
        try { consumed.clone(); cloneConsumed = 'no-throw'; } catch (e) { cloneConsumed = e.name; }
        out.cloneConsumed = cloneConsumed;
        // Clone while a reader holds the lock (stream not yet disturbed).
        const locked = new Response(new ReadableStream({ pull() {} }));
        locked.body.getReader();
        let cloneLocked;
        try { locked.clone(); cloneLocked = 'no-throw'; } catch (e) { cloneLocked = e.name; }
        out.cloneLocked = cloneLocked;
        // Byte-backed responses still copy bytes and build a lazy stream.
        const bytesRes = new Response('hi');
        const bytesCopy = bytesRes.clone();
        bytesCopy.text().then((t) => {
            out.bytesCopyText = t;
        });
        out.byteBodyIsStream = bytesRes.body instanceof ReadableStream;
        bytesRes.text().then((t) => {
            out.byteText = t;
            out.byteUsed = bytesRes.bodyUsed;
            // The covered body returns a disturbed closed stream.
            const again = bytesRes.body.getReader();
            return again.read().then((r) => {
                out.consumedBodyRead = r.done + ':' + r.value;
            });
        });
        out.noBody = new Response(null).body === null;
        // Request stream bodies need duplex "half" and tee on copy.
        const badReq = (() => {
            try {
                new Request('https://example.com/', {
                    method: 'POST',
                    body: new ReadableStream({ start(c) { c.close(); } }),
                });
                return 'no-throw';
            } catch (e) { return e.name; }
        })();
        out.badReq = badReq;
        const badDuplex = (() => {
            try {
                new Request('https://example.com/', {
                    method: 'POST',
                    duplex: 'full',
                    body: new ReadableStream({ start(c) { c.close(); } }),
                });
                return 'no-throw';
            } catch (e) { return e.name; }
        })();
        out.badDuplex = badDuplex;
        const req = new Request('https://example.com/', {
            method: 'POST',
            duplex: 'half',
            body: new ReadableStream({
                start(c) {
                    c.enqueue(new Uint8Array([114, 101, 113]));
                    c.close();
                },
            }),
        });
        out.reqContentType = req.headers.get('content-type') === null ? 'null' : 'set';
        out.reqBodyIsStream = req.body instanceof ReadableStream;
        const reqClone = req.clone();
        out.reqUsedAfterClone = req.bodyUsed + ',' + reqClone.bodyUsed;
        Promise.all([req.text(), reqClone.text()]).then((texts) => {
            out.reqTexts = texts.join('|');
            out.reqUsedAfterRead = req.bodyUsed + ',' + reqClone.bodyUsed;
        });
        // Copying a Request with a stream body disturbs the base.
        const req2 = new Request('https://example.com/', {
            method: 'POST',
            duplex: 'half',
            body: new ReadableStream({
                start(c) { c.enqueue(new Uint8Array([65])); c.close(); },
            }),
        });
        const reqCopy = new Request(req2);
        out.baseDisturbedByCopy = req2.bodyUsed;
        reqCopy.text().then((t) => { out.reqCopyText = t; });
        req2.text().then(
            () => { out.baseRead = 'resolved'; },
            (e) => { out.baseRead = e.name; },
        );
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.distinct", "true"),
            ("out.used", "false,false"),
            ("out.texts", "one!|one!"),
            ("out.usedAfter", "true,true"),
            ("out.cloneConsumed", "TypeError"),
            ("out.cloneLocked", "TypeError"),
            ("out.bytesCopyText", "hi"),
            ("out.byteBodyIsStream", "true"),
            ("out.byteText", "hi"),
            ("out.byteUsed", "true"),
            ("out.consumedBodyRead", "true:undefined"),
            ("out.noBody", "true"),
            ("out.badReq", "TypeError"),
            ("out.badDuplex", "TypeError"),
            ("out.reqContentType", "null"),
            ("out.reqBodyIsStream", "true"),
            ("out.reqUsedAfterClone", "false,false"),
            ("out.reqTexts", "req|req"),
            ("out.reqUsedAfterRead", "true,true"),
            ("out.baseDisturbedByCopy", "true"),
            ("out.reqCopyText", "A"),
            ("out.baseRead", "TypeError"),
        ],
    );
}

#[test]
fn byte_body_lazy_stream_marks_body_used_only_when_read() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        const res = new Response('lazy');
        const stream = res.body;
        out.same = stream === res.body;
        out.usedAfterAccess = res.bodyUsed;
        const reader = stream.getReader();
        out.usedAfterReader = res.bodyUsed;
        reader.read().then((r) => {
            out.value = [...r.value].join(',');
            out.usedAfterRead = res.bodyUsed;
            return reader.read();
        }).then((r) => {
            out.done = r.done;
            // Consuming the mixin afterwards rejects (body already read).
            return res.text().then(
                () => { out.textAfter = 'resolved'; },
                (e) => { out.textAfter = e.name; },
            );
        });
        // Request body getter builds the same lazy stream and disturbs on read.
        const req = new Request('https://example.com/', { method: 'POST', body: 'req-body' });
        const reqStream = req.body;
        out.reqUsedBefore = req.bodyUsed;
        reqStream.getReader().read().then((r) => {
            out.reqUsedAfter = req.bodyUsed;
            out.reqFirst = r.value.length;
        });
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.same", "true"),
            ("out.usedAfterAccess", "false"),
            ("out.usedAfterReader", "false"),
            ("out.value", "108,97,122,121"),
            ("out.usedAfterRead", "true"),
            ("out.done", "true"),
            ("out.textAfter", "TypeError"),
            ("out.reqUsedBefore", "false"),
            ("out.reqUsedAfter", "true"),
            ("out.reqFirst", "8"),
        ],
    );
}
