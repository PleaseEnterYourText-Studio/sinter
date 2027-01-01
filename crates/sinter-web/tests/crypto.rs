//! Week-4 crypto acceptance tests: `crypto.getRandomValues`,
//! `crypto.randomUUID` and the implemented `crypto.subtle` surface
//! (digest, HMAC sign/verify, AES-GCM encrypt/decrypt, key management).
//!
//! Async crypto ops run on worker threads and settle through
//! `poll_event_loop`; `run` drives that loop until the script's `done` flag
//! is set. Vectors are the standard published ones (FIPS 180-4 "abc" digests,
//! RFC 4231 HMAC cases, NIST AES-GCM cases).

use std::thread;
use std::time::{Duration, Instant};

use sinter_core::{RuntimeCore, Value};
use sinter_web::WebExtension;

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(WebExtension).expect("register web");
    core
}

fn eval(core: &mut RuntimeCore, source: &str) -> Value {
    core.eval_script("crypto_test.js", source).expect("eval")
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = eval(core, source);
    core.value_to_string(value).expect("to string")
}

/// Evaluates `body` inside an async IIFE with small test helpers, polls the
/// event loop until it finishes, and returns `globalThis.out` as a string.
fn run(core: &mut RuntimeCore, body: &str) -> String {
    let source = format!(
        r#"
        globalThis.done = false;
        globalThis.out = undefined;
        globalThis.expectReject = (promise) =>
            promise.then(() => 'resolved', (error) => error.name);
        globalThis.hexOf = (value) => {{
            const bytes = value instanceof Uint8Array ? value : new Uint8Array(value);
            let text = '';
            for (let index = 0; index < bytes.length; index += 1) {{
                const byte = bytes[index];
                text += (byte < 16 ? '0' : '') + byte.toString(16);
            }}
            return text;
        }};
        globalThis.bytesOf = (text) => {{
            const bytes = new Uint8Array(text.length);
            for (let index = 0; index < text.length; index += 1) {{
                bytes[index] = text.charCodeAt(index) & 0xff;
            }}
            return bytes;
        }};
        globalThis.hexToBytes = (hex) => {{
            const bytes = new Uint8Array(hex.length / 2);
            for (let index = 0; index < bytes.length; index += 1) {{
                bytes[index] = parseInt(hex.slice(index * 2, index * 2 + 2), 16);
            }}
            return bytes;
        }};
        (async () => {{
            try {{
                {body}
            }} catch (error) {{
                globalThis.out = 'THREW:' + error.name + ':' + error.message;
            }} finally {{
                globalThis.done = true;
            }}
        }})();
        "#
    );
    eval(core, &source);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = core.poll_event_loop();
        if eval_string(core, "String(done)") == "true" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for crypto script (out={})",
            eval_string(core, "String(globalThis.out)"),
        );
        thread::sleep(Duration::from_millis(5));
    }
    eval_string(core, "String(globalThis.out)")
}

#[test]
fn crypto_global_random_values_and_uuid() {
    let mut core = runtime();
    let out = eval_string(
        &mut core,
        r#"
        const notes = [];
        notes.push('shape:' + (crypto instanceof Crypto) + ':' + (crypto.subtle instanceof SubtleCrypto));
        notes.push('same:' + (crypto.subtle === crypto.subtle));
        notes.push('tags:' + Object.prototype.toString.call(crypto) + ':' +
            Object.prototype.toString.call(crypto.subtle) + ':' +
            Object.prototype.toString.call(Crypto));
        for (const make of [() => new Crypto(), () => new SubtleCrypto(), () => new CryptoKey()]) {
            try { make(); notes.push('ctor:no-throw'); }
            catch (error) { notes.push('ctor:' + error.name); }
        }

        const buffer = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]);
        const view = buffer.subarray(2, 6);
        const returned = crypto.getRandomValues(view);
        notes.push('returned:' + (returned === view));
        notes.push('edges:' + (buffer[0] === 1 && buffer[1] === 2 && buffer[6] === 7 && buffer[7] === 8));
        const first = Array.from(buffer.subarray(2, 6)).join(',');
        crypto.getRandomValues(view);
        const second = Array.from(buffer.subarray(2, 6)).join(',');
        notes.push('random:' + (first !== second));

        const i16 = new Int16Array(4);
        notes.push('int16:' + (crypto.getRandomValues(i16) === i16));
        const zero = new Uint8Array(0);
        notes.push('zero:' + (crypto.getRandomValues(zero) === zero));

        notes.push('float:' + (() => {
            try { crypto.getRandomValues(new Float32Array(2)); return 'ok'; }
            catch (error) { return error.name; }
        })());
        notes.push('dataview:' + (() => {
            try { crypto.getRandomValues(new DataView(new ArrayBuffer(4))); return 'ok'; }
            catch (error) { return error.name; }
        })());
        notes.push('spoofFloat:' + (() => {
            const spoofed = new Float64Array(2);
            Object.defineProperty(spoofed, Symbol.toStringTag, { value: 'Uint8Array' });
            try { crypto.getRandomValues(spoofed); return 'ok'; }
            catch (error) { return error.name; }
        })());
        notes.push('spoofView:' + (() => {
            const view = new DataView(new ArrayBuffer(8));
            Object.defineProperty(view, Symbol.toStringTag, { value: 'Uint8Array' });
            try { crypto.getRandomValues(view); return 'ok'; }
            catch (error) { return error.name; }
        })());
        notes.push('subclass:' + (() => {
            class Bytes extends Uint8Array {}
            const bytes = new Bytes(4);
            return (crypto.getRandomValues(bytes) === bytes) + ':' + bytes.length;
        })());
        notes.push('quota:' + (() => {
            try { crypto.getRandomValues(new Uint8Array(65537)); return 'ok'; }
            catch (error) { return error.name; }
        })());
        notes.push('missing:' + (() => {
            try { crypto.getRandomValues(); return 'ok'; }
            catch (error) { return error.name; }
        })());
        notes.push('brand:' + (() => {
            try { Crypto.prototype.getRandomValues.call({}, new Uint8Array(1)); return 'ok'; }
            catch (error) { return error.name; }
        })());
        notes.push('uuidBrand:' + (() => {
            try { Crypto.prototype.randomUUID.call({}); return 'ok'; }
            catch (error) { return error.name; }
        })());

        const pattern = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
        const format = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
        const seen = [];
        let allValid = true;
        for (let index = 0; index < 24; index += 1) {
            const value = crypto.randomUUID();
            if (typeof value !== 'string' || !format.test(value)) allValid = false;
            if (value.length === 36 && value[14] !== '4') allValid = false;
            const variant = value[19];
            if (variant !== '8' && variant !== '9' && variant !== 'a' && variant !== 'b') allValid = false;
            if (!pattern.test(value)) allValid = false;
            if (seen.indexOf(value) !== -1) allValid = false;
            seen.push(value);
        }
        notes.push('uuids:' + allValid + ':' + seen.length);
        globalThis.out = notes.join('|');
        "#,
    );
    assert_eq!(
        out,
        "shape:true:true|same:true|tags:[object Crypto]:[object SubtleCrypto]:[object Function]|\
         ctor:TypeError|ctor:TypeError|ctor:TypeError|returned:true|edges:true|random:true|\
         int16:true|zero:true|float:TypeMismatchError|dataview:TypeMismatchError|\
         spoofFloat:TypeMismatchError|spoofView:TypeMismatchError|subclass:true:4|\
         quota:QuotaExceededError|missing:TypeError|brand:TypeError|uuidBrand:TypeError|uuids:true:24"
    );
}

#[test]
fn subtle_digest_vectors_normalization_and_errors() {
    let mut core = runtime();
    let out = run(
        &mut core,
        r#"
        const data = bytesOf('abc');
        const sha256 = await crypto.subtle.digest('SHA-256', data);
        const notes = [];
        notes.push('type:' + (sha256 instanceof ArrayBuffer) + ':' + sha256.byteLength);
        notes.push('sha256:' + hexOf(sha256));
        notes.push('sha1:' + hexOf(await crypto.subtle.digest({ name: 'sha-1' }, data)));
        notes.push('sha384:' + hexOf(await crypto.subtle.digest('sha-384', data)));
        notes.push('sha512:' + hexOf(await crypto.subtle.digest({ name: 'SHA-512', extra: 1 }, data)));
        notes.push('empty:' + hexOf(await crypto.subtle.digest('SHA-256', new Uint8Array(0))));

        const padded = new Uint8Array([9, 97, 98, 99, 9]);
        notes.push('subarray:' + hexOf(await crypto.subtle.digest('SHA-256', padded.subarray(1, 4))));
        notes.push('dataview:' + hexOf(await crypto.subtle.digest('SHA-256', new DataView(padded.buffer, 1, 3))));
        notes.push('arraybuffer:' + hexOf(await crypto.subtle.digest('SHA-256', padded.slice(1, 4).buffer)));

        const md5Promise = crypto.subtle.digest('MD5', data);
        notes.push('md5Promise:' + (md5Promise instanceof Promise));
        notes.push('md5:' + (await expectReject(md5Promise)));
        notes.push('missingData:' + (await expectReject(crypto.subtle.digest('SHA-256'))));
        notes.push('stringData:' + (await expectReject(crypto.subtle.digest('SHA-256', 'abc'))));
        notes.push('badAlgType:' + (await expectReject(crypto.subtle.digest(5, data))));
        notes.push('nullAlg:' + (await expectReject(crypto.subtle.digest(null, data))));
        notes.push('missingName:' + (await expectReject(crypto.subtle.digest({}, data))));
        notes.push('numName:' + (await expectReject(crypto.subtle.digest({ name: 7 }, data))));

        let brand = 'ok';
        try { crypto.subtle.digest.call({}, 'SHA-256', data); } catch (error) { brand = error.name; }
        notes.push('brandSync:' + brand);
        globalThis.out = notes.join('|');
        "#,
    );
    assert_eq!(
        out,
        "type:true:32|sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad|\
         sha1:a9993e364706816aba3e25717850c26c9cd0d89d|\
         sha384:cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7|\
         sha512:ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f|\
         empty:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855|\
         subarray:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad|\
         dataview:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad|\
         arraybuffer:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad|\
         md5Promise:true|md5:NotSupportedError|missingData:TypeError|stringData:TypeError|\
         badAlgType:NotSupportedError|nullAlg:NotSupportedError|missingName:TypeError|\
         numName:NotSupportedError|brandSync:TypeError"
    );
    assert_eq!(
        core.pending_promise_count(),
        0,
        "all async crypto promises must settle"
    );
}

#[test]
fn subtle_hmac_vectors_usages_and_key_lifecycle() {
    let mut core = runtime();
    let out = run(
        &mut core,
        r#"
        const notes = [];
        const jefe = bytesOf('Jefe');
        const data = bytesOf('what do ya want for nothing?');
        const expected = {
            'SHA-1': 'effcdf6ae5eb2fa2d27416d5f184df9c259a7c79',
            'SHA-256': '5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843',
            'SHA-384': 'af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649',
            'SHA-512': '164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737',
        };
        for (const hash of ['SHA-1', 'SHA-256', 'SHA-384', 'SHA-512']) {
            const key = await crypto.subtle.importKey('raw', jefe, { name: 'HMAC', hash: hash.toLowerCase() }, true, ['sign', 'verify']);
            if (!(key instanceof CryptoKey)) notes.push('not-key');
            if (key.type !== 'secret' || key.extractable !== true) notes.push('metadata');
            if (key.algorithm.name !== 'HMAC' || key.algorithm.hash.name !== hash) notes.push('algorithm');
            if (key.algorithm.length !== 32) notes.push('length:' + key.algorithm.length);
            if (key.usages.join(',') !== 'sign,verify') notes.push('usages');
            const signature = await crypto.subtle.sign('HMAC', key, data);
            const text = hexOf(signature);
            if (text !== expected[hash]) notes.push('vector:' + hash + ':' + text);
            const ok = await crypto.subtle.verify('HMAC', key, signature, data);
            if (ok !== true) notes.push('verify:' + hash);
            const tampered = new Uint8Array(signature.slice(0));
            tampered[0] ^= 1;
            if ((await crypto.subtle.verify({ name: 'HMAC' }, key, tampered, data)) !== false) notes.push('tamper:' + hash);
            if ((await crypto.subtle.verify('HMAC', key, new Uint8Array(0), data)) !== false) notes.push('emptySig:' + hash);
            if ((await crypto.subtle.verify('HMAC', key, signature, bytesOf('other'))) !== false) notes.push('wrongData:' + hash);
        }
        notes.push('vectors:done');

        // RFC 4231 test case 1, HMAC-SHA-256.
        const key1 = new Uint8Array(20);
        key1.fill(0x0b);
        const rfcKey = await crypto.subtle.importKey('raw', key1, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
        notes.push('rfc1:' + hexOf(await crypto.subtle.sign('HMAC', rfcKey, bytesOf('Hi There'))));
        notes.push('rfc1Extractable:' + await expectReject(crypto.subtle.exportKey('raw', rfcKey)));

        // Generated keys: block-size length, round trip, export isolation.
        const generated = await crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256' }, true, ['sign', 'verify']);
        notes.push('gen:' + generated.algorithm.name + ':' + generated.algorithm.hash.name + ':' + generated.algorithm.length);
        const raw = await crypto.subtle.exportKey('raw', generated);
        notes.push('genRaw:' + (raw instanceof ArrayBuffer) + ':' + raw.byteLength);
        const mac = await crypto.subtle.sign('HMAC', generated, data);
        notes.push('genRoundTrip:' + (await crypto.subtle.verify('HMAC', generated, mac, data)) + ':' + mac.byteLength);
        const generated384 = await crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-384' }, true, ['sign']);
        notes.push('gen384:' + generated384.algorithm.length + ':' + (await crypto.subtle.exportKey('raw', generated384)).byteLength);

        // Explicit HmacKeyGenParams.length is honoured, including lengths
        // that differ from the hash block size.
        const sized = await crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256', length: 256 }, true, ['sign', 'verify']);
        notes.push('gen256:' + sized.algorithm.length + ':' + (await crypto.subtle.exportKey('raw', sized)).byteLength);
        notes.push('gen256RoundTrip:' + (await crypto.subtle.verify('HMAC', sized, await crypto.subtle.sign('HMAC', sized, data), data)));
        const sized1 = await crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-1', length: '128' }, true, ['sign']);
        notes.push('gen128:' + sized1.algorithm.length + ':' + (await crypto.subtle.exportKey('raw', sized1)).byteLength);
        const longKey = await crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256', length: 1024 }, true, ['sign']);
        notes.push('gen1024:' + longKey.algorithm.length + ':' + (await crypto.subtle.exportKey('raw', longKey)).byteLength);
        notes.push('lenZero:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256', length: 0 }, true, ['sign'])));
        notes.push('len7:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256', length: 7 }, true, ['sign'])));
        notes.push('len129:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256', length: 129 }, true, ['sign'])));
        notes.push('lenNeg:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256', length: -1 }, true, ['sign'])));
        notes.push('lenNaN:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256', length: NaN }, true, ['sign'])));

        // Key bytes are copied on import and export.
        const sourceBytes = bytesOf('Jefe');
        const copyKey = await crypto.subtle.importKey('raw', sourceBytes, { name: 'HMAC', hash: 'SHA-256' }, true, ['sign']);
        sourceBytes[0] = 0;
        notes.push('importCopy:' + (hexOf(await crypto.subtle.sign('HMAC', copyKey, data)) === expected['SHA-256']));
        const exported = await crypto.subtle.exportKey('raw', copyKey);
        new Uint8Array(exported)[0] = 0;
        notes.push('exportCopy:' + (hexOf(await crypto.subtle.sign('HMAC', copyKey, data)) === expected['SHA-256']));

        // Usages are enforced per operation and returned as copies.
        const signOnly = await crypto.subtle.importKey('raw', jefe, { name: 'HMAC', hash: 'SHA-256' }, true, ['sign']);
        notes.push('signOnlySign:' + (hexOf(await crypto.subtle.sign('HMAC', signOnly, data)) === expected['SHA-256']));
        notes.push('signOnlyVerify:' + await expectReject(crypto.subtle.verify('HMAC', signOnly, mac, data)));
        const verifyOnly = await crypto.subtle.importKey('raw', jefe, { name: 'HMAC', hash: 'SHA-256' }, true, ['verify']);
        notes.push('verifyOnlySign:' + await expectReject(crypto.subtle.sign('HMAC', verifyOnly, data)));
        const listed = generated.usages;
        listed.push('encrypt');
        notes.push('usagesCopy:' + generated.usages.length + ':' + listed.length);
        const dupes = await crypto.subtle.importKey('raw', jefe, { name: 'HMAC', hash: 'SHA-256' }, true, ['sign', 'sign']);
        notes.push('dedupe:' + dupes.usages.join(','));

        // Validation errors.
        notes.push('noHash:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC' }, true, ['sign'])));
        notes.push('stringHmac:' + await expectReject(crypto.subtle.generateKey('HMAC', true, ['sign'])));
        notes.push('md5Hash:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'MD5' }, true, ['sign'])));
        notes.push('emptyUsages:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256' }, true, [])));
        notes.push('badUsage:' + await expectReject(crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256' }, true, ['encrypt'])));
        notes.push('importEmpty:' + await expectReject(crypto.subtle.importKey('raw', new Uint8Array(0), { name: 'HMAC', hash: 'SHA-256' }, true, ['sign'])));
        notes.push('importEmptyUsages:' + await expectReject(crypto.subtle.importKey('raw', jefe, { name: 'HMAC', hash: 'SHA-256' }, true, [])));
        notes.push('importBadUsage:' + await expectReject(crypto.subtle.importKey('raw', jefe, { name: 'HMAC', hash: 'SHA-256' }, true, ['encrypt'])));
        notes.push('importJwk:' + await expectReject(crypto.subtle.importKey('jwk', jefe, { name: 'HMAC', hash: 'SHA-256' }, true, ['sign'])));
        notes.push('importBogus:' + await expectReject(crypto.subtle.importKey('bogus', jefe, { name: 'HMAC', hash: 'SHA-256' }, true, ['sign'])));
        notes.push('exportSpki:' + await expectReject(crypto.subtle.exportKey('spki', generated)));
        notes.push('signWrongAlgorithm:' + await expectReject(crypto.subtle.sign({ name: 'AES-GCM' }, generated, data)));
        notes.push('signNonKey:' + await expectReject(crypto.subtle.sign('HMAC', { name: 'x' }, data)));
        notes.push('signWithAesKey:' + await expectReject(crypto.subtle.sign('HMAC', await crypto.subtle.generateKey({ name: 'AES-GCM', length: 128 }, true, ['encrypt']), data)));
        globalThis.out = notes.join('|');
        "#,
    );
    assert_eq!(
        out,
        "vectors:done|\
         rfc1:b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7|\
         rfc1Extractable:InvalidAccessError|\
         gen:HMAC:SHA-256:512|genRaw:true:64|genRoundTrip:true:32|gen384:1024:128|\
         gen256:256:32|gen256RoundTrip:true|gen128:128:16|gen1024:1024:128|\
         lenZero:DataError|len7:NotSupportedError|len129:NotSupportedError|\
         lenNeg:TypeError|lenNaN:TypeError|\
         importCopy:true|exportCopy:true|signOnlySign:true|signOnlyVerify:InvalidAccessError|\
         verifyOnlySign:InvalidAccessError|usagesCopy:2:3|dedupe:sign|\
         noHash:TypeError|stringHmac:TypeError|md5Hash:NotSupportedError|emptyUsages:SyntaxError|\
         badUsage:SyntaxError|importEmpty:DataError|importEmptyUsages:SyntaxError|\
         importBadUsage:SyntaxError|importJwk:NotSupportedError|importBogus:TypeError|\
         exportSpki:NotSupportedError|signWrongAlgorithm:NotSupportedError|signNonKey:TypeError|\
         signWithAesKey:InvalidAccessError"
    );
}

#[test]
fn subtle_aes_gcm_vectors_round_trip_and_errors() {
    let mut core = runtime();
    let out = run(
        &mut core,
        r#"
        const notes = [];
        // NIST vectors: zero key, zero 96-bit IV.
        const zeroKey = await crypto.subtle.importKey('raw', new Uint8Array(16), { name: 'AES-GCM' }, true, ['encrypt', 'decrypt']);
        const iv = new Uint8Array(12);
        const emptyCt = await crypto.subtle.encrypt({ name: 'AES-GCM', iv }, zeroKey, new Uint8Array(0));
        notes.push('emptyVec:' + hexOf(emptyCt));
        const zeroPt = new Uint8Array(16);
        const pt16Ct = await crypto.subtle.encrypt({ name: 'AES-GCM', iv }, zeroKey, zeroPt);
        notes.push('pt16Vec:' + hexOf(pt16Ct));
        const pt16Back = await crypto.subtle.decrypt({ name: 'AES-GCM', iv }, zeroKey, pt16Ct);
        notes.push('pt16Back:' + hexOf(pt16Back) + ':' + (pt16Back instanceof ArrayBuffer));

        // NIST vector with AAD (AES-128-GCM).
        const aadKey = await crypto.subtle.importKey('raw', hexToBytes('feffe9928665731c6d6a8f9467308308'), { name: 'AES-GCM' }, false, ['encrypt', 'decrypt']);
        const aadIv = hexToBytes('cafebabefacedbaddecaf888');
        const aadPlain = hexToBytes('d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39');
        const aad = hexToBytes('feedfacedeadbeeffeedfacedeadbeefabaddad2');
        const aadCt = await crypto.subtle.encrypt({ name: 'AES-GCM', iv: aadIv, additionalData: aad }, aadKey, aadPlain);
        notes.push('aadVec:' + hexOf(aadCt));
        const aadBack = await crypto.subtle.decrypt({ name: 'AES-GCM', iv: aadIv, additionalData: aad }, aadKey, aadCt);
        notes.push('aadBack:' + hexOf(aadBack));

        // Generated keys of both supported sizes round trip with and without AAD.
        for (const length of [128, 256]) {
            const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length }, true, ['encrypt', 'decrypt']);
            if (key.algorithm.name !== 'AES-GCM' || key.algorithm.length !== length) notes.push('algorithm:' + length);
            if ((await crypto.subtle.exportKey('raw', key)).byteLength !== length / 8) notes.push('exportLen:' + length);
            const plain = bytesOf('secret message ' + length);
            const ct = await crypto.subtle.encrypt({ name: 'AES-GCM', iv, additionalData: bytesOf('header') }, key, plain);
            if (ct.byteLength !== plain.length + 16) notes.push('ctLen:' + length);
            const back = await crypto.subtle.decrypt({ name: 'AES-GCM', iv, additionalData: bytesOf('header') }, key, ct);
            if (hexOf(back) !== hexOf(plain)) notes.push('roundTrip:' + length);
            if (hexOf(await crypto.subtle.decrypt({ name: 'AES-GCM', iv }, key, await crypto.subtle.encrypt({ name: 'AES-GCM', iv }, key, plain))) !== hexOf(plain)) notes.push('noAad:' + length);
        }
        notes.push('roundTrips:done');

        // Authentication failures and parameter validation.
        const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 128 }, true, ['encrypt', 'decrypt']);
        const plain = bytesOf('tamper me');
        const ct = await crypto.subtle.encrypt({ name: 'AES-GCM', iv }, key, plain);
        const tampered = new Uint8Array(ct.slice(0));
        tampered[0] ^= 1;
        notes.push('tamper:' + await expectReject(crypto.subtle.decrypt({ name: 'AES-GCM', iv }, key, tampered)));
        notes.push('shortCt:' + await expectReject(crypto.subtle.decrypt({ name: 'AES-GCM', iv }, key, new Uint8Array(15))));
        notes.push('wrongAad:' + await expectReject(crypto.subtle.decrypt({ name: 'AES-GCM', iv, additionalData: bytesOf('a') }, key, await crypto.subtle.encrypt({ name: 'AES-GCM', iv, additionalData: bytesOf('b') }, key, plain))));
        notes.push('iv16:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv: new Uint8Array(16) }, key, plain)));
        notes.push('iv0:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv: new Uint8Array(0) }, key, plain)));
        notes.push('tag64:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv, tagLength: 64 }, key, plain)));
        notes.push('tag0:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv, tagLength: 0 }, key, plain)));
        notes.push('missingIv:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM' }, key, plain)));
        notes.push('stringAlg:' + await expectReject(crypto.subtle.encrypt('AES-GCM', key, plain)));
        notes.push('ivString:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv: 'not-bytes' }, key, plain)));
        notes.push('dataString:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv }, key, 'not-bytes')));
        notes.push('wrongAlg:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-CBC', iv }, key, plain)));

        // Usage and key-type enforcement.
        const encOnly = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 128 }, true, ['encrypt']);
        notes.push('encOnlyDecrypt:' + await expectReject(crypto.subtle.decrypt({ name: 'AES-GCM', iv }, encOnly, ct)));
        const decOnly = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 128 }, true, ['decrypt']);
        notes.push('decOnlyEncrypt:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv }, decOnly, plain)));
        const hmacKey = await crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256' }, true, ['sign']);
        notes.push('hmacAsAes:' + await expectReject(crypto.subtle.encrypt({ name: 'AES-GCM', iv }, hmacKey, plain)));
        const nonextractable = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt']);
        notes.push('nonextractable:' + await expectReject(crypto.subtle.exportKey('raw', nonextractable)));
        const wrapUsage = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, true, ['wrapKey']);
        notes.push('wrapUsage:' + wrapUsage.usages.join(','));
        notes.push('unwrapFormat:' + await expectReject(crypto.subtle.exportKey('jwk', key)));

        // Key generation / import validation.
        notes.push('len100:' + await expectReject(crypto.subtle.generateKey({ name: 'AES-GCM', length: 100 }, true, ['encrypt'])));
        notes.push('len192:' + await expectReject(crypto.subtle.generateKey({ name: 'AES-GCM', length: 192 }, true, ['encrypt'])));
        notes.push('noLength:' + await expectReject(crypto.subtle.generateKey({ name: 'AES-GCM' }, true, ['encrypt'])));
        notes.push('emptyUsages:' + await expectReject(crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, true, [])));
        notes.push('signUsage:' + await expectReject(crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, true, ['sign'])));
        notes.push('import10:' + await expectReject(crypto.subtle.importKey('raw', new Uint8Array(10), { name: 'AES-GCM' }, true, ['encrypt'])));
        notes.push('import24:' + await expectReject(crypto.subtle.importKey('raw', new Uint8Array(24), { name: 'AES-GCM' }, true, ['encrypt'])));
        notes.push('import16:' + (await crypto.subtle.importKey('raw', new Uint8Array(16), { name: 'AES-GCM' }, true, ['encrypt'])).algorithm.length);
        globalThis.out = notes.join('|');
        "#,
    );
    assert_eq!(
        out,
        "emptyVec:58e2fccefa7e3061367f1d57a4e7455a|\
         pt16Vec:0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf|\
         pt16Back:00000000000000000000000000000000:true|\
         aadVec:42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e0915bc94fbc3221a5db94fae95ae7121a47|\
         aadBack:d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39|\
         roundTrips:done|tamper:OperationError|shortCt:OperationError|wrongAad:OperationError|\
         iv16:NotSupportedError|iv0:NotSupportedError|tag64:NotSupportedError|tag0:OperationError|\
         missingIv:TypeError|stringAlg:TypeError|ivString:TypeError|dataString:TypeError|\
         wrongAlg:NotSupportedError|encOnlyDecrypt:InvalidAccessError|\
         decOnlyEncrypt:InvalidAccessError|hmacAsAes:InvalidAccessError|\
         nonextractable:InvalidAccessError|wrapUsage:wrapKey|unwrapFormat:NotSupportedError|\
         len100:OperationError|len192:NotSupportedError|noLength:TypeError|emptyUsages:SyntaxError|\
         signUsage:SyntaxError|import10:DataError|import24:NotSupportedError|import16:128"
    );
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn subtle_concurrent_operations_settle_independently() {
    let mut core = runtime();
    let out = run(
        &mut core,
        r#"
        const notes = [];
        const data = bytesOf('concurrent payload');
        const hmacKey = await crypto.subtle.importKey('raw', bytesOf('Jefe'), { name: 'HMAC', hash: 'SHA-256' }, true, ['sign', 'verify']);
        const aesKey = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 128 }, true, ['encrypt', 'decrypt']);
        const iv = new Uint8Array(12);
        const jobs = [
            crypto.subtle.digest('SHA-256', data),
            crypto.subtle.digest('SHA-512', data),
            crypto.subtle.sign('HMAC', hmacKey, data),
            crypto.subtle.encrypt({ name: 'AES-GCM', iv }, aesKey, data),
            crypto.subtle.digest('SHA-384', data),
            crypto.subtle.digest('MD5', data),
            crypto.subtle.sign('HMAC', aesKey, data),
        ];
        const settled = await Promise.all(jobs.map((promise) => promise.then(
            (value) => ({ ok: value }),
            (error) => ({ err: error.name }),
        )));
        notes.push('digest256:' + (hexOf(settled[0].ok) === hexOf(await crypto.subtle.digest('SHA-256', data))));
        notes.push('digest512:' + (hexOf(settled[1].ok) === hexOf(await crypto.subtle.digest('SHA-512', data))));
        notes.push('hmac:' + (await crypto.subtle.verify('HMAC', hmacKey, settled[2].ok, data)));
        notes.push('aes:' + (hexOf(await crypto.subtle.decrypt({ name: 'AES-GCM', iv }, aesKey, settled[3].ok)) === hexOf(data)));
        notes.push('digest384:' + (hexOf(settled[4].ok) === hexOf(await crypto.subtle.digest('SHA-384', data))));
        notes.push('failures:' + settled[5].err + ':' + settled[6].err);
        globalThis.out = notes.join('|');
        "#,
    );
    assert_eq!(
        out,
        "digest256:true|digest512:true|hmac:true|aes:true|digest384:true|\
         failures:NotSupportedError:InvalidAccessError"
    );
    assert_eq!(
        core.pending_promise_count(),
        0,
        "concurrent crypto promises must all settle"
    );
}

#[test]
fn subtle_unsupported_methods_and_key_brand_checks() {
    let mut core = runtime();
    let out = run(
        &mut core,
        r#"
        const notes = [];
        notes.push('methods:' + ['encrypt', 'decrypt', 'sign', 'verify', 'digest', 'generateKey',
            'deriveKey', 'deriveBits', 'importKey', 'exportKey', 'wrapKey', 'unwrapKey']
            .every((name) => typeof crypto.subtle[name] === 'function'));
        const key = await crypto.subtle.generateKey({ name: 'HMAC', hash: 'SHA-256' }, true, ['sign']);
        notes.push('deriveBits:' + await expectReject(crypto.subtle.deriveBits({ name: 'HKDF' }, key, 128)));
        notes.push('deriveKey:' + await expectReject(crypto.subtle.deriveKey({ name: 'HKDF' }, key, { name: 'AES-GCM', length: 128 }, true, ['encrypt'])));
        notes.push('wrapKey:' + await expectReject(crypto.subtle.wrapKey('raw', key, key, { name: 'AES-GCM', iv: new Uint8Array(12) })));
        notes.push('unwrapKey:' + await expectReject(crypto.subtle.unwrapKey('raw', new Uint8Array(0), key, { name: 'AES-GCM', iv: new Uint8Array(12) }, { name: 'HMAC', hash: 'SHA-256' }, true, ['sign'])));

        const sync = [];
        const attempt = (fn) => { try { fn(); return 'ok'; } catch (error) { return error.name; } };
        sync.push(attempt(() => crypto.subtle.deriveBits.call({}, { name: 'HKDF' }, key, 128)));
        sync.push(attempt(() => Object.getOwnPropertyDescriptor(CryptoKey.prototype, 'type').get.call({})));
        sync.push(attempt(() => Object.getOwnPropertyDescriptor(CryptoKey.prototype, 'algorithm').get.call(key.algorithm)));
        sync.push(attempt(() => Object.getOwnPropertyDescriptor(CryptoKey.prototype, 'extractable').get.call({})));
        sync.push(attempt(() => Object.getOwnPropertyDescriptor(CryptoKey.prototype, 'usages').get.call({})));
        sync.push(attempt(() => crypto.subtle.exportKey.call(null, 'raw', key)));
        notes.push('brands:' + sync.join(','));

        // Key metadata is returned as copies, never as live internal state.
        key.algorithm.length = 999;
        key.algorithm.hash.name = 'MD5';
        key.usages.push('encrypt');
        notes.push('immutable:' + key.algorithm.length + ':' + key.algorithm.hash.name + ':' + key.usages.join(','));
        notes.push('exportWorks:' + ((await crypto.subtle.sign('HMAC', key, bytesOf('x'))) instanceof ArrayBuffer));
        globalThis.out = notes.join('|');
        "#,
    );
    assert_eq!(
        out,
        "methods:true|\
         deriveBits:NotSupportedError|deriveKey:NotSupportedError|\
         wrapKey:NotSupportedError|unwrapKey:NotSupportedError|\
         brands:TypeError,TypeError,TypeError,TypeError,TypeError,TypeError|\
         immutable:512:SHA-256:sign|exportWorks:true"
    );
}
