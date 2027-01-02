//! `fetch` — the Week-4 Step 2c/2d HTTP bridge with streaming bodies.
//!
//! The JS `fetch()` wrapper (`fetch_bootstrap.js`) talks to these ops:
//!
//! * `op_fetch` (async) takes the already-validated request record from
//!   `web.__requestForFetch` — URL, method, a JSON array of `[name, value]`
//!   header pairs, an optional body encoded as a Latin-1 wire string, the rid
//!   of a dedicated per-request `AbortHandle`, and the redirect mode — spawns
//!   a worker thread and runs the HTTP exchange through `ureq`. The
//!   completion payload is `CompletionValue::Bytes`: a 4-byte big-endian
//!   metadata length followed by a UTF-8 JSON metadata object (`status`,
//!   `statusText`, `url`, `redirected`, `bodyNull`, `bodyStream`, `headers`).
//!   Response body bytes are *not* in this frame;
//! * `op_body_read` (async) reads the next body frame from the native
//!   `BodyPipe` named by `bodyStream`: `0` + chunk bytes, `1` (end of body),
//!   or `2` + UTF-8 error message. The promise fulfills with the frame as a
//!   `Uint8Array`;
//! * `op_body_read_all` (async) drains the whole body pipe in one completion:
//!   every buffered chunk concatenated plus the terminal outcome. This is the
//!   fast path behind `Response.json()`/`text()`/`arrayBuffer()` on network
//!   bodies — one cross-thread completion instead of one per body frame —
//!   while `getReader()` consumers keep the per-chunk `op_body_read` path
//!   with incremental delivery;
//! * `op_body_close` (sync) removes a body pipe from the runtime's registry,
//!   wakes the worker and aborts waiting reads. Called by JS on EOF, stream
//!   error, cancel and abort;
//! * `op_body_stream_count` (sync, diagnostics) reports how many pipes are
//!   still registered;
//! * `op_close_resource` (sync) removes a resource from `OpState`; the JS
//!   wrapper closes the per-request abort handle rid as soon as the fetch
//!   settles, so a completed fetch leaves no native resource behind.
//!
//! # Streaming model
//!
//! `op_fetch` creates a `BodyPipe` per request (a bounded queue + waiters,
//! guarded by a `Mutex`/`Condvar`). The worker fulfills the fetch promise
//! with the metadata frame as soon as the final response headers arrive
//! (after all redirect hops), registers the pipe in the runtime's
//! `BodyStreams` registry (an `OpState` extension, id allocated from a
//! per-runtime counter) and then keeps reading the body in 32 KiB chunks:
//!
//! * a chunk goes straight to the oldest waiting `op_body_read` promise, or
//!   is buffered; once the buffered bytes reach the high-water mark the
//!   worker blocks on the condvar (TCP backpressure) until the consumer
//!   drains the queue or closes the pipe;
//! * end of body, read errors, the 64 MiB cap and mid-body aborts become a
//!   terminal frame delivered after any buffered chunks;
//! * `op_body_close` marks the pipe closed, wakes the worker, and aborts every
//!   waiting `op_body_read` handle so the runtime's pending table is reaped
//!   on the next poll (the JS reader resolved its own read promise already).
//!
//! Dropping the runtime drops the extension map, whose `BodyStreams::drop`
//! closes every pipe: blocked workers wake up and exit. A fetch that fails
//! before the final headers never inserts its pipe, so nothing leaks on the
//! error path. An unconsumed body keeps its worker blocked at the high-water
//! mark until the stream is cancelled, consumed, or the runtime is dropped.
//!
//! # Transport
//!
//! Single exchanges are delegated to `ureq` 2.12 (a blocking client): HTTP/1.1
//! framing (`Content-Length`, `chunked`, close-delimited), TLS via
//! rustls + webpki-roots for `https://`, transparent gzip decoding
//! (`Content-Encoding: gzip` is decoded and its header removed, as the Fetch
//! Standard's decoded body requires), and a keep-alive connection pool. The
//! `ureq::Agent` lives in `OpState`'s extension map, so each runtime owns its
//! pool and dropping the runtime closes the idle connections. ureq is
//! synchronous, which matches sinter-core's worker-thread + completion-channel
//! model without pulling in an async runtime.
//!
//! Redirects are the Fetch Standard's policy layer on top of one-hop
//! exchanges (`redirects(0)` at the ureq layer): `follow` runs up to 20 hops
//! with the spec's method/body rewrites (303 and POST 301/302 switch to GET
//! and drop the body and content-* headers; 307/308 replay the original
//! method and body), strips `authorization`/`cookie`/`proxy-authorization` on
//! cross-origin hops, and rejects credential-bearing or non-http(s) targets;
//! `error` rejects; `manual` returns the redirect response as-is (Node's
//! behaviour — browsers return an opaque-redirect filtered response, which
//! needs an origin model this runtime does not have yet). The policy lives
//! here rather than in ureq's built-in redirect follower because ureq turns
//! every non-GET/HEAD method into GET on 301/302 (curl's rule), while the
//! Fetch Standard rewrites only POST. Intermediate redirect responses are
//! dropped unread, so their connections are not reused.
//!
//! Cancellation is cooperative: the abort handle is checked before every hop
//! and before every body chunk read, and the promise bound to the handle is
//! reaped by `poll_event_loop` as soon as the handle flips. An in-flight
//! socket read cannot be interrupted inside ureq; the worker drops its result
//! once the read returns (bounded by the read timeout) and the first
//! settlement wins.
//!
//! Known transport boundaries (documented, not bugs): `brotli` decoding is
//! compiled out (the offline cache lacks `brotli-decompressor` 4.x, so a
//! `content-encoding: br` response arrives still compressed with its header
//! intact); response headers that are not valid UTF-8 are skipped (ureq only
//! exposes UTF-8 header values); there is no proxy, cookie jar or HTTP cache
//! layer, and no `deflate` decoding.
//!
//! # Permissions
//!
//! Network access is default-deny. `op_fetch` reads the runtime's read-only
//! permission snapshot from `OpState` (an `Arc<Permissions>`, cloned per
//! request without copying the rules) and checks the initial URL's canonical
//! host/port before spawning the worker. The worker checks every redirect hop
//! with the same policy before sending a request, and additionally evaluates
//! IP-literal deny rules against the addresses a domain host resolves to
//! (only when the deny set contains IP rules). A denied initial hop rejects
//! the fetch promise with `PermissionDenied` without opening a connection;
//! a denied redirect target is rejected before the second request, and the
//! unread intermediate response is dropped. DNS resolution before the check
//! and the transport's own resolution are separate lookups, so a hostile
//! resolver can still race between them (DNS rebinding); pinning the checked
//! address in the transport is not implemented.
//!
//! # rid / resource reclamation responsibilities
//!
//! | Resource | Creator | Normal close | On abort | Runtime drop |
//! |---|---|---|---|---|
//! | per-request `AbortHandle` (rid) | JS `fetch` via `op_new_abort_controller` | closed by the JS wrapper through `op_close_resource` when the headers settle | same: the wrapper's settlement handler runs after the reaped rejection | destroyed with `OpState`, exactly once |
//! | pending `op_fetch` promise | `op_fetch` via `create_pending_promise_with_abort` | removed on settlement | reaped by `poll_event_loop` with an `AbortError` | root released by the pending-table drop |
//! | `BodyPipe` (stream id) | worker after final headers, inserted into the `BodyStreams` extension registry | `op_body_close` on EOF, error frame, stream cancel or abort | same (abort listener closes the pipe) | `BodyStreams::drop` closes every pipe and wakes blocked workers |
//! | pending `op_body_read` promise | `op_body_read` via `create_cancellable_pending_promise` | removed when the worker or the op fulfills it | `op_body_close` aborts waiting handles; reaped by `poll_event_loop` | root released by the pending-table drop |
//! | pending `op_body_read_all` promise | `op_body_read_all` via `create_cancellable_pending_promise` | fulfilled with the concatenated body at the terminal (or at once when the body already ended) | `op_body_close` aborts waiting handles; reaped by `poll_event_loop` | root released by the pending-table drop |
//! | `ureq::Agent` + pool | `fetch_agent` (first `op_fetch`; extension map entry, not a rid) | never closed — reused by later fetches | same | dropped with `OpState`, closing idle connections |
//! | worker thread | `op_fetch` | exits after delivering the terminal body frame (or headers-only for null bodies) | wakes on the closed pipe / sees `is_aborted()` and exits | sender returns `Closed`; worker exits |

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::Duration;

use ::url::{Host, Url};
use bytes::Bytes;
use serde_json::json;
use sinter_core::{
    AbortHandle, CompletionError, CompletionSendError, CompletionSender, CompletionValue,
    DenyReason, NetTarget, OpDescriptor, OpError, OpInvocation, OpResult, OpState,
    PermissionDenied, Permissions, Value,
};

/// Extension-state key under which the per-runtime `ureq::Agent` (connection
/// pool included) is stored in `OpState`.
const FETCH_AGENT_KEY: &str = "web.fetch_agent";
/// Extension-state key under which the per-runtime body-stream registry is
/// stored in `OpState`.
const BODY_STREAMS_KEY: &str = "web.body_streams";

/// Maximum size of a response body read per request.
const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Size of one socket read while pumping a response body.
const BODY_READ_CHUNK_BYTES: usize = 32 * 1024;
/// Buffered bytes at which the worker blocks until the JS consumer catches up.
const BODY_HIGH_WATER_BYTES: usize = 256 * 1024;
/// Body frame tags shared with `fetch_bootstrap.js`.
const BODY_FRAME_CHUNK: u8 = 0;
const BODY_FRAME_EOF: u8 = 1;
const BODY_FRAME_ERROR: u8 = 2;

/// Maximum number of redirects followed in `follow` mode (Fetch Standard).
const MAX_REDIRECTS: usize = 20;
/// Socket connect timeout per attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Socket write timeout for the request.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Socket read timeout while waiting for the next response bytes.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for a single exchange (one hop); also bounds a worker whose peer
/// trickles bytes forever.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(300);

/// Boxed reader for a final response body.
type BodyReader = Box<dyn Read + Send + Sync + 'static>;

pub(crate) fn descriptors() -> Vec<OpDescriptor> {
    vec![
        OpDescriptor::asynchronous("op_fetch", op_fetch),
        OpDescriptor::asynchronous("op_body_read", op_body_read),
        OpDescriptor::asynchronous("op_body_read_all", op_body_read_all),
        OpDescriptor::sync("op_body_close", op_body_close),
        OpDescriptor::sync("op_body_stream_count", op_body_stream_count),
        OpDescriptor::sync("op_close_resource", op_close_resource),
    ]
}

/// Removes the resource stored under `rid` (any type) and reports whether one
/// was present. The JS fetch wrapper uses it to close its per-request abort
/// handle when the request headers settle.
fn op_close_resource(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    Ok(OpResult::Sync(Value::from_bool(state.remove(rid))))
}

/// Returns the runtime's `ureq::Agent`, building it on first use. The agent
/// lives in `OpState`'s extension map: every runtime owns one connection pool
/// and dropping the runtime closes the idle connections. Redirects are
/// disabled at this layer because [`fetch_blocking`] implements the Fetch
/// Standard's redirect policy on top of one-hop exchanges.
fn fetch_agent(state: &mut OpState) -> ureq::Agent {
    if let Some(agent) = state.extension::<ureq::Agent>(FETCH_AGENT_KEY) {
        return agent.clone();
    }
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_write(WRITE_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .timeout(EXCHANGE_TIMEOUT)
        .build();
    state.set_extension(FETCH_AGENT_KEY, agent.clone());
    agent
}

/// Returns the runtime's body-stream registry, creating it on first use.
fn body_streams(state: &mut OpState) -> Arc<BodyStreams> {
    if let Some(streams) = state.extension::<Arc<BodyStreams>>(BODY_STREAMS_KEY) {
        return Arc::clone(streams);
    }
    let streams = Arc::new(BodyStreams::new());
    state.set_extension(BODY_STREAMS_KEY, Arc::clone(&streams));
    streams
}

/// Looks up an existing body-stream registry without creating one.
fn existing_body_streams(state: &OpState) -> Option<Arc<BodyStreams>> {
    state
        .extension::<Arc<BodyStreams>>(BODY_STREAMS_KEY)
        .map(Arc::clone)
}

// ---------------------------------------------------------------- pipe ------

/// One terminal outcome delivered by a body pipe after all buffered chunks.
#[derive(Clone, Debug)]
enum BodyTerminal {
    Eof,
    Error(String),
}

impl BodyTerminal {
    fn frame(&self) -> CompletionValue {
        match self {
            Self::Eof => CompletionValue::Bytes(Bytes::from_static(&[BODY_FRAME_EOF])),
            Self::Error(message) => {
                let mut bytes = Vec::with_capacity(1 + message.len());
                bytes.push(BODY_FRAME_ERROR);
                bytes.extend_from_slice(message.as_bytes());
                CompletionValue::Bytes(Bytes::from(bytes))
            }
        }
    }
}

struct BodyWaiter {
    promise_id: u32,
    handle: AbortHandle,
    /// Whole-body read (`op_body_read_all`): waits for the terminal outcome
    /// and receives every buffered chunk plus the terminal in one completion,
    /// instead of one completion per chunk frame.
    all: bool,
}

struct PipeInner {
    /// Chunks already read from the socket and not yet handed to a reader.
    chunks: VecDeque<Bytes>,
    buffered_bytes: usize,
    /// Pending `op_body_read` promises, oldest first.
    waiters: VecDeque<BodyWaiter>,
    /// Terminal outcome, set once by the worker; delivered after the queue.
    terminal: Option<BodyTerminal>,
    /// JS closed the stream: stop delivering, wake the worker.
    closed: bool,
}

impl PipeInner {
    /// Concatenates and removes every buffered chunk (whole-body delivery).
    fn take_chunks(&mut self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.buffered_bytes);
        while let Some(chunk) = self.chunks.pop_front() {
            bytes.extend_from_slice(&chunk);
        }
        self.buffered_bytes = 0;
        bytes
    }
}

/// Rejection parity with the streaming frame path, which surfaces body read
/// failures as `TypeError("fetch failed: <message>")`.
fn body_error(message: String) -> CompletionError {
    CompletionError::type_error(format!("fetch failed: {message}"))
}

/// Result of registering a read against a pipe.
enum ReadDecision {
    /// The frame can be delivered at once (buffered chunk, terminal or EOF
    /// for an already-closed pipe).
    Frame(CompletionValue),
    /// The terminal outcome is an error: reject the promise at once.
    Reject(CompletionError),
    /// The promise id was queued; the worker (or a later close) will settle it.
    Waiting,
}

/// Shared state between one response's worker thread and the owning thread's
/// `op_body_read` / `op_body_close` calls.
struct BodyPipe {
    inner: Mutex<PipeInner>,
    space: Condvar,
    sender: CompletionSender,
}

impl BodyPipe {
    fn new(sender: CompletionSender) -> Self {
        Self {
            inner: Mutex::new(PipeInner {
                chunks: VecDeque::new(),
                buffered_bytes: 0,
                waiters: VecDeque::new(),
                terminal: None,
                closed: false,
            }),
            space: Condvar::new(),
            sender,
        }
    }

    fn lock(&self) -> MutexGuard<'_, PipeInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Registers a chunk read: hands out a buffered chunk or terminal frame
    /// when one is ready, otherwise queues the promise id for the worker.
    fn request_read(&self, promise_id: u32, handle: AbortHandle) -> ReadDecision {
        let mut inner = self.lock();
        if inner.closed {
            return ReadDecision::Frame(CompletionValue::Bytes(Bytes::from_static(&[
                BODY_FRAME_EOF,
            ])));
        }
        if let Some(chunk) = inner.chunks.pop_front() {
            inner.buffered_bytes = inner.buffered_bytes.saturating_sub(chunk.len());
            self.space.notify_one();
            return ReadDecision::Frame(chunk_frame(chunk));
        }
        if let Some(terminal) = inner.terminal.clone() {
            return match terminal {
                BodyTerminal::Eof => ReadDecision::Frame(terminal.frame()),
                BodyTerminal::Error(message) => ReadDecision::Reject(body_error(message)),
            };
        }
        inner.waiters.push_back(BodyWaiter {
            promise_id,
            handle,
            all: false,
        });
        ReadDecision::Waiting
    }

    /// Registers a whole-body read (`op_body_read_all`): one completion
    /// carries every buffered chunk plus the terminal outcome, so a
    /// `json()`/`text()` consumer costs a single cross-thread round trip
    /// instead of one per body frame. When the worker has already stored the
    /// terminal the bytes are handed out at once; otherwise the promise is
    /// queued and [`BodyPipe::deliver_terminal`] settles it with everything
    /// the pipe holds when the body ends.
    fn request_read_all(&self, promise_id: u32, handle: AbortHandle) -> ReadDecision {
        let mut inner = self.lock();
        if inner.closed {
            return ReadDecision::Frame(CompletionValue::Bytes(Bytes::new()));
        }
        if let Some(terminal) = inner.terminal.clone() {
            let bytes = inner.take_chunks();
            self.space.notify_all();
            return match terminal {
                BodyTerminal::Eof => {
                    ReadDecision::Frame(CompletionValue::Bytes(Bytes::from(bytes)))
                }
                BodyTerminal::Error(message) => ReadDecision::Reject(body_error(message)),
            };
        }
        inner.waiters.push_back(BodyWaiter {
            promise_id,
            handle,
            all: true,
        });
        ReadDecision::Waiting
    }

    /// Hands a chunk to the oldest waiting chunk read, or buffers it. A
    /// whole-body waiter (`all`) is skipped: it only settles at the terminal,
    /// so the chunk is buffered for it. Blocks on the condvar while the
    /// buffer is at the high-water mark; returns `false` when the pipe was
    /// closed and the worker should stop.
    fn deliver_chunk(&self, chunk: Bytes) -> bool {
        let mut inner = self.lock();
        loop {
            if inner.closed {
                return false;
            }
            let chunk_waiter = match inner.waiters.front() {
                Some(BodyWaiter { all: false, .. }) => inner.waiters.pop_front(),
                _ => None,
            };
            if let Some(waiter) = chunk_waiter {
                drop(inner);
                let sent = self.sender.fulfill(waiter.promise_id, chunk_frame(chunk));
                return sent.is_ok();
            }
            if inner.buffered_bytes < BODY_HIGH_WATER_BYTES || inner.chunks.is_empty() {
                inner.buffered_bytes += chunk.len();
                inner.chunks.push_back(chunk);
                return true;
            }
            inner = self
                .space
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Records a terminal outcome. A waiting chunk read receives the terminal
    /// frame immediately; a waiting whole-body read receives every buffered
    /// chunk concatenated plus the terminal outcome in one completion. The
    /// terminal also stays stored so a later read (or a read racing the
    /// terminal) observes the same outcome after buffered chunks drain.
    fn deliver_terminal(&self, terminal: BodyTerminal) {
        let mut inner = self.lock();
        if inner.closed {
            return;
        }
        let stored = terminal.clone();
        inner.terminal = Some(terminal);
        if matches!(inner.waiters.front(), Some(BodyWaiter { all: true, .. })) {
            let waiter = inner.waiters.pop_front().expect("front whole-body waiter");
            let bytes = inner.take_chunks();
            drop(inner);
            self.space.notify_all();
            match stored {
                BodyTerminal::Eof => {
                    let _ = self.sender.fulfill(
                        waiter.promise_id,
                        CompletionValue::Bytes(Bytes::from(bytes)),
                    );
                }
                BodyTerminal::Error(message) => {
                    let _ = self.sender.reject(waiter.promise_id, body_error(message));
                }
            }
            return;
        }
        let waiter = inner.waiters.pop_front();
        let frame = stored.frame();
        drop(inner);
        if let Some(waiter) = waiter {
            let _ = self.sender.fulfill(waiter.promise_id, frame);
        }
    }

    /// Closes the pipe: no further chunks or terminal frames are delivered,
    /// the worker wakes up and every waiting read handle is aborted (the
    /// owning thread reaps them with an `AbortError` on the next poll).
    fn close(&self) {
        let mut inner = self.lock();
        if inner.closed {
            return;
        }
        inner.closed = true;
        inner.chunks.clear();
        inner.buffered_bytes = 0;
        inner.terminal = None;
        let waiters = std::mem::take(&mut inner.waiters);
        self.space.notify_all();
        drop(inner);
        for waiter in waiters {
            waiter.handle.abort();
        }
    }
}

fn chunk_frame(chunk: Bytes) -> CompletionValue {
    let mut bytes = Vec::with_capacity(1 + chunk.len());
    bytes.push(BODY_FRAME_CHUNK);
    bytes.extend_from_slice(&chunk);
    CompletionValue::Bytes(Bytes::from(bytes))
}

fn deliver_immediate(sender: &CompletionSender, promise_id: u32, value: CompletionValue) {
    // `Bytes` clones are cheap refcount bumps, so cloning for the try path
    // keeps the original available for the full-queue fallback below.
    match sender.try_fulfill(promise_id, value.clone()) {
        Ok(()) | Err(CompletionSendError::Closed) => {}
        // `try_fulfill` is non-blocking, so it reports `Full` (never
        // `OwnerThread`, which is only produced by the blocking entry points
        // on the owning thread); both mean "queue full, retry off-thread".
        Err(CompletionSendError::Full | CompletionSendError::OwnerThread) => {
            // The bounded completion queue is full. Hand the completion to a
            // short-lived helper thread so the owning thread never blocks on
            // its own channel; the promise settles as soon as the queue
            // drains on a later poll.
            let sender = sender.clone();
            let _ = thread::Builder::new()
                .name("sinter-body-send".to_owned())
                .spawn(move || {
                    let _ = sender.fulfill(promise_id, value);
                });
        }
    }
}

/// Registry of open body pipes, stored as an `OpState` extension so its drop
/// closes every pipe (waking blocked workers) when the runtime shuts down.
struct BodyStreams {
    next_id: AtomicU32,
    active: Mutex<HashMap<u32, Arc<BodyPipe>>>,
}

impl BodyStreams {
    fn new() -> Self {
        Self {
            next_id: AtomicU32::new(1),
            active: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u32, Arc<BodyPipe>>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn insert(&self, pipe: Arc<BodyPipe>) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(id, pipe);
        id
    }

    fn get(&self, id: u32) -> Option<Arc<BodyPipe>> {
        self.lock().get(&id).cloned()
    }

    fn remove(&self, id: u32) -> bool {
        let removed = self.lock().remove(&id);
        match removed {
            Some(pipe) => {
                pipe.close();
                true
            }
            None => false,
        }
    }

    fn len(&self) -> usize {
        self.lock().len()
    }
}

impl Drop for BodyStreams {
    fn drop(&mut self) {
        let pipes: Vec<Arc<BodyPipe>> = {
            let mut active = self.lock();
            active.drain().map(|(_, pipe)| pipe).collect()
        };
        for pipe in pipes {
            pipe.close();
        }
    }
}

// ---------------------------------------------------------------- ops -------

/// Starts one HTTP exchange on a worker thread and settles a pending promise
/// bound to the request's abort handle. The completion frame carries the
/// response metadata (including the body stream id, if the response has a
/// body); body bytes arrive later through `op_body_read`.
///
/// Arguments (all validated here, before anything is spawned):
/// 0. `url` — absolute `http://`/`https://` URL without credentials;
/// 1. `method` — a valid HTTP token, not a forbidden method;
/// 2. `headers_json` — JSON array of `[name, value]` pairs (the Fetch guards
///    already ran on the JS side; re-validated here);
/// 3. `body_wire` — optional Latin-1 wire string, one char per body byte;
/// 4. `handle_rid` — rid of the dedicated `AbortHandle` resource;
/// 5. `redirect` — `follow`, `error` or `manual`.
fn op_fetch(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let url_text = invocation.arg_string(0)?;
    let method = invocation.arg_string(1)?;
    let headers_json = invocation.arg_string(2)?;
    let body_wire = invocation.arg_optional_string(3)?;
    let handle_rid = invocation.arg_u32(4)?;
    let redirect_text = invocation.arg_string(5)?;

    let url =
        Url::parse(&url_text).map_err(|_| OpError::type_error("fetch failed: invalid URL"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(OpError::type_error(
            "fetch failed: URL must not include credentials",
        ));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(OpError::type_error(format!(
            "fetch failed: scheme '{}' is not supported (only http:// and https://)",
            url.scheme()
        )));
    }
    let permissions = state.permissions_shared();
    check_url(&permissions, &url).map_err(OpError::permission_denied)?;
    let method = validate_method(&method)?;
    let headers = parse_headers(&headers_json)?;
    let body = match body_wire {
        Some(wire) => Some(decode_wire_bytes(&wire)?),
        None => None,
    };
    let redirect = RedirectMode::parse(&redirect_text)?;
    let handle = state
        .get::<AbortHandle>(handle_rid)
        .cloned()
        .ok_or(OpError::ResourceNotFound { rid: handle_rid })?;
    let agent = fetch_agent(state);
    let streams = body_streams(state);

    let promise_id = invocation.create_pending_promise_with_abort(handle.clone())?;
    let sender = invocation.completion_sender().clone();
    let pipe = Arc::new(BodyPipe::new(sender.clone()));
    let job = FetchJob {
        url,
        method,
        headers,
        body,
        redirect,
        permissions,
    };
    let worker_handle = handle.clone();
    let worker_streams = Arc::downgrade(&streams);
    let spawned = thread::Builder::new()
        .name("sinter-fetch".to_owned())
        .spawn(move || {
            run_fetch(
                agent,
                job,
                worker_handle,
                sender,
                promise_id,
                pipe,
                worker_streams,
            );
        });
    if let Err(error) = spawned {
        // The pending promise was already registered; reject it through the
        // completion channel so it never stays pending (the JS settlement
        // handler then closes the request handle).
        let _ = invocation.completion_sender().try_reject(
            promise_id,
            CompletionError::type_error(format!(
                "fetch failed: cannot spawn worker thread: {error}"
            )),
        );
    }
    Ok(OpResult::Async { promise_id })
}

/// Reads the next frame from the body pipe `stream_id` (argument 0). The
/// pending promise is cancellable so `op_body_close` can abort a waiting read
/// when the JS stream is cancelled or the request is aborted.
fn op_body_read(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let stream_id = invocation.arg_u32(0)?;
    let streams =
        existing_body_streams(state).ok_or(OpError::ResourceNotFound { rid: stream_id })?;
    let pipe = streams
        .get(stream_id)
        .ok_or(OpError::ResourceNotFound { rid: stream_id })?;
    let (promise_id, handle) = invocation.create_cancellable_pending_promise()?;
    match pipe.request_read(promise_id, handle) {
        ReadDecision::Waiting => {}
        ReadDecision::Frame(frame) => {
            deliver_immediate(invocation.completion_sender(), promise_id, frame);
        }
        ReadDecision::Reject(error) => {
            let _ = invocation.completion_sender().try_reject(promise_id, error);
        }
    }
    Ok(OpResult::Async { promise_id })
}

/// Reads the whole body of the body pipe `stream_id` (argument 0) in one
/// completion: every buffered chunk concatenated plus the terminal outcome.
/// Resolves with the raw body bytes (no frame tag) on EOF and rejects with a
/// `TypeError` on a mid-body failure. A cancellable promise like
/// `op_body_read`, so `op_body_close` aborts a pending whole-body read too.
///
/// This is the fast path behind `Response.json()`/`text()`/`arrayBuffer()` on
/// network bodies: one cross-thread completion instead of one per body frame.
fn op_body_read_all(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let stream_id = invocation.arg_u32(0)?;
    let streams =
        existing_body_streams(state).ok_or(OpError::ResourceNotFound { rid: stream_id })?;
    let pipe = streams
        .get(stream_id)
        .ok_or(OpError::ResourceNotFound { rid: stream_id })?;
    let (promise_id, handle) = invocation.create_cancellable_pending_promise()?;
    match pipe.request_read_all(promise_id, handle) {
        ReadDecision::Waiting => {}
        ReadDecision::Frame(frame) => {
            deliver_immediate(invocation.completion_sender(), promise_id, frame);
        }
        ReadDecision::Reject(error) => {
            let _ = invocation.completion_sender().try_reject(promise_id, error);
        }
    }
    Ok(OpResult::Async { promise_id })
}

/// Closes the body pipe `stream_id` (argument 0), returning whether a pipe
/// was open. Idempotent: the JS stream calls it on EOF, error, cancel and
/// abort.
fn op_body_close(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let stream_id = invocation.arg_u32(0)?;
    let removed = existing_body_streams(state).is_some_and(|streams| streams.remove(stream_id));
    Ok(OpResult::Sync(Value::from_bool(removed)))
}

/// Number of body pipes still open (diagnostics and leak assertions).
fn op_body_stream_count(
    state: &mut OpState,
    _: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let count = existing_body_streams(state).map_or(0, |streams| streams.len());
    let count = count.min(i32::MAX as usize) as i32;
    Ok(OpResult::Sync(Value::from_i32(count)))
}

// ------------------------------------------------------------- request ------

fn is_tchar(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

/// Accepts any HTTP token except the Fetch-forbidden methods. `Request` has
/// already normalized the method; this is defense in depth for direct op
/// calls.
fn validate_method(method: &str) -> Result<String, OpError> {
    if method.is_empty() || !method.bytes().all(is_tchar) {
        return Err(OpError::type_error("fetch failed: invalid request method"));
    }
    let upper = method.to_ascii_uppercase();
    if matches!(upper.as_str(), "CONNECT" | "TRACE" | "TRACK") {
        return Err(OpError::type_error(format!(
            "fetch failed: forbidden request method '{method}'"
        )));
    }
    Ok(method.to_owned())
}

fn parse_headers(json_text: &str) -> Result<Vec<(String, String)>, OpError> {
    let pairs: Vec<(String, String)> = serde_json::from_str(json_text)
        .map_err(|_| OpError::type_error("fetch failed: malformed header list"))?;
    for (name, value) in &pairs {
        validate_request_header(name, value)?;
    }
    Ok(pairs)
}

/// Header names are ASCII tokens; values are ByteStrings (no NUL, CR, LF or
/// other control characters except HTAB). `Request`'s headers guard already
/// enforces this; re-checking keeps direct op calls from injecting CRLF into
/// the request.
fn validate_request_header(name: &str, value: &str) -> Result<(), OpError> {
    if name.is_empty() || !name.bytes().all(is_tchar) {
        return Err(OpError::type_error(format!(
            "fetch failed: invalid header name '{name}'"
        )));
    }
    for ch in value.chars() {
        let code = ch as u32;
        let invalid = code > 0xff
            || code == 0
            || code == u32::from(b'\r')
            || code == u32::from(b'\n')
            || code == 0x7f
            || (code < 0x20 && code != u32::from(b'\t'));
        if invalid {
            return Err(OpError::type_error(format!(
                "fetch failed: invalid value for header '{name}'"
            )));
        }
    }
    Ok(())
}

/// Decodes the Latin-1 wire string the JS side builds for body bytes: every
/// char code 0..=255 is one byte. Until the synchronous bytes bridge (gap #3)
/// lands this is how binary request bodies cross the op boundary.
fn decode_wire_bytes(wire: &str) -> Result<Vec<u8>, OpError> {
    let mut bytes = Vec::with_capacity(wire.len());
    for ch in wire.chars() {
        let code = ch as u32;
        if code > 0xff {
            return Err(OpError::type_error(
                "fetch failed: request body is not a byte string",
            ));
        }
        bytes.push(code as u8);
    }
    Ok(bytes)
}

/// Hop-by-hop and framing headers the client owns: dropped from the caller's
/// list so a direct op call cannot smuggle a second `content-length` or a
/// `host` override into the request.
fn is_client_owned_header(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "content-length"
            | "transfer-encoding"
            | "keep-alive"
            | "upgrade"
            | "te"
            | "trailer"
            | "proxy-connection"
            | "expect"
    )
}

// ------------------------------------------------------------- redirect -----

#[derive(Clone, Copy, PartialEq, Eq)]
enum RedirectMode {
    Follow,
    Error,
    Manual,
}

impl RedirectMode {
    fn parse(text: &str) -> Result<Self, OpError> {
        match text {
            "follow" => Ok(Self::Follow),
            "error" => Ok(Self::Error),
            "manual" => Ok(Self::Manual),
            _ => Err(OpError::type_error(format!(
                "fetch failed: invalid redirect mode '{text}'"
            ))),
        }
    }
}

struct FetchJob {
    url: Url,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    redirect: RedirectMode,
    /// Shared read-only permission snapshot obtained from the runtime's
    /// `OpState`. Cloning the `Arc` per request does not copy the rule sets.
    /// The worker checks every redirect hop before it sends a request.
    permissions: Arc<Permissions>,
}

/// Resolves `url`'s host and effective port (default ports normalized) into a
/// [`NetTarget`].
///
/// Fails closed: a URL without a host or with a host/port the policy type
/// cannot represent is reported as denied.
fn target_for_url(url: &Url) -> Result<NetTarget, PermissionDenied> {
    let host = url
        .host_str()
        .ok_or_else(|| PermissionDenied::new(url.to_string(), DenyReason::DefaultDeny))?;
    NetTarget::with_scheme(url.scheme(), host, url.port())
        .map_err(|_| PermissionDenied::new(url.to_string(), DenyReason::DefaultDeny))
}

/// Checks `url`'s literal host/port against `permissions` and returns the
/// resolved target (used for the resolved-address deny check).
fn check_url(permissions: &Permissions, url: &Url) -> Result<NetTarget, PermissionDenied> {
    let target = target_for_url(url)?;
    permissions.check_net(&target)?;
    Ok(target)
}

/// Evaluates IP-literal deny rules against the addresses a domain host
/// resolves to. Runs on the fetch worker thread because DNS resolution can
/// block.
///
/// Only called when the deny set contains IP rules. A resolution failure is
/// left for the transport to report as a network error (it cannot connect
/// anywhere); domain deny rules are already covered by literal matching.
fn check_resolved_deny(
    permissions: &Permissions,
    url: &Url,
    target: &NetTarget,
) -> Result<(), PermissionDenied> {
    let net = permissions.net();
    if !net.deny_checks_resolved_addresses() {
        return Ok(());
    }
    let Some(Host::Domain(domain)) = url.host() else {
        return Ok(());
    };
    let Ok(addresses) = (domain, target.port()).to_socket_addrs() else {
        return Ok(());
    };
    let addresses: Vec<IpAddr> = addresses.map(|address| address.ip()).collect();
    if net.denies_resolved(&addresses, target.port()) {
        return Err(PermissionDenied::new(
            target.to_string(),
            DenyReason::ExplicitDeny,
        ));
    }
    Ok(())
}

/// Complete per-hop authorization used by the worker for redirect targets:
/// literal host/port policy plus the resolved-address deny check.
fn authorize_hop(permissions: &Permissions, url: &Url) -> Result<(), PermissionDenied> {
    let target = check_url(permissions, url)?;
    check_resolved_deny(permissions, url, &target)
}

// -------------------------------------------------------------- worker ------

fn run_fetch(
    agent: ureq::Agent,
    job: FetchJob,
    handle: AbortHandle,
    sender: CompletionSender,
    promise_id: u32,
    pipe: Arc<BodyPipe>,
    streams: Weak<BodyStreams>,
) {
    let outcome = fetch_blocking(&agent, &job, &handle);
    if handle.is_aborted() {
        let _ = sender.reject(
            promise_id,
            CompletionError::abort("The operation was aborted"),
        );
        return;
    }
    let response = match outcome {
        Ok(response) => response,
        Err(FetchFailure::Aborted) => {
            let _ = sender.reject(
                promise_id,
                CompletionError::abort("The operation was aborted"),
            );
            return;
        }
        Err(FetchFailure::PermissionDenied(denied)) => {
            let _ = sender.reject(promise_id, CompletionError::permission_denied(denied));
            return;
        }
        Err(FetchFailure::Network(message)) => {
            let _ = sender.reject(
                promise_id,
                CompletionError::type_error(format!("fetch failed: {message}")),
            );
            return;
        }
    };

    // A body response registers its pipe only once the final headers exist:
    // a fetch that fails earlier leaves no registry entry behind.
    let stream_id = if response.body_null {
        None
    } else {
        match streams.upgrade() {
            Some(registry) => Some(registry.insert(Arc::clone(&pipe))),
            None => {
                let _ = sender.reject(
                    promise_id,
                    CompletionError::type_error("fetch failed: runtime is shutting down"),
                );
                return;
            }
        }
    };
    let payload = match encode_response(&response, stream_id) {
        Ok(payload) => payload,
        Err(message) => {
            if let Some(id) = stream_id
                && let Some(registry) = streams.upgrade()
            {
                registry.remove(id);
            }
            let _ = sender.reject(promise_id, CompletionError::type_error(message));
            return;
        }
    };
    if sender
        .fulfill(promise_id, CompletionValue::Bytes(payload))
        .is_err()
    {
        // The runtime was dropped while the response was in flight: release
        // the registry entry so no pipe outlives the runtime.
        if let Some(id) = stream_id
            && let Some(registry) = streams.upgrade()
        {
            registry.remove(id);
        }
        return;
    }
    let Some(reader) = response.reader else {
        return;
    };
    pump_body(reader, &pipe, &handle);
}

/// Streams the final response body into `pipe` in 32 KiB chunks until EOF,
/// error, the 64 MiB cap, abort or a JS close.
fn pump_body(mut reader: BodyReader, pipe: &BodyPipe, handle: &AbortHandle) {
    let mut chunk = vec![0u8; BODY_READ_CHUNK_BYTES];
    let mut total: usize = 0;
    loop {
        if pipe.is_closed() {
            return;
        }
        if handle.is_aborted() {
            pipe.deliver_terminal(BodyTerminal::Error("The operation was aborted".to_owned()));
            return;
        }
        let read = match reader.read(&mut chunk) {
            Ok(0) => {
                pipe.deliver_terminal(BodyTerminal::Eof);
                return;
            }
            Ok(read) => read,
            Err(error) => {
                pipe.deliver_terminal(BodyTerminal::Error(error.to_string()));
                return;
            }
        };
        total = total.saturating_add(read);
        if total > MAX_RESPONSE_BODY_BYTES {
            pipe.deliver_terminal(BodyTerminal::Error(format!(
                "response body exceeds {MAX_RESPONSE_BODY_BYTES} bytes"
            )));
            return;
        }
        let bytes = Bytes::copy_from_slice(&chunk[..read]);
        if !pipe.deliver_chunk(bytes) {
            return;
        }
    }
}

/// One HTTP exchange plus redirect handling. Returns the final response
/// headers with an unread body reader; bodies of intermediate redirect
/// responses are dropped.
fn fetch_blocking(
    agent: &ureq::Agent,
    job: &FetchJob,
    handle: &AbortHandle,
) -> Result<FetchedResponse, FetchFailure> {
    let mut url = job.url.clone();
    let mut method = job.method.clone();
    let mut headers = job.headers.clone();
    let mut body = job.body.clone();
    let mut redirected = false;
    let mut redirects = 0usize;

    // The initial URL's literal host/port policy was already checked by
    // `op_fetch` before this worker was spawned; only the resolved-address
    // deny check (blocking DNS) is deferred to the worker thread.
    let initial_target = target_for_url(&url).map_err(FetchFailure::PermissionDenied)?;
    check_resolved_deny(&job.permissions, &url, &initial_target)
        .map_err(FetchFailure::PermissionDenied)?;

    loop {
        if handle.is_aborted() {
            return Err(FetchFailure::Aborted);
        }
        // Every hop is authorized exactly once before its request is sent:
        // the initial URL above and each redirect target below in the
        // `Follow` branch, so an allowed first hop cannot redirect into an
        // unauthorized port or host.
        let outcome = send_once(agent, &url, &method, &headers, body.as_deref(), handle)?;
        let is_redirect = matches!(outcome.status, 301 | 302 | 303 | 307 | 308);
        let location = if is_redirect {
            header_value(&outcome.headers, "location").map(str::to_owned)
        } else {
            None
        };
        let Some(location) = location else {
            return Ok(outcome.into_response(&url, &method, redirected));
        };
        match job.redirect {
            RedirectMode::Manual => {
                return Ok(outcome.into_response(&url, &method, redirected));
            }
            RedirectMode::Error => {
                return Err(FetchFailure::network("unexpected redirect"));
            }
            RedirectMode::Follow => {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(FetchFailure::network("too many redirects"));
                }
                let next = url
                    .join(&location)
                    .map_err(|_| FetchFailure::network("invalid redirect location"))?;
                if next.username() != "" || next.password().is_some() {
                    return Err(FetchFailure::network(
                        "redirect URL must not include credentials",
                    ));
                }
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(FetchFailure::network(format!(
                        "redirect to unsupported scheme '{}'",
                        next.scheme()
                    )));
                }
                if let Err(denied) = authorize_hop(&job.permissions, &next) {
                    // Drop the unread intermediate response so its connection
                    // is closed rather than reused, then fail the fetch.
                    drop(outcome);
                    return Err(FetchFailure::PermissionDenied(denied));
                }
                if origin_of(&url) != origin_of(&next) {
                    headers.retain(|(name, _)| {
                        !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "authorization" | "cookie" | "proxy-authorization"
                        )
                    });
                }
                // Fetch Standard method/body rewrite on redirect:
                //  * 303 turns any non-GET/HEAD method into GET;
                //  * 301/302 turn POST into GET;
                //  * 307/308 replay the original method and body.
                let rewrite_to_get = (outcome.status == 303 && method != "GET" && method != "HEAD")
                    || (matches!(outcome.status, 301 | 302) && method == "POST");
                if rewrite_to_get {
                    method = "GET".to_owned();
                    body = None;
                    headers.retain(|(name, _)| {
                        !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "content-type"
                                | "content-length"
                                | "content-encoding"
                                | "content-language"
                                | "content-location"
                        )
                    });
                }
                // Dropping the hop's body reader without reading closes the
                // connection instead of returning it to the pool.
                drop(outcome);
                url = next;
                redirected = true;
            }
        }
    }
}

struct FetchedResponse {
    status: u16,
    status_text: String,
    url: String,
    redirected: bool,
    headers: Vec<(String, String)>,
    body_null: bool,
    reader: Option<BodyReader>,
}

struct HopResponse {
    status: u16,
    status_text: String,
    headers: Vec<(String, String)>,
    reader: BodyReader,
}

impl HopResponse {
    fn into_response(self, url: &Url, method: &str, redirected: bool) -> FetchedResponse {
        let body_null = method == "HEAD" || matches!(self.status, 101 | 204 | 205 | 304);
        FetchedResponse {
            status: self.status,
            status_text: self.status_text,
            url: url.to_string(),
            redirected,
            headers: self.headers,
            body_null,
            reader: if body_null { None } else { Some(self.reader) },
        }
    }
}

/// Origin triple used to decide whether a redirect leaves the origin (and
/// therefore must drop credential-bearing headers).
fn origin_of(url: &Url) -> (&str, &str, Option<u16>) {
    (
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.port_or_known_default(),
    )
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

enum FetchFailure {
    Aborted,
    Network(String),
    PermissionDenied(PermissionDenied),
}

impl FetchFailure {
    fn network(message: impl Into<String>) -> Self {
        Self::Network(message.into())
    }
}

// -------------------------------------------------------------- ureq hop ----

/// Sends one request through ureq and returns the response headers with the
/// body still unread.
///
/// `ureq::Agent` has redirects disabled, so 3xx comes back as an ordinary
/// response and the redirect policy stays in [`fetch_blocking`]. 4xx/5xx are
/// ordinary HTTP responses too: ureq reports them as `Error::Status` carrying
/// the full response, which is unwrapped here. Only transport failures (DNS,
/// connect, TLS, parse, timeout) become `FetchFailure::Network`.
fn send_once(
    agent: &ureq::Agent,
    url: &Url,
    method: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    handle: &AbortHandle,
) -> Result<HopResponse, FetchFailure> {
    if handle.is_aborted() {
        return Err(FetchFailure::Aborted);
    }
    let mut request = agent.request(method, url.as_str());
    for (name, value) in headers {
        if is_client_owned_header(&name.to_ascii_lowercase()) {
            continue;
        }
        request = request.set(name, value);
    }
    let result = match body {
        Some(bytes) => request.send_bytes(bytes),
        None => request.call(),
    };
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(ureq::Error::Transport(transport)) => {
            return Err(FetchFailure::Network(transport.to_string()));
        }
    };

    let status = response.status();
    let status_text = response.status_text().to_owned();
    // ureq exposes header values per name (`all`); `headers_names` lists the
    // names in arrival order with duplicates, so dedupe first and then copy
    // each name's values (repeated headers stay separate list entries).
    let names = response.headers_names();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut response_headers: Vec<(String, String)> = Vec::new();
    for name in &names {
        if !seen.insert(name.as_str()) {
            continue;
        }
        for value in response.all(name) {
            response_headers.push((name.clone(), value.to_owned()));
        }
    }
    let reader = response.into_reader();
    Ok(HopResponse {
        status,
        status_text,
        headers: response_headers,
        reader,
    })
}

// ------------------------------------------------------------- encoding -----

/// Encodes the response metadata as the `CompletionValue::Bytes` frame the
/// JS wrapper decodes: `u32` big-endian metadata length plus UTF-8 JSON
/// metadata. `bodyStream` is the body pipe id, or `null` for a null body.
fn encode_response(response: &FetchedResponse, stream_id: Option<u32>) -> Result<Bytes, String> {
    let meta = json!({
        "status": response.status,
        "statusText": response.status_text,
        "url": response.url,
        "redirected": response.redirected,
        "bodyNull": response.body_null,
        "bodyStream": stream_id,
        "headers": response.headers,
    })
    .to_string();
    let meta_len = u32::try_from(meta.len())
        .map_err(|_| "fetch failed: response metadata too large".to_owned())?;
    let mut payload = Vec::with_capacity(4 + meta.len());
    payload.extend_from_slice(&meta_len.to_be_bytes());
    payload.extend_from_slice(meta.as_bytes());
    Ok(Bytes::from(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sinter_core::{DenyReason, NetPermissions, NetRuleSet};

    fn policy(allow: &str, deny: &str) -> Permissions {
        let parse = |rules: &str| {
            if rules.is_empty() {
                NetRuleSet::empty()
            } else {
                NetRuleSet::parse_list(rules).expect("valid rules")
            }
        };
        Permissions::deny_all().with_net(NetPermissions::new(parse(allow), parse(deny)))
    }

    #[test]
    fn check_url_accepts_underscore_hosts_and_respects_default_deny() {
        let url = Url::parse("http://my_host:8080/path").expect("underscore host URL");
        assert!(check_url(&Permissions::allow_all(), &url).is_ok());
        let denied = check_url(&Permissions::deny_all(), &url).expect_err("default deny");
        assert_eq!(denied.reason(), DenyReason::DefaultDeny);
        let allowed = policy("my_host:8080", "");
        assert!(check_url(&allowed, &url).is_ok());
    }

    #[test]
    fn authorize_hop_folds_equivalent_ip_literals_into_the_policy() {
        let deny_loopback = policy("*", "127.0.0.1");
        for literal in [
            "http://127.0.0.1:8080/a",
            "http://[::ffff:127.0.0.1]:8080/a",
            "http://[::ffff:7f00:1]:8080/a",
            "http://[::127.0.0.1]:8080/a",
            "http://0.0.0.0:8080/a",
        ] {
            let url = Url::parse(literal).expect("URL");
            let denied = authorize_hop(&deny_loopback, &url)
                .expect_err(&format!("{literal} must be denied"));
            assert_eq!(denied.reason(), DenyReason::ExplicitDeny, "{literal}");
        }

        let allow_loopback = policy("127.0.0.1:8080", "");
        let mapped = Url::parse("http://[::ffff:127.0.0.1]:8080/a").expect("URL");
        assert!(authorize_hop(&allow_loopback, &mapped).is_ok());
        let deny_mapped = policy("*", "[::ffff:127.0.0.1]");
        let plain = Url::parse("http://127.0.0.1:8080/a").expect("URL");
        assert_eq!(
            authorize_hop(&deny_mapped, &plain).unwrap_err().reason(),
            DenyReason::ExplicitDeny
        );
    }
}
