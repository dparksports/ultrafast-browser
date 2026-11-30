//! What pages use to move around, and to talk: `history`, the methods of
//! `location`, the `URL` class with `URLSearchParams`, and `postMessage`.
//!
//! `location` itself (its parts, and going somewhere by assigning to them)
//! is kept up to date by js.rs; the methods that ask for a navigation
//! hand the request to the browser, which applies it once the script
//! returns, as it does for an assignment.
//!
//! `history.pushState` and `replaceState` add to the browser's own history,
//! without loading anything: the document shows the new address, and going
//! back to such an entry of the same document only tells the page with a
//! `popstate` (the shell dispatches it; [`popstate`] builds it).

use std::cell::RefCell;
use std::rc::Rc;

use uf_js::{Array, Object, Value};
use url::Url;

use crate::browser::Browser;
use crate::js::{arg_str, native, text, EventInit, EventTarget, JsRef};

const INVALID_URL: &str = "TypeError: Invalid URL";
const CROSS_ORIGIN: &str =
    "SecurityError: The history entry may only be changed for a URL of this document's own origin.";

/// Everything this module adds to the globals and the window. (`URL`'s
/// static side — `canParse`, `createObjectURL` — is left out: a native
/// function carries no properties of its own in this engine.)
pub fn install(js: &JsRef) {
    let url_class = {
        let js = js.clone();
        native("URL", move |_it, args| new_url(&js, &args))
    };
    let params_class = {
        let js = js.clone();
        native("URLSearchParams", move |_it, args| new_params(&js, &args))
    };
    let post_message = {
        let js = js.clone();
        native("postMessage", move |_it, args| post_message(&js, &args))
    };
    let history = history_object(js);
    let (global, window) = {
        let state = js.borrow();
        let global = state.interp.borrow().global.clone();
        (global, state.window_obj.clone())
    };
    global.declare("URL", url_class.clone());
    global.declare("URLSearchParams", params_class.clone());
    let mut w = window.borrow_mut();
    w.set("URL", url_class);
    w.set("URLSearchParams", params_class);
    w.set("postMessage", post_message);
    w.set("history", history);
    drop(w);
    global.declare("history", prop(&window, "history"));
}

fn prop(o: &Object, name: &str) -> Value {
    o.borrow().get(name)
}

/// The `history` object: `back`, `forward`, `go`, `pushState`, `replaceState`.
/// (`length` and `state` are published on it before every turn, and right
/// after a script changes them: see [`publish_history`].)
fn history_object(js: &JsRef) -> Value {
    let history = Object::default();
    // a traversal is asynchronous in a browser; here it is asked for at
    // once, and the page hears of it with the `popstate` after the turn
    let back = {
        let js = js.clone();
        native("back", move |_it, _args| {
            traverse(&js, |b| {
                b.go_back();
            })
        })
    };
    let forward = {
        let js = js.clone();
        native("forward", move |_it, _args| {
            traverse(&js, |b| {
                b.go_forward();
            })
        })
    };
    let go = {
        let js = js.clone();
        native("go", move |_it, args| {
            let delta = args.first().map(|v| v.num()).unwrap_or(0.0).round() as i32;
            traverse(&js, |b| {
                b.go(delta);
            })
        })
    };
    let push = {
        let js = js.clone();
        native("pushState", move |_it, args| {
            change_entry(&js, &args, false)
        })
    };
    let replace = {
        let js = js.clone();
        native("replaceState", move |_it, args| {
            change_entry(&js, &args, true)
        })
    };
    {
        let mut h = history.borrow_mut();
        h.set("back", back);
        h.set("forward", forward);
        h.set("go", go);
        h.set("pushState", push);
        h.set("replaceState", replace);
    }
    Value::Object(history)
}

/// `pushState(state, title, url)` / `replaceState(state, title, url)`: the
/// `url` (resolved against the document's, `None` for the document's own)
/// has to be of this document's origin.
fn change_entry(js: &JsRef, args: &[Value], replace: bool) -> Result<Value, String> {
    let state = args.first().cloned().unwrap_or(Value::Null);
    let url = {
        let state = js.borrow();
        let current = state.page_url();
        match args
            .get(2)
            .filter(|v| !matches!(v, Value::Undefined | Value::Null))
        {
            Some(Value::Str(href)) => {
                let Some(target) = resolve(&current, href) else {
                    return Err(INVALID_URL.to_string());
                };
                if !same_origin(&current, &target) {
                    return Err(CROSS_ORIGIN.to_string());
                }
                target
            }
            Some(_) => return Err(INVALID_URL.to_string()),
            None => current,
        }
    };
    let at = {
        let state = js.borrow();
        let mut b = state.browser.borrow_mut();
        if replace {
            b.replace_history(&url);
        } else {
            b.push_history(&url);
        }
        b.history_idx
    };
    js.borrow().history_states.borrow_mut().insert(at, state);
    publish_history(&js.borrow());
    refresh_location(&js.borrow(), &url);
    Ok(Value::Undefined)
}

/// Put `history.length` and `history.state` on the `history` object as they
/// are now: before every turn, and right after a script changes them.
pub fn publish_history(state: &crate::js::JsState) {
    let (length, at) = {
        let b = state.browser.borrow();
        (b.history.len(), b.history_idx)
    };
    let entry = state.history_states.borrow().get(&at).cloned();
    if let Value::Object(h) = prop(&state.window_obj, "history") {
        let mut h = h.borrow_mut();
        h.set("length", Value::Num(length as f64));
        h.set("state", entry.unwrap_or(Value::Null));
    }
}

/// One part of a `location`: its name, and how it reads off a URL.
type Part = (&'static str, &'static dyn Fn(&Url) -> String);

/// The `location` object's parts for `url`, as the page will read them.
pub(crate) fn refresh_location(state: &crate::js::JsState, url: &str) {
    let Value::Object(location) = prop(&state.window_obj, "location") else {
        return;
    };
    let parsed = Url::parse(url).ok();
    let part = |f: &dyn Fn(&Url) -> String| parsed.as_ref().map(f).unwrap_or_default();
    let parts: [Part; 8] = [
        ("protocol", &|u: &Url| format!("{}:", u.scheme())),
        ("host", &host_of),
        ("hostname", &|u: &Url| {
            u.host_str().unwrap_or("").to_string()
        }),
        ("port", &|u: &Url| {
            u.port().map(|p| p.to_string()).unwrap_or_default()
        }),
        ("pathname", &|u: &Url| u.path().to_string()),
        ("search", &|u: &Url| {
            u.query().map(|q| format!("?{q}")).unwrap_or_default()
        }),
        ("hash", &|u: &Url| {
            u.fragment().map(|f| format!("#{f}")).unwrap_or_default()
        }),
        ("origin", &origin_of),
    ];
    let mut o = location.borrow_mut();
    o.set("href", text(url));
    for (name, f) in parts {
        o.set(name, text(part(f)));
    }
}

/// `location.assign(url)`, `location.replace(url)` and `location.reload()`:
/// the navigation happens once the script returns. (The parts of `location`
/// are plain values; assigning to them is read by js.rs at the end of the
/// turn.)
pub fn location_methods(js: &JsRef) -> Vec<(&'static str, Value)> {
    let go = |replace: bool, reload: bool| {
        let js = js.clone();
        native("assign", move |_it, args| {
            let target = if reload {
                js.borrow().page_url()
            } else {
                let current = js.borrow().page_url();
                match resolve(&current, &arg_str(&args, 0)) {
                    Some(url) => url,
                    None => return Err(INVALID_URL.to_string()),
                }
            };
            let state = js.borrow();
            let mut b = state.browser.borrow_mut();
            if replace {
                b.js_replace = Some(target);
            } else {
                b.js_navigate = Some(target);
            }
            Ok(Value::Undefined)
        })
    };
    vec![
        ("assign", go(false, false)),
        ("replace", go(true, false)),
        ("reload", go(true, true)),
    ]
}

/// The `popstate` for the history entry the page went back or forward to,
/// when it was reached without a load: `event.state` is what `pushState` or
/// `replaceState` was given for it.
pub fn popstate(js: &JsRef, at: usize) -> EventInit {
    let state = js.borrow().history_states.borrow().get(&at).cloned();
    EventInit::new("popstate", EventTarget::Window)
        .with_field("state", state.unwrap_or_else(|| Value::Null))
}

/// The `message` event for the next thing `postMessage` queued, if any.
pub fn message(js: &JsRef) -> Option<EventInit> {
    let (data, origin) = js.borrow().messages.borrow_mut().pop_front()?;
    let source = {
        let state = js.borrow();
        Value::Object(state.window_obj.clone())
    };
    Some(
        EventInit::new("message", EventTarget::Window)
            .with_field("data", data)
            .with_field("origin", text(origin))
            .with_field("source", source)
            .with_field("lastEventId", text(""))
            .with_field("ports", Value::Array(Array::default())),
    )
}

fn post_message(js: &JsRef, args: &[Value]) -> Result<Value, String> {
    let data = args.first().cloned().unwrap_or(Value::Null);
    let origin = js.borrow().page_origin();
    // the message reaches the page on a turn of its own — and not at all
    // when the target origin is named and is not this document's
    let allowed = match args.get(1) {
        None | Some(Value::Undefined) => true,
        Some(target) => {
            let target = target.str_value();
            target == "*" || target == "/" || target == origin
        }
    };
    if allowed {
        js.borrow().messages.borrow_mut().push_back((data, origin));
    }
    Ok(Value::Undefined)
}

fn host_of(u: &Url) -> String {
    match (u.host_str(), u.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        _ => String::new(),
    }
}

fn origin_of(u: &Url) -> String {
    u.origin().ascii_serialization()
}

/// Whether `target` is a URL of the same origin as `base`: the same scheme,
/// host and port. (A `file:` page has an opaque origin that never compares
/// equal to another; by scheme and host — none — local pages are of one.)
fn same_origin(base: &str, target: &str) -> bool {
    match (Url::parse(base), Url::parse(target)) {
        (Ok(a), Ok(b)) => {
            a.scheme() == b.scheme()
                && a.host_str().unwrap_or("") == b.host_str().unwrap_or("")
                && a.port_or_known_default() == b.port_or_known_default()
        }
        // a document without a URL that parses (about:blank) may only stay put
        _ => base == target,
    }
}

fn resolve(base: &str, href: &str) -> Option<String> {
    match Url::parse(base) {
        Ok(base) => base.join(href).ok().map(|u| u.to_string()),
        Err(_) => Url::parse(href).ok().map(|u| u.to_string()),
    }
}

/// `new URL(input, base?)`: `None` when it does not parse.
fn parse_url(js: &JsRef, args: &[Value]) -> Option<Url> {
    let input = match args.first()? {
        Value::Str(s) => s.clone(),
        Value::Object(o) => match o.borrow().get("href") {
            Value::Str(s) => s,
            _ => return None,
        },
        other => other.str_value(),
    };
    let base = match args.get(1) {
        Some(Value::Str(s)) => Some(s.clone()),
        Some(Value::Object(o)) => match o.borrow().get("href") {
            Value::Str(s) => Some(s),
            _ => None,
        },
        _ => None,
    };
    let _ = js;
    parse_with(input.as_str(), base.as_deref())
}

fn parse_with(input: &str, base: Option<&str>) -> Option<Url> {
    match base {
        Some(base) => Url::options()
            .base_url(Some(&Url::parse(base).ok()?))
            .parse(input)
            .ok(),
        None => Url::parse(input).ok(),
    }
}

fn new_url(js: &JsRef, args: &[Value]) -> Result<Value, String> {
    let Some(url) = parse_url(js, args) else {
        return Err(INVALID_URL.to_string());
    };
    let o = Object::default();
    {
        let mut p = o.borrow_mut();
        p.set("href", text(url.to_string()));
        p.set("protocol", text(format!("{}:", url.scheme())));
        p.set("host", text(host_of(&url)));
        p.set("hostname", text(url.host_str().unwrap_or("")));
        p.set(
            "port",
            text(url.port().map(|p| p.to_string()).unwrap_or_default()),
        );
        p.set("pathname", text(url.path()));
        p.set(
            "search",
            text(url.query().map(|q| format!("?{q}")).unwrap_or_default()),
        );
        p.set(
            "hash",
            text(url.fragment().map(|f| format!("#{f}")).unwrap_or_default()),
        );
        p.set("origin", text(origin_of(&url)));
        p.set("username", text(url.username()));
        p.set("password", text(url.password().unwrap_or("")));
        p.set("searchParams", params_value(&url));
        // both hand out the address as it was parsed
        let (href, json) = (url.to_string(), url.to_string());
        let to_string = native("toString", move |_it, _args| Ok(text(href.clone())));
        p.set("toString", to_string);
        let to_json = native("toJSON", move |_it, _args| Ok(text(json.clone())));
        p.set("toJSON", to_json);
    }
    // a page that reads `href` after changing `pathname` and the rest expects
    // the parts to have been written back: they are not (a plain object has
    // no setters here), which the README says
    Ok(Value::Object(o))
}

/// The `URLSearchParams` for a URL's query: its pairs as they stand.
fn params_value(url: &Url) -> Value {
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    params_object(Pairs::new(pairs))
}

/// A list of pairs with the methods that read and change it.
struct Pairs {
    pairs: RefCell<Vec<(String, String)>>,
}

impl Pairs {
    fn new(pairs: Vec<(String, String)>) -> Rc<Self> {
        Rc::new(Pairs {
            pairs: RefCell::new(pairs),
        })
    }
}

fn params_object(pairs: Rc<Pairs>) -> Value {
    let o = Object::default();
    let method = |name: &'static str, f: fn(&Pairs, &[Value]) -> Value| {
        let pairs = pairs.clone();
        native(name, move |_it, args| Ok(f(&pairs, &args)))
    };
    {
        let mut p = o.borrow_mut();
        p.set(
            "append",
            method("append", |p, args| {
                p.pairs
                    .borrow_mut()
                    .push((arg_str(args, 0), arg_str(args, 1)));
                Value::Undefined
            }),
        );
        p.set(
            "delete",
            method("delete", |p, args| {
                let name = arg_str(args, 0);
                p.pairs.borrow_mut().retain(|(k, _)| *k != name);
                Value::Undefined
            }),
        );
        p.set(
            "get",
            method("get", |p, args| {
                let name = arg_str(args, 0);
                match p.pairs.borrow().iter().find(|(k, _)| *k == name) {
                    Some((_, v)) => text(v.clone()),
                    None => Value::Null,
                }
            }),
        );
        p.set(
            "getAll",
            method("getAll", |p, args| {
                let name = arg_str(args, 0);
                Value::Array(Array::new(
                    p.pairs
                        .borrow()
                        .iter()
                        .filter(|(k, _)| *k == name)
                        .map(|(_, v)| text(v.clone()))
                        .collect(),
                ))
            }),
        );
        p.set(
            "has",
            method("has", |p, args| {
                let name = arg_str(args, 0);
                Value::Bool(p.pairs.borrow().iter().any(|(k, _)| *k == name))
            }),
        );
        p.set(
            "set",
            method("set", |p, args| {
                let (name, value) = (arg_str(args, 0), arg_str(args, 1));
                let mut pairs = p.pairs.borrow_mut();
                match pairs.iter().position(|(k, _)| *k == name) {
                    Some(i) => pairs[i].1 = value,
                    None => pairs.push((name, value)),
                }
                Value::Undefined
            }),
        );
        p.set(
            "sort",
            method("sort", |p, _args| {
                p.pairs.borrow_mut().sort();
                Value::Undefined
            }),
        );
        p.set(
            "toString",
            method("toString", |p, _args| text(serialize(&p.pairs.borrow()))),
        );
    }
    // `size` as the list stands now (it is a plain value: it does not follow
    // later changes — `toString()` and `getAll()` always do)
    o.borrow_mut()
        .set("size", Value::Num(pairs.pairs.borrow().len() as f64));
    Value::Object(o)
}

/// The pairs as a query string, without the `?`.
fn serialize(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `application/x-www-form-urlencoded`: spaces are `+`, the rest as a
/// percent-encoding of UTF-8.
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `new URLSearchParams(init?)`: a query string (`?a=b`), an object of
/// keys and values, or an array of pairs.
fn new_params(js: &JsRef, args: &[Value]) -> Result<Value, String> {
    let _ = js;
    let pairs = match args.first() {
        None => Vec::new(),
        Some(Value::Str(s)) => parse_query(s),
        Some(Value::Object(o)) => o
            .borrow()
            .props
            .iter()
            .map(|(k, v)| (k.clone(), v.str_value()))
            .collect(),
        Some(Value::Array(a)) => {
            let mut pairs = Vec::new();
            for pair in a.borrow().iter() {
                if let Value::Array(pair) = pair {
                    let pair = pair.borrow();
                    pairs.push((
                        pair.first().map(|v| v.str_value()).unwrap_or_default(),
                        pair.get(1).map(|v| v.str_value()).unwrap_or_default(),
                    ));
                }
            }
            pairs
        }
        Some(other) => parse_query(&other.str_value()),
    };
    Ok(params_object(Pairs::new(pairs)))
}

/// A query string's pairs: `a=b&c`, with `+` for a space.
fn parse_query(s: &str) -> Vec<(String, String)> {
    let s = s.trim_start_matches('?');
    s.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (decode(k), decode(v)),
            None => (decode(part), String::new()),
        })
        .collect()
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Go back or forward in the history, and bring `location` and `history`
/// up to date at once: the end-of-turn check of `location` must not take
/// the address the page was showing for an assignment. What this moved to
/// within the document, the shell tells the page with a `popstate`.
fn traverse(js: &JsRef, go: impl FnOnce(&mut Browser)) -> Result<Value, String> {
    let url = {
        let state = js.borrow();
        let mut b = state.browser.borrow_mut();
        go(&mut b);
        b.doc.as_ref().map(|d| d.url.clone()).unwrap_or_default()
    };
    let state = js.borrow();
    refresh_location(&state, &url);
    publish_history(&state);
    Ok(Value::Undefined)
}
