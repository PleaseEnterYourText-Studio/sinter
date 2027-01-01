// Bootstrap for the `web` extension: Fetch Standard `Request`/`Response`.
//
// Pure JS on top of the URL, Headers and AbortSignal primitives installed by
// the earlier bootstrap scripts. No native resources are added here: a body is
// a single string (the bytes bridge for ArrayBuffer/TypedArray/Blob bodies is
// a separate step) and a signal is the existing AbortSignal.
//
// Documented boundaries (not bugs):
//   * the runtime has no base URL yet, so relative request URLs throw a
//     TypeError exactly like a failed absolute parse;
//   * bodies are string and URLSearchParams only — no Blob/FormData/streams;
//   * `body` is not a ReadableStream, so the body mixin exposes `text()` and
//     `json()` only (no arrayBuffer/bytes/formData);
//   * a URLSearchParams body sets the form-urlencoded content type, a string
//     body the text/plain one, both only when `content-type` is absent.
(() => {
    'use strict';

    // RFC 7230 tchar: the token production the Fetch Standard validates
    // header names and request methods against.
    const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

    const STANDARD_METHODS = new Set(['DELETE', 'GET', 'HEAD', 'OPTIONS', 'POST', 'PUT']);
    const FORBIDDEN_METHODS = new Set(['CONNECT', 'TRACE', 'TRACK']);

    // "navigate" is a valid RequestMode but not allowed in the constructor, so
    // it is deliberately absent from this set.
    const REQUEST_MODES = new Set(['cors', 'no-cors', 'same-origin']);
    const REDIRECT_MODES = new Set(['follow', 'error', 'manual']);
    const CREDENTIAL_MODES = new Set(['omit', 'same-origin', 'include']);
    const CACHE_MODES = new Set([
        'default',
        'no-store',
        'reload',
        'no-cache',
        'force-cache',
        'only-if-cached',
    ]);
    const REFERRER_POLICIES = new Set([
        '',
        'no-referrer',
        'no-referrer-when-downgrade',
        'same-origin',
        'origin',
        'strict-origin',
        'origin-when-cross-origin',
        'strict-origin-when-cross-origin',
    ]);
    const REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308]);

    // "null body status" (Fetch Standard): the Response constructor rejects a
    // non-null body for these (101 is already out of the 200..599 range).
    const NULL_BODY_STATUSES = new Set([101, 204, 205, 304]);

    // WebIDL USVString conversion, approximated with String(): lone surrogates
    // are not replaced with U+FFFD here (same boundary as url_bootstrap.js).
    function usv(value) {
        if (typeof value === 'symbol') {
            throw new TypeError('cannot convert a Symbol to a string');
        }
        return String(value);
    }

    // WebIDL dictionary conversion: undefined/null become an empty dictionary,
    // any primitive is a TypeError, any object is read as-is.
    function dictionary(value, what) {
        if (value === undefined || value === null) {
            return {};
        }
        if (typeof value !== 'object' && typeof value !== 'function') {
            throw new TypeError(what + ': init must be an object');
        }
        return value;
    }

    // WebIDL enum conversion for one dictionary member.
    function enumOption(source, name, allowed, fallback) {
        const value = source[name];
        if (value === undefined) {
            return fallback;
        }
        const text = usv(value);
        if (!allowed.has(text)) {
            throw new TypeError("invalid " + name + ": '" + text + "'");
        }
        return text;
    }

    // "normalize a method" (Fetch Standard): validate against the token
    // production, uppercase the standard methods, reject the forbidden ones
    // case-insensitively.
    function normalizeMethod(method) {
        const text = usv(method);
        if (!TOKEN.test(text)) {
            throw new TypeError("invalid request method: '" + text + "'");
        }
        const upper = text.toUpperCase();
        if (FORBIDDEN_METHODS.has(upper)) {
            throw new TypeError("forbidden request method: '" + text + "'");
        }
        return STANDARD_METHODS.has(upper) ? upper : text;
    }

    // Builds a guarded Headers instance: the guard is installed *before*
    // filling so the single append path filters forbidden names (the fetch op
    // will rely on the same guard).
    function guardedHeaders(guard, init) {
        const headers = new Headers();
        headers.__guard = guard;
        if (init === undefined || init === null) {
            return headers;
        }
        // `new Headers(init)` normalizes records and iterables the same way the
        // public constructor does; copying the raw list then preserves
        // repeated names (a `get()`-based copy would join them with ', ').
        const source = init instanceof Headers ? init : new Headers(init);
        for (const [name, value] of source.__list) {
            headers.append(name, value);
        }
        return headers;
    }

    function setDefaultContentType(headers, type) {
        if (!headers.has('content-type')) {
            headers.append('content-type', type);
        }
    }

    // "extract a body" reduced to the representations the runtime can carry
    // today. Returns `{ text, type }` — the Fetch Standard's body carries its
    // own MIME type — or null when there is no body.
    function extractBody(body) {
        if (body === undefined || body === null) {
            return null;
        }
        if (typeof body === 'string') {
            return { text: body, type: 'text/plain;charset=UTF-8' };
        }
        if (body instanceof URLSearchParams) {
            return {
                text: body.toString(),
                type: 'application/x-www-form-urlencoded;charset=UTF-8',
            };
        }
        throw new TypeError(
            'unsupported body type: only string and URLSearchParams bodies ' +
                'exist before the bytes bridge lands',
        );
    }

    // Body mixin consumption. A null body is not "disturbed": consuming it
    // resolves with the empty string and leaves bodyUsed false, matching the
    // Fetch Standard's bodyUsed getter (true only for a non-null disturbed
    // body).
    function consumeText(owner) {
        if (owner.__bodyText === null) {
            return Promise.resolve('');
        }
        if (owner.__bodyUsed) {
            return Promise.reject(
                new TypeError('Body has already been consumed'),
            );
        }
        owner.__bodyUsed = true;
        return Promise.resolve(owner.__bodyText);
    }

    function consumeJson(owner) {
        return consumeText(owner).then((text) => JSON.parse(text));
    }

    // "reason-phrase" token: HTAB, SP..VCHAR, obs-text (0x80..0xFF).
    function assertReasonPhrase(text) {
        for (let i = 0; i < text.length; i++) {
            const code = text.charCodeAt(i);
            if (
                code === 0x09 ||
                (code >= 0x20 && code <= 0x7e) ||
                (code >= 0x80 && code <= 0xff)
            ) {
                continue;
            }
            throw new TypeError('Response: invalid statusText');
        }
    }

    // Referrer: the empty string (no-referrer) or an absolute URL. The
    // "about:client" sentinel is the default and round-trips unchanged.
    function parseReferrer(value) {
        const text = usv(value);
        if (text === '' || text === 'about:client') {
            return text;
        }
        const parsed = new URL(text);
        if (parsed.protocol === 'about:' && parsed.pathname === 'client') {
            return 'about:client';
        }
        return parsed.href;
    }

    class Request {
        constructor(input, init) {
            const options = dictionary(init, 'Request');
            let base = null;
            if (input instanceof Request) {
                base = input;
                if (base.__bodyUsed) {
                    throw new TypeError(
                        'Request: the input Request body has already been used',
                    );
                }
            }

            // URL: a Request copies its already-validated URL, a URL object
            // serializes itself, anything else must parse as an absolute URL
            // (there is no base URL in this runtime yet).
            let url;
            if (base !== null) {
                url = base.__url;
            } else if (input instanceof URL) {
                url = input.href;
            } else {
                url = new URL(usv(input)).href;
            }

            let method;
            if (options.method !== undefined) {
                method = normalizeMethod(options.method);
            } else if (base !== null) {
                method = base.__method;
            } else {
                method = 'GET';
            }

            let headers;
            if (options.headers !== undefined && options.headers !== null) {
                headers = guardedHeaders('request', options.headers);
            } else if (base !== null) {
                headers = guardedHeaders('request', base.__headers);
            } else {
                headers = guardedHeaders('request', null);
            }

            let extracted = null;
            if (options.body !== undefined && options.body !== null) {
                extracted = extractBody(options.body);
            } else if (base !== null && base.__bodyText !== null) {
                // Copying a body copies its type too, so the content type is
                // re-applied below when the (possibly replaced) headers lost it.
                extracted = { text: base.__bodyText, type: base.__bodyType };
            }
            const bodyText = extracted === null ? null : extracted.text;
            const bodyType = extracted === null ? null : extracted.type;
            if (bodyText !== null && (method === 'GET' || method === 'HEAD')) {
                throw new TypeError(
                    'Request: ' + method + ' requests cannot have a body',
                );
            }
            if (bodyType !== null) {
                setDefaultContentType(headers, bodyType);
            }

            // Spec: the constructor gives the new request a *dependent* signal
            // following the supplied one (so `r.signal !== init.signal`), which
            // is exactly AbortSignal.any([source]) — including the
            // already-aborted source case, which keeps its reason.
            let signal;
            if (options.signal !== undefined && options.signal !== null) {
                if (!(options.signal instanceof AbortSignal)) {
                    throw new TypeError('Request: signal must be an AbortSignal');
                }
                signal = AbortSignal.any([options.signal]);
            } else if (base !== null) {
                signal = AbortSignal.any([base.__signal]);
            } else {
                signal = new AbortController().signal;
            }

            const mode = enumOption(
                options,
                'mode',
                REQUEST_MODES,
                base !== null ? base.__mode : 'cors',
            );
            const redirect = enumOption(
                options,
                'redirect',
                REDIRECT_MODES,
                base !== null ? base.__redirect : 'follow',
            );
            const credentials = enumOption(
                options,
                'credentials',
                CREDENTIAL_MODES,
                base !== null ? base.__credentials : 'same-origin',
            );
            const cache = enumOption(
                options,
                'cache',
                CACHE_MODES,
                base !== null ? base.__cache : 'default',
            );
            if (cache === 'only-if-cached' && mode !== 'same-origin') {
                throw new TypeError(
                    "Request: cache 'only-if-cached' requires mode 'same-origin'",
                );
            }

            let referrer;
            if (options.referrer !== undefined) {
                referrer = parseReferrer(options.referrer);
            } else if (base !== null) {
                referrer = base.__referrer;
            } else {
                referrer = 'about:client';
            }

            const referrerPolicy = enumOption(
                options,
                'referrerPolicy',
                REFERRER_POLICIES,
                base !== null ? base.__referrerPolicy : '',
            );
            const integrity =
                options.integrity !== undefined
                    ? usv(options.integrity)
                    : base !== null
                      ? base.__integrity
                      : '';
            const keepalive =
                options.keepalive !== undefined
                    ? Boolean(options.keepalive)
                    : base !== null
                      ? base.__keepalive
                      : false;

            this.__url = url;
            this.__method = method;
            this.__headers = headers;
            this.__signal = signal;
            this.__bodyText = bodyText;
            this.__bodyType = bodyType;
            this.__bodyUsed = false;
            this.__redirect = redirect;
            this.__mode = mode;
            this.__credentials = credentials;
            this.__cache = cache;
            this.__referrer = referrer;
            this.__referrerPolicy = referrerPolicy;
            this.__integrity = integrity;
            this.__keepalive = keepalive;
        }

        get url() { return this.__url; }
        get method() { return this.__method; }
        get headers() { return this.__headers; }
        get signal() { return this.__signal; }
        get redirect() { return this.__redirect; }
        get mode() { return this.__mode; }
        get credentials() { return this.__credentials; }
        get cache() { return this.__cache; }
        get referrer() { return this.__referrer; }
        get referrerPolicy() { return this.__referrerPolicy; }
        get integrity() { return this.__integrity; }
        get keepalive() { return this.__keepalive; }
        get bodyUsed() { return this.__bodyUsed; }

        text() { return consumeText(this); }
        json() { return consumeJson(this); }

        // Cloning rebuilds from this request: headers are re-filtered by the
        // request guard and the body is copied (not shared), so the copy stays
        // readable after the original is consumed.
        clone() { return new Request(this); }
    }

    class Response {
        constructor(body, init) {
            const options = dictionary(init, 'Response');
            let status = 200;
            if (options.status !== undefined) {
                status = Number(options.status);
                if (!Number.isInteger(status) || status < 200 || status > 599) {
                    throw new RangeError(
                        'Response: status must be an integer in 200..599',
                    );
                }
            }
            let statusText = '';
            if (options.statusText !== undefined) {
                statusText = usv(options.statusText);
                assertReasonPhrase(statusText);
            }
            const headers = guardedHeaders('response', options.headers);
            const extracted = extractBody(body);
            const bodyText = extracted === null ? null : extracted.text;
            const bodyType = extracted === null ? null : extracted.type;
            if (bodyText !== null && NULL_BODY_STATUSES.has(status)) {
                throw new TypeError(
                    'Response: status ' + status + ' cannot have a body',
                );
            }
            if (bodyType !== null) {
                setDefaultContentType(headers, bodyType);
            }

            this.__status = status;
            this.__statusText = statusText;
            this.__headers = headers;
            this.__bodyText = bodyText;
            this.__bodyType = bodyType;
            this.__bodyUsed = false;
            this.__type = 'default';
            this.__url = '';
            this.__redirected = false;
        }

        get status() { return this.__status; }
        get statusText() { return this.__statusText; }
        get ok() { return this.__status >= 200 && this.__status <= 299; }
        get headers() { return this.__headers; }
        get bodyUsed() { return this.__bodyUsed; }
        get type() { return this.__type; }
        get url() { return this.__url; }
        get redirected() { return this.__redirected; }

        text() { return consumeText(this); }
        json() { return consumeJson(this); }

        clone() {
            if (this.__bodyUsed) {
                throw new TypeError('Response: the body has already been used');
            }
            // Built through Object.create because a network-error response has
            // status 0, which the public constructor rightly rejects.
            const copy = Object.create(Response.prototype);
            copy.__status = this.__status;
            copy.__statusText = this.__statusText;
            copy.__headers = guardedHeaders('response', this.__headers);
            copy.__bodyText = this.__bodyText;
            copy.__bodyType = this.__bodyType;
            copy.__bodyUsed = false;
            copy.__type = this.__type;
            copy.__url = this.__url;
            copy.__redirected = this.__redirected;
            return copy;
        }

        static error() {
            const response = Object.create(Response.prototype);
            response.__status = 0;
            response.__statusText = '';
            response.__headers = guardedHeaders('response', null);
            response.__bodyText = null;
            response.__bodyType = null;
            response.__bodyUsed = false;
            response.__type = 'error';
            response.__url = '';
            response.__redirected = false;
            return response;
        }

        static redirect(url, status) {
            const code = status === undefined ? 302 : Number(status);
            if (!REDIRECT_STATUSES.has(code)) {
                throw new RangeError(
                    'Response.redirect: status must be one of 301, 302, 303, 307, 308',
                );
            }
            const target = url instanceof URL ? url.href : new URL(usv(url)).href;
            const response = new Response(null, { status: code });
            response.__headers.append('location', target);
            return response;
        }

        static json(data, init) {
            const text = JSON.stringify(data);
            if (text === undefined) {
                throw new TypeError('Response.json: value is not JSON serializable');
            }
            // Constructed without a body so the generic string-body default
            // (text/plain) is not applied ahead of the JSON content type.
            const response = new Response(null, init);
            response.__bodyText = text;
            response.__bodyType = 'application/json';
            if (!response.__headers.has('content-type')) {
                response.__headers.append('content-type', 'application/json');
            }
            return response;
        }
    }

    globalThis.Request = Request;
    globalThis.Response = Response;

    // Internal reader for the Step-2c fetch op: one place that turns a Request
    // into the plain record the native side consumes, reusing the guard-aware
    // header serialization instead of a second normalization path.
    globalThis.web.__requestForFetch = (request) => {
        if (!(request instanceof Request)) {
            throw new TypeError('web.__requestForFetch expects a Request');
        }
        return {
            url: request.__url,
            method: request.__method,
            headers: globalThis.web.__headersSorted(request.__headers),
            body: request.__bodyText,
            signal: request.__signal,
            redirect: request.__redirect,
            mode: request.__mode,
            credentials: request.__credentials,
            cache: request.__cache,
            referrer: request.__referrer,
            referrerPolicy: request.__referrerPolicy,
            integrity: request.__integrity,
            keepalive: request.__keepalive,
        };
    };
})();
