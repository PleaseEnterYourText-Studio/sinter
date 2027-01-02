// Bootstrap for the `web` extension: WHATWG `ReadableStream` (default
// source).
//
// This is the default readable stream subset the Fetch body mixin and the
// network streaming path need:
//
//   * `new ReadableStream(underlyingSource, strategy)` with `start`, `pull`
//     and `cancel` callbacks and the `highWaterMark` / `size` queuing
//     strategy;
//   * `ReadableStreamDefaultController` with `enqueue` / `close` / `error` /
//     `desiredSize`;
//   * `ReadableStreamDefaultReader` with `read` / `cancel` / `releaseLock` /
//     `closed`, plus `stream.getReader()`, `locked`, `cancel()`, `tee()`;
//   * the async iterator protocol on the stream and the reader when the
//     engine provides `Symbol.asyncIterator`.
//
// Documented boundaries (not bugs):
//   * byte streams (`type: 'bytes'`, `getReader({ mode: 'byob' })`) are
//     rejected with a TypeError — chunks are plain values, and only `tee()`
//     clones `Uint8Array` chunks (for the second branch);
//   * `pipeTo`, `pipeThrough` and transfer helpers are not implemented;
//   * `pull` runs after `start` settles (or a read/enqueue needs data) while
//     the stream can still enqueue and either a read request is pending or
//     the queue is below the high-water mark — the same scheduling rule as
//     the spec's `ShouldCallPull`, so a stream may buffer up to its
//     high-water mark before a consumer reads.
(() => {
    'use strict';

    const INTERNAL_KEY = Symbol.for('sinter.web.internal');
    const internals = globalThis[INTERNAL_KEY] ?? (globalThis[INTERNAL_KEY] = {});

    // Private state lives in WeakMaps so user code cannot reach the queue,
    // the controller or the underlying source through own properties.
    const streamStates = new WeakMap();
    const controllerStates = new WeakMap();
    const readerStates = new WeakMap();

    function streamStateOf(stream) {
        const state = streamStates.get(stream);
        if (state === undefined) {
            throw new TypeError('Illegal invocation: not a ReadableStream');
        }
        return state;
    }

    function controllerStateOf(controller) {
        const state = controllerStates.get(controller);
        if (state === undefined) {
            throw new TypeError(
                'Illegal invocation: not a ReadableStreamDefaultController',
            );
        }
        return state;
    }

    function readerStateOf(reader) {
        const state = readerStates.get(reader);
        if (state === undefined) {
            throw new TypeError(
                'Illegal invocation: not a ReadableStreamDefaultReader',
            );
        }
        return state;
    }

    // WebIDL dictionary conversion, matching request_bootstrap.js: null and
    // undefined become an empty dictionary, primitives are a TypeError.
    function dictionary(value, what) {
        if (value === undefined || value === null) {
            return {};
        }
        if (typeof value !== 'object' && typeof value !== 'function') {
            throw new TypeError(what + ': must be an object');
        }
        return value;
    }

    function callableMember(source, name) {
        const value = source[name];
        if (value === undefined) {
            return null;
        }
        if (typeof value !== 'function') {
            throw new TypeError('ReadableStream: ' + name + ' must be a function');
        }
        return value;
    }

    function enqueueError(state, error) {
        errorStream(state, error);
        throw error;
    }

    function canCloseOrEnqueue(state) {
        return state.state === 'readable' && !state.closeRequested;
    }

    function desiredSizeOf(state) {
        if (state.state === 'errored') {
            return null;
        }
        if (state.state === 'closed') {
            return 0;
        }
        return state.highWaterMark - state.queueTotalSize;
    }

    function settleReaderClosed(state, ok, error) {
        const reader = state.reader;
        if (reader === null) {
            return;
        }
        const readerState = readerStates.get(reader);
        if (readerState === undefined || readerState.closedSettled) {
            return;
        }
        readerState.closedSettled = true;
        if (ok) {
            readerState.closedResolve(undefined);
        } else {
            readerState.closedReject(error);
        }
    }

    function closeStream(state) {
        if (state.state !== 'readable') {
            return;
        }
        state.state = 'closed';
        state.queue = [];
        state.queueTotalSize = 0;
        const requests = state.readRequests;
        state.readRequests = [];
        for (const request of requests) {
            request.resolve({ value: undefined, done: true });
        }
        state.pull = null;
        state.cancel = null;
        settleReaderClosed(state, true, undefined);
    }

    function errorStream(state, error) {
        if (state.state !== 'readable') {
            return;
        }
        state.state = 'errored';
        state.storedError = error;
        state.queue = [];
        state.queueTotalSize = 0;
        const requests = state.readRequests;
        state.readRequests = [];
        for (const request of requests) {
            request.reject(error);
        }
        state.pull = null;
        state.cancel = null;
        state.pullAgain = false;
        settleReaderClosed(state, false, error);
    }

    // "ReadableStreamDefaultControllerShouldCallPull": the stream must be
    // able to enqueue, start must have settled, and either a read is waiting
    // or the queue is below the high-water mark.
    function shouldCallPull(state) {
        if (!canCloseOrEnqueue(state) || !state.started) {
            return false;
        }
        if (state.readRequests.length > 0) {
            return true;
        }
        return state.highWaterMark - state.queueTotalSize > 0;
    }

    function callPullIfNeeded(state) {
        if (!shouldCallPull(state)) {
            return;
        }
        if (state.pulling) {
            state.pullAgain = true;
            return;
        }
        const pull = state.pull;
        if (pull === null) {
            return;
        }
        state.pulling = true;
        let result;
        try {
            result = pull(state.controller);
        } catch (error) {
            state.pulling = false;
            errorStream(state, error);
            return;
        }
        Promise.resolve(result).then(
            () => {
                state.pulling = false;
                if (state.pullAgain) {
                    state.pullAgain = false;
                    callPullIfNeeded(state);
                }
            },
            (error) => {
                state.pulling = false;
                errorStream(state, error);
            },
        );
    }

    // "ReadableStreamCancel": closes the stream, resolves waiting reads with
    // `{ done: true }` and calls the underlying cancel callback. Returns a
    // promise that settles with the cancel algorithm's result (or rejects
    // when it throws) — the stream is closed either way.
    function readableStreamCancel(state, reason) {
        if (state.state === 'closed') {
            return Promise.resolve(undefined);
        }
        if (state.state === 'errored') {
            return Promise.reject(state.storedError);
        }
        state.disturbed = true;
        const cancelAlgorithm = state.cancel;
        state.state = 'closed';
        state.queue = [];
        state.queueTotalSize = 0;
        const requests = state.readRequests;
        state.readRequests = [];
        for (const request of requests) {
            request.resolve({ value: undefined, done: true });
        }
        state.pull = null;
        state.cancel = null;
        settleReaderClosed(state, true, undefined);
        if (cancelAlgorithm === null) {
            return Promise.resolve(undefined);
        }
        let result;
        try {
            result = cancelAlgorithm(reason);
        } catch (error) {
            return Promise.reject(error);
        }
        return Promise.resolve(result).then(() => undefined);
    }

    const internalToken = Symbol('ReadableStreamDefaultController');

    class ReadableStreamDefaultController {
        // The constructor is not exposed to user code: controllers are
        // created by the ReadableStream constructor and validated by the
        // WeakMap lookup in every method.
        constructor(token) {
            if (token !== internalToken) {
                throw new TypeError(
                    'Illegal constructor: use ReadableStream underlyingSource',
                );
            }
        }

        get desiredSize() {
            return desiredSizeOf(controllerStateOf(this));
        }

        enqueue(chunk) {
            const state = controllerStateOf(this);
            if (!canCloseOrEnqueue(state)) {
                throw new TypeError(
                    'Cannot enqueue a chunk into a stream that is closed or errored',
                );
            }
            let size;
            try {
                size = state.sizeAlgorithm(chunk);
            } catch (error) {
                enqueueError(state, error);
            }
            if (typeof size !== 'number' || !Number.isFinite(size) || size < 0) {
                enqueueError(
                    state,
                    new TypeError(
                        'ReadableStream: size algorithm must return a finite, non-negative number',
                    ),
                );
            }
            if (state.readRequests.length > 0) {
                const request = state.readRequests.shift();
                request.resolve({ value: chunk, done: false });
            } else {
                state.queue.push({ value: chunk, size });
                state.queueTotalSize += size;
            }
            callPullIfNeeded(state);
        }

        close() {
            const state = controllerStateOf(this);
            if (!canCloseOrEnqueue(state)) {
                throw new TypeError(
                    'Cannot close a stream that is already closed or errored',
                );
            }
            state.closeRequested = true;
            if (state.queue.length === 0) {
                closeStream(state);
            }
        }

        error(error) {
            const state = controllerStateOf(this);
            if (state.state !== 'readable') {
                throw new TypeError(
                    'Cannot error a stream that is not readable',
                );
            }
            errorStream(state, error);
        }
    }

    class ReadableStreamDefaultReader {
        constructor(stream) {
            if (stream === null || stream === undefined || typeof stream !== 'object') {
                throw new TypeError(
                    'ReadableStreamDefaultReader: stream must be a ReadableStream',
                );
            }
            const state = streamStates.get(stream);
            if (state === undefined) {
                throw new TypeError(
                    'ReadableStreamDefaultReader: stream must be a ReadableStream',
                );
            }
            if (state.reader !== null) {
                throw new TypeError('ReadableStream is locked');
            }
            let closedResolve;
            let closedReject;
            const closedPromise = new Promise((resolve, reject) => {
                closedResolve = resolve;
                closedReject = reject;
            });
            // Keep the shared rejected promise from surfacing as an
            // unhandled rejection when nobody reads `reader.closed`.
            closedPromise.catch(() => {});
            readerStates.set(this, {
                stream,
                state,
                active: true,
                closedPromise,
                closedResolve,
                closedReject,
                closedSettled: false,
            });
            state.reader = this;
            if (state.state === 'closed') {
                readerStates.get(this).closedSettled = true;
                closedResolve(undefined);
            } else if (state.state === 'errored') {
                readerStates.get(this).closedSettled = true;
                closedReject(state.storedError);
            }
        }

        get closed() {
            return readerStateOf(this).closedPromise;
        }

        read() {
            const readerState = readerStateOf(this);
            if (!readerState.active) {
                return Promise.reject(
                    new TypeError('Invalid state: Reader has been released'),
                );
            }
            const state = readerState.state;
            state.disturbed = true;
            if (state.state === 'errored') {
                return Promise.reject(state.storedError);
            }
            if (state.state === 'closed') {
                return Promise.resolve({ value: undefined, done: true });
            }
            let resolve;
            let reject;
            const promise = new Promise((res, rej) => {
                resolve = res;
                reject = rej;
            });
            if (state.queue.length > 0) {
                const chunk = state.queue.shift();
                state.queueTotalSize -= chunk.size;
                resolve({ value: chunk.value, done: false });
                if (state.queue.length === 0 && state.closeRequested) {
                    closeStream(state);
                } else {
                    callPullIfNeeded(state);
                }
                return promise;
            }
            state.readRequests.push({ resolve, reject });
            callPullIfNeeded(state);
            return promise;
        }

        cancel(reason) {
            const readerState = readerStateOf(this);
            if (!readerState.active) {
                return Promise.reject(
                    new TypeError('Invalid state: Reader has been released'),
                );
            }
            return readableStreamCancel(readerState.state, reason);
        }

        releaseLock() {
            const readerState = readerStateOf(this);
            if (!readerState.active) {
                return;
            }
            readerState.active = false;
            const state = readerState.state;
            if (state.reader === this) {
                state.reader = null;
            }
            if (state.readRequests.length > 0) {
                const requests = state.readRequests;
                state.readRequests = [];
                const error = new TypeError(
                    'Invalid state: Releasing reader',
                );
                for (const request of requests) {
                    request.reject(error);
                }
            }
            if (!readerState.closedSettled) {
                readerState.closedSettled = true;
                readerState.closedReject(
                    new TypeError('Invalid state: Reader released'),
                );
            }
        }
    }

    // Copies a chunk for the second tee branch. Uint8Arrays (and
    // ArrayBuffers) get their own copy — the common case is response bodies;
    // other values are shared.
    function cloneChunk(value) {
        if (value instanceof ArrayBuffer) {
            return value.slice(0);
        }
        if (value instanceof Uint8Array) {
            return new Uint8Array(value);
        }
        return value;
    }

    // "ReadableStreamTee": the source is locked immediately; each branch's
    // pull reads one chunk from the source and enqueues it to both branches
    // (cloning Uint8Array chunks for the second branch). Cancelling both
    // branches cancels the source reader with the pair of reasons.
    function teeStream(stream) {
        const reader = stream.getReader();
        const cancelled = [false, false];
        const cancelReasons = [undefined, undefined];
        const controllers = [null, null];
        let reading = false;
        let sourceDone = false;

        function pullBranch(index) {
            if (cancelled[index] || reading || sourceDone) {
                return;
            }
            reading = true;
            reader.read().then(
                (result) => {
                    reading = false;
                    if (result.done) {
                        sourceDone = true;
                        for (let i = 0; i < 2; i += 1) {
                            if (!cancelled[i] && controllers[i] !== null) {
                                controllers[i].close();
                            }
                        }
                        return;
                    }
                    const value = result.value;
                    const copy = cloneChunk(value);
                    if (!cancelled[index] && controllers[index] !== null) {
                        controllers[index].enqueue(value);
                    }
                    const other = 1 - index;
                    if (!cancelled[other] && controllers[other] !== null) {
                        controllers[other].enqueue(copy);
                    }
                },
                (error) => {
                    reading = false;
                    sourceDone = true;
                    for (let i = 0; i < 2; i += 1) {
                        if (!cancelled[i] && controllers[i] !== null) {
                            controllers[i].error(error);
                        }
                    }
                },
            );
        }

        function makeBranch(index) {
            return new ReadableStream({
                start(controller) {
                    controllers[index] = controller;
                },
                pull() {
                    pullBranch(index);
                },
                cancel(reason) {
                    cancelled[index] = true;
                    cancelReasons[index] = reason;
                    if (cancelled[0] && cancelled[1] && !sourceDone) {
                        sourceDone = true;
                        return reader.cancel([cancelReasons[0], cancelReasons[1]]);
                    }
                    return undefined;
                },
            });
        }

        return [makeBranch(0), makeBranch(1)];
    }

    class ReadableStream {
        constructor(underlyingSource, strategy) {
            const source = dictionary(underlyingSource, 'ReadableStream');
            const sourceType = source.type;
            if (sourceType !== undefined) {
                if (String(sourceType) === 'bytes') {
                    throw new TypeError(
                        'ReadableStream: byte streams (type: "bytes") are not supported',
                    );
                }
                throw new TypeError(
                    'ReadableStream: invalid underlyingSource.type "' +
                        String(sourceType) +
                        '"',
                );
            }
            const start = callableMember(source, 'start');
            const pull = callableMember(source, 'pull');
            const cancel = callableMember(source, 'cancel');

            const strategyOptions = dictionary(strategy, 'ReadableStream');
            let highWaterMark = 1;
            const highWaterMarkOption = strategyOptions.highWaterMark;
            if (highWaterMarkOption !== undefined) {
                highWaterMark = Number(highWaterMarkOption);
                if (!Number.isFinite(highWaterMark) || highWaterMark < 0) {
                    throw new RangeError(
                        'ReadableStream: highWaterMark must be a non-negative finite number',
                    );
                }
            }
            const sizeOption = strategyOptions.size;
            let sizeAlgorithm = () => 1;
            if (sizeOption !== undefined) {
                if (typeof sizeOption !== 'function') {
                    throw new TypeError('ReadableStream: size must be a function');
                }
                sizeAlgorithm = sizeOption;
            }

            const state = {
                state: 'readable',
                storedError: undefined,
                disturbed: false,
                reader: null,
                controller: null,
                queue: [],
                queueTotalSize: 0,
                readRequests: [],
                closeRequested: false,
                started: false,
                pulling: false,
                pullAgain: false,
                pull,
                cancel,
                sizeAlgorithm,
                highWaterMark,
            };
            const controller = new ReadableStreamDefaultController(internalToken);
            controllerStates.set(controller, state);
            state.controller = controller;
            streamStates.set(this, state);

            let startResult;
            let startThrew = false;
            if (start !== null) {
                try {
                    startResult = start.call(source, controller);
                } catch (error) {
                    startThrew = true;
                    errorStream(state, error);
                }
            }
            if (!startThrew) {
                Promise.resolve(startResult).then(
                    () => {
                        state.started = true;
                        if (state.state === 'readable') {
                            callPullIfNeeded(state);
                        }
                    },
                    (error) => {
                        errorStream(state, error);
                    },
                );
            }
        }

        get locked() {
            return streamStateOf(this).reader !== null;
        }

        getReader(options) {
            const state = streamStateOf(this);
            if (options !== undefined && options !== null) {
                if (typeof options !== 'object') {
                    throw new TypeError('getReader: options must be an object');
                }
                const mode = options.mode;
                if (mode !== undefined) {
                    if (String(mode) === 'byob') {
                        throw new TypeError(
                            'ReadableStreamBYOBReader is not supported',
                        );
                    }
                    throw new TypeError(
                        'getReader: invalid mode "' + String(mode) + '"',
                    );
                }
            }
            if (state.reader !== null) {
                throw new TypeError('ReadableStream is locked');
            }
            return new ReadableStreamDefaultReader(this);
        }

        cancel(reason) {
            const state = streamStateOf(this);
            if (state.reader !== null) {
                return Promise.reject(
                    new TypeError('Cannot cancel a locked ReadableStream'),
                );
            }
            return readableStreamCancel(state, reason);
        }

        tee() {
            return teeStream(this);
        }
    }

    Object.defineProperty(ReadableStream.prototype, Symbol.toStringTag, {
        value: 'ReadableStream',
        configurable: true,
    });
    Object.defineProperty(
        ReadableStreamDefaultReader.prototype,
        Symbol.toStringTag,
        { value: 'ReadableStreamDefaultReader', configurable: true },
    );
    Object.defineProperty(
        ReadableStreamDefaultController.prototype,
        Symbol.toStringTag,
        { value: 'ReadableStreamDefaultController', configurable: true },
    );

    const asyncIterator = typeof Symbol === 'function' ? Symbol.asyncIterator : undefined;
    if (asyncIterator !== undefined) {
        function streamAsyncIterator() {
            const reader = this.getReader();
            return {
                next() {
                    return reader.read().then((result) => {
                        if (result.done) {
                            return { done: true, value: undefined };
                        }
                        return { done: false, value: result.value };
                    });
                },
                return(value) {
                    return reader.cancel(value).then(() => ({
                        done: true,
                        value,
                    }));
                },
                [asyncIterator]() {
                    return this;
                },
            };
        }
        ReadableStream.prototype[asyncIterator] = streamAsyncIterator;
        ReadableStreamDefaultReader.prototype[asyncIterator] = function () {
            const reader = this;
            return {
                next() {
                    return reader.read().then((result) => {
                        if (result.done) {
                            return { done: true, value: undefined };
                        }
                        return { done: false, value: result.value };
                    });
                },
                return(value) {
                    return reader.cancel(value).then(() => ({
                        done: true,
                        value,
                    }));
                },
                [asyncIterator]() {
                    return this;
                },
            };
        };
    }

    globalThis.ReadableStream = ReadableStream;
    globalThis.ReadableStreamDefaultReader = ReadableStreamDefaultReader;
    globalThis.ReadableStreamDefaultController = ReadableStreamDefaultController;

    // Internal helpers shared with request_bootstrap.js / fetch_bootstrap.js.
    internals.markStreamDisturbed = (stream) => {
        const state = streamStates.get(stream);
        if (state !== undefined) {
            state.disturbed = true;
        }
    };
    internals.readableStreamDisturbed = (stream) => {
        const state = streamStates.get(stream);
        return state !== undefined && state.disturbed;
    };
    internals.readableStreamLocked = (stream) => {
        const state = streamStates.get(stream);
        return state !== undefined && state.reader !== null;
    };
    // Number of pending `reader.read()` requests. Pulls fired while this is
    // zero are construction-time eager pulls (WHATWG fills the queue on
    // startup), not consumer demand; fetch_bootstrap uses this to keep the
    // eager pull from drawing chunks out of the native body pipe.
    internals.readableStreamReadRequestCount = (controller) => {
        const state = controllerStates.get(controller);
        return state !== undefined ? state.readRequests.length : 0;
    };
})();
