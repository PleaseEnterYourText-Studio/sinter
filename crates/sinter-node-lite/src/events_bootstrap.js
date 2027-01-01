// `node:events` (EventEmitter slice) for sinter-node-lite.
//
// Implements Node 22's `EventEmitter` semantics in pure JS: listener tables in
// `_events`/`_eventsCount`/`_maxListeners` own properties, `newListener` /
// `removeListener` notifications, once wrappers, prepend ordering, snapshot
// iteration during `emit`, and unhandled-`'error'` throwing. Differential
// tests against Node 22 live in `tests/node_lite.rs`.
//
// Documented boundaries (see lib.rs): no `captureRejections` handling (the
// option is accepted and ignored), no `MaxListenersExceededWarning` (the
// runtime has no `process.emitWarning`), and no `EventTarget` interop. The
// exported slice is `default`/`EventEmitter` plus the `once()` promise helper.
(() => {
    'use strict';

    const internals = globalThis[Symbol.for('sinter.nodeLite.internal')];
    if (internals === undefined) {
        return;
    }
    const { invalidArgType, invalidPropertyInstance, checkNumber, describeReceived } = internals;

    let defaultMaxListeners = 10;

    function checkListener(listener) {
        if (typeof listener !== 'function') {
            throw invalidArgType('listener', 'function', listener);
        }
    }

    function getMaxListenersFor(emitter) {
        return emitter._maxListeners === undefined
            ? EventEmitter.defaultMaxListeners
            : emitter._maxListeners;
    }

    // Produces the `ERR_UNHANDLED_ERROR` message fragment. Primitives match
    // Node's `util.inspect` output; objects fall back to a best-effort
    // representation (there is no `util.inspect` in this runtime).
    function describeErrorValue(value) {
        if (value === undefined) {
            return 'undefined';
        }
        if (value === null) {
            return 'null';
        }
        const type = typeof value;
        if (type === 'string') {
            return `'${value}'`;
        }
        if (type === 'number' || type === 'boolean' || type === 'bigint') {
            return String(value);
        }
        if (type === 'symbol') {
            return String(value);
        }
        if (type === 'function') {
            return value.name ? `[Function: ${value.name}]` : '[Function (anonymous)]';
        }
        try {
            return JSON.stringify(value) ?? String(value);
        } catch {
            return String(value);
        }
    }

    function insertListener(target, type, listener, prepend) {
        checkListener(listener);

        let events = target._events;
        if (events === undefined) {
            events = target._events = Object.create(null);
            target._eventsCount = 0;
        } else if (events.newListener !== undefined) {
            // Emit before the listener is stored so handlers observe the
            // addition; re-read the table because a handler may replace it.
            target.emit('newListener', type, listener.listener ?? listener);
            events = target._events;
        }

        const existing = events[type];
        if (existing === undefined) {
            events[type] = listener;
            target._eventsCount += 1;
        } else if (typeof existing === 'function') {
            events[type] = prepend ? [listener, existing] : [existing, listener];
        } else if (prepend) {
            existing.unshift(listener);
        } else {
            existing.push(listener);
        }
        // Node warns through `process.emitWarning` once `existing.length`
        // exceeds `_getMaxListeners(target)`; the runtime has no process
        // warnings yet, so only the listener storage and accessors match.
        return target;
    }

    function onceWrapper() {
        if (!this.fired) {
            this.target.removeListener(this.type, this.wrapFn);
            this.fired = true;
            if (arguments.length === 0) {
                return this.listener.call(this.target);
            }
            return this.listener.apply(this.target, arguments);
        }
        return undefined;
    }

    function wrapOnce(target, type, listener) {
        checkListener(listener);
        const state = { fired: false, wrapFn: undefined, target, type, listener };
        const wrapped = onceWrapper.bind(state);
        wrapped.listener = listener;
        state.wrapFn = wrapped;
        return wrapped;
    }

    function listenerCount(type, listener) {
        const events = this._events;
        if (events !== undefined) {
            const evlistener = events[type];
            if (typeof evlistener === 'function') {
                if (listener != null) {
                    return listener === evlistener || listener === evlistener.listener ? 1 : 0;
                }
                return 1;
            }
            if (evlistener !== undefined) {
                if (listener != null) {
                    let matching = 0;
                    for (let index = 0; index < evlistener.length; index += 1) {
                        if (
                            evlistener[index] === listener ||
                            evlistener[index].listener === listener
                        ) {
                            matching += 1;
                        }
                    }
                    return matching;
                }
                return evlistener.length;
            }
        }
        return 0;
    }

    function listenersOf(emitter, type, unwrap) {
        const events = emitter._events;
        if (events === undefined) {
            return [];
        }
        const evlistener = events[type];
        if (evlistener === undefined) {
            return [];
        }
        if (typeof evlistener === 'function') {
            return unwrap ? [evlistener.listener || evlistener] : [evlistener];
        }
        if (!unwrap) {
            return evlistener.slice();
        }
        return evlistener.map((entry) =>
            typeof entry.listener === 'function' ? entry.listener : entry,
        );
    }

    function emit(type, ...args) {
        let doError = type === 'error';
        const events = this._events;
        if (events !== undefined) {
            if (doError) {
                doError = events.error === undefined;
            }
        } else if (!doError) {
            return false;
        }

        if (doError) {
            const er = args.length > 0 ? args[0] : undefined;
            if (er instanceof Error) {
                throw er;
            }
            const error = new Error(`Unhandled error. (${describeErrorValue(er)})`);
            error.code = 'ERR_UNHANDLED_ERROR';
            error.context = er;
            throw error;
        }

        const handler = events[type];
        if (handler === undefined) {
            return false;
        }
        if (typeof handler === 'function') {
            handler.apply(this, args);
        } else {
            // Snapshot: listeners added while emitting run on the next emit,
            // and listeners removed while emitting still run in this one.
            const len = handler.length;
            const snapshot = handler.slice();
            for (let index = 0; index < len; index += 1) {
                snapshot[index].apply(this, args);
            }
        }
        return true;
    }

    function removeListener(type, listener) {
        checkListener(listener);
        const events = this._events;
        if (events === undefined) {
            return this;
        }
        const list = events[type];
        if (list === undefined) {
            return this;
        }
        if (list === listener || list.listener === listener) {
            this._eventsCount -= 1;
            if (this._eventsCount === 0) {
                this._events = Object.create(null);
            } else {
                delete events[type];
            }
            if (events.removeListener !== undefined) {
                this.emit('removeListener', type, list.listener || listener);
            }
        } else if (typeof list !== 'function') {
            let position = -1;
            for (let index = list.length - 1; index >= 0; index -= 1) {
                if (list[index] === listener || list[index].listener === listener) {
                    position = index;
                    break;
                }
            }
            if (position < 0) {
                return this;
            }
            if (position === 0) {
                list.shift();
            } else {
                list.splice(position, 1);
            }
            if (list.length === 1) {
                events[type] = list[0];
            }
            if (events.removeListener !== undefined) {
                this.emit('removeListener', type, listener);
            }
        }
        return this;
    }

    function removeAllListeners(type) {
        const events = this._events;
        if (events === undefined) {
            return this;
        }
        if (events.removeListener === undefined) {
            if (arguments.length === 0) {
                this._events = Object.create(null);
                this._eventsCount = 0;
            } else if (events[type] !== undefined) {
                this._eventsCount -= 1;
                if (this._eventsCount === 0) {
                    this._events = Object.create(null);
                } else {
                    delete events[type];
                }
            }
            return this;
        }
        if (arguments.length === 0) {
            for (const key of Reflect.ownKeys(events)) {
                if (key === 'removeListener') {
                    continue;
                }
                this.removeAllListeners(key);
            }
            this.removeAllListeners('removeListener');
            this._events = Object.create(null);
            this._eventsCount = 0;
            return this;
        }
        const listeners = events[type];
        if (typeof listeners === 'function') {
            this.removeListener(type, listeners);
        } else if (listeners !== undefined) {
            for (let index = listeners.length - 1; index >= 0; index -= 1) {
                this.removeListener(type, listeners[index]);
            }
        }
        return this;
    }

    function EventEmitter(opts) {
        if (this._events === undefined || this._events === Object.getPrototypeOf(this)._events) {
            this._events = Object.create(null);
            this._eventsCount = 0;
        }
        // Materialise the own property (Node keeps `_maxListeners`
        // `undefined` until `setMaxListeners` is called).
        if (this._maxListeners === undefined) {
            this._maxListeners = undefined;
        }
        if (opts !== undefined && opts !== null && opts.captureRejections) {
            // Documented boundary: async listener rejections are not captured.
        }
    }

    EventEmitter.prototype._events = undefined;
    EventEmitter.prototype._eventsCount = 0;
    EventEmitter.prototype._maxListeners = undefined;

    EventEmitter.prototype.addListener = function addListener(type, listener) {
        return insertListener(this, type, listener, false);
    };
    EventEmitter.prototype.on = EventEmitter.prototype.addListener;

    EventEmitter.prototype.prependListener = function prependListener(type, listener) {
        return insertListener(this, type, listener, true);
    };

    EventEmitter.prototype.once = function once(type, listener) {
        this.on(type, wrapOnce(this, type, listener));
        return this;
    };

    EventEmitter.prototype.prependOnceListener = function prependOnceListener(type, listener) {
        this.prependListener(type, wrapOnce(this, type, listener));
        return this;
    };

    EventEmitter.prototype.removeListener = removeListener;
    EventEmitter.prototype.off = EventEmitter.prototype.removeListener;

    EventEmitter.prototype.removeAllListeners = removeAllListeners;
    EventEmitter.prototype.emit = emit;
    EventEmitter.prototype.listenerCount = listenerCount;

    EventEmitter.prototype.listeners = function listeners(type) {
        return listenersOf(this, type, true);
    };

    EventEmitter.prototype.rawListeners = function rawListeners(type) {
        return listenersOf(this, type, false);
    };

    EventEmitter.prototype.eventNames = function eventNames() {
        return this._eventsCount > 0 ? Reflect.ownKeys(this._events) : [];
    };

    EventEmitter.prototype.setMaxListeners = function setMaxListeners(n) {
        checkNumber(n, 'setMaxListeners', 0, undefined);
        this._maxListeners = n;
        return this;
    };

    EventEmitter.prototype.getMaxListeners = function getMaxListeners() {
        return getMaxListenersFor(this);
    };

    // Static surface (documented subset of Node's).
    EventEmitter.EventEmitter = EventEmitter;

    Object.defineProperty(EventEmitter, 'defaultMaxListeners', {
        enumerable: true,
        configurable: false,
        get() {
            return defaultMaxListeners;
        },
        set(value) {
            checkNumber(value, 'defaultMaxListeners', 0, undefined);
            defaultMaxListeners = value;
        },
    });

    EventEmitter.listenerCount = function listenerCountStatic(emitter, type) {
        if (typeof emitter.listenerCount === 'function') {
            return emitter.listenerCount(type);
        }
        return listenerCount.call(emitter, type);
    };

    EventEmitter.getMaxListeners = function getMaxListenersStatic(emitter) {
        return getMaxListenersFor(emitter);
    };

    EventEmitter.setMaxListeners = function setMaxListenersStatic(
        n = defaultMaxListeners,
        ...eventTargets
    ) {
        checkNumber(n, 'setMaxListeners', 0, undefined);
        if (eventTargets.length === 0) {
            // Node documents the no-target form as setting the global default.
            defaultMaxListeners = n;
            return;
        }
        for (const target of eventTargets) {
            if (
                target === null ||
                typeof target !== 'object' ||
                typeof target.setMaxListeners !== 'function'
            ) {
                const error = new TypeError(
                    'The "eventTargets" argument must be an instance of EventEmitter or ' +
                        `EventTarget. Received ${describeReceived(target)}`,
                );
                error.code = 'ERR_INVALID_ARG_TYPE';
                throw error;
            }
            target.setMaxListeners(n);
        }
    };

    function abortError(signal) {
        const error = new Error('The operation was aborted');
        error.name = 'AbortError';
        error.code = 'ABORT_ERR';
        if (signal.reason !== undefined) {
            error.cause = signal.reason;
        }
        return error;
    }

    // Node's `events.once(emitter, name[, options])`: resolves with the array
    // of emitted arguments, rejects on a non-`error` name when `'error'` is
    // emitted, and honours `options.signal` (any object with the
    // `AbortSignal` listener surface, e.g. sinter-web's `AbortSignal`).
    async function onceHelper(emitter, name, options) {
        let signal;
        if (options !== undefined) {
            if (options === null || typeof options !== 'object') {
                throw invalidArgType('options', 'object', options);
            }
            signal = options.signal;
        }
        if (signal !== undefined) {
            if (
                signal === null ||
                typeof signal !== 'object' ||
                typeof signal.addEventListener !== 'function' ||
                typeof signal.removeEventListener !== 'function'
            ) {
                throw invalidPropertyInstance('options.signal', 'AbortSignal', signal);
            }
            if (signal.aborted) {
                throw abortError(signal);
            }
        }
        return new Promise((resolve, reject) => {
            const errorListener = (err) => {
                emitter.removeListener(name, resolver);
                if (signal !== undefined) {
                    signal.removeEventListener('abort', abortListener);
                }
                reject(err);
            };
            const resolver = (...args) => {
                if (typeof emitter.removeListener === 'function') {
                    emitter.removeListener('error', errorListener);
                }
                if (signal !== undefined) {
                    signal.removeEventListener('abort', abortListener);
                }
                resolve(args);
            };
            const abortListener = () => {
                if (signal !== undefined) {
                    signal.removeEventListener('abort', abortListener);
                }
                emitter.removeListener(name, resolver);
                emitter.removeListener('error', errorListener);
                reject(abortError(signal));
            };
            emitter.once(name, resolver);
            if (name !== 'error' && typeof emitter.once === 'function') {
                emitter.once('error', errorListener);
            }
            if (signal !== undefined) {
                signal.addEventListener('abort', abortListener);
            }
        });
    }

    const namespace = internals.createNamespace({
        default: EventEmitter,
        EventEmitter,
        once: onceHelper,
    });
    internals.register('node:events', namespace);
})();
