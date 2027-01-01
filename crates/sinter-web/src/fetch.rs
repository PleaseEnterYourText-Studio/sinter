//! `fetch` — the Week-4 Step 2c HTTP bridge.
//!
//! Two ops back the JS `fetch()` wrapper (`fetch_bootstrap.js`):
//!
//! * `op_fetch` (async) takes the already-validated request record from
//!   `web.__requestForFetch` — URL, method, a JSON array of `[name, value]`
//!   header pairs, an optional body encoded as a Latin-1 wire string, the rid
//!   of a dedicated per-request `AbortHandle`, and the redirect mode — spawns
//!   a worker thread and runs the HTTP exchange through `ureq`. The
//!   completion payload is `CompletionValue::Bytes`: a 4-byte big-endian
//!   metadata length, a UTF-8 JSON metadata object (`status`, `statusText`,
//!   `url`, `redirected`, `bodyNull`, `headers`) and the raw response body
//!   bytes. The JS wrapper decodes the frame into a `Response` (body bytes
//!   never round-trip through a string);
//! * `op_close_resource` (sync) removes a resource from `OpState`. The JS
//!   wrapper closes the per-request handle rid as soon as the fetch settles,
//!   so a completed fetch leaves no native resource behind.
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
//! Fetch Standard rewrites only POST.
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
//! # rid reclamation responsibilities
//!
//! | Resource | Creator | Normal close | On abort | Runtime drop |
//! |---|---|---|---|---|
//! | per-request `AbortHandle` (rid) | JS `fetch` via `op_new_abort_controller` | closed by the JS wrapper through `op_close_resource` when the fetch settles | same: the wrapper's settlement handler runs after the reaped rejection | destroyed with `OpState`, exactly once |
//! | pending promise | `op_fetch` via `create_pending_promise_with_abort` | removed on settlement | reaped by `poll_event_loop` with an `AbortError` | root released by the pending-table drop |
//! | `ureq::Agent` + pool | `fetch_agent` (first `op_fetch`; extension map entry, not a rid) | never closed — reused by later fetches | same | dropped with `OpState`, closing idle connections |
//! | worker thread | `op_fetch` | exits after sending the completion | sees `is_aborted()`, returns without settling (its completion is ignored if the promise was already reaped) | sender returns `Closed`; worker exits |

use std::collections::HashSet;
use std::io::Read;
use std::thread;
use std::time::Duration;

use ::url::Url;
use bytes::Bytes;
use serde_json::json;
use sinter_core::{
    AbortHandle, CompletionError, CompletionSender, CompletionValue, OpDescriptor, OpError,
    OpInvocation, OpResult, OpState, Value,
};

/// Extension-state key under which the per-runtime `ureq::Agent` (connection
/// pool included) is stored in `OpState`.
const FETCH_AGENT_KEY: &str = "web.fetch_agent";

/// Maximum size of a response body held in memory.
const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;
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

pub(crate) fn descriptors() -> Vec<OpDescriptor> {
    vec![
        OpDescriptor::asynchronous("op_fetch", op_fetch),
        OpDescriptor::sync("op_close_resource", op_close_resource),
    ]
}

/// Removes the resource stored under `rid` (any type) and reports whether one
/// was present. The JS fetch wrapper uses it to close its per-request abort
/// handle when the request settles.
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

/// Starts one HTTP exchange on a worker thread and settles a pending promise
/// bound to the request's abort handle.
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

    let promise_id = invocation.create_pending_promise_with_abort(handle.clone())?;
    let sender = invocation.completion_sender().clone();
    let job = FetchJob {
        url,
        method,
        headers,
        body,
        redirect,
    };
    let worker_handle = handle.clone();
    let spawned = thread::Builder::new()
        .name("sinter-fetch".to_owned())
        .spawn(move || run_fetch(agent, job, worker_handle, sender, promise_id));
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
}

// -------------------------------------------------------------- worker ------

fn run_fetch(
    agent: ureq::Agent,
    job: FetchJob,
    handle: AbortHandle,
    sender: CompletionSender,
    promise_id: u32,
) {
    let outcome = fetch_blocking(&agent, &job, &handle);
    if handle.is_aborted() {
        let _ = sender.reject(
            promise_id,
            CompletionError::abort("The operation was aborted"),
        );
        return;
    }
    match outcome {
        Ok(response) => match encode_response(response) {
            Ok(payload) => {
                let _ = sender.fulfill(promise_id, CompletionValue::Bytes(payload));
            }
            Err(message) => {
                let _ = sender.reject(promise_id, CompletionError::type_error(message));
            }
        },
        Err(FetchFailure::Aborted) => {
            let _ = sender.reject(
                promise_id,
                CompletionError::abort("The operation was aborted"),
            );
        }
        Err(FetchFailure::Network(message)) => {
            let _ = sender.reject(
                promise_id,
                CompletionError::type_error(format!("fetch failed: {message}")),
            );
        }
    }
}

/// One HTTP exchange plus redirect handling. Only the final response body is
/// kept; bodies of intermediate redirect responses are dropped.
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

    loop {
        if handle.is_aborted() {
            return Err(FetchFailure::Aborted);
        }
        let outcome = send_once(agent, &url, &method, &headers, body.as_deref(), handle)?;
        let is_redirect = matches!(outcome.status, 301 | 302 | 303 | 307 | 308);
        let location = if is_redirect {
            header_value(&outcome.headers, "location")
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
                    .join(location)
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
    body: Vec<u8>,
    body_null: bool,
}

struct RawResponse {
    status: u16,
    status_text: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResponse {
    fn into_response(self, url: &Url, method: &str, redirected: bool) -> FetchedResponse {
        let body_null = method == "HEAD" || matches!(self.status, 101 | 204 | 205 | 304);
        FetchedResponse {
            status: self.status,
            status_text: self.status_text,
            url: url.to_string(),
            redirected,
            headers: self.headers,
            body: if body_null { Vec::new() } else { self.body },
            body_null,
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
}

impl FetchFailure {
    fn network(message: impl Into<String>) -> Self {
        Self::Network(message.into())
    }
}

fn io_failure(error: &std::io::Error) -> FetchFailure {
    FetchFailure::Network(error.to_string())
}

// -------------------------------------------------------------- ureq hop ----

/// Sends one request through ureq and reads the whole response body.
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
) -> Result<RawResponse, FetchFailure> {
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

    let body_null = method == "HEAD" || matches!(status, 101 | 204 | 205 | 304);
    let mut body_bytes = Vec::new();
    if !body_null {
        let mut reader = response.into_reader();
        let mut chunk = [0u8; 32 * 1024];
        loop {
            if handle.is_aborted() {
                return Err(FetchFailure::Aborted);
            }
            let read = match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => return Err(io_failure(&error)),
            };
            if body_bytes.len() + read > MAX_RESPONSE_BODY_BYTES {
                return Err(FetchFailure::Network(format!(
                    "response body exceeds {MAX_RESPONSE_BODY_BYTES} bytes"
                )));
            }
            body_bytes.extend_from_slice(&chunk[..read]);
        }
    }
    Ok(RawResponse {
        status,
        status_text,
        headers: response_headers,
        body: body_bytes,
    })
}

// ------------------------------------------------------------- encoding -----

/// Encodes the response as the `CompletionValue::Bytes` frame the JS wrapper
/// decodes: `u32` big-endian metadata length, UTF-8 JSON metadata, raw body
/// bytes.
fn encode_response(response: FetchedResponse) -> Result<Bytes, String> {
    let meta = json!({
        "status": response.status,
        "statusText": response.status_text,
        "url": response.url,
        "redirected": response.redirected,
        "bodyNull": response.body_null,
        "headers": response.headers,
    })
    .to_string();
    let meta_len = u32::try_from(meta.len())
        .map_err(|_| "fetch failed: response metadata too large".to_owned())?;
    let mut payload = Vec::with_capacity(4 + meta.len() + response.body.len());
    payload.extend_from_slice(&meta_len.to_be_bytes());
    payload.extend_from_slice(meta.as_bytes());
    payload.extend_from_slice(&response.body);
    Ok(Bytes::from(payload))
}
