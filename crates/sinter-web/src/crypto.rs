//! WebCrypto primitives for the `crypto`/`crypto.subtle` globals.
//!
//! `crypto_bootstrap.js` implements the `Crypto`, `SubtleCrypto` and
//! `CryptoKey` classes and the WebCrypto algorithm normalization rules; this
//! module provides the primitive operations on top of [`ring`] 0.17.14:
//!
//! * `op_crypto_random` — synchronous cryptographically secure random bytes
//!   (`ring::rand::SystemRandom`), used by `crypto.getRandomValues`,
//!   `crypto.randomUUID` and HMAC key generation;
//! * `op_crypto_digest` — asynchronous SHA-1/SHA-256/SHA-384/SHA-512 digest;
//! * `op_crypto_hmac_sign` / `op_crypto_hmac_verify` — asynchronous HMAC with
//!   a SHA-1/SHA-256/SHA-384/SHA-512 hash (constant-time tag verification
//!   inside `ring::hmac::verify`);
//! * `op_crypto_aes_gcm_encrypt` / `op_crypto_aes_gcm_decrypt` —
//!   asynchronous AES-128-GCM/AES-256-GCM authenticated encryption.
//!
//! # Key model and rid reclamation
//!
//! `CryptoKey` key material lives in a private JS `WeakMap` slot (never
//! exposed to script; `CryptoKey.prototype` getters only return metadata and
//! copies). Every async op receives the key bytes as a `Uint8Array` argument,
//! which [`sinter_core::OpInvocation::arg_bytes`] copies on the owning thread
//! before the worker runs. There are therefore **no native resources and no
//! rids**: a key needs no close op, cannot leak in `OpState`, and its bytes
//! are released with the JS object. Only pending promises are tracked, with
//! the same lifecycle as every other async op (settled frame, runtime drop
//! safety net).
//!
//! # Result frames
//!
//! Every async op resolves with a `CompletionValue::Bytes` frame so expected
//! failures keep their WebCrypto error name instead of collapsing into a
//! generic rejection:
//!
//! * `[0, payload...]` — success (`payload` is the digest, tag, ciphertext,
//!   plaintext, or a single boolean byte for verify);
//! * `[1, name UTF-8, 0x00, message UTF-8]` — failure; the bootstrap rejects
//!   with an `Error` whose `name` is the given DOMException name
//!   (`OperationError`, `NotSupportedError`, `DataError`, `InvalidAccessError`).
//!
//! Algorithm names arrive already normalized to the canonical WebCrypto
//! spelling (`"SHA-256"`, `"HMAC"`, `"AES-GCM"`); the Rust side re-validates
//! them so direct `Deno.core.ops.*` calls cannot bypass the checks.
//!
//! # Threading
//!
//! Each async op spawns a short-lived worker thread (`sinter-crypto`), like
//! `fetch`, so hashing/encryption never blocks the owning thread and promise
//! semantics match the Web Crypto API (results settle on the next
//! `poll_event_loop`). A shared crypto worker pool is a future optimization;
//! the operations themselves are stateless.
//!
//! # Documented boundaries
//!
//! * Only the `raw` key format is implemented (no JWK/PKCS#8/SPKI import or
//!   export); `deriveBits`/`deriveKey` (HKDF/PBKDF2/ECDH), `wrapKey`/
//!   `unwrapKey`, RSA and ECDSA are not implemented and their
//!   `SubtleCrypto` methods reject with `NotSupportedError`.
//! * AES-GCM supports 128- and 256-bit keys (`ring` has no AES-192), 12-byte
//!   IVs only (`ring::aead::Nonce` is 96-bit), and 128-bit authentication
//!   tags only (the only tag length `ring::aead` supports).
//! * Errors are `Error` instances whose `name` is set to the DOMException
//!   name; there is no engine `DOMException` class yet.

use bytes::Bytes;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest;
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use sinter_core::{CompletionValue, OpDescriptor, OpError, OpInvocation, OpResult, OpState};

/// Upper bound on bytes returned by `op_crypto_random`; matches the Web
/// Crypto `getRandomValues` quota (65,536 bytes).
const MAX_RANDOM_BYTES: usize = 65_536;

/// Frame tag for a successful result: `[0, payload...]`.
const FRAME_OK: u8 = 0;
/// Frame tag for an expected failure: `[1, name UTF-8, 0, message UTF-8]`.
const FRAME_ERROR: u8 = 1;

/// Hash algorithms recognized by the crypto ops.
#[derive(Clone, Copy, Debug)]
enum HashAlgorithm {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlgorithm {
    fn parse(name: &str) -> Result<Self, OpError> {
        match name {
            "SHA-1" => Ok(Self::Sha1),
            "SHA-256" => Ok(Self::Sha256),
            "SHA-384" => Ok(Self::Sha384),
            "SHA-512" => Ok(Self::Sha512),
            other => Err(OpError::type_error(format!(
                "unsupported hash algorithm: {other}"
            ))),
        }
    }

    fn digest_algorithm(self) -> &'static digest::Algorithm {
        match self {
            Self::Sha1 => &digest::SHA1_FOR_LEGACY_USE_ONLY,
            Self::Sha256 => &digest::SHA256,
            Self::Sha384 => &digest::SHA384,
            Self::Sha512 => &digest::SHA512,
        }
    }

    fn hmac_algorithm(self) -> hmac::Algorithm {
        match self {
            Self::Sha1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            Self::Sha256 => hmac::HMAC_SHA256,
            Self::Sha384 => hmac::HMAC_SHA384,
            Self::Sha512 => hmac::HMAC_SHA512,
        }
    }
}

/// Expected WebCrypto failure carried back to JavaScript in a frame.
struct CryptoFailure {
    name: &'static str,
    message: String,
}

impl CryptoFailure {
    fn new(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            message: message.into(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut frame = Vec::with_capacity(2 + self.name.len() + self.message.len());
        frame.push(FRAME_ERROR);
        frame.extend_from_slice(self.name.as_bytes());
        frame.push(0);
        frame.extend_from_slice(self.message.as_bytes());
        frame
    }
}

/// Ops contributed by [`crate::WebExtension`].
pub fn descriptors() -> Vec<OpDescriptor> {
    vec![
        OpDescriptor::sync("op_crypto_random", op_crypto_random),
        OpDescriptor::asynchronous("op_crypto_digest", op_crypto_digest),
        OpDescriptor::asynchronous("op_crypto_hmac_sign", op_crypto_hmac_sign),
        OpDescriptor::asynchronous("op_crypto_hmac_verify", op_crypto_hmac_verify),
        OpDescriptor::asynchronous("op_crypto_aes_gcm_encrypt", op_crypto_aes_gcm_encrypt),
        OpDescriptor::asynchronous("op_crypto_aes_gcm_decrypt", op_crypto_aes_gcm_decrypt),
    ]
}

/// Runs `work` on a fresh `sinter-crypto` worker thread and resolves the
/// pending promise with an encoded result frame.
fn run_async<F>(invocation: &mut OpInvocation<'_>, work: F) -> Result<OpResult, OpError>
where
    F: FnOnce() -> Result<Vec<u8>, CryptoFailure> + Send + 'static,
{
    let promise_id = invocation.create_pending_promise()?;
    let sender = invocation.completion_sender().clone();
    let spawned = std::thread::Builder::new()
        .name("sinter-crypto".to_owned())
        .spawn(move || {
            let frame = match work() {
                Ok(payload) => {
                    let mut frame = Vec::with_capacity(1 + payload.len());
                    frame.push(FRAME_OK);
                    frame.extend_from_slice(&payload);
                    frame
                }
                Err(failure) => failure.encode(),
            };
            let _ = sender.fulfill(promise_id, CompletionValue::Bytes(Bytes::from(frame)));
        });
    if spawned.is_err() {
        // No worker will settle this promise; abort it so the next
        // poll_event_loop reaps it instead of leaving a pending entry.
        let _ = invocation.abort_pending(promise_id);
        return Err(OpError::internal("failed to spawn a crypto worker thread"));
    }
    Ok(OpResult::Async { promise_id })
}

/// Reads a required `Uint8Array` argument (the bootstrap normalizes every
/// `BufferSource` input to a `Uint8Array` first).
fn require_bytes(
    invocation: &OpInvocation<'_>,
    index: usize,
    what: &str,
) -> Result<Vec<u8>, OpError> {
    invocation.arg_bytes(index)?.ok_or_else(|| {
        OpError::type_error(format!(
            "{}: {what} must be a Uint8Array",
            invocation.name()
        ))
    })
}

fn op_crypto_random(
    _: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let length = invocation.arg_u32(0)? as usize;
    if length > MAX_RANDOM_BYTES {
        return Err(OpError::range_error(format!(
            "requested {length} random bytes, the limit is {MAX_RANDOM_BYTES}"
        )));
    }
    let mut bytes = vec![0u8; length];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| OpError::internal("system random source failed"))?;
    Ok(OpResult::Sync(invocation.bytes_value(&bytes)?))
}

fn op_crypto_digest(
    _: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let hash = HashAlgorithm::parse(&invocation.arg_string(0)?)?;
    let data = require_bytes(invocation, 1, "data")?;
    run_async(invocation, move || {
        let digest = digest::digest(hash.digest_algorithm(), &data);
        Ok(digest.as_ref().to_vec())
    })
}

fn op_crypto_hmac_sign(
    _: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let hash = HashAlgorithm::parse(&invocation.arg_string(0)?)?;
    let key_bytes = require_bytes(invocation, 1, "key")?;
    let data = require_bytes(invocation, 2, "data")?;
    run_async(invocation, move || {
        let key = hmac::Key::new(hash.hmac_algorithm(), &key_bytes);
        let tag = hmac::sign(&key, &data);
        Ok(tag.as_ref().to_vec())
    })
}

fn op_crypto_hmac_verify(
    _: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let hash = HashAlgorithm::parse(&invocation.arg_string(0)?)?;
    let key_bytes = require_bytes(invocation, 1, "key")?;
    let data = require_bytes(invocation, 2, "data")?;
    let signature = require_bytes(invocation, 3, "signature")?;
    run_async(invocation, move || {
        let key = hmac::Key::new(hash.hmac_algorithm(), &key_bytes);
        // `ring::hmac::verify` compares in constant time and treats a wrong
        // tag length as a mismatch, so short/long signatures are `false`.
        let valid = hmac::verify(&key, &data, &signature).is_ok();
        Ok(vec![u8::from(valid)])
    })
}

fn aes_gcm_key(key: &[u8]) -> Result<LessSafeKey, CryptoFailure> {
    let algorithm = match key.len() {
        16 => &aead::AES_128_GCM,
        32 => &aead::AES_256_GCM,
        24 => {
            return Err(CryptoFailure::new(
                "NotSupportedError",
                "AES-192-GCM is not supported (use a 128- or 256-bit key)",
            ));
        }
        _ => {
            return Err(CryptoFailure::new(
                "DataError",
                "AES key length must be 128, 192, or 256 bits",
            ));
        }
    };
    let unbound = UnboundKey::new(algorithm, key)
        .map_err(|_| CryptoFailure::new("OperationError", "invalid AES key"))?;
    Ok(LessSafeKey::new(unbound))
}

fn aes_gcm_nonce(iv: &[u8]) -> Result<Nonce, CryptoFailure> {
    let bytes: [u8; 12] = iv.try_into().map_err(|_| {
        CryptoFailure::new(
            "NotSupportedError",
            "AES-GCM requires a 12-byte (96-bit) IV",
        )
    })?;
    Ok(Nonce::assume_unique_for_key(bytes))
}

fn op_crypto_aes_gcm_encrypt(
    _: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let key = require_bytes(invocation, 0, "key")?;
    let iv = require_bytes(invocation, 1, "iv")?;
    let aad = require_bytes(invocation, 2, "additionalData")?;
    let mut data = require_bytes(invocation, 3, "data")?;
    run_async(invocation, move || {
        let key = aes_gcm_key(&key)?;
        let nonce = aes_gcm_nonce(&iv)?;
        key.seal_in_place_append_tag(nonce, Aad::from(aad), &mut data)
            .map_err(|_| CryptoFailure::new("OperationError", "encryption failed"))?;
        Ok(data)
    })
}

fn op_crypto_aes_gcm_decrypt(
    _: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let key = require_bytes(invocation, 0, "key")?;
    let iv = require_bytes(invocation, 1, "iv")?;
    let aad = require_bytes(invocation, 2, "additionalData")?;
    let mut data = require_bytes(invocation, 3, "data")?;
    run_async(invocation, move || {
        let key = aes_gcm_key(&key)?;
        let nonce = aes_gcm_nonce(&iv)?;
        if data.len() < aead::MAX_TAG_LEN {
            return Err(CryptoFailure::new(
                "OperationError",
                "The provided data is too small.",
            ));
        }
        let plaintext_len = key
            .open_in_place(nonce, Aad::from(aad), &mut data)
            .map_err(|_| CryptoFailure::new("OperationError", "decryption failed"))?
            .len();
        data.truncate(plaintext_len);
        Ok(data)
    })
}
