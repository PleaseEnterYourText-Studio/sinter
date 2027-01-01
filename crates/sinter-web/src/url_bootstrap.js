// Bootstrap for the `web` extension: WHATWG URL / URLSearchParams.
//
// The parsed URL lives on the native side (an `url::Url` resource in
// OpState); these classes hold only its rid, kept in a module-private
// WeakMap so user code cannot retarget or forge it via own properties.
// Every getter, setter and search-param operation goes through a
// synchronous op, so the `url` crate is the single parser/serializer and no
// percent-encoding rules are duplicated in JS.
//
// Component and action selectors are strings (not numeric enums) so the JS
// and Rust sides do not maintain a shared table.
(() => {
    'use strict';

    const ops = Deno.core.ops;
    const get = (rid, part) => ops.op_url_get(rid, part);
    const set = (rid, part, value) => ops.op_url_set(rid, part, value);
    const params = (rid, action, name, value, index) =>
        ops.op_url_params(
            rid,
            action,
            name,
            value,
            index === undefined ? 0 : index,
        );

    // URL instance -> { rid, searchParams }; URLSearchParams -> { rid }.
    // A URL's searchParams view shares the URL's rid so both stay views of
    // the same native state.
    const urlState = new WeakMap();
    const paramsState = new WeakMap();

    function urlRid(instance) {
        const state = urlState.get(instance);
        if (state === undefined) {
            throw new TypeError('Illegal invocation: not a URL');
        }
        return state.rid;
    }

    function paramsRid(instance) {
        const state = paramsState.get(instance);
        if (state === undefined) {
            throw new TypeError('Illegal invocation: not a URLSearchParams');
        }
        return state.rid;
    }

    // WebIDL USVString conversion, approximated with String(): lone
    // surrogates are not replaced with U+FFFD here (documented boundary).
    function usv(value) {
        if (typeof value === 'symbol') {
            throw new TypeError('cannot convert a Symbol to a string');
        }
        return String(value);
    }

    function decodeComponent(text) {
        // The native serializer escapes every literal '%', so decoding the
        // whole component as UTF-8 cannot hit a malformed escape.
        return decodeURIComponent(text.replace(/\+/g, ' '));
    }

    // One-shot snapshot of all pairs, decoded. `toString` is already the
    // canonical application/x-www-form-urlencoded serialization (with '&'
    // and '=' escaped inside names/values), so splitting it is lossless.
    function snapshot(rid) {
        const serialized = ops.op_url_params(rid, 'toString', undefined, undefined, 0);
        if (serialized === '') {
            return [];
        }
        return serialized.split('&').map((pair) => {
            const separator = pair.indexOf('=');
            if (separator === -1) {
                return [decodeComponent(pair), ''];
            }
            return [
                decodeComponent(pair.slice(0, separator)),
                decodeComponent(pair.slice(separator + 1)),
            ];
        });
    }

    class URLSearchParams {
        constructor(init) {
            if (init === undefined || init === null) {
                paramsState.set(this, { rid: ops.op_url_params_new() });
                return;
            }
            // USVString: primitives (string, number, boolean, bigint) are
            // converted; Symbol throws. `new URLSearchParams(5)` is "5=".
            if (typeof init !== 'object' && typeof init !== 'function') {
                paramsState.set(this, { rid: ops.op_url_params_new(usv(init)) });
                return;
            }
            // object: iterable -> sequence<sequence<USVString>>,
            // otherwise record<USVString, USVString>.
            const pairs = [];
            if (typeof init[Symbol.iterator] === 'function') {
                for (const entry of init) {
                    if (
                        entry === null ||
                        entry === undefined ||
                        typeof entry[Symbol.iterator] !== 'function'
                    ) {
                        throw new TypeError('URLSearchParams: an entry is not iterable');
                    }
                    const pair = Array.from(entry);
                    if (pair.length !== 2) {
                        throw new TypeError('URLSearchParams: an entry is not a pair');
                    }
                    pairs.push([usv(pair[0]), usv(pair[1])]);
                }
            } else {
                for (const key of Object.keys(init)) {
                    pairs.push([key, usv(init[key])]);
                }
            }
            // Allocate the native resource only after all conversions
            // succeeded, so a throwing constructor leaves no orphan rid.
            const rid = ops.op_url_params_new();
            paramsState.set(this, { rid });
            for (const [name, value] of pairs) {
                ops.op_url_params(rid, 'append', name, value, 0);
            }
        }

        get size() {
            return params(paramsRid(this), 'size');
        }

        append(name, value) {
            params(paramsRid(this), 'append', usv(name), usv(value));
        }

        delete(name) {
            params(paramsRid(this), 'delete', usv(name));
        }

        get(name) {
            const value = params(paramsRid(this), 'get', usv(name));
            return value === undefined ? null : value;
        }

        getAll(name) {
            const key = usv(name);
            return snapshot(paramsRid(this))
                .filter(([entryKey]) => entryKey === key)
                .map(([, value]) => value);
        }

        has(name) {
            return params(paramsRid(this), 'has', usv(name));
        }

        set(name, value) {
            params(paramsRid(this), 'set', usv(name), usv(value));
        }

        sort() {
            params(paramsRid(this), 'sort');
        }

        toString() {
            return params(paramsRid(this), 'toString');
        }

        // Iterators take a snapshot of the current pairs; the spec's live
        // iterator behaviour (reflecting concurrent mutation) is future work.
        *entries() {
            yield* snapshot(paramsRid(this));
        }

        *keys() {
            for (const [key] of snapshot(paramsRid(this))) {
                yield key;
            }
        }

        *values() {
            for (const [, value] of snapshot(paramsRid(this))) {
                yield value;
            }
        }

        forEach(callback, thisArg) {
            if (typeof callback !== 'function') {
                throw new TypeError('URLSearchParams.forEach: callback is not a function');
            }
            for (const [key, value] of snapshot(paramsRid(this))) {
                callback.call(thisArg, value, key, this);
            }
        }

        [Symbol.iterator]() {
            return this.entries();
        }
    }

    class URL {
        constructor(url, base) {
            // OpError::Type from the op maps to a JS TypeError, which is what
            // the URL constructor must throw for an invalid input/base.
            const rid = ops.op_url_parse(
                usv(url),
                base === undefined ? undefined : usv(base),
            );
            urlState.set(this, { rid, searchParams: null });
        }

        get href() { return get(urlRid(this), 'href'); }
        set href(value) { set(urlRid(this), 'href', usv(value)); }

        get protocol() { return get(urlRid(this), 'protocol'); }
        set protocol(value) { set(urlRid(this), 'protocol', usv(value)); }

        get host() { return get(urlRid(this), 'host'); }
        set host(value) { set(urlRid(this), 'host', usv(value)); }

        get hostname() { return get(urlRid(this), 'hostname'); }
        set hostname(value) { set(urlRid(this), 'hostname', usv(value)); }

        get port() { return get(urlRid(this), 'port'); }
        set port(value) { set(urlRid(this), 'port', usv(value)); }

        get pathname() { return get(urlRid(this), 'pathname'); }
        set pathname(value) { set(urlRid(this), 'pathname', usv(value)); }

        get search() { return get(urlRid(this), 'search'); }
        set search(value) { set(urlRid(this), 'search', usv(value)); }

        get hash() { return get(urlRid(this), 'hash'); }
        set hash(value) { set(urlRid(this), 'hash', usv(value)); }

        get username() { return get(urlRid(this), 'username'); }
        set username(value) { set(urlRid(this), 'username', usv(value)); }

        get password() { return get(urlRid(this), 'password'); }
        set password(value) { set(urlRid(this), 'password', usv(value)); }

        // Readonly attributes in the URL interface.
        get origin() { return get(urlRid(this), 'origin'); }

        get searchParams() {
            const state = urlState.get(this);
            if (state === undefined) {
                throw new TypeError('Illegal invocation: not a URL');
            }
            if (state.searchParams === null) {
                // Shares the URL's rid, so params mutations and url.search
                // are two views of the same native state.
                const view = Object.create(URLSearchParams.prototype);
                paramsState.set(view, { rid: state.rid });
                state.searchParams = view;
            }
            return state.searchParams;
        }

        toString() { return this.href; }
        toJSON() { return this.href; }
    }

    Object.defineProperty(URL.prototype, Symbol.toStringTag, {
        value: 'URL',
        configurable: true,
    });
    Object.defineProperty(URLSearchParams.prototype, Symbol.toStringTag, {
        value: 'URLSearchParams',
        configurable: true,
    });

    globalThis.URL = URL;
    globalThis.URLSearchParams = URLSearchParams;
})();
