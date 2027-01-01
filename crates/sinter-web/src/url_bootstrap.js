// Bootstrap for the `web` extension: WHATWG URL / URLSearchParams.
//
// The parsed URL lives on the native side (an `url::Url` resource in
// OpState); these classes hold only its rid. Every getter, setter and
// search-param operation goes through a synchronous op, so the `url` crate
// is the single parser/serializer and no percent-encoding rules are
// duplicated in JS.
//
// Component and action selectors are strings (not numeric enums) so the JS
// and Rust sides do not maintain a shared table.
(() => {
    'use strict';

    const ops = Deno.core.ops;
    const get = (rid, part) => ops.op_url_get(rid, part);
    const set = (rid, part, value) => ops.op_url_set(rid, part, value);
    const params = (rid, action, name, value, index) =>
        ops.op_url_params(rid, action, name, value, index === undefined ? 0 : index);

    // WebIDL USVString conversion, approximated with String(): lone
    // surrogates are not replaced with U+FFFD here (documented boundary).
    function usv(value) {
        if (typeof value === 'symbol') {
            throw new TypeError('cannot convert a Symbol to a string');
        }
        return String(value);
    }

    class URLSearchParams {
        constructor(init) {
            if (init === undefined || init === null || typeof init === 'string') {
                this.__rid = ops.op_url_params_new(init);
                return;
            }
            this.__rid = ops.op_url_params_new();
            if (typeof init[Symbol.iterator] === 'function') {
                // sequence<sequence<USVString>>
                for (const entry of init) {
                    if (typeof entry[Symbol.iterator] !== 'function') {
                        throw new TypeError('URLSearchParams: an entry is not iterable');
                    }
                    const pair = Array.from(entry);
                    if (pair.length !== 2) {
                        throw new TypeError('URLSearchParams: an entry is not a pair');
                    }
                    this.append(pair[0], pair[1]);
                }
            } else {
                // record<USVString, USVString>
                for (const key of Object.keys(init)) {
                    this.append(key, init[key]);
                }
            }
        }

        get size() {
            return params(this.__rid, 'size');
        }

        append(name, value) {
            params(this.__rid, 'append', usv(name), usv(value));
        }

        delete(name) {
            params(this.__rid, 'delete', usv(name));
        }

        get(name) {
            const value = params(this.__rid, 'get', usv(name));
            return value === undefined ? null : value;
        }

        getAll(name) {
            const key = usv(name);
            const result = [];
            const count = params(this.__rid, 'size');
            for (let i = 0; i < count; i++) {
                if (params(this.__rid, 'key', undefined, undefined, i) === key) {
                    result.push(params(this.__rid, 'value', undefined, undefined, i));
                }
            }
            return result;
        }

        has(name) {
            return params(this.__rid, 'has', usv(name));
        }

        set(name, value) {
            params(this.__rid, 'set', usv(name), usv(value));
        }

        sort() {
            params(this.__rid, 'sort');
        }

        toString() {
            return params(this.__rid, 'toString');
        }

        // Iterators take a snapshot of the current pairs; the spec's live
        // iterator behaviour (reflecting concurrent mutation) is future work.
        *entries() {
            const count = params(this.__rid, 'size');
            for (let i = 0; i < count; i++) {
                yield [
                    params(this.__rid, 'key', undefined, undefined, i),
                    params(this.__rid, 'value', undefined, undefined, i),
                ];
            }
        }

        *keys() {
            for (const [key] of this.entries()) {
                yield key;
            }
        }

        *values() {
            for (const [, value] of this.entries()) {
                yield value;
            }
        }

        forEach(callback, thisArg) {
            if (typeof callback !== 'function') {
                throw new TypeError('URLSearchParams.forEach: callback is not a function');
            }
            for (const [key, value] of this.entries()) {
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
            this.__rid = ops.op_url_parse(
                usv(url),
                base === undefined ? undefined : usv(base),
            );
            this.__searchParams = null;
        }

        get href() { return get(this.__rid, 'href'); }
        set href(value) { set(this.__rid, 'href', usv(value)); }

        get protocol() { return get(this.__rid, 'protocol'); }
        set protocol(value) { set(this.__rid, 'protocol', usv(value)); }

        get host() { return get(this.__rid, 'host'); }
        set host(value) { set(this.__rid, 'host', usv(value)); }

        get hostname() { return get(this.__rid, 'hostname'); }
        set hostname(value) { set(this.__rid, 'hostname', usv(value)); }

        get port() { return get(this.__rid, 'port'); }
        set port(value) { set(this.__rid, 'port', usv(value)); }

        get pathname() { return get(this.__rid, 'pathname'); }
        set pathname(value) { set(this.__rid, 'pathname', usv(value)); }

        get search() { return get(this.__rid, 'search'); }
        set search(value) { set(this.__rid, 'search', usv(value)); }

        get hash() { return get(this.__rid, 'hash'); }
        set hash(value) { set(this.__rid, 'hash', usv(value)); }

        get username() { return get(this.__rid, 'username'); }
        set username(value) { set(this.__rid, 'username', usv(value)); }

        get password() { return get(this.__rid, 'password'); }
        set password(value) { set(this.__rid, 'password', usv(value)); }

        // Readonly attributes in the URL interface.
        get origin() { return get(this.__rid, 'origin'); }

        get searchParams() {
            if (this.__searchParams === null) {
                // Shares the URL's rid, so params mutations and url.search
                // are two views of the same native state.
                const view = Object.create(URLSearchParams.prototype);
                view.__rid = this.__rid;
                this.__searchParams = view;
            }
            return this.__searchParams;
        }

        toString() { return this.href; }
        toJSON() { return this.href; }
    }

    globalThis.URL = URL;
    globalThis.URLSearchParams = URLSearchParams;
})();
