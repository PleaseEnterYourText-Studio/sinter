// Bootstrap for the `web` extension: Fetch Standard `Request`/`Response`.
//
// Pure JS on top of the URL, Headers, AbortSignal and ReadableStream
// primitives installed by the earlier bootstrap scripts. Bodies are either
// private in-memory byte arrays (`Uint8Array`; string/URLSearchParams are
// UTF-8 encoded on extraction, ArrayBuffer/TypedArray/DataView inputs are
// copied) or `ReadableStream` objects:
//
//   * `extractBody` accepts string, URLSearchParams, ArrayBuffer,
//     ArrayBufferView and `ReadableStream` (byte streams are rejected by the
//     stream implementation itself);
//   * `body` returns the body's `ReadableStream` (a byte body builds one
//     lazily on first access); `bodyUsed` follows the stream's disturbed
//     flag, so reading or cancelling through the stream marks the body used
//     exactly like the `text()`/`json()`/`arrayBuffer()`/`bytes()` mixin;
//   * network responses created by `fetch` get their streaming body from
//     `fetch_bootstrap.js`; the whole-buffer consumers read the stream to
//     completion and require every chunk to be a `Uint8Array`;
//   * `clone()` copies byte bodies and tees stream bodies, so both copies
//     stay independently readable.
//
// Object state lives in module-private WeakMaps; user code cannot forge or
// tamper with the guards, headers or body through own properties.
//
// Documented boundaries (not bugs):
//   * the runtime has no base URL yet, so relative request URLs throw a
//     TypeError exactly like a failed absolute parse;
//   * no `Blob`/`FormData` bodies; a `ReadableStream` request body needs
//     `duplex: 'half'` and is buffered in memory before it crosses the
//     native op boundary (no chunked upload);
//   * a URLSearchParams body sets the form-urlencoded content type, a string
//     body the text/plain one, both only when `content-type` is absent;
//     byte and stream bodies carry no automatic content type.
(() => {
    'use strict';

    const INTERNAL_KEY = Symbol.for('sinter.web.internal');
    const internals = globalThis[INTERNAL_KEY] ?? (globalThis[INTERNAL_KEY] = {});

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

    const requestState = new WeakMap();
    const responseState = new WeakMap();

    function requestStateOf(request) {
        const state = requestState.get(request);
        if (state === undefined) {
            throw new TypeError('Illegal invocation: not a Request');
        }
        return state;
    }

    function responseStateOf(response) {
        const state = responseState.get(response);
        if (state === undefined) {
            throw new TypeError('Illegal invocation: not a Response');
        }
        return state;
    }

    // WebIDL USVString conversion, approximated with String(): lone surrogates
    // are not replaced with U+FFFD here (same boundary as url_bootstrap.js).
    function usv(value) {
        if (typeof value === 'symbol') {
            throw new TypeError('cannot convert a Symbol to a string');
        }
        return String(value);
    }

    // WHATWG UTF-8 encode: unpaired surrogates become U+FFFD (BodyInit strings
    // are USVStrings, so the replacement happens at the body boundary).
    function encodeUtf8(text) {
        const bytes = [];
        for (let index = 0; index < text.length; index += 1) {
            let code = text.charCodeAt(index);
            if (code >= 0xd800 && code <= 0xdbff && index + 1 < text.length) {
                const next = text.charCodeAt(index + 1);
                if (next >= 0xdc00 && next <= 0xdfff) {
                    code = 0x10000 + ((code - 0xd800) << 10) + (next - 0xdc00);
                    index += 1;
                }
            }
            if (code >= 0xd800 && code <= 0xdfff) {
                code = 0xfffd;
            }
            if (code < 0x80) {
                bytes.push(code);
            } else if (code < 0x800) {
                bytes.push(0xc0 | (code >> 6), 0x80 | (code & 0x3f));
            } else if (code < 0x10000) {
                bytes.push(
                    0xe0 | (code >> 12),
                    0x80 | ((code >> 6) & 0x3f),
                    0x80 | (code & 0x3f),
                );
            } else {
                bytes.push(
                    0xf0 | (code >> 18),
                    0x80 | ((code >> 12) & 0x3f),
                    0x80 | ((code >> 6) & 0x3f),
                    0x80 | (code & 0x3f),
                );
            }
        }
        return Uint8Array.from(bytes);
    }

    // WHATWG UTF-8 decode with U+FFFD replacement for malformed sequences.
    // An invalid byte is not consumed: it is reprocessed on its own, so a
    // bad lead byte followed by ASCII yields one replacement then the ASCII.
    function decodeUtf8(bytes) {
        let result = '';
        let chunk = [];
        function flush() {
            if (chunk.length > 0) {
                result += String.fromCharCode.apply(null, chunk);
                chunk = [];
            }
        }
        function emit(codePoint) {
            if (codePoint > 0xffff) {
                const value = codePoint - 0x10000;
                chunk.push(0xd800 + (value >> 10), 0xdc00 + (value & 0x3ff));
            } else {
                chunk.push(codePoint);
            }
            if (chunk.length >= 8192) {
                flush();
            }
        }
        let index = 0;
        while (index < bytes.length) {
            const lead = bytes[index];
            if (lead < 0x80) {
                emit(lead);
                index += 1;
                continue;
            }
            let needed;
            let codePoint;
            let lower = 0x80;
            let upper = 0xbf;
            if (lead >= 0xc2 && lead <= 0xdf) {
                needed = 1;
                codePoint = lead & 0x1f;
            } else if (lead >= 0xe0 && lead <= 0xef) {
                needed = 2;
                codePoint = lead & 0x0f;
                if (lead === 0xe0) {
                    lower = 0xa0;
                } else if (lead === 0xed) {
                    upper = 0x9f;
                }
            } else if (lead >= 0xf0 && lead <= 0xf4) {
                needed = 3;
                codePoint = lead & 0x07;
                if (lead === 0xf0) {
                    lower = 0x90;
                } else if (lead === 0xf4) {
                    upper = 0x8f;
                }
            } else {
                emit(0xfffd);
                index += 1;
                continue;
            }
            let cursor = index + 1;
            let valid = true;
            for (let seen = 0; seen < needed; seen += 1) {
                const byte = cursor < bytes.length ? bytes[cursor] : -1;
                const low = seen === 0 ? lower : 0x80;
                const high = seen === 0 ? upper : 0xbf;
                if (byte < low || byte > high) {
                    valid = false;
                    break;
                }
                codePoint = (codePoint << 6) | (byte & 0x3f);
                cursor += 1;
            }
            if (!valid) {
                emit(0xfffd);
                // Reprocess the offending byte (or stop at EOF).
                index = cursor;
                continue;
            }
            emit(codePoint);
            index = cursor;
        }
        flush();
        return result;
    }

    // Latin-1 wire string for body bytes: each char code 0..255 is one byte.
    // Op arguments are strings until the synchronous bytes bridge (gap #3)
    // lands; the native fetch op decodes one char back to one byte.
    function bytesToWire(bytes) {
        let out = '';
        const chunk = 0x8000;
        for (let offset = 0; offset < bytes.length; offset += chunk) {
            out += String.fromCharCode.apply(
                null,
                bytes.subarray(offset, offset + chunk),
            );
        }
        return out;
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

    // WebIDL enum conversion for one already-read dictionary member.
    function enumValue(name, value, allowed) {
        if (value === undefined) {
            return undefined;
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

    // Copies an init value (Headers or HeadersInit) into a fresh guarded
    // Headers instance. A Headers instance is copied from its header list so
    // repeated names survive; anything else goes through the public Headers
    // constructor for normalization/validation.
    function guardedHeaders(guard, init) {
        const headers = internals.createHeaders(guard);
        internals.fillGuarded(headers, init);
        return headers;
    }

    function setDefaultContentType(headers, type) {
        if (!headers.has('content-type')) {
            headers.append('content-type', type);
        }
    }

    // "extract a body" for the representations the runtime can carry.
    // Returns `{ bytes, stream, type }` — the Fetch Standard's body carries
    // its own MIME type — or null when there is no body. Byte sources are
    // copied so a caller mutating its buffer cannot change the extracted
    // body afterwards; a ReadableStream is adopted as-is (it must be
    // unlocked and undisturbed, checked by the caller/user through
    // bodyIsUsed/locked before extraction where relevant).
    function extractBody(body) {
        if (body === undefined || body === null) {
            return null;
        }
        if (body instanceof ReadableStream) {
            if (internals.readableStreamLocked(body)) {
                throw new TypeError('body: ReadableStream is locked');
            }
            if (internals.readableStreamDisturbed(body)) {
                throw new TypeError('body: ReadableStream is disturbed');
            }
            return { bytes: null, stream: body, type: null };
        }
        if (typeof body === 'string') {
            return {
                bytes: encodeUtf8(body),
                stream: null,
                type: 'text/plain;charset=UTF-8',
            };
        }
        if (body instanceof URLSearchParams) {
            return {
                bytes: encodeUtf8(body.toString()),
                stream: null,
                type: 'application/x-www-form-urlencoded;charset=UTF-8',
            };
        }
        if (body instanceof ArrayBuffer) {
            return { bytes: new Uint8Array(body.slice(0)), stream: null, type: null };
        }
        if (ArrayBuffer.isView(body)) {
            const view = new Uint8Array(
                body.buffer,
                body.byteOffset,
                body.byteLength,
            );
            return { bytes: new Uint8Array(view), stream: null, type: null };
        }
        throw new TypeError(
            'unsupported body type: string, URLSearchParams, ArrayBuffer, ' +
                'TypedArray/DataView or ReadableStream (no Blob/FormData)',
        );
    }

    // Whether a body counts as used: either the mixin consumed it, or its
    // stream was disturbed (read from or cancelled) through a reader.
    function bodyIsUsed(state) {
        if (state.bodyUsed) {
            return true;
        }
        return (
            state.bodyStream !== null &&
            internals.readableStreamDisturbed(state.bodyStream)
        );
    }

    // Reads a ReadableStream to completion into one Uint8Array. Rejects
    // with a TypeError when a chunk is not a Uint8Array, or with the stream's
    // stored error. An optional AbortSignal cancels the stream with the
    // signal's reason when it aborts.
    function readAllBytes(stream, signal) {
        let reader;
        try {
            reader = stream.getReader();
        } catch (error) {
            return Promise.reject(error);
        }
        if (signal !== undefined && signal.aborted) {
            try {
                reader.releaseLock();
            } catch (error) {
                // ignore
            }
            return Promise.reject(signal.reason);
        }
        const chunks = [];
        let total = 0;
        let abortHook = null;
        function cleanup() {
            if (abortHook !== null) {
                signal.removeEventListener('abort', abortHook);
                abortHook = null;
            }
            try {
                reader.releaseLock();
            } catch (error) {
                // ignore
            }
        }
        if (signal !== undefined) {
            abortHook = () => {
                reader.cancel(signal.reason).then(
                    () => {},
                    () => {},
                );
            };
            signal.addEventListener('abort', abortHook, { once: true });
        }
        function step() {
            return reader.read().then((result) => {
                if (signal !== undefined && signal.aborted) {
                    throw signal.reason;
                }
                if (result.done) {
                    cleanup();
                    const out = new Uint8Array(total);
                    let offset = 0;
                    for (const chunk of chunks) {
                        for (let i = 0; i < chunk.byteLength; i += 1) {
                            out[offset + i] = chunk[i];
                        }
                        offset += chunk.byteLength;
                    }
                    return out;
                }
                const chunk = result.value;
                if (!(chunk instanceof Uint8Array)) {
                    try {
                        reader.cancel();
                    } catch (error) {
                        // ignore
                    }
                    throw new TypeError('Received non-Uint8Array chunk');
                }
                chunks.push(chunk);
                total += chunk.byteLength;
                return step();
            });
        }
        return step().then(
            (bytes) => bytes,
            (error) => {
                cleanup();
                throw error;
            },
        );
    }

    // Body mixin consumption, shared by Request and Response states. A null
    // body is not "disturbed": consuming it resolves with empty bytes and
    // leaves bodyUsed false, matching the Fetch Standard's bodyUsed getter
    // (true only for a non-null disturbed body). Byte bodies resolve with a
    // copy; stream bodies are read to completion. The resolved buffer is a
    // copy, so callers can mutate it freely.
    function consumeBytes(state) {
        if (state.bodyBytes === null && state.bodyStream === null) {
            return Promise.resolve(new Uint8Array(0));
        }
        if (bodyIsUsed(state)) {
            return Promise.reject(new TypeError('Body has already been consumed'));
        }
        state.bodyUsed = true;
        if (state.bodyBytes !== null) {
            return Promise.resolve(state.bodyBytes.slice());
        }
        // Network bodies drain in one native round trip; every other stream
        // (tee branches, byte-backed bodies) walks chunk by chunk. A locked
        // stream keeps the incremental path, which reports the lock error.
        if (
            typeof internals.readNetworkBodyAll === 'function' &&
            !internals.readableStreamLocked(state.bodyStream)
        ) {
            const direct = internals.readNetworkBodyAll(state.bodyStream);
            if (direct !== null) {
                return direct;
            }
        }
        return readAllBytes(state.bodyStream);
    }

    function consumeText(state) {
        return consumeBytes(state).then(decodeUtf8);
    }

    function consumeJson(state) {
        return consumeText(state).then((text) => JSON.parse(text));
    }

    function consumeArrayBuffer(state) {
        return consumeBytes(state).then((bytes) => bytes.buffer);
    }

    // Returns the body's ReadableStream, building a byte-backed stream on
    // first access for bodies that were extracted from bytes. The bytes are
    // moved into the stream so there is exactly one source of truth; a
    // consumed byte body yields an already-disturbed closed stream.
    function ensureBodyStream(state) {
        if (state.bodyStream !== null) {
            return state.bodyStream;
        }
        if (state.bodyBytes === null) {
            return null;
        }
        let stream;
        if (state.bodyUsed) {
            stream = new ReadableStream({
                start(controller) {
                    controller.close();
                },
            });
            internals.markStreamDisturbed(stream);
        } else {
            const bytes = state.bodyBytes;
            stream = new ReadableStream({
                start(controller) {
                    controller.enqueue(bytes.slice());
                    controller.close();
                },
            });
        }
        state.bodyBytes = null;
        state.bodyStream = stream;
        return stream;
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

    // Builds a Request's private state. `disturbBase` is true for the public
    // constructor (copying a Request with a body transfers it and marks the
    // input's body used, as Node does) and false for `clone()`, which must
    // leave the original readable.
    function buildRequestState(input, init, disturbBase) {
        const options = dictionary(init, 'Request');
        const base = input instanceof Request ? input : null;
        const baseState = base === null ? null : requestState.get(base);

        // RequestInit.window: present and non-null is a TypeError.
        const windowOption = options.window;
        if (windowOption !== undefined && windowOption !== null) {
            throw new TypeError("Request: 'window' must be null");
        }

        // URL: a Request copies its already-validated URL; a URL object is
        // serialized, anything else must parse as an absolute URL (there is
        // no base URL in this runtime yet). Credentials in a request URL are
        // a TypeError for both string and URL inputs (security).
        let url;
        if (base !== null) {
            url = baseState.url;
        } else {
            const parsed = input instanceof URL ? input : new URL(usv(input));
            if (parsed.username !== '' || parsed.password !== '') {
                throw new TypeError('Request: URL must not include credentials');
            }
            url = parsed.href;
        }

        const methodOption = options.method;
        let method;
        if (methodOption !== undefined) {
            method = normalizeMethod(methodOption);
        } else if (base !== null) {
            method = baseState.method;
        } else {
            method = 'GET';
        }

        const modeOption = options.mode;
        let mode;
        if (modeOption !== undefined) {
            mode = enumValue('mode', modeOption, REQUEST_MODES);
        } else {
            mode = base !== null ? baseState.mode : 'cors';
        }
        if (
            mode === 'no-cors' &&
            method !== 'GET' &&
            method !== 'HEAD' &&
            method !== 'POST'
        ) {
            throw new TypeError(
                "Request: method '" + method + "' is not allowed in no-cors mode",
            );
        }

        const credentialsOption = options.credentials;
        const credentials =
            credentialsOption !== undefined
                ? enumValue('credentials', credentialsOption, CREDENTIAL_MODES)
                : base !== null
                  ? baseState.credentials
                  : 'same-origin';

        const redirectOption = options.redirect;
        const redirect =
            redirectOption !== undefined
                ? enumValue('redirect', redirectOption, REDIRECT_MODES)
                : base !== null
                  ? baseState.redirect
                  : 'follow';

        const cacheOption = options.cache;
        const cache =
            cacheOption !== undefined
                ? enumValue('cache', cacheOption, CACHE_MODES)
                : base !== null
                  ? baseState.cache
                  : 'default';
        if (cache === 'only-if-cached' && mode !== 'same-origin') {
            throw new TypeError(
                "Request: cache 'only-if-cached' requires mode 'same-origin'",
            );
        }

        const referrerOption = options.referrer;
        let referrer;
        if (referrerOption !== undefined) {
            referrer = parseReferrer(referrerOption);
        } else if (base !== null) {
            referrer = baseState.referrer;
        } else {
            referrer = 'about:client';
        }

        const referrerPolicyOption = options.referrerPolicy;
        const referrerPolicy =
            referrerPolicyOption !== undefined
                ? enumValue('referrerPolicy', referrerPolicyOption, REFERRER_POLICIES)
                : base !== null
                  ? baseState.referrerPolicy
                  : '';

        const integrityOption = options.integrity;
        const integrity =
            integrityOption !== undefined
                ? usv(integrityOption)
                : base !== null
                  ? baseState.integrity
                  : '';

        const keepaliveOption = options.keepalive;
        const keepalive =
            keepaliveOption !== undefined
                ? Boolean(keepaliveOption)
                : base !== null
                  ? baseState.keepalive
                  : false;

        // Headers: the guard is chosen by mode first. no-cors requests only
        // allow CORS-safelisted methods and no-CORS-safelisted headers; the
        // Headers guard drops everything else (init, base copy and later
        // mutations).
        const guard = mode === 'no-cors' ? 'request-no-cors' : 'request';
        const headersOption = options.headers;
        let headers;
        if (headersOption !== undefined) {
            if (headersOption === null) {
                throw new TypeError('Request: headers must not be null');
            }
            headers = guardedHeaders(guard, headersOption);
        } else if (base !== null) {
            headers = guardedHeaders(guard, baseState.headers);
        } else {
            headers = internals.createHeaders(guard);
        }

        // Body: init.body replaces the input body; otherwise a base body is
        // copied (its MIME type is NOT re-applied as a default content type;
        // it only survives when the headers themselves are copied). A
        // ReadableStream body requires duplex: 'half'; copying a stream body
        // tees it so both Requests stay independently readable.
        const bodyOption = options.body;
        const duplexOption = options.duplex;
        if (duplexOption !== undefined) {
            const duplexText = usv(duplexOption);
            if (duplexText !== 'half') {
                throw new TypeError(
                    "Request: invalid duplex: '" + duplexText + "'",
                );
            }
        }
        const hasInitBody = bodyOption !== undefined && bodyOption !== null;
        const baseHasBody =
            base !== null &&
            (baseState.bodyBytes !== null || baseState.bodyStream !== null);
        if ((hasInitBody || baseHasBody) && (method === 'GET' || method === 'HEAD')) {
            throw new TypeError('Request: ' + method + ' requests cannot have a body');
        }
        let bodyBytes = null;
        let bodyStream = null;
        if (hasInitBody) {
            if (
                duplexOption === undefined &&
                bodyOption instanceof ReadableStream
            ) {
                throw new TypeError(
                    'RequestInit: duplex option is required when sending a body',
                );
            }
            const extracted = extractBody(bodyOption);
            bodyBytes = extracted.bytes;
            bodyStream = extracted.stream;
            if (extracted.type !== null) {
                setDefaultContentType(headers, extracted.type);
            }
        } else if (baseHasBody) {
            if (bodyIsUsed(baseState)) {
                throw new TypeError(
                    'Request: the input Request body has already been used',
                );
            }
            if (baseState.bodyStream !== null) {
                if (internals.readableStreamLocked(baseState.bodyStream)) {
                    throw new TypeError('Request: the input Request body is locked');
                }
                const branches = baseState.bodyStream.tee();
                baseState.bodyStream = branches[0];
                bodyStream = branches[1];
            } else {
                bodyBytes = baseState.bodyBytes;
            }
            if (disturbBase) {
                baseState.bodyUsed = true;
            }
        }

        // Signal: copied from the base unless init.signal is present.
        // init.signal === null means "no signal" -> a fresh independent
        // dependent signal with an empty source list (Node verified); it
        // does not keep following the base signal.
        const signalOption = options.signal;
        let signal;
        if (signalOption !== undefined) {
            if (signalOption === null) {
                signal = internals.createDependentSignal([]);
            } else {
                if (!(signalOption instanceof AbortSignal)) {
                    throw new TypeError('Request: signal must be an AbortSignal');
                }
                signal = internals.createDependentSignal([signalOption]);
            }
        } else if (base !== null) {
            signal = internals.createDependentSignal([baseState.signal]);
        } else {
            signal = internals.createDependentSignal([]);
        }

        return {
            url,
            method,
            headers,
            signal,
            bodyBytes,
            bodyStream,
            bodyUsed: false,
            redirect,
            mode,
            credentials,
            cache,
            referrer,
            referrerPolicy,
            integrity,
            keepalive,
        };
    }

    class Request {
        constructor(input, init) {
            requestState.set(this, buildRequestState(input, init, true));
        }

        get url() { return requestStateOf(this).url; }
        get method() { return requestStateOf(this).method; }
        get headers() { return requestStateOf(this).headers; }
        get signal() { return requestStateOf(this).signal; }
        get redirect() { return requestStateOf(this).redirect; }
        get mode() { return requestStateOf(this).mode; }
        get credentials() { return requestStateOf(this).credentials; }
        get cache() { return requestStateOf(this).cache; }
        get referrer() { return requestStateOf(this).referrer; }
        get referrerPolicy() { return requestStateOf(this).referrerPolicy; }
        get integrity() { return requestStateOf(this).integrity; }
        get keepalive() { return requestStateOf(this).keepalive; }
        get body() { return ensureBodyStream(requestStateOf(this)); }
        get bodyUsed() { return bodyIsUsed(requestStateOf(this)); }

        text() { return consumeText(requestStateOf(this)); }
        json() { return consumeJson(requestStateOf(this)); }
        arrayBuffer() { return consumeArrayBuffer(requestStateOf(this)); }
        bytes() { return consumeBytes(requestStateOf(this)); }

        // Cloning copies the body (or tees a stream), so both the original
        // and the clone stay readable; the original is not disturbed.
        clone() {
            const state = requestStateOf(this);
            if (bodyIsUsed(state)) {
                throw new TypeError('Request: the body has already been used');
            }
            if (
                state.bodyStream !== null &&
                internals.readableStreamLocked(state.bodyStream)
            ) {
                throw new TypeError('Request: the body is locked');
            }
            const copy = Object.create(Request.prototype);
            requestState.set(copy, buildRequestState(this, undefined, false));
            return copy;
        }
    }

    function buildResponseState(body, init) {
        const options = dictionary(init, 'Response');
        let status = 200;
        const statusOption = options.status;
        if (statusOption !== undefined) {
            status = Number(statusOption);
            if (!Number.isInteger(status) || status < 200 || status > 599) {
                throw new RangeError(
                    'Response: status must be an integer in 200..599',
                );
            }
        }
        let statusText = '';
        const statusTextOption = options.statusText;
        if (statusTextOption !== undefined) {
            statusText = usv(statusTextOption);
            assertReasonPhrase(statusText);
        }
        const headersOption = options.headers;
        let headers;
        if (headersOption === undefined) {
            headers = internals.createHeaders('response');
        } else if (headersOption === null) {
            throw new TypeError('Response: headers must not be null');
        } else {
            headers = guardedHeaders('response', headersOption);
        }
        const extracted = extractBody(body);
        const bodyBytes = extracted === null ? null : extracted.bytes;
        const bodyStream = extracted === null ? null : extracted.stream;
        const bodyType = extracted === null ? null : extracted.type;
        if (
            (bodyBytes !== null || bodyStream !== null) &&
            NULL_BODY_STATUSES.has(status)
        ) {
            throw new TypeError(
                'Response: status ' + status + ' cannot have a body',
            );
        }
        if (bodyType !== null) {
            setDefaultContentType(headers, bodyType);
        }
        return {
            status,
            statusText,
            headers,
            bodyBytes,
            bodyStream,
            bodyUsed: false,
            type: 'default',
            url: '',
            redirected: false,
        };
    }

    class Response {
        constructor(body, init) {
            responseState.set(this, buildResponseState(body, init));
        }

        get status() { return responseStateOf(this).status; }
        get statusText() { return responseStateOf(this).statusText; }
        get ok() {
            const status = responseStateOf(this).status;
            return status >= 200 && status <= 299;
        }
        get headers() { return responseStateOf(this).headers; }
        get body() { return ensureBodyStream(responseStateOf(this)); }
        get bodyUsed() { return bodyIsUsed(responseStateOf(this)); }
        get type() { return responseStateOf(this).type; }
        get url() { return responseStateOf(this).url; }
        get redirected() { return responseStateOf(this).redirected; }

        text() { return consumeText(responseStateOf(this)); }
        json() { return consumeJson(responseStateOf(this)); }
        arrayBuffer() { return consumeArrayBuffer(responseStateOf(this)); }
        bytes() { return consumeBytes(responseStateOf(this)); }

        clone() {
            const state = responseStateOf(this);
            if (bodyIsUsed(state)) {
                throw new TypeError('Response: the body has already been used');
            }
            let bodyBytes = null;
            let bodyStream = null;
            if (state.bodyStream !== null) {
                if (internals.readableStreamLocked(state.bodyStream)) {
                    throw new TypeError('Response: the body is locked');
                }
                const branches = state.bodyStream.tee();
                state.bodyStream = branches[0];
                bodyStream = branches[1];
            } else if (state.bodyBytes !== null) {
                bodyBytes = state.bodyBytes;
            }
            // Built through Object.create because a network-error response has
            // status 0, which the public constructor rightly rejects.
            const copy = Object.create(Response.prototype);
            responseState.set(copy, {
                status: state.status,
                statusText: state.statusText,
                headers: internals.copyHeaders(
                    internals.guardOf(state.headers),
                    state.headers,
                ),
                bodyBytes,
                bodyStream,
                bodyUsed: false,
                type: state.type,
                url: state.url,
                redirected: state.redirected,
            });
            return copy;
        }

        static error() {
            // "create a Response object": status 0 and immutable headers.
            const response = Object.create(Response.prototype);
            responseState.set(response, {
                status: 0,
                statusText: '',
                headers: internals.createHeaders('immutable'),
                bodyBytes: null,
                bodyStream: null,
                bodyUsed: false,
                type: 'error',
                url: '',
                redirected: false,
            });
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
            const headers = responseStateOf(response).headers;
            headers.append('location', target);
            // The Location header is written by the platform, then the
            // headers are locked (spec: guard "immutable").
            internals.setGuard(headers, 'immutable');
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
            const state = responseStateOf(response);
            // A null-body status cannot carry the JSON payload: same
            // TypeError as passing a body to the constructor.
            if (NULL_BODY_STATUSES.has(state.status)) {
                throw new TypeError(
                    'Response: status ' + state.status + ' cannot have a body',
                );
            }
            state.bodyBytes = encodeUtf8(text);
            if (!state.headers.has('content-type')) {
                state.headers.append('content-type', 'application/json');
            }
            return response;
        }
    }

    Object.defineProperty(Request.prototype, Symbol.toStringTag, {
        value: 'Request',
        configurable: true,
    });
    Object.defineProperty(Response.prototype, Symbol.toStringTag, {
        value: 'Response',
        configurable: true,
    });

    globalThis.Request = Request;
    globalThis.Response = Response;

    // Internal reader for the Step-2c fetch op: one place that turns a Request
    // into the plain record the native side consumes, reusing the guard-aware
    // header serialization instead of a second normalization path. The body
    // crosses the op boundary as a Latin-1 wire string (one char per byte) or
    // null when the request has no byte body; a stream body is handed over as
    // the ReadableStream object and buffered by the fetch wrapper before the
    // op call.
    globalThis.web.__requestForFetch = (request) => {
        if (!(request instanceof Request)) {
            throw new TypeError('web.__requestForFetch expects a Request');
        }
        const state = requestStateOf(request);
        return {
            url: state.url,
            method: state.method,
            headers: internals.headersSorted(state.headers),
            body: state.bodyBytes === null ? null : bytesToWire(state.bodyBytes),
            bodyStream: state.bodyStream,
            bodyUsed: bodyIsUsed(state),
            signal: state.signal,
            redirect: state.redirect,
            mode: state.mode,
            credentials: state.credentials,
            cache: state.cache,
            referrer: state.referrer,
            referrerPolicy: state.referrerPolicy,
            integrity: state.integrity,
            keepalive: state.keepalive,
        };
    };

    // Bridges used by fetch_bootstrap.js: build a network Response from the
    // decoded native frame, and encode request bodies into the same Latin-1
    // wire form. Response headers are immutable (the Fetch Standard's "fetch
    // response" head has an immutable guard). A network response body is the
    // ReadableStream built by the fetch wrapper around the native body
    // stream; a null-body response passes neither bodyBytes nor bodyStream.
    internals.createFetchResponse = (record) => {
        const headers = internals.createHeaders('immutable');
        for (const [name, value] of record.headers) {
            internals.appendRaw(headers, name, value);
        }
        const response = Object.create(Response.prototype);
        responseState.set(response, {
            status: record.status,
            statusText: record.statusText,
            headers,
            bodyBytes:
                record.bodyBytes === undefined ? null : record.bodyBytes,
            bodyStream:
                record.bodyStream === undefined ? null : record.bodyStream,
            bodyUsed: false,
            type: 'basic',
            url: record.url,
            redirected: record.redirected,
        });
        return response;
    };
    internals.decodeUtf8 = decodeUtf8;
    internals.bytesToWire = bytesToWire;
    internals.readAllBytes = readAllBytes;
})();
