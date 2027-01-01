// Bootstrap for the `web` extension: JS-visible AbortController/AbortSignal
// on top of the native ops. Pure JS, no engine EventTarget — listeners live
// in a per-signal Map, and 'abort' dispatch is synchronous, matching the web
// spec for AbortController.abort().
//
// Internal per-signal state is kept in a WeakMap so user code cannot reach
// or tamper with it through own properties. The native AbortHandle rid is
// allocated lazily (on the first abort/aborted read/deferWithSignal), so
// constructing Request objects does not allocate native resources.
//
// Spec reference: DOM Standard §3.2 "Interface AbortSignal" and the
// "create a dependent abort signal" algorithm (verified 2027-01-01).
(() => {
    'use strict';

    const ops = Deno.core.ops;

    // Shared cross-bootstrap internals. Non-enumerable on globalThis and
    // keyed by a well-known symbol; the individual bootstrap scripts extend
    // it instead of writing plain fields onto instances.
    const INTERNAL_KEY = Symbol.for('sinter.web.internal');
    let internals = globalThis[INTERNAL_KEY];
    if (internals === undefined) {
        internals = {};
        Object.defineProperty(globalThis, INTERNAL_KEY, {
            value: internals,
            enumerable: false,
            configurable: false,
            writable: false,
        });
    }

    // Same wording as the core-side AbortError rejections, so JS-created and
    // core-created aborts are indistinguishable to user code.
    function defaultAbortReason() {
        const error = new Error('The operation was aborted');
        error.name = 'AbortError';
        return error;
    }

    /** Per-signal private state. */
    const signalState = new WeakMap();
    const controllerState = new WeakMap();

    function stateOf(signal) {
        const state = signalState.get(signal);
        if (state === undefined) {
            throw new TypeError('Illegal invocation: not an AbortSignal');
        }
        return state;
    }

    function listenerList(state, type) {
        let list = state.listeners.get(type);
        if (list === undefined) {
            list = [];
            state.listeners.set(type, list);
        }
        return list;
    }

    function removeListenerEntry(state, type, entry) {
        const list = state.listeners.get(type);
        if (list === undefined) {
            return;
        }
        const index = list.indexOf(entry);
        if (index !== -1) {
            list.splice(index, 1);
        }
        if (list.length === 0) {
            state.listeners.delete(type);
        }
    }

    // Detaches the cleanup listener an entry registered through
    // `{ signal }` options so removing the listener also releases its link
    // to the abort signal that could cancel it.
    function detachCleanup(entry) {
        const cleanup = entry.cleanup;
        if (cleanup === null) {
            return;
        }
        entry.cleanup = null;
        removeListenerEntry(stateOf(cleanup.signal), 'abort', cleanup.entry);
    }

    function removeEntry(signal, type, entry) {
        dropEntry(stateOf(signal), type, entry);
    }

    function dropEntry(state, type, entry) {
        removeListenerEntry(state, type, entry);
        detachCleanup(entry);
    }

    function addListenerEntry(state, type, listener, options) {
        if (typeof listener !== 'function') {
            return;
        }
        const list = listenerList(state, type);
        // DOM: the same listener/type pair is only registered once.
        if (list.some((entry) => entry.listener === listener)) {
            return;
        }
        let once = false;
        let abortSignal = null;
        if (typeof options === 'object' && options !== null) {
            once = Boolean(options.once);
            abortSignal = options.signal === undefined ? null : options.signal;
        }
        if (abortSignal !== null) {
            if (!(abortSignal instanceof AbortSignal)) {
                throw new TypeError(
                    'addEventListener: options.signal must be an AbortSignal',
                );
            }
            if (abortSignal.aborted) {
                return;
            }
        }
        const entry = { listener, once, cleanup: null };
        list.push(entry);
        if (abortSignal !== null) {
            // Removing the listener removes the entry from this signal AND
            // detaches the cleanup hook from the abort signal.
            const cleanupEntry = { listener: null, once: true, cleanup: null };
            cleanupEntry.listener = () => {
                dropEntry(state, type, entry);
            };
            const cleanupState = stateOf(abortSignal);
            listenerList(cleanupState, 'abort').push(cleanupEntry);
            entry.cleanup = { signal: abortSignal, entry: cleanupEntry };
        }
    }

    function addRawListener(signal, type, listener, once) {
        const entry = { listener, once: Boolean(once), cleanup: null };
        listenerList(stateOf(signal), type).push(entry);
        return entry;
    }

    // Flips the native flag, records the reason, and dispatches 'abort'
    // listeners synchronously (web-spec semantics for controller.abort()).
    //
    // The native op reports whether this call performed the transition; a
    // second caller — including a second AbortSignal.any parent, or a worker
    // aborting the same handle between two JS steps — is a no-op and does
    // not overwrite the winning reason or dispatch again.
    function signalAbort(signal, reason) {
        const state = stateOf(signal);
        const rid = ensureRid(state);
        if (!ops.op_abort_signal(rid)) {
            return;
        }
        state.reason = reason !== undefined ? reason : defaultAbortReason();
        detachDependencies(state);
        dispatchAbort(signal);
    }

    // Each listener call is isolated per web-spec dispatch semantics: an
    // exception in one listener must not stop the others, and a listener
    // removed during dispatch is not called. The runtime has no global
    // error reporting channel yet, so listener errors are swallowed.
    function dispatchAbort(signal) {
        const state = stateOf(signal);
        const listeners = state.listeners.get('abort');
        if (listeners === undefined) {
            return;
        }
        const snapshot = [...listeners];
        for (const entry of snapshot) {
            if (!listeners.includes(entry)) {
                continue;
            }
            if (entry.once) {
                removeEntry(signal, 'abort', entry);
            }
            try {
                entry.listener.call(signal, { type: 'abort', target: signal });
            } catch {
                // ignored — no reportError infrastructure in this runtime yet
            }
        }
    }

    function detachDependencies(state) {
        const dependencies = state.dependencies;
        if (dependencies === null) {
            return;
        }
        state.dependencies = null;
        for (const { sourceState, entry } of dependencies) {
            removeListenerEntry(sourceState, 'abort', entry);
        }
    }

    // "create a dependent abort signal from signals" (DOM Standard §3.2):
    //   1. an already-aborted source makes the result already-aborted,
    //      carrying that source's reason (first aborted source wins);
    //   2. otherwise every source gets a one-shot abort listener that
    //      aborts the result; the dependency entries are removed from the
    //      sources once the result is aborted, so a long-lived shared signal
    //      does not accumulate listeners forever.
    function createDependentSignal(sources) {
        for (const source of sources) {
            if (source.aborted) {
                const signal = newAbortSignal(null);
                const state = stateOf(signal);
                state.reason = source.reason;
                ops.op_abort_signal(ensureRid(state));
                return signal;
            }
        }
        const signal = newAbortSignal(null);
        const state = stateOf(signal);
        if (sources.length === 0) {
            return signal;
        }
        const dependencies = [];
        state.dependencies = dependencies;
        for (const source of sources) {
            const sourceState = stateOf(source);
            const handler = () => {
                signalAbort(signal, source.reason);
            };
            const entry = addRawListener(source, 'abort', handler, true);
            dependencies.push({ sourceState, entry });
        }
        return signal;
    }

    class AbortSignal {
        constructor() {
            throw new TypeError(
                'Illegal constructor: use AbortController.signal or AbortSignal.any()',
            );
        }

        // Reads the native flag so aborts performed by workers (or any other
        // AbortHandle clone) are visible here without JS involvement. A
        // signal whose native handle was never materialized cannot be
        // aborted yet, so the lazy rid must not be allocated just to read it.
        get aborted() {
            const state = stateOf(this);
            return state.rid === null ? false : ops.op_signal_is_aborted(state.rid);
        }

        get reason() {
            // The spec: "The reason getter steps are to return this's abort
            // reason." A natively aborted signal has no JS-visible reason
            // (the native path never ran JS), so it surfaces the default
            // AbortError instead of `undefined`.
            const state = stateOf(this);
            if (state.reason === undefined && this.aborted) {
                state.reason = defaultAbortReason();
            }
            return state.reason;
        }

        throwIfAborted() {
            if (this.aborted) {
                throw this.reason;
            }
        }

        // Only 'abort' is ever dispatched by this implementation; other event
        // types are stored so add/remove stay symmetric but never fire.
        addEventListener(type, listener, options) {
            addListenerEntry(stateOf(this), type, listener, options);
        }

        removeEventListener(type, listener) {
            const state = stateOf(this);
            const list = state.listeners.get(type);
            if (list === undefined) {
                return;
            }
            for (let index = list.length - 1; index >= 0; index -= 1) {
                if (list[index].listener === listener) {
                    removeEntry(this, type, list[index]);
                    return;
                }
            }
        }

        // The WebIDL signature is `sequence<AbortSignal>`: anything that is
        // not iterable is a TypeError, and every entry must be an
        // AbortSignal. Per the spec algorithm an *empty* sequence is not an
        // error — the result is a signal that never aborts.
        static any(sources) {
            if (
                sources === null ||
                sources === undefined ||
                typeof sources[Symbol.iterator] !== 'function'
            ) {
                throw new TypeError(
                    'AbortSignal.any: sources must be an iterable of AbortSignal',
                );
            }
            const list = Array.from(sources);
            for (const source of list) {
                if (!(source instanceof AbortSignal)) {
                    throw new TypeError(
                        'AbortSignal.any() requires AbortSignal instances',
                    );
                }
            }
            return createDependentSignal(list);
        }
    }

    function newAbortSignal(rid) {
        const signal = Object.create(AbortSignal.prototype);
        signalState.set(signal, {
            rid: rid === undefined ? null : rid,
            reason: undefined,
            listeners: new Map(),
            dependencies: null,
        });
        return signal;
    }

    function ensureRid(state) {
        if (state.rid === null) {
            state.rid = ops.op_new_abort_controller();
        }
        return state.rid;
    }

    class AbortController {
        constructor() {
            controllerState.set(this, { signal: newAbortSignal(null) });
        }

        get signal() {
            return controllerState.get(this).signal;
        }

        abort(reason) {
            signalAbort(this.signal, reason);
        }
    }

    Object.defineProperty(AbortSignal.prototype, Symbol.toStringTag, {
        value: 'AbortSignal',
        configurable: true,
    });
    Object.defineProperty(AbortController.prototype, Symbol.toStringTag, {
        value: 'AbortController',
        configurable: true,
    });

    globalThis.AbortController = AbortController;
    globalThis.AbortSignal = AbortSignal;

    // Namespace for ops that take a signal object; fetch will follow the
    // deferWithSignal shape. Extend rather than replace an existing `web`.
    const web = globalThis.web ?? (globalThis.web = {});
    Object.assign(web, {
        // Fetch-style async-bridge sample: binds the signal's native
        // AbortHandle to a new pending promise. Aborting the controller (or
        // any handle clone) rejects this promise with an AbortError at the
        // next poll_event_loop; a completion racing the abort loses (first
        // settlement wins).
        deferWithSignal(signal) {
            if (!(signal instanceof AbortSignal)) {
                throw new TypeError('web.deferWithSignal expects an AbortSignal');
            }
            return ops.op_defer_with_signal(ensureRid(stateOf(signal)));
        },
        // Diagnostics/test hooks: read (and lazily materialize) the rid, and
        // inspect how many listeners a signal currently holds. Internal
        // fields are otherwise unreachable from JS.
        __signalRid(signal) {
            if (!(signal instanceof AbortSignal)) {
                throw new TypeError('web.__signalRid expects an AbortSignal');
            }
            return ensureRid(stateOf(signal));
        },
        __signalListenerCount(signal) {
            if (!(signal instanceof AbortSignal)) {
                throw new TypeError(
                    'web.__signalListenerCount expects an AbortSignal',
                );
            }
            let total = 0;
            for (const list of stateOf(signal).listeners.values()) {
                total += list.length;
            }
            return total;
        },
    });

    // Cross-bootstrap capabilities used by the URL/Headers/Request scripts.
    internals.createDependentSignal = createDependentSignal;
    internals.newAbortSignal = () => newAbortSignal(null);
})();
