// Differential scenario for `node:events`, shared by the fixture generator and
// the Rust test:
//
//   node -e "import('node:events').then(async (ns) => { ... })"  (generator)
//
// The file evaluates to an async function receiving `(EventEmitter, once)` and
// returning a plain object of observable behaviour. `events_vectors.json` is
// `JSON.stringify` of that object produced against Node 22.22.2; the Rust test
// runs the same function against `sinter-node-lite`'s `node:events` module
// and compares the serialized result byte for byte.
(async (EventEmitter, once) => {
    'use strict';

    const log = [];
    const out = {};
    const capture = (fn) => {
        try {
            const value = fn();
            if (value === undefined) return { ok: 'undefined' };
            if (typeof value === 'function') return { ok: `function:${value.name}:${value.length}` };
            if (typeof value === 'object' && value !== null) return { ok: 'object' };
            return { ok: `${typeof value}:${String(value)}` };
        } catch (e) {
            return { err: e.name, code: e.code, message: e.message, isError: e instanceof Error };
        }
    };

    // 1. Basics: on/emit/this/returns/counts/names/own keys.
    {
        const e = new EventEmitter();
        out.basicEmitEmpty = e.emit('x');
        const seen = [];
        function handler(...args) {
            seen.push([this === e, ...args]);
        }
        out.onReturnsEmitter = e.on('x', handler) === e;
        out.emitReturn = e.emit('x', 1, 'two');
        out.seen = seen;
        out.counts = [
            e.listenerCount('x'),
            e.listenerCount('nope'),
            e.listenerCount('x', handler),
            e.listenerCount('x', () => {}),
        ];
        out.eventNames = e.eventNames();
        out.ownKeys = Object.getOwnPropertyNames(e).sort();
        const fresh = new EventEmitter();
        out.freshState = [
            fresh._eventsCount,
            fresh._maxListeners === undefined,
            Object.getPrototypeOf(fresh._events),
            fresh.getMaxListeners(),
        ];
    }

    // 2. Ordering, prepend, listener array copies.
    {
        const e = new EventEmitter();
        const order = [];
        const a = () => order.push('a');
        const b = () => order.push('b');
        const c = () => order.push('c');
        e.on('x', a);
        e.on('x', b);
        e.prependListener('x', c);
        e.emit('x');
        out.order = order.slice();
        const list = e.listeners('x');
        out.listenersIdentity = [list.length, list[0] === c, list[1] === a, list[2] === b];
        list.push(() => {});
        const raw = e.rawListeners('x');
        raw.length = 0;
        out.listenerCopies = e.listenerCount('x');
    }

    // 3. once wrappers: listener property, unwrapping, removal, zero args.
    {
        const e = new EventEmitter();
        const calls = [];
        function orig(...args) {
            calls.push([args.length, args[0], this === e]);
        }
        out.onceReturn = e.once('x', orig) === e;
        const raw = e.rawListeners('x');
        out.onceRaw = [raw.length, raw[0] !== orig, raw[0].listener === orig];
        const unwrapped = e.listeners('x');
        out.onceUnwrapped = [unwrapped.length, unwrapped[0] === orig];
        out.onceCounts = [e.listenerCount('x'), e.listenerCount('x', orig)];
        out.onceEmit = [e.emit('x', 7), e.emit('x', 8)];
        out.onceCalls = calls;
        out.onceAfter = [e.listenerCount('x'), e.eventNames()];

        const zero = new EventEmitter();
        const zeroLog = [];
        zero.once('z', function () {
            zeroLog.push(arguments.length);
        });
        zero.emit('z');
        out.onceZeroArgs = zeroLog;

        const prepended = new EventEmitter();
        const seq = [];
        prepended.on('x', () => seq.push('on'));
        prepended.prependListener('x', () => seq.push('pre'));
        prepended.prependOnceListener('x', () => seq.push('preonce'));
        prepended.once('x', () => seq.push('once'));
        prepended.emit('x');
        prepended.emit('x');
        out.prependOnceOrder = seq;
    }

    // 4. removeListener: single, array, duplicates, once by original, collapse.
    {
        const e = new EventEmitter();
        const a = () => {};
        const b = () => {};
        e.on('x', a);
        e.on('x', b);
        out.removeReturn = e.removeListener('x', a) === e;
        out.removeState = [e.listenerCount('x'), e.listeners('x')[0] === b];
        out.removeAbsent = [e.removeListener('x', a) === e, e.removeListener('nope', a) === e];

        const dup = new EventEmitter();
        const f = () => {};
        const g = () => {};
        dup.on('x', f);
        dup.on('x', g);
        dup.on('x', f);
        dup.removeListener('x', f);
        out.duplicateRemoval = dup.listeners('x').map((fn) => (fn === f ? 'f' : 'g'));

        const onceByOrig = new EventEmitter();
        const h = () => {};
        onceByOrig.once('x', h);
        out.removeOnceByOriginal = [onceByOrig.removeListener('x', h) === onceByOrig, onceByOrig.listenerCount('x')];

        const collapse = new EventEmitter();
        const k1 = () => {};
        const k2 = () => {};
        collapse.on('x', k1);
        collapse.on('x', k2);
        collapse.removeListener('x', k2);
        out.collapseToFunction = [collapse.listeners('x')[0] === k1, typeof collapse.rawListeners('x')[0]];
        out.removeWithSingleFunction = (() => {
            const single = new EventEmitter();
            const only = () => {};
            single.on('y', only);
            single.removeListener('y', only);
            return [single.eventNames(), single._eventsCount];
        })();
    }

    // 5. newListener / removeListener notifications.
    {
        const e = new EventEmitter();
        const events = [];
        e.on('newListener', (type, fn) => events.push(['new', String(type), fn.name || 'anon']));
        e.on('removeListener', (type, fn) => events.push(['remove', String(type), fn.name || 'anon']));
        function foo() {}
        e.on('x', foo);
        e.once('y', function bar() {});
        e.removeListener('x', foo);
        e.emit('y');
        e.emit('y');
        out.notifications = events;
    }

    // 6. removeAllListeners with and without a removeListener hook.
    {
        const e = new EventEmitter();
        const seen = [];
        e.on('removeListener', (type) => seen.push(type));
        e.on('a', () => {});
        e.on('a', () => {});
        e.on('b', () => {});
        e.removeAllListeners('a');
        out.removeAllNamed = [seen.slice(), e.eventNames()];

        const all = new EventEmitter();
        const seenAll = [];
        all.on('removeListener', (type) => seenAll.push(type));
        all.on('a', () => {});
        all.on('b', () => {});
        all.removeAllListeners();
        out.removeAllAll = [seenAll.slice(), all.eventNames(), all._eventsCount];

        const plain = new EventEmitter();
        plain.on('a', () => {});
        out.removeAllPlain = [
            plain.removeAllListeners('a') === plain,
            plain.eventNames(),
            plain.removeAllListeners('missing') === plain,
        ];
    }

    // 7. 'error' event semantics.
    {
        const e = new EventEmitter();
        const err = new Error('boom');
        let thrown;
        try {
            e.emit('error', err);
        } catch (caught) {
            thrown = caught === err;
        }
        out.errorThrowsSameInstance = thrown;
        out.errorUndefined = capture(() => new EventEmitter().emit('error'));
        out.errorNull = capture(() => new EventEmitter().emit('error', null));
        out.errorNumber = capture(() => new EventEmitter().emit('error', 42));
        out.errorString = capture(() => new EventEmitter().emit('error', 'oops'));
        const handled = new EventEmitter();
        const got = [];
        handled.on('error', (error) => got.push(error.message));
        out.errorHandled = [handled.emit('error', new Error('handled')), got];
        const onceErr = new EventEmitter();
        const onceGot = [];
        onceErr.once('error', (error) => onceGot.push(error.message));
        out.errorOnce = [
            onceErr.emit('error', new Error('one')),
            capture(() => onceErr.emit('error', new Error('two'))),
            onceGot,
        ];
        class MyError extends Error {
            constructor(message) {
                super(message);
                this.name = 'MyErr';
                this.code = 'EMY';
            }
        }
        let customThrown;
        try {
            new EventEmitter().emit('error', new MyError('m'));
        } catch (caught) {
            customThrown = [caught.name, caught.code, caught.message, caught instanceof MyError];
        }
        out.errorCustomInstance = customThrown;
    }

    // 8. Mutation during emit: snapshot semantics.
    {
        const e = new EventEmitter();
        const trace = [];
        const second = () => trace.push('second');
        e.on('x', () => {
            trace.push('first');
            e.on('x', () => trace.push('added'));
            e.removeListener('x', second);
        });
        e.on('x', second);
        e.emit('x');
        const firstRound = trace.slice();
        trace.length = 0;
        e.emit('x');
        out.mutateEmit = [firstRound, trace.slice()];
    }

    // 9. max listeners and validation errors.
    {
        const e = new EventEmitter();
        out.maxDefaults = [e.getMaxListeners(), e.setMaxListeners(3) === e, e.getMaxListeners()];
        e.setMaxListeners(0);
        out.maxZero = e.getMaxListeners();
        e.setMaxListeners(1.5);
        out.maxFloat = e.getMaxListeners();
        out.maxBad = [
            capture(() => e.setMaxListeners('x')),
            capture(() => e.setMaxListeners(-1)),
            capture(() => e.setMaxListeners(NaN)),
            capture(() => e.setMaxListeners(null)),
        ];
        const previous = EventEmitter.defaultMaxListeners;
        EventEmitter.defaultMaxListeners = 15;
        out.defaultMax = [EventEmitter.defaultMaxListeners, new EventEmitter().getMaxListeners(), e.getMaxListeners()];
        out.defaultBad = capture(() => {
            EventEmitter.defaultMaxListeners = -1;
        });
        EventEmitter.defaultMaxListeners = previous;
        out.defaultRestored = [EventEmitter.defaultMaxListeners, new EventEmitter().getMaxListeners()];
        const counted = new EventEmitter();
        counted.on('q', () => {});
        out.staticHelpers = [
            EventEmitter.getMaxListeners(counted),
            EventEmitter.listenerCount(counted, 'q'),
            (() => {
                const first = new EventEmitter();
                const second = new EventEmitter();
                EventEmitter.setMaxListeners(4, first, second);
                return [first.getMaxListeners(), second.getMaxListeners()];
            })(),
            capture(() => EventEmitter.setMaxListeners(-1)),
            capture(() => EventEmitter.setMaxListeners(2, {})),
        ];
        const beforeStatic = EventEmitter.defaultMaxListeners;
        EventEmitter.setMaxListeners(3);
        out.staticSetMaxListenersNoTargets = [
            EventEmitter.defaultMaxListeners,
            new EventEmitter().getMaxListeners(),
            e.getMaxListeners(),
        ];
        EventEmitter.setMaxListeners(beforeStatic);
        out.staticSetMaxListenersRestored = [
            EventEmitter.defaultMaxListeners,
            new EventEmitter().getMaxListeners(),
        ];
    }

    // 10. Listener argument validation.
    {
        const e = new EventEmitter();
        out.listenerValidation = [
            capture(() => e.on('x')),
            capture(() => e.on('x', 5)),
            capture(() => e.once('x')),
            capture(() => e.prependListener('x', 'nope')),
            capture(() => e.prependOnceListener('x')),
            capture(() => e.removeListener('x')),
            capture(() => e.removeListener('x', null)),
            capture(() => e.on('x', null)),
        ];
    }

    // 11. Event names: symbols, numbers, order.
    {
        const e = new EventEmitter();
        const sym = Symbol('s1');
        const fired = [];
        e.on(sym, () => fired.push('sym'));
        e.on(5, () => fired.push('num'));
        e.on('z', () => fired.push('z'));
        out.symbolEmit = [e.emit(sym), e.emit(5), fired.slice()];
        out.eventNameTypes = e.eventNames().map((name) => (typeof name === 'symbol' ? 'symbol' : name));
        e.removeListener(sym, e.listeners(sym)[0]);
        out.afterSymbolRemoval = e.eventNames().map((name) => (typeof name === 'symbol' ? 'symbol' : name));
        const ordered = new EventEmitter();
        ordered.on('b', () => {});
        ordered.on('a', () => {});
        ordered.on('c', () => {});
        out.eventNameOrder = ordered.eventNames();
    }

    // 12. Shape and identities.
    {
        out.identities = {
            onIsAddListener: EventEmitter.prototype.on === EventEmitter.prototype.addListener,
            offIsRemoveListener: EventEmitter.prototype.off === EventEmitter.prototype.removeListener,
            selfReference: EventEmitter.EventEmitter === EventEmitter,
            prototypeConstructor: EventEmitter.prototype.constructor === EventEmitter,
            constructorLength: EventEmitter.length,
            constructorName: EventEmitter.name,
        };
        out.methodLengths = ['on', 'once', 'prependListener', 'removeListener', 'removeAllListeners', 'listeners', 'rawListeners', 'listenerCount', 'emit', 'eventNames', 'setMaxListeners', 'getMaxListeners'].map((name) => [name, EventEmitter.prototype[name].length]);
        out.prototypeNames = Object.getOwnPropertyNames(EventEmitter.prototype).sort();
        const descriptor = Object.getOwnPropertyDescriptor(EventEmitter, 'defaultMaxListeners');
        out.defaultMaxDescriptor = [!!descriptor.get, !!descriptor.set, descriptor.enumerable, descriptor.configurable];
    }

    // 13. Subclassing and legacy EventEmitter.call(this).
    {
        class Sub extends EventEmitter {}
        const sub = new Sub();
        const got = [];
        sub.on('x', () => got.push('sub'));
        out.subclass = [sub instanceof EventEmitter, sub.emit('x'), got];
        function Legacy() {
            EventEmitter.call(this);
        }
        Legacy.prototype = Object.create(EventEmitter.prototype);
        Legacy.prototype.constructor = Legacy;
        const legacy = new Legacy();
        legacy.on('y', () => got.push('legacy'));
        out.legacyCall = [legacy instanceof EventEmitter, legacy.emit('y'), got];
    }

    // 14. events.once helper (no AbortSignal instance involved).
    {
        const results = {};
        const ready = new EventEmitter();
        const pending = once(ready, 'ready');
        ready.emit('ready', 1, 'two');
        results.resolveArgs = await pending;

        const failing = new EventEmitter();
        const pendingFail = once(failing, 'ready');
        failing.emit('error', new Error('bad'));
        results.rejectOnError = await pendingFail.then(
            () => 'resolved',
            (error) => error.message,
        );
        results.listenersAfterReject = [failing.listenerCount('ready'), failing.listenerCount('error')];

        const watchError = new EventEmitter();
        const pendingError = once(watchError, 'error');
        watchError.emit('error', new Error('expected'));
        results.errorNameResolves = (await pendingError)[0].message;

        results.badOptions = await once(new EventEmitter(), 'x', null).then(
            () => 'resolved',
            (error) => `${error.name}:${error.code}:${error.message}`,
        );
        results.badSignal = await once(new EventEmitter(), 'x', { signal: 5 }).then(
            () => 'resolved',
            (error) => `${error.name}:${error.code}:${error.message}`,
        );
        out.onceHelper = results;
    }

    return out;
})
