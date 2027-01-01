// Bootstrap for the `web` extension: WHATWG Headers (Fetch Standard).
//
// Pure JS: a header list is an array of lower-cased [name, value] pairs,
// exactly the model the Fetch Standard operates on. No native resources are
// involved, so there is no rid to reclaim here. The header list and guard
// live in a module-private WeakMap; user code can only change them through
// the guarded public methods (immutable headers throw TypeError, forbidden
// request headers and no-CORS-safelisted headers are dropped).
(() => {
    'use strict';

    const INTERNAL_KEY = Symbol.for('sinter.web.internal');
    const internals = globalThis[INTERNAL_KEY] ?? (globalThis[INTERNAL_KEY] = {});

    // RFC 7230 tchar, which the Fetch Standard uses for header names.
    const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
    const HTTP_WHITESPACE = /^[\t\n\r ]+|[\t\n\r ]+$/g;

    // Forbidden request-header names (Fetch Standard).
    const FORBIDDEN_REQUEST_HEADERS = new Set([
        'accept-charset', 'accept-encoding',
        'access-control-request-headers', 'access-control-request-method',
        'connection', 'content-length', 'cookie', 'cookie2', 'date', 'dnt',
        'expect', 'host', 'keep-alive', 'origin', 'referer', 'set-cookie',
        'te', 'trailer', 'transfer-encoding', 'upgrade', 'via',
    ]);

    // no-CORS-safelisted request-header names and the privileged name that
    // unprivileged code cannot set in no-cors mode (Fetch Standard).
    const NO_CORS_SAFELISTED_NAMES = new Set([
        'accept',
        'accept-language',
        'content-language',
        'content-type',
    ]);
    const PRIVILEGED_NO_CORS_NAMES = new Set(['range']);

    // accept-language / content-language value bytes.
    const LANGUAGE_VALUE = /^[0-9A-Za-z *,\-.;=]*$/;
    const RANGE_VALUE = /^bytes=\d+-\d*$/;

    /** Headers instance -> { list: Array<[string, string]>, guard: string }. */
    const headerState = new WeakMap();

    function stateOf(headers) {
        const state = headerState.get(headers);
        if (state === undefined) {
            throw new TypeError('Illegal invocation: not a Headers instance');
        }
        return state;
    }

    function usv(value) {
        if (typeof value === 'symbol') {
            throw new TypeError('cannot convert a Symbol to a string');
        }
        return String(value);
    }

    function normalizeName(name) {
        const text = usv(name);
        // ByteString: every code unit must fit in a byte, and only tchars.
        // TOKEN only matches ASCII tchars, so code units > 0xFF fail too.
        if (!TOKEN.test(text)) {
            throw new TypeError('Headers: invalid header name');
        }
        return text.toLowerCase();
    }

    function normalizeValue(value) {
        const text = usv(value).replace(HTTP_WHITESPACE, '');
        for (let i = 0; i < text.length; i += 1) {
            const code = text.charCodeAt(i);
            if (code > 0xff || code === 0x00 || code === 0x0a || code === 0x0d) {
                throw new TypeError('Headers: invalid header value');
            }
        }
        return text;
    }

    function isCorsUnsafeByte(code) {
        return (
            (code < 0x20 && code !== 0x09) ||
            code === 0x22 || // "
            code === 0x28 || // (
            code === 0x29 || // )
            code === 0x3a || // :
            code === 0x3c || // <
            code === 0x3e || // >
            code === 0x3f || // ?
            code === 0x40 || // @
            code === 0x5b || // [
            code === 0x5c || // \
            code === 0x5d || // ]
            code === 0x7b || // {
            code === 0x7d || // }
            code === 0x7f
        );
    }

    function hasUnsafeByte(text) {
        for (let i = 0; i < text.length; i += 1) {
            if (isCorsUnsafeByte(text.charCodeAt(i))) {
                return true;
            }
        }
        return false;
    }

    // "A header (name, value) is a CORS-safelisted request-header"
    // (Fetch Standard). `name` is already byte-lowercased.
    function isCorsSafelistedRequestHeader(name, value) {
        if (value.length > 128) {
            return false;
        }
        switch (name) {
            case 'accept':
                return !hasUnsafeByte(value);
            case 'accept-language':
            case 'content-language':
                return LANGUAGE_VALUE.test(value);
            case 'content-type': {
                if (hasUnsafeByte(value)) {
                    return false;
                }
                // MIME essence check (the simplified parser boundary: the
                // parameters after ';' do not affect the essence).
                const essence = value.split(';', 1)[0].trim().toLowerCase();
                return (
                    essence === 'application/x-www-form-urlencoded' ||
                    essence === 'multipart/form-data' ||
                    essence === 'text/plain'
                );
            }
            case 'range':
                return RANGE_VALUE.test(value);
            default:
                return false;
        }
    }

    function isNoCorsSafelistedRequestHeader(name, value) {
        return (
            NO_CORS_SAFELISTED_NAMES.has(name) &&
            isCorsSafelistedRequestHeader(name, value)
        );
    }

    function isForbiddenRequestHeader(name) {
        return (
            FORBIDDEN_REQUEST_HEADERS.has(name) ||
            name.startsWith('proxy-') ||
            name.startsWith('sec-')
        );
    }

    // "Validating (name, value) for headers": throws for immutable, returns
    // false when the guard silently drops the header.
    function validateForGuard(guard, name) {
        if (guard === 'immutable') {
            throw new TypeError('Headers: cannot modify immutable headers');
        }
        if (guard === 'request' && isForbiddenRequestHeader(name)) {
            return false;
        }
        // Forbidden response-header names.
        if (guard === 'response' && (name === 'set-cookie' || name === 'set-cookie2')) {
            return false;
        }
        return true;
    }

    function getCombined(state, name) {
        let combined = null;
        for (const [key, value] of state.list) {
            if (key === name) {
                combined = combined === null ? value : combined + ', ' + value;
            }
        }
        return combined;
    }

    // "sort and combine" from the Fetch Standard: names ascending, values
    // joined with ', '. Iterators and forEach expose exactly this order.
    function sortedAndCombined(state) {
        const combined = new Map();
        for (const [name, value] of state.list) {
            if (combined.has(name)) {
                combined.set(name, combined.get(name) + ', ' + value);
            } else {
                combined.set(name, value);
            }
        }
        return [...combined.entries()].sort((a, b) =>
            a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0,
        );
    }

    function removePrivileged(state) {
        if (state.list.some(([name]) => PRIVILEGED_NO_CORS_NAMES.has(name))) {
            state.list = state.list.filter(
                ([name]) => !PRIVILEGED_NO_CORS_NAMES.has(name),
            );
        }
    }

    class Headers {
        constructor(init) {
            headerState.set(this, { list: [], guard: 'none' });
            if (init === undefined) {
                return;
            }
            if (init === null || (typeof init !== 'object' && typeof init !== 'function')) {
                throw new TypeError(
                    'Headers: init must be an object or an iterable of pairs',
                );
            }
            if (typeof init[Symbol.iterator] === 'function') {
                // sequence<sequence<ByteString>>
                for (const entry of init) {
                    if (
                        entry === null ||
                        entry === undefined ||
                        typeof entry[Symbol.iterator] !== 'function'
                    ) {
                        throw new TypeError('Headers: an entry is not iterable');
                    }
                    const pair = Array.from(entry);
                    if (pair.length !== 2) {
                        throw new TypeError('Headers: an entry is not a pair');
                    }
                    this.append(pair[0], pair[1]);
                }
            } else {
                // record<ByteString, ByteString>
                for (const key of Object.keys(init)) {
                    this.append(key, init[key]);
                }
            }
        }

        append(name, value) {
            const state = stateOf(this);
            const normalizedName = normalizeName(name);
            const normalizedValue = normalizeValue(value);
            if (!validateForGuard(state.guard, normalizedName)) {
                return;
            }
            if (state.guard === 'request-no-cors') {
                const existing = getCombined(state, normalizedName);
                const combined = existing === null
                    ? normalizedValue
                    : existing + ', ' + normalizedValue;
                if (!isNoCorsSafelistedRequestHeader(normalizedName, combined)) {
                    return;
                }
            }
            state.list.push([normalizedName, normalizedValue]);
            if (state.guard === 'request-no-cors') {
                removePrivileged(state);
            }
        }

        set(name, value) {
            const state = stateOf(this);
            const normalizedName = normalizeName(name);
            const normalizedValue = normalizeValue(value);
            if (!validateForGuard(state.guard, normalizedName)) {
                return;
            }
            if (
                state.guard === 'request-no-cors' &&
                !isNoCorsSafelistedRequestHeader(normalizedName, normalizedValue)
            ) {
                return;
            }
            // Replace the first matching pair and drop the rest, keeping
            // the first occurrence's position (Fetch "set" semantics).
            const updated = [];
            let seen = false;
            for (const [key, existing] of state.list) {
                if (key === normalizedName) {
                    if (!seen) {
                        seen = true;
                        updated.push([normalizedName, normalizedValue]);
                    }
                } else {
                    updated.push([key, existing]);
                }
            }
            if (!seen) {
                updated.push([normalizedName, normalizedValue]);
            }
            state.list = updated;
            if (state.guard === 'request-no-cors') {
                removePrivileged(state);
            }
        }

        get(name) {
            const state = stateOf(this);
            const normalizedName = normalizeName(name);
            const combined = getCombined(state, normalizedName);
            return combined === null ? null : combined;
        }

        getSetCookie() {
            return stateOf(this).list
                .filter(([key]) => key === 'set-cookie')
                .map(([, value]) => value);
        }

        has(name) {
            const state = stateOf(this);
            const normalizedName = normalizeName(name);
            return state.list.some(([key]) => key === normalizedName);
        }

        delete(name) {
            const state = stateOf(this);
            const normalizedName = normalizeName(name);
            if (!validateForGuard(state.guard, normalizedName)) {
                return;
            }
            if (
                state.guard === 'request-no-cors' &&
                !NO_CORS_SAFELISTED_NAMES.has(normalizedName) &&
                !PRIVILEGED_NO_CORS_NAMES.has(normalizedName)
            ) {
                return;
            }
            if (!state.list.some(([key]) => key === normalizedName)) {
                return;
            }
            state.list = state.list.filter(([key]) => key !== normalizedName);
            if (state.guard === 'request-no-cors') {
                removePrivileged(state);
            }
        }

        forEach(callback, thisArg) {
            if (typeof callback !== 'function') {
                throw new TypeError('Headers.forEach: callback is not a function');
            }
            for (const [name, value] of sortedAndCombined(stateOf(this))) {
                callback.call(thisArg, value, name, this);
            }
        }

        *entries() {
            yield* sortedAndCombined(stateOf(this));
        }

        *keys() {
            for (const [name] of sortedAndCombined(stateOf(this))) {
                yield name;
            }
        }

        *values() {
            for (const [, value] of sortedAndCombined(stateOf(this))) {
                yield value;
            }
        }

        [Symbol.iterator]() {
            return this.entries();
        }
    }

    Object.defineProperty(Headers.prototype, Symbol.toStringTag, {
        value: 'Headers',
        configurable: true,
    });

    globalThis.Headers = Headers;

    // Internal capabilities shared with request_bootstrap.js. None of these
    // are reachable as own properties on a Headers instance.
    internals.createHeaders = (guard) => {
        const headers = Object.create(Headers.prototype);
        headerState.set(headers, { list: [], guard });
        return headers;
    };
    internals.setGuard = (headers, guard) => {
        stateOf(headers).guard = guard;
    };
    internals.guardOf = (headers) => stateOf(headers).guard;
    internals.listOf = (headers) => stateOf(headers).list;
    internals.appendRaw = (headers, name, value) => {
        stateOf(headers).list.push([name, value]);
    };
    internals.copyHeaders = (guard, source) => {
        const headers = internals.createHeaders(guard);
        for (const [name, value] of stateOf(source).list) {
            stateOf(headers).list.push([name, value]);
        }
        return headers;
    };
    // Copies `init` (a Headers instance or a HeadersInit value) into
    // `headers` through the target's guard-aware append.
    internals.headersSorted = (headers) => sortedAndCombined(stateOf(headers));
    internals.fillGuarded = (headers, init) => {
        const source =
            init instanceof Headers
                ? stateOf(init).list
                : stateOf(new Headers(init)).list;
        for (const [name, value] of source) {
            headers.append(name, value);
        }
    };

    // Step 2c fetch op helper: guard-aware sorted/combined view of a Headers.
    globalThis.web.__headersSorted = (headers) => {
        if (!(headers instanceof Headers)) {
            throw new TypeError('web.__headersSorted expects a Headers instance');
        }
        return sortedAndCombined(stateOf(headers));
    };
})();
