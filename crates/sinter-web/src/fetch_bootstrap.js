// Bootstrap for the `web` extension: the global `fetch(input, init)`.
//
// Pure JS on top of the `Request`/`Response` bootstrap and the asynchronous
// `op_fetch` native op. `fetch()` builds a `Request` (so method, headers,
// body and signal validation is shared with `new Request()`), hands the
// validated record to the native side, and decodes the response frame.
//
// One dedicated `AbortHandle` resource is allocated per `fetch()` call
// (`op_new_abort_controller`): the request's own `AbortSignal` is bridged to
// it with an `'abort'` listener, and the rid is closed (`op_close_resource`)
// as soon as the fetch settles — abort, success or failure. The promise
// returned by `fetch()` rejects with `signal.reason` (the Fetch Standard),
// while the native pending promise reaped by `poll_event_loop` is ignored
// once the JS promise has settled.
//
// The response payload is the `CompletionValue::Bytes` frame produced by
// `fetch.rs`: a 4-byte big-endian metadata length, a UTF-8 JSON metadata
// object and the raw body bytes. The JS side decodes it into a `Response`
// without converting the body through a string.
//
// Documented boundaries (not bugs):
//   * fetch() never throws synchronously: construction and op errors reject
//     the returned promise;
//   * the runtime has no origin/CORS model, so every response is reported as
//     type 'basic' and no preflight/CORS filtering happens;
//   * abort settles the JS promise immediately and flips the native handle,
//     but an in-flight ureq socket read is only observed when it returns
//     (see fetch.rs); the worker's late completion is discarded;
//   * keepalive/priority/cache modes are carried on `Request` but not acted
//     on by the transport.
(() => {
    'use strict';

    const INTERNAL_KEY = Symbol.for('sinter.web.internal');
    const internals = globalThis[INTERNAL_KEY];
    const ops = Deno.core.ops;

    if (
        internals === undefined ||
        typeof internals.createFetchResponse !== 'function' ||
        typeof internals.decodeUtf8 !== 'function'
    ) {
        return;
    }

    // Decodes the native response frame into a Response. A malformed frame
    // is a platform bug, reported as a TypeError rejection rather than a
    // synchronous throw.
    function decodeResponseFrame(payload) {
        if (!(payload instanceof Uint8Array) || payload.length < 4) {
            throw new TypeError('fetch failed: malformed response frame');
        }
        const metaLength =
            ((payload[0] << 24) |
                (payload[1] << 16) |
                (payload[2] << 8) |
                payload[3]) >>>
            0;
        if (payload.length < 4 + metaLength) {
            throw new TypeError('fetch failed: truncated response frame');
        }
        const metaText = internals.decodeUtf8(
            payload.subarray(4, 4 + metaLength),
        );
        const meta = JSON.parse(metaText);
        return internals.createFetchResponse({
            status: meta.status,
            statusText: meta.statusText,
            url: meta.url,
            redirected: meta.redirected,
            headers: meta.headers,
            bodyBytes: meta.bodyNull ? null : payload.slice(4 + metaLength),
        });
    }

    function fetch(input, init) {
        let request;
        try {
            request = new Request(input, init);
        } catch (error) {
            return Promise.reject(error);
        }
        const record = globalThis.web.__requestForFetch(request);
        const signal = record.signal;
        return new Promise((resolve, reject) => {
            if (signal.aborted) {
                reject(signal.reason);
                return;
            }
            let settled = false;
            let handleRid = null;
            let dispose = null;

            function onAbort() {
                if (settled) {
                    return;
                }
                settled = true;
                if (handleRid !== null) {
                    ops.op_abort_signal(handleRid);
                }
                dispose();
                reject(signal.reason);
            }

            function succeed(response) {
                if (settled) {
                    return;
                }
                settled = true;
                dispose();
                resolve(response);
            }

            function fail(error) {
                if (settled) {
                    return;
                }
                settled = true;
                dispose();
                reject(error);
            }

            let nativePromise;
            try {
                handleRid = ops.op_new_abort_controller();
                const rid = handleRid;
                dispose = () => {
                    signal.removeEventListener('abort', onAbort);
                    if (handleRid !== null) {
                        handleRid = null;
                        ops.op_close_resource(rid);
                    }
                };
                signal.addEventListener('abort', onAbort, { once: true });
                nativePromise = ops.op_fetch(
                    record.url,
                    record.method,
                    JSON.stringify(record.headers),
                    record.body === null ? undefined : record.body,
                    rid,
                    record.redirect,
                );
            } catch (error) {
                settled = true;
                if (dispose !== null) {
                    dispose();
                } else if (handleRid !== null) {
                    const rid = handleRid;
                    handleRid = null;
                    ops.op_close_resource(rid);
                }
                reject(error);
                return;
            }
            nativePromise.then(
                (payload) => {
                    if (settled) {
                        return;
                    }
                    let response;
                    try {
                        response = decodeResponseFrame(payload);
                    } catch (error) {
                        fail(error);
                        return;
                    }
                    succeed(response);
                },
                (error) => fail(error),
            );
        });
    }

    globalThis.fetch = fetch;
})();
