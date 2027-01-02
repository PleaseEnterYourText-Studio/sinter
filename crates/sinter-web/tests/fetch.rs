//! Week-4 Step 2c acceptance tests: global `fetch()` over the ureq transport.
//!
//! Each test drives a local `TcpListener` test server that records the
//! requests it receives and replies with raw HTTP bytes, so the assertions
//! cover what actually crosses the wire (method, headers, body, redirect
//! hops) as well as the JS-visible `Response`.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sinter_core::{NetPermissions, NetRuleSet, Permissions, RuntimeCore, RuntimeOptions, Value};
use sinter_web::WebExtension;

fn runtime() -> RuntimeCore {
    runtime_with(Permissions::allow_all())
}

fn runtime_with(permissions: Permissions) -> RuntimeCore {
    let mut core = RuntimeCore::with_options(RuntimeOptions::new().with_permissions(permissions))
        .expect("runtime");
    core.register_extension(WebExtension).expect("register web");
    core
}

fn net_runtime(allow: &str, deny: &str) -> RuntimeCore {
    let allow = if allow.is_empty() {
        NetRuleSet::empty()
    } else {
        NetRuleSet::parse_list(allow).expect("valid allow rules")
    };
    let deny = if deny.is_empty() {
        NetRuleSet::empty()
    } else {
        NetRuleSet::parse_list(deny).expect("valid deny rules")
    };
    runtime_with(Permissions::deny_all().with_net(NetPermissions::new(allow, deny)))
}

fn eval(core: &mut RuntimeCore, source: &str) -> Value {
    core.eval_script("fetch_test.js", source).expect("eval")
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = eval(core, source);
    core.value_to_string(value).expect("to string")
}

/// Polls the event loop until the JS condition evaluates to `true`.
fn poll_until(core: &mut RuntimeCore, condition: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let _ = core.poll_event_loop();
        let value = eval_string(core, condition);
        if value == "true" {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for `{condition}` (value={value}, error={})",
            eval_string(core, "globalThis.error || ''"),
        );
        thread::sleep(Duration::from_millis(10));
    }
}

// --------------------------------------------------------- test server -----

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A streaming request handler: reads a request and writes directly to the
/// socket, so tests can flush partial responses and wait on gates.
type RawHandler = dyn Fn(&RecordedRequest, &mut TcpStream) + Send + Sync;

struct TestServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl TestServer {
    fn start(handler: impl Fn(&RecordedRequest) -> Vec<u8> + Send + Sync + 'static) -> Self {
        Self::start_raw(move |request, stream| {
            let response = handler(request);
            if !response.is_empty() {
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        })
    }

    fn start_raw(
        handler: impl Fn(&RecordedRequest, &mut TcpStream) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("server addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<RawHandler> = Arc::new(handler);
        let stop_thread = stop.clone();
        let requests_thread = requests.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let connection_handler = handler.clone();
                        let connection_requests = requests_thread.clone();
                        thread::spawn(move || {
                            if let Some(request) = read_request(&mut stream) {
                                connection_requests
                                    .lock()
                                    .expect("requests lock")
                                    .push(request.clone());
                                connection_handler(&request, &mut stream);
                                let _ = stream.flush();
                            }
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        TestServer {
            addr,
            stop,
            handle: Some(handle),
            requests,
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    /// Waits until the server has recorded at least `count` requests.
    fn wait_for_requests(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.requests().len() < count {
            assert!(Instant::now() < deadline, "server saw fewer requests");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(index) = find_bytes(&buf, b"\r\n\r\n") {
            break index;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(key, _)| key == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Some(RecordedRequest {
        method,
        target,
        headers,
        body,
    })
}

/// A complete `Connection: close` response with `content-length`.
fn response(status: u16, reason: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn redirect(status: u16, location: &str) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} Redirect\r\nlocation: {location}\r\n");
    out.push_str("content-length: 0\r\nconnection: close\r\n\r\n");
    out.into_bytes()
}

// --------------------------------------------------- streaming servers -----

/// A one-shot gate: the server handler blocks until the test opens it.
type Gate = Arc<(Mutex<bool>, Condvar)>;

fn gate() -> Gate {
    Arc::new((Mutex::new(false), Condvar::new()))
}

fn wait_gate(gate: &Gate) {
    let (lock, condvar) = &**gate;
    let mut open = lock.lock().expect("gate lock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !*open {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (guard, _) = condvar.wait_timeout(open, remaining).expect("gate wait");
        open = guard;
    }
}

fn open_gate(gate: &Gate) {
    let (lock, condvar) = &**gate;
    *lock.lock().expect("gate lock") = true;
    condvar.notify_all();
}

// ------------------------------------------------------------- tests ------

#[test]
fn fetch_get_reads_content_length_response_and_immutable_headers() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/hello" => response(
            200,
            "OK",
            &[("content-type", "text/plain"), ("x-custom", "one")],
            b"hello",
        ),
        _ => response(404, "Not Found", &[], b""),
    });
    let url = server.url("/hello");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then(
                (r) => {{
                    out.status = r.status;
                    out.ok = r.ok;
                    out.statusText = r.statusText;
                    out.url = r.url;
                    out.redirected = r.redirected;
                    out.type = r.type;
                    out.contentType = r.headers.get('content-type');
                    out.bodyUsedBefore = r.bodyUsed;
                    try {{
                        r.headers.set('x-custom', 'two');
                        out.immutable = 'no-throw';
                    }} catch (error) {{
                        out.immutable = error.name;
                    }}
                    return r.text().then((text) => {{
                        out.text = text;
                        out.bodyUsedAfter = r.bodyUsed;
                        out.done = true;
                    }});
                }},
                (error) => {{
                    out.error = error.name + ':' + error.message;
                    out.done = true;
                }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    let out = eval_string(&mut core, "JSON.stringify(out)");
    assert!(out.contains(r#""status":200"#), "out={out}");
    assert!(out.contains(r#""ok":true"#), "out={out}");
    assert!(out.contains(r#""statusText":"OK""#), "out={out}");
    assert!(out.contains(&format!(r#""url":"{url}""#)), "out={out}");
    assert!(out.contains(r#""redirected":false"#), "out={out}");
    assert!(out.contains(r#""type":"basic""#), "out={out}");
    assert!(out.contains(r#""contentType":"text/plain""#), "out={out}");
    assert!(out.contains(r#""bodyUsedBefore":false"#), "out={out}");
    assert!(out.contains(r#""immutable":"TypeError""#), "out={out}");
    assert!(out.contains(r#""text":"hello""#), "out={out}");
    assert!(out.contains(r#""bodyUsedAfter":true"#), "out={out}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/hello");
}

#[test]
fn fetch_post_sends_method_headers_and_body() {
    let server = TestServer::start(|request| {
        let x_test = request.header("x-test").unwrap_or("");
        let content_type = request.header("content-type").unwrap_or("");
        let body = String::from_utf8_lossy(&request.body);
        let json = format!(
            "{{\"method\":\"{}\",\"target\":\"{}\",\"xTest\":\"{}\",\"contentType\":\"{}\",\"body\":\"{}\"}}",
            request.method, request.target, x_test, content_type, body
        );
        response(
            200,
            "OK",
            &[("content-type", "application/json")],
            json.as_bytes(),
        )
    });
    let url = server.url("/echo");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.result = '';
            fetch('{url}', {{
                method: 'post',
                headers: {{ 'X-Test': 'abc' }},
                body: 'payload',
            }}).then(
                (r) => r.json().then((v) => {{ globalThis.result = v; globalThis.done = true; }}),
                (error) => {{ globalThis.error = error.name + ':' + error.message; globalThis.done = true; }},
            );
            "#
        ),
    );
    poll_until(
        &mut core,
        "globalThis.done === true",
        Duration::from_secs(5),
    );
    let json = eval_string(&mut core, "JSON.stringify(result)");
    assert!(json.contains(r#""method":"POST""#), "json={json}");
    assert!(json.contains(r#""target":"/echo""#), "json={json}");
    assert!(json.contains(r#""xTest":"abc""#), "json={json}");
    assert!(
        json.contains(r#""contentType":"text/plain;charset=UTF-8""#),
        "json={json}"
    );
    assert!(json.contains(r#""body":"payload""#), "json={json}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].body, b"payload");
    assert_eq!(requests[0].header("x-test"), Some("abc"));
}

#[test]
fn fetch_sends_byte_bodies_and_utf8_strings() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/echo" => response(200, "OK", &[], &request.body),
        _ => response(404, "Not Found", &[], b""),
    });
    let url = server.url("/echo");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.results = {{}};
            globalThis.binary = new Uint8Array([0, 1, 255, 128, 65]);
            fetch('{url}', {{ method: 'POST', body: globalThis.binary }}).then(
                (r) => r.bytes().then((b) => {{ results.binary = [...b].join(','); }}),
                (error) => {{ results.binaryError = error.message; }},
            );
            fetch('{url}', {{ method: 'POST', body: '你好' }}).then(
                (r) => r.text().then((t) => {{ results.utf8 = t; }}),
                (error) => {{ results.utf8Error = error.message; }},
            );
            fetch('{url}', {{
                method: 'POST',
                body: new Uint8Array([116, 121, 112, 101, 100]),
            }}).then(
                (r) => r.text().then((t) => {{ results.typed = t; }}),
                (error) => {{ results.typedError = error.message; }},
            );
            "#
        ),
    );
    poll_until(
        &mut core,
        "results.binary !== undefined && results.utf8 !== undefined && results.typed !== undefined",
        Duration::from_secs(5),
    );
    assert_eq!(eval_string(&mut core, "results.binary"), "0,1,255,128,65");
    assert_eq!(eval_string(&mut core, "results.utf8"), "你好");
    assert_eq!(eval_string(&mut core, "results.typed"), "typed");
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let bodies: Vec<&[u8]> = requests.iter().map(|r| r.body.as_slice()).collect();
    assert!(bodies.contains(&[0u8, 1, 255, 128, 65].as_slice()));
    assert!(bodies.contains(&"你好".as_bytes()));
    assert!(bodies.contains(&b"typed".as_slice()));
}

#[test]
fn fetch_reads_chunked_and_close_delimited_bodies() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/chunked" => {
            let mut out =
                b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ncontent-type: text/plain\r\nconnection: close\r\n\r\n".to_vec();
            out.extend_from_slice(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n");
            out
        }
        "/eof" => b"HTTP/1.0 200 OK\r\ncontent-type: text/plain\r\n\r\nclose-delimited".to_vec(),
        _ => response(404, "Not Found", &[], b""),
    });
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.result = {{}};
            fetch('{}').then(
                (r) => r.text().then((t) => {{ result.chunked = t; }}),
                (e) => {{ result.chunkedError = e.message; }},
            );
            fetch('{}').then(
                (r) => r.text().then((t) => {{ result.eof = t; }}),
                (e) => {{ result.eofError = e.message; }},
            );
            "#,
            server.url("/chunked"),
            server.url("/eof")
        ),
    );
    poll_until(
        &mut core,
        "result.chunked !== undefined && result.eof !== undefined",
        Duration::from_secs(5),
    );
    assert_eq!(eval_string(&mut core, "result.chunked"), "hello world");
    assert_eq!(eval_string(&mut core, "result.eof"), "close-delimited");
}

#[test]
fn fetch_decodes_gzip_responses_and_drops_content_encoding() {
    // gzip("hello gzip") with mtime 0, generated once and pinned here.
    const GZIP_BODY: [u8; 30] = [
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xcb, 0x48, 0xcd, 0xc9, 0xc9,
        0x57, 0x48, 0xaf, 0xca, 0x2c, 0x00, 0x00, 0x19, 0x6a, 0xd2, 0xdf, 0x0a, 0x00, 0x00, 0x00,
    ];
    let server = TestServer::start(move |_| {
        response(
            200,
            "OK",
            &[("content-encoding", "gzip"), ("content-type", "text/plain")],
            &GZIP_BODY,
        )
    });
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            fetch('{}').then(
                (r) => r.text().then((text) => {{
                    globalThis.text = text;
                    globalThis.encoding = r.headers.get('content-encoding') === null ? 'absent' : 'present';
                    globalThis.length = r.headers.get('content-length') === null ? 'absent' : 'present';
                    globalThis.done = true;
                }}),
                (error) => {{ globalThis.error = error.name + ':' + error.message; globalThis.done = true; }},
            );
            "#,
            server.url("/gzip")
        ),
    );
    poll_until(
        &mut core,
        "globalThis.done === true",
        Duration::from_secs(5),
    );
    assert_eq!(eval_string(&mut core, "globalThis.text"), "hello gzip");
    assert_eq!(eval_string(&mut core, "globalThis.encoding"), "absent");
    assert_eq!(eval_string(&mut core, "globalThis.length"), "absent");
}

#[test]
fn fetch_follows_redirects_with_fetch_method_rules() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/r302-post" => redirect(302, "/echo"),
        "/r303-put" => redirect(303, "/echo"),
        "/r307-put" => redirect(307, "/echo"),
        "/r308-post" => redirect(308, "/echo"),
        "/echo" => {
            let body = String::from_utf8_lossy(&request.body);
            let json = format!(
                "{{\"method\":\"{}\",\"body\":\"{}\",\"contentType\":\"{}\"}}",
                request.method,
                body,
                request.header("content-type").unwrap_or("")
            );
            response(
                200,
                "OK",
                &[("content-type", "application/json")],
                json.as_bytes(),
            )
        }
        _ => response(404, "Not Found", &[], b""),
    });
    let base = server.base();
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            globalThis.TOTAL = 4;
            globalThis.count = 0;
            function track(name, promise) {{
                promise.then(
                    (r) => r.json().then((v) => {{
                        v.url = r.url;
                        v.redirected = r.redirected;
                        v.status = r.status;
                        out[name] = v;
                        count += 1;
                    }}),
                    (error) => {{
                        out[name] = {{ error: error.name + ':' + error.message }};
                        count += 1;
                    }},
                );
            }}
            track('post302', fetch('{base}/r302-post', {{ method: 'POST', body: 'abc', headers: {{ 'content-type': 'text/x-custom' }} }}));
            track('put303', fetch('{base}/r303-put', {{ method: 'PUT', body: 'abc', headers: {{ 'content-type': 'text/x-custom' }} }}));
            track('put307', fetch('{base}/r307-put', {{ method: 'PUT', body: 'abc', headers: {{ 'content-type': 'text/x-custom' }} }}));
            track('post308', fetch('{base}/r308-post', {{ method: 'POST', body: 'abc', headers: {{ 'content-type': 'text/x-custom' }} }}));
            "#,
            base = base
        ),
    );
    poll_until(&mut core, "count === TOTAL", Duration::from_secs(5));
    let post302 = eval_string(&mut core, "JSON.stringify(out.post302)");
    assert!(post302.contains(r#""method":"GET""#), "post302={post302}");
    assert!(post302.contains(r#""body":"""#), "post302={post302}");
    assert!(post302.contains(r#""contentType":"""#), "post302={post302}");
    assert!(
        post302.contains(&format!(r#""url":"{base}/echo""#)),
        "post302={post302}"
    );
    assert!(
        post302.contains(r#""redirected":true"#),
        "post302={post302}"
    );
    assert!(post302.contains(r#""status":200"#), "post302={post302}");

    let put303 = eval_string(&mut core, "JSON.stringify(out.put303)");
    assert!(put303.contains(r#""method":"GET""#), "put303={put303}");
    assert!(put303.contains(r#""body":"""#), "put303={put303}");

    let put307 = eval_string(&mut core, "JSON.stringify(out.put307)");
    assert!(put307.contains(r#""method":"PUT""#), "put307={put307}");
    assert!(put307.contains(r#""body":"abc""#), "put307={put307}");
    assert!(
        put307.contains(r#""contentType":"text/x-custom""#),
        "put307={put307}"
    );

    let post308 = eval_string(&mut core, "JSON.stringify(out.post308)");
    assert!(post308.contains(r#""method":"POST""#), "post308={post308}");
    assert!(post308.contains(r#""body":"abc""#), "post308={post308}");

    // The server saw the expected hops, including the rewritten GET without a
    // body or content-type and the replayed PUT with its original body.
    let requests = server.requests();
    let echo_requests: Vec<&RecordedRequest> =
        requests.iter().filter(|r| r.target == "/echo").collect();
    assert_eq!(echo_requests.len(), 4);
    let get = echo_requests
        .iter()
        .find(|r| r.method == "GET")
        .expect("rewritten GET hop");
    assert!(get.body.is_empty());
    assert_eq!(get.header("content-type"), None);
    let puts: Vec<&&RecordedRequest> = echo_requests.iter().filter(|r| r.method == "PUT").collect();
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].body, b"abc");
    assert_eq!(puts[0].header("content-type"), Some("text/x-custom"));
    let posts: Vec<&&RecordedRequest> = echo_requests
        .iter()
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].body, b"abc");
}

#[test]
fn fetch_redirect_error_manual_and_loop_limit() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/redir" => redirect(302, "/final"),
        "/final" => response(200, "OK", &[], b"final"),
        _ => redirect(302, "/loop"),
    });
    let redir = server.url("/redir");
    let loop_url = server.url("/loop");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{redir}', {{ redirect: 'error' }}).then(
                () => {{ out.error = 'resolved'; }},
                (error) => {{ out.error = error.name + ':' + error.message; }},
            );
            fetch('{redir}', {{ redirect: 'manual' }}).then(
                (r) => {{
                    out.manual = r.status + '|' + r.headers.get('location') + '|' + r.redirected + '|' + r.url;
                }},
                (error) => {{ out.manual = 'err:' + error.name + ':' + error.message; }},
            );
            fetch('{loop_url}').then(
                (r) => {{ out.loop = 'resolved:' + r.status; }},
                (error) => {{ out.loop = error.name + ':' + error.message; }},
            );
            "#,
            redir = redir,
            loop_url = loop_url
        ),
    );
    poll_until(
        &mut core,
        "out.error !== undefined && out.manual !== undefined && out.loop !== undefined",
        Duration::from_secs(10),
    );
    let error = eval_string(&mut core, "out.error");
    assert!(
        error.starts_with("TypeError:fetch failed: unexpected redirect"),
        "error={error}"
    );
    let manual = eval_string(&mut core, "out.manual");
    assert_eq!(manual, format!("302|/final|false|{redir}"));
    let loop_result = eval_string(&mut core, "out.loop");
    assert!(
        loop_result.starts_with("TypeError:fetch failed: too many redirects"),
        "loop={loop_result}"
    );
    let loop_hops = server
        .requests()
        .iter()
        .filter(|r| r.target == "/loop")
        .count();
    assert_eq!(loop_hops, MAX_TEST_REDIRECT_HOPS);
}

/// The fetch side allows 20 redirects, so the 21st redirect response is the
/// error and exactly 21 requests reach the looping server (the initial one
/// plus 20 followed hops that each answered 302).
const MAX_TEST_REDIRECT_HOPS: usize = 21;

#[test]
fn fetch_cross_origin_redirect_strips_authorization() {
    let target = TestServer::start(|_| response(200, "OK", &[], b"target"));
    let target_url = target.url("/target");
    let origin = TestServer::start(move |request| match request.target.as_str() {
        "/same" => redirect(302, "/target"),
        "/cross" => redirect(302, &target_url),
        "/target" => response(200, "OK", &[], b"same-target"),
        _ => response(404, "Not Found", &[], b""),
    });
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{same}', {{ headers: {{ Authorization: 'Bearer same', 'X-Api-Key': 'k' }} }}).then(
                (r) => r.text().then((t) => {{ out.same = t; }}),
                (e) => {{ out.same = 'err:' + e.message; }},
            );
            fetch('{cross}', {{ headers: {{ Authorization: 'Bearer cross', 'X-Api-Key': 'k' }} }}).then(
                (r) => r.text().then((t) => {{ out.cross = t; }}),
                (e) => {{ out.cross = 'err:' + e.message; }},
            );
            "#,
            same = origin.url("/same"),
            cross = origin.url("/cross")
        ),
    );
    poll_until(
        &mut core,
        "out.same !== undefined && out.cross !== undefined",
        Duration::from_secs(5),
    );
    assert_eq!(eval_string(&mut core, "out.same"), "same-target");
    assert_eq!(eval_string(&mut core, "out.cross"), "target");

    let same_target = origin
        .requests()
        .into_iter()
        .find(|r| r.target == "/target")
        .expect("same-origin target request");
    assert_eq!(same_target.header("authorization"), Some("Bearer same"));
    assert_eq!(same_target.header("x-api-key"), Some("k"));

    let cross_target = target
        .requests()
        .into_iter()
        .find(|r| r.target == "/target")
        .expect("cross-origin target request");
    assert_eq!(cross_target.header("authorization"), None);
    assert_eq!(cross_target.header("x-api-key"), Some("k"));
}

#[test]
fn fetch_rejects_unsupported_schemes_credentials_and_bad_redirect_targets() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/to-credentials" => redirect(302, "http://user:pass@127.0.0.1:1/steal"),
        "/to-file" => redirect(302, "file:///etc/passwd"),
        "/to-ftp" => redirect(302, "ftp://example.com/file"),
        _ => response(200, "OK", &[], b"ok"),
    });
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            function track(name, promise) {{
                promise.then(
                    () => {{ out[name] = 'resolved'; }},
                    (error) => {{ out[name] = error.name + ':' + error.message; }},
                );
            }}
            track('ftp', fetch('ftp://example.com/file'));
            track('credentials', fetch('http://user:pass@127.0.0.1:1/path'));
            track('redirectCredentials', fetch('{cred}'));
            track('redirectFile', fetch('{file}'));
            track('redirectFtp', fetch('{ftp}'));
            "#,
            cred = server.url("/to-credentials"),
            file = server.url("/to-file"),
            ftp = server.url("/to-ftp")
        ),
    );
    poll_until(
        &mut core,
        "out.ftp !== undefined && out.credentials !== undefined && out.redirectCredentials !== undefined && out.redirectFile !== undefined && out.redirectFtp !== undefined",
        Duration::from_secs(5),
    );
    let ftp = eval_string(&mut core, "out.ftp");
    assert!(
        ftp.starts_with("TypeError:fetch failed: scheme 'ftp' is not supported"),
        "ftp={ftp}"
    );
    let credentials = eval_string(&mut core, "out.credentials");
    assert!(
        credentials.starts_with("TypeError:Request: URL must not include credentials"),
        "credentials={credentials}"
    );
    let redirect_credentials = eval_string(&mut core, "out.redirectCredentials");
    assert!(
        redirect_credentials
            .starts_with("TypeError:fetch failed: redirect URL must not include credentials"),
        "redirectCredentials={redirect_credentials}"
    );
    let redirect_file = eval_string(&mut core, "out.redirectFile");
    assert!(
        redirect_file.starts_with("TypeError:fetch failed: redirect to unsupported scheme 'file'"),
        "redirectFile={redirect_file}"
    );
    let redirect_ftp = eval_string(&mut core, "out.redirectFtp");
    assert!(
        redirect_ftp.starts_with("TypeError:fetch failed: redirect to unsupported scheme 'ftp'"),
        "redirectFtp={redirect_ftp}"
    );
    // The ftp:// URL and the credentialed URL never reached the server.
    assert!(server.requests().iter().all(|r| r.target != "/path"));
}

#[test]
fn fetch_pre_aborted_signal_rejects_without_a_request() {
    let server = TestServer::start(|_| response(200, "OK", &[], b"never"));
    let mut core = runtime();
    let base = server.base();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            globalThis.c = new AbortController();
            c.abort('pre-aborted');
            fetch('{base}/never', {{ signal: c.signal }}).then(
                () => {{ out.pre = 'resolved'; }},
                (error) => {{ out.pre = 'rejected:' + error; }},
            );
            globalThis.d = new AbortController();
            d.abort();
            fetch('{base}/never', {{ signal: d.signal }}).then(
                () => {{ out.def = 'resolved'; }},
                (error) => {{ out.def = error.name + ':' + (error === d.signal.reason); }},
            );
            "#
        ),
    );
    assert_eq!(eval_string(&mut core, "out.pre"), "rejected:pre-aborted");
    assert_eq!(eval_string(&mut core, "out.def"), "AbortError:true");
    let _ = core.poll_event_loop();
    thread::sleep(Duration::from_millis(50));
    assert!(
        server.requests().is_empty(),
        "pre-aborted fetch must not reach the server"
    );
}

#[test]
fn fetch_in_flight_abort_rejects_immediately_with_reason_and_releases_resources() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/slow" => {
            thread::sleep(Duration::from_millis(300));
            response(200, "OK", &[], b"late")
        }
        _ => response(200, "OK", &[], b"fast"),
    });
    let mut core = runtime();
    // A URL object pre-created so Request construction does not allocate a
    // fresh URN resource per call (URL -> rid is not what this test tracks).
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.urlObj = new URL('{slow}');
            "#,
            slow = server.url("/slow")
        ),
    );
    let baseline = core.resource_count().expect("resources");
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        globalThis.c = new AbortController();
        fetch(new Request(globalThis.urlObj), { signal: globalThis.c.signal }).then(
            () => { out.result = 'resolved'; },
            (error) => { out.result = 'rejected:' + error; },
        );
        c.abort('stop-now');
        out.reason = c.signal.reason;
        "#,
    );
    // `abort()` dispatches synchronously and the reaction runs in the eval's
    // microtask drain, so the JS promise settles within the same turn.
    assert_eq!(eval_string(&mut core, "out.reason"), "stop-now");
    assert_eq!(eval_string(&mut core, "out.result"), "rejected:stop-now");
    // The abort closes the per-request handle rid on the spot. What remains
    // above the baseline is the controller's own handle plus the request's
    // dependent signal handle created while aborting (two rids at most); a
    // leaked fetch handle rid would push the count one higher.
    let after_abort = core.resource_count().expect("resources");
    assert!(
        after_abort <= baseline + 2,
        "fetch handle rid leaked after abort: baseline={baseline}, after={after_abort}"
    );
    // The next poll reaps the native pending promise bound to the handle.
    let report = core.poll_event_loop();
    assert!(
        report.promises_aborted >= 1,
        "expected the pending promise to be aborted, report={report:?}"
    );
    // Let the worker finish its in-flight response; its completion is ignored
    // and nothing changes on the JS side or in the rid table.
    server.wait_for_requests(1);
    thread::sleep(Duration::from_millis(400));
    for _ in 0..10 {
        let _ = core.poll_event_loop();
    }
    assert_eq!(eval_string(&mut core, "out.result"), "rejected:stop-now");
    assert_eq!(core.resource_count().expect("resources"), after_abort);
}

#[test]
fn fetch_network_errors_reject_with_type_error() {
    // A listener bound then dropped gives a port with no server behind it.
    let dead = TcpListener::bind("127.0.0.1:0").expect("bind");
    let dead_addr = dead.local_addr().expect("addr");
    drop(dead);
    let server = TestServer::start(|_| Vec::new()); // closes without a response
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('http://{dead}/').then(
                () => {{ out.refused = 'resolved'; }},
                (error) => {{ out.refused = error.name + ':' + error.message; }},
            );
            fetch('{drop_url}').then(
                () => {{ out.dropped = 'resolved'; }},
                (error) => {{ out.dropped = error.name + ':' + error.message; }},
            );
            "#,
            dead = dead_addr,
            drop_url = server.url("/drop")
        ),
    );
    poll_until(
        &mut core,
        "out.refused !== undefined && out.dropped !== undefined",
        Duration::from_secs(10),
    );
    let refused = eval_string(&mut core, "out.refused");
    assert!(
        refused.starts_with("TypeError:fetch failed:"),
        "refused={refused}"
    );
    let dropped = eval_string(&mut core, "out.dropped");
    assert!(
        dropped.starts_with("TypeError:fetch failed:"),
        "dropped={dropped}"
    );
}

#[test]
fn fetch_response_body_lifecycle_bytes_arraybuffer_and_null_bodies() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/bytes" => response(200, "OK", &[], b"abc"),
        "/empty" => response(200, "OK", &[], b""),
        "/no-content" => b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n".to_vec(),
        _ => response(200, "OK", &[("content-length", "5")], b"hello"),
    });
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{bytes}').then(
                (r) => r.bytes().then((b) => {{
                    out.bytes = [...b].join(',');
                    out.isUint8 = b instanceof Uint8Array;
                    return r.text().then(
                        () => {{ out.second = 'resolved'; }},
                        (error) => {{ out.second = error.name; }},
                    );
                }}),
                (e) => {{ out.bytesError = e.message; }},
            );
            fetch('{empty}').then(
                (r) => r.arrayBuffer().then((buffer) => {{
                    out.arrayBuffer = buffer.byteLength;
                    out.abInstance = buffer instanceof ArrayBuffer;
                }}),
                (e) => {{ out.emptyError = e.message; }},
            );
            fetch('{noContent}').then(
                (r) => {{
                    out.noContentStatus = r.status;
                    return r.text().then((t) => {{
                        out.noContentText = t;
                        out.noContentBodyUsed = r.bodyUsed;
                    }});
                }},
                (e) => {{ out.noContentError = e.message; }},
            );
            fetch('{head}', {{ method: 'HEAD' }}).then(
                (r) => r.text().then((t) => {{
                    out.headText = t;
                    out.headBodyUsed = r.bodyUsed;
                }}),
                (e) => {{ out.headError = e.message; }},
            );
            "#,
            bytes = server.url("/bytes"),
            empty = server.url("/empty"),
            noContent = server.url("/no-content"),
            head = server.url("/head"),
        ),
    );
    poll_until(
        &mut core,
        "out.second !== undefined && out.arrayBuffer !== undefined && out.noContentText !== undefined && out.headText !== undefined",
        Duration::from_secs(5),
    );
    assert_eq!(eval_string(&mut core, "out.bytes"), "97,98,99");
    assert_eq!(eval_string(&mut core, "out.isUint8"), "true");
    assert_eq!(eval_string(&mut core, "out.second"), "TypeError");
    assert_eq!(eval_string(&mut core, "out.arrayBuffer"), "0");
    assert_eq!(eval_string(&mut core, "out.abInstance"), "true");
    assert_eq!(eval_string(&mut core, "out.noContentStatus"), "204");
    assert_eq!(eval_string(&mut core, "out.noContentText"), "");
    assert_eq!(eval_string(&mut core, "out.noContentBodyUsed"), "false");
    assert_eq!(eval_string(&mut core, "out.headText"), "");
    assert_eq!(eval_string(&mut core, "out.headBodyUsed"), "false");
}

// --------------------------------- whole-body fast path (`op_body_read_all`)

#[test]
fn fetch_json_drains_a_small_body_in_one_native_round_trip() {
    let server = TestServer::start(|_| {
        response(
            200,
            "OK",
            &[("content-type", "application/json")],
            br#"{"ok":true,"sum":3}"#,
        )
    });
    let url = server.url("/json");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then(
                (r) => {{
                    out.pipeWhilePending = web.__bodyStreamCount();
                    return r.json().then((parsed) => {{
                        out.parsed = JSON.stringify(parsed);
                        out.pipeAfterJson = web.__bodyStreamCount();
                        out.done = true;
                    }});
                }},
                (error) => {{ out.error = error.name + ':' + error.message; out.done = true; }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.error || ''"), "");
    // The native pipe exists while the fetch is in flight...
    assert_eq!(eval_string(&mut core, "out.pipeWhilePending"), "1");
    // ...and the whole-body fast path closes it without further chunk reads.
    assert_eq!(
        eval_string(&mut core, "out.parsed"),
        r#"{"ok":true,"sum":3}"#
    );
    assert_eq!(eval_string(&mut core, "out.pipeAfterJson"), "0");
}

#[test]
fn fetch_json_rejects_with_the_signal_reason_when_aborted_mid_body() {
    let gate = gate();
    let server_gate = gate.clone();
    let server = TestServer::start_raw(move |request, stream| {
        if request.target != "/trickle" {
            let _ = stream.write_all(&response(404, "Not Found", &[], b""));
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 7\r\nconnection: close\r\n\r\n");
        let _ = stream.flush();
        let _ = stream.write_all(b"{\"a\":");
        let _ = stream.flush();
        wait_gate(&server_gate);
        let _ = stream.write_all(b"1}");
    });
    let url = server.url("/trickle");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            globalThis.controller = new AbortController();
            fetch('{url}', {{ signal: controller.signal }}).then(
                (r) => {{
                    out.pipeWhilePending = web.__bodyStreamCount();
                    return r.json().then(
                        (parsed) => {{ out.parsed = JSON.stringify(parsed); out.done = true; }},
                        (error) => {{ out.jsonError = 'rejected:' + error; out.done = true; }},
                    );
                }},
                (error) => {{ out.fetchError = error.name + ':' + error.message; out.done = true; }},
            );
            "#
        ),
    );
    poll_until(
        &mut core,
        "out.pipeWhilePending === 1",
        Duration::from_secs(5),
    );
    // Abort while the whole-body read waits for the terminal outcome: the
    // pending read rejects with the signal's reason and the pipe is closed.
    eval(
        &mut core,
        r#"
        controller.abort('too-slow');
        "#,
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.fetchError || ''"), "");
    assert_eq!(
        eval_string(&mut core, "out.jsonError || ''"),
        "rejected:too-slow",
        "the whole-body read must reject with the signal's reason"
    );
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
    open_gate(&gate);
}

#[test]
fn fetch_json_merges_buffered_and_late_chunks_into_one_completion() {
    let gate = gate();
    let server_gate = gate.clone();
    let server = TestServer::start_raw(move |request, stream| {
        if request.target != "/trickle" {
            let _ = stream.write_all(&response(404, "Not Found", &[], b""));
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 7\r\nconnection: close\r\n\r\n{\"a\":");
        let _ = stream.flush();
        wait_gate(&server_gate);
        let _ = stream.write_all(b"1}");
        let _ = stream.flush();
    });
    let url = server.url("/trickle");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then(
                (r) => {{
                    const pending = r.json().then(
                        (parsed) => {{ out.parsed = JSON.stringify(parsed); out.done = true; }},
                        (error) => {{ out.error = error.name + ':' + error.message; out.done = true; }},
                    );
                    out.pipeWhileWaiting = web.__bodyStreamCount();
                    return pending;
                }},
                (error) => {{ out.error = error.name + ':' + error.message; out.done = true; }},
            );
            "#
        ),
    );
    // `json()` registered its whole-body read while the body was still
    // trickling in; only now does the server finish it.
    poll_until(
        &mut core,
        "out.pipeWhileWaiting === 1",
        Duration::from_secs(5),
    );
    open_gate(&gate);
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.error || ''"), "");
    assert_eq!(
        eval_string(&mut core, "out.parsed"),
        r#"{"a":1}"#,
        "the whole-body read must merge the buffered prefix with the late chunks"
    );
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
}

#[test]
fn fetch_parallel_requests_settle_independently_and_release_resources() {
    let server = TestServer::start(|request| match request.target.as_str() {
        "/slow" => {
            thread::sleep(Duration::from_millis(150));
            response(200, "OK", &[], b"slow")
        }
        _ => response(200, "OK", &[], b"fast"),
    });
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.slowUrl = new URL('{slow}');
            globalThis.fastUrl = new URL('{fast}');
            "#,
            slow = server.url("/slow"),
            fast = server.url("/fast")
        ),
    );
    let baseline = core.resource_count().expect("resources");
    eval(
        &mut core,
        r#"
        globalThis.out = {};
        globalThis.remaining = 3;
        function finish(name, r) {
            r.text().then((text) => {
                out[name] = text;
                remaining -= 1;
                if (remaining === 0) { out.done = true; }
            });
        }
        fetch(new Request(globalThis.fastUrl)).then((r) => finish('fast1', r));
        fetch(new Request(globalThis.slowUrl)).then((r) => finish('slow', r));
        fetch(new Request(globalThis.fastUrl)).then((r) => finish('fast2', r));
        "#,
    );
    poll_until(
        &mut core,
        "globalThis.out.done === true",
        Duration::from_secs(5),
    );
    assert_eq!(eval_string(&mut core, "out.fast1"), "fast");
    assert_eq!(eval_string(&mut core, "out.fast2"), "fast");
    assert_eq!(eval_string(&mut core, "out.slow"), "slow");
    assert_eq!(core.resource_count().expect("resources"), baseline);
}

#[test]
fn fetch_accepts_a_request_object_and_disturbs_its_body() {
    let server = TestServer::start(|request| {
        let body = String::from_utf8_lossy(&request.body);
        response(
            200,
            "OK",
            &[],
            format!("{}:{}", request.method, body).as_bytes(),
        )
    });
    let url = server.url("/echo");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            globalThis.req = new Request('{url}', {{ method: 'POST', body: 'from-request' }});
            fetch(globalThis.req).then(
                (r) => r.text().then((text) => {{ out.text = text; }}),
                (error) => {{ out.error = error.name + ':' + error.message; }},
            );
            out.bodyUsed = globalThis.req.bodyUsed;
            "#
        ),
    );
    poll_until(&mut core, "out.text !== undefined", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.text"), "POST:from-request");
    assert_eq!(eval_string(&mut core, "out.bodyUsed"), "true");
}

// ------------------------------------------- Step 2d: streaming bodies ------

#[test]
fn fetch_streams_body_chunks_incrementally_and_releases_the_pipe() {
    let gate = gate();
    let server_gate = gate.clone();
    let server = TestServer::start_raw(move |request, stream| {
        if request.target != "/stream" {
            let _ = stream.write_all(&response(404, "Not Found", &[], b""));
            return;
        }
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 10\r\nconnection: close\r\n\r\n",
        );
        let _ = stream.flush();
        let _ = stream.write_all(b"hello");
        let _ = stream.flush();
        wait_gate(&server_gate);
        let _ = stream.write_all(b"world");
        let _ = stream.flush();
    });
    let url = server.url("/stream");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            function textOf(bytes) {{
                let text = '';
                for (let i = 0; i < bytes.length; i += 1) {{
                    text += String.fromCharCode(bytes[i]);
                }}
                return text;
            }}
            fetch('{url}').then(
                (r) => {{
                    out.isStream = r.body instanceof ReadableStream;
                    out.usedBefore = r.bodyUsed;
                    globalThis.reader = r.body.getReader();
                    return reader.read().then((first) => {{
                        out.first = textOf(first.value);
                        out.firstLength = first.value.length;
                        out.firstDone = first.done;
                        out.usedAfterFirst = r.bodyUsed;
                        out.phase1 = true;
                    }});
                }},
                (error) => {{ out.error = error.name + ':' + error.message; out.phase1 = true; }},
            );
            "#
        ),
    );
    // The first chunk must arrive while the server is still blocked before
    // writing the second: this proves the body is streamed, not buffered.
    poll_until(&mut core, "out.phase1 === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.isStream"), "true");
    assert_eq!(eval_string(&mut core, "out.usedBefore"), "false");
    assert_eq!(eval_string(&mut core, "out.first"), "hello");
    assert_eq!(eval_string(&mut core, "out.firstLength"), "5");
    assert_eq!(eval_string(&mut core, "out.firstDone"), "false");
    assert_eq!(eval_string(&mut core, "out.usedAfterFirst"), "true");
    assert_eq!(
        eval_string(&mut core, "web.__bodyStreamCount()"),
        "1",
        "the body pipe stays open between chunks"
    );

    open_gate(&gate);
    eval(
        &mut core,
        r#"
        reader.read().then((second) => {
            out.second = textOf(second.value);
            out.secondDone = second.done;
            return reader.read();
        }).then((third) => {
            out.thirdDone = third.done;
            out.bodyValue = String(third.value);
            out.done = true;
        });
        "#,
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.second"), "world");
    assert_eq!(eval_string(&mut core, "out.secondDone"), "false");
    assert_eq!(eval_string(&mut core, "out.thirdDone"), "true");
    assert_eq!(eval_string(&mut core, "out.bodyValue"), "undefined");
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
}

#[test]
fn fetch_streams_large_bodies_across_multiple_chunks() {
    const LEN: usize = 100_000;
    let payload: Vec<u8> = (0..LEN).map(|index| (index % 251) as u8).collect();
    let expected_sum: u64 = payload.iter().map(|byte| u64::from(*byte)).sum();
    let server = TestServer::start(move |_| response(200, "OK", &[], &payload));
    let url = server.url("/large");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then((r) => {{
                const reader = r.body.getReader();
                function pump() {{
                    return reader.read().then((result) => {{
                        if (result.done) {{
                            out.done = true;
                            return;
                        }}
                        const value = result.value;
                        out.chunks = (out.chunks || 0) + 1;
                        out.total = (out.total || 0) + value.length;
                        let sum = out.sum || 0;
                        for (let i = 0; i < value.length; i += 1) {{
                            sum += value[i];
                        }}
                        out.sum = sum;
                        out.first = out.chunks === 1 ? value[0] : out.first;
                        out.last = value[value.length - 1];
                        return pump();
                    }});
                }}
                return pump();
            }}, (error) => {{ out.error = error.name + ':' + error.message; out.done = true; }});
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(10));
    assert_eq!(
        eval_string(&mut core, "out.error || ''"),
        "",
        "no error expected"
    );
    assert_eq!(eval_string(&mut core, "out.total"), LEN.to_string());
    assert_eq!(eval_string(&mut core, "out.sum"), expected_sum.to_string());
    assert_eq!(eval_string(&mut core, "out.first"), "0");
    assert_eq!(
        eval_string(&mut core, "out.last"),
        ((LEN - 1) % 251).to_string()
    );
    let chunks: usize = eval_string(&mut core, "out.chunks")
        .parse()
        .expect("chunk count");
    assert!(
        chunks >= 3,
        "expected the body to be split across socket reads, got {chunks} chunks"
    );
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
}

#[test]
fn fetch_stream_cancel_releases_the_pipe_and_stops_the_worker() {
    let server = TestServer::start_raw(|request, stream| {
        if request.target != "/endless" {
            let _ = stream.write_all(&response(404, "Not Found", &[], b""));
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4000000\r\nconnection: close\r\n\r\n");
        let _ = stream.flush();
        let block = vec![b'x'; 64 * 1024];
        let mut written = 0usize;
        while written < 4_000_000 {
            if stream.write_all(&block).is_err() {
                return;
            }
            written += block.len();
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(1));
        }
    });
    let url = server.url("/endless");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then((r) => {{
                const reader = r.body.getReader();
                return reader.read().then((first) => {{
                    out.firstDone = first.done;
                    out.firstLength = first.value.length;
                    return reader.cancel('enough');
                }}).then((value) => {{
                    out.cancelValue = String(value);
                    out.used = r.bodyUsed;
                    return reader.read();
                }}).then((after) => {{
                    out.afterDone = after.done;
                    out.done = true;
                }});
            }}, (error) => {{ out.error = error.name + ':' + error.message; out.done = true; }});
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.error || ''"), "");
    assert_eq!(eval_string(&mut core, "out.firstDone"), "false");
    assert!(
        eval_string(&mut core, "out.firstLength")
            .parse::<usize>()
            .expect("len")
            > 0,
        "first chunk should carry data"
    );
    assert_eq!(eval_string(&mut core, "out.cancelValue"), "undefined");
    assert_eq!(eval_string(&mut core, "out.used"), "true");
    assert_eq!(eval_string(&mut core, "out.afterDone"), "true");
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
}

#[test]
fn fetch_abort_after_headers_errors_the_body_stream_with_the_reason() {
    let gate = gate();
    let server_gate = gate.clone();
    let server = TestServer::start_raw(move |request, stream| match request.target.as_str() {
        "/slow" => {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\nconnection: close\r\n\r\n");
            let _ = stream.flush();
            let _ = stream.write_all(b"hello");
            let _ = stream.flush();
            wait_gate(&server_gate);
            let _ = stream.write_all(b" world");
            let _ = stream.flush();
        }
        _ => {
            let _ = stream.write_all(&response(200, "OK", &[], b"later"));
        }
    });
    let slow = server.url("/slow");
    let quick = server.url("/quick");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            globalThis.c1 = new AbortController();
            fetch('{slow}', {{ signal: c1.signal }}).then((r) => {{
                globalThis.resp1 = r;
                globalThis.reader1 = r.body.getReader();
                return reader1.read().then((first) => {{
                    let text = '';
                    for (let i = 0; i < first.value.length; i += 1) {{
                        text += String.fromCharCode(first.value[i]);
                    }}
                    out.beforeAbort = text;
                    out.phase1 = true;
                }});
            }}, (error) => {{ out.fetch1Error = error.name + ':' + error.message; out.phase1 = true; }});
            globalThis.c2 = new AbortController();
            fetch('{quick}', {{ signal: c2.signal }}).then((r) => {{
                globalThis.resp2 = r;
                out.phase2 = true;
            }}, (error) => {{ out.fetch2Error = error.name + ':' + error.message; out.phase2 = true; }});
            "#,
            slow = slow,
            quick = quick
        ),
    );
    poll_until(&mut core, "out.phase1 === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.beforeAbort"), "hello");
    // Abort while the stream is waiting for the next chunk: the pending and
    // future reads reject with the signal's reason and the pipe is closed.
    eval(
        &mut core,
        r#"
        c1.abort('mid-body');
        out.countAfterAbort = web.__bodyStreamCount();
        reader1.read().then(
            () => { out.afterAbort = 'resolved'; },
            (error) => { out.afterAbort = 'rejected:' + error; },
        );
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "out.afterAbort"),
        "rejected:mid-body"
    );
    assert_eq!(eval_string(&mut core, "out.countAfterAbort"), "1"); // the second (quick) response pipe is still open

    // Second request: headers arrived, body untouched. Aborting before any
    // read still errors the body when it is consumed.
    poll_until(&mut core, "out.phase2 === true", Duration::from_secs(5));
    eval(
        &mut core,
        r#"
        c2.abort('before-read');
        resp2.text().then(
            () => { out.secondText = 'resolved'; },
            (error) => { out.secondText = 'rejected:' + error; },
        );
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "out.secondText"),
        "rejected:before-read"
    );
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
    open_gate(&gate);
}

#[test]
fn fetch_stream_body_mid_stream_failure_rejects_the_consumer() {
    let server = TestServer::start_raw(|request, stream| {
        if request.target != "/truncated" {
            let _ = stream.write_all(&response(404, "Not Found", &[], b""));
            return;
        }
        // Promise 10 bytes but close after 5: the socket ends mid-body.
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nhello");
        let _ = stream.flush();
    });
    let url = server.url("/truncated");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then(
                (r) => r.text().then(
                    (text) => {{ out.text = text; out.done = true; }},
                    (error) => {{ out.body = error.name + ':' + error.message; out.done = true; }},
                ),
                (error) => {{ out.fetch = error.name + ':' + error.message; out.done = true; }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(
        eval_string(&mut core, "out.fetch || ''"),
        "",
        "the response headers should resolve first"
    );
    let body_error = eval_string(&mut core, "out.body || ''");
    assert!(
        body_error.starts_with("TypeError:fetch failed:"),
        "expected a body read error, got {body_error:?} (text={})",
        eval_string(&mut core, "out.text || ''")
    );
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
}

#[test]
fn fetch_request_stream_bodies_are_buffered_and_sent() {
    let server = TestServer::start(|request| {
        let body = String::from_utf8_lossy(&request.body);
        let text = format!(
            "{}|{}|{}",
            request.method,
            request.header("content-type").unwrap_or("none"),
            body
        );
        response(200, "OK", &[], text.as_bytes())
    });
    let url = server.url("/echo");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            globalThis.remaining = 2;
            const body = new ReadableStream({{
                start(c) {{
                    c.enqueue(new Uint8Array([104, 105]));
                    c.enqueue(new Uint8Array([33]));
                    c.close();
                }},
            }});
            globalThis.req = new Request('{url}', {{ method: 'POST', body, duplex: 'half' }});
            fetch(req).then(
                (r) => r.text().then((text) => {{
                    out.stream = text;
                    out.streamUsed = req.bodyUsed;
                    remaining -= 1;
                }}),
                (error) => {{ out.stream = 'err:' + error.name + ':' + error.message; remaining -= 1; }},
            );
            globalThis.lazy = new Request('{url}', {{ method: 'POST', body: 'from-lazy' }});
            lazy.body;
            fetch(lazy).then(
                (r) => r.text().then((text) => {{
                    out.lazy = text;
                    out.lazyUsed = lazy.bodyUsed;
                    remaining -= 1;
                }}),
                (error) => {{ out.lazy = 'err:' + error.name + ':' + error.message; remaining -= 1; }},
            );
            "#
        ),
    );
    poll_until(&mut core, "remaining === 0", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.stream"), "POST|none|hi!");
    assert_eq!(eval_string(&mut core, "out.streamUsed"), "true");
    assert_eq!(
        eval_string(&mut core, "out.lazy"),
        "POST|text/plain;charset=UTF-8|from-lazy"
    );
    assert_eq!(eval_string(&mut core, "out.lazyUsed"), "true");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().any(|r| r.body == b"hi!"));
    assert!(requests.iter().any(|r| r.body == b"from-lazy"));
}

#[test]
fn fetch_cloned_response_tees_the_network_body_stream() {
    let server = TestServer::start(|_| response(200, "OK", &[], b"stream-body"));
    let url = server.url("/body");
    let mut core = runtime();
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then((r) => {{
                const copy = r.clone();
                out.distinct = r.body !== copy.body;
                out.used = r.bodyUsed + ',' + copy.bodyUsed;
                return Promise.all([r.text(), copy.text()]).then((texts) => {{
                    out.texts = texts.join('|');
                    out.usedAfter = r.bodyUsed + ',' + copy.bodyUsed;
                    out.done = true;
                }});
            }}, (error) => {{ out.error = error.name + ':' + error.message; out.done = true; }});
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.error || ''"), "");
    assert_eq!(eval_string(&mut core, "out.distinct"), "true");
    assert_eq!(eval_string(&mut core, "out.used"), "false,false");
    assert_eq!(
        eval_string(&mut core, "out.texts"),
        "stream-body|stream-body"
    );
    assert_eq!(eval_string(&mut core, "out.usedAfter"), "true,true");
    assert_eq!(eval_string(&mut core, "web.__bodyStreamCount()"), "0");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn fetch_without_net_permission_rejects_with_permission_denied() {
    let server = TestServer::start(|_| response(200, "OK", &[], b"should-not-arrive"));
    let url = server.url("/denied");
    let mut core = runtime_with(Permissions::deny_all());
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then(
                () => {{ out.outcome = 'resolved'; out.done = true; }},
                (error) => {{
                    out.isError = error instanceof Error;
                    out.name = error.name;
                    out.code = error.code;
                    out.message = error.message;
                    out.done = true;
                }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.outcome || ''"), "");
    assert_eq!(eval_string(&mut core, "out.isError"), "true");
    assert_eq!(eval_string(&mut core, "out.name"), "PermissionDenied");
    assert_eq!(eval_string(&mut core, "out.code"), "ERR_PERMISSION_DENIED");
    assert_eq!(
        eval_string(&mut core, "out.message"),
        format!(
            r#"Requires net access to "127.0.0.1:{}""#,
            server.addr.port()
        )
    );
    assert_eq!(
        server.requests().len(),
        0,
        "a denied fetch must not open a connection"
    );
}

#[test]
fn fetch_redirect_to_unauthorized_target_is_blocked_before_the_second_request() {
    let denied = TestServer::start(|_| response(200, "OK", &[], b"should-not-arrive"));
    let denied_url = denied.url("/secret");
    let allowed = TestServer::start(move |_| redirect(302, &denied_url));
    let allowed_port = allowed.addr.port();
    let allowed_url = allowed.url("/start");

    let mut core = net_runtime(&format!("127.0.0.1:{allowed_port}"), "");
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{allowed_url}').then(
                () => {{ out.outcome = 'resolved'; out.done = true; }},
                (error) => {{
                    out.isError = error instanceof Error;
                    out.name = error.name;
                    out.code = error.code;
                    out.message = error.message;
                    out.done = true;
                }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.outcome || ''"), "");
    assert_eq!(eval_string(&mut core, "out.name"), "PermissionDenied");
    assert_eq!(eval_string(&mut core, "out.code"), "ERR_PERMISSION_DENIED");
    assert_eq!(
        eval_string(&mut core, "out.message"),
        format!(
            r#"Requires net access to "127.0.0.1:{}""#,
            denied.addr.port()
        )
    );
    assert_eq!(
        allowed.requests().len(),
        1,
        "the authorized first hop should be requested once"
    );
    assert_eq!(
        denied.requests().len(),
        0,
        "the unauthorized redirect target must receive zero requests"
    );
}

#[test]
fn fetch_deny_rule_blocks_an_otherwise_allowed_loopback_target() {
    let server = TestServer::start(|_| response(200, "OK", &[], b"should-not-arrive"));
    let url = server.url("/denied");
    let mut core = net_runtime("*", "127.0.0.1");
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{}};
            fetch('{url}').then(
                () => {{ out.outcome = 'resolved'; out.done = true; }},
                (error) => {{
                    out.name = error.name;
                    out.message = error.message;
                    out.done = true;
                }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.outcome || ''"), "");
    assert_eq!(eval_string(&mut core, "out.name"), "PermissionDenied");
    assert_eq!(
        eval_string(&mut core, "out.message"),
        format!(
            r#"Requires net access to "127.0.0.1:{}" (denied by --deny-net)"#,
            server.addr.port()
        )
    );
    assert_eq!(server.requests().len(), 0);
}

#[test]
fn fetch_deny_ip_rule_blocks_equivalent_ipv6_and_unspecified_literals() {
    let server = TestServer::start(|_| response(200, "OK", &[], b"should-not-arrive"));
    let port = server.addr.port();
    let mut urls = vec![
        format!("http://[::ffff:127.0.0.1]:{port}/mapped"),
        format!("http://[::ffff:7f00:1]:{port}/mapped-hex"),
        format!("http://[0:0:0:0:0:ffff:127.0.0.1]:{port}/mapped-full"),
        format!("http://[::127.0.0.1]:{port}/compatible"),
        format!("http://0.0.0.0:{port}/unspecified"),
    ];
    // `localhost` hits the resolved-address deny check; only include it when
    // the local resolver actually maps it to loopback.
    let localhost_hits_loopback = ("localhost", port)
        .to_socket_addrs()
        .map(|addresses| {
            addresses
                .into_iter()
                .any(|address| address.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST))
        })
        .unwrap_or(false);
    if localhost_hits_loopback {
        urls.push(format!("http://localhost:{port}/localhost"));
    }
    let urls_json = serde_json::to_string(&urls).expect("JSON urls");

    let mut core = net_runtime("*", "127.0.0.1");
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{ results: [], remaining: 0, done: false }};
            (async () => {{
                const urls = {urls_json};
                for (const url of urls) {{
                    try {{
                        const response = await fetch(url);
                        out.results.push(url + ' RESOLVED ' + response.status);
                    }} catch (error) {{
                        out.results.push(url + ' ' + error.name + ' ' + error.code + ' ' + error.message);
                    }}
                }}
                out.done = true;
            }})().catch((error) => {{ out.error = String(error); out.done = true; }});
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(10));
    assert_eq!(eval_string(&mut core, "out.error || ''"), "");
    let results = eval_string(&mut core, "out.results.join('\\n')");
    for url in &urls {
        let line = results
            .lines()
            .find(|line| line.starts_with(url.as_str()))
            .unwrap_or_else(|| panic!("missing result for {url} in:\n{results}"));
        assert!(
            line.contains("PermissionDenied ERR_PERMISSION_DENIED")
                && line.contains("(denied by --deny-net)"),
            "expected explicit deny for {url}, got: {line}"
        );
    }
    assert_eq!(
        server.requests().len(),
        0,
        "equivalent literals and localhost must never reach the server"
    );
}

#[test]
fn fetch_allow_ipv4_rule_permits_mapped_ipv6_spelling() {
    let server = TestServer::start(|_| response(200, "OK", &[], b"pong"));
    let port = server.addr.port();
    let url = format!("http://[::ffff:127.0.0.1]:{port}/mapped");
    let mut core = net_runtime(&format!("127.0.0.1:{port}"), "");
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{ done: false }};
            fetch('{url}').then(
                (response) => response.text().then((text) => {{
                    out.status = response.status;
                    out.text = text;
                    out.done = true;
                }}),
                (error) => {{ out.error = error.name + ':' + error.message; out.done = true; }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.error || ''"), "");
    assert_eq!(eval_string(&mut core, "out.status"), "200");
    assert_eq!(eval_string(&mut core, "out.text"), "pong");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn fetch_redirect_to_another_hostname_is_blocked_before_the_second_request() {
    let denied = TestServer::start(|_| response(200, "OK", &[], b"should-not-arrive"));
    let denied_url = format!("http://localhost:{}/secret", denied.addr.port());
    let allowed = TestServer::start(move |_| redirect(302, &denied_url));
    let allowed_port = allowed.addr.port();
    let start_url = format!("http://127.0.0.1:{allowed_port}/start");

    let mut core = net_runtime(&format!("127.0.0.1:{allowed_port}"), "");
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{ done: false }};
            fetch('{start_url}').then(
                () => {{ out.outcome = 'resolved'; out.done = true; }},
                (error) => {{
                    out.name = error.name;
                    out.code = error.code;
                    out.message = error.message;
                    out.done = true;
                }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.outcome || ''"), "");
    assert_eq!(eval_string(&mut core, "out.name"), "PermissionDenied");
    assert_eq!(eval_string(&mut core, "out.code"), "ERR_PERMISSION_DENIED");
    assert_eq!(
        eval_string(&mut core, "out.message"),
        format!(
            r#"Requires net access to "localhost:{}""#,
            denied.addr.port()
        )
    );
    assert_eq!(allowed.requests().len(), 1);
    assert_eq!(
        denied.requests().len(),
        0,
        "redirect to a hostname outside the allow list must not be requested"
    );
}

#[test]
fn fetch_redirect_chain_authorizes_every_hop_across_hosts_and_ports() {
    let blocked = TestServer::start(|_| response(200, "OK", &[], b"should-not-arrive"));
    let blocked_port = blocked.addr.port();
    let blocked_url = format!("http://127.0.0.1:{blocked_port}/secret");
    let middle = TestServer::start(move |_| redirect(302, &blocked_url));
    let middle_port = middle.addr.port();
    let middle_url = format!("http://localhost:{middle_port}/next");
    let first = TestServer::start(move |_| redirect(302, &middle_url));
    let first_port = first.addr.port();
    let start_url = format!("http://127.0.0.1:{first_port}/start");

    // Allow the first hop by IPv4 literal and the second hop by hostname;
    // the third hop is not listed and must be default-denied before connecting.
    let allow = format!("127.0.0.1:{first_port},localhost:{middle_port}");
    let mut core = net_runtime(&allow, "");
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{ done: false }};
            fetch('{start_url}').then(
                () => {{ out.outcome = 'resolved'; out.done = true; }},
                (error) => {{
                    out.name = error.name;
                    out.code = error.code;
                    out.message = error.message;
                    out.done = true;
                }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.outcome || ''"), "");
    assert_eq!(eval_string(&mut core, "out.name"), "PermissionDenied");
    assert_eq!(eval_string(&mut core, "out.code"), "ERR_PERMISSION_DENIED");
    assert_eq!(
        eval_string(&mut core, "out.message"),
        format!(r#"Requires net access to "127.0.0.1:{blocked_port}""#)
    );
    assert_eq!(
        first.requests().len(),
        1,
        "the authorized first hop must be requested exactly once"
    );
    assert_eq!(
        middle.requests().len(),
        1,
        "the authorized second hop (different host and port) must be requested once"
    );
    assert_eq!(
        blocked.requests().len(),
        0,
        "the unauthorized third hop must receive zero requests"
    );
}

#[test]
fn fetch_redirect_to_explicitly_denied_target_reports_deny_reason() {
    let denied = TestServer::start(|_| response(200, "OK", &[], b"should-not-arrive"));
    let denied_port = denied.addr.port();
    let denied_url = format!("http://127.0.0.1:{denied_port}/secret");
    let allowed = TestServer::start(move |_| redirect(302, &denied_url));
    let allowed_port = allowed.addr.port();

    let mut core = net_runtime("*", &format!("127.0.0.1:{denied_port}"));
    eval(
        &mut core,
        &format!(
            r#"
            globalThis.out = {{ done: false }};
            fetch('http://127.0.0.1:{allowed_port}/start').then(
                () => {{ out.outcome = 'resolved'; out.done = true; }},
                (error) => {{
                    out.name = error.name;
                    out.code = error.code;
                    out.message = error.message;
                    out.done = true;
                }},
            );
            "#
        ),
    );
    poll_until(&mut core, "out.done === true", Duration::from_secs(5));
    assert_eq!(eval_string(&mut core, "out.outcome || ''"), "");
    assert_eq!(eval_string(&mut core, "out.name"), "PermissionDenied");
    assert_eq!(eval_string(&mut core, "out.code"), "ERR_PERMISSION_DENIED");
    assert_eq!(
        eval_string(&mut core, "out.message"),
        format!(r#"Requires net access to "127.0.0.1:{denied_port}" (denied by --deny-net)"#)
    );
    assert_eq!(allowed.requests().len(), 1);
    assert_eq!(denied.requests().len(), 0);
}
