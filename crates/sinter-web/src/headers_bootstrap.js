// Bootstrap for the `web` extension: WHATWG Headers (Fetch Standard).
//
// Pure JS: a header list is an array of lower-cased [name, value] pairs,
// exactly the model the Fetch Standard operates on. No native resources are
// involved, so there is no rid to reclaim here. The `web` namespace is
// extended (not replaced) with an internal reader for the future fetch op.
(() => {
    'use strict';

    // RFC 7230 tchar, which the Fetch Standard uses for header names.
    const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
    const HTTP_WHITESPACE = /^[\t\n\r ]+|[\t\n\r ]+$/g;

    // Forbidden request-header names (Fetch Standard). The 2c fetch path
    // will use the `request` guard; Headers created directly use `none`.
    const FORBIDDEN_REQUEST_HEADERS = new Set([
        'accept-charset', 'accept-encoding',
        'access-control-request-headers', 'access-control-request-method',
        'connection', 'content-length', 'cookie', 'cookie2', 'date', 'dnt',
        'expect', 'host', 'keep-alive', 'origin', 'referer', 'set-cookie',
        'te', 'trailer', 'transfer-encoding', 'upgrade', 'via',
    ]);

    function usv(value) {
        if (typeof value === 'symbol') {
            throw new TypeError('cannot convert a Symbol to a string');
        }
        return String(value);
    }

    function normalizeName(name) {
        const text = usv(name);
        // ByteString: every code unit must fit in a byte, and only tchars.
        for (const char of text) {
            const code = char.charCodeAt(0);
            if (code > 0xff || !TOKEN.test(char)) {
                throw new TypeError('Headers: invalid header name');
            }
        }
        return text.toLowerCase();
    }

    function normalizeValue(value) {
        const text = usv(value).replace(HTTP_WHITESPACE, '');
        for (const char of text) {
            const code = char.charCodeAt(0);
            if (code > 0xff || code === 0x00 || code === 0x0a || code === 0x0d) {
                throw new TypeError('Headers: invalid header value');
            }
        }
        return text;
    }

    function guardAllows(guard, name) {
        if (guard === 'immutable') {
            return false;
        }
        if (guard === 'request' &&
            (FORBIDDEN_REQUEST_HEADERS.has(name) ||
                name.startsWith('proxy-') || name.startsWith('sec-'))) {
            return false;
        }
        // Forbidden response-header names.
        if (guard === 'response' &&
            (name === 'set-cookie' || name === 'set-cookie2')) {
            return false;
        }
        return true;
    }

    // "sort and combine" from the Fetch Standard: names ascending, values
    // joined with ', '. Iterators and forEach expose exactly this order.
    function sortedAndCombined(headers) {
        const combined = new Map();
        for (const [name, value] of headers.__list) {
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

    class Headers {
        constructor(init) {
            this.__list = [];
            this.__guard = 'none';
            if (init === undefined || init === null) {
                return;
            }
            if (typeof init[Symbol.iterator] === 'function') {
                // sequence<sequence<ByteString>>
                for (const entry of init) {
                    if (typeof entry[Symbol.iterator] !== 'function') {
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
            const normalizedName = normalizeName(name);
            const normalizedValue = normalizeValue(value);
            if (!guardAllows(this.__guard, normalizedName)) {
                return;
            }
            this.__list.push([normalizedName, normalizedValue]);
        }

        set(name, value) {
            const normalizedName = normalizeName(name);
            const normalizedValue = normalizeValue(value);
            if (!guardAllows(this.__guard, normalizedName)) {
                return;
            }
            // Replace the first matching pair and drop the rest, keeping
            // the first occurrence's position (Fetch "set" semantics).
            const updated = [];
            let seen = false;
            for (const [key, existing] of this.__list) {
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
            this.__list = updated;
        }

        get(name) {
            const normalizedName = normalizeName(name);
            const values = [];
            for (const [key, value] of this.__list) {
                if (key === normalizedName) {
                    values.push(value);
                }
            }
            return values.length === 0 ? null : values.join(', ');
        }

        getSetCookie() {
            return this.__list
                .filter(([key]) => key === 'set-cookie')
                .map(([, value]) => value);
        }

        has(name) {
            const normalizedName = normalizeName(name);
            return this.__list.some(([key]) => key === normalizedName);
        }

        delete(name) {
            const normalizedName = normalizeName(name);
            if (!guardAllows(this.__guard, normalizedName)) {
                return;
            }
            this.__list = this.__list.filter(([key]) => key !== normalizedName);
        }

        forEach(callback, thisArg) {
            if (typeof callback !== 'function') {
                throw new TypeError('Headers.forEach: callback is not a function');
            }
            for (const [name, value] of sortedAndCombined(this)) {
                callback.call(thisArg, value, name, this);
            }
        }

        *entries() {
            for (const entry of sortedAndCombined(this)) {
                yield entry;
            }
        }

        *keys() {
            for (const [name] of sortedAndCombined(this)) {
                yield name;
            }
        }

        *values() {
            for (const [, value] of sortedAndCombined(this)) {
                yield value;
            }
        }

        [Symbol.iterator]() {
            return this.entries();
        }
    }

    globalThis.Headers = Headers;
    // abort_bootstrap.js installs `web` first; extend it so the Step 2c
    // fetch op can read a guard-aware, sorted header list without a second
    // hand-maintained normalization path.
    globalThis.web.__headersSorted = (headers) => {
        if (!(headers instanceof Headers)) {
            throw new TypeError('web.__headersSorted expects a Headers instance');
        }
        return sortedAndCombined(headers);
    };
})();
