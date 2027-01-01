// Bootstrap for the `web` extension: JS-visible AbortController/AbortSignal
// on top of the native ops. Pure JS, no engine EventTarget — listeners are a
// plain Map per signal, and 'abort' dispatch is synchronous, matching the
// web spec for AbortController.abort().
//
// Internal bookkeeping uses __-prefixed own properties on each signal
// instance; the prototype carries the behaviour. `signal.__rid` is the OpState
// rid of the signal's native AbortHandle.
//
// Spec reference: DOM Standard §3.2 "Interface AbortSignal" and the
// "create a dependent abort signal" algorithm (verified 2027-01-01).
(() => {
    'use strict';

    const ops = Deno.core.ops;

    // Same wording as the core-side AbortError rejections, so JS-created and
    // core-created aborts are indistinguishable to user code.
    function defaultAbortReason() {
        const error = new Error('The operation was aborted');
        error.name = 'AbortError';
        return error;
    }

    // Per the web spec, `new AbortSignal()` is illegal: signals are created
    // by AbortController or AbortSignal.any through newAbortSignal() below.
    class AbortSignal {
        constructor() {
            throw new TypeError(
                'Illegal constructor: use AbortController.signal or AbortSignal.any()',
            );
        }

        // Reads the native flag so aborts performed by workers (or any other
        // AbortHandle clone) are visible here without JS involvement.
        get aborted() {
            return ops.op_signal_is_aborted(this.__rid);
        }

        get reason() {
            // The spec: "The reason getter steps are to return this's abort
            // reason." A natively aborted signal has no JS-visible reason
            // (the native path never ran JS), so it surfaces the default
            // AbortError instead of `undefined`.
            if (this.__reason === undefined && this.aborted) {
                this.__reason = defaultAbortReason();
            }
            return this.__reason;
        }

        throwIfAborted() {
            if (this.aborted) {
                throw this.reason;
            }
        }

        // Only 'abort' is ever dispatched by this implementation; other event
        // types are stored so add/remove stay symmetric but never fire.
        addEventListener(type, listener) {
            if (typeof listener !== 'function') {
                return;
            }
            let listeners = this.__listeners.get(type);
            if (listeners === undefined) {
                listeners = new Set();
                this.__listeners.set(type, listeners);
            }
            listeners.add(listener);
        }

        removeEventListener(type, listener) {
            const listeners = this.__listeners.get(type);
            if (listeners !== undefined) {
                listeners.delete(listener);
            }
        }

        // Creates a signal that follows its sources (DOM Standard §3.2:
        // "create a dependent abort signal from signals").
        //
        //   1. For each signal of sources: if signal is aborted, then set
        //      result's abort reason to signal's abort reason and return
        //      result.  -> an already-aborted source makes the result
        //      already-aborted, carrying that source's reason.
        //   2. Set result's dependent to true.
        //   3. For each signal of sources: wire the abort cascade.
        //
        // The WebIDL signature is `sequence<AbortSignal>`, so a non-signal
        // entry is a TypeError. An *empty* sequence is NOT an error: the
        // spec's algorithm has no empty check, and the result is simply a
        // signal that never aborts (matches Node's behaviour).
        static any(sources) {
            const list = Array.from(sources);
            for (const source of list) {
                if (!(source instanceof AbortSignal)) {
                    throw new TypeError(
                        'AbortSignal.any() requires AbortSignal instances',
                    );
                }
            }

            const signal = newAbortSignal(ops.op_new_abort_controller());
            for (const source of list) {
                // Step 1: an already-aborted source aborts the result right
                // away, with that source's reason. The first aborted source
                // in iteration order wins.
                if (source.aborted) {
                    signal.__reason = source.reason;
                    ops.op_abort_signal(signal.__rid);
                    return signal;
                }
            }
            // Step 3: the cascade. The first source to abort wins; later
            // sources are no-ops because signalAbort() is idempotent.
            for (const source of list) {
                source.addEventListener('abort', () => {
                    signalAbort(signal, source.reason);
                });
            }
            return signal;
        }
    }

    function newAbortSignal(rid) {
        const signal = Object.create(AbortSignal.prototype);
        signal.__rid = rid;
        signal.__reason = undefined;
        signal.__listeners = new Map();
        return signal;
    }

    // Flips the native flag, records the reason, and dispatches 'abort'
    // listeners synchronously (web-spec semantics for controller.abort()).
    // Idempotent: an already-aborted signal is left untouched, so a second
    // caller — including a second AbortSignal.any parent — is a no-op.
    function signalAbort(signal, reason) {
        if (ops.op_signal_is_aborted(signal.__rid)) {
            return;
        }
        ops.op_abort_signal(signal.__rid);
        signal.__reason = reason !== undefined ? reason : defaultAbortReason();
        dispatchAbort(signal);
    }

    // Each listener call is isolated per web-spec dispatch semantics: an
    // exception in one listener must not stop the others. The runtime has no
    // global error reporting channel yet, so listener errors are swallowed.
    function dispatchAbort(signal) {
        const listeners = signal.__listeners.get('abort');
        if (listeners === undefined) {
            return;
        }
        for (const listener of [...listeners]) {
            try {
                listener({ type: 'abort', target: signal });
            } catch {
                // ignored — no reportError infrastructure in this runtime yet
            }
        }
    }

    class AbortController {
        constructor() {
            this.__signal = newAbortSignal(ops.op_new_abort_controller());
        }

        get signal() {
            return this.__signal;
        }

        abort(reason) {
            signalAbort(this.__signal, reason);
        }
    }

    globalThis.AbortController = AbortController;
    globalThis.AbortSignal = AbortSignal;

    // Namespace for ops that take a signal object; fetch will follow the
    // deferWithSignal shape.
    globalThis.web = {
        // Fetch-style async-bridge sample: binds the signal's native
        // AbortHandle to a new pending promise. Aborting the controller (or
        // any handle clone) rejects this promise with an AbortError at the
        // next poll_event_loop; a completion racing the abort loses (first
        // settlement wins).
        deferWithSignal(signal) {
            return ops.op_defer_with_signal(signal.__rid);
        },
    };
})();
