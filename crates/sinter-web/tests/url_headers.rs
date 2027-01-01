//! Week-4 Step 2a acceptance tests: WHATWG `URL`/`URLSearchParams` and
//! `Headers` on top of the `url` crate and the extension op boundary.

use sinter_core::{RuntimeCore, Value};
use sinter_web::WebExtension;

fn runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(WebExtension).expect("register web");
    core
}

fn eval(core: &mut RuntimeCore, source: &str) -> Value {
    core.eval_script("url_headers_test.js", source)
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

// ---------------------------------------------------------------- URL -----

#[test]
fn url_absolute_parse_and_all_getters() {
    let mut core = runtime();
    eval(
        &mut core,
        "globalThis.u = new URL('https://user:pass@example.com:8080/p/a/../b?q=1#frag');",
    );
    assert_all(
        &mut core,
        &[
            ("u.href", "https://user:pass@example.com:8080/p/b?q=1#frag"),
            ("u.protocol", "https:"),
            ("u.host", "example.com:8080"),
            ("u.hostname", "example.com"),
            ("u.port", "8080"),
            ("u.pathname", "/p/b"),
            ("u.search", "?q=1"),
            ("u.hash", "#frag"),
            ("u.origin", "https://example.com:8080"),
            ("u.username", "user"),
            ("u.password", "pass"),
            (
                "String(u)",
                "https://user:pass@example.com:8080/p/b?q=1#frag",
            ),
            (
                "JSON.stringify(u)",
                "\"https://user:pass@example.com:8080/p/b?q=1#frag\"",
            ),
        ],
    );
}

#[test]
fn url_relative_resolution_against_a_base() {
    let mut core = runtime();
    eval(
        &mut core,
        "globalThis.u = new URL('../x?y=2#z', 'https://example.com/a/b/c');",
    );
    assert_all(
        &mut core,
        &[
            ("u.href", "https://example.com/a/x?y=2#z"),
            ("u.pathname", "/a/x"),
            ("u.origin", "https://example.com"),
        ],
    );
}

#[test]
fn url_invalid_input_throws_a_type_error() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.names = '';
        function record(fn) {
            try { fn(); } catch (e) { globalThis.names += e.name + ','; }
        }
        record(() => new URL('not a url'));
        record(() => new URL('x', 'also not a url'));
        record(() => new URL());
        "#,
    );
    // `record` appends `e.name + ','`, so the trailing comma is expected.
    assert_eq!(
        eval_string(&mut core, "names"),
        "TypeError,TypeError,TypeError,"
    );
}

#[test]
fn url_setters_apply_and_silently_ignore_invalid_values() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.u = new URL('https://example.com/a?q=1#h');
        u.protocol = 'http:';
        u.port = '9999';
        u.pathname = '/z';
        u.search = '?a=1';
        u.hash = '#frag';
        u.username = 'me';
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("u.href", "http://me@example.com:9999/z?a=1#frag"),
            ("u.origin", "http://example.com:9999"),
        ],
    );
    // A special scheme cannot be changed to a non-special one, and an
    // invalid href is ignored: both are silent no-ops per the spec.
    eval(
        &mut core,
        "u.protocol = 'custom:'; u.href = 'garbage'; u.search = ''; u.hash = ''; u.port = '';",
    );
    assert_all(
        &mut core,
        &[
            ("u.protocol", "http:"),
            ("u.href", "http://me@example.com/z"),
            ("u.search", ""),
            ("u.hash", ""),
            ("u.port", ""),
        ],
    );
}

#[test]
fn url_default_port_is_omitted() {
    let mut core = runtime();
    eval(
        &mut core,
        "globalThis.u = new URL('https://example.com:443/a');",
    );
    assert_all(
        &mut core,
        &[
            ("u.href", "https://example.com/a"),
            ("u.port", ""),
            ("u.host", "example.com"),
            ("u.origin", "https://example.com"),
        ],
    );
}

// -------------------------------------------------- URLSearchParams -----

#[test]
fn params_parse_string_and_serialize() {
    let mut core = runtime();
    eval(
        &mut core,
        "globalThis.p = new URLSearchParams('?a=1&a=2&b=hello+world&c=%2F');",
    );
    assert_all(
        &mut core,
        &[
            ("p.size", "4"),
            ("p.get('a')", "1"),
            ("p.get('b')", "hello world"),
            ("p.get('c')", "/"),
            ("p.get('missing')", "null"),
            ("p.getAll('a').join('|')", "1|2"),
            ("p.has('b')", "true"),
            ("p.has('missing')", "false"),
            ("p.toString()", "a=1&a=2&b=hello+world&c=%2F"),
        ],
    );
}

#[test]
fn params_init_from_record_and_iterable() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.fromRecord = new URLSearchParams({ a: '1', b: 'two' });
        globalThis.fromPairs = new URLSearchParams([['a', '1'], ['a', '2']]);
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("fromRecord.toString()", "a=1&b=two"),
            ("fromPairs.toString()", "a=1&a=2"),
            ("fromPairs.getAll('a').join(',')", "1,2"),
        ],
    );
}

#[test]
fn params_mutations_follow_first_occurrence_semantics() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.p = new URLSearchParams('a=1&b=2&a=3');
        p.append('a', '4');
        p.set('a', 'one');
        p.set('c', 'new');
        p.delete('b');
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("p.toString()", "a=one&c=new"),
            ("p.getAll('a').join(',')", "one"),
            ("p.has('b')", "false"),
        ],
    );
    eval(
        &mut core,
        "p.append('z', '1'); p.append('a', '2'); p.append('m', '3'); p.sort();",
    );
    assert_eq!(
        eval_string(&mut core, "p.toString()"),
        "a=one&a=2&c=new&m=3&z=1"
    );
}

#[test]
fn params_iterators_and_for_each() {
    let mut core = runtime();
    eval(&mut core, "globalThis.p = new URLSearchParams('a=1&b=2');");
    assert_all(
        &mut core,
        &[
            ("[...p.keys()].join(',')", "a,b"),
            ("[...p.values()].join(',')", "1,2"),
            (
                "[...p.entries()].map(x => x.join('=')).join('&')",
                "a=1&b=2",
            ),
            ("[...p].map(x => x.join('=')).join('&')", "a=1&b=2"),
        ],
    );
    eval(
        &mut core,
        r#"
        globalThis.seen = '';
        p.forEach((value, key) => { globalThis.seen += key + '=' + value + ';'; });
        "#,
    );
    assert_eq!(eval_string(&mut core, "seen"), "a=1;b=2;");
}

#[test]
fn url_and_its_search_params_share_native_state() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.u = new URL('https://example.com/p?q=0');
        u.searchParams.append('x', '1');
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("u.search", "?q=0&x=1"),
            ("u.searchParams.get('x')", "1"),
            ("u.searchParams.toString()", "q=0&x=1"),
        ],
    );
    // Conversely, assigning `search` is visible through searchParams.
    eval(&mut core, "u.search = '?y=2';");
    assert_all(
        &mut core,
        &[
            ("u.searchParams.get('y')", "2"),
            ("u.searchParams.size", "1"),
        ],
    );
    // Clearing all params should leave an empty `search`, not a trailing '?'.
    eval(&mut core, "u.searchParams.delete('y');");
    assert_eq!(eval_string(&mut core, "u.search"), "");
}

// ---------------------------------------------------------- Headers -----

#[test]
fn headers_normalizes_names_and_values() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.h = new Headers();
        h.append('  CoNtEnT-TyPe  '.trim(), '  text/plain  ');
        h.append('X-A', 'one');
        h.append('x-a', 'two');
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("h.get('content-type')", "text/plain"),
            ("h.get('CONTENT-TYPE')", "text/plain"),
            ("h.get('x-a')", "one, two"),
            ("h.has('X-A')", "true"),
        ],
    );
}

#[test]
fn headers_rejects_invalid_names_and_values() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.errors = '';
        const h = new Headers();
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => h.set('bad name', 'v'));
        check(() => h.set('bad:name', 'v'));
        check(() => h.set('ok', 'line\nbreak'));
        check(() => h.set('ok', '€'));
        check(() => h.get('bad name'));
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "TypeError,TypeError,TypeError,TypeError,TypeError,"
    );
    // ByteString accepts any code unit <= 0xFF, so Latin-1 is legal.
    eval(&mut core, "h.set('ok', 'é');");
    assert_eq!(eval_string(&mut core, "h.get('ok')"), "é");
}

#[test]
fn headers_set_replaces_and_deletes_remove_all_matches() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.h = new Headers([['a', '1'], ['b', '2'], ['a', '3']]);
        h.set('a', 'one');
        "#,
    );
    assert_all(
        &mut core,
        &[("h.get('a')", "one"), ("[...h.keys()].join(',')", "a,b")],
    );
    eval(&mut core, "h.delete('a');");
    assert_all(
        &mut core,
        &[
            ("h.get('a')", "null"),
            ("h.has('a')", "false"),
            ("[...h.keys()].join(',')", "b"),
        ],
    );
}

#[test]
fn headers_iteration_is_sorted_and_combined() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.h = new Headers({ Z: 'last', A: 'first' });
        h.append('a', 'second');
        globalThis.seen = '';
        h.forEach((value, key) => { globalThis.seen += key + '=' + value + ';'; });
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("[...h.keys()].join(',')", "a,z"),
            ("[...h.values()].join(',')", "first, second,last"),
            (
                "[...h].map(x => x.join('=')).join('&')",
                "a=first, second&z=last",
            ),
            ("seen", "a=first, second;z=last;"),
        ],
    );
}

#[test]
fn headers_init_record_iterable_and_internal_reader() {
    let mut core = runtime();
    eval(
        &mut core,
        "globalThis.h = new Headers({ 'Set-Cookie': 'a=1' });",
    );
    assert_all(
        &mut core,
        &[
            ("h.getSetCookie().join(',')", "a=1"),
            // Step 2c fetch reads the guard-aware, sorted list through this
            // internal bridge instead of a second normalization path.
            (
                "web.__headersSorted(h).map(x => x.join('=')).join('&')",
                "set-cookie=a=1",
            ),
        ],
    );
    eval(
        &mut core,
        r#"
        globalThis.name = '';
        try { web.__headersSorted({}); } catch (e) { globalThis.name = e.name; }
        "#,
    );
    assert_eq!(eval_string(&mut core, "name"), "TypeError");
}

// ---------------------------------------- review regressions (Step 2a) ---

#[test]
fn url_host_setter_parses_host_and_port() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.u = new URL('http://a/');
        u.host = 'example.com:8080';
        globalThis.withPort = u.href;
        u.host = 'other.example';
        globalThis.keptPort = u.href;
        globalThis.v = new URL('http://a:99/');
        v.host = 'example.com:abc';
        globalThis.badPort = v.href;
        globalThis.w = new URL('http://a/');
        w.host = '[::1]:8080';
        globalThis.ipv6 = w.href;
        globalThis.z = new URL('http://a:99/x');
        z.host = '';
        globalThis.emptyHost = z.href;
        globalThis.h = new URL('http://a:9/');
        h.hostname = 'b';
        globalThis.hostname = h.href;
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("withPort", "http://example.com:8080/"),
            ("keptPort", "http://other.example:8080/"),
            ("badPort", "http://example.com:99/"),
            ("ipv6", "http://[::1]:8080/"),
            ("emptyHost", "http://a:99/x"),
            ("hostname", "http://b:9/"),
        ],
    );
}

#[test]
fn url_empty_search_and_hash_markers_are_preserved() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.u = new URL('http://a/?q=1#f');
        u.search = '';
        globalThis.cleared = u.href;
        u.search = '?';
        globalThis.bareQuery = u.href + '|' + u.search;
        u.hash = '#';
        globalThis.bareHash = u.href + '|' + u.hash;
        u.hash = '';
        globalThis.hashCleared = u.href;
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("cleared", "http://a/#f"),
            // Bare '?' stays in href, but the getter reports "" (spec).
            ("bareQuery", "http://a/?#f|"),
            ("bareHash", "http://a/?#|"),
            ("hashCleared", "http://a/?"),
        ],
    );
}

#[test]
fn url_search_params_canonicalize_and_accept_primitives() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.fromUrl = new URL('http://a/?q=hello%20world&caf%C3%A9=1');
        globalThis.canonical = fromUrl.searchParams.toString();
        globalThis.rawSearch = fromUrl.search;
        globalThis.fromNull = new URLSearchParams(null);
        globalThis.fromNumber = new URLSearchParams(5);
        globalThis.fromBool = new URLSearchParams(true);
        globalThis.fromEmpty = new URLSearchParams(undefined);
        "#,
    );
    assert_all(
        &mut core,
        &[
            ("canonical", "q=hello+world&caf%C3%A9=1"),
            // toString re-serializes without mutating the URL's raw query.
            ("rawSearch", "?q=hello%20world&caf%C3%A9=1"),
            ("fromNull.toString() + ':' + fromNull.size", ":0"),
            ("fromNumber.toString()", "5="),
            ("fromBool.toString()", "true="),
            ("fromEmpty.toString() + ':' + fromEmpty.size", ":0"),
        ],
    );
}

#[test]
fn headers_reject_invalid_init_shapes_and_hide_state() {
    let mut core = runtime();
    eval(
        &mut core,
        r#"
        globalThis.errors = '';
        function check(fn) { try { fn(); } catch (e) { globalThis.errors += e.name + ','; } }
        check(() => new Headers(5));
        check(() => new Headers(null));
        check(() => new Headers(true));
        check(() => new Headers('ab'));
        globalThis.h = new Headers({ 'X-A': '1' });
        "#,
    );
    assert_eq!(
        eval_string(&mut core, "errors"),
        "TypeError,TypeError,TypeError,TypeError,"
    );
    // Internal fields are no longer writable own properties.
    eval(
        &mut core,
        r#"
        globalThis.keys = Object.keys(h).join(',');
        // Assigning the old internal field names must not change behaviour:
        // the real state lives in a WeakMap.
        h.__guard = 'immutable';
        h.__list = [];
        globalThis.stillThere = h.get('x-a');
        h.append('X-B', '2');
        globalThis.appended = h.get('x-b');
        "#,
    );
    assert_all(
        &mut core,
        &[("keys", ""), ("stillThere", "1"), ("appended", "2")],
    );
}
