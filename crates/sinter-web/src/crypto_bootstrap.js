//! `crypto` / `crypto.subtle` bootstrap.
//!
//! Implements a focused subset of the W3C Web Cryptography API in pure JS on
//! top of the ops in `crypto.rs` (`ring` 0.17.14 backend):
//!
//! * `crypto.getRandomValues(typedArray)` (integer typed arrays, <= 65,536
//!   bytes) and `crypto.randomUUID()` (RFC 4122 version 4);
//! * `crypto.subtle.digest` for SHA-1/SHA-256/SHA-384/SHA-512;
//! * `crypto.subtle.generateKey` / `importKey` / `exportKey` / `sign` /
//!   `verify` for HMAC with those hashes (raw format); generated keys use
//!   the hash block size by default or `HmacKeyGenParams.length` when given
//!   (zero → `DataError`, non-byte-multiple → `NotSupportedError`);
//! * `crypto.subtle.generateKey` / `importKey` / `exportKey` / `encrypt` /
//!   `decrypt` for AES-GCM with 128/256-bit keys (raw format);
//! * `deriveBits`/`deriveKey`/`wrapKey`/`unwrapKey` exist but reject with
//!   `NotSupportedError`.
//!
//! Error semantics: WebCrypto DOMExceptions are represented by `Error`
//! instances whose `name` is set to the DOMException name
//! (`NotSupportedError`, `InvalidAccessError`, `DataError`,
//! `OperationError`, `SyntaxError`, `TypeMismatchError`,
//! `QuotaExceededError`); native `TypeError`/`RangeError` are thrown as-is.
//! Brand checks (`SubtleCrypto`, `Crypto`, `CryptoKey` methods) throw a
//! synchronous `TypeError`; every other failure is delivered as a rejected
//! Promise, matching WebIDL's promise-returning operation semantics.
//!
//! Key material lives in a private `WeakMap` slot keyed by the `CryptoKey`
//! object and is passed to ops per call (copied on the owning thread); public
//! getters return fresh metadata objects and copied arrays. Key bytes never
//! leak via `key.algorithm` or `key.usages`, and `exportKey` returns a copy.
//!
//! Documented boundaries: raw key format only (no JWK/PKCS#8/SPKI), AES-GCM
//! requires a 12-byte IV and a 128-bit tag, AES-192 is rejected with
//! `NotSupportedError`, generated HMAC keys are capped by the 64 KiB
//! per-call random budget (`op_crypto_random`), and no signature/derivation
//! algorithms beyond HMAC.

(() => {
    'use strict';

    const ops = Deno.core.ops;
    if (
        typeof ops.op_crypto_random !== 'function' ||
        typeof ops.op_crypto_digest !== 'function' ||
        typeof ops.op_crypto_hmac_sign !== 'function' ||
        typeof ops.op_crypto_hmac_verify !== 'function' ||
        typeof ops.op_crypto_aes_gcm_encrypt !== 'function' ||
        typeof ops.op_crypto_aes_gcm_decrypt !== 'function'
    ) {
        throw new Error('crypto bootstrap requires the crypto ops');
    }

    // ---------------------------------------------------------------------
    // Small helpers
    // ---------------------------------------------------------------------

    function domError(name, message) {
        const error = new Error(message);
        Object.defineProperty(error, 'name', {
            value: name,
            configurable: true,
            writable: true,
        });
        return error;
    }

    function promiseFrom(fn) {
        try {
            return Promise.resolve(fn());
        } catch (error) {
            return Promise.reject(error);
        }
    }

    function isObjectLike(value) {
        return (
            (typeof value === 'object' && value !== null) ||
            typeof value === 'function'
        );
    }

    function toUint8Array(value, name) {
        if (
            value instanceof ArrayBuffer ||
            (typeof SharedArrayBuffer !== 'undefined' &&
                value instanceof SharedArrayBuffer)
        ) {
            return new Uint8Array(value);
        }
        if (ArrayBuffer.isView(value)) {
            return new Uint8Array(
                value.buffer,
                value.byteOffset,
                value.byteLength,
            );
        }
        throw new TypeError(`parameter ${name} is not a BufferSource`);
    }

    function copyBytes(view) {
        return new Uint8Array(view);
    }

    function bufferFrom(view) {
        const copy = new Uint8Array(view.length);
        copy.set(view);
        return copy.buffer;
    }

    function decodeAscii(bytes) {
        let text = '';
        for (let index = 0; index < bytes.length; index += 1) {
            text += String.fromCharCode(bytes[index]);
        }
        return text;
    }

    // Decodes a completion frame from a crypto op. Success returns the
    // payload view; a failure frame throws an Error carrying the DOMException
    // `name` chosen by the Rust side.
    function decodeFrame(frame) {
        if (!(frame instanceof Uint8Array) || frame.length < 1) {
            throw new Error('crypto: malformed result frame');
        }
        const tag = frame[0];
        if (tag === 0) {
            return frame.subarray(1);
        }
        if (tag === 1) {
            const rest = frame.subarray(1);
            let separator = -1;
            for (let index = 0; index < rest.length; index += 1) {
                if (rest[index] === 0) {
                    separator = index;
                    break;
                }
            }
            if (separator < 0) {
                throw new Error('crypto: malformed error frame');
            }
            const name = decodeAscii(rest.subarray(0, separator));
            const message = decodeAscii(rest.subarray(separator + 1));
            throw domError(name, message);
        }
        throw new Error('crypto: unknown result frame');
    }

    // ---------------------------------------------------------------------
    // Algorithm normalization
    // ---------------------------------------------------------------------

    const HASHES = {
        'SHA-1': { name: 'SHA-1', blockBits: 512 },
        'SHA-256': { name: 'SHA-256', blockBits: 512 },
        'SHA-384': { name: 'SHA-384', blockBits: 1024 },
        'SHA-512': { name: 'SHA-512', blockBits: 1024 },
    };

    // WebIDL string conversion for algorithm identifiers. Symbols throw a
    // TypeError; every other primitive (including null/undefined/numbers)
    // stringifies and then fails algorithm normalization with
    // `NotSupportedError`, matching browsers and Node.
    function algorithmNameToString(value, where) {
        if (typeof value === 'symbol') {
            throw new TypeError(
                `${where} is a Symbol and cannot be converted to a string`,
            );
        }
        return String(value);
    }

    function readAlgorithmName(value, context) {
        if (typeof value === 'string') {
            return value;
        }
        if (isObjectLike(value)) {
            const name = value.name;
            if (name === undefined) {
                throw new TypeError(`${context}: algorithm name is required`);
            }
            return algorithmNameToString(name, `${context} algorithm.name`);
        }
        return algorithmNameToString(value, `${context} algorithm`);
    }

    function normalizeHashName(hash) {
        const name = readAlgorithmName(hash, 'hash').toUpperCase();
        if (!Object.prototype.hasOwnProperty.call(HASHES, name)) {
            throw domError('NotSupportedError', 'Unrecognized algorithm name');
        }
        return name;
    }

    function normalizeDigestAlgorithm(algorithm, context) {
        const name = readAlgorithmName(algorithm, context).toUpperCase();
        if (!Object.prototype.hasOwnProperty.call(HASHES, name)) {
            throw domError('NotSupportedError', 'Unrecognized algorithm name');
        }
        return name;
    }

    function readRequiredHash(algorithm) {
        const source = isObjectLike(algorithm) ? algorithm : null;
        const hash = source === null ? undefined : source.hash;
        if (hash === undefined) {
            throw new TypeError('HMAC algorithm requires a hash member');
        }
        return normalizeHashName(hash);
    }

    function readAesLength(algorithm) {
        const source = isObjectLike(algorithm) ? algorithm : null;
        const raw = source === null ? undefined : source.length;
        if (raw === undefined) {
            throw new TypeError('AES-GCM algorithm requires a length member');
        }
        const number = typeof raw === 'number' ? raw : Number(raw);
        if (!Number.isFinite(number) || number < 0 || number > 0xffffffff) {
            throw new TypeError(
                'AES-GCM length must be an unsigned integer',
            );
        }
        const length = Math.trunc(number);
        if (length !== 128 && length !== 192 && length !== 256) {
            throw domError(
                'OperationError',
                'AES key length must be 128, 192, or 256 bits',
            );
        }
        if (length === 192) {
            throw domError(
                'NotSupportedError',
                'AES-192 keys are not supported (use 128 or 256 bits)',
            );
        }
        return length;
    }

    // `HmacKeyGenParams.length` is a WebIDL `[EnforceRange] unsigned long`
    // that defaults to the hash block size when absent. Zero bits is a
    // DataError and a non-byte-aligned length is a NotSupportedError, matching
    // Node 22; larger-than-block keys are allowed (key bytes are capped by
    // the crypto op's 64 KiB random budget).
    function readHmacLength(algorithm, hash, context) {
        const source = isObjectLike(algorithm) ? algorithm : null;
        const raw = source === null ? undefined : source.length;
        if (raw === undefined) {
            return HASHES[hash].blockBits;
        }
        if (typeof raw === 'symbol' || typeof raw === 'bigint') {
            throw new TypeError(
                `${context}: algorithm.length must be converted to a number`,
            );
        }
        const number = Number(raw);
        if (!Number.isFinite(number)) {
            throw new TypeError(
                `${context}: algorithm.length must be a finite number`,
            );
        }
        if (number < 0 || number > 0xffffffff) {
            throw new TypeError(
                `${context}: algorithm.length is outside the range 0 to 4294967295`,
            );
        }
        const length = Math.trunc(number);
        if (length === 0) {
            throw domError('DataError', 'Zero-length key is not supported');
        }
        if (length % 8 !== 0) {
            throw domError('NotSupportedError', 'Unsupported algorithm.length');
        }
        return length;
    }

    // Normalizes AES-GCM encrypt/decrypt parameters. Reads each dictionary
    // member exactly once, mirroring WebIDL conversion.
    function normalizeAesGcmParams(algorithm, context) {
        const name = readAlgorithmName(algorithm, context).toUpperCase();
        if (name !== 'AES-GCM') {
            throw domError('NotSupportedError', 'Unrecognized algorithm name');
        }
        const source = isObjectLike(algorithm) ? algorithm : null;
        const rawIv = source === null ? undefined : source.iv;
        if (rawIv === undefined) {
            throw new TypeError(`${context}: AES-GCM iv is required`);
        }
        const iv = toUint8Array(rawIv, 'iv');
        const rawAdditionalData =
            source === null ? undefined : source.additionalData;
        const additionalData =
            rawAdditionalData === undefined
                ? new Uint8Array(0)
                : toUint8Array(rawAdditionalData, 'additionalData');
        const rawTagLength = source === null ? undefined : source.tagLength;
        let tagLength = 128;
        if (rawTagLength !== undefined) {
            const number =
                typeof rawTagLength === 'number'
                    ? rawTagLength
                    : Number(rawTagLength);
            if (!Number.isFinite(number) || number < 0 || number > 0xffffffff) {
                throw new TypeError(
                    'AES-GCM tagLength must be an unsigned integer',
                );
            }
            tagLength = Math.trunc(number);
            const valid = [32, 64, 96, 104, 112, 120, 128];
            if (!valid.includes(tagLength)) {
                throw domError(
                    'OperationError',
                    `${tagLength} is not a valid AES-GCM tag length`,
                );
            }
        }
        if (tagLength !== 128) {
            throw domError(
                'NotSupportedError',
                'Only 128-bit AES-GCM authentication tags are supported',
            );
        }
        return { iv, additionalData };
    }

    const HMAC_USAGES = ['sign', 'verify'];
    const AES_USAGES = ['encrypt', 'decrypt', 'wrapKey', 'unwrapKey'];

    function readKeyUsages(usages, allowed, keyKind, emptyMessage) {
        if (usages === undefined) {
            throw new TypeError('keyUsages is required');
        }
        if (
            usages === null ||
            !isObjectLike(usages) ||
            typeof usages[Symbol.iterator] !== 'function'
        ) {
            throw new TypeError('keyUsages must be a sequence of KeyUsage');
        }
        const result = [];
        for (const usage of usages) {
            if (typeof usage !== 'string') {
                throw new TypeError('key usage must be a string');
            }
            if (!allowed.includes(usage)) {
                throw domError(
                    'SyntaxError',
                    `Unsupported key usage for ${keyKind}`,
                );
            }
            if (!result.includes(usage)) {
                result.push(usage);
            }
        }
        if (result.length === 0) {
            throw domError('SyntaxError', emptyMessage);
        }
        return result;
    }

    const KEY_FORMATS = ['raw', 'pkcs8', 'spki', 'jwk'];

    function readKeyFormat(format) {
        if (typeof format !== 'string' || !KEY_FORMATS.includes(format)) {
            throw new TypeError(`invalid key format: ${String(format)}`);
        }
        return format;
    }

    // ---------------------------------------------------------------------
    // CryptoKey
    // ---------------------------------------------------------------------

    const keyStates = new WeakMap();

    function cloneAlgorithm(algorithm) {
        if (algorithm.name === 'HMAC') {
            return {
                name: 'HMAC',
                hash: { name: algorithm.hash.name },
                length: algorithm.length,
            };
        }
        return { name: algorithm.name, length: algorithm.length };
    }

    class CryptoKey {
        constructor() {
            throw new TypeError('Illegal constructor');
        }

        get type() {
            return cryptoKeyState(this).type;
        }

        get extractable() {
            return cryptoKeyState(this).extractable;
        }

        get algorithm() {
            return cloneAlgorithm(cryptoKeyState(this).algorithm);
        }

        get usages() {
            return cryptoKeyState(this).usages.slice();
        }
    }

    Object.defineProperty(CryptoKey.prototype, Symbol.toStringTag, {
        value: 'CryptoKey',
        configurable: true,
    });

    function cryptoKeyState(value) {
        if (!isObjectLike(value)) {
            throw new TypeError('value is not a CryptoKey');
        }
        const state = keyStates.get(value);
        if (state === undefined) {
            throw new TypeError('value is not a CryptoKey');
        }
        return state;
    }

    function createSecretKey(algorithm, extractable, usages, bytes) {
        const key = Object.create(CryptoKey.prototype);
        keyStates.set(key, {
            type: 'secret',
            extractable,
            usages: usages.slice(),
            algorithm,
            bytes,
        });
        return key;
    }

    // ---------------------------------------------------------------------
    // SubtleCrypto
    // ---------------------------------------------------------------------

    let subtleInstance = null;
    let cryptoInstance = null;

    function requireSubtle(value) {
        if (value !== subtleInstance) {
            throw new TypeError('Illegal invocation: SubtleCrypto');
        }
    }

    function requireHmacKey(key, usage, operation) {
        const state = cryptoKeyState(key);
        if (
            state.algorithm.name !== 'HMAC' ||
            !state.usages.includes(usage)
        ) {
            throw domError('InvalidAccessError', `Unable to use this key to ${operation}`);
        }
        return state;
    }

    function requireAesKey(key, usage) {
        const state = cryptoKeyState(key);
        if (
            state.algorithm.name !== 'AES-GCM' ||
            !state.usages.includes(usage)
        ) {
            throw domError(
                'InvalidAccessError',
                'The requested operation is not valid for the provided key',
            );
        }
        return state;
    }

    class SubtleCrypto {
        constructor() {
            throw new TypeError('Illegal constructor');
        }

        digest(algorithm, data) {
            requireSubtle(this);
            return promiseFrom(() => {
                const hash = normalizeDigestAlgorithm(algorithm, 'digest');
                const bytes = toUint8Array(data, 'data');
                return ops
                    .op_crypto_digest(hash, bytes)
                    .then((frame) => bufferFrom(decodeFrame(frame)));
            });
        }

        generateKey(algorithm, extractable, keyUsages) {
            requireSubtle(this);
            return promiseFrom(() => {
                const algorithmName = readAlgorithmName(
                    algorithm,
                    'generateKey',
                ).toUpperCase();
                const isExtractable = Boolean(extractable);
                if (algorithmName === 'HMAC') {
                    const hash = readRequiredHash(algorithm);
                    const length = readHmacLength(
                        algorithm,
                        hash,
                        'generateKey',
                    );
                    const usages = readKeyUsages(
                        keyUsages,
                        HMAC_USAGES,
                        'an HMAC key',
                        'Usages cannot be empty when creating a key.',
                    );
                    const bytes = ops.op_crypto_random(length / 8);
                    return createSecretKey(
                        { name: 'HMAC', hash: { name: hash }, length },
                        isExtractable,
                        usages,
                        bytes,
                    );
                }
                if (algorithmName === 'AES-GCM') {
                    const length = readAesLength(algorithm);
                    const usages = readKeyUsages(
                        keyUsages,
                        AES_USAGES,
                        'an AES key',
                        'Usages cannot be empty when creating a key.',
                    );
                    const bytes = ops.op_crypto_random(length / 8);
                    return createSecretKey(
                        { name: 'AES-GCM', length },
                        isExtractable,
                        usages,
                        bytes,
                    );
                }
                throw domError('NotSupportedError', 'Unrecognized algorithm name');
            });
        }

        importKey(format, keyData, algorithm, extractable, keyUsages) {
            requireSubtle(this);
            return promiseFrom(() => {
                const formatName = readKeyFormat(format);
                if (formatName !== 'raw') {
                    throw domError(
                        'NotSupportedError',
                        'Only the raw key format is supported',
                    );
                }
                const algorithmName = readAlgorithmName(
                    algorithm,
                    'importKey',
                ).toUpperCase();
                const isExtractable = Boolean(extractable);
                if (algorithmName === 'HMAC') {
                    const hash = readRequiredHash(algorithm);
                    const bytes = copyBytes(toUint8Array(keyData, 'keyData'));
                    if (bytes.length === 0) {
                        throw domError(
                            'DataError',
                            'Zero-length key is not supported',
                        );
                    }
                    const usages = readKeyUsages(
                        keyUsages,
                        HMAC_USAGES,
                        'an HMAC key',
                        'Usages cannot be empty when importing a secret key.',
                    );
                    return createSecretKey(
                        {
                            name: 'HMAC',
                            hash: { name: hash },
                            length: bytes.length * 8,
                        },
                        isExtractable,
                        usages,
                        bytes,
                    );
                }
                if (algorithmName === 'AES-GCM') {
                    const bytes = copyBytes(toUint8Array(keyData, 'keyData'));
                    const usages = readKeyUsages(
                        keyUsages,
                        AES_USAGES,
                        'an AES key',
                        'Usages cannot be empty when importing a secret key.',
                    );
                    const bits = bytes.length * 8;
                    if (bits === 192) {
                        throw domError(
                            'NotSupportedError',
                            'AES-192 keys are not supported (use 128 or 256 bits)',
                        );
                    }
                    if (bits !== 128 && bits !== 256) {
                        throw domError('DataError', 'Invalid key length');
                    }
                    return createSecretKey(
                        { name: 'AES-GCM', length: bits },
                        isExtractable,
                        usages,
                        bytes,
                    );
                }
                throw domError('NotSupportedError', 'Unrecognized algorithm name');
            });
        }

        exportKey(format, key) {
            requireSubtle(this);
            return promiseFrom(() => {
                const formatName = readKeyFormat(format);
                const state = cryptoKeyState(key);
                if (formatName !== 'raw') {
                    throw domError(
                        'NotSupportedError',
                        `Unable to export ${state.algorithm.name} key using ${formatName} format`,
                    );
                }
                if (!state.extractable) {
                    throw domError('InvalidAccessError', 'key is not extractable');
                }
                return bufferFrom(state.bytes);
            });
        }

        sign(algorithm, key, data) {
            requireSubtle(this);
            return promiseFrom(() => {
                const name = readAlgorithmName(algorithm, 'sign').toUpperCase();
                if (name !== 'HMAC') {
                    throw domError(
                        'NotSupportedError',
                        'Unrecognized algorithm name',
                    );
                }
                const state = requireHmacKey(key, 'sign', 'sign');
                const bytes = toUint8Array(data, 'data');
                return ops
                    .op_crypto_hmac_sign(
                        state.algorithm.hash.name,
                        state.bytes,
                        bytes,
                    )
                    .then((frame) => bufferFrom(decodeFrame(frame)));
            });
        }

        verify(algorithm, key, signature, data) {
            requireSubtle(this);
            return promiseFrom(() => {
                const name = readAlgorithmName(algorithm, 'verify').toUpperCase();
                if (name !== 'HMAC') {
                    throw domError(
                        'NotSupportedError',
                        'Unrecognized algorithm name',
                    );
                }
                const state = requireHmacKey(key, 'verify', 'verify');
                const signatureBytes = toUint8Array(signature, 'signature');
                const dataBytes = toUint8Array(data, 'data');
                return ops
                    .op_crypto_hmac_verify(
                        state.algorithm.hash.name,
                        state.bytes,
                        dataBytes,
                        signatureBytes,
                    )
                    .then((frame) => {
                        const payload = decodeFrame(frame);
                        return payload.length > 0 && payload[0] === 1;
                    });
            });
        }

        encrypt(algorithm, key, data) {
            requireSubtle(this);
            return promiseFrom(() => {
                const params = normalizeAesGcmParams(algorithm, 'encrypt');
                const state = requireAesKey(key, 'encrypt');
                const bytes = toUint8Array(data, 'data');
                return ops
                    .op_crypto_aes_gcm_encrypt(
                        state.bytes,
                        params.iv,
                        params.additionalData,
                        bytes,
                    )
                    .then((frame) => bufferFrom(decodeFrame(frame)));
            });
        }

        decrypt(algorithm, key, data) {
            requireSubtle(this);
            return promiseFrom(() => {
                const params = normalizeAesGcmParams(algorithm, 'decrypt');
                const state = requireAesKey(key, 'decrypt');
                const bytes = toUint8Array(data, 'data');
                return ops
                    .op_crypto_aes_gcm_decrypt(
                        state.bytes,
                        params.iv,
                        params.additionalData,
                        bytes,
                    )
                    .then((frame) => bufferFrom(decodeFrame(frame)));
            });
        }

        deriveBits(_algorithm, _baseKey, _length) {
            requireSubtle(this);
            return Promise.reject(
                domError('NotSupportedError', 'SubtleCrypto.deriveBits is not supported'),
            );
        }

        deriveKey(_algorithm, _baseKey, _derivedKeyType, _extractable, _keyUsages) {
            requireSubtle(this);
            return Promise.reject(
                domError('NotSupportedError', 'SubtleCrypto.deriveKey is not supported'),
            );
        }

        wrapKey(_format, _key, _wrappingKey, _wrapAlgorithm) {
            requireSubtle(this);
            return Promise.reject(
                domError('NotSupportedError', 'SubtleCrypto.wrapKey is not supported'),
            );
        }

        unwrapKey(_format, _wrappedKey, _unwrappingKey, _unwrapAlgorithm, _unwrappedKeyType, _unwrappedKeyExtractable, _keyUsages) {
            requireSubtle(this);
            return Promise.reject(
                domError('NotSupportedError', 'SubtleCrypto.unwrapKey is not supported'),
            );
        }
    }

    Object.defineProperty(SubtleCrypto.prototype, Symbol.toStringTag, {
        value: 'SubtleCrypto',
        configurable: true,
    });

    // ---------------------------------------------------------------------
    // Crypto
    // ---------------------------------------------------------------------

    const INTEGER_TYPED_ARRAYS = {
        Int8Array: true,
        Uint8Array: true,
        Uint8ClampedArray: true,
        Int16Array: true,
        Uint16Array: true,
        Int32Array: true,
        Uint32Array: true,
        BigInt64Array: true,
        BigUint64Array: true,
    };

    // `%TypedArray%.prototype[@@toStringTag]` reads the internal
    // `[[TypedArrayName]]` slot, so it cannot be spoofed with an own
    // `Symbol.toStringTag` property the way `Object.prototype.toString` can.
    // Non-typed-arrays (DataView, plain objects) yield `undefined`.
    const typedArrayTag = Object.getOwnPropertyDescriptor(
        Object.getPrototypeOf(Uint8Array.prototype),
        Symbol.toStringTag,
    ).get;

    function isIntegerTypedArray(value) {
        if (!ArrayBuffer.isView(value)) {
            return false;
        }
        let tag;
        try {
            tag = typedArrayTag.call(value);
        } catch {
            return false;
        }
        return INTEGER_TYPED_ARRAYS[tag] === true;
    }

    const HEX = '0123456789abcdef';

    class Crypto {
        constructor() {
            throw new TypeError('Illegal constructor');
        }

        get subtle() {
            if (this !== cryptoInstance) {
                throw new TypeError('Illegal invocation: Crypto');
            }
            return subtleInstance;
        }

        getRandomValues(array) {
            if (this !== cryptoInstance) {
                throw new TypeError('Illegal invocation: Crypto');
            }
            if (arguments.length < 1) {
                throw new TypeError('getRandomValues requires an argument');
            }
            if (!isIntegerTypedArray(array)) {
                throw domError(
                    'TypeMismatchError',
                    'The data argument must be an integer-type TypedArray',
                );
            }
            const byteLength = array.byteLength;
            if (byteLength > 65536) {
                throw domError(
                    'QuotaExceededError',
                    'The requested length exceeds 65,536 bytes',
                );
            }
            if (byteLength === 0) {
                return array;
            }
            const bytes = ops.op_crypto_random(byteLength);
            new Uint8Array(array.buffer, array.byteOffset, byteLength).set(
                bytes,
            );
            return array;
        }

        randomUUID() {
            if (this !== cryptoInstance) {
                throw new TypeError('Illegal invocation: Crypto');
            }
            const bytes = ops.op_crypto_random(16);
            bytes[6] = (bytes[6] & 0x0f) | 0x40;
            bytes[8] = (bytes[8] & 0x3f) | 0x80;
            let text = '';
            for (let index = 0; index < 16; index += 1) {
                if (
                    index === 4 ||
                    index === 6 ||
                    index === 8 ||
                    index === 10
                ) {
                    text += '-';
                }
                text += HEX[bytes[index] >> 4] + HEX[bytes[index] & 0x0f];
            }
            return text;
        }
    }

    Object.defineProperty(Crypto.prototype, Symbol.toStringTag, {
        value: 'Crypto',
        configurable: true,
    });

    subtleInstance = Object.create(SubtleCrypto.prototype);
    cryptoInstance = Object.create(Crypto.prototype);

    globalThis.Crypto = Crypto;
    globalThis.SubtleCrypto = SubtleCrypto;
    globalThis.CryptoKey = CryptoKey;
    globalThis.crypto = cryptoInstance;
})();
