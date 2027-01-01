//! Week-4 Step 2b acceptance tests: Fetch Standard `Request`/`Response`
//! built on the URL, Headers and AbortSignal primitives of Steps 1 and 2a.

use sinter_core::{RuntimeCore, Value};
use sinter_web::WebExtension;

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(WebExtension).expect("register web");
    core
}

fn eval(core: &mut RuntimeCore, source: &str) -> Value {
    core.eval_script("request_response_test.js", source)
        .expect("eval")
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = eval(core, source);
    core.value_to_string(value).expect("to string")
}

/// Evaluates several JS expressions and compares each to an expected string.
fn assert_all(core: &mut RuntimeCore, cases: &[(&str, &str)]) {
    for (expression, expected) in cases {
        let actual = eval_string(core, expression);
        assert_eq!(actual, *expected, "expression: {expression}");
    }
}

// --------------------------------------------------------- Request ------

#[test]
fn request_defaults_fill_in_the_spec_values() {
    let mut core = runtime();
    eval(
        &mut core,
        "globalThis.r = new Request('HTTPS://Example.COM:443/a/../b?x=1');",
    );
    assert_all(
        &mut core,
        &[
            ("r.url", "https://example.com/b?x=1"),
            ("r.method", "GET"),
            ("r.headers instanceof Headers", "true"),
            ("[...r.headers].length", "0"),
            ("r.mode", "cors"),
            ("r.credentials", "same-origin"),
            ("r.redirect", "follow"),
            ("r.cache", "default"),
            ("r.referrer", "about:client"),
            ("r.referrerPolicy", ""),
            ("r.integrity", ""),
            ("r.keepalive", "false"),
            ("r.bodyUsed", "false"),
            ("r.signal instanceof AbortSignal", "true"),
        ],
    );
}

#[test]
fn request_normalizes_and_validates_methods() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.m = (method) =>
            new Request('https://example.com/', { method }).method;
        globalThis.results = [
            m('post'),
            m('GET'),
            m('PATCH'),
            m('patch'),
            m('Options'),
            m('custom-method'),
        ].join(',');
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => new Request('https://example.com/', { method: 'trace' }));
        check(() => new Request('https://example.com/', { method: 'CONNECT' }));
        check(() => new Request('https://example.com/', { method: 'Track' }));
        check(() => new Request('https://example.com/', { method: 'bad method' }));
        check(() => new Request('https://example.com/', { method: '' }));
        check(() => new Request('https://example.com/', { method: Symbol('x') }));
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "results"),
        "POST,GET,PATCH,patch,OPTIONS,custom-method"
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,"
    );
}

#[test]
fn request_requires_an_absolute_url_and_accepts_url_objects() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => new Request('/relative'));
        check(() => new Request('https://example.com/', 5));
        globalThis.fromUrl = new Request(new URL('https://example.com/p?q=1')).url;
        "#,
    );
    assert_eq!(eval_string(&mut core, "errors"), "TypeError,TypeError,");
    assert_eq!(
        eval_string(&mut core, "fromUrl"),
        "https://example.com/p?q=1"
    );
}

#[test]
fn request_body_text_json_and_content_type() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.r = new Request('https://example.com/api', {
            method: 'post',
            body: '{"a":1}',
        });
        globalThis.out = [];
        r.text().then(
            (text) => { globalThis.out.push('text:' + text); },
            (error) => { globalThis.out.push('err:' + error.name); },
        );
        r.text().then(
            (text) => { globalThis.out.push('second:' + text); },
            (error) => { globalThis.out.push('second-err:' + error.name); },
        );
        globalThis.r2 = new Request('https://example.com/api', {
            method: 'POST',
            body: '{"a":1}',
        });
        r2.json().then(
            (value) => { globalThis.out.push('json:' + value.a); },
            (error) => { globalThis.out.push('json-err:' + error.name); },
        );
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("r.method", "POST"),
            ("r.headers.get('content-type')", "text/plain;charset=UTF-8"),
            ("r.bodyUsed", "true"),
            (
                "out.join('|')",
                "text:{\"a\":1}|second-err:TypeError|json:1",
            ),
        ],
    );
}

#[test]
fn request_urlsearchparams_body_sets_the_form_content_type() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.form = new Request('https://example.com/form', {
            method: 'POST',
            body: new URLSearchParams({ a: '1', b: 'two words' }),
        });
        globalThis.kept = new Request('https://example.com/form', {
            method: 'POST',
            headers: { 'Content-Type': 'application/x-custom' },
            body: new URLSearchParams([['a', '1']]),
        });
        globalThis.out = [];
        form.text().then((text) => { globalThis.out.push(text); });
        kept.text().then((text) => { globalThis.out.push(text); });
        "#,
    );
    assert_all(
        &mut core,
        &[
            (
                "form.headers.get('content-type')",
                "application/x-www-form-urlencoded;charset=UTF-8",
            ),
            ("kept.headers.get('content-type')", "application/x-custom"),
            ("out.join('|')", "a=1&b=two+words|a=1"),
        ],
    );
}

#[test]
fn request_get_and_head_reject_bodies() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => new Request('https://example.com/', { method: 'GET', body: 'x' }));
        check(() => new Request('https://example.com/', { method: 'HEAD', body: 'x' }));
        check(() => new Request('https://example.com/', { body: new URLSearchParams('a=1') }));
        globalThis.empty = new Request('https://example.com/', { method: 'GET', body: null });
        globalThis.out = [];
        empty.text().then((text) => { globalThis.out.push('len:' + text.length); });
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "TypeError,TypeError,TypeError,"
    );
    assert_all(
        &mut core,
        &[
            ("empty.method", "GET"),
            ("empty.bodyUsed", "false"),
            ("out.join('|')", "len:0"),
        ],
    );
}

#[test]
fn request_headers_drop_forbidden_names() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.r = new Request('https://example.com/', {
            headers: {
                Host: 'evil.example',
                Cookie: 'a=b',
                'Proxy-Authorization': 'secret',
                'Sec-Fetch-Mode': 'navigate',
                'X-Ok': 'kept',
            },
        });
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("r.headers.get('host')", "null"),
            ("r.headers.get('cookie')", "null"),
            ("r.headers.get('proxy-authorization')", "null"),
            ("r.headers.get('sec-fetch-mode')", "null"),
            ("r.headers.get('x-ok')", "kept"),
        ],
    );
}

#[test]
fn request_signal_is_a_dependent_signal() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.c = new AbortController();
        globalThis.r = new Request('https://example.com/', { signal: c.signal });
        globalThis.same = r.signal === c.signal;
        globalThis.before = r.signal.aborted;
        c.abort('stop');
        globalThis.after = r.signal.aborted;
        globalThis.reason = r.signal.reason;
        globalThis.pre = new AbortController();
        pre.abort('already');
        globalThis.r2 = new Request('https://example.com/', { signal: pre.signal });
        globalThis.errors = '';
        try { new Request('https://example.com/', { signal: {} }); } catch (e) { globalThis.errors = e.name; }
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("same", "false"),
            ("before", "false"),
            ("after", "true"),
            ("reason", "stop"),
            ("r2.signal.aborted", "true"),
            ("r2.signal.reason", "already"),
            ("errors", "TypeError"),
        ],
    );
}

#[test]
fn request_clone_copies_the_body_and_used_bodies_are_rejected() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.r = new Request('https://example.com/', {
            method: 'POST',
            body: 'hello',
        });
        globalThis.copy = r.clone();
        globalThis.out = [];
        r.text().then((text) => { globalThis.out.push('orig:' + text); });
        copy.text().then((text) => { globalThis.out.push('copy:' + text); });
        globalThis.cloneError = '';
        try { r.clone(); } catch (e) { globalThis.cloneError = e.name; }
        globalThis.reuseError = '';
        try { new Request(r); } catch (e) { globalThis.reuseError = e.name; }
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.join('|')", "orig:hello|copy:hello"),
            (
                "copy.headers.get('content-type')",
                "text/plain;charset=UTF-8",
            ),
            ("cloneError", "TypeError"),
            ("reuseError", "TypeError"),
        ],
    );
}

#[test]
fn request_from_request_applies_overrides_and_keeps_the_body() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.base = new Request('https://example.com/a', {
            method: 'POST',
            body: 'one',
            headers: { 'X-A': '1' },
            redirect: 'manual',
        });
        globalThis.over = new Request(base, { method: 'PUT', headers: { 'X-B': '2' } });
        globalThis.out = [];
        over.text().then((text) => { globalThis.out.push(text); });
        base.text().then((text) => { globalThis.out.push(text); });
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("over.url", "https://example.com/a"),
            ("over.method", "PUT"),
            ("over.redirect", "manual"),
            ("over.headers.get('x-a')", "null"),
            ("over.headers.get('x-b')", "2"),
            // The copied body carries its MIME type, so the content type is
            // re-applied even though init.headers replaced the whole list.
            (
                "over.headers.get('content-type')",
                "text/plain;charset=UTF-8",
            ),
            ("out.join('|')", "one|one"),
        ],
    );
}

#[test]
fn request_rejects_unknown_enum_values() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => new Request('https://example.com/', { mode: 'navigate' }));
        check(() => new Request('https://example.com/', { redirect: 'bogus' }));
        check(() => new Request('https://example.com/', { credentials: 'bogus' }));
        check(() => new Request('https://example.com/', { cache: 'only-if-cached' }));
        check(() => new Request('https://example.com/', { referrerPolicy: 'bogus' }));
        check(() => new Request('https://example.com/', { referrer: 'not a url' }));
        check(() => new Request('https://example.com/', 5));
        globalThis.allowed = new Request('https://example.com/', {
            cache: 'only-if-cached',
            mode: 'same-origin',
        }).cache;
        globalThis.noReferrer = new Request('https://example.com/', { referrer: '' }).referrer;
        globalThis.ref = new Request('https://example.com/', {
            referrer: 'https://ref.example/a',
        }).referrer;
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,"
    );
    assert_all(
        &mut core,
        &[
            ("allowed", "only-if-cached"),
            ("noReferrer", ""),
            ("ref", "https://ref.example/a"),
        ],
    );
}

// -------------------------------------------------------- Response ------

#[test]
fn response_defaults_and_constructor_validation() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.r = new Response();
        globalThis.created = new Response('hi', { status: 201, statusText: 'Created' });
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => new Response(null, { status: 199 }));
        check(() => new Response(null, { status: 600 }));
        check(() => new Response(null, { status: 200.5 }));
        check(() => new Response(null, { statusText: 'bad\ntext' }));
        check(() => new Response('x', 5));
        check(() => new Response('x', { status: 204 }));
        globalThis.noContent = new Response(null, { status: 204 });
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "RangeError,RangeError,RangeError,TypeError,TypeError,TypeError,"
    );
    assert_all(
        &mut core,
        &[
            ("r.status", "200"),
            ("r.statusText", ""),
            ("r.ok", "true"),
            ("r.type", "default"),
            ("r.url", ""),
            ("r.redirected", "false"),
            ("r.bodyUsed", "false"),
            ("r.headers instanceof Headers", "true"),
            ("created.status", "201"),
            ("created.statusText", "Created"),
            ("created.ok", "true"),
            (
                "created.headers.get('content-type')",
                "text/plain;charset=UTF-8",
            ),
            ("noContent.status", "204"),
            ("noContent.ok", "true"),
        ],
    );
}

#[test]
fn response_static_json_redirect_and_error() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.j = Response.json({ a: 1, b: [true, null] });
        globalThis.out = [];
        j.text().then((text) => { globalThis.out.push(text); });
        globalThis.custom = Response.json(
            { a: 1 },
            { headers: { 'Content-Type': 'application/vnd.api+json' }, status: 201 },
        );
        globalThis.jsonError = '';
        try { Response.json(undefined); } catch (e) { globalThis.jsonError = e.name; }
        globalThis.redirected = Response.redirect('https://example.com/next', 301);
        globalThis.defaultRedirect = Response.redirect(new URL('https://example.com/other'));
        globalThis.networkError = Response.error();
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => Response.redirect('https://example.com/', 200));
        check(() => Response.redirect('not a url'));
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("j.status", "200"),
            ("j.headers.get('content-type')", "application/json"),
            ("out.join('|')", "{\"a\":1,\"b\":[true,null]}"),
            ("custom.status", "201"),
            (
                "custom.headers.get('content-type')",
                "application/vnd.api+json",
            ),
            ("jsonError", "TypeError"),
            ("redirected.status", "301"),
            (
                "redirected.headers.get('location')",
                "https://example.com/next",
            ),
            ("redirected.ok", "false"),
            ("redirected.bodyUsed", "false"),
            ("defaultRedirect.status", "302"),
            (
                "defaultRedirect.headers.get('location')",
                "https://example.com/other",
            ),
            ("networkError.status", "0"),
            ("networkError.type", "error"),
            ("networkError.ok", "false"),
            ("networkError.headers.get('content-type')", "null"),
            ("errors", "RangeError,TypeError,"),
        ],
    );
}

#[test]
fn response_body_mixin_and_clone() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.r = new Response('first', { status: 201 });
        globalThis.copy = r.clone();
        globalThis.out = [];
        r.text().then((text) => { globalThis.out.push('r:' + text); });
        copy.text().then((text) => { globalThis.out.push('copy:' + text); });
        globalThis.cloneError = '';
        try { r.clone(); } catch (e) { globalThis.cloneError = e.name; }
        globalThis.bad = new Response('not json');
        globalThis.jsonError = '';
        bad.json().then(
            () => { globalThis.jsonError = 'resolved'; },
            (error) => { globalThis.jsonError = error.name; },
        );
        globalThis.nullBody = new Response(null);
        globalThis.nullResult = '';
        nullBody.text().then((text) => {
            globalThis.nullResult = 'len:' + text.length + ':' + nullBody.bodyUsed;
        });
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("out.join('|')", "r:first|copy:first"),
            ("cloneError", "TypeError"),
            ("jsonError", "SyntaxError"),
            ("nullResult", "len:0:false"),
        ],
    );
}

#[test]
fn response_headers_use_the_response_guard() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.r = new Response(null, {
            headers: { 'Set-Cookie': 'a=1', 'X-Ok': 'yes' },
        });
        r.headers.append('Set-Cookie', 'b=2');
        r.headers.append('X-Later', 'added');
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("r.headers.get('set-cookie')", "null"),
            ("r.headers.get('x-ok')", "yes"),
            ("r.headers.get('x-later')", "added"),
            ("[...r.headers.keys()].join(',')", "x-later,x-ok"),
        ],
    );
}

// ------------------------------------------------ internal bridge -------

#[test]
fn request_bridge_exposes_the_fetch_ready_record() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.r = new Request('https://example.com/p?q=1', {
            method: 'post',
            headers: { 'X-B': '2', 'X-A': '1' },
            body: 'hi',
        });
        globalThis.info = web.__requestForFetch(r);
        globalThis.errors = '';
        try { web.__requestForFetch({}); } catch (e) { globalThis.errors = e.name; }
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("info.url", "https://example.com/p?q=1"),
            ("info.method", "POST"),
            (
                "info.headers.map(x => x.join('=')).join('&')",
                "content-type=text/plain;charset=UTF-8&x-a=1&x-b=2",
            ),
            ("info.body", "hi"),
            ("info.signal === r.signal", "true"),
            ("info.redirect", "follow"),
            ("info.credentials", "same-origin"),
            ("info.cache", "default"),
            ("errors", "TypeError"),
        ],
    );
}
