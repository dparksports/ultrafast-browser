//! DOM bindings + script execution bridge: connects uf-js to the live
//! document, layout, navigation and timers. All natives capture
//! Rc<RefCell<Browser>> / Rc<RefCell<JsState>> and re-borrow briefly
//! (no borrows are held across interpreter calls).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use uf_dom::{Node, NodeId, NodeKind, NodeRef};
use uf_js::{parse, Array, Interp, NativeVal, Object, Value};
use uf_layout::Rect;

use crate::browser::Browser;

pub struct Timer {
    pub id: u64,
    pub due: std::time::Instant,
    pub interval_ms: Option<f64>,
    pub func: Value,
}

/// Statement/iteration budget for one script or timer callback: a runaway
/// loop aborts with an error instead of freezing the browser.
const SCRIPT_FUEL: u64 = 50_000_000;

pub struct JsState {
    pub interp: RefCell<Interp>,
    /// the browser this engine is bound to (facade refresh + navigation)
    browser: Rc<RefCell<Browser>>,
    /// Interior-mutable: page scripts mutate these from inside interpreter
    /// calls (the outer RefCell<JsState> borrow is held while scripts run).
    pub listeners: RefCell<HashMap<NodeId, Vec<(String, Value)>>>,
    pub timers: RefCell<Vec<Timer>>,
    pub next_timer_id: Cell<u64>,
    pub dirty: Cell<bool>,
    pub prevent_default: Cell<bool>,
}

impl JsState {
    pub fn new(browser: &Rc<RefCell<Browser>>) -> Rc<RefCell<JsState>> {
        let mut interp = Interp::new();
        uf_js::install_builtins(&mut interp);
        let js = Rc::new(RefCell::new(JsState {
            interp: RefCell::new(interp),
            browser: browser.clone(),
            listeners: RefCell::new(HashMap::new()),
            timers: RefCell::new(Vec::new()),
            next_timer_id: Cell::new(1),
            dirty: Cell::new(false),
            prevent_default: Cell::new(false),
        }));

        let browser = browser.clone();

        let get: uf_js::DomMemberFn = {
            let browser = browser.clone();
            let js = js.clone();
            Rc::new(move |it, obj, key| dom_get(it, obj, key, &browser, &js))
        };
        let set: uf_js::DomSetMemberFn = {
            let browser = browser.clone();
            let js = js.clone();
            Rc::new(move |it, obj, key, v| dom_set(it, obj, key, v, &browser, &js))
        };
        js.borrow().interp.borrow_mut().set_dom_hooks(get, set);

        install_globals(&js, &browser);
        js
    }

    /// Run parsed code on the current document context.
    pub fn run_code(&self, code: &str) -> Result<Value, String> {
        let stmts = parse(code)?;
        self.interp.borrow_mut().run(&stmts)
    }

    /// Run one script against the current page: refresh the window/document
    /// facade, execute with a fresh fuel budget, then apply facade changes.
    pub fn run_script(&self, code: &str) -> Result<Value, String> {
        self.refresh_document();
        self.interp.borrow_mut().set_fuel(Some(SCRIPT_FUEL));
        let result = self.run_code(code);
        self.sync_page_changes();
        result
    }

    /// Run a timer callback with the same facade handling as a script.
    pub fn run_callback(&self, func: &Value) -> Result<Value, String> {
        self.refresh_document();
        self.interp.borrow_mut().set_fuel(Some(SCRIPT_FUEL));
        let result = self.interp.borrow_mut().call_value(func, vec![], None);
        self.sync_page_changes();
        result
    }

    /// Drop everything a previous document left behind (timers, listeners)
    /// so it cannot act on the newly loaded page.
    pub fn reset_for_navigation(&self) {
        self.timers.borrow_mut().clear();
        self.listeners.borrow_mut().clear();
        self.dirty.set(false);
        self.prevent_default.set(false);
    }

    /// Apply `document.title = ...` and `location.href = ...` assignments.
    fn sync_page_changes(&self) {
        let (title, href) = {
            let interp = self.interp.borrow();
            let string_prop = |owner: &str, key: &str| -> Option<String> {
                match interp.global.lookup(owner) {
                    Some(Value::Object(o)) => match o.borrow().get(key) {
                        Value::Str(s) => Some(s),
                        _ => None,
                    },
                    _ => None,
                }
            };
            (
                string_prop("document", "title"),
                string_prop("location", "href"),
            )
        };
        let mut browser = self.browser.borrow_mut();
        if let Some(title) = title {
            if title != browser.doc_title {
                browser.set_document_title(title);
            }
        }
        if let Some(href) = href {
            let current = browser
                .doc
                .as_ref()
                .map(|d| d.url.clone())
                .unwrap_or_default();
            // relative hrefs resolve against the document URL
            if let Some(target) = uf_net::resolve(&current, &href) {
                if target != current {
                    browser.js_navigate = Some(target);
                }
            }
        }
    }

    /// Refresh the window/document facade (sizes, location, root elements)
    /// from the browser state before page code runs.
    fn refresh_document(&self) {
        let b = self.browser.borrow();
        let (url, width, height) = {
            let url = b.doc.as_ref().map(|d| d.url.clone()).unwrap_or_default();
            let scale = if b.scale > 0.0 { b.scale } else { 1.0 };
            (
                url,
                b.viewport.0 as f64 / scale as f64,
                b.viewport.1 as f64 / scale as f64,
            )
        };
        let interp = self.interp.borrow();
        let object = |name: &str| -> Option<Object> {
            match interp.global.lookup(name) {
                Some(Value::Object(o)) => Some(o),
                _ => None,
            }
        };
        if let Some(d) = b.doc.as_ref() {
            if let Some(document) = object("document") {
                if let Some(body) = uf_dom::find_by_tag(&d.dom, "body") {
                    document.borrow_mut().set("body", Value::DomNode(body));
                }
                if let Some(html) = uf_dom::find_by_tag(&d.dom, "html") {
                    document
                        .borrow_mut()
                        .set("documentElement", Value::DomNode(html));
                }
                if let Some(head) = uf_dom::find_by_tag(&d.dom, "head") {
                    document.borrow_mut().set("head", Value::DomNode(head));
                }
            }
        }
        if let Some(document) = object("document") {
            document
                .borrow_mut()
                .set("title", Value::Str(b.doc_title.clone()));
        }
        if let Some(window) = object("window") {
            window.borrow_mut().set("innerWidth", Value::Num(width));
            window.borrow_mut().set("innerHeight", Value::Num(height));
        }
        if let Some(location) = object("location") {
            let parsed = url::Url::parse(&url).ok();
            let part = |f: &dyn Fn(&url::Url) -> String| -> String {
                parsed.as_ref().map(f).unwrap_or_default()
            };
            let mut o = location.borrow_mut();
            o.set("href", Value::Str(url.clone()));
            o.set(
                "protocol",
                Value::Str(part(&|u| format!("{}:", u.scheme()))),
            );
            o.set(
                "host",
                Value::Str(part(&|u| u.host_str().unwrap_or("").to_string())),
            );
            o.set(
                "hostname",
                Value::Str(part(&|u| u.host_str().unwrap_or("").to_string())),
            );
            o.set("pathname", Value::Str(part(&|u| u.path().to_string())));
            o.set(
                "search",
                Value::Str(part(&|u| {
                    u.query().map(|q| format!("?{q}")).unwrap_or_default()
                })),
            );
            o.set(
                "hash",
                Value::Str(part(&|u| {
                    u.fragment().map(|f| format!("#{f}")).unwrap_or_default()
                })),
            );
        }
    }

    /// Interior-mutable variants usable while the interpreter is running.
    pub fn set_timer(&self, func: Value, delay_ms: f64, interval: Option<f64>) -> u64 {
        let id = self.next_timer_id.get();
        self.next_timer_id.set(id + 1);
        self.timers.borrow_mut().push(Timer {
            id,
            due: std::time::Instant::now()
                + std::time::Duration::from_millis(delay_ms.max(0.0) as u64),
            interval_ms: interval,
            func,
        });
        id
    }

    pub fn cancel_timer(&self, id: f64) {
        self.timers.borrow_mut().retain(|t| t.id as f64 != id);
    }

    pub fn next_due(&self) -> Option<std::time::Instant> {
        self.timers.borrow().iter().map(|t| t.due).min()
    }

    /// Pop all due timers (caller runs their functions).
    pub fn take_due(&self) -> Vec<(u64, Option<f64>, Value)> {
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for t in self.timers.borrow_mut().drain(..) {
            if t.due <= now {
                due.push((t.id, t.interval_ms, t.func));
            } else {
                keep.push(t);
            }
        }
        *self.timers.borrow_mut() = keep;
        due
    }

    /// Dispatch an event through bubbling; returns true if any handler ran.
    pub fn dispatch(
        &self,
        event_type: &str,
        target: &NodeRef,
        x: f64,
        y: f64,
        _browser: &Rc<RefCell<Browser>>,
    ) -> bool {
        self.prevent_default.set(false);
        // event object
        let ev = Object::default();
        ev.borrow_mut()
            .set("type", Value::Str(event_type.to_string()));
        ev.borrow_mut()
            .set("target", Value::DomNode(target.clone()));
        ev.borrow_mut().set("clientX", Value::Num(x));
        ev.borrow_mut().set("clientY", Value::Num(y));
        // preventDefault flips a shared cell the dispatch loop reads afterwards
        let pd = Rc::new(RefCell::new(false));
        let pdv = Value::Native(Rc::new(NativeVal {
            name: "preventDefault".into(),
            f: {
                let pd = pd.clone();
                Rc::new(move |_it, _args| {
                    *pd.borrow_mut() = true;
                    Ok(Value::Undefined)
                })
            },
        }));
        ev.borrow_mut().set("preventDefault", pdv);

        // bubble chain: target -> ancestors
        let mut chain = vec![target.clone()];
        loop {
            let parent = chain
                .last()
                .unwrap()
                .borrow()
                .parent
                .as_ref()
                .and_then(|w| w.upgrade());
            match parent {
                Some(p) if !matches!(p.borrow().kind, NodeKind::Document) => chain.push(p),
                _ => break,
            }
        }
        let mut ran = false;
        for node in chain {
            let id = node.borrow().id;
            let mut handlers: Vec<Value> = Vec::new();
            if let Some(list) = self.listeners.borrow().get(&id) {
                for (t, f) in list {
                    if t == event_type {
                        handlers.push(f.clone());
                    }
                }
            }
            // `onclick`-style property handler
            if event_type == "click" {
                let onclick = uf_dom::attr(&node, "onclick");
                if let Some(code) = onclick {
                    // inline onclick="js code" — compile + run with this=target
                    let stmts = parse(&code);
                    if let Ok(stmts) = stmts {
                        self.interp
                            .borrow_mut()
                            .global
                            .declare("event", Value::Object(ev.clone()));
                        let _ = self.interp.borrow_mut().run(&stmts);
                        ran = true;
                    }
                }
            }
            for h in handlers {
                let ev_val = Value::Object(ev.clone());
                let call = self.interp.borrow_mut().call_value(
                    &h,
                    vec![ev_val],
                    Some(Value::DomNode(node.clone())),
                );
                ran = true;
                if let Err(e) = call {
                    eprintln!("[js] event handler error: {e}");
                }
                if *pd.borrow() {
                    self.prevent_default.set(true);
                }
            }
        }
        if *pd.borrow() {
            self.prevent_default.set(true);
        }
        ran
    }
}

// ---------------------------------------------------------------- dom get

fn dom_get(
    _it: &mut Interp,
    obj: &Value,
    key: &str,
    browser: &Rc<RefCell<Browser>>,
    js: &Rc<RefCell<JsState>>,
) -> Result<Value, String> {
    match obj {
        Value::DomNode(node) => node_get(node, key, browser, js),
        Value::StyleProxy(node) => style_get(node, key),
        _ => Ok(Value::Undefined),
    }
}

fn node_get(
    node: &NodeRef,
    key: &str,
    browser: &Rc<RefCell<Browser>>,
    js: &Rc<RefCell<JsState>>,
) -> Result<Value, String> {
    let recv = node.clone();
    match key {
        "textContent" => Ok(Value::Str(text_content(node))),
        "innerHTML" => Ok(Value::Str(serialize_children(node))),
        "id" => Ok(Value::Str(uf_dom::attr(node, "id").unwrap_or_default())),
        "className" => Ok(Value::Str(uf_dom::attr(node, "class").unwrap_or_default())),
        "tagName" => Ok(Value::Str(uf_dom::tag_name(node).to_uppercase())),
        "style" => Ok(Value::StyleProxy(recv.clone())),
        "children" => {
            let kids: Vec<Value> = uf_dom::child_elements(node)
                .into_iter()
                .map(Value::DomNode)
                .collect();
            Ok(Value::Array(Array::new(kids)))
        }
        "parentNode" => Ok(node
            .borrow()
            .parent
            .as_ref()
            .and_then(|w| w.upgrade())
            .map(Value::DomNode)
            .unwrap_or(Value::Null)),
        "getAttribute" => Ok(native_node(
            "getAttribute",
            recv.clone(),
            move |_it, args| {
                let name = args.first().map(|v| v.str_value()).unwrap_or_default();
                match uf_dom::attr(&recv, &name) {
                    Some(v) => Ok(Value::Str(v)),
                    None => Ok(Value::Null),
                }
            },
        )),
        "setAttribute" => {
            let browser = browser.clone();
            let js = js.clone();
            Ok(native_node(
                "setAttribute",
                recv.clone(),
                move |_it, args| {
                    let name = args.first().map(|v| v.str_value()).unwrap_or_default();
                    let value = args.get(1).map(|v| v.str_value()).unwrap_or_default();
                    set_attr_and_dirty(&recv, &name, &value, &browser, &js);
                    Ok(Value::Undefined)
                },
            ))
        }
        "appendChild" => {
            let browser = browser.clone();
            let js = js.clone();
            Ok(native_node(
                "appendChild",
                recv.clone(),
                move |_it, args| {
                    if let Some(Value::DomNode(child)) = args.into_iter().next() {
                        uf_dom::append_child(&recv, child.clone());
                        mark_dirty(&browser, &js);
                        return Ok(Value::DomNode(child));
                    }
                    Err("appendChild expects a node".into())
                },
            ))
        }
        "removeChild" => {
            let browser = browser.clone();
            let js = js.clone();
            Ok(native_node(
                "removeChild",
                recv.clone(),
                move |_it, args| {
                    if let Some(Value::DomNode(child)) = args.into_iter().next() {
                        uf_dom::remove_child(&recv, &child);
                        mark_dirty(&browser, &js);
                        return Ok(Value::DomNode(child));
                    }
                    Err("removeChild expects a node".into())
                },
            ))
        }
        "addEventListener" => {
            let js = js.clone();
            Ok(native_node(
                "addEventListener",
                recv.clone(),
                move |_it, args| {
                    let ty = args.first().map(|v| v.str_value()).unwrap_or_default();
                    let f = args.get(1).cloned().unwrap_or(Value::Undefined);
                    let id = recv.borrow().id;
                    js.borrow()
                        .listeners
                        .borrow_mut()
                        .entry(id)
                        .or_default()
                        .push((ty, f));
                    Ok(Value::Undefined)
                },
            ))
        }
        "focus" | "blur" => Ok(native_node(key, recv.clone(), move |_it, _args| {
            Ok(Value::Undefined)
        })),
        "getBoundingClientRect" => {
            let browser = browser.clone();
            Ok(native_node(
                "getBoundingClientRect",
                recv.clone(),
                move |_it, _args| {
                    let id = recv.borrow().id;
                    let b = browser.borrow();
                    let rect = b
                        .doc
                        .as_ref()
                        .and_then(|d| rect_for_node(&d.layout.root, id))
                        .unwrap_or_default();
                    let o = Object::default();
                    o.borrow_mut().set("left", Value::Num(rect.x as f64));
                    o.borrow_mut().set("top", Value::Num(rect.y as f64));
                    o.borrow_mut().set("width", Value::Num(rect.w as f64));
                    o.borrow_mut().set("height", Value::Num(rect.h as f64));
                    Ok(Value::Object(o))
                },
            ))
        }
        // unknown properties reflect the element's attributes (href, src, alt, ...)
        _ => Ok(uf_dom::attr(node, &key.to_ascii_lowercase())
            .map(Value::Str)
            .unwrap_or(Value::Undefined)),
    }
}

fn style_get(node: &NodeRef, key: &str) -> Result<Value, String> {
    let kebab = camel_to_kebab(key);
    let v = uf_dom::attr(node, "style").and_then(|s| {
        for decl in s.split(';') {
            if let Some((n, val)) = decl.split_once(':') {
                if n.trim().eq_ignore_ascii_case(&kebab) {
                    return Some(val.trim().to_string());
                }
            }
        }
        None
    });
    Ok(match v {
        Some(s) => Value::Str(s),
        None => Value::Str(String::new()),
    })
}

fn dom_set(
    _it: &mut Interp,
    obj: &Value,
    key: &str,
    value: Value,
    browser: &Rc<RefCell<Browser>>,
    js: &Rc<RefCell<JsState>>,
) -> Result<(), String> {
    match obj {
        Value::DomNode(node) => match key {
            "textContent" => {
                uf_dom::truncate_children(node);
                uf_dom::append_text(node, &value.str_value());
                mark_dirty(browser, js);
                Ok(())
            }
            "innerHTML" => {
                let frag = uf_html::parse_fragment(&value.str_value());
                uf_dom::truncate_children(node);
                for n in frag {
                    uf_dom::append_child(node, n);
                }
                mark_dirty(browser, js);
                Ok(())
            }
            "id" | "className" => {
                let name = if key == "id" { "id" } else { "class" };
                set_attr_and_dirty(node, name, &value.str_value(), browser, js);
                Ok(())
            }
            "onclick" => {
                let id = node.borrow().id;
                js.borrow()
                    .listeners
                    .borrow_mut()
                    .entry(id)
                    .or_default()
                    .push(("click".into(), value));
                Ok(())
            }
            // common reflected attributes: el.href = "...", el.value = "...", ...
            _ => {
                const REFLECTED: &[&str] = &[
                    "href",
                    "src",
                    "alt",
                    "title",
                    "value",
                    "type",
                    "name",
                    "placeholder",
                    "target",
                    "rel",
                    "width",
                    "height",
                ];
                if REFLECTED.contains(&key) {
                    set_attr_and_dirty(node, key, &value.str_value(), browser, js);
                }
                Ok(())
            }
        },
        Value::StyleProxy(node) => {
            let kebab = camel_to_kebab(key);
            let base = uf_dom::attr(node, "style").unwrap_or_default();
            let mut out = String::new();
            let mut replaced = false;
            for decl in base.split(';') {
                if decl.trim().is_empty() {
                    continue;
                }
                let name = decl.split(':').next().unwrap_or("").trim().to_string();
                if name.eq_ignore_ascii_case(&kebab) {
                    out.push_str(&format!("{}: {};", kebab, value.str_value()));
                    replaced = true;
                } else {
                    out.push_str(&format!("{};", decl.trim()));
                }
            }
            if !replaced {
                out.push_str(&format!("{}: {};", kebab, value.str_value()));
            }
            set_attr_and_dirty(node, "style", &out, browser, js);
            Ok(())
        }
        _ => Ok(()),
    }
}

fn set_attr_and_dirty(
    node: &NodeRef,
    name: &str,
    value: &str,
    browser: &Rc<RefCell<Browser>>,
    js: &Rc<RefCell<JsState>>,
) {
    if let NodeKind::Element(e) = &mut node.borrow_mut().kind {
        e.set_attr(name, value);
    }
    mark_dirty(browser, js);
}

fn mark_dirty(browser: &Rc<RefCell<Browser>>, js: &Rc<RefCell<JsState>>) {
    js.borrow().dirty.set(true);
    let _ = browser;
}

pub fn camel_to_kebab(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            out.push('-');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn text_content(node: &NodeRef) -> String {
    let mut out = String::new();
    for n in uf_dom::walk(node) {
        if let NodeKind::Text(t) = &n.borrow().kind {
            out.push_str(t);
        }
    }
    out
}

/// Nesting the `innerHTML` serializer descends to: it recurses per level, and
/// scripts can nest elements deeper than the parser allows.
const MAX_SERIALIZE_DEPTH: u32 = 512;

fn serialize_children(node: &NodeRef) -> String {
    let mut out = String::new();
    for c in node.borrow().children.iter() {
        serialize_node(c, &mut out, 0);
    }
    out
}

fn serialize_node(node: &NodeRef, out: &mut String, depth: u32) {
    if depth > MAX_SERIALIZE_DEPTH {
        return;
    }
    match &node.borrow().kind {
        NodeKind::Text(t) => {
            out.push_str(t.replace('&', "&amp;").replace('<', "&lt;").as_str());
        }
        NodeKind::Element(e) => {
            out.push('<');
            out.push_str(&e.name);
            for (k, v) in &e.attributes {
                out.push(' ');
                out.push_str(k);
                out.push_str("=\"");
                out.push_str(&v.replace('"', "&quot;"));
                out.push('"');
            }
            out.push('>');
            for c in node.borrow().children.iter() {
                serialize_node(c, out, depth + 1);
            }
            out.push_str(&format!("</{}>", e.name));
        }
        NodeKind::Comment(_) => {}
        _ => {}
    }
}

fn rect_for_node(root: &Option<uf_layout::LayoutBox>, id: NodeId) -> Option<Rect> {
    let root = root.as_ref()?;
    fn walk(b: &uf_layout::LayoutBox, id: NodeId) -> Option<Rect> {
        if b.node_id == id {
            return Some(b.border_box());
        }
        for c in &b.children {
            if let Some(r) = walk(c, id) {
                return Some(r);
            }
        }
        None
    }
    walk(root, id)
}

fn native_node<F>(name: &str, recv: NodeRef, f: F) -> Value
where
    F: Fn(&mut Interp, Vec<Value>) -> Result<Value, String> + 'static,
{
    let _ = recv;
    Value::Native(Rc::new(NativeVal {
        name: name.to_string(),
        f: Rc::new(f),
    }))
}

// ---------------------------------------------------------------- globals

fn install_globals(js: &Rc<RefCell<JsState>>, browser: &Rc<RefCell<Browser>>) {
    let g = js.borrow().interp.borrow().global.clone();

    // document object
    let document = Object::default();
    let b1 = browser.clone();
    document.borrow_mut().set(
        "getElementById",
        native_fn("getElementById", move |_it, args| {
            let id = args.first().map(|v| v.str_value()).unwrap_or_default();
            let b = b1.borrow();
            match b.doc.as_ref().and_then(|d| uf_dom::find_by_id(&d.dom, &id)) {
                Some(n) => Ok(Value::DomNode(n)),
                None => Ok(Value::Null),
            }
        }),
    );
    let b2 = browser.clone();
    document.borrow_mut().set(
        "querySelector",
        native_fn("querySelector", move |_it, args| {
            let sel = args.first().map(|v| v.str_value()).unwrap_or_default();
            let b = b2.borrow();
            match b.doc.as_ref() {
                Some(d) => Ok(query_selector(&d.dom, &sel)
                    .map(Value::DomNode)
                    .unwrap_or(Value::Null)),
                None => Ok(Value::Null),
            }
        }),
    );
    document.borrow_mut().set(
        "createElement",
        native_fn("createElement", move |_it, args| {
            let tag = args
                .first()
                .map(|v| v.str_value())
                .unwrap_or_else(|| "div".into());
            Ok(Value::DomNode(Node::element(&tag)))
        }),
    );
    document.borrow_mut().set(
        "createTextNode",
        native_fn("createTextNode", move |_it, args| {
            let t = args.first().map(|v| v.str_value()).unwrap_or_default();
            Ok(Value::DomNode(Node::text(&t)))
        }),
    );
    let b5 = browser.clone();
    document.borrow_mut().set(
        "title",
        Value::Native(Rc::new(NativeVal {
            name: "title".into(),
            f: Rc::new(move |_it, args| {
                let b = b5.borrow();
                let Some(d) = b.doc.as_ref() else {
                    return Ok(Value::Undefined);
                };
                let Some(t) = uf_dom::find_by_tag(&d.dom, "title") else {
                    return Ok(Value::Undefined);
                };
                if let Some(v) = args.first() {
                    uf_dom::truncate_children(&t);
                    uf_dom::append_text(&t, &v.str_value());
                }
                Ok(Value::Str(text_content(&t)))
            }),
        })),
    );
    g.declare("document", Value::Object(document));

    // window: size and location are plain values, refreshed from the browser
    // state before every script runs (see `JsState::refresh_document`)
    let window = Object::default();
    window.borrow_mut().set("innerWidth", Value::Num(0.0));
    window.borrow_mut().set("innerHeight", Value::Num(0.0));
    let location = Object::default();
    location.borrow_mut().set("href", Value::Str(String::new()));
    window
        .borrow_mut()
        .set("location", Value::Object(location.clone()));
    g.declare("window", Value::Object(window));
    // `location` is a global as well as `window.location`
    g.declare("location", Value::Object(location));

    // timers on the JsState
    let js_t = js.clone();
    js.borrow().interp.borrow_mut().global.declare(
        "setTimeout",
        Value::Native(Rc::new(NativeVal {
            name: "setTimeout".into(),
            f: Rc::new(move |_it, args| {
                let f = args.first().cloned().unwrap_or(Value::Undefined);
                let ms = args.get(1).map(|v| v.num()).unwrap_or(0.0);
                let id = js_t.borrow().set_timer(f, ms, None);
                Ok(Value::Num(id as f64))
            }),
        })),
    );
    let js_i = js.clone();
    js.borrow().interp.borrow_mut().global.declare(
        "setInterval",
        Value::Native(Rc::new(NativeVal {
            name: "setInterval".into(),
            f: Rc::new(move |_it, args| {
                let f = args.first().cloned().unwrap_or(Value::Undefined);
                let ms = args.get(1).map(|v| v.num()).unwrap_or(1000.0);
                let id = js_i.borrow().set_timer(f, ms, Some(ms));
                Ok(Value::Num(id as f64))
            }),
        })),
    );
    let js_c = js.clone();
    js.borrow().interp.borrow_mut().global.declare(
        "clearTimeout",
        Value::Native(Rc::new(NativeVal {
            name: "clearTimeout".into(),
            f: Rc::new(move |_it, args| {
                let id = args.first().map(|v| v.num()).unwrap_or(-1.0);
                js_c.borrow().cancel_timer(id);
                Ok(Value::Undefined)
            }),
        })),
    );
    let js_c2 = js.clone();
    js.borrow().interp.borrow_mut().global.declare(
        "clearInterval",
        Value::Native(Rc::new(NativeVal {
            name: "clearInterval".into(),
            f: Rc::new(move |_it, args| {
                let id = args.first().map(|v| v.num()).unwrap_or(-1.0);
                js_c2.borrow().cancel_timer(id);
                Ok(Value::Undefined)
            }),
        })),
    );
}

fn native_fn<F>(name: &str, f: F) -> Value
where
    F: Fn(&mut Interp, Vec<Value>) -> Result<Value, String> + 'static,
{
    Value::Native(Rc::new(NativeVal {
        name: name.to_string(),
        f: Rc::new(f),
    }))
}

/// Very small selector engine: `#id`, `.cls`, `tag`, `tag.cls`, `#id .cls` (descendant).
pub fn query_selector(root: &NodeRef, sel: &str) -> Option<NodeRef> {
    let mut best: Option<NodeRef> = None;
    for node in uf_dom::walk(root) {
        if !uf_dom::is_element(&node) {
            continue;
        }
        if matches_selector(&node, sel) {
            best = Some(node);
            break;
        }
    }
    best
}

fn matches_selector(node: &NodeRef, sel: &str) -> bool {
    let e_data = uf_dom::element_data(node);
    let Some(e) = e_data else { return false };
    let parts: Vec<&str> = sel.split_whitespace().collect();
    // only the LAST compound must match `node`; ancestors must match the rest
    let last = parts.last().copied().unwrap_or(sel);
    if !matches_compound(node, &e.name, last) {
        return false;
    }
    if parts.len() == 1 {
        return true;
    }
    // walk ancestors backwards through remaining compounds (right to left)
    let anc = uf_dom::ancestors(node).collect::<Vec<_>>();
    let mut idx = parts.len() - 2;
    for a in anc.iter() {
        if idx == usize::MAX {
            break;
        }
        if let Some(ae) = uf_dom::element_data(a) {
            if matches_compound(a, &ae.name, parts[idx]) {
                if idx == 0 {
                    return true;
                }
                idx = idx.saturating_sub(1);
            }
        }
    }
    false
}

fn matches_compound(node: &NodeRef, tag: &str, compound: &str) -> bool {
    let Some(e) = uf_dom::element_data(node) else {
        return false;
    };
    let chars = compound.char_indices();
    for (i, c) in chars {
        match c {
            '#' => {
                let rest: String = compound[i + 1..]
                    .chars()
                    .take_while(|ch| ch.is_alphanumeric() || *ch == '-' || *ch == '_')
                    .collect();
                if e.attr("id") != Some(rest.as_str()) {
                    return false;
                }
            }
            '.' => {
                let rest: String = compound[i + 1..]
                    .chars()
                    .take_while(|ch| ch.is_alphanumeric() || *ch == '-' || *ch == '_')
                    .collect();
                if !e.has_class(&rest) {
                    return false;
                }
            }
            _ => {
                if i == 0 {
                    let rest: String = compound
                        .chars()
                        .take_while(|ch| ch.is_alphanumeric() || *ch == '-')
                        .collect();
                    if tag != rest.to_ascii_lowercase() {
                        return false;
                    }
                }
            }
        }
    }
    true
}
