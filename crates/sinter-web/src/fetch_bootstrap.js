// Bootstrap for the `web` extension: the global `fetch(input, init)`.
//
// Pure JS on top of the `Request`/`Response`/`ReadableStream` bootstrap and
// the asynchronous native ops in `fetch.rs`:
//
//   * `op_fetch` performs the HTTP exchange (redirects included) and resolves
//     with the response metadata frame: a 4-byte big-endian metadata length
//     followed by UTF-8 JSON (`status`, `statusText`, `url`, `redirected`,
//     `bodyNull`, `headers`, `bodyStream`). No body bytes travel in this
//     frame;
//   * when the response has a body, `bodyStream` is the id of a native
//     `BodyPipe`. The response's `ReadableStream` pulls chunk frames through
//     `op_body_read` while its consumer demands data (the native worker
//     blocks at a bounded high-water mark, so a slow consumer applies TCP
//     backpressure), and `op_body_close` releases the pipe on EOF, error,
//     cancel or abort;
//   * a whole-body consumer (`json()`/`text()`/`arrayBuffer()`) takes the
//     `op_body_read_all` fast path instead: buffered chunks and the terminal
//     outcome arrive merged in one completion, halving-plus the cross-thread
//     round trips of the common consume-everything case;
//   * a body frame is a `Uint8Array` starting with a one-byte tag:
//     `0` + raw chunk bytes, `1` (end of body), `2` + UTF-8 error message.
//
// A request with a `ReadableStream` body is buffered in memory before the
// native op call (the transport has no chunked upload path); the buffer read
// honors the request signal and the request body counts as disturbed.
//
// One dedicated `AbortHandle` resource is allocated per in-flight `fetch()`
// call (`op_new_abort_controller`): the request's `AbortSignal` is bridged to
// it with an `'abort'` listener until the fetch settles, and the rid is
// closed (`op_close_resource`) on settlement. After the response arrives the
// body stream keeps its own `'abort'` listener (attached on the first read):
// aborting then errors the body stream with `signal.reason` and closes the
// native pipe, matching the Fetch Standard's "abort a fetch" body error.
//
// Documented boundaries (not bugs):
//   * fetch() never throws synchronously: construction, request buffering
//     and op errors reject the returned promise;
//   * the runtime has no origin/CORS model, so every response is reported as
//     type 'basic' and no preflight/CORS filtering happens;
//   * an in-flight ureq socket read is only observed when it returns; the
//     worker discards its result then, while the JS promise has already
//     settled (abort) or the stream has already errored (cancel/abort);
//   * an unconsumed response body keeps its worker thread blocked at the
//     pipe's high-water mark until the stream is cancelled, consumed or the
//     runtime is dropped;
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
        typeof internals.decodeUtf8 !== 'function' ||
        typeof internals.readAllBytes !== 'function'
    ) {
        return;
    }

    const FRAME_CHUNK = 0;
    const FRAME_EOF = 1;
    const FRAME_ERROR = 2;

    // Native pipe wiring per network body stream, so a whole-body consumer
    // (`json()`/`text()`/`arrayBuffer()`) can drain the pipe in one
    // `op_body_read_all` round trip instead of walking chunk frames.
    const nativeBodies = new WeakMap();

    // Builds the response body stream around a native body pipe id. The
    // abort listener is attached lazily on the first pull so an unread body
    // of a long-lived signal does not accumulate listeners; an already
    // aborted signal errors the stream as soon as it is read.
    //
    // The WHATWG constructor fires one eager `pull` before any reader
    // exists. That pull must NOT touch the native pipe: it would steal the
    // first chunk (and possibly the EOF) out of the pipe ahead of the
    // whole-body `op_body_read_all` fast path, and a chunk read queued ahead
    // of a whole-body read would swallow the terminal completion. So `pull`
    // no-ops while no `reader.read()` is pending, and `native.pulled` marks
    // streams that a per-chunk consumer has started draining, which excludes
    // them from the fast path.
    function createNetworkBodyStream(streamId, signal) {
        const native = { streamId, signal, open: true, pulled: false };
        let finished = false;
        let abortHook = null;

        function closeNative() {
            if (native.open) {
                native.open = false;
                ops.op_body_close(native.streamId);
            }
        }

        function detachAbort() {
            if (abortHook !== null) {
                signal.removeEventListener('abort', abortHook);
                abortHook = null;
            }
        }

        function finish() {
            finished = true;
            detachAbort();
            closeNative();
        }

        function fail(controller, error) {
            if (finished) {
                return;
            }
            finish();
            controller.error(error);
        }

        const stream = new ReadableStream({
            pull(controller) {
                if (finished) {
                    return undefined;
                }
                // Construction-time eager pull (no reader is waiting): leave
                // the pipe untouched for the whole-body fast path.
                if (
                    typeof internals.readableStreamReadRequestCount ===
                        'function' &&
                    internals.readableStreamReadRequestCount(controller) === 0
                ) {
                    return undefined;
                }
                if (signal.aborted) {
                    fail(controller, signal.reason);
                    return undefined;
                }
                if (abortHook === null) {
                    abortHook = () => {
                        if (finished) {
                            return;
                        }
                        finish();
                        controller.error(signal.reason);
                    };
                    signal.addEventListener('abort', abortHook, { once: true });
                }
                native.pulled = true;
                ops.op_body_read(native.streamId).then(
                    (frame) => {
                        if (finished) {
                            return;
                        }
                        if (!(frame instanceof Uint8Array) || frame.length === 0) {
                            fail(
                                controller,
                                new TypeError('fetch failed: malformed body frame'),
                            );
                            return;
                        }
                        const tag = frame[0];
                        if (tag === FRAME_CHUNK) {
                            controller.enqueue(frame.slice(1));
                            return;
                        }
                        if (tag === FRAME_EOF) {
                            finish();
                            controller.close();
                            return;
                        }
                        if (tag === FRAME_ERROR) {
                            const message = internals.decodeUtf8(frame.subarray(1));
                            fail(
                                controller,
                                new TypeError('fetch failed: ' + message),
                            );
                            return;
                        }
                        fail(
                            controller,
                            new TypeError('fetch failed: malformed body frame'),
                        );
                    },
                    (error) => {
                        if (finished) {
                            return;
                        }
                        fail(controller, error);
                    },
                );
                return undefined;
            },
            cancel() {
                finish();
            },
        });
        nativeBodies.set(stream, native);
        return stream;
    }

    // Whole-body fast path for network response bodies: one native round
    // trip returns the entire body (buffered chunks + terminal merged into
    // one completion). Resolves with a Uint8Array on EOF, rejects with the
    // native TypeError on a mid-body failure, and rejects with the signal's
    // reason when the request is aborted while the read is pending. Returns
    // `null` when `stream` is not a native pipe (tee branches, byte-backed
    // bodies), so callers fall back to walking the stream. Marks the stream
    // disturbed, matching the incremental read path.
    internals.readNetworkBodyAll = (stream) => {
        const native = nativeBodies.get(stream);
        if (native === undefined) {
            return null;
        }
        // A per-chunk consumer already drew from the pipe (getReader before
        // text()); the whole-body read would race its pending chunk reads.
        // Fall back to walking the stream like any non-native body.
        if (native.pulled) {
            return null;
        }
        internals.markStreamDisturbed(stream);
        return new Promise((resolve, reject) => {
            function closeNative() {
                if (native.open) {
                    native.open = false;
                    ops.op_body_close(native.streamId);
                }
            }
            function onAbort() {
                closeNative();
                reject(native.signal.reason);
            }
            if (native.signal && native.signal.aborted) {
                onAbort();
                return;
            }
            if (native.signal) {
                native.signal.addEventListener('abort', onAbort, { once: true });
            }
            ops.op_body_read_all(native.streamId).then(
                (bytes) => {
                    if (native.signal) {
                        native.signal.removeEventListener('abort', onAbort);
                    }
                    closeNative();
                    resolve(bytes);
                },
                (error) => {
                    if (native.signal) {
                        native.signal.removeEventListener('abort', onAbort);
                    }
                    closeNative();
                    reject(error);
                },
            );
        });
    };

    // Decodes the native response frame into a Response. A malformed frame
    // is a platform bug, reported as a TypeError rejection rather than a
    // synchronous throw.
    function decodeResponseFrame(payload, signal) {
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
        let bodyStream = null;
        if (!meta.bodyNull) {
            if (
                typeof meta.bodyStream !== 'number' ||
                !Number.isInteger(meta.bodyStream) ||
                meta.bodyStream <= 0
            ) {
                throw new TypeError('fetch failed: malformed response frame');
            }
            bodyStream = createNetworkBodyStream(meta.bodyStream, signal);
        }
        return internals.createFetchResponse({
            status: meta.status,
            statusText: meta.statusText,
            url: meta.url,
            redirected: meta.redirected,
            headers: meta.headers,
            bodyBytes: null,
            bodyStream,
        });
    }

    // Performs the native fetch call for an already-built request record and
    // an optional Latin-1 wire body string.
    function sendRequest(record, bodyWire) {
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
                    bodyWire === null ? undefined : bodyWire,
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
                        response = decodeResponseFrame(payload, signal);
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

    function fetch(input, init) {
        let record;
        try {
            const request = new Request(input, init);
            record = globalThis.web.__requestForFetch(request);
        } catch (error) {
            return Promise.reject(error);
        }
        if (record.bodyUsed) {
            return Promise.reject(
                new TypeError('fetch failed: Request body has already been used'),
            );
        }
        if (record.body !== null) {
            return sendRequest(record, record.body);
        }
        if (record.bodyStream !== null) {
            // Stream request body: buffered in memory before the native op
            // call (no chunked upload path in the transport).
            return internals
                .readAllBytes(record.bodyStream, record.signal)
                .then(
                    (bytes) => sendRequest(record, internals.bytesToWire(bytes)),
                    (error) => Promise.reject(error),
                );
        }
        return sendRequest(record, null);
    }

    globalThis.fetch = fetch;

    // Diagnostics/test hook: number of native body pipes still open.
    globalThis.web.__bodyStreamCount = () => ops.op_body_stream_count();
})();
