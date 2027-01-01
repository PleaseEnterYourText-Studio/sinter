//! WHATWG `URL` / `URLSearchParams` backed by the `url` crate.
//!
//! The parsed [`Url`] lives in `OpState` as a typed resource; the bootstrap
//! JS keeps only the rid. Getters, setters and search-param operations are
//! thin synchronous ops, so there is exactly one parser and one serializer
//! (the `url` crate implements the WHATWG URL Standard) and no JS-side copy
//! of percent-encoding rules. `fetch` (Step 2c) can take the same rid and
//! read the `Url` directly.
//!
//! Ops select a component/action by **name** (a string) rather than a numeric
//! code, so the JS and Rust sides do not maintain a shared enum table.
//!
//! # rid reclamation responsibilities
//!
//! | Resource | Creator | Normal close | On abort | Runtime drop |
//! |---|---|---|---|---|
//! | `Url` (rid) | `op_url_parse`, `op_url_params_new` | no explicit close needed (plain value, no external resource) | never closed — URL ops are synchronous and cannot be aborted | destroyed with `OpState`, exactly once |

use ::url::form_urlencoded;
use ::url::{Host, Url};
use sinter_core::{OpError, OpInvocation, OpResult, OpState, Value};

/// Carrier used by standalone `URLSearchParams` instances. Only its query is
/// ever exposed; `PARAMS_BASE` is an internal implementation detail, never a
/// JS-visible URL.
const PARAMS_BASE: &str = "http://sinter.invalid/";

fn op_url_parse(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let input = invocation.arg_string(0)?;
    let base = invocation.arg_optional_string(1)?;
    let parsed = match base {
        Some(base) => {
            let base = Url::parse(&base).map_err(|_| OpError::type_error("Invalid base URL"))?;
            base.join(&input)
                .map_err(|_| OpError::type_error("Invalid URL"))?
        }
        None => Url::parse(&input).map_err(|_| OpError::type_error("Invalid URL"))?,
    };
    let rid = put_js_rid(state, parsed)?;
    Ok(OpResult::Sync(Value::from_i32(rid)))
}

/// Stores a resource and returns its rid as an `i32`. The range check happens
/// before insertion so an overflow cannot leave an orphan resource behind.
fn put_js_rid(state: &mut OpState, value: Url) -> Result<i32, OpError> {
    if state.allocated_count() >= i32::MAX as u32 {
        return Err(OpError::internal("rid exceeds i32"));
    }
    let rid = state.put(value);
    i32::try_from(rid).map_err(|_| OpError::internal("rid exceeds i32"))
}

fn op_url_params_new(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let init = invocation.arg_optional_string(0)?;
    let mut url =
        Url::parse(PARAMS_BASE).expect("PARAMS_BASE is a static, valid absolute URL (invariant)");
    if let Some(init) = init {
        set_from_serialized(&mut url, &init);
    }
    let rid = put_js_rid(state, url)?;
    Ok(OpResult::Sync(Value::from_i32(rid)))
}

fn op_url_get(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    let part = invocation.arg_string(1)?;
    let Some(url) = state.get::<Url>(rid) else {
        return Err(OpError::ResourceNotFound { rid });
    };
    let text = url_component(url, &part)
        .ok_or_else(|| OpError::internal(format!("unknown URL component: {part}")))?;
    Ok(OpResult::Sync(invocation.string_value(&text)))
}

fn op_url_set(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    let part = invocation.arg_string(1)?;
    let value = invocation.arg_string(2)?;
    let Some(url) = state.get_mut::<Url>(rid) else {
        return Err(OpError::ResourceNotFound { rid });
    };
    let applied = set_url_component(url, &part, &value)
        .ok_or_else(|| OpError::internal(format!("unknown URL component: {part}")))?;
    Ok(OpResult::Sync(Value::from_bool(applied)))
}

/// One op covering the `URLSearchParams` surface. `name`/`value`/`index`
/// are optional and only the ones relevant to `action` are read.
fn op_url_params(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    let action = invocation.arg_string(1)?;
    let name = invocation.arg_optional_string(2)?;
    let value = invocation.arg_optional_string(3)?;
    let index = invocation.arg_i32(4)?;

    // Read-only actions take an immutable borrow; mutations take a mutable
    // one. Both build the returned JS string through `invocation`, which is
    // independent of the `OpState` borrow.
    if matches!(
        action.as_str(),
        "size" | "get" | "has" | "key" | "value" | "toString"
    ) {
        let Some(url) = state.get::<Url>(rid) else {
            return Err(OpError::ResourceNotFound { rid });
        };
        return params_read(invocation, url, &action, name.as_deref(), index);
    }
    let Some(url) = state.get_mut::<Url>(rid) else {
        return Err(OpError::ResourceNotFound { rid });
    };
    params_write(url, &action, name.as_deref(), value.as_deref())
}

fn url_component(url: &Url, part: &str) -> Option<String> {
    let text = match part {
        "href" => url.as_str().to_owned(),
        "protocol" => format!("{}:", url.scheme()),
        "host" => {
            let mut host = url.host_str().unwrap_or("").to_owned();
            if let Some(port) = url.port() {
                host.push(':');
                host.push_str(&port.to_string());
            }
            host
        }
        "hostname" => url.host_str().unwrap_or("").to_owned(),
        "port" => url.port().map(|port| port.to_string()).unwrap_or_default(),
        "pathname" => url.path().to_owned(),
        // WHATWG getters return the empty string for both a null and an
        // empty query/fragment (a bare '?' or '#' stays in `href` only).
        "search" => match url.query() {
            Some(query) if !query.is_empty() => format!("?{query}"),
            _ => String::new(),
        },
        "hash" => match url.fragment() {
            Some(fragment) if !fragment.is_empty() => format!("#{fragment}"),
            _ => String::new(),
        },
        "origin" => url.origin().ascii_serialization(),
        "username" => url.username().to_owned(),
        "password" => url.password().unwrap_or("").to_owned(),
        _ => return None,
    };
    Some(text)
}

/// Applies a WHATWG URL setter. Returns `false` when the spec says the
/// setter must silently do nothing (invalid `href`, forbidden scheme
/// change, invalid port/host on a cannot-be-a-base URL).
fn set_url_component(url: &mut Url, part: &str, value: &str) -> Option<bool> {
    let applied = match part {
        "href" => match Url::parse(value) {
            Ok(parsed) => {
                *url = parsed;
                true
            }
            Err(_) => false,
        },
        "protocol" => url.set_scheme(value.trim_end_matches(':')).is_ok(),
        "username" => url.set_username(value).is_ok(),
        "password" => url.set_password(Some(value)).is_ok(),
        // `host` parses `host[:port]`: the host must succeed as a whole, an
        // invalid port is ignored while the host still changes, and a bare
        // host leaves any existing port untouched (WHATWG host state).
        "host" => set_host(url, value),
        "hostname" => url.set_host(Some(value)).is_ok(),
        "port" => {
            if value.is_empty() {
                url.set_port(None).is_ok()
            } else if value.bytes().all(|byte| byte.is_ascii_digit()) {
                match value.parse::<u16>() {
                    Ok(port) => url.set_port(Some(port)).is_ok(),
                    // Out-of-range port: validation error, ignored.
                    Err(_) => false,
                }
            } else {
                false
            }
        }
        "pathname" => {
            url.set_path(value);
            true
        }
        // WHATWG: an empty input clears the query/fragment; otherwise the
        // leading '?'/'#' is stripped even if the remainder is empty, which
        // keeps the bare '?'/'#' marker in `href`.
        "search" => {
            if value.is_empty() {
                url.set_query(None);
            } else {
                url.set_query(Some(value.strip_prefix('?').unwrap_or(value)));
            }
            true
        }
        "hash" => {
            if value.is_empty() {
                url.set_fragment(None);
            } else {
                url.set_fragment(Some(value.strip_prefix('#').unwrap_or(value)));
            }
            true
        }
        _ => return None,
    };
    Some(applied)
}

/// Splits `host[:port]` the way the WHATWG host state does: a bracketed
/// IPv6 literal runs to the closing `]`, otherwise the host ends at the
/// first `:`. Returns `(None, None)` when the input cannot be split
/// (unterminated IPv6 literal or trailing garbage after the bracket).
fn split_host_port(value: &str) -> (Option<&str>, Option<&str>) {
    if let Some(rest) = value.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return (None, None);
        };
        let host = &value[..close + 2];
        let tail = &value[close + 2..];
        if tail.is_empty() {
            return (Some(host), None);
        }
        return match tail.strip_prefix(':') {
            Some(port) => (Some(host), Some(port)),
            None => (None, None),
        };
    }
    match value.find(':') {
        Some(index) => (Some(&value[..index]), Some(&value[index + 1..])),
        None => (Some(value), None),
    }
}

/// WHATWG `URL.host` setter: update host (required) and port (only when the
/// input carried one). Mutates a clone so a failed host leaves the URL
/// untouched.
fn set_host(url: &mut Url, value: &str) -> bool {
    let (host, port) = split_host_port(value);
    let Some(host) = host.filter(|host| !host.is_empty()) else {
        return false;
    };
    let Ok(host) = Host::parse(host) else {
        return false;
    };
    let mut candidate = url.clone();
    // `set_host` leaves the port unchanged; a failed host parse leaves the
    // whole URL untouched.
    if candidate.set_host(Some(&host.to_string())).is_err() {
        return false;
    }
    if let Some(port) = port {
        if port.is_empty() {
            let _ = candidate.set_port(None);
        } else if port.bytes().all(|byte| byte.is_ascii_digit()) {
            let parsed = port.parse::<u16>().ok();
            if let Some(port) = parsed {
                let _ = candidate.set_port(Some(port));
            }
            // Invalid (out-of-range) port: ignored, host still applies.
        }
    }
    *url = candidate;
    true
}

/// Replaces the params from an `application/x-www-form-urlencoded` string.
/// `Url::set_query` stores the raw text, so decode into pairs and re-encode
/// through `query_pairs_mut` to get the canonical urlencoded serialization
/// (spaces as `+`, WHATWG percent-encode set, `#` encoded rather than
/// treated as a fragment).
fn set_from_serialized(url: &mut Url, input: &str) {
    let stripped = input.strip_prefix('?').unwrap_or(input);
    url.set_query(Some(stripped));
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    write_pairs(url, pairs);
}

fn write_pairs(url: &mut Url, pairs: Vec<(String, String)>) {
    // `Serializer::finish` leaves a bare '?' behind for an empty list;
    // spec-wise the query must be null so `url.search` is "".
    if pairs.is_empty() {
        url.set_query(None);
        return;
    }
    let mut serializer = url.query_pairs_mut();
    serializer.clear();
    serializer.extend_pairs(
        pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    serializer.finish();
}

fn pairs(url: &Url) -> Vec<(String, String)> {
    url.query_pairs().into_owned().collect()
}

fn params_read(
    invocation: &OpInvocation<'_>,
    url: &Url,
    action: &str,
    name: Option<&str>,
    index: i32,
) -> Result<OpResult, OpError> {
    let result = match action {
        // Every read action walks the query iterator directly instead of
        // materializing the whole pair list: a single `size`/`get`/`key`
        // call no longer allocates O(n) strings.
        "size" => Value::from_i32(i32::try_from(url.query_pairs().count()).unwrap_or(i32::MAX)),
        "get" => match name {
            Some(name) => match url.query_pairs().find(|(key, _)| key.as_ref() == name) {
                Some((_, value)) => invocation.string_value(&value),
                None => Value::UNDEFINED,
            },
            None => Value::UNDEFINED,
        },
        "has" => Value::from_bool(
            name.is_some_and(|name| url.query_pairs().any(|(key, _)| key.as_ref() == name)),
        ),
        "key" => params_entry(url, index)
            .map(|(key, _)| invocation.string_value(&key))
            .unwrap_or(Value::UNDEFINED),
        "value" => params_entry(url, index)
            .map(|(_, value)| invocation.string_value(&value))
            .unwrap_or(Value::UNDEFINED),
        // `URLSearchParams.prototype.toString` is the
        // application/x-www-form-urlencoded serializer over the decoded
        // pairs, not the raw query text: `%20` re-serializes as `+` and
        // non-ASCII characters are re-encoded canonically.
        "toString" => {
            let mut serializer = form_urlencoded::Serializer::new(String::new());
            serializer.extend_pairs(url.query_pairs());
            invocation.string_value(&serializer.finish())
        }
        _ => {
            return Err(OpError::internal(format!(
                "unknown URLSearchParams action: {action}"
            )));
        }
    };
    Ok(OpResult::Sync(result))
}

fn params_write(
    url: &mut Url,
    action: &str,
    name: Option<&str>,
    value: Option<&str>,
) -> Result<OpResult, OpError> {
    let name = name.unwrap_or("");
    let value = value.unwrap_or("");
    match action {
        "append" => {
            let mut current = pairs(url);
            current.push((name.to_owned(), value.to_owned()));
            write_pairs(url, current);
        }
        // WHATWG: replace the value of the first matching pair, drop any
        // other pairs with that name, or append if there was no match.
        "set" => {
            let mut result: Vec<(String, String)> = Vec::new();
            let mut seen = false;
            for (key, existing) in pairs(url) {
                if key == name {
                    if !seen {
                        seen = true;
                        result.push((name.to_owned(), value.to_owned()));
                    }
                } else {
                    result.push((key, existing));
                }
            }
            if !seen {
                result.push((name.to_owned(), value.to_owned()));
            }
            write_pairs(url, result);
        }
        "delete" => {
            let current = pairs(url);
            write_pairs(
                url,
                current.into_iter().filter(|(key, _)| key != name).collect(),
            );
        }
        "sort" => {
            let mut current = pairs(url);
            // WHATWG sorts by name code units, stably, keeping value order.
            // UTF-8 byte order agrees with UTF-16 code-unit order for all
            // BMP characters (non-BMP divergence is a documented boundary).
            current.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            write_pairs(url, current);
        }
        _ => {
            return Err(OpError::internal(format!(
                "unknown URLSearchParams action: {action}"
            )));
        }
    }
    Ok(OpResult::Sync(Value::UNDEFINED))
}

fn params_entry(url: &Url, index: i32) -> Option<(String, String)> {
    let index = usize::try_from(index).ok()?;
    url.query_pairs()
        .nth(index)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
}

/// Ops contributed by this module to [`crate::WebExtension`].
pub(crate) fn descriptors() -> Vec<sinter_core::OpDescriptor> {
    use sinter_core::OpDescriptor;
    vec![
        OpDescriptor::sync("op_url_parse", op_url_parse),
        OpDescriptor::sync("op_url_params_new", op_url_params_new),
        OpDescriptor::sync("op_url_get", op_url_get),
        OpDescriptor::sync("op_url_set", op_url_set),
        OpDescriptor::sync("op_url_params", op_url_params),
    ]
}
