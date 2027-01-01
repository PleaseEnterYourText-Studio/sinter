//! `sinter-web` — standard web platform primitives for the Sinter runtime.
//!
//! This crate is the clean web-track extension from the Week-4 anchoring
//! decisions: only standard web APIs, built directly on [`sinter-core`]
//! ([`Extension`] trait), never touching the `!Send` owner-thread contract or
//! resource drop ordering. Node/Bun compatibility experiments belong to the
//! separate `sinter-node-lite` crate, not here.
//!
//! # Implemented today (Week 4 Steps 1, 2a, 2b, 2c and 2d)
//!
//! [`WebExtension`] installs a JS-visible [`AbortController`]/`AbortSignal`
//! wired to the core [`sinter_core::AbortHandle`] primitive:
//!
//! * `AbortController` owns an `AbortHandle` resource in `OpState` (a
//!   monotonic rid); `controller.abort(reason)` flips the native flag and
//!   dispatches `'abort'` listeners **synchronously** (web-spec semantics);
//! * `signal.aborted` queries the native side, so aborts from workers or any
//!   other handle clone are visible in JS;
//! * `AbortSignal.any(sources)` builds a child signal that follows its
//!   parents through listener-based cascade (first parent wins, second
//!   abort is a no-op);
//! * `web.deferWithSignal(signal)` is the fetch-style async-bridge sample:
//!   it binds the signal's handle to a new pending promise, so aborting the
//!   controller rejects that promise with an `AbortError` at the next
//!   `poll_event_loop` (first settlement wins).
//!
//! Step 2a adds the parsed-URL and header primitives:
//!
//! * `URL`/`URLSearchParams` keep an `url::Url` in `OpState` (see `url.rs`);
//!   every getter, setter and search-param operation is a thin sync op, so
//!   the `url` crate stays the single parser/serializer;
//! * `Headers` is pure JS over an array of lower-cased `[name, value]` pairs
//!   with Fetch-Standard normalization, sorted/combined iteration and the
//!   request/response guards that `fetch` will rely on.
//!
//! Step 2b adds `Request`/`Response` (`request_bootstrap.js`), pure JS on top
//! of the three primitives above: method normalization, dictionary/enum
//! validation, guarded header copies, string/`URLSearchParams`/`ArrayBuffer`
//! /view bodies with the spec's automatic content types, the byte body mixin
//! (`text()`/`json()`/`arrayBuffer()`/`bytes()`), and
//! `Response.json`/`Response.redirect`/`Response.error`.
//!
//! Step 2c adds the global `fetch()` (`fetch_bootstrap.js`) and the byte body
//! model:
//!
//! * bodies are private `Uint8Array`s; `ArrayBuffer` and
//!   `TypedArray`/`DataView` inputs are copied on extraction, and network
//!   responses fill the same slot from `CompletionValue::Bytes`;
//! * `fetch(input, init)` builds a `Request`, calls the async `op_fetch`
//!   (`fetch.rs`), decodes the response frame into a `Response`, and bridges
//!   the request signal to a per-request `AbortHandle` rid that is closed as
//!   soon as the fetch settles (abort rejects with `signal.reason`);
//! * `fetch.rs` delegates each HTTP exchange to `ureq` 2.12 (HTTP/1.1
//!   framing, rustls TLS for `https://`, transparent gzip decoding, one
//!   keep-alive pool per runtime) and implements the Fetch Standard policy on
//!   top: `follow`/`error`/`manual` redirects with the spec's method/body
//!   rewrite and cross-origin credential stripping, a 20-hop limit, rejection
//!   of credential-bearing or non-http(s) targets, a 64 MiB body cap, and
//!   cooperative abort through the request's `AbortHandle`.
//!
//! Step 2d adds the `ReadableStream` body model and streaming network bodies:
//!
//! * `streams_bootstrap.js` implements the default-source subset of WHATWG
//!   `ReadableStream`: `start`/`pull`/`cancel` sources, `ReadableStreamDefaultController`
//!   (`enqueue`/`close`/`error`/`desiredSize`), `ReadableStreamDefaultReader`
//!   (`read`/`cancel`/`releaseLock`/`closed`), `getReader()`, `locked`,
//!   `cancel()`, `tee()` and async iteration (when `Symbol.asyncIterator`
//!   exists); `start`/`pull` scheduling follows the `ShouldCallPull` /
//!   `desiredSize` queue accounting so sources see backpressure;
//! * `Request`/`Response` bodies are now "bytes or stream". A byte body is
//!   exposed lazily as a closed `ReadableStream` by the `body` getter; a
//!   stream body is accepted directly (requests require `duplex: 'half'` and
//!   an unlocked, undisturbed stream), `clone()` tees stream bodies (byte
//!   bodies keep sharing their bytes), and `bodyUsed` also turns true once a
//!   reader has disturbed the stream;
//! * `fetch()` responses arrive as a `ReadableStream`: `op_fetch` resolves
//!   with header metadata plus a `bodyStream` id, and the body bytes move
//!   through a native `BodyPipe` (see `fetch.rs`) fed by a worker thread in
//!   32 KiB reads. `op_body_read` resolves one frame per read
//!   (`chunk`/`EOF`/`error`) through a cancellable pending promise,
//!   `op_body_close` drops the pipe and wakes the worker. The pipe buffers
//!   up to a 256 KiB high-water mark before the worker blocks on a condvar,
//!   so an unconsumed response applies TCP backpressure instead of growing
//!   without bound; an in-flight abort errors the stream with `signal.reason`;
//! * request stream bodies are buffered in JS (`internals.readAllBytes`)
//!   before `op_fetch` is called, so uploads remain whole-body while the
//!   public `body`/`bodyUsed` semantics stay stream-shaped.
//!
//! # Known boundaries (documented, not bugs)
//!
//! * A *native-side* abort (a worker or other `AbortHandle` clone aborting
//!   without going through JS) is visible through `signal.aborted`, but it
//!   does not dispatch the `'abort'` listeners — the native flag carries no
//!   reason and no JS runs on the native path. Fetch-style ops do not need
//!   the event: their pending promises are rejected by `poll_event_loop`
//!   with the core `AbortError`. Closing the JS event gap is future work.
//! * `reason` lives on the JS side only; a native abort therefore surfaces
//!   as the default `AbortError` when re-thrown via `throwIfAborted()`.
//! * There is no base URL in the runtime yet, so `new Request(relative)` fails
//!   with the same `TypeError` as an unparseable absolute URL.
//! * `ReadableStream` covers the default-source subset only: no byte
//!   streams (`type: 'bytes'`, `getReader({ mode: 'byob' })`),
//!   `pipeTo`/`pipeThrough`, or `TransformStream`; `tee()` triggers one
//!   source read per branch read and clones only `Uint8Array`/`ArrayBuffer`
//!   chunks (other chunk values are shared between branches).
//! * Request stream bodies are buffered in memory before sending (no
//!   chunked upload), and a streamed request body gets no automatic
//!   `content-type`. `RequestInit.duplex` only accepts `'half'`; `'full'`
//!   or absent values are rejected with `TypeError`. `Blob`/`FormData` bodies
//!   are still unsupported.
//! * An unconsumed streaming response keeps its worker parked at the pipe's
//!   high-water mark until the body is cancelled/consumed or the runtime
//!   shuts down (which closes every pipe). An in-flight socket read cannot
//!   be interrupted, so an abort errors the stream at once and the worker
//!   discards its read when it returns.
//! * `fetch()` has no origin/CORS model (every response is type `basic`), no
//!   proxy, cookie jar or HTTP cache; `brotli` decoding is compiled out
//!   (only gzip is decoded); `redirect: 'manual'` returns the redirect
//!   response itself (Node's behaviour) instead of an opaque-redirect
//!   filtered response.

#![warn(missing_docs)]

mod abort;
mod fetch;
mod url;

pub use abort::{LAST_DEFERRED_PROMISE_ID, WebExtension};
