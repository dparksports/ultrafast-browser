//! What pages use the network for: `localStorage` and `sessionStorage`,
//! `XMLHttpRequest` and `WebSocket`. A script sees each object as a façade
//! node (a `Proxy` in js.rs): every property read or write, and every method
//! call, goes to the state kept here.
//!
//! What waits on the network runs on a thread of its own and reports back
//! through a `ScriptSink`; [`deliver`] hands it to the page on the page's own
//! thread, as a turn of its own.
//!
//! Without the CORS protocol (not here), an XMLHttpRequest may read only
//! what is same-origin with the document, or a data: URL: anything else is
//! refused without being sent. A WebSocket may connect anywhere, as browsers
//! allow it; the server sees the page's `Origin` and decides.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use uf_dom::{Node, NodeId, NodeRef};
use uf_js::{Array, Interp, Object, Value};
use uf_net::{
    request::Response, LoadError, Request, Storage, StorageError, TransportError, WsEvent,
    WsMessage, WsSender,
};

use crate::browser::{Browser, ScriptMessage, ScriptSink};
use crate::js::{arg_str, call_handler, native, text, JsRef, JsState, Proxy};

// ---------------------------------------------------------------- shared

/// What a page with no origin (about:, data:) gets from `localStorage` and
/// `sessionStorage`.
const NO_STORAGE: &str = "SecurityError: Access is denied for this document.";

/// RFC 9110's `token`: what an HTTP method, a header name or a WebSocket
/// subprotocol may be made of.
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// `href` as an absolute URL, relative to the page's `base` when it has one.
fn absolute(base: &str, href: &str) -> Option<String> {
    match url::Url::parse(base) {
        Ok(base) => base.join(href).ok(),
        Err(_) => url::Url::parse(href).ok(),
    }
    .map(|url| url.to_string())
}

/// Run `target`'s `on<name>` handler with an event of that name and these
/// fields. `this`, `event.target` and `event.currentTarget` are `target`.
fn fire(
    it: &mut Interp,
    handlers: &HashMap<String, Value>,
    target: &NodeRef,
    name: &str,
    fields: &[(&str, Value)],
) {
    let Some(func) = handlers.get(name).cloned() else {
        return;
    };
    let ev = Object::default();
    {
        let mut p = ev.borrow_mut();
        p.set("type", text(name));
        for key in ["target", "currentTarget", "srcElement"] {
            p.set(key, Value::DomNode(target.clone()));
        }
        for (key, value) in fields {
            p.set(key, value.clone());
        }
    }
    call_handler(it, &ev, &func, Value::DomNode(target.clone()));
}

/// The network objects of a page.
pub struct Net {
    /// where threads would report to from here on; the windowed shell has
    /// each thread take a fresh sink from the browser instead (tagged with
    /// the navigation that starts the work). Without an event loop, the
    /// page is handed what queued here by `JsState::deliver_pending`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub sink: ScriptSink,
    xhrs: RefCell<HashMap<u64, Xhr>>,
    sockets: RefCell<HashMap<u64, Socket>>,
    next_id: Cell<u64>,
    /// the `localStorage` (false) and `sessionStorage` (true) façades
    storage: RefCell<HashMap<bool, NodeRef>>,
}

impl Net {
    pub fn new(browser: &Browser) -> Net {
        Net {
            sink: browser.script_sink(),
            xhrs: RefCell::new(HashMap::new()),
            sockets: RefCell::new(HashMap::new()),
            next_id: Cell::new(1),
            storage: RefCell::new(HashMap::new()),
        }
    }

    /// A node that stands for a new object to scripts: `proxy` makes its id
    /// into the kind of façade it is.
    fn facade(
        &self,
        proxies: &RefCell<HashMap<NodeId, Proxy>>,
        proxy: fn(u64) -> Proxy,
    ) -> (u64, NodeRef) {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let node = Node::element("__object");
        proxies.borrow_mut().insert(node.borrow().id, proxy(id));
        (id, node)
    }
}

/// Drop everything a document's scripts started on the network, so that it
/// cannot act on the next one: sockets are closed, requests forgotten. The
/// storage objects stay, under new façades (the old ones were unregistered).
pub fn reset(state: &JsState) {
    let sockets = std::mem::take(&mut *state.net.sockets.borrow_mut());
    for socket in sockets.into_values() {
        // the thread that drives it ends once the peer answered, or timed out
        if let Some(sender) = socket.sender {
            let _ = sender.close(None, "");
        }
    }
    state.net.xhrs.borrow_mut().clear();
    put_storage(state);
}

/// Hand the page what a thread finished for it: an XMLHttpRequest's
/// response, or the next event of a WebSocket. Its handlers run as a turn of
/// their own.
pub fn deliver(state: &JsState, message: ScriptMessage) {
    state.refresh_document();
    state.turn(|state, it| match message {
        ScriptMessage::Xhr { id, result } => xhr_done(it, state, id, result),
        ScriptMessage::Socket { id, event } => socket_event(it, state, id, event),
    });
}

/// The constructors and the two storage objects, on the globals and the window.
pub fn install(js: &JsRef) {
    let xhr = {
        let js = js.clone();
        native("XMLHttpRequest", move |_it, _args| Ok(new_xhr(&js)))
    };
    let socket = {
        let js = js.clone();
        native("WebSocket", move |_it, args| new_socket(&js, &args))
    };
    let (global, window) = {
        let state = js.borrow();
        let global = state.interp.borrow().global.clone();
        (global, state.window_obj.clone())
    };
    for (name, value) in [("XMLHttpRequest", xhr), ("WebSocket", socket)] {
        global.declare(name, value.clone());
        window.borrow_mut().set(name, value);
    }
    let state = js.borrow();
    put_storage(&state);
}

/// Fresh `localStorage` and `sessionStorage` façades on the globals and the
/// window; the stores behind them are whatever they were.
fn put_storage(state: &JsState) {
    state.net.storage.borrow_mut().clear();
    let global = state.interp.borrow().global.clone();
    let window = state.window_obj.clone();
    for (name, session) in [("localStorage", false), ("sessionStorage", true)] {
        let value = storage_value(state, session);
        global.declare(name, value.clone());
        window.borrow_mut().set(name, value);
    }
}

// ---------------------------------------------------------------- storage

/// The `localStorage` or `sessionStorage` object: one façade per kind.
fn storage_value(state: &JsState, session: bool) -> Value {
    if let Some(node) = state.net.storage.borrow().get(&session) {
        return Value::DomNode(node.clone());
    }
    let node = Node::element(if session {
        "__sessionStorage"
    } else {
        "__localStorage"
    });
    state.net.storage.borrow_mut().insert(session, node.clone());
    state
        .proxies
        .borrow_mut()
        .insert(node.borrow().id, Proxy::Storage(session));
    Value::DomNode(node)
}

/// Call `f` with the page's storage (the session's, or the persistent one)
/// and the origin it belongs to.
fn with_storage<R>(
    state: &JsState,
    session: bool,
    f: impl FnOnce(&mut Storage, &str) -> R,
) -> Result<R, String> {
    let browser = state.browser.borrow();
    let origin = browser
        .storage_origin()
        .ok_or_else(|| NO_STORAGE.to_string())?;
    let store = if session {
        &browser.session_storage
    } else {
        &browser.local_storage
    };
    let out = f(&mut store.borrow_mut(), &origin);
    Ok(out)
}

fn storage_error(error: StorageError) -> String {
    match error {
        StorageError::QuotaExceeded => {
            "QuotaExceededError: the storage quota of 5 MiB is exceeded".to_string()
        }
        StorageError::Io(error) => format!("the storage could not be written: {error}"),
    }
}

fn storage_method(
    name: &'static str,
    js: &JsRef,
    session: bool,
    f: impl Fn(&mut Storage, &str, &[Value]) -> Result<Value, String> + 'static,
) -> Value {
    let js = js.clone();
    native(name, move |_it, args| {
        let state = js.borrow();
        with_storage(&state, session, |store, origin| f(store, origin, &args))?
    })
}

/// A storage object's length, its methods, and for any other name the value
/// under that key (`localStorage.foo`), or `null`.
pub(crate) fn storage_get(js: &JsRef, session: bool, key: &str) -> Result<Value, String> {
    Ok(match key {
        "length" => {
            let state = js.borrow();
            Value::Num(with_storage(&state, session, |store, origin| store.len(origin))? as f64)
        }
        "key" => storage_method("key", js, session, |store, origin, args| {
            let i = args.first().map(|v| v.num()).unwrap_or(0.0).max(0.0) as usize;
            Ok(store
                .keys(origin)
                .get(i)
                .map(|k| text(k.clone()))
                .unwrap_or(Value::Null))
        }),
        "getItem" => storage_method("getItem", js, session, |store, origin, args| {
            Ok(store
                .get(origin, &arg_str(args, 0))
                .map(Value::Str)
                .unwrap_or(Value::Null))
        }),
        "setItem" => storage_method("setItem", js, session, |store, origin, args| {
            let value = match args.get(1) {
                Some(Value::Undefined) | None => "undefined".to_string(),
                Some(v) => v.str_value(),
            };
            store
                .set(origin, &arg_str(args, 0), &value)
                .map_err(storage_error)?;
            Ok(Value::Undefined)
        }),
        "removeItem" => storage_method("removeItem", js, session, |store, origin, args| {
            store
                .remove(origin, &arg_str(args, 0))
                .map_err(storage_error)?;
            Ok(Value::Undefined)
        }),
        "clear" => storage_method("clear", js, session, |store, origin, _args| {
            store.clear(origin).map_err(storage_error)?;
            Ok(Value::Undefined)
        }),
        _ => {
            let state = js.borrow();
            with_storage(&state, session, |store, origin| {
                store
                    .get(origin, key)
                    .map(Value::Str)
                    .unwrap_or(Value::Null)
            })?
        }
    })
}

/// `localStorage.foo = x`: stored as a string, as `setItem` would.
pub(crate) fn storage_set(
    state: &JsState,
    session: bool,
    key: &str,
    value: &Value,
) -> Result<(), String> {
    with_storage(state, session, |store, origin| {
        store
            .set(origin, key, &value.str_value())
            .map_err(storage_error)
    })?
}

// ---------------------------------------------------------------- XMLHttpRequest

const UNSENT: u8 = 0;
const OPENED: u8 = 1;
const DONE: u8 = 4;

/// An XMLHttpRequest: its request as opened, and its response as far as it
/// goes.
struct Xhr {
    node: NodeRef,
    method: String,
    url: String,
    asynchronous: bool,
    headers: Vec<(String, String)>,
    /// the URL is not the document's origin: nothing is sent, and it ends
    /// as a network error
    cross_origin: bool,
    /// A whole response comes back at once here, so the states in between
    /// (headers received, loading) are never seen.
    ready_state: u8,
    status: u16,
    response: String,
    response_headers: Vec<(String, String)>,
    sent: bool,
    /// finished or aborted, or its result no longer wanted
    done: bool,
    /// `onreadystatechange`, `onload`, ... by event name
    handlers: HashMap<String, Value>,
}

/// Request headers a page may not set: the Fetch standard's forbidden
/// request-header names (the `Proxy-` and `Sec-` prefixes are refused too).
const FORBIDDEN_HEADERS: [&str; 19] = [
    "accept-charset",
    "accept-encoding",
    "access-control-request-headers",
    "access-control-request-method",
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "origin",
    "referer",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
];

/// The reason phrase browsers report for a status (`xhr.statusText`).
fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// Whether a page at `base` may read `url` through XMLHttpRequest: its own
/// origin, or a data: URL. Anything else is refused without being sent.
fn xhr_allowed(base: &str, url: &str) -> bool {
    let Ok(target) = url::Url::parse(url) else {
        return false;
    };
    if target.scheme() == "data" {
        return true;
    }
    let Ok(page) = url::Url::parse(base) else {
        return false;
    };
    // a local file has no origin to share with anything: as in Chrome, a
    // file: page reads nothing through XMLHttpRequest
    matches!(page.scheme(), "http" | "https") && page.origin() == target.origin()
}

/// `new XMLHttpRequest()`.
fn new_xhr(js: &JsRef) -> Value {
    let state = js.borrow();
    let (id, node) = state.net.facade(&state.proxies, Proxy::Xhr);
    state.net.xhrs.borrow_mut().insert(
        id,
        Xhr {
            node: node.clone(),
            method: String::new(),
            url: String::new(),
            asynchronous: true,
            headers: Vec::new(),
            cross_origin: false,
            ready_state: UNSENT,
            status: 0,
            response: String::new(),
            response_headers: Vec::new(),
            sent: false,
            done: false,
            handlers: HashMap::new(),
        },
    );
    Value::DomNode(node)
}

type XhrStep = fn(&mut Interp, &JsState, u64, &[Value]) -> Result<Value, String>;

fn xhr_method(name: &'static str, js: &JsRef, id: u64, step: XhrStep) -> Value {
    let js = js.clone();
    native(name, move |it, args| {
        let state = js.borrow();
        step(it, &state, id, &args)
    })
}

/// An XMLHttpRequest's fields and handlers, and its methods.
pub(crate) fn xhr_get(js: &JsRef, id: u64, key: &str) -> Result<Value, String> {
    let (field, handler) = {
        let state = js.borrow();
        let xhrs = state.net.xhrs.borrow();
        let Some(xhr) = xhrs.get(&id) else {
            return Ok(Value::Undefined);
        };
        let field = match key {
            "readyState" => Value::Num(f64::from(xhr.ready_state)),
            "status" => Value::Num(f64::from(xhr.status)),
            "statusText" => text(reason_phrase(xhr.status)),
            "responseText" | "response" => text(xhr.response.clone()),
            "responseURL" => text(xhr.url.clone()),
            "responseXML" | "upload" => Value::Null,
            "timeout" => Value::Num(0.0),
            "withCredentials" => Value::Bool(true),
            "responseType" => text(""),
            _ => Value::Undefined,
        };
        (field, xhr.handlers.get(key).cloned())
    };
    if !matches!(field, Value::Undefined) {
        return Ok(field);
    }
    if key.starts_with("on") {
        return Ok(handler.unwrap_or(Value::Null));
    }
    Ok(match key {
        "open" => xhr_method("open", js, id, xhr_open),
        "send" => xhr_method("send", js, id, xhr_send),
        "abort" => xhr_method("abort", js, id, xhr_abort),
        "setRequestHeader" => xhr_method("setRequestHeader", js, id, xhr_set_header),
        "getResponseHeader" => xhr_method("getResponseHeader", js, id, xhr_response_header),
        "getAllResponseHeaders" => xhr_method("getAllResponseHeaders", js, id, xhr_all_headers),
        // what comes back is decoded by its Content-Type whatever the page says
        "overrideMimeType" => xhr_method("overrideMimeType", js, id, xhr_nothing),
        _ => return Ok(Value::Undefined),
    })
}

/// Store `value` as target's `on<event>` handler (a function or an object
/// with `handleEvent`; anything else removes the handler it had).
fn set_handler(handlers: &mut HashMap<String, Value>, key: &str, value: Value) {
    let event = &key[2..];
    match value {
        Value::Function(_) | Value::Native(_) | Value::Object(_) => {
            handlers.insert(event.to_string(), value);
        }
        _ => {
            handlers.remove(event);
        }
    }
}

/// An XMLHttpRequest's `on<event>` handlers. Its `timeout`, `withCredentials`
/// and `responseType` are accepted and not acted on.
pub(crate) fn xhr_set(id: u64, key: &str, value: Value, state: &JsState) -> Result<(), String> {
    if !key.starts_with("on") {
        return Ok(());
    }
    let mut xhrs = state.net.xhrs.borrow_mut();
    if let Some(xhr) = xhrs.get_mut(&id) {
        set_handler(&mut xhr.handlers, key, value);
    }
    Ok(())
}

fn xhr_open(it: &mut Interp, state: &JsState, id: u64, args: &[Value]) -> Result<Value, String> {
    let method = arg_str(args, 0);
    if method.is_empty()
        || !is_token(&method)
        || ["CONNECT", "TRACE", "TRACK"]
            .iter()
            .any(|m| m.eq_ignore_ascii_case(method.as_str()))
    {
        return Err(format!(
            "SyntaxError: '{method}' is an invalid HTTP method."
        ));
    }
    let href = arg_str(args, 1);
    let base = state.page_url();
    let url = absolute(&base, &href)
        .ok_or_else(|| format!("SyntaxError: '{href}' is not a valid URL"))?;
    let node = {
        let mut xhrs = state.net.xhrs.borrow_mut();
        let Some(xhr) = xhrs.get_mut(&id) else {
            return Ok(Value::Undefined);
        };
        xhr.method = method.to_ascii_uppercase();
        xhr.url = url;
        xhr.asynchronous = args.get(2).map(|v| v.truthy()).unwrap_or(true);
        xhr.cross_origin = !xhr_allowed(&base, &xhr.url);
        xhr.ready_state = OPENED;
        xhr.status = 0;
        xhr.response.clear();
        xhr.response_headers.clear();
        xhr.sent = false;
        xhr.done = false;
        xhr.node.clone()
    };
    let handlers = handlers_of(state, id);
    fire(it, &handlers, &node, "readystatechange", &[]);
    Ok(Value::Undefined)
}

/// The handlers of request `id`, taken out so that a handler may touch the
/// request while it runs.
fn handlers_of(state: &JsState, id: u64) -> HashMap<String, Value> {
    state
        .net
        .xhrs
        .borrow()
        .get(&id)
        .map(|xhr| xhr.handlers.clone())
        .unwrap_or_default()
}

fn xhr_set_header(
    _it: &mut Interp,
    state: &JsState,
    id: u64,
    args: &[Value],
) -> Result<Value, String> {
    let (name, value) = (arg_str(args, 0), arg_str(args, 1));
    if !is_token(&name) {
        return Err(format!(
            "SyntaxError: '{name}' is an invalid HTTP header name."
        ));
    }
    if value.chars().any(|c| c.is_control() && c != '\t') {
        return Err(format!(
            "SyntaxError: '{value}' is an invalid HTTP header value."
        ));
    }
    let lower = name.to_ascii_lowercase();
    // a forbidden name is dropped without an error, as browsers do
    if FORBIDDEN_HEADERS.contains(&lower.as_str())
        || lower.starts_with("proxy-")
        || lower.starts_with("sec-")
    {
        return Ok(Value::Undefined);
    }
    let mut xhrs = state.net.xhrs.borrow_mut();
    if let Some(xhr) = xhrs.get_mut(&id) {
        if xhr.ready_state != OPENED || xhr.sent {
            return Err("InvalidStateError: the request is not open, or was already sent".into());
        }
        // one header per name, as it goes on the wire
        xhr.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
        xhr.headers.push((name, value));
    }
    Ok(Value::Undefined)
}

fn xhr_send(it: &mut Interp, state: &JsState, id: u64, args: &[Value]) -> Result<Value, String> {
    let (request, cross_origin, asynchronous, node) = {
        let mut xhrs = state.net.xhrs.borrow_mut();
        let Some(xhr) = xhrs.get_mut(&id) else {
            return Ok(Value::Undefined);
        };
        if xhr.ready_state != OPENED {
            return Err("InvalidStateError: the request is not open".into());
        }
        if xhr.sent {
            return Err("InvalidStateError: send() was already called".into());
        }
        let body = match args.first() {
            None | Some(Value::Undefined) | Some(Value::Null) => Vec::new(),
            Some(v) => v.str_value().into_bytes(),
        };
        if !body.is_empty()
            && !xhr
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("content-type"))
        {
            xhr.headers
                .push(("Content-Type".into(), "text/plain;charset=UTF-8".into()));
        }
        xhr.sent = true;
        let request = Request {
            method: xhr.method.clone(),
            url: xhr.url.clone(),
            headers: xhr.headers.clone(),
            body,
        };
        (
            request,
            xhr.cross_origin,
            xhr.asynchronous,
            xhr.node.clone(),
        )
    };
    let (cookie, allow) = {
        let b = state.browser.borrow();
        (
            b.loader.cookie_header_for(&request.url),
            b.loader.invalid_certs_allowed(&request.url),
        )
    };
    // a refused request is never sent: it ends as a network error
    let refused = cross_origin.then(|| {
        LoadError::Unsupported(format!(
            "{} is not same-origin with the page: the request was not sent",
            request.url
        ))
    });
    let send = move || match refused {
        Some(error) => Err(error),
        None => uf_net::http_request(&request, &cookie, allow),
    };
    let handlers = handlers_of(state, id);
    if asynchronous {
        // taken now: it is tagged with the navigation that started this
        let sink = state.browser.borrow().script_sink();
        std::thread::Builder::new()
            .name("xhr".into())
            .spawn(move || sink.send(ScriptMessage::Xhr { id, result: send() }))
            .map_err(|e| format!("the request could not be started: {e}"))?;
        fire(it, &handlers, &node, "readystatechange", &[]);
    } else {
        // a synchronous request waits here, as it blocks a browser
        xhr_done(it, state, id, send());
    }
    Ok(Value::Undefined)
}

fn xhr_abort(it: &mut Interp, state: &JsState, id: u64, _args: &[Value]) -> Result<Value, String> {
    let (handlers, node, was_sent) = {
        let mut xhrs = state.net.xhrs.borrow_mut();
        let Some(xhr) = xhrs.get_mut(&id) else {
            return Ok(Value::Undefined);
        };
        let was_sent = xhr.sent && !xhr.done;
        // a result the thread brings back later finds nothing to fill
        xhr.done = true;
        xhr.sent = false;
        xhr.status = 0;
        xhr.response.clear();
        xhr.response_headers.clear();
        xhr.ready_state = if was_sent { DONE } else { UNSENT };
        (xhr.handlers.clone(), xhr.node.clone(), was_sent)
    };
    if was_sent {
        fire(it, &handlers, &node, "readystatechange", &[]);
        fire(it, &handlers, &node, "abort", &[]);
        fire(it, &handlers, &node, "loadend", &[]);
        if let Some(xhr) = state.net.xhrs.borrow_mut().get_mut(&id) {
            xhr.ready_state = UNSENT;
        }
    }
    Ok(Value::Undefined)
}

fn xhr_response_header(
    _it: &mut Interp,
    state: &JsState,
    id: u64,
    args: &[Value],
) -> Result<Value, String> {
    let name = arg_str(args, 0).to_ascii_lowercase();
    let xhrs = state.net.xhrs.borrow();
    Ok(xhrs
        .get(&id)
        .filter(|xhr| xhr.ready_state >= 2)
        .map(|xhr| {
            let values: Vec<&str> = xhr
                .response_headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case(&name))
                .map(|(_, v)| v.as_str())
                .collect();
            if values.is_empty() {
                Value::Null
            } else {
                text(values.join(", "))
            }
        })
        .unwrap_or(Value::Null))
}

fn xhr_all_headers(
    _it: &mut Interp,
    state: &JsState,
    id: u64,
    _args: &[Value],
) -> Result<Value, String> {
    let xhrs = state.net.xhrs.borrow();
    Ok(xhrs
        .get(&id)
        .filter(|xhr| xhr.ready_state >= 2)
        .map(|xhr| {
            let lines: Vec<String> = xhr
                .response_headers
                .iter()
                .map(|(n, v)| format!("{n}: {v}\r\n"))
                .collect();
            text(lines.join(""))
        })
        .unwrap_or_else(|| text("")))
}

fn xhr_nothing(
    _it: &mut Interp,
    _state: &JsState,
    _id: u64,
    _args: &[Value],
) -> Result<Value, String> {
    Ok(Value::Undefined)
}

/// A request's result is in: its fields are filled, and its handlers run
/// (`readystatechange`, then `load` or `error`, then `loadend`). An aborted
/// request, or one whose page went away, is left alone.
fn xhr_done(it: &mut Interp, state: &JsState, id: u64, result: Result<Response, LoadError>) {
    let (handlers, node, loaded) = {
        let mut xhrs = state.net.xhrs.borrow_mut();
        let Some(xhr) = xhrs.get_mut(&id) else {
            return;
        };
        if xhr.done {
            return;
        }
        xhr.done = true;
        xhr.ready_state = DONE;
        let loaded = match &result {
            Ok(response) => {
                let resource = uf_net::Resource::from(response.clone());
                // cookies and the cache, as for anything the browser loads
                state.browser.borrow_mut().loader.note_response(&resource);
                xhr.status = response.status;
                xhr.response = resource.text();
                xhr.response_headers = response.headers.clone();
                xhr.url = response.url.clone();
                true
            }
            Err(_) => {
                xhr.status = 0;
                xhr.response.clear();
                xhr.response_headers.clear();
                false
            }
        };
        (xhr.handlers.clone(), xhr.node.clone(), loaded)
    };
    fire(it, &handlers, &node, "readystatechange", &[]);
    let end = if loaded { "load" } else { "error" };
    fire(it, &handlers, &node, end, &[]);
    fire(it, &handlers, &node, "loadend", &[]);
}

// ---------------------------------------------------------------- WebSocket

const CONNECTING: u16 = 0;
const OPEN: u16 = 1;
const CLOSING: u16 = 2;
const CLOSED: u16 = 3;

/// A WebSocket.
struct Socket {
    node: NodeRef,
    url: String,
    /// [`CONNECTING`], [`OPEN`], [`CLOSING`] or [`CLOSED`]
    state: u16,
    sender: Option<WsSender>,
    /// `onopen`, `onmessage`, `onclose`, `onerror`
    handlers: HashMap<String, Value>,
}

/// `new WebSocket(url, protocols)`. The connection is made on a thread;
/// whether it opened, and everything after, reaches the page as events.
fn new_socket(js: &JsRef, args: &[Value]) -> Result<Value, String> {
    let href = arg_str(args, 0);
    let parsed =
        url::Url::parse(&href).map_err(|_| format!("SyntaxError: '{href}' is not a valid URL"))?;
    if !matches!(parsed.scheme(), "ws" | "wss") {
        return Err(format!(
            "SyntaxError: the URL's scheme must be either 'ws' or 'wss'; '{href}' is invalid"
        ));
    }
    let protocols: Vec<String> = match args.get(1) {
        Some(Value::Str(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items.borrow().iter().map(|v| v.str_value()).collect(),
        _ => Vec::new(),
    };
    if protocols.iter().any(|p| !is_token(p)) {
        return Err("SyntaxError: an invalid WebSocket subprotocol was given".into());
    }
    let (sink, id, node, origin, trusted) = {
        let state = js.borrow();
        let (trusted, sink) = {
            // the sink is tagged with the navigation that starts the connection
            let browser = state.browser.borrow();
            (
                browser.loader.invalid_certs_allowed(&http_twin(&parsed)),
                browser.script_sink(),
            )
        };
        let (id, node) = state.net.facade(&state.proxies, Proxy::Socket);
        state.net.sockets.borrow_mut().insert(
            id,
            Socket {
                node: node.clone(),
                url: parsed.to_string(),
                state: CONNECTING,
                sender: None,
                handlers: HashMap::new(),
            },
        );
        (sink, id, node, state.page_origin(), trusted)
    };
    let names: Vec<&str> = protocols.iter().map(String::as_str).collect();
    match uf_net::websocket_connect(parsed.as_str(), Some(&origin), &names, trusted) {
        Ok(connection) => {
            let sender = connection.sender();
            let started = {
                let state = js.borrow();
                let stored = state
                    .net
                    .sockets
                    .borrow_mut()
                    .get_mut(&id)
                    .map(|socket| socket.sender = Some(sender))
                    .is_some();
                stored
            };
            let pumping = sink.clone();
            let pump = std::thread::Builder::new()
                .name("websocket".into())
                .spawn(move || {
                    while let Some(event) = connection.recv() {
                        pumping.send(ScriptMessage::Socket { id, event });
                    }
                });
            if !started || pump.is_err() {
                sink.send(ScriptMessage::Socket {
                    id,
                    event: Err(TransportError::Io(
                        "the connection's thread could not be started".into(),
                    )),
                });
            }
        }
        // refused at once (a bad URL, a thread that could not start): the
        // page hears of it on its next turn, like any other failure
        Err(error) => sink.send(ScriptMessage::Socket {
            id,
            event: Err(error),
        }),
    }
    Ok(Value::DomNode(node))
}

/// The http(s) URL of the place a ws(s) URL leads to: where the certificate
/// exception for that host, if the user granted one, is recorded.
fn http_twin(url: &url::Url) -> String {
    let mut twin = url.clone();
    let scheme = match url.scheme() {
        "wss" => "https",
        _ => "http",
    };
    let _ = twin.set_scheme(scheme);
    twin.to_string()
}

type SocketStep = fn(&mut Interp, &JsState, u64, &[Value]) -> Result<Value, String>;

fn socket_method(name: &'static str, js: &JsRef, id: u64, step: SocketStep) -> Value {
    let js = js.clone();
    native(name, move |it, args| {
        let state = js.borrow();
        step(it, &state, id, &args)
    })
}

/// A WebSocket's fields and handlers, and its methods.
pub(crate) fn socket_get(js: &JsRef, id: u64, key: &str) -> Result<Value, String> {
    let (field, handler) = {
        let state = js.borrow();
        let sockets = state.net.sockets.borrow();
        let Some(socket) = sockets.get(&id) else {
            return Ok(Value::Undefined);
        };
        let field = match key {
            "readyState" => Value::Num(f64::from(socket.state)),
            "url" => text(socket.url.clone()),
            // the server's choice is not reported by the transport
            "protocol" => text(""),
            "extensions" => text(""),
            "bufferedAmount" => Value::Num(0.0),
            // binary messages arrive as arrays of bytes
            "binaryType" => text("arraybuffer"),
            _ => Value::Undefined,
        };
        (field, socket.handlers.get(key).cloned())
    };
    if !matches!(field, Value::Undefined) {
        return Ok(field);
    }
    if key.starts_with("on") {
        return Ok(handler.unwrap_or(Value::Null));
    }
    Ok(match key {
        "send" => socket_method("send", js, id, socket_send),
        "close" => socket_method("close", js, id, socket_close),
        _ => return Ok(Value::Undefined),
    })
}

/// A WebSocket's `on<event>` handlers.
pub(crate) fn socket_set(id: u64, key: &str, value: Value, state: &JsState) -> Result<(), String> {
    if !key.starts_with("on") {
        return Ok(());
    }
    let mut sockets = state.net.sockets.borrow_mut();
    if let Some(socket) = sockets.get_mut(&id) {
        set_handler(&mut socket.handlers, key, value);
    }
    Ok(())
}

fn socket_send(
    _it: &mut Interp,
    state: &JsState,
    id: u64,
    args: &[Value],
) -> Result<Value, String> {
    let (ready, sender) = {
        let sockets = state.net.sockets.borrow();
        sockets
            .get(&id)
            .map(|socket| (socket.state, socket.sender.clone()))
            .unwrap_or((CLOSED, None))
    };
    if ready != OPEN {
        return Err(if ready == CONNECTING {
            "InvalidStateError: the connection is still being established".into()
        } else {
            "InvalidStateError: the connection is closing or closed".into()
        });
    }
    // an array is a binary message; anything else is sent as text
    let sent = match (args.first(), sender) {
        (Some(Value::Array(items)), Some(sender)) => {
            let bytes: Vec<u8> = items
                .borrow()
                .iter()
                .map(|v| v.num() as i64 as u8)
                .collect();
            sender.binary(&bytes)
        }
        (Some(v), Some(sender)) => sender.text(&v.str_value()),
        (Some(_), None) | (None, _) => return Err("TypeError: nothing to send through".into()),
    };
    sent.map(|()| Value::Undefined)
        .map_err(|error| format!("InvalidStateError: {error}"))
}

fn socket_close(
    _it: &mut Interp,
    state: &JsState,
    id: u64,
    args: &[Value],
) -> Result<Value, String> {
    let code = match args.first() {
        None | Some(Value::Undefined) => 1000.0,
        Some(v) => v.num(),
    };
    let whole = code.fract() == 0.0;
    if !whole || !(matches!(code as u16, 1000 | 3000..=4999)) {
        return Err(format!(
            "InvalidAccessError: the close code {code} is not 1000, or in the range 3000-4999"
        ));
    }
    let reason = match args.get(1) {
        None | Some(Value::Undefined) => String::new(),
        Some(v) => v.str_value(),
    };
    if reason.len() > 123 {
        return Err("ArgumentError: the close reason is longer than 123 bytes".into());
    }
    let mut sockets = state.net.sockets.borrow_mut();
    if let Some(socket) = sockets.get_mut(&id) {
        if socket.state == OPEN || socket.state == CONNECTING {
            // the close frame goes out; the peer's answer ends it
            if let Some(sender) = &socket.sender {
                let _ = sender.close(Some(code as u16), &reason);
            }
            socket.state = CLOSING;
        }
    }
    Ok(Value::Undefined)
}

/// What happened on a WebSocket reached the page: its state moves, and its
/// handlers run. A socket the page went away from is not there any more.
fn socket_event(it: &mut Interp, state: &JsState, id: u64, event: Result<WsEvent, TransportError>) {
    let (handlers, node, closing) = {
        let mut sockets = state.net.sockets.borrow_mut();
        let Some(socket) = sockets.get_mut(&id) else {
            return;
        };
        // the page may have closed it while it was still connecting
        let was_closing = socket.state == CLOSING;
        match &event {
            Ok(WsEvent::Open) if !was_closing => socket.state = OPEN,
            Ok(WsEvent::Open) => {}
            Ok(WsEvent::Message(_)) => {}
            Ok(WsEvent::Closed(_)) | Err(_) => {
                socket.state = CLOSED;
                socket.sender = None;
            }
        }
        (socket.handlers.clone(), socket.node.clone(), was_closing)
    };
    match event {
        // the page closed it while it was still connecting: no `open` for it
        Ok(WsEvent::Open) if closing => {}
        Ok(WsEvent::Open) => fire(it, &handlers, &node, "open", &[]),
        Ok(WsEvent::Message(WsMessage::Text(text))) => {
            fire(
                it,
                &handlers,
                &node,
                "message",
                &[("data", Value::Str(text))],
            );
        }
        Ok(WsEvent::Message(WsMessage::Binary(bytes))) => {
            let data = Array::new(
                bytes
                    .into_iter()
                    .map(|b| Value::Num(f64::from(b)))
                    .collect(),
            );
            fire(
                it,
                &handlers,
                &node,
                "message",
                &[("data", Value::Array(data))],
            );
        }
        Ok(WsEvent::Closed(close)) => {
            // 1005: the connection closed with no status code given
            let (code, reason) = close.unwrap_or((1005, String::new()));
            fire(
                it,
                &handlers,
                &node,
                "close",
                &[
                    ("code", Value::Num(f64::from(code))),
                    ("reason", Value::Str(reason)),
                    ("wasClean", Value::Bool(true)),
                ],
            );
        }
        Err(_) => {
            // 1006: it ended without a close frame
            fire(it, &handlers, &node, "error", &[]);
            fire(
                it,
                &handlers,
                &node,
                "close",
                &[
                    ("code", Value::Num(1006.0)),
                    ("reason", text("")),
                    ("wasClean", Value::Bool(false)),
                ],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// A page and its engine, without a window.
    struct Page {
        browser: Rc<RefCell<Browser>>,
        js: JsRef,
    }

    impl Page {
        fn new(html: &str) -> Page {
            Page::at("http://test.local/page.html", html)
        }

        fn at(url: &str, html: &str) -> Page {
            let browser: Rc<RefCell<Browser>> = Rc::new(RefCell::new(Browser::headless()));
            let js = JsState::new(&browser);
            Page::load(&browser, url, html);
            Page { browser, js }
        }

        fn load(browser: &Rc<RefCell<Browser>>, url: &str, html: &str) {
            let mut b = browser.borrow_mut();
            b.resize(1024, 768, 1.0);
            b.ingest_document(&uf_net::Resource {
                url: url.to_string(),
                status: 200,
                headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
                bytes: html.as_bytes().to_vec(),
            });
        }

        /// Run a script the way the page does; its value.
        fn eval(&self, code: &str) -> Value {
            self.js
                .borrow()
                .run_script(code)
                .unwrap_or_else(|e| panic!("script failed: {e}\n{code}"))
        }

        /// `code` evaluated and printed.
        fn got(&self, code: &str) -> String {
            self.eval(code).str_value()
        }

        /// Assert what `code` evaluates to.
        fn expect(&self, code: &str, want: &str) {
            assert_eq!(self.got(code), want, "{code}");
        }

        /// What `code` throws.
        fn error(&self, code: &str) -> String {
            self.js.borrow().run_script(code).expect_err(code)
        }

        /// Wait for the threads to report back, and hand it to the page:
        /// whether anything came.
        fn settle(&self) -> bool {
            for _ in 0..300 {
                if self.js.borrow().deliver_pending() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            false
        }

        /// A WebSocket object with no connection behind it, as `name` in the
        /// page: its events are delivered by hand.
        fn socket(&self, name: &str) -> u64 {
            let state = self.js.borrow();
            let (id, node) = state.net.facade(&state.proxies, Proxy::Socket);
            state.net.sockets.borrow_mut().insert(
                id,
                Socket {
                    node: node.clone(),
                    url: "ws://test.local/ws".into(),
                    state: CONNECTING,
                    sender: None,
                    handlers: HashMap::new(),
                },
            );
            state
                .interp
                .borrow()
                .global
                .declare(name, Value::DomNode(node));
            id
        }
    }

    impl Drop for Page {
        fn drop(&mut self) {
            // let the page and its engine free each other
            if let Ok(js) = self.js.try_borrow() {
                js.detach();
            }
        }
    }

    #[test]
    fn storage_keeps_strings_and_the_two_stores_are_apart() {
        let p = Page::new("<p>x</p>");
        p.expect("typeof localStorage + ' ' + (localStorage === window.localStorage) + ' ' + (localStorage === localStorage)", "object true true");
        p.expect("localStorage.length + ' ' + sessionStorage.length", "0 0");
        p.eval("localStorage.setItem('a', '1'); localStorage.b = 2; localStorage.setItem('c', 'three');");
        p.expect(
            "localStorage.length + ':' + localStorage.key(0) + ':' + localStorage.key(1) + ':' + localStorage.key(2) + ':' + localStorage.key(3)",
            "3:a:b:c:null",
        );
        p.expect(
            "localStorage.getItem('a') + '/' + localStorage.a + '/' + localStorage['b'] + '/' + localStorage.getItem('nope')",
            "1/1/2/null",
        );
        p.expect("typeof localStorage.getItem('nope')", "object");
        p.eval("localStorage.setItem('a', 'one'); localStorage.removeItem('b');");
        p.expect(
            "localStorage.getItem('a') + ':' + localStorage.length + ':' + localStorage.b",
            "one:2:null",
        );
        // the session store is another one
        p.eval("sessionStorage.setItem('a', 'session'); localStorage.clear();");
        p.expect(
            "localStorage.length + ':' + sessionStorage.getItem('a')",
            "0:session",
        );
        // a value is stored as the string it prints as
        p.eval("localStorage.setItem('n', 7); localStorage.setItem('o', undefined); localStorage.setItem('t', true);");
        p.expect("localStorage.getItem('n') + ' ' + localStorage.getItem('o') + ' ' + localStorage.getItem('t')", "7 undefined true");
    }

    #[test]
    fn storage_belongs_to_the_origin_and_outlives_the_page() {
        let p = Page::new("<p>x</p>");
        p.eval("localStorage.setItem('keep', 'yes'); sessionStorage.setItem('s', '1');");
        // the same browser, the same origin, a new page: both still know
        Page::load(&p.browser, "http://test.local/other.html", "<p>y</p>");
        p.js.borrow().reset_for_navigation();
        p.expect(
            "localStorage.getItem('keep') + ':' + sessionStorage.getItem('s')",
            "yes:1",
        );
        // another origin starts empty
        Page::load(&p.browser, "http://other.local/", "<p>z</p>");
        p.js.borrow().reset_for_navigation();
        p.expect("localStorage.getItem('keep') + ':' + sessionStorage.getItem('s') + ':' + localStorage.length", "null:null:0");
        // the first origin's is still there
        Page::load(&p.browser, "http://test.local/third.html", "<p>w</p>");
        p.js.borrow().reset_for_navigation();
        p.expect("localStorage.getItem('keep')", "yes");
    }

    #[test]
    fn a_page_without_an_origin_has_no_storage() {
        let p = Page::at("data:text/html,<p>x</p>", "");
        assert!(p.error("localStorage.length").contains("SecurityError"));
        assert!(p
            .error("sessionStorage.setItem('a', 'b')")
            .contains("SecurityError"));
        assert!(p.error("localStorage.a = 1").contains("SecurityError"));
        // a local file has the one origin all local files share
        let f = Page::at("file:///C:/pages/index.html", "<p>x</p>");
        f.eval("localStorage.setItem('f', '1');");
        f.expect("localStorage.getItem('f')", "1");
    }

    #[test]
    fn a_synchronous_xhr_reads_a_data_url() {
        let p = Page::new("<p>x</p>");
        p.eval(
            r#"
            var log = [];
            var x = new XMLHttpRequest();
            x.onreadystatechange = function () { log.push('rsc' + this.readyState + ':' + this.status); };
            x.onload = function () { log.push('load:' + this.responseText + ':' + (this === x)); };
            x.onloadend = function (e) { log.push('end:' + e.type + ':' + (e.target === x)); };
            x.onerror = function () { log.push('error'); };
            log.push('state' + x.readyState);
            x.open('GET', 'data:text/plain;base64,aGVsbG8=', false);
            log.push('state' + x.readyState);
            x.send();
            "#,
        );
        p.expect(
            "log.join('|')",
            "state0|rsc1:0|state1|rsc4:200|load:hello:true|end:loadend:true",
        );
        p.expect("x.status + ' ' + x.statusText + ' ' + x.readyState + ' ' + x.responseText + ' ' + x.responseURL", "200 OK 4 hello data:text/plain;base64,aGVsbG8=");
        p.expect("x.getResponseHeader('content-type')", "text/plain");
        p.expect(
            "typeof x.getAllResponseHeaders() + ' ' + x.responseXML",
            "string null",
        );
        // the request is finished: not again
        assert!(p.error("x.send()").contains("InvalidStateError"));
    }

    #[test]
    fn an_asynchronous_xhr_reports_on_a_later_turn() {
        let p = Page::new("<p>x</p>");
        p.eval(
            r#"
            var log = [];
            var x = new XMLHttpRequest();
            x.onload = function () { log.push('load:' + this.responseText); };
            x.onerror = function () { log.push('error'); };
            x.open('get', 'data:,later%20bytes', true);
            x.send();
            log.push('after-send:' + x.readyState + ':' + x.status);
            "#,
        );
        p.expect("log.join('|')", "after-send:1:0");
        assert!(p.settle(), "the request never reported back");
        p.expect("log.join('|')", "after-send:1:0|load:later bytes");
        p.expect("x.readyState + ':' + x.status", "4:200");
        assert!(!p.js.borrow().deliver_pending(), "nothing more comes");
    }

    #[test]
    fn an_xhr_is_checked_how_it_is_used() {
        let p = Page::new("<p>x</p>");
        assert!(p
            .error("new XMLHttpRequest().send()")
            .contains("InvalidStateError"));
        assert!(p
            .error("new XMLHttpRequest().setRequestHeader('X-A', '1')")
            .contains("InvalidStateError"));
        assert!(p
            .error("var m = new XMLHttpRequest(); m.open('CONNECT', 'data:,x')")
            .contains("SyntaxError"));
        assert!(p.error("var m = new XMLHttpRequest(); m.open('GET', 'data:,x'); m.setRequestHeader('Bad Name', 'v')").contains("SyntaxError"));
        assert!(p.error("var m = new XMLHttpRequest(); m.open('GET', 'data:,x'); m.setRequestHeader('X-A', 'a\\rb')").contains("SyntaxError"));
        // dropped without an error, as browsers do: the forbidden names
        p.eval("var m = new XMLHttpRequest(); m.open('POST', 'data:,x'); m.setRequestHeader('Cookie', 'a=b'); m.setRequestHeader('Sec-X', '1'); m.setRequestHeader('X-Keep', 'yes');");
        // relative to the page
        p.eval("var r = new XMLHttpRequest(); r.open('GET', '../api/data.json');");
        p.expect("r.responseURL", "http://test.local/api/data.json");
    }

    #[test]
    fn a_cross_origin_xhr_is_refused_without_being_sent() {
        let p = Page::new("<p>x</p>");
        p.eval(
            r#"
            var log = [];
            var x = new XMLHttpRequest();
            x.onerror = function () { log.push('error:' + this.status); };
            x.onload = function () { log.push('load'); };
            x.onloadend = function () { log.push('end'); };
            x.open('GET', 'http://other.local/secret', false);
            x.send(null);
            "#,
        );
        p.expect(
            "log.join('|') + ':' + x.status + ':' + x.readyState + ':' + x.responseText",
            "error:0|end:0:4:",
        );
        // another port is another origin; and a page on a local file reads nothing
        let f = Page::at("file:///C:/pages/index.html", "<p>x</p>");
        f.eval("var y = new XMLHttpRequest(); y.open('GET', 'file:///C:/pages/data.json', false); y.send();");
        f.expect("y.status + ':' + y.readyState", "0:4");
        f.eval("var z = new XMLHttpRequest(); z.open('GET', 'data:,ok', false); z.send();");
        f.expect("z.status + ':' + z.responseText", "200:ok");
    }

    #[test]
    fn an_aborted_xhr_leaves_its_result_alone() {
        let p = Page::new("<p>x</p>");
        p.eval(
            r#"
            var log = [];
            var x = new XMLHttpRequest();
            x.onreadystatechange = function () { log.push('rsc' + this.readyState); };
            x.onload = x.onerror = x.onloadend = x.onabort = function (e) { log.push(e.type); };
            x.open('GET', 'data:,late');
            x.send();
            x.abort();
            log.push('after-abort:' + x.readyState);
            "#,
        );
        p.expect(
            "log.join('|')",
            "rsc1|rsc1|rsc4|abort|loadend|after-abort:0",
        );
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(p.settle(), "the thread reported back");
        // it found the request done with, and changed nothing
        p.expect(
            "log.join('|')",
            "rsc1|rsc1|rsc4|abort|loadend|after-abort:0",
        );
        p.expect("x.status + ':' + x.readyState", "0:0");
    }

    #[test]
    fn a_websocket_is_checked_before_it_connects() {
        let p = Page::new("<p>x</p>");
        assert!(p
            .error("new WebSocket('http://test.local/ws')")
            .contains("SyntaxError"));
        assert!(p
            .error("new WebSocket('ws://test.local/ws', ['a b'])")
            .contains("SyntaxError"));
    }

    #[test]
    fn websocket_events_reach_the_page_in_order() {
        let p = Page::new("<p>x</p>");
        let open = p.socket("ws");
        p.eval(
            r#"
            var log = [];
            ws.onopen = function (e) { log.push('open:' + e.type + ':' + this.readyState); };
            ws.onmessage = function (e) { log.push('msg:' + typeof e.data + ':' + e.data); };
            ws.onclose = function (e) { log.push('close:' + e.code + ':' + e.wasClean + ':' + e.reason); };
            ws.onerror = function () { log.push('error'); };
            log.push('state' + ws.readyState + ':' + ws.url);
            "#,
        );
        p.expect("log.join('|')", "state0:ws://test.local/ws");
        assert!(p.error("ws.send('early')").contains("InvalidStateError"));
        assert!(p.error("ws.close(999)").contains("InvalidAccessError"));
        assert!(p.error("ws.close(1006)").contains("InvalidAccessError"));
        let socket = |event| ScriptMessage::Socket { id: open, event };
        deliver(&p.js.borrow(), socket(Ok(WsEvent::Open)));
        deliver(
            &p.js.borrow(),
            socket(Ok(WsEvent::Message(WsMessage::Text("hi".into())))),
        );
        deliver(
            &p.js.borrow(),
            socket(Ok(WsEvent::Message(WsMessage::Binary(vec![1, 200])))),
        );
        deliver(
            &p.js.borrow(),
            socket(Ok(WsEvent::Closed(Some((1000, "bye".into()))))),
        );
        p.expect(
            "log.join('|')",
            "state0:ws://test.local/ws|open:open:1|msg:string:hi|msg:object:1,200|close:1000:true:bye",
        );
        p.expect("ws.readyState", "3");
        assert!(p.error("ws.send('late')").contains("InvalidStateError"));

        // one that fails: an error, then a close no one meant
        let failed = p.socket("bad");
        p.eval(
            r#"
            log = [];
            bad.onclose = function (e) { log.push('close:' + e.code + ':' + e.wasClean); };
            bad.onerror = function () { log.push('error'); };
            "#,
        );
        let failed = |event| ScriptMessage::Socket { id: failed, event };
        deliver(&p.js.borrow(), failed(Err(TransportError::Abrupt)));
        p.expect(
            "log.join('|') + ':' + bad.readyState",
            "error|close:1006:false:3",
        );

        // a close frame with no status code: a clean close, code 1005
        let plain = p.socket("plain");
        p.eval("log = []; plain.onclose = function (e) { log.push(e.code + ':' + e.reason + ':' + e.wasClean); };");
        deliver(
            &p.js.borrow(),
            ScriptMessage::Socket {
                id: plain,
                event: Ok(WsEvent::Closed(None)),
            },
        );
        p.expect("log.join('|')", "1005::true");

        // closed by the page while still connecting: no `open` for it
        let early = p.socket("early");
        p.eval("log = []; early.onopen = function () { log.push('open'); }; early.onclose = function (e) { log.push('close:' + e.code); }; early.close(1000, 'changed my mind'); log.push(early.readyState);");
        p.expect("log.join('|')", "2");
        deliver(
            &p.js.borrow(),
            ScriptMessage::Socket {
                id: early,
                event: Ok(WsEvent::Open),
            },
        );
        deliver(
            &p.js.borrow(),
            ScriptMessage::Socket {
                id: early,
                event: Ok(WsEvent::Closed(None)),
            },
        );
        p.expect("log.join('|')", "2|close:1005");
    }

    #[test]
    fn a_new_page_hears_nothing_of_the_old_one_s_network() {
        let p = Page::new("<p>x</p>");
        let old = p.socket("old");
        p.eval("var log = []; old.onopen = function () { log.push('open'); }; var x = new XMLHttpRequest(); x.onload = function () { log.push('load'); }; x.open('GET', 'data:,x'); x.send();");
        Page::load(&p.browser, "http://test.local/next.html", "<p>n</p>");
        p.js.borrow().reset_for_navigation();
        assert!(p.settle());
        deliver(
            &p.js.borrow(),
            ScriptMessage::Socket {
                id: old,
                event: Ok(WsEvent::Open),
            },
        );
        // nothing of the old page's network reached this one, and the
        // constructors are here for it, with new state behind them
        p.expect("log.join('|')", "");
        p.expect(
            "typeof XMLHttpRequest + ':' + typeof WebSocket + ':' + localStorage.length",
            "function:function:0",
        );
    }
}
