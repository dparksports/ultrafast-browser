//! DOM bindings + script execution bridge: connects uf-js to the live
//! document, layout, navigation, timers and the event system.
//!
//! Every native captures `Rc<RefCell<Browser>>` / `Rc<RefCell<JsState>>` and
//! re-borrows them briefly: no borrow of either outlives an interpreter call,
//! so a handler may freely mutate the DOM, the listener registry and the
//! timers while an event is being dispatched.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Instant;

use uf_css::{
    AlignContent, AlignItems, BorderCollapse, BorderStyle, BoxSizing, CalcLength, Clear, Color,
    ComputedStyle, Display, FamilyKind, FlexDirection, FlexWrap, Float, FontStyle,
    GradientDirection, JustifyContent, LineHeight, LinearGradient, Overflow, Position, Selector,
    TextAlign, TextOverflow, TextTransform, VerticalAlign, Visibility, WhiteSpace, ZIndex,
};
use uf_dom::{Node, NodeId, NodeKind, NodeRef};
use uf_js::{parse, strict_eq, Array, Interp, NativeVal, Object, Value};
use uf_layout::Rect;

use crate::browser::{element_for, Browser, NodeGeometry};

type BrowserRef = Rc<RefCell<Browser>>;
pub(crate) type JsRef = Rc<RefCell<JsState>>;

// ---------------------------------------------------------------- timers

pub struct Timer {
    pub id: u64,
    pub due: std::time::Instant,
    pub interval_ms: Option<f64>,
    pub func: Value,
    /// animation frames are called with the time in milliseconds
    pub stamped: bool,
}

/// A due timer, ready to run.
#[derive(Clone, Debug)]
pub struct Due {
    pub id: u64,
    pub func: Value,
    pub interval_ms: Option<f64>,
    pub stamped: bool,
}

/// Statement/iteration budget for one script, timer callback or event: a
/// runaway loop aborts with an error instead of freezing the browser.
const SCRIPT_FUEL: u64 = 50_000_000;

// ---------------------------------------------------------------- targets

/// What an event is dispatched at.
#[derive(Clone, Debug)]
pub enum EventTarget {
    Window,
    Document,
    Node(NodeRef),
}

/// Registry key of an event target.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TargetKey {
    Window,
    Document,
    Node(NodeId),
}

impl EventTarget {
    /// `node` as an event target: text and other non-element nodes act as
    /// their element.
    pub fn element(node: &NodeRef) -> EventTarget {
        EventTarget::Node(element_for(node))
    }

    fn key(&self) -> TargetKey {
        match self {
            EventTarget::Window => TargetKey::Window,
            EventTarget::Document => TargetKey::Document,
            EventTarget::Node(n) => TargetKey::Node(n.borrow().id),
        }
    }
}

/// Propagation path of an event dispatched at `target`: the window, the
/// document, the target's ancestors (outermost first) and the target itself.
/// A target outside the document gets only its own ancestors.
pub fn event_path(target: &EventTarget) -> Vec<EventTarget> {
    match target {
        EventTarget::Window => vec![EventTarget::Window],
        EventTarget::Document => vec![EventTarget::Window, EventTarget::Document],
        EventTarget::Node(node) => {
            let mut path = vec![EventTarget::Node(node.clone())];
            let mut cur = parent_of(node);
            let mut connected = false;
            while let Some(p) = cur {
                if matches!(p.borrow().kind, NodeKind::Document) {
                    connected = true;
                    break;
                }
                if uf_dom::is_element(&p) {
                    path.push(EventTarget::Node(p.clone()));
                }
                cur = parent_of(&p);
            }
            if connected {
                path.push(EventTarget::Document);
                path.push(EventTarget::Window);
            }
            path.reverse();
            path
        }
    }
}

/// `(path index, eventPhase)` of every stop of a dispatch, in order:
/// 1 = capturing, 2 = at target, 3 = bubbling.
pub fn event_phases(path_len: usize, bubbles: bool) -> Vec<(usize, u8)> {
    if path_len == 0 {
        return Vec::new();
    }
    let target = path_len - 1;
    let mut steps: Vec<(usize, u8)> = (0..target).map(|i| (i, 1)).collect();
    steps.push((target, 2));
    if bubbles {
        steps.extend((0..target).rev().map(|i| (i, 3)));
    }
    steps
}

/// `(bubbles, cancelable)` of an event type, as a browser defines them. A
/// page scroll is fired at the document and reaches the window.
pub fn event_flags(kind: &str) -> (bool, bool) {
    match kind {
        "mousedown" | "mouseup" | "mousemove" | "mouseover" | "mouseout" => (true, true),
        "click" | "dblclick" | "auxclick" => (true, true),
        "keydown" | "keypress" | "keyup" => (true, true),
        "wheel" | "touchstart" | "touchmove" | "touchend" => (true, true),
        "submit" | "reset" => (true, true),
        "input" | "change" | "focusin" | "focusout" => (true, false),
        "scroll" => (true, false),
        _ => (false, false),
    }
}

// ---------------------------------------------------------------- listeners

/// One registered event listener.
#[derive(Clone)]
pub struct Listener {
    func: Value,
    capture: bool,
    once: bool,
    /// passive listeners cannot cancel the event
    passive: bool,
    /// raised by `removeEventListener`: a dispatch snapshot still holding
    /// this listener skips it
    gone: Rc<Cell<bool>>,
}

/// `addEventListener(type, listener, options)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenOptions {
    pub capture: bool,
    pub once: bool,
    /// `None` when unspecified (the default depends on the event and target)
    pub passive: Option<bool>,
}

/// The `options` (third) argument of `addEventListener`: a boolean means capture.
pub fn parse_listen_options(v: &Value) -> ListenOptions {
    match v {
        Value::Bool(b) => ListenOptions {
            capture: *b,
            ..ListenOptions::default()
        },
        Value::Object(o) => {
            let (capture, once) = {
                let props = o.borrow();
                (props.get("capture").truthy(), props.get("once").truthy())
            };
            let passive = match o.borrow().get("passive") {
                Value::Undefined => None,
                other => Some(other.truthy()),
            };
            ListenOptions {
                capture,
                once,
                passive,
            }
        }
        _ => ListenOptions::default(),
    }
}

/// The capture flag `removeEventListener` was given, when it was given one.
pub fn removal_capture(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Object(o) => match o.borrow().get("capture") {
            Value::Undefined => None,
            other => Some(other.truthy()),
        },
        _ => None,
    }
}

/// The arguments of `addEventListener(type, listener, options)`.
pub fn listen_args(args: &[Value]) -> (String, Value, ListenOptions) {
    let kind = args.first().map(|v| v.str_value()).unwrap_or_default();
    let func = args.get(1).cloned().unwrap_or(Value::Undefined);
    let opts = args.get(2).map(parse_listen_options).unwrap_or_default();
    (kind, func, opts)
}

/// Chrome's intervention: wheel and touch listeners on the window and the
/// document cannot cancel scrolling unless they say so.
pub fn passive_by_default(key: &TargetKey, kind: &str) -> bool {
    !matches!(key, TargetKey::Node(_))
        && matches!(kind, "wheel" | "mousewheel" | "touchstart" | "touchmove")
}

fn add_listener(js: &JsState, key: TargetKey, kind: String, func: Value, opts: ListenOptions) {
    let callable = matches!(
        func,
        Value::Function(_) | Value::Native(_) | Value::Object(_)
    );
    if kind.is_empty() || !callable {
        return;
    }
    js.note_type(&kind);
    let passive = opts
        .passive
        .unwrap_or_else(|| passive_by_default(&key, &kind));
    let mut registry = js.listeners.borrow_mut();
    let list = registry.entry((key, kind)).or_default();
    // the same function with the same capture flag is registered once
    if list
        .iter()
        .any(|l| l.capture == opts.capture && strict_eq(&l.func, &func))
    {
        return;
    }
    list.push(Listener {
        func,
        capture: opts.capture,
        once: opts.once,
        passive,
        gone: Rc::new(Cell::new(false)),
    });
}

fn remove_listener(
    js: &JsState,
    key: TargetKey,
    kind: String,
    func: &Value,
    capture: Option<bool>,
) {
    let mut registry = js.listeners.borrow_mut();
    if let Some(list) = registry.get_mut(&(key, kind)) {
        list.retain(|l| {
            let hit = strict_eq(&l.func, func) && capture.is_none_or(|c| c == l.capture);
            if hit {
                l.gone.set(true);
            }
            !hit
        });
    }
}

// ---------------------------------------------------------------- keyboard

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub alt: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub meta: bool,
}

impl Modifiers {
    fn fields(self) -> [(&'static str, Value); 4] {
        [
            ("altKey", Value::Bool(self.alt)),
            ("ctrlKey", Value::Bool(self.ctrl)),
            ("shiftKey", Value::Bool(self.shift)),
            ("metaKey", Value::Bool(self.meta)),
        ]
    }
}

/// How the platform names the key that was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyLabel<'a> {
    /// a character key: the text it types (`logical_key` already has Shift applied)
    Character(&'a str),
    /// a named key as the platform spells it (`Enter`, `ArrowUp`, `F5`, ...)
    Named(&'a str),
    Unidentified,
}

/// What one key press means to a page.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyInfo {
    /// `KeyboardEvent.key`
    pub key: String,
    /// `KeyboardEvent.code`
    pub code: String,
    /// legacy `keyCode`
    pub key_code: f64,
    /// the character the key types, if any (`Enter` as `\r`): drives `keypress`
    pub character: Option<char>,
    pub modifiers: Modifiers,
    pub repeat: bool,
}

/// `KeyboardEvent.code` from the physical key's platform name.
pub fn key_code_name(physical: &str) -> String {
    match physical {
        "SuperLeft" => "MetaLeft".to_string(),
        "SuperRight" => "MetaRight".to_string(),
        other => other.to_string(),
    }
}

/// The legacy `keyCode` of a `KeyboardEvent.code`.
pub fn legacy_key_code(code: &str) -> f64 {
    if let Some(c) = code.strip_prefix("Key").filter(|r| r.len() == 1) {
        if c.as_bytes()[0].is_ascii_alphabetic() {
            return 65.0 + f64::from(c.as_bytes()[0] - b'A');
        }
    }
    for (prefix, base) in [("Digit", 48.0), ("Numpad", 96.0)] {
        if let Some(d) = code.strip_prefix(prefix).filter(|r| r.len() == 1) {
            if let Some(d) = d.as_bytes()[0].checked_sub(b'0').filter(|d| *d <= 9) {
                return base + f64::from(d);
            }
        }
    }
    if let Some(n) = code.strip_prefix('F').and_then(|r| r.parse::<f64>().ok()) {
        if (1.0..=24.0).contains(&n) {
            return 111.0 + n;
        }
    }
    match code {
        "Backspace" => 8.0,
        "Tab" => 9.0,
        "Enter" | "NumpadEnter" => 13.0,
        "ShiftLeft" | "ShiftRight" => 16.0,
        "ControlLeft" | "ControlRight" => 17.0,
        "AltLeft" | "AltRight" => 18.0,
        "Pause" => 19.0,
        "CapsLock" => 20.0,
        "Escape" => 27.0,
        "Space" => 32.0,
        "PageUp" => 33.0,
        "PageDown" => 34.0,
        "End" => 35.0,
        "Home" => 36.0,
        "ArrowLeft" => 37.0,
        "ArrowUp" => 38.0,
        "ArrowRight" => 39.0,
        "ArrowDown" => 40.0,
        "PrintScreen" => 44.0,
        "Insert" => 45.0,
        "Delete" => 46.0,
        "MetaLeft" | "SuperLeft" => 91.0,
        "MetaRight" | "SuperRight" => 92.0,
        "ContextMenu" => 93.0,
        "NumpadMultiply" => 106.0,
        "NumpadAdd" => 107.0,
        "NumpadSubtract" => 109.0,
        "NumpadDecimal" => 110.0,
        "NumpadDivide" => 111.0,
        "NumLock" => 144.0,
        "ScrollLock" => 145.0,
        "Semicolon" => 186.0,
        "Equal" => 187.0,
        "Comma" => 188.0,
        "Minus" => 189.0,
        "Period" => 190.0,
        "Slash" => 191.0,
        "Backquote" => 192.0,
        "BracketLeft" => 219.0,
        "Backslash" => 220.0,
        "BracketRight" => 221.0,
        "Quote" => 222.0,
        _ => 0.0,
    }
}

/// What a `keypress` for `key` reports: `(key, keyCode)`; `None` when the key types nothing.
pub fn keypress(key: &KeyInfo) -> Option<(String, f64)> {
    let c = key.character?;
    if c == '\r' {
        return Some(("Enter".to_string(), 13.0));
    }
    Some((c.to_string(), f64::from(u32::from(c))))
}

/// The page-facing description of a key event.
pub fn key_info(
    label: KeyLabel,
    physical: Option<&str>,
    text: Option<&str>,
    modifiers: Modifiers,
    repeat: bool,
) -> KeyInfo {
    let code = physical
        .map(key_code_name)
        .unwrap_or_else(|| "Unidentified".to_string());
    let command = modifiers.ctrl || modifiers.alt || modifiers.meta;
    let key = match label {
        KeyLabel::Character(s) if command => s.to_lowercase(),
        KeyLabel::Character(s) => s.to_string(),
        KeyLabel::Named("Super") => "Meta".to_string(),
        KeyLabel::Named("Space") => " ".to_string(),
        KeyLabel::Named(name) => name.to_string(),
        KeyLabel::Unidentified => "Unidentified".to_string(),
    };
    let typed = text
        .and_then(|t| t.chars().next())
        .filter(|c| !c.is_control());
    let character = match label {
        // a command combo types nothing
        _ if modifiers.ctrl || modifiers.meta => None,
        KeyLabel::Named("Enter") => Some('\r'),
        _ => typed,
    };
    let mut key_code = legacy_key_code(&code);
    if key_code == 0.0 {
        key_code = character
            .map(|c| f64::from(u32::from(c)))
            .or_else(|| {
                key.chars()
                    .next()
                    .map(|c| f64::from(u32::from(c.to_ascii_uppercase())))
            })
            .unwrap_or(0.0);
    }
    KeyInfo {
        key,
        code,
        key_code,
        character,
        modifiers,
        repeat,
    }
}

fn key_fields(kind: &str, key: &KeyInfo) -> Vec<(String, Value)> {
    let (name, code, char_code) = match (kind, keypress(key)) {
        ("keypress", Some((name, code))) => (name, code, code),
        _ => (key.key.clone(), key.key_code, 0.0),
    };
    let mut fields = Vec::new();
    add(&mut fields, "key", text(name));
    add(&mut fields, "code", text(key.code.clone()));
    add(&mut fields, "keyCode", Value::Num(code));
    add(&mut fields, "which", Value::Num(code));
    add(&mut fields, "charCode", Value::Num(char_code));
    add(&mut fields, "repeat", Value::Bool(key.repeat));
    fields.extend(named(key.modifiers.fields()));
    fields
}

/// `(name, value)` pairs with owned names.
fn named<const N: usize>(
    fields: [(&'static str, Value); N],
) -> impl Iterator<Item = (String, Value)> {
    fields
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
}

// ---------------------------------------------------------------- pointer

/// Where the pointer is and what it is doing, for one event.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PointerAttrs {
    /// CSS pixels from the top-left of the page area
    pub client_x: f64,
    pub client_y: f64,
    /// physical pixels on the screen
    pub screen_x: f64,
    pub screen_y: f64,
    /// how far the page is scrolled, in CSS pixels
    pub scroll_x: f64,
    pub scroll_y: f64,
    /// top-left of the event target's border box, in client coordinates
    pub target_origin: Option<(f64, f64)>,
    /// 0 left, 1 middle, 2 right (3 anything else); -1 when no button is involved
    pub button: f64,
    /// the buttons held down, as a bitmask (1 left, 2 right, 4 middle)
    pub buttons: u8,
    pub modifiers: Modifiers,
    /// wheel travel, in CSS pixels
    pub delta: Option<(f64, f64)>,
}

/// `clientX`/`clientY` of a window point given in device pixels; the
/// `chrome_h` CSS pixels at the top of the window belong to the browser.
pub fn client_point(x: f32, y: f32, scale: f32, chrome_h: f32) -> (f64, f64) {
    let s = if scale > 0.0 { scale } else { 1.0 };
    (
        f64::from(x) / f64::from(s),
        (f64::from(y) - f64::from(chrome_h * s)) / f64::from(s),
    )
}

/// The pointer properties of a mouse or wheel event.
pub fn pointer_fields(p: &PointerAttrs) -> Vec<(String, Value)> {
    let (ox, oy) = p.target_origin.unwrap_or((0.0, 0.0));
    let mut f = Vec::new();
    add(&mut f, "clientX", Value::Num(p.client_x));
    add(&mut f, "clientY", Value::Num(p.client_y));
    add(&mut f, "x", Value::Num(p.client_x));
    add(&mut f, "y", Value::Num(p.client_y));
    add(&mut f, "screenX", Value::Num(p.screen_x));
    add(&mut f, "screenY", Value::Num(p.screen_y));
    add(&mut f, "pageX", Value::Num(p.client_x + p.scroll_x));
    add(&mut f, "pageY", Value::Num(p.client_y + p.scroll_y));
    add(&mut f, "offsetX", Value::Num(p.client_x - ox));
    add(&mut f, "offsetY", Value::Num(p.client_y - oy));
    add(&mut f, "button", Value::Num(p.button));
    add(&mut f, "buttons", Value::Num(f64::from(p.buttons)));
    if let Some((dx, dy)) = p.delta {
        add(&mut f, "deltaX", Value::Num(dx));
        add(&mut f, "deltaY", Value::Num(dy));
        add(&mut f, "deltaZ", Value::Num(0.0));
        add(&mut f, "deltaMode", Value::Num(0.0));
    }
    f.extend(named(p.modifiers.fields()));
    f
}

fn add(fields: &mut Vec<(String, Value)>, name: &str, value: Value) {
    fields.push((name.to_string(), value));
}

// ---------------------------------------------------------------- lifecycle

/// How far the current document has loaded (`document.readyState`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadyState {
    #[default]
    Loading,
    Interactive,
    Complete,
}

impl ReadyState {
    fn name(self) -> &'static str {
        match self {
            ReadyState::Loading => "loading",
            ReadyState::Interactive => "interactive",
            ReadyState::Complete => "complete",
        }
    }
}

/// The shell's bookkeeping of the load lifecycle of the current document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lifecycle {
    epoch: Option<u64>,
    ready: ReadyState,
}

// ---------------------------------------------------------------- cookies

/// The cookie jar as a page reads it: `"a=1; b=2"`.
pub fn format_cookie_string(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The `name=value` a `document.cookie` assignment sets: what comes before
/// its first `;` (the rest is attributes). `None` when there is no pair.
pub fn cookie_pair(cookie: &str) -> Option<(String, String)> {
    let pair = cookie.split(';').next()?.trim();
    if pair.is_empty() {
        return None;
    }
    Some(match pair.split_once('=') {
        // a pair without `=` is a cookie with an empty name
        Some((name, value)) => (name.trim().to_string(), value.trim().to_string()),
        None => (String::new(), pair.to_string()),
    })
}

// ---------------------------------------------------------------- events

/// What a dispatch did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// whether any handler ran
    pub ran: bool,
    /// whether the default action is cancelled
    pub prevented: bool,
}

/// An event about to be dispatched.
#[derive(Clone, Debug)]
pub struct EventInit {
    kind: String,
    bubbles: bool,
    cancelable: bool,
    target: EventTarget,
    /// false for events the page dispatched itself
    trusted: bool,
    /// event-specific fields (clientX, key, ...)
    data: Vec<(String, Value)>,
}

impl EventInit {
    /// An event of `kind` at `target`, bubbling and cancellable as that type is.
    pub fn new(kind: &str, target: EventTarget) -> Self {
        let (bubbles, cancelable) = event_flags(kind);
        EventInit {
            kind: kind.to_string(),
            bubbles,
            cancelable,
            target,
            trusted: true,
            data: Vec::new(),
        }
    }

    /// A mouse event (`mousemove`, `mousedown`, `click`, ...) or `wheel`.
    pub fn pointer(kind: &str, target: EventTarget, pointer: &PointerAttrs) -> Self {
        let mut init = Self::new(kind, target);
        init.data = pointer_fields(pointer);
        let clicks = if matches!(kind, "click" | "dblclick") {
            1.0
        } else {
            0.0
        };
        add(&mut init.data, "detail", Value::Num(clicks));
        init
    }

    /// A keyboard event: `keydown`, `keypress` or `keyup`.
    pub fn key(kind: &str, target: EventTarget, key: &KeyInfo) -> Self {
        let mut init = Self::new(kind, target);
        init.data = key_fields(kind, key);
        init
    }

    /// The same event carrying one more field (`state` of a `popstate`,
    /// `data` of a `message`).
    pub fn with_field(mut self, name: &str, value: Value) -> Self {
        self.data.push((name.to_string(), value));
        self
    }
}

/// Event properties the dispatch reads back from the event object: whether
/// the handler running is passive (its `preventDefault` is ignored) and
/// whether `stopImmediatePropagation` was called.
const PASSIVE: &str = "\u{0}passive";
const STOP_NOW: &str = "\u{0}stopNow";

pub(crate) fn prop(o: &Object, name: &str) -> Value {
    o.borrow().get(name)
}

fn flag(o: &Object, name: &str) -> bool {
    matches!(prop(o, name), Value::Bool(true))
}

fn set_prop(o: &Object, name: &str, value: Value) {
    o.borrow_mut().set(name, value);
}

/// Give `ev` a method that reports through `ev`'s properties.
fn event_method(ev: &Object, name: &str, f: impl Fn(&Object, &[Value]) -> Value + 'static) {
    let target = ev.clone();
    let method = Value::Native(Rc::new(NativeVal {
        name: name.to_string(),
        f: Rc::new(move |_it, args| Ok(f(&target, &args))),
    }));
    ev.borrow_mut().set(name, method);
}

/// Give `ev` the `Event` methods (they report through `ev`'s properties).
fn event_methods(ev: &Object) {
    event_method(ev, "preventDefault", |ev, _args| {
        if flag(ev, "cancelable") && !flag(ev, PASSIVE) {
            set_prop(ev, "defaultPrevented", Value::Bool(true));
        }
        Value::Undefined
    });
    event_method(ev, "stopPropagation", |ev, _args| {
        set_prop(ev, "cancelBubble", Value::Bool(true));
        Value::Undefined
    });
    event_method(ev, "stopImmediatePropagation", |ev, _args| {
        set_prop(ev, "cancelBubble", Value::Bool(true));
        set_prop(ev, STOP_NOW, Value::Bool(true));
        Value::Undefined
    });
    event_method(ev, "getModifierState", |ev, args| {
        let wanted = args.first().map(|v| v.str_value()).unwrap_or_default();
        let field = match wanted.to_ascii_lowercase().as_str() {
            "shift" => "shiftKey",
            "control" => "ctrlKey",
            "alt" => "altKey",
            "meta" => "metaKey",
            _ => return Value::Bool(false),
        };
        Value::Bool(flag(ev, field))
    });
    event_method(ev, "initEvent", |ev, args| {
        set_prop(ev, "type", text(arg_str(args, 0)));
        let flag = |i: usize| args.get(i).map(|v| v.truthy()).unwrap_or(false);
        set_prop(ev, "bubbles", Value::Bool(flag(1)));
        set_prop(ev, "cancelable", Value::Bool(flag(2)));
        Value::Undefined
    });
}

/// The JS value a path stop is seen as (`event.currentTarget`, `this`):
/// `document` is the document node itself.
fn target_value(js: &JsState, target: &EventTarget) -> Value {
    match target {
        EventTarget::Window => Value::Object(js.window_obj.clone()),
        EventTarget::Document => Value::DomNode(js.document_node()),
        EventTarget::Node(n) => Value::DomNode(n.clone()),
    }
}

/// Call `func` with the event: `(called, return value)`. A handler that
/// throws is reported and skipped: the other handlers still run.
pub(crate) fn call_handler(
    it: &mut Interp,
    ev: &Object,
    func: &Value,
    this: Value,
) -> (bool, Option<Value>) {
    let (f, this) = match func {
        Value::Function(_) | Value::Native(_) => (func.clone(), this),
        // an event-listener object: `handleEvent` runs with the object as `this`
        Value::Object(o) => {
            let h = prop(o, "handleEvent");
            match h {
                Value::Function(_) | Value::Native(_) => (h, Value::Object(o.clone())),
                _ => return (false, None),
            }
        }
        _ => return (false, None),
    };
    match it.call_value(&f, vec![Value::Object(ev.clone())], Some(this)) {
        Ok(v) => (true, Some(v)),
        Err(e) => {
            eprintln!("[js] event handler error: {e}");
            (true, None)
        }
    }
}

/// Compile the `on<kind>` attribute of `node` into a function of `event`,
/// reusing the previous compilation while the attribute is unchanged.
pub fn inline_handler(it: &mut Interp, js: &JsState, node: &NodeRef, kind: &str) -> Option<Value> {
    let source = uf_dom::attr(node, &format!("on{kind}"))?;
    let key = (node.borrow().id, kind.to_string());
    let cached = js
        .inline_cache
        .borrow()
        .get(&key)
        .filter(|(src, _)| *src == source)
        .map(|(_, f)| f.clone());
    if let Some(f) = cached {
        return Some(f);
    }
    // a trailing line comment must not swallow the closing brace
    let stmts = parse(&format!("(function (event) {{ {source}\n}})")).ok()?;
    let f = it.run(&stmts).ok()?;
    js.inline_cache
        .borrow_mut()
        .insert(key, (source, f.clone()));
    Some(f)
}

/// The handler `stop` carries as a property (`el.onclick = fn`) or an inline
/// attribute, and the `this` it runs with.
fn property_handler_of(
    it: &mut Interp,
    js: &JsState,
    kind: &str,
    stop: &EventTarget,
) -> (Value, Value) {
    match stop {
        EventTarget::Window => (
            prop(&js.window_obj, &format!("on{kind}")),
            target_value(js, stop),
        ),
        // the document's handlers are kept like an element's, by node id
        EventTarget::Document => node_property_handler(it, js, kind, &js.document_node()),
        EventTarget::Node(n) => node_property_handler(it, js, kind, n),
    }
}

/// The handler an element (or the document) carries as a property, and the
/// `this` it runs with.
fn node_property_handler(it: &mut Interp, js: &JsState, kind: &str, n: &NodeRef) -> (Value, Value) {
    let id = n.borrow().id;
    let stored = js
        .prop_handlers
        .borrow()
        .get(&(id, kind.to_string()))
        .cloned();
    // registered, registered then cleared (Null), or else its attribute
    let func = stored.unwrap_or_else(|| inline_handler(it, js, n, kind).unwrap_or(Value::Null));
    (func, Value::DomNode(n.clone()))
}

/// Invoke the listeners of `stop` for this event; whether any ran.
/// `capturing` is `Some(true)` in the capture phase, `Some(false)` while
/// bubbling and `None` at the target (where both kinds run, in order).
fn run_stop(
    it: &mut Interp,
    js: &JsState,
    ev: &Object,
    kind: &str,
    stop: &EventTarget,
    capturing: Option<bool>,
) -> bool {
    let key = (stop.key(), kind.to_string());
    // a snapshot: handlers may add or remove listeners while this runs
    let snapshot: Vec<Listener> = js.listeners.borrow().get(&key).cloned().unwrap_or_default();
    let mut ran = false;
    for listener in snapshot {
        if listener.gone.get() || capturing.is_some_and(|c| c != listener.capture) {
            continue;
        }
        if listener.once {
            // removed before it runs, so that it may register itself again
            listener.gone.set(true);
            if let Some(list) = js.listeners.borrow_mut().get_mut(&key) {
                list.retain(|l| !l.gone.get());
            }
        }
        set_prop(ev, PASSIVE, Value::Bool(listener.passive));
        let (called, _) = call_handler(it, ev, &listener.func, target_value(js, stop));
        set_prop(ev, PASSIVE, Value::Bool(false));
        ran |= called;
        // `stopImmediatePropagation` ends this target's listeners too;
        // `stopPropagation` only ends the dispatch, between two targets
        if flag(ev, STOP_NOW) {
            return ran;
        }
    }
    // `onclick`-style handlers take part in the target and bubble phases only
    if capturing.is_none_or(|c| !c) {
        let (func, this) = property_handler_of(it, js, kind, stop);
        let (called, ret) = call_handler(it, ev, &func, this);
        if called {
            ran = true;
            // a property handler returning false cancels the default action
            if matches!(ret, Some(Value::Bool(false))) && flag(ev, "cancelable") {
                set_prop(ev, "defaultPrevented", Value::Bool(true));
            }
        }
    }
    ran
}

/// Dispatch the prepared event object `ev` through `target`'s path.
fn dispatch_object(
    it: &mut Interp,
    js: &JsState,
    ev: &Object,
    target: &EventTarget,
    bubbles: bool,
    cancelable: bool,
) -> Outcome {
    let kind = match prop(ev, "type") {
        Value::Str(s) => s,
        _ => String::new(),
    };
    let path = event_path(target);
    {
        let mut props = ev.borrow_mut();
        props.set("target", target_value(js, target));
        props.set("srcElement", target_value(js, target));
        props.set("currentTarget", Value::Null);
        props.set("eventPhase", Value::Num(0.0));
        props.set("bubbles", Value::Bool(bubbles));
        props.set("cancelable", Value::Bool(cancelable));
        props.set("defaultPrevented", Value::Bool(false));
        props.set("cancelBubble", Value::Bool(false));
        props.set(STOP_NOW, Value::Bool(false));
        props.set(PASSIVE, Value::Bool(false));
    }
    // browsers expose the event being dispatched as `window.event`
    it.global.declare("event", Value::Object(ev.clone()));
    js.window_obj
        .borrow_mut()
        .set("event", Value::Object(ev.clone()));
    let mut outcome = Outcome::default();
    for (idx, phase) in event_phases(path.len(), bubbles) {
        {
            let mut props = ev.borrow_mut();
            props.set("currentTarget", target_value(js, &path[idx]));
            props.set("eventPhase", Value::Num(f64::from(phase)));
        }
        let capturing = match phase {
            1 => Some(true),
            3 => Some(false),
            _ => None,
        };
        outcome.ran |= run_stop(it, js, ev, &kind, &path[idx], capturing);
        if flag(ev, STOP_NOW) || flag(ev, "cancelBubble") {
            break;
        }
    }
    {
        let mut props = ev.borrow_mut();
        props.set("currentTarget", Value::Null);
        props.set("eventPhase", Value::Num(0.0));
    }
    outcome.prevented = flag(ev, "defaultPrevented");
    outcome
}

/// Build the event object of `init` and dispatch it.
fn dispatch_init(it: &mut Interp, js: &JsState, init: &EventInit) -> Outcome {
    let ev = Object::default();
    {
        let mut props = ev.borrow_mut();
        props.set("type", text(init.kind.clone()));
        props.set("isTrusted", Value::Bool(init.trusted));
        props.set("relatedTarget", Value::Null);
        props.set("detail", Value::Num(0.0));
        props.set("timeStamp", Value::Num(js.now_ms()));
        for (name, value) in &init.data {
            props.set(name, value.clone());
        }
    }
    event_methods(&ev);
    dispatch_object(it, js, &ev, &init.target, init.bubbles, init.cancelable)
}

/// `dispatchEvent(ev)` on `target`: what it returns (`!defaultPrevented`).
fn dispatch_given(it: &mut Interp, js: &JsState, ev: &Object, target: &EventTarget) -> Value {
    let (bubbles, cancelable) = (flag(ev, "bubbles"), flag(ev, "cancelable"));
    event_methods(ev);
    set_prop(ev, "isTrusted", Value::Bool(false));
    let out = dispatch_object(it, js, ev, target, bubbles, cancelable);
    js.repaint.set(true);
    js.dirty.set(true);
    Value::Bool(!out.prevented)
}

/// An event the page fires at itself from inside a script (`el.click()`): the
/// interpreter is already borrowed by the caller, so it is passed in.
fn dispatch_nested(it: &mut Interp, js: &JsState, init: &EventInit) -> Outcome {
    let out = dispatch_init(it, js, init);
    js.repaint.set(true);
    js.dirty.set(true);
    out
}

// ---------------------------------------------------------------- focus

/// Whether an element is disabled (form controls and their options).
fn is_disabled(node: &NodeRef) -> bool {
    if uf_dom::attr(node, "disabled").is_some() {
        return true;
    }
    matches!(uf_dom::tag_name(node).as_str(), "option" | "optgroup")
        && parent_of(node).is_some_and(|p| is_disabled(&p))
}

/// Whether `node` can take the keyboard focus programmatically.
pub fn is_focusable(node: &NodeRef) -> bool {
    if !uf_dom::is_element(node) || is_disabled(node) || uf_dom::attr(node, "hidden").is_some() {
        return false;
    }
    match uf_dom::tag_name(node).as_str() {
        "a" | "area" => uf_dom::attr(node, "href").is_some(),
        "button" | "input" | "select" | "textarea" | "iframe" => true,
        _ => {
            uf_dom::attr(node, "tabindex").is_some()
                || uf_dom::attr(node, "contenteditable").is_some_and(|v| v != "false")
        }
    }
}

/// Whether `node` is on the Tab sequence: focusable, and not `tabindex="-1"`.
/// Positive `tabindex` values do not reorder it.
pub fn in_tab_order(node: &NodeRef) -> bool {
    is_focusable(node)
        && uf_dom::attr(node, "tabindex")
            .map(|v| v.trim() != "-1")
            .unwrap_or(true)
}

/// The elements Tab visits, in document order.
pub fn tab_order(root: &NodeRef) -> Vec<NodeRef> {
    uf_dom::walk(root)
        .into_iter()
        .filter(in_tab_order)
        .collect()
}

/// Whether a focused element consumes typed keys the way a text field does.
pub fn is_text_control(node: &NodeRef) -> bool {
    match uf_dom::tag_name(node).as_str() {
        "textarea" | "select" => true,
        "input" => !matches!(
            uf_dom::attr(node, "type").unwrap_or_default().as_str(),
            "button" | "checkbox" | "radio" | "submit" | "reset" | "hidden" | "file" | "range"
        ),
        other => {
            !other.is_empty() && uf_dom::attr(node, "contenteditable").is_some_and(|v| v != "false")
        }
    }
}

/// The element Enter activates when `node` has the focus: itself when it is
/// a link, a button or a submit control, otherwise nothing.
pub fn activation_target(node: &NodeRef) -> Option<NodeRef> {
    let activatable = match uf_dom::tag_name(node).as_str() {
        "a" => uf_dom::attr(node, "href").is_some(),
        "button" => true,
        "input" => matches!(
            uf_dom::attr(node, "type").unwrap_or_default().as_str(),
            "submit" | "button" | "reset"
        ),
        _ => false,
    };
    activatable.then(|| node.clone())
}

/// The element a click gives the focus to: the nearest focusable element at
/// or above `target`, so that `<a><span>text</span></a>` focuses the link.
pub fn focusable_ancestor(node: &NodeRef) -> Option<NodeRef> {
    let mut cur = Some(node.clone());
    while let Some(n) = cur {
        if is_focusable(&n) {
            return Some(n);
        }
        cur = parent_of(&n);
    }
    None
}

/// Move the keyboard focus to `target` (or away from every element); the
/// `blur`/`focusout` and `focus`/`focusin` events fire inside.
fn change_focus(it: &mut Interp, js: &JsState, target: Option<&NodeRef>) {
    let old = js.focus.borrow().to_owned();
    if same_node(old.as_ref(), target) {
        return;
    }
    *js.focus.borrow_mut() = target.cloned();
    js.repaint.set(true);
    if let Some(from) = &old {
        dispatch_init(
            it,
            js,
            &EventInit::new("blur", EventTarget::Node(from.clone())),
        );
        dispatch_init(
            it,
            js,
            &EventInit::new("focusout", EventTarget::Node(from.clone())),
        );
    }
    if let Some(to) = target {
        dispatch_init(
            it,
            js,
            &EventInit::new("focus", EventTarget::Node(to.clone())),
        );
        dispatch_init(
            it,
            js,
            &EventInit::new("focusin", EventTarget::Node(to.clone())),
        );
    }
}

// ---------------------------------------------------------------- state

/// `html`, `head` and `body` of a document, located once per document.
#[derive(Clone)]
struct DocParts {
    /// the document node itself: what scripts see as `document`
    node: NodeRef,
    html: Option<NodeRef>,
    head: Option<NodeRef>,
    body: Option<NodeRef>,
}

/// A façade that looks like an object to scripts but is read live from its element.
#[derive(Clone)]
pub(crate) enum Proxy {
    ClassList(NodeRef),
    DataSet(NodeRef),
    /// an XMLHttpRequest, a WebSocket, or the local (`false`) or session (`true`) storage, by id in `Net`
    Xhr(u64),
    Socket(u64),
    Storage(bool),
    /// a canvas 2D context, for the canvas element's node id
    Context(NodeRef),
}

pub struct JsState {
    pub interp: RefCell<Interp>,
    /// the browser this engine is bound to (facade refresh + navigation)
    pub(crate) browser: BrowserRef,
    /// listeners by (target, event type), in registration order
    pub listeners: RefCell<HashMap<(TargetKey, String), Vec<Listener>>>,
    /// `el.onclick = fn` handlers by (element or document, event type); Null = cleared
    pub prop_handlers: RefCell<HashMap<(NodeId, String), Value>>,
    /// event types a handler was registered for since the document loaded
    known_types: RefCell<HashSet<String>>,
    /// compiled inline `on*` attributes by (element, event type)
    inline_cache: RefCell<HashMap<(NodeId, String), (String, Value)>>,
    /// the `window` object scripts see
    pub(crate) window_obj: Object,
    /// stands in for `document` until a page is loaded
    no_document: NodeRef,
    doc_parts: RefCell<Option<DocParts>>,
    pub(crate) proxies: RefCell<HashMap<NodeId, Proxy>>,
    classlist_of: RefCell<HashMap<NodeId, NodeRef>>,
    dataset_of: RefCell<HashMap<NodeId, NodeRef>>,
    /// what the page's canvas contexts keep (their façades, the page's gradients)
    pub(crate) canvas: crate::canvas::Canvases,
    /// what the page's script-loaded images keep (the elements waiting on
    /// one, the events to fire)
    pub(crate) images: crate::images::Images,
    /// what the page's scripts use the network for
    pub(crate) net: crate::net::Net,
    /// `history.state`, by history entry: what `pushState` and
    /// `replaceState` were given for it (kept across documents, as a
    /// browser's session history is)
    pub(crate) history_states: RefCell<HashMap<usize, Value>>,
    /// what `postMessage` queued, each to reach the page on a turn of its own
    pub(crate) messages: RefCell<std::collections::VecDeque<(Value, String)>>,
    /// the focused element
    pub focus: RefCell<Option<NodeRef>>,
    /// depth of nested JS turns (an event fired by a handler)
    nesting: Cell<u32>,
    time_origin: Cell<Option<Instant>>,
    ready_state: Cell<ReadyState>,
    pub timers: RefCell<Vec<Timer>>,
    pub next_timer_id: Cell<u64>,
    /// a script changed the DOM or the styles: lay the page out again
    pub dirty: Cell<bool>,
    /// layouts a script forced this turn by measuring a page it had just changed
    forced_layouts: Cell<u32>,
    /// something moved without the DOM changing (a scroll, a focus change): repaint only
    pub repaint: Cell<bool>,
    /// the last dispatch cancelled its default action
    pub prevent_default: Cell<bool>,
}

impl JsState {
    pub fn new(browser: &BrowserRef) -> JsRef {
        let mut interp = Interp::new();
        uf_js::install_builtins(&mut interp);
        let js: JsRef = Rc::new(RefCell::new(JsState {
            interp: RefCell::new(interp),
            browser: browser.clone(),
            listeners: RefCell::new(HashMap::new()),
            prop_handlers: RefCell::new(HashMap::new()),
            known_types: RefCell::new(HashSet::new()),
            inline_cache: RefCell::new(HashMap::new()),
            window_obj: Object::default(),
            no_document: Node::new(NodeKind::Document),
            doc_parts: RefCell::new(None),
            proxies: RefCell::new(HashMap::new()),
            classlist_of: RefCell::new(HashMap::new()),
            dataset_of: RefCell::new(HashMap::new()),
            canvas: crate::canvas::Canvases::default(),
            net: crate::net::Net::new(&browser.borrow()),
            images: crate::images::Images::default(),
            history_states: RefCell::new(HashMap::new()),
            messages: RefCell::new(std::collections::VecDeque::new()),
            focus: RefCell::new(None),
            nesting: Cell::new(0),
            time_origin: Cell::new(None),
            ready_state: Cell::new(ReadyState::Loading),
            timers: RefCell::new(Vec::new()),
            next_timer_id: Cell::new(1),
            forced_layouts: Cell::new(0),
            dirty: Cell::new(false),
            repaint: Cell::new(false),
            prevent_default: Cell::new(false),
        }));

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

        install_globals(&js, browser);
        js
    }

    /// Milliseconds since the page's time origin.
    pub fn now_ms(&self) -> f64 {
        let origin = self.time_origin.get().unwrap_or_else(|| {
            let now = Instant::now();
            self.time_origin.set(Some(now));
            now
        });
        origin.elapsed().as_secs_f64() * 1000.0
    }

    /// The document's URL, or nothing when there is no document.
    pub(crate) fn page_url(&self) -> String {
        self.browser
            .borrow()
            .doc
            .as_ref()
            .map(|d| d.url.clone())
            .unwrap_or_default()
    }

    /// The origin the page introduces itself with: `scheme://host[:port]`,
    /// or `null` for a page that has none.
    pub(crate) fn page_origin(&self) -> String {
        url::Url::parse(&self.page_url())
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|| "null".to_string())
    }

    /// Hand the page everything threads reported for it since the last
    /// time (there is no event loop to do it). Whether anything came.
    #[cfg(test)]
    pub fn deliver_pending(&self) -> bool {
        let pending = self.net.sink.take();
        if pending.is_empty() {
            return false;
        }
        for message in pending {
            crate::net::deliver(self, message);
        }
        true
    }
    /// Run one top-level JS turn (a script, a timer, an event) on a fresh
    /// fuel budget, then apply what it changed. A turn nested in another (an
    /// event a handler fired) shares the outer budget.
    pub(crate) fn turn<R>(&self, f: impl FnOnce(&JsState, &mut Interp) -> R) -> R {
        let top = self.nesting.get() == 0;
        self.nesting.set(self.nesting.get() + 1);
        let out = {
            let mut it = self.interp.borrow_mut();
            if top {
                it.set_fuel(Some(SCRIPT_FUEL));
                self.forced_layouts.set(0);
            }
            f(self, &mut it)
        };
        self.nesting.set(self.nesting.get() - 1);
        if top {
            self.sync_page_changes();
            // an image that was on hand when its source was set tells its
            // element now that the script has let go
            crate::images::fire_due(self);
        }
        out
    }

    /// Run `f` with the interpreter from inside a running turn (a native that
    /// fires an event): no fresh budget, no page sync afterwards.
    fn nested<R>(&self, f: impl FnOnce(&mut Interp, &JsState) -> R) -> R {
        let mut it = self.interp.borrow_mut();
        f(&mut it, self)
    }

    fn run_code(&self, it: &mut Interp, code: &str) -> Result<Value, String> {
        let stmts = parse(code)?;
        it.run(&stmts)
    }

    /// Run one script against the current page.
    pub fn run_script(&self, code: &str) -> Result<Value, String> {
        self.refresh_document();
        self.turn(|js, it| js.run_code(it, code))
    }

    /// Run a timer callback; animation frames receive the time in milliseconds.
    pub fn run_callback(&self, func: &Value, stamped: bool) -> Result<Value, String> {
        self.refresh_document();
        let args = stamped.then(|| Value::Num(self.now_ms()));
        self.turn(|_, it| it.call_value(func, args.into_iter().collect(), None))
    }

    /// Dispatch an event through the page; what the handlers did.
    pub fn dispatch(&self, init: EventInit) -> Outcome {
        self.refresh_document();
        let out = self.turn(|js, it| dispatch_init(it, js, &init));
        self.prevent_default.set(out.prevented);
        out
    }

    /// Run the document's scripts that are ready, in order; whether any ran.
    pub fn run_ready_scripts(&self) -> bool {
        let mut ran = false;
        loop {
            // bound before the body: the temporary borrow of `browser` must
            // not live through the script, which reads the browser itself
            let next = self.browser.borrow_mut().next_ready_script();
            let Some(code) = next else {
                break;
            };
            ran = true;
            // stderr only: a broken third-party script must not stop the rest
            if let Err(e) = self.run_script(&code) {
                eprintln!("[js] script error: {e}");
            }
        }
        ran
    }

    /// Fire the next load event of the current document when its time has
    /// come: `DOMContentLoaded` once its scripts ran, then `load` once its
    /// subresources settled. Whether one fired.
    pub fn advance_lifecycle(&self, state: &mut Lifecycle) -> bool {
        let (epoch, loaded) = {
            let b = self.browser.borrow();
            (b.doc_epoch, b.doc.is_some())
        };
        if !loaded {
            *state = Lifecycle::default();
            return false;
        }
        if state.epoch != Some(epoch) {
            *state = Lifecycle {
                epoch: Some(epoch),
                ready: ReadyState::Loading,
            };
        }
        let next = {
            let b = self.browser.borrow();
            match state.ready {
                ReadyState::Loading if b.scripts_done() => Some(ReadyState::Interactive),
                ReadyState::Interactive if b.subresources_settled() => Some(ReadyState::Complete),
                _ => None,
            }
        };
        let Some(next) = next else {
            return false;
        };
        state.ready = next;
        self.set_ready_state(next);
        let init = if next == ReadyState::Interactive {
            EventInit::new("DOMContentLoaded", EventTarget::Document)
        } else {
            EventInit::new("load", EventTarget::Window)
        };
        self.dispatch(init);
        true
    }

    /// Drop everything a previous document left behind (timers, listeners,
    /// focus) so it cannot act on the newly loaded page.
    pub fn reset_for_navigation(&self) {
        self.timers.borrow_mut().clear();
        self.listeners.borrow_mut().clear();
        self.prop_handlers.borrow_mut().clear();
        self.known_types.borrow_mut().clear();
        self.inline_cache.borrow_mut().clear();
        self.proxies.borrow_mut().clear();
        self.classlist_of.borrow_mut().clear();
        self.dataset_of.borrow_mut().clear();
        self.canvas.reset();
        self.doc_parts.borrow_mut().take();
        self.images.reset();
        self.focus.borrow_mut().take();
        self.time_origin.set(None);
        self.ready_state.set(ReadyState::Loading);
        self.nesting.set(0);
        self.dirty.set(false);
        self.forced_layouts.set(0);
        self.repaint.set(false);
        self.prevent_default.set(false);
        crate::net::reset(self);
        // what the old page queued never reaches the new one
        self.messages.borrow_mut().clear();
    }

    /// Let go of the browser and of this state itself: the DOM hooks the
    /// interpreter holds close over both. Tests call it so that a page and
    /// its engine free each other.
    #[cfg(test)]
    pub fn detach(&self) {
        self.interp.borrow_mut().set_dom_hooks(
            Rc::new(|_it, _obj, key| Err(format!("DOM access unavailable: {key}"))),
            Rc::new(|_it, _obj, key, _v| Err(format!("DOM write unavailable: {key}"))),
        );
    }

    fn set_ready_state(&self, ready: ReadyState) {
        self.ready_state.set(ready);
    }

    /// Apply what a script changed of `location`: a `location.href = ...`, or
    /// a change to one of its parts (they are plain values, so the change is
    /// read off them once the script returns). A navigation is asked for,
    /// and the browser performs it after the turn; a change of the fragment
    /// alone stays within the page, as in a browser: an entry of its own in
    /// the history, and a scroll to the anchor.
    fn sync_page_changes(&self) {
        let Value::Object(location) = prop(&self.window_obj, "location") else {
            return;
        };
        let current = self.page_url();
        let part = |name: &str| match location.borrow().get(name) {
            Value::Str(s) => s,
            _ => String::new(),
        };
        let href = part("href");
        // relative hrefs resolve against the document URL
        let target = if href != current {
            uf_net::resolve(&current, &href)
        } else {
            let Ok(mut url) = url::Url::parse(&current) else {
                return;
            };
            let was = url.clone();
            let (scheme, host, port, path, search, hash) = (
                part("protocol"),
                part("hostname"),
                part("port"),
                part("pathname"),
                part("search"),
                part("hash"),
            );
            let _ = url.set_scheme(scheme.trim_end_matches(':'));
            if !host.is_empty() {
                let _ = url.set_host(Some(host.as_str()));
            }
            let port = if port.is_empty() {
                None
            } else {
                port.parse::<u16>().ok()
            };
            if port != url.port() {
                let _ = url.set_port(port);
            }
            url.set_path(&path);
            // an empty part means there is no query, no fragment
            fn piece(s: &str, mark: char) -> Option<&str> {
                let s = s.trim_start_matches(mark);
                (!s.is_empty()).then_some(s)
            }
            let (query, fragment) = (piece(&search, '?'), piece(&hash, '#'));
            if query != url.query() {
                url.set_query(query);
            }
            if fragment != url.fragment() {
                url.set_fragment(fragment);
            }
            if url == was {
                return;
            }
            // the same page, another place in it
            let mut without = url.clone();
            without.set_fragment(None);
            let was_without = was.as_str().split('#').next().unwrap_or("");
            if without.as_str() == was_without {
                let mut browser = self.browser.borrow_mut();
                if browser.push_history(url.as_str()) && fragment.is_some() {
                    browser.scroll_to_fragment(fragment.unwrap_or_default());
                }
                return;
            }
            Some(url.to_string())
        };
        if let Some(target) = target {
            if target != current {
                self.browser.borrow_mut().js_navigate = Some(target);
            }
        }
    }

    /// `html`, `head` and `body` of the current document. A new document
    /// also has its inline `on*` handlers noted.
    fn doc_parts(&self) -> Option<DocParts> {
        let (root, dom) = {
            let b = self.browser.borrow();
            let doc = b.doc.as_ref()?;
            let root = doc.dom.borrow().id;
            (root, doc.dom.clone())
        };
        let cached = self
            .doc_parts
            .borrow()
            .to_owned()
            .filter(|p| p.node.borrow().id == root);
        let Some(parts) = cached else {
            for node in uf_dom::walk(&dom) {
                self.note_inline(&node);
            }
            let parts = DocParts {
                node: dom.clone(),
                html: uf_dom::find_by_tag(&dom, "html"),
                head: uf_dom::find_by_tag(&dom, "head"),
                body: uf_dom::find_by_tag(&dom, "body"),
            };
            *self.doc_parts.borrow_mut() = Some(parts.clone());
            return Some(parts);
        };
        Some(parts)
    }

    /// The node scripts know as `document`: an empty one until a page is loaded.
    pub(crate) fn document_node(&self) -> NodeRef {
        match self.doc_parts() {
            Some(parts) => parts.node,
            None => self.no_document.clone(),
        }
    }

    /// The `document.body` of the current page.
    pub fn body(&self) -> Option<NodeRef> {
        self.doc_parts().and_then(|p| p.body)
    }

    fn note_type(&self, kind: &str) {
        self.known_types.borrow_mut().insert(kind.to_string());
    }

    fn note_inline(&self, node: &NodeRef) {
        for kind in inline_kinds(node) {
            self.note_type(&kind);
        }
    }

    /// Whether the page registered any handler for events of type `kind`, so
    /// the shell can skip building high-frequency events nobody asked for.
    pub fn wants_event(&self, kind: &str) -> bool {
        if self.known_types.borrow().contains(kind) {
            return true;
        }
        if matches!(
            prop(&self.window_obj, &format!("on{kind}")),
            Value::Function(_) | Value::Native(_)
        ) {
            return true;
        }
        let key = (self.document_node().borrow().id, kind.to_string());
        matches!(
            self.prop_handlers.borrow().get(&key),
            Some(Value::Function(_) | Value::Native(_))
        )
    }

    /// Refresh the window facade (sizes, scroll, location) and bind
    /// `document` to the current document before page code runs.
    pub(crate) fn refresh_document(&self) {
        let document = self.doc_parts();
        let document = match &document {
            Some(parts) => Value::DomNode(parts.node.clone()),
            None => Value::DomNode(self.no_document.clone()),
        };
        {
            let interp = self.interp.borrow();
            interp.global.declare("document", document.clone());
        }
        let (url, width, height, scale, scroll_y) = {
            let b = self.browser.borrow();
            let (w, h) = b.css_viewport();
            (
                b.doc.as_ref().map(|d| d.url.clone()).unwrap_or_default(),
                w,
                h,
                b.css_scale(),
                f64::from(b.scroll_css()),
            )
        };
        {
            let mut w = self.window_obj.borrow_mut();
            w.set("document", document);
            w.set("innerWidth", Value::Num(f64::from(width)));
            w.set("innerHeight", Value::Num(f64::from(height)));
            w.set("outerWidth", Value::Num(f64::from(width)));
            w.set("outerHeight", Value::Num(f64::from(height)));
            w.set("devicePixelRatio", Value::Num(f64::from(scale)));
            w.set("scrollY", Value::Num(scroll_y));
            w.set("pageYOffset", Value::Num(scroll_y));
            w.set("scrollX", Value::Num(0.0));
            w.set("pageXOffset", Value::Num(0.0));
        }
        // `location` and `history` as they stand for this turn
        crate::web::refresh_location(self, &url);
        crate::web::publish_history(self);
    }

    // ---- focus

    /// The focused element while it is still in the document.
    pub fn focused(&self) -> Option<NodeRef> {
        self.focus.borrow().to_owned().filter(is_connected)
    }

    /// `document.activeElement`: the focused element, else `body`.
    pub fn active_element(&self) -> Option<NodeRef> {
        self.focused().or_else(|| self.body())
    }

    /// Where keyboard events go: the focused element, else `body`, else the document.
    pub fn key_target(&self) -> EventTarget {
        match self.active_element() {
            Some(n) => EventTarget::Node(n),
            None => EventTarget::Document,
        }
    }

    /// Whether the focused element reads typed keys the way a text field does.
    pub fn text_control_focused(&self) -> bool {
        self.focused().is_some_and(|n| is_text_control(&n))
    }

    /// Tab (`backward` = Shift+Tab): move the focus to the next focusable
    /// element in document order; whether it moved.
    pub fn focus_next(&self, backward: bool) -> bool {
        let order = {
            let b = self.browser.borrow();
            b.doc
                .as_ref()
                .map(|d| tab_order(&d.dom))
                .unwrap_or_default()
        };
        if order.is_empty() {
            return false;
        }
        let current = self.focus.borrow().to_owned();
        let at = current
            .as_ref()
            .and_then(|c| order.iter().position(|n| same_node(Some(n), Some(c))));
        let next = match (at, backward) {
            (Some(i), false) => (i + 1) % order.len(),
            (Some(i), true) => (i + order.len() - 1) % order.len(),
            (None, false) => 0,
            (None, true) => order.len() - 1,
        };
        let target = order[next].clone();
        if same_node(current.as_ref(), Some(&target)) {
            return false;
        }
        self.nested(|it, js| change_focus(it, js, Some(&target)));
        true
    }

    /// A click on `target` gives the focus to the nearest focusable element
    /// at or above it, or takes it from every element when there is none.
    pub fn focus_from_click(&self, target: &NodeRef) {
        let to = focusable_ancestor(target);
        let current = self.focus.borrow().to_owned();
        if same_node(current.as_ref(), to.as_ref()) {
            return;
        }
        self.nested(|it, js| change_focus(it, js, to.as_ref()));
    }

    /// `el.click()`: a click event at `node`.
    pub fn click(&self, node: &NodeRef) -> Outcome {
        let pointer = PointerAttrs {
            button: 0.0,
            ..PointerAttrs::default()
        };
        self.dispatch(EventInit::pointer(
            "click",
            EventTarget::element(node),
            &pointer,
        ))
    }

    // ---- proxies

    fn proxy_of(&self, node: &NodeRef) -> Option<Proxy> {
        let id = node.borrow().id;
        self.proxies.borrow().get(&id).cloned()
    }

    /// Whether `node` is a `classList`/`dataset` façade rather than a DOM node.
    fn is_proxy(&self, node: &NodeRef) -> bool {
        let id = node.borrow().id;
        self.proxies.borrow().contains_key(&id)
    }

    // ---- timers

    /// Interior-mutable variants usable while the interpreter is running.
    pub fn set_timer(
        &self,
        func: Value,
        delay_ms: f64,
        interval: Option<f64>,
        stamped: bool,
    ) -> u64 {
        let id = self.next_timer_id.get();
        self.next_timer_id.set(id + 1);
        self.timers.borrow_mut().push(Timer {
            id,
            due: std::time::Instant::now()
                + std::time::Duration::from_millis(delay_ms.max(0.0) as u64),
            interval_ms: interval,
            func,
            stamped,
        });
        id
    }

    pub fn cancel_timer(&self, id: f64) {
        self.timers.borrow_mut().retain(|t| t.id as f64 != id);
    }

    pub fn next_due(&self) -> Option<std::time::Instant> {
        self.timers.borrow().iter().map(|t| t.due).min()
    }

    /// Pop all due timers (the caller runs their functions).
    pub fn take_due(&self) -> Vec<Due> {
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for t in self.timers.borrow_mut().drain(..) {
            if t.due <= now {
                due.push(Due {
                    id: t.id,
                    func: t.func,
                    interval_ms: t.interval_ms,
                    stamped: t.stamped,
                });
            } else {
                keep.push(t);
            }
        }
        *self.timers.borrow_mut() = keep;
        due
    }

    /// Put a fired interval back for its next tick, under the same id: a
    /// `clearInterval` with that id still stops it.
    pub fn rearm(&self, timer: &Due) {
        let Some(ms) = timer.interval_ms else {
            return;
        };
        self.timers.borrow_mut().push(Timer {
            id: timer.id,
            due: std::time::Instant::now() + std::time::Duration::from_millis(ms.max(0.0) as u64),
            interval_ms: Some(ms),
            func: timer.func.clone(),
            stamped: timer.stamped,
        });
    }
}

// ---------------------------------------------------------------- tree

/// The parent of `node`, if it still exists.
pub fn parent_of(node: &NodeRef) -> Option<NodeRef> {
    node.borrow().parent.as_ref().and_then(|w| w.upgrade())
}

/// The parent of `node` when it is an element.
pub fn parent_element(node: &NodeRef) -> Option<NodeRef> {
    parent_of(node).filter(uf_dom::is_element)
}

/// Whether two optional nodes are the same node (two absent ones are).
pub fn same_node(a: Option<&NodeRef>, b: Option<&NodeRef>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Whether `node` is in a document.
pub fn is_connected(node: &NodeRef) -> bool {
    let mut cur = Some(node.clone());
    while let Some(c) = cur {
        if matches!(c.borrow().kind, NodeKind::Document) {
            return true;
        }
        cur = parent_of(&c);
    }
    false
}

/// Whether `node` is `of` itself or lies below it.
pub fn contains_node(of: &NodeRef, node: &NodeRef) -> bool {
    let mut cur = Some(node.clone());
    while let Some(c) = cur {
        if Rc::ptr_eq(&c, of) {
            return true;
        }
        cur = parent_of(&c);
    }
    false
}

/// Which neighbor of a node is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Neighbor {
    FirstChild,
    LastChild,
    NextSibling,
    PreviousSibling,
    FirstElement,
    LastElement,
    NextElement,
    PreviousElement,
}

/// The node next to `node`: one of its children, or a sibling.
pub fn neighbor(node: &NodeRef, which: Neighbor) -> Option<NodeRef> {
    use Neighbor::*;
    let (parent, elements) = match which {
        FirstChild | LastChild => (node.clone(), false),
        FirstElement | LastElement => (node.clone(), true),
        NextSibling | PreviousSibling => (parent_of(node)?, false),
        NextElement | PreviousElement => (parent_of(node)?, true),
    };
    let kids: Vec<NodeRef> = parent
        .borrow()
        .children
        .iter()
        .filter(|c| !elements || uf_dom::is_element(c))
        .cloned()
        .collect();
    match which {
        FirstChild | FirstElement => kids.into_iter().next(),
        LastChild | LastElement => kids.into_iter().last(),
        NextSibling | NextElement => {
            let i = kids.iter().position(|c| Rc::ptr_eq(c, node))?;
            kids.get(i + 1).cloned()
        }
        PreviousSibling | PreviousElement => {
            let i = kids.iter().position(|c| Rc::ptr_eq(c, node))?;
            i.checked_sub(1).and_then(|i| kids.get(i)).cloned()
        }
    }
}

/// The index of `child` among `parent`'s children.
pub fn child_index(parent: &NodeRef, child: &NodeRef) -> Option<usize> {
    parent
        .borrow()
        .children
        .iter()
        .position(|c| Rc::ptr_eq(c, child))
}

/// The event types of the inline `on*` attributes of `node`. An `on` prefix
/// only counts with an event name after it (`one="..."` is no handler).
pub fn inline_kinds(node: &NodeRef) -> Vec<String> {
    match uf_dom::element_data(node) {
        Some(e) => e
            .attributes
            .iter()
            .filter_map(|(k, _)| {
                k.strip_prefix("on")
                    .filter(|k| k.len() >= 2 && k.chars().all(|c| c.is_ascii_lowercase()))
                    .map(str::to_string)
            })
            .collect(),
        None => Vec::new(),
    }
}

pub(crate) fn text(s: impl Into<String>) -> Value {
    Value::Str(s.into())
}

fn nodes(list: Vec<NodeRef>) -> Value {
    Value::Array(Array::new(list.into_iter().map(Value::DomNode).collect()))
}

fn node_or_null(node: &Option<NodeRef>) -> Value {
    node.clone().map(Value::DomNode).unwrap_or(Value::Null)
}

fn with_browser<R>(browser: &BrowserRef, f: impl FnOnce(&Browser) -> R) -> R {
    let b = browser.borrow();
    f(&b)
}

// ---------------------------------------------------------------- selectors

/// Split `text` on `sep`, ignoring separators inside quotes or brackets.
pub fn split_outside(text: &str, sep: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let (mut depth, mut quote) = (0usize, '\0');
    for c in text.chars() {
        if quote == '\0' && depth == 0 && c == sep {
            parts.push(std::mem::take(&mut current));
            continue;
        }
        match c {
            '"' | '\'' if quote == '\0' => quote = c,
            _ if quote != '\0' && c == quote => quote = '\0',
            _ if quote == '\0' && matches!(c, '(' | '[' | '{') => depth += 1,
            _ if quote == '\0' && matches!(c, ')' | ']' | '}') => depth = depth.saturating_sub(1),
            _ => {}
        }
        current.push(c);
    }
    parts.push(current);
    parts
}

/// A selector list, or the error `querySelector` throws for it.
pub fn parse_selector_list(list: &str) -> Result<Vec<Selector>, String> {
    let mut selectors = Vec::new();
    for part in split_outside(list, ',') {
        match uf_css::parse_selector(part.trim()) {
            Some(s) => selectors.push(s),
            None => {
                return Err(format!(
                    "Failed to execute 'querySelector': '{list}' is not a valid selector."
                ))
            }
        }
    }
    Ok(selectors)
}

/// Whether `node` is an element matching one of `selectors`.
pub fn selector_matches(node: &NodeRef, selectors: &[Selector]) -> bool {
    uf_dom::is_element(node) && selectors.iter().any(|s| s.matches_node(node))
}

/// Every element below `root`, in document order, that matches `selector`.
pub fn query_all(root: &NodeRef, selector: &str) -> Result<Vec<NodeRef>, String> {
    let selectors = parse_selector_list(selector)?;
    Ok(uf_dom::walk(root)
        .into_iter()
        .skip(1)
        .filter(|n| selector_matches(n, &selectors))
        .collect())
}

/// The first element below `root` that matches `selector`.
pub fn query_one(root: &NodeRef, selector: &str) -> Result<Option<NodeRef>, String> {
    Ok(query_all(root, selector)?.into_iter().next())
}

/// The nearest element at or above `node` matching `selectors`.
pub fn closest(node: &NodeRef, selectors: &[Selector]) -> Option<NodeRef> {
    if selector_matches(node, selectors) {
        return Some(node.clone());
    }
    uf_dom::ancestors(node).find(|a| selector_matches(a, selectors))
}

/// Elements below `root` with the tag name `tag` (`*`: every element).
pub fn by_tag_name(root: &NodeRef, tag: &str) -> Vec<NodeRef> {
    let tag = tag.to_ascii_lowercase();
    let any = tag == "*";
    uf_dom::walk(root)
        .into_iter()
        .skip(1)
        .filter(|n| uf_dom::element_data(n).is_some_and(|e| any || e.name == tag))
        .collect()
}

/// Elements below `root` carrying every one of the whitespace-separated `names`.
pub fn by_class_names(root: &NodeRef, names: &str) -> Vec<NodeRef> {
    let names = names.split_ascii_whitespace().collect::<Vec<_>>();
    uf_dom::walk(root)
        .into_iter()
        .skip(1)
        .filter(|n| uf_dom::element_data(n).is_some_and(|e| names.iter().all(|c| e.has_class(c))))
        .collect()
}

// ---------------------------------------------------------------- classList

/// The class tokens of a `class` attribute.
pub fn class_tokens(class: &str) -> Vec<String> {
    class.split_ascii_whitespace().map(str::to_string).collect()
}

/// A valid class-list token: non-empty and without whitespace.
pub fn is_class_token(token: &str) -> bool {
    !token.is_empty() && !token.chars().any(char::is_whitespace)
}

fn check_tokens(tokens: &[impl AsRef<str>]) -> Result<(), String> {
    for token in tokens {
        let token = token.as_ref();
        if !is_class_token(token) {
            return Err(format!(
                "InvalidCharacterError: The token provided ('{token}') contains HTML space \
                 characters, which are not valid in tokens."
            ));
        }
    }
    Ok(())
}

/// The `class` attribute after adding `tokens` (each once).
pub fn class_add(class: &str, tokens: &[impl AsRef<str>]) -> Result<String, String> {
    check_tokens(tokens)?;
    let mut list = class_tokens(class);
    for token in tokens.iter().map(AsRef::as_ref) {
        if !list.iter().any(|c| c == token) {
            list.push(token.to_string());
        }
    }
    Ok(list.join(" "))
}

/// The `class` attribute after removing `tokens`.
pub fn class_remove(class: &str, tokens: &[impl AsRef<str>]) -> Result<String, String> {
    check_tokens(tokens)?;
    let kept: Vec<String> = class_tokens(class)
        .into_iter()
        .filter(|c| !tokens.iter().any(|t| t.as_ref() == c.as_str()))
        .collect();
    Ok(kept.join(" "))
}

/// The `class` attribute after toggling `token` (or forcing it with `force`),
/// and whether the token is present afterwards.
pub fn class_toggle(
    class: &str,
    token: &str,
    force: Option<bool>,
) -> Result<(String, bool), String> {
    check_tokens(&[token])?;
    let present = class_tokens(class).iter().any(|c| c == token);
    let after = force.unwrap_or(!present);
    Ok(if after {
        (class_add(class, &[token])?, true)
    } else {
        (class_remove(class, &[token])?, false)
    })
}

/// Whether the `class` attribute carries `token`.
pub fn class_contains(class: &str, token: &str) -> bool {
    class_tokens(class).iter().any(|c| c == token)
}

// ---------------------------------------------------------------- dataset

/// A `dataset` member as its `data-*` attribute name (`firstName` → `data-first-name`).
pub fn dataset_attr(key: &str) -> Option<String> {
    let mut out = String::from("data-");
    for (i, c) in key.chars().enumerate() {
        match c {
            'a'..='z' | '0'..='9' => out.push(c),
            'A'..='Z' => {
                if i == 0 {
                    return None;
                }
                out.push('-');
                out.push(c.to_ascii_lowercase());
            }
            '-' if i > 0 => out.push('-'),
            _ => return None,
        }
    }
    Some(out)
}

/// A `data-*` attribute name as a `dataset` member (`data-first-name` to
/// `firstName`); what the other direction of the mapping comes to.
#[cfg(test)]
pub fn dataset_key(attr: &str) -> Option<String> {
    let rest = attr.strip_prefix("data-")?;
    if rest.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut upper_next = false;
    for c in rest.chars() {
        if c == '-' {
            upper_next = true;
            continue;
        }
        let c = if upper_next {
            upper_next = false;
            c.to_ascii_uppercase()
        } else {
            c
        };
        if !c.is_ascii_alphanumeric() {
            return None;
        }
        out.push(c);
    }
    Some(out)
}

// ---------------------------------------------------------------- inline style

/// One declaration of an inline `style` attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleDecl {
    pub name: String,
    pub value: String,
    pub important: bool,
}

/// Whether `name` can be a CSS property (`color`, `-webkit-transform`, `--x`):
/// letters, digits and hyphens, starting with a letter or a hyphen.
pub fn is_css_property_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some('-') => name.len() >= 2 && chars.all(|c| c == '-' || c.is_ascii_alphanumeric()),
        Some(c) if c.is_ascii_alphabetic() => chars.all(|c| c == '-' || c.is_ascii_alphanumeric()),
        _ => false,
    }
}

/// A declaration value without its `!important`, and whether it had one.
pub fn split_important(value: &str) -> (String, bool) {
    let trimmed = value.trim();
    match trimmed
        .len()
        .checked_sub("!important".len())
        .filter(|&at| trimmed[at..].eq_ignore_ascii_case("!important"))
    {
        Some(at) => (trimmed[..at].trim_end().to_string(), true),
        None => (trimmed.to_string(), false),
    }
}

/// Parse a style attribute into declarations; what is not a `name: value`
/// pair is dropped, as a browser drops it.
pub fn parse_inline_style(attr: &str) -> Vec<StyleDecl> {
    let mut out = Vec::new();
    for piece in split_outside(attr, ';') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let halves = split_outside(piece, ':');
        if halves.len() < 2 {
            continue;
        }
        let name = halves[0].trim().to_ascii_lowercase();
        let value = halves[1..].join(":");
        let (value, important) = split_important(&value);
        if !is_css_property_name(&name) || value.is_empty() {
            continue;
        }
        out.push(StyleDecl {
            name,
            value,
            important,
        });
    }
    out
}

/// The style attribute as `decls` serialize it (`color: red; margin: 0 !important;`).
pub fn serialize_inline_style(decls: &[StyleDecl]) -> String {
    decls
        .iter()
        .map(|d| {
            if d.important {
                format!("{}: {} !important;", d.name, d.value)
            } else {
                format!("{}: {};", d.name, d.value)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `(value, !important)` of the declaration `name` in a style attribute.
pub fn style_get_prop(attr: &str, name: &str) -> Option<(String, bool)> {
    let name = name.trim().to_ascii_lowercase();
    parse_inline_style(attr)
        .into_iter()
        .find(|d| d.name == name)
        .map(|d| (d.value, d.important))
}

/// The style attribute with `name` set to `value`: replaced where it stood,
/// else appended.
pub fn style_set_prop(attr: &str, name: &str, value: &str, important: bool) -> String {
    let name = name.trim().to_ascii_lowercase();
    let mut decls = parse_inline_style(attr);
    let decl = StyleDecl {
        name: name.clone(),
        value: value.trim().to_string(),
        important,
    };
    match decls.iter_mut().find(|d| d.name == name) {
        Some(slot) => *slot = decl,
        None => decls.push(decl),
    }
    serialize_inline_style(&decls)
}

/// The style attribute without `name`, and the declaration that was there.
pub fn style_remove_prop(attr: &str, name: &str) -> (String, Option<(String, bool)>) {
    let name = name.trim().to_ascii_lowercase();
    let removed = style_get_prop(attr, &name);
    let kept: Vec<StyleDecl> = parse_inline_style(attr)
        .into_iter()
        .filter(|d| d.name != name)
        .collect();
    (serialize_inline_style(&kept), removed)
}

/// The name of the `index`-th declaration of a style attribute, as `item()` reports it.
pub fn style_item(attr: &str, index: usize) -> Option<String> {
    parse_inline_style(attr).get(index).map(|d| d.name.clone())
}

// ---------------------------------------------------------------- case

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

/// `background-color` to `backgroundColor`; a vendor prefix keeps its capital
/// (`-webkit-transform` to `WebkitTransform`).
pub fn kebab_to_camel(kebab: &str) -> String {
    let mut out = String::with_capacity(kebab.len());
    let mut upper_next = false;
    for c in kebab.chars() {
        if c == '-' {
            upper_next = true;
        } else {
            out.push(if upper_next {
                c.to_ascii_uppercase()
            } else {
                c
            });
            upper_next = false;
        }
    }
    out
}

// ---------------------------------------------------------------- css text

/// A number the way `getComputedStyle` prints one: at most two decimals,
/// without trailing zeros.
pub fn format_number(v: f64) -> String {
    let rounded = (v * 100.0).round() / 100.0;
    if rounded == 0.0 {
        return "0".to_string();
    }
    format!("{rounded:.2}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

/// A length in CSS pixels, the way `getComputedStyle` prints it.
pub fn format_px(v: f32) -> String {
    format!("{}px", format_number(f64::from(v)))
}

/// `rgb(r, g, b)`, or `rgba(r, g, b, a)` for a see-through color.
pub fn format_color(c: Color) -> String {
    if c.a == 255 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else {
        format!(
            "rgba({}, {}, {}, {})",
            c.r,
            c.g,
            c.b,
            format_number(f64::from(c.a) / 255.0)
        )
    }
}

/// A length that may be a `calc()` sum, as `getComputedStyle` prints it:
/// `em` and `rem` resolve against `font` and `root`, the other units stay as
/// written (`calc(100% - 20px)`).
pub fn calc_css(c: &CalcLength, font: f32, root: f32) -> String {
    let terms = [
        (c.px + c.em * font + c.rem * root, "px"),
        (c.percent, "%"),
        (c.vw, "vw"),
        (c.vh, "vh"),
    ];
    let mut out = String::new();
    for (value, unit) in terms {
        if value == 0.0 {
            continue;
        }
        let number = format_number(f64::from(value));
        if out.is_empty() {
            out.push_str(&number);
        } else if let Some(magnitude) = number.strip_prefix('-') {
            out.push_str(" - ");
            out.push_str(magnitude);
        } else {
            out.push_str(" + ");
            out.push_str(&number);
        }
        out.push_str(unit);
    }
    let several = terms.iter().filter(|(value, _)| *value != 0.0).count() > 1;
    if out.is_empty() {
        "0px".to_string()
    } else if several {
        format!("calc({out})")
    } else {
        out
    }
}

/// `linear-gradient(...)` as `getComputedStyle` prints `background-image`.
pub fn gradient_css(g: &LinearGradient) -> String {
    let direction = match g.direction {
        GradientDirection::Angle(degrees) => format!("{}deg", format_number(f64::from(degrees))),
        GradientDirection::Corner { x, y } => match (x, y) {
            (0, -1) => "to bottom".to_string(),
            (0, 1) => "to top".to_string(),
            (1, 0) => "to right".to_string(),
            (-1, 0) => "to left".to_string(),
            (x, y) => format!(
                "to {} {}",
                if x > 0 { "right" } else { "left" },
                if y > 0 { "top" } else { "bottom" }
            ),
        },
    };
    let stops = g
        .stops
        .iter()
        .map(|stop| {
            stop.position
                .map(|l| {
                    format!(
                        "{} {}",
                        format_color(stop.color),
                        calc_css(&CalcLength::from(l), 16.0, 16.0)
                    )
                })
                .unwrap_or_else(|| format_color(stop.color))
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("linear-gradient({direction}, {stops})")
}

fn display_css(d: Display) -> &'static str {
    match d {
        Display::Block => "block",
        Display::Inline => "inline",
        Display::InlineBlock => "inline-block",
        Display::ListItem => "list-item",
        Display::Flex => "flex",
        Display::Grid => "grid",
        Display::Table => "table",
        Display::InlineTable => "inline-table",
        Display::TableRow => "table-row",
        Display::TableRowGroup => "table-row-group",
        Display::TableCell => "table-cell",
        Display::TableCaption => "table-caption",
        Display::None => "none",
    }
}

fn background_css(style: &ComputedStyle) -> String {
    match (&style.background_image, &style.background_gradient) {
        (Some(url), _) => format!("url(\"{url}\")"),
        (None, Some(g)) => gradient_css(g),
        (None, None) => "none".to_string(),
    }
}

/// `getComputedStyle(el)`: the computed style as a plain object of camelCase
/// properties. `used` is the content box layout gave the element, when it
/// has one; without it `width`/`height` are the computed values.
pub fn style_object(style: &ComputedStyle, root_font: f32, used: Option<(f32, f32)>) -> Object {
    let o = Object::default();
    {
        let mut p = o.borrow_mut();
        let mut put = |name: &str, value: &str| p.set(name, Value::Str(value.to_string()));
        let font = style.font_size;
        let css = |c: &CalcLength| calc_css(c, font, root_font);
        let size =
            |c: Option<CalcLength>| c.as_ref().map(css).unwrap_or_else(|| "auto".to_string());
        let none_or =
            |c: Option<CalcLength>| c.as_ref().map(css).unwrap_or_else(|| "none".to_string());
        let margin = style.used_margin();
        let padding = style.used_padding();
        let offsets = style.used_offsets();

        put("display", display_css(style.display));
        put(
            "visibility",
            match style.visibility {
                Visibility::Visible => "visible",
                Visibility::Hidden => "hidden",
                Visibility::Collapse => "collapse",
            },
        );
        put("color", &format_color(style.color));
        put("backgroundColor", &format_color(style.background_color));
        put("backgroundImage", &background_css(style));
        put(
            "fontFamily",
            match style.font_family {
                FamilyKind::Sans => "sans-serif",
                FamilyKind::Serif => "serif",
                FamilyKind::Mono => "monospace",
            },
        );
        put("fontSize", &format_px(font));
        put(
            "fontStyle",
            match style.font_style {
                FontStyle::Normal => "normal",
                FontStyle::Italic => "italic",
            },
        );
        put("fontWeight", &style.font_weight.to_string());
        put(
            "lineHeight",
            &match &style.line_height {
                LineHeight::Normal => "normal".to_string(),
                LineHeight::Number(n) => format_number(f64::from(*n)),
                LineHeight::Length(l) => calc_css(&CalcLength::from(*l), font, root_font),
            },
        );
        put(
            "textAlign",
            match style.text_align {
                TextAlign::Left => "left",
                TextAlign::Center => "center",
                TextAlign::Right => "right",
                TextAlign::Justify => "justify",
            },
        );
        put(
            "textTransform",
            match style.text_transform {
                TextTransform::None => "none",
                TextTransform::Uppercase => "uppercase",
                TextTransform::Lowercase => "lowercase",
                TextTransform::Capitalize => "capitalize",
            },
        );
        put(
            "textDecorationLine",
            match (style.underline, style.line_through) {
                (false, false) => "none",
                (true, false) => "underline",
                (false, true) => "line-through",
                (true, true) => "underline line-through",
            },
        );
        put(
            "whiteSpace",
            match style.white_space {
                WhiteSpace::Normal => "normal",
                WhiteSpace::Pre => "pre",
                WhiteSpace::NoWrap => "nowrap",
                WhiteSpace::PreWrap => "pre-wrap",
                WhiteSpace::PreLine => "pre-line",
            },
        );
        put(
            "position",
            match style.position {
                Position::Static => "static",
                Position::Relative => "relative",
                Position::Absolute => "absolute",
                Position::Fixed => "fixed",
                Position::Sticky => "sticky",
            },
        );
        put("top", &size(offsets.top));
        put("right", &size(offsets.right));
        put("bottom", &size(offsets.bottom));
        put("left", &size(offsets.left));
        put("opacity", &format_number(f64::from(style.opacity)));
        put(
            "width",
            &used
                .map(|(w, _)| format_px(w))
                .unwrap_or_else(|| size(style.used_width())),
        );
        put(
            "height",
            &used
                .map(|(_, h)| format_px(h))
                .unwrap_or_else(|| size(style.used_height())),
        );
        put("maxWidth", &none_or(style.used_max_width()));
        put("minWidth", &none_or(style.used_min_width()));
        put("maxHeight", &none_or(style.used_max_height()));
        put("minHeight", &none_or(style.used_min_height()));
        put(
            "boxSizing",
            match style.box_sizing {
                BoxSizing::ContentBox => "content-box",
                BoxSizing::BorderBox => "border-box",
            },
        );
        put("marginTop", &size(margin.top));
        put("marginRight", &size(margin.right));
        put("marginBottom", &size(margin.bottom));
        put("marginLeft", &size(margin.left));
        put("paddingTop", &css(&padding.top));
        put("paddingRight", &css(&padding.right));
        put("paddingBottom", &css(&padding.bottom));
        put("paddingLeft", &css(&padding.left));
        put("borderTopWidth", &format_px(style.border_width.top));
        put("borderRightWidth", &format_px(style.border_width.right));
        put("borderBottomWidth", &format_px(style.border_width.bottom));
        put("borderLeftWidth", &format_px(style.border_width.left));
        put("borderTopStyle", border_css(style.border_style.top));
        put("borderRightStyle", border_css(style.border_style.right));
        put("borderBottomStyle", border_css(style.border_style.bottom));
        put("borderLeftStyle", border_css(style.border_style.left));
        put("borderTopColor", &format_color(style.border_color));
        put("borderRightColor", &format_color(style.border_color));
        put("borderBottomColor", &format_color(style.border_color));
        put("borderLeftColor", &format_color(style.border_color));
        put(
            "borderRadius",
            &style
                .border_radius
                .map(|l| calc_css(&CalcLength::from(l), font, root_font))
                .unwrap_or_else(|| "0px".to_string()),
        );
        put(
            "flexDirection",
            match style.flex_direction {
                FlexDirection::Row => "row",
                FlexDirection::RowReverse => "row-reverse",
                FlexDirection::Column => "column",
                FlexDirection::ColumnReverse => "column-reverse",
            },
        );
        put(
            "justifyContent",
            match style.justify_content {
                JustifyContent::FlexStart => "flex-start",
                JustifyContent::Center => "center",
                JustifyContent::FlexEnd => "flex-end",
                JustifyContent::SpaceBetween => "space-between",
                JustifyContent::SpaceAround => "space-around",
                JustifyContent::SpaceEvenly => "space-evenly",
            },
        );
        put("flexGrow", &format_number(f64::from(style.flex_grow)));
        put("flexShrink", &format_number(f64::from(style.flex_shrink)));
        put(
            "flexBasis",
            &style
                .flex_basis
                .map(|l| calc_css(&CalcLength::from(l), font, root_font))
                .unwrap_or_else(|| "auto".to_string()),
        );
        put(
            "flexWrap",
            match style.flex_wrap {
                FlexWrap::NoWrap => "nowrap",
                FlexWrap::Wrap => "wrap",
                FlexWrap::WrapReverse => "wrap-reverse",
            },
        );
        put("order", &style.order.to_string());
        put(
            "cssFloat",
            match style.float {
                Float::None => "none",
                Float::Left => "left",
                Float::Right => "right",
            },
        );
        put(
            "clear",
            match style.clear {
                Clear::None => "none",
                Clear::Left => "left",
                Clear::Right => "right",
                Clear::Both => "both",
            },
        );
        put(
            "borderCollapse",
            match style.border_collapse {
                BorderCollapse::Separate => "separate",
                BorderCollapse::Collapse => "collapse",
            },
        );
        let (across, down) = style.border_spacing;
        put(
            "borderSpacing",
            &format!(
                "{} {}",
                calc_css(&CalcLength::from(across), font, root_font),
                calc_css(&CalcLength::from(down), font, root_font)
            ),
        );
        put(
            "alignItems",
            match style.align_items {
                AlignItems::Stretch => "stretch",
                AlignItems::FlexStart => "flex-start",
                AlignItems::Center => "center",
                AlignItems::FlexEnd => "flex-end",
                AlignItems::Baseline => "baseline",
            },
        );
        put(
            "alignSelf",
            match style.align_self {
                None => "auto",
                Some(AlignItems::Stretch) => "stretch",
                Some(AlignItems::FlexStart) => "flex-start",
                Some(AlignItems::Center) => "center",
                Some(AlignItems::FlexEnd) => "flex-end",
                Some(AlignItems::Baseline) => "baseline",
            },
        );
        put(
            "alignContent",
            match style.align_content {
                AlignContent::Stretch => "stretch",
                AlignContent::FlexStart => "flex-start",
                AlignContent::Center => "center",
                AlignContent::FlexEnd => "flex-end",
                AlignContent::SpaceBetween => "space-between",
                AlignContent::SpaceAround => "space-around",
                AlignContent::SpaceEvenly => "space-evenly",
            },
        );
        // the grid, as it was declared (a browser reports the tracks as laid
        // out, in pixels)
        put(
            "gridTemplateColumns",
            &uf_css::template_css(&style.grid_template_columns),
        );
        put(
            "gridTemplateRows",
            &uf_css::template_css(&style.grid_template_rows),
        );
        put(
            "gridAutoFlow",
            &format!("{:?}{})", style.grid_auto_flow, "").to_lowercase(),
        );
        put(
            "gridAutoColumns",
            &uf_css::track_css(style.grid_auto_columns),
        );
        put("gridAutoRows", &uf_css::track_css(style.grid_auto_rows));
        put(
            "gridColumn",
            &uf_css::placement_css(style.grid_column.0, style.grid_column.1),
        );
        put(
            "gridRow",
            &uf_css::placement_css(style.grid_row.0, style.grid_row.1),
        );
        let align = |a: Option<AlignItems>| match a {
            None => "auto",
            Some(AlignItems::Stretch) => "stretch",
            Some(AlignItems::FlexStart) => "start",
            Some(AlignItems::Center) => "center",
            Some(AlignItems::FlexEnd) => "end",
            Some(AlignItems::Baseline) => "baseline",
        };
        put("justifyItems", align(Some(style.justify_items)));
        put("justifySelf", align(style.justify_self));
        put(
            "gap",
            &style
                .gap
                .map(|l| calc_css(&CalcLength::from(l), font, root_font))
                .unwrap_or_else(|| "normal".to_string()),
        );
        put(
            "zIndex",
            &match style.z_index {
                ZIndex::Auto => "auto".to_string(),
                ZIndex::Integer(n) => n.to_string(),
            },
        );
        let (x, y) = (
            overflow_css(style.overflow_x),
            overflow_css(style.overflow_y),
        );
        put("overflowX", x);
        put("overflowY", y);
        put("overflow", if x == y { x } else { "mixed" });
        put(
            "verticalAlign",
            match style.vertical_align {
                VerticalAlign::Baseline => "baseline",
                VerticalAlign::Sub => "sub",
                VerticalAlign::Super => "super",
                VerticalAlign::Top => "top",
                VerticalAlign::TextTop => "text-top",
                VerticalAlign::Middle => "middle",
                VerticalAlign::Bottom => "bottom",
                VerticalAlign::TextBottom => "text-bottom",
                VerticalAlign::Length(_) => "",
            },
        );
        put(
            "textOverflow",
            if style.text_overflow == TextOverflow::Clip {
                "clip"
            } else {
                "ellipsis"
            },
        );
        put("cursor", "auto");
        for (name, value) in style.custom.iter() {
            put(name, value);
        }
    }
    let props = o.clone();
    o.borrow_mut().set(
        "getPropertyValue",
        native("getPropertyValue", move |_it, args| {
            let name = args
                .first()
                .map(|v| v.str_value())
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.is_empty() {
                return Ok(text(""));
            }
            // custom properties keep their name; the others are stored under
            // their camelCase CSS spelling (`font-size`, not `fontSize`)
            let key = if name.starts_with("--") {
                name
            } else {
                kebab_to_camel(&name.to_ascii_lowercase())
            };
            Ok(match props.borrow().get(&key) {
                Value::Str(s) => Value::Str(s),
                _ => text(""),
            })
        }),
    );
    o
}

fn border_css(b: BorderStyle) -> &'static str {
    match b {
        BorderStyle::None => "none",
        BorderStyle::Solid => "solid",
        BorderStyle::Dashed => "dashed",
        BorderStyle::Dotted => "dotted",
        BorderStyle::Double => "double",
        BorderStyle::Groove => "groove",
        BorderStyle::Ridge => "ridge",
        BorderStyle::Inset => "inset",
        BorderStyle::Outset => "outset",
        BorderStyle::Hidden => "hidden",
    }
}

fn overflow_css(o: Overflow) -> &'static str {
    match o {
        Overflow::Visible => "visible",
        Overflow::Hidden => "hidden",
        Overflow::Auto => "auto",
        Overflow::Scroll => "scroll",
        Overflow::Clip => "clip",
    }
}

// ---------------------------------------------------------------- box metrics

/// Integer-pixel box metrics of an element, as `offset*`/`client*` report them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BoxMetrics {
    pub offset_width: f64,
    pub offset_height: f64,
    pub offset_left: f64,
    pub offset_top: f64,
    pub client_width: f64,
    pub client_height: f64,
    pub client_left: f64,
    pub client_top: f64,
    pub scroll_width: f64,
    pub scroll_height: f64,
}

impl BoxMetrics {
    /// The metric `key` names (`offsetWidth`, `clientHeight`, ...).
    pub fn field(self, key: &str) -> f64 {
        match key {
            "offsetWidth" => self.offset_width,
            "offsetHeight" => self.offset_height,
            "offsetLeft" => self.offset_left,
            "offsetTop" => self.offset_top,
            "clientWidth" => self.client_width,
            "clientHeight" => self.client_height,
            "clientLeft" => self.client_left,
            "clientTop" => self.client_top,
            "scrollWidth" => self.scroll_width,
            _ => self.scroll_height,
        }
    }
}

/// `offset*`/`client*` of a laid-out element. `parent` is its `offsetParent`:
/// offsets are measured from the parent's padding box, else from the
/// document. Inline elements have no client box of their own.
pub fn box_metrics(g: &NodeGeometry, parent: Option<&NodeGeometry>) -> BoxMetrics {
    let (px, py) = parent
        .map(|p| (p.padding.x, p.padding.y))
        .unwrap_or((0.0, 0.0));
    let round = |v: f32| f64::from(v.round());
    let client = |v: f32| if g.own_box { round(v) } else { 0.0 };
    BoxMetrics {
        offset_width: round(g.border.w),
        offset_height: round(g.border.h),
        offset_left: round(g.border.x - px),
        offset_top: round(g.border.y - py),
        client_width: client(g.padding.w),
        client_height: client(g.padding.h),
        // the border widths
        client_left: round(g.padding.x - g.border.x),
        client_top: round(g.padding.y - g.border.y),
        // overflow is not tracked: an element scrolls as far as its padding box
        scroll_width: client(g.padding.w),
        scroll_height: client(g.padding.h),
    }
}

/// A `DOMRect`, as `getBoundingClientRect` returns it.
pub fn rect_object(r: Rect) -> Value {
    let o = Object::default();
    {
        let mut p = o.borrow_mut();
        p.set("x", Value::Num(f64::from(r.x)));
        p.set("y", Value::Num(f64::from(r.y)));
        p.set("left", Value::Num(f64::from(r.x)));
        p.set("top", Value::Num(f64::from(r.y)));
        p.set("width", Value::Num(f64::from(r.w)));
        p.set("height", Value::Num(f64::from(r.h)));
        p.set("right", Value::Num(f64::from(r.x + r.w)));
        p.set("bottom", Value::Num(f64::from(r.y + r.h)));
    }
    Value::Object(o)
}

// ---------------------------------------------------------------- dom bridge

pub(crate) fn native<F>(name: &str, f: F) -> Value
where
    F: Fn(&mut Interp, Vec<Value>) -> Result<Value, String> + 'static,
{
    Value::Native(Rc::new(NativeVal {
        name: name.to_string(),
        f: Rc::new(f),
    }))
}

/// A method of a DOM node. The closure gets the interpreter, the receiver,
/// the JS state and the arguments; the state is borrowed for its duration.
fn dom_method<F>(name: &str, recv: &NodeRef, js: &JsRef, f: F) -> Value
where
    F: Fn(&mut Interp, &NodeRef, &JsState, Vec<Value>) -> Result<Value, String> + 'static,
{
    let recv = recv.clone();
    let js = js.clone();
    native(name, move |it, args| {
        let state = js.borrow();
        f(it, &recv, &state, args)
    })
}

pub(crate) fn arg_str(args: &[Value], i: usize) -> String {
    args.get(i).map(|v| v.str_value()).unwrap_or_default()
}

fn attr(node: &NodeRef, name: &str) -> String {
    uf_dom::attr(node, name).unwrap_or_default()
}

fn strings(list: Vec<String>) -> Value {
    Value::Array(Array::new(list.into_iter().map(Value::Str).collect()))
}

/// The value of an `on*` property: what was assigned to it, else compiled
/// from the inline attribute, else `null`.
fn prop_handler_value(it: &mut Interp, js: &JsState, node: &NodeRef, kind: &str) -> Value {
    let key = (node.borrow().id, kind.to_string());
    let stored = js.prop_handlers.borrow().get(&key).cloned();
    stored.unwrap_or_else(|| inline_handler(it, js, node, kind).unwrap_or(Value::Null))
}

/// Which neighbor of a node a `firstChild`/`nextElementSibling`/... property names.
pub fn neighbor_of(key: &str) -> Option<Neighbor> {
    Some(match key {
        "firstChild" => Neighbor::FirstChild,
        "lastChild" => Neighbor::LastChild,
        "nextSibling" => Neighbor::NextSibling,
        "previousSibling" => Neighbor::PreviousSibling,
        "firstElementChild" => Neighbor::FirstElement,
        "lastElementChild" => Neighbor::LastElement,
        "nextElementSibling" => Neighbor::NextElement,
        "previousElementSibling" => Neighbor::PreviousElement,
        _ => return None,
    })
}

fn dom_get(
    it: &mut Interp,
    obj: &Value,
    key: &str,
    browser: &BrowserRef,
    js: &JsRef,
) -> Result<Value, String> {
    match obj {
        Value::DomNode(node) => {
            let proxy = js.borrow().proxy_of(node);
            match proxy {
                Some(Proxy::ClassList(el)) => classlist_get(&el, key, js),
                Some(Proxy::DataSet(el)) => dataset_get(&el, key),
                Some(Proxy::Xhr(id)) => crate::net::xhr_get(js, id, key),
                Some(Proxy::Socket(id)) => crate::net::socket_get(js, id, key),
                Some(Proxy::Storage(session)) => crate::net::storage_get(js, session, key),
                Some(Proxy::Context(canvas)) => crate::canvas::get(&canvas, key, js),
                None => node_get(it, node, key, browser, js),
            }
        }
        Value::StyleProxy(node) => style_get(node, key, js),
        _ => Ok(Value::Undefined),
    }
}

fn dom_set(
    _it: &mut Interp,
    obj: &Value,
    key: &str,
    value: Value,
    browser: &BrowserRef,
    js: &JsRef,
) -> Result<(), String> {
    match obj {
        Value::DomNode(node) => {
            let proxy = js.borrow().proxy_of(node);
            match proxy {
                Some(Proxy::ClassList(el)) => {
                    if key == "value" {
                        set_attr_and_dirty(&el, "class", &value.str_value(), &js.borrow());
                    }
                    Ok(())
                }
                Some(Proxy::DataSet(el)) => {
                    if let Some(name) = dataset_attr(key) {
                        set_attr_and_dirty(&el, &name, &value.str_value(), &js.borrow());
                    }
                    Ok(())
                }
                Some(Proxy::Xhr(id)) => crate::net::xhr_set(id, key, value, &js.borrow()),
                Some(Proxy::Socket(id)) => crate::net::socket_set(id, key, value, &js.borrow()),
                Some(Proxy::Storage(session)) => {
                    crate::net::storage_set(&js.borrow(), session, key, &value)
                }
                Some(Proxy::Context(canvas)) => crate::canvas::set(js, &canvas, key, &value),
                None => node_set(node, key, value, browser, &js.borrow()),
            }
        }
        Value::StyleProxy(node) => style_set(node, key, value, &js.borrow()),
        _ => Ok(()),
    }
}

// ---- classList / dataset façades

/// The `classList` object of `el`: one proxy node per element, so that
/// `el.classList === el.classList`.
fn classlist_proxy(js: &JsState, el: &NodeRef) -> Value {
    let id = el.borrow().id;
    if let Some(proxy) = js.classlist_of.borrow().get(&id).cloned() {
        return Value::DomNode(proxy);
    }
    let proxy = Node::element("__classlist");
    js.proxies
        .borrow_mut()
        .insert(proxy.borrow().id, Proxy::ClassList(el.clone()));
    js.classlist_of.borrow_mut().insert(id, proxy.clone());
    Value::DomNode(proxy)
}

fn dataset_proxy(js: &JsState, el: &NodeRef) -> Value {
    let id = el.borrow().id;
    if let Some(proxy) = js.dataset_of.borrow().get(&id).cloned() {
        return Value::DomNode(proxy);
    }
    let proxy = Node::element("__dataset");
    js.proxies
        .borrow_mut()
        .insert(proxy.borrow().id, Proxy::DataSet(el.clone()));
    js.dataset_of.borrow_mut().insert(id, proxy.clone());
    Value::DomNode(proxy)
}

fn set_class(el: &NodeRef, class: &str, js: &JsState) {
    set_attr_and_dirty(el, "class", class, js);
}

fn classlist_get(el: &NodeRef, key: &str, js: &JsRef) -> Result<Value, String> {
    let class = attr(el, "class");
    let listed = class_tokens(&class);
    Ok(match key {
        "length" => Value::Num(listed.len() as f64),
        "value" => text(listed.join(" ")),
        "add" => dom_method("add", el, js, |_it, recv, js, args| {
            let owned: Vec<String> = args.iter().map(|v| v.str_value()).collect();
            let next = class_add(&attr(recv, "class"), &owned)?;
            set_class(recv, &next, js);
            Ok(Value::Undefined)
        }),
        "remove" => dom_method("remove", el, js, |_it, recv, js, args| {
            let owned: Vec<String> = args.iter().map(|v| v.str_value()).collect();
            let next = class_remove(&attr(recv, "class"), &owned)?;
            set_class(recv, &next, js);
            Ok(Value::Undefined)
        }),
        "toggle" => dom_method("toggle", el, js, |_it, recv, js, args| {
            let token = arg_str(&args, 0);
            let force = args.get(1).map(|v| v.truthy());
            let (next, present) = class_toggle(&attr(recv, "class"), &token, force)?;
            set_class(recv, &next, js);
            Ok(Value::Bool(present))
        }),
        "contains" => dom_method("contains", el, js, |_it, recv, _js, args| {
            Ok(Value::Bool(class_contains(
                &attr(recv, "class"),
                &arg_str(&args, 0),
            )))
        }),
        "item" => dom_method("item", el, js, |_it, recv, _js, args| {
            let i = arg_str(&args, 0).trim().parse::<usize>().unwrap_or(0);
            Ok(class_tokens(&attr(recv, "class"))
                .get(i)
                .map(|t| text(t.clone()))
                .unwrap_or(Value::Null))
        }),
        "toString" => dom_method("toString", el, js, |_it, recv, _js, _args| {
            Ok(text(class_tokens(&attr(recv, "class")).join(" ")))
        }),
        _ => match key.parse::<usize>() {
            Ok(i) => listed
                .get(i)
                .map(|t| text(t.clone()))
                .unwrap_or(Value::Undefined),
            Err(_) => Value::Undefined,
        },
    })
}

fn dataset_get(el: &NodeRef, key: &str) -> Result<Value, String> {
    Ok(match dataset_attr(key) {
        Some(name) => uf_dom::attr(el, &name)
            .map(Value::Str)
            .unwrap_or(Value::Undefined),
        None => Value::Undefined,
    })
}

// ---- inline style

fn style_value(attr: &str, name: &str) -> String {
    style_get_prop(attr, &camel_to_kebab(name.trim()))
        .map(|(v, _)| v)
        .unwrap_or_default()
}

fn set_style_prop(node: &NodeRef, name: &str, value: &str, important: bool, js: &JsState) {
    let next = style_set_prop(&attr(node, "style"), name, value, important);
    set_attr_and_dirty(node, "style", &next, js);
}

/// Remove `name` from the inline style of `node`; the declaration that was there.
fn remove_style_prop(node: &NodeRef, name: &str, js: &JsState) -> Option<(String, bool)> {
    let (next, removed) = style_remove_prop(&attr(node, "style"), &camel_to_kebab(name.trim()));
    if removed.is_some() {
        set_attr_and_dirty(node, "style", &next, js);
    }
    removed
}

fn style_get(node: &NodeRef, key: &str, js: &JsRef) -> Result<Value, String> {
    let style = attr(node, "style");
    Ok(match key {
        "cssText" => text(style.clone()),
        "length" => Value::Num(parse_inline_style(&style).len() as f64),
        "item" => native("item", move |_it, args| {
            let i = arg_str(&args, 0).trim().parse::<usize>().unwrap_or(0);
            Ok(style_item(&style, i).map(Value::Str).unwrap_or(text("")))
        }),
        // `getPropertyValue` takes the CSS spelling (`background-color`)
        "getPropertyValue" => native("getPropertyValue", move |_it, args| {
            let name = arg_str(&args, 0).trim().to_ascii_lowercase();
            let value = style_get_prop(&style, &name)
                .map(|(v, _)| v)
                .unwrap_or_default();
            Ok(text(value))
        }),
        "getPropertyPriority" => native("getPropertyPriority", move |_it, args| {
            let name = camel_to_kebab(arg_str(&args, 0).trim());
            let priority = style_get_prop(&style, &name)
                .filter(|(_, important)| *important)
                .map(|_| "important")
                .unwrap_or("");
            Ok(text(priority))
        }),
        "setProperty" => {
            let node = node.clone();
            let js = js.clone();
            native("setProperty", move |_it, args| {
                let name = camel_to_kebab(arg_str(&args, 0).trim());
                let value = arg_str(&args, 1).trim().to_string();
                // a browser ignores a name that cannot be a property
                if !is_css_property_name(&name) {
                    return Ok(Value::Undefined);
                }
                if value.is_empty() {
                    remove_style_prop(&node, &name, &js.borrow());
                } else {
                    let important = arg_str(&args, 2).eq_ignore_ascii_case("important");
                    set_style_prop(&node, &name, &value, important, &js.borrow());
                }
                Ok(Value::Undefined)
            })
        }
        "removeProperty" => {
            let node = node.clone();
            let js = js.clone();
            native("removeProperty", move |_it, args| {
                let removed = remove_style_prop(&node, &arg_str(&args, 0), &js.borrow());
                Ok(removed.map(|(v, _)| Value::Str(v)).unwrap_or(text("")))
            })
        }
        _ => match key.parse::<usize>() {
            Ok(i) => text(style_item(&style, i).unwrap_or_default()),
            Err(_) => text(style_value(&style, key)),
        },
    })
}

/// Members of a `CSSStyleDeclaration` that are not CSS properties: assigning
/// them (`el.style.length = 2`, `el.style.item = 3`) changes nothing.
const STYLE_MEMBERS: &[&str] = &[
    "length",
    "parent-rule",
    "item",
    "get-property-value",
    "get-property-priority",
    "set-property",
    "remove-property",
];

fn style_set(node: &NodeRef, key: &str, value: Value, js: &JsState) -> Result<(), String> {
    if key == "cssText" {
        set_attr_and_dirty(node, "style", value.str_value().trim(), js);
        return Ok(());
    }
    let name = camel_to_kebab(key);
    // methods are not properties, and `length` is read-only: nothing to write
    if !is_css_property_name(&name) || STYLE_MEMBERS.contains(&name.as_str()) {
        return Ok(());
    }
    let (value, important) = split_important(value.str_value().trim_end_matches(';'));
    if value.is_empty() {
        // an empty value removes the declaration, as in a browser
        remove_style_prop(node, &name, js);
    } else {
        set_style_prop(node, &name, &value, important, js);
    }
    Ok(())
}

// ---- nodes

/// A `Node` argument (`null` and `undefined` mean none).
fn arg_node(v: Option<&Value>) -> Result<Option<NodeRef>, String> {
    match v {
        None | Some(Value::Undefined) | Some(Value::Null) => Ok(None),
        Some(Value::DomNode(n)) => Ok(Some(n.clone())),
        Some(other) => Err(format!(
            "TypeError: parameter 1 is not of type 'Node'. ({} given)",
            other.type_name()
        )),
    }
}

/// The `Node` arguments of `append`/`prepend`/...; with `text_allowed`, a
/// string argument becomes a text node.
fn arg_nodes(js: &JsState, args: &[Value], text_allowed: bool) -> Result<Vec<NodeRef>, String> {
    args.iter()
        .filter(|v| !matches!(v, Value::Undefined | Value::Null))
        .map(|v| match v {
            Value::DomNode(n) if !js.is_proxy(n) => Ok(n.clone()),
            Value::Str(s) if text_allowed => Ok(Node::text(s)),
            other => Err(format!(
                "TypeError: parameter 1 is not of type 'Node'. ({} given)",
                other.type_name()
            )),
        })
        .collect()
}

/// The `Event` argument of `dispatchEvent`.
fn arg_event(v: Option<&Value>) -> Result<Object, String> {
    match v {
        Some(Value::Object(o)) => Ok(o.clone()),
        _ => Err("TypeError: Failed to execute 'dispatchEvent' on 'EventTarget': parameter 1 is not of type 'Event'.".into()),
    }
}

/// A node may not be put into itself or into one of its descendants.
fn reject_cycle(node: &NodeRef, parent: &NodeRef) -> Result<(), String> {
    if contains_node(node, parent) {
        return Err("HierarchyRequestError: The new child element contains the parent.".into());
    }
    Ok(())
}

/// Put `node` into `parent` before its child `index` (its length, or more:
/// append), detaching it from any previous parent first.
fn insert_at(parent: &NodeRef, index: usize, node: &NodeRef) {
    if let Some(old) = parent_of(node) {
        uf_dom::remove_child(&old, node);
    }
    node.borrow_mut().parent = Some(Rc::downgrade(parent));
    let mut p = parent.borrow_mut();
    let index = index.min(p.children.len());
    p.children.insert(index, node.clone());
}

/// Attributes an assignment on an element reflects (`el.href = ...`).
const REFLECTED: &[&str] = &[
    "href",
    "src",
    "srcset",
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
    "for",
    "max",
    "min",
    "step",
    "maxlength",
    "minlength",
    "autocomplete",
    "colspan",
    "rowspan",
    "lang",
    "dir",
    "download",
    "accept",
    "action",
    "method",
    "enctype",
    "loading",
    "role",
    "aria-label",
    "aria-hidden",
    "aria-expanded",
    "aria-selected",
    "aria-current",
    "aria-disabled",
    "aria-pressed",
    "aria-valuenow",
    "aria-valuemin",
    "aria-valuemax",
    "aria-controls",
    "aria-describedby",
    "aria-live",
    "coords",
    "shape",
    "hreflang",
    "media",
    "pattern",
    "list",
];

/// Set an attribute of an element and lay the page out again.
fn set_attr_and_dirty(node: &NodeRef, name: &str, value: &str, js: &JsState) {
    if let NodeKind::Element(e) = &mut node.borrow_mut().kind {
        e.set_attr(name, value);
    }
    attribute_changed(node, name, js);
    js.dirty.set(true);
}

/// Remove an attribute of an element (whether there was one).
fn remove_attribute(node: &NodeRef, name: &str, js: &JsState) -> bool {
    let mut removed = false;
    if let NodeKind::Element(e) = &mut node.borrow_mut().kind {
        let name = name.to_ascii_lowercase();
        let before = e.attributes.len();
        e.attributes.retain(|(k, _)| *k != name);
        removed = e.attributes.len() != before;
    }
    attribute_changed(node, name, js);
    js.dirty.set(true);
    removed
}

/// An `on*` attribute that changed re-arms (or clears) the element's handler
/// for that event, as it does in a browser.
fn attribute_changed(node: &NodeRef, name: &str, js: &JsState) {
    crate::canvas::attribute_changed(node, name, js);
    crate::images::attribute_changed(node, name, js);
    let Some(kind) = name
        .to_ascii_lowercase()
        .strip_prefix("on")
        .filter(|k| !k.is_empty())
        .map(str::to_string)
    else {
        return;
    };
    js.note_type(&kind);
    let id = node.borrow().id;
    js.prop_handlers.borrow_mut().remove(&(id, kind.clone()));
    js.inline_cache.borrow_mut().remove(&(id, kind));
}

/// A copy of `node`, with its subtree when `deep`.
pub fn clone_node(node: &NodeRef, deep: bool) -> NodeRef {
    let copy = |n: &NodeRef| {
        let kind = n.borrow().kind.clone();
        Node::new(kind)
    };
    let root = copy(node);
    if !deep {
        return root;
    }
    // pre-order: every node's parent copy is known before its children
    let mut copies = HashMap::new();
    copies.insert(node.borrow().id, root.clone());
    for n in uf_dom::walk(node).into_iter().skip(1) {
        let duplicated = copy(&n);
        if let Some(parent) = parent_of(&n).and_then(|p| copies.get(&p.borrow().id).cloned()) {
            append_copy(&parent, &duplicated);
        }
        copies.insert(n.borrow().id, duplicated);
    }
    root
}

fn append_copy(parent: &NodeRef, child: &NodeRef) {
    child.borrow_mut().parent = Some(Rc::downgrade(parent));
    parent.borrow_mut().children.push(child.clone());
}

fn set_text_content(node: &NodeRef, text: &str) {
    if let NodeKind::Text(t) = &mut node.borrow_mut().kind {
        t.clear();
        t.push_str(text);
        return;
    }
    if !uf_dom::is_element(node) && !matches!(node.borrow().kind, NodeKind::Document) {
        return;
    }
    uf_dom::truncate_children(node);
    uf_dom::append_text(node, text);
}

/// `el.tabIndex`: the attribute, else 0 for elements that are focusable by
/// nature, else -1.
pub fn tab_index(node: &NodeRef) -> f64 {
    if let Some(v) = uf_dom::attr(node, "tabindex").and_then(|v| v.trim().parse::<f64>().ok()) {
        return v;
    }
    let naturally = matches!(
        uf_dom::tag_name(node).as_str(),
        "a" | "area" | "button" | "input" | "select" | "textarea" | "iframe"
    ) && is_focusable(node);
    if naturally {
        0.0
    } else {
        -1.0
    }
}

pub fn node_type(node: &NodeRef) -> u8 {
    match &node.borrow().kind {
        NodeKind::Element(_) => 1,
        NodeKind::Text(_) => 3,
        NodeKind::Comment(_) => 8,
        NodeKind::Document => 9,
        NodeKind::Doctype(_) => 10,
    }
}

pub fn node_name(node: &NodeRef) -> Value {
    match &node.borrow().kind {
        NodeKind::Element(e) => text(e.name.to_uppercase()),
        NodeKind::Text(_) => text("#text"),
        NodeKind::Comment(_) => text("#comment"),
        NodeKind::Document => text("#document"),
        NodeKind::Doctype(name) => text(name.clone()),
    }
}

fn attr_names(node: &NodeRef) -> Vec<String> {
    uf_dom::element_data(node)
        .map(|e| e.attributes.iter().map(|(k, _)| k.clone()).collect())
        .unwrap_or_default()
}

/// `el.attributes`: `{ name, value }` for each attribute, in order.
fn attributes_value(node: &NodeRef) -> Value {
    let list: Vec<Value> = uf_dom::element_data(node)
        .map(|e| {
            e.attributes
                .iter()
                .map(|(k, v)| {
                    let a = Object::default();
                    {
                        let mut p = a.borrow_mut();
                        p.set("name", text(k.clone()));
                        p.set("value", text(v.clone()));
                        p.set("nodeName", text(k.clone()));
                        p.set("nodeValue", text(v.clone()));
                        p.set("specified", Value::Bool(true));
                    }
                    Value::Object(a)
                })
                .collect()
        })
        .unwrap_or_default();
    Value::Array(Array::new(list))
}

fn text_content(node: &NodeRef) -> String {
    if let NodeKind::Text(t) = &node.borrow().kind {
        return t.clone();
    }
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
            out.push_str(&t.replace('&', "&amp;").replace('<', "&lt;"));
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
        _ => {}
    }
}

/// `offset*`/`client*`/`scroll*` of a laid-out element. `body` and `html`
/// scroll with the page, so their scroll size is the document's.
pub fn element_metrics(b: &Browser, node: &NodeRef) -> BoxMetrics {
    let mut m = match b.geometry(node) {
        Some(g) => box_metrics(
            &g,
            b.offset_parent(node).and_then(|p| b.geometry(&p)).as_ref(),
        ),
        None => BoxMetrics::default(),
    };
    if matches!(uf_dom::tag_name(node).as_str(), "html" | "body") {
        let vw = b.css_viewport().0;
        m.scroll_width = m.scroll_width.max(f64::from(vw));
        m.scroll_height = m
            .scroll_height
            .max(f64::from(b.content_height() / b.css_scale()));
    } else if let Some(extent) = b.element_scroll_extent_css(node.borrow().id) {
        // what a scroll container has to scroll through
        m.scroll_height = m.scroll_height.max(f64::from(extent));
    }
    m
}

/// `el.click()`: a click event at `node`, from inside a running script.
fn click_element(it: &mut Interp, js: &JsState, node: &NodeRef) {
    let pointer = PointerAttrs {
        button: 0.0,
        ..PointerAttrs::default()
    };
    let init = EventInit::pointer("click", EventTarget::element(node), &pointer);
    dispatch_nested(it, js, &init);
}

/// The first argument of a call, or `undefined`.
fn first_arg(args: &[Value]) -> Value {
    args.first().cloned().unwrap_or(Value::Undefined)
}

/// Most layouts one JS turn may force by measuring a page it just changed.
const MAX_FORCEDED_LAYOUTS: u32 = 100;

/// Lay the page out when a script changed it and now measures it
/// (`offsetWidth`, `getComputedStyle`), as a browser does. The layout then
/// does not run again at the end of the turn.
fn fresh_layout(b: &mut Browser, js: &JsState) {
    if js.dirty.get() && js.forced_layouts.get() < MAX_FORCEDED_LAYOUTS {
        js.forced_layouts.set(js.forced_layouts.get() + 1);
        js.dirty.set(false);
        b.relayout();
    }
}

/// Measure the page for a script, on a layout that reflects its changes.
fn measure<R>(browser: &BrowserRef, js: &JsState, f: impl FnOnce(&mut Browser) -> R) -> R {
    let mut b = browser.borrow_mut();
    fresh_layout(&mut b, js);
    f(&mut b)
}

/// Whether `node` is a document.
fn is_document_node(node: &NodeRef) -> bool {
    matches!(node.borrow().kind, NodeKind::Document)
}

/// `document.cookie = "name=value; Path=/"`: one cookie for the current document.
fn set_cookie(browser: &BrowserRef, assignment: &str) {
    // an assignment without a `name=value` pair stores nothing
    if cookie_pair(assignment).is_none() {
        return;
    }
    let mut b = browser.borrow_mut();
    let url = b
        .doc
        .as_ref()
        .map(|d| d.url.clone())
        .filter(|url| !url.is_empty());
    if let Some(url) = url {
        b.loader.set_cookie_string(&url, assignment);
    }
}

/// The cookie jar as the current document reads it.
fn cookie_string(browser: &BrowserRef) -> String {
    let b = browser.borrow();
    match b.doc.as_ref() {
        Some(doc) => format_cookie_string(&b.loader.cookie_pairs(&doc.url)),
        None => String::new(),
    }
}

/// What `document.<key>` gives; `None` for what every node has.
fn document_get(
    node: &NodeRef,
    key: &str,
    browser: &BrowserRef,
    js: &JsRef,
) -> Result<Option<Value>, String> {
    let state = js.borrow();
    let value = match key {
        "body" => node_or_null(&state.body()),
        "head" => node_or_null(&state.doc_parts().and_then(|p| p.head)),
        "documentElement" => node_or_null(&state.doc_parts().and_then(|p| p.html)),
        "title" => text(with_browser(browser, |b| b.doc_title.clone())),
        "readyState" => text(state.ready_state.get().name()),
        "activeElement" => match state.active_element() {
            Some(n) => Value::DomNode(n),
            None => Value::Null,
        },
        "cookie" => text(cookie_string(browser)),
        "URL" | "documentURI" => text(with_browser(browser, |b| {
            b.doc.as_ref().map(|d| d.url.clone()).unwrap_or_default()
        })),
        "domain" => {
            let url = with_browser(browser, |b| {
                b.doc.as_ref().map(|d| d.url.clone()).unwrap_or_default()
            });
            text(
                url::Url::parse(&url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_default(),
            )
        }
        "referrer" => text(""),
        "characterSet" => text("UTF-8"),
        "compatMode" => text("CSS1Compat"),
        "location" => prop(&state.window_obj, "location"),
        "window" | "defaultView" => Value::Object(state.window_obj.clone()),
        "createElement" => dom_method("createElement", node, js, |_it, _recv, _js, args| {
            let tag = arg_str(&args, 0);
            let name = if tag.is_empty() { "div" } else { tag.as_str() };
            Ok(Value::DomNode(Node::element(name)))
        }),
        "createTextNode" => dom_method("createTextNode", node, js, |_it, _recv, _js, args| {
            Ok(Value::DomNode(Node::text(&arg_str(&args, 0))))
        }),
        "addEventListener" => dom_method("addEventListener", node, js, |_it, _recv, js, args| {
            let (kind, func, opts) = listen_args(&args);
            add_listener(js, TargetKey::Document, kind, func, opts);
            Ok(Value::Undefined)
        }),
        "removeEventListener" => {
            dom_method("removeEventListener", node, js, |_it, _recv, js, args| {
                let (kind, func, _) = listen_args(&args);
                let capture = args.get(2).and_then(removal_capture);
                remove_listener(js, TargetKey::Document, kind, &func, capture);
                Ok(Value::Undefined)
            })
        }
        "dispatchEvent" => dom_method("dispatchEvent", node, js, |it, _recv, js, args| {
            let event = arg_event(args.first())?;
            Ok(dispatch_given(it, js, &event, &EventTarget::Document))
        }),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn document_set(key: &str, value: Value, browser: &BrowserRef, js: &JsState) {
    match key {
        "title" => browser.borrow_mut().set_document_title(value.str_value()),
        "cookie" => set_cookie(browser, &value.str_value()),
        // `document.body = ...`, `document.domain = ...`: nothing to do
        _ => {}
    }
    js.repaint.set(true);
}

fn node_get(
    it: &mut Interp,
    node: &NodeRef,
    key: &str,
    browser: &BrowserRef,
    js: &JsRef,
) -> Result<Value, String> {
    let element = uf_dom::is_element(node);
    let document = is_document_node(node);
    let tag = uf_dom::tag_name(node);
    if document {
        if let Some(value) = document_get(node, key, browser, js)? {
            return Ok(value);
        }
    }
    if let Some(which) = neighbor_of(key) {
        return Ok(neighbor(node, which)
            .map(Value::DomNode)
            .unwrap_or(Value::Null));
    }
    if let Some(kind) = key.strip_prefix("on").filter(|k| !k.is_empty()) {
        if element || document {
            return Ok(prop_handler_value(it, &js.borrow(), node, kind));
        }
        return Ok(Value::Undefined);
    }
    match key {
        "textContent" | "innerText" => Ok(text(text_content(node))),
        // the text of a text node; other nodes have none
        "nodeValue" | "data" => Ok(match &node.borrow().kind {
            NodeKind::Text(t) => text(t.clone()),
            _ => Value::Null,
        }),
        "innerHTML" => Ok(text(serialize_children(node))),
        "outerHTML" => {
            let mut out = String::new();
            serialize_node(node, &mut out, 0);
            Ok(text(out))
        }
        "id" => Ok(text(attr(node, "id"))),
        "className" => Ok(if element {
            text(attr(node, "class"))
        } else {
            Value::Undefined
        }),
        "tagName" | "localName" => Ok(if element {
            if key == "tagName" {
                text(tag.to_uppercase())
            } else {
                text(tag)
            }
        } else {
            Value::Undefined
        }),
        "nodeName" => Ok(node_name(node)),
        "nodeType" => Ok(Value::Num(f64::from(node_type(node)))),
        // an `<img>`: whether its image is in, and the image's own size
        "complete" if uf_dom::tag_name(node) == "img" => {
            Ok(Value::Bool(crate::images::complete(node, &js.borrow())))
        }
        "naturalWidth" | "naturalHeight" if uf_dom::tag_name(node) == "img" => {
            let (width, height) = crate::images::natural_size(node, &js.borrow());
            Ok(Value::Num(if key == "naturalWidth" {
                width
            } else {
                height
            }))
        }
        "style" => Ok(if element {
            Value::StyleProxy(node.clone())
        } else {
            Value::Undefined
        }),
        "classList" => Ok(if element {
            classlist_proxy(&js.borrow(), node)
        } else {
            Value::Undefined
        }),
        "dataset" => Ok(if element {
            dataset_proxy(&js.borrow(), node)
        } else {
            Value::Undefined
        }),
        // `canvas.getContext('2d')`: the one context, per canvas
        "getContext" => Ok(if element && uf_dom::tag_name(node) == "canvas" {
            let node = node.clone();
            let js = js.clone();
            native("getContext", move |_it, args| {
                let kind = args.first().map(|v| v.str_value()).unwrap_or_default();
                if kind != "2d" {
                    return Err(format!("TypeError: {kind:?} contexts are not supported"));
                }
                crate::canvas::context(&js.borrow(), &node, &kind)
            })
        } else {
            Value::Undefined
        }),
        "children" => Ok(nodes(uf_dom::child_elements(node))),
        "childNodes" => Ok(nodes(node.borrow().children.clone())),
        "attributes" => Ok(attributes_value(node)),
        "parentNode" => Ok(parent_of(node).map(Value::DomNode).unwrap_or(Value::Null)),
        "parentElement" => Ok(parent_element(node)
            .map(Value::DomNode)
            .unwrap_or(Value::Null)),
        "isConnected" => Ok(Value::Bool(is_connected(node))),
        "ownerDocument" => Ok(if document {
            Value::Null
        } else {
            Value::DomNode(js.borrow().document_node())
        }),
        "tabIndex" => Ok(Value::Num(tab_index(node))),
        "hidden" | "disabled" | "checked" | "selected" | "readOnly" | "required" | "multiple"
        | "open" => Ok(Value::Bool(
            uf_dom::attr(node, &key.to_ascii_lowercase()).is_some(),
        )),
        "value" => Ok(if tag == "textarea" {
            text(text_content(node))
        } else {
            text(attr(node, "value"))
        }),
        "offsetWidth" | "offsetHeight" | "offsetLeft" | "offsetTop" | "clientWidth"
        | "clientHeight" | "clientLeft" | "clientTop" | "scrollWidth" | "scrollHeight" => {
            let metrics = measure(browser, &js.borrow(), |b| element_metrics(b, node));
            Ok(Value::Num(metrics.field(key)))
        }
        "offsetParent" => Ok(measure(browser, &js.borrow(), |b| b.offset_parent(node))
            .map(Value::DomNode)
            .unwrap_or(Value::Null)),
        "scrollTop" | "scrollLeft" => {
            let page = matches!(tag.as_str(), "html" | "body");
            // the page scroll, or a scroll container's own
            let y = with_browser(browser, |b| {
                f64::from(if page {
                    b.scroll_css()
                } else {
                    b.element_scroll_css(node)
                })
            });
            Ok(Value::Num(if key == "scrollTop" { y } else { 0.0 }))
        }

        // ---- methods
        "getAttribute" => Ok(dom_method(
            "getAttribute",
            node,
            js,
            |_it, recv, _js, args| {
                Ok(uf_dom::attr(recv, &arg_str(&args, 0))
                    .map(Value::Str)
                    .unwrap_or(Value::Null))
            },
        )),
        "getElementById" => Ok(dom_method(
            "getElementById",
            node,
            js,
            |_it, recv, _js, args| {
                Ok(uf_dom::find_by_id(recv, &arg_str(&args, 0))
                    .map(Value::DomNode)
                    .unwrap_or(Value::Null))
            },
        )),
        "getAttributeNames" => Ok(dom_method(
            "getAttributeNames",
            node,
            js,
            |_it, recv, _js, _args| Ok(strings(attr_names(recv))),
        )),
        "setAttribute" => Ok(dom_method(
            "setAttribute",
            node,
            js,
            |_it, recv, js, args| {
                set_attr_and_dirty(recv, &arg_str(&args, 0), &arg_str(&args, 1), js);
                Ok(Value::Undefined)
            },
        )),
        "removeAttribute" => Ok(dom_method(
            "removeAttribute",
            node,
            js,
            |_it, recv, js, args| {
                remove_attribute(recv, &arg_str(&args, 0), js);
                Ok(Value::Undefined)
            },
        )),
        "hasAttribute" => Ok(dom_method(
            "hasAttribute",
            node,
            js,
            |_it, recv, _js, args| {
                Ok(Value::Bool(
                    uf_dom::attr(recv, &arg_str(&args, 0)).is_some(),
                ))
            },
        )),
        "hasAttributes" => Ok(dom_method(
            "hasAttributes",
            node,
            js,
            |_it, recv, _js, _args| Ok(Value::Bool(!attr_names(recv).is_empty())),
        )),
        "appendChild" => Ok(dom_method(
            "appendChild",
            node,
            js,
            |_it, recv, js, args| {
                let child = first_node(js, args.first(), "appendChild")?;
                reject_cycle(&child, recv)?;
                insert_at(recv, usize::MAX, &child);
                js.dirty.set(true);
                Ok(Value::DomNode(child))
            },
        )),
        "insertBefore" => Ok(dom_method(
            "insertBefore",
            node,
            js,
            |_it, recv, js, args| {
                let new = first_node(js, args.first(), "insertBefore")?;
                let reference = arg_node(args.get(1))?;
                reject_cycle(&new, recv)?;
                if reference.as_ref().is_some_and(|r| Rc::ptr_eq(r, &new)) {
                    return Ok(Value::DomNode(new));
                }
                let before = match &reference {
                    Some(r) => Some(child_index(recv, r).ok_or_else(|| {
                        "NotFoundError: The node before which the new node is to be inserted \
                     is not a child of this node."
                            .to_string()
                    })?),
                    None => None,
                };
                insert_at(recv, before.unwrap_or(usize::MAX), &new);
                js.dirty.set(true);
                Ok(Value::DomNode(new))
            },
        )),
        "replaceChild" => Ok(dom_method(
            "replaceChild",
            node,
            js,
            |_it, recv, js, args| {
                let new = first_node(js, args.first(), "replaceChild")?;
                let old = arg_node(args.get(1))?.ok_or_else(|| {
                    "TypeError: Failed to execute 'replaceChild' on 'Node': parameter 2 is not of \
                 type 'Node'."
                        .to_string()
                })?;
                let index = child_index(recv, &old).ok_or_else(|| {
                    "NotFoundError: The node to be replaced is not a child of this node."
                        .to_string()
                })?;
                reject_cycle(&new, recv)?;
                // removing `old` shifts what comes after it in the same parent
                let earlier_sibling = parent_of(&new).is_some_and(|p| Rc::ptr_eq(&p, recv))
                    && child_index(recv, &new).is_some_and(|i| i < index);
                uf_dom::remove_child(recv, &old);
                insert_at(recv, if earlier_sibling { index - 1 } else { index }, &new);
                js.dirty.set(true);
                Ok(Value::DomNode(old))
            },
        )),
        "removeChild" => Ok(dom_method(
            "removeChild",
            node,
            js,
            |_it, recv, js, args| {
                let child = arg_node(args.first())?
                    .ok_or_else(|| "removeChild expects a node".to_string())?;
                uf_dom::remove_child(recv, &child);
                js.dirty.set(true);
                Ok(Value::DomNode(child))
            },
        )),
        "replaceChildren" | "append" | "prepend" => {
            let replacing = key == "replaceChildren";
            let prepending = key == "prepend";
            Ok(dom_method(key, node, js, move |_it, recv, js, args| {
                let children = arg_nodes(js, &args, true)?;
                for child in &children {
                    reject_cycle(child, recv)?;
                }
                if replacing {
                    uf_dom::truncate_children(recv);
                }
                for (i, child) in children.iter().enumerate() {
                    let index = if prepending { i } else { usize::MAX };
                    insert_at(recv, index, child);
                }
                js.dirty.set(true);
                Ok(Value::Undefined)
            }))
        }
        "remove" => Ok(dom_method("remove", node, js, |_it, recv, js, _args| {
            if let Some(parent) = parent_of(recv) {
                uf_dom::remove_child(&parent, recv);
                js.dirty.set(true);
            }
            Ok(Value::Undefined)
        })),
        "before" | "after" => {
            let after = key == "after";
            Ok(dom_method(key, node, js, move |_it, recv, js, args| {
                let Some(parent) = parent_of(recv) else {
                    return Ok(Value::Undefined);
                };
                let children = arg_nodes(js, &args, true)?;
                for child in &children {
                    reject_cycle(child, &parent)?;
                }
                let Some(mut index) = child_index(&parent, recv) else {
                    return Ok(Value::Undefined);
                };
                if after {
                    index += 1;
                }
                for (i, child) in children.iter().enumerate() {
                    insert_at(&parent, index + i, child);
                }
                js.dirty.set(true);
                Ok(Value::Undefined)
            }))
        }
        "contains" => Ok(dom_method("contains", node, js, |_it, recv, _js, args| {
            Ok(Value::Bool(
                arg_node(args.first())?.is_some_and(|n| contains_node(recv, &n)),
            ))
        })),
        "hasChildNodes" => Ok(dom_method(
            "hasChildNodes",
            node,
            js,
            |_it, recv, _js, _args| Ok(Value::Bool(!recv.borrow().children.is_empty())),
        )),
        "cloneNode" => Ok(dom_method("cloneNode", node, js, |_it, recv, _js, args| {
            let deep = args.first().map(|v| v.truthy()).unwrap_or(false);
            Ok(Value::DomNode(clone_node(recv, deep)))
        })),
        "matches" | "closest" => {
            let upward = key == "closest";
            Ok(dom_method(key, node, js, move |_it, recv, _js, args| {
                let selectors = parse_selector_list(&arg_str(&args, 0))?;
                if !upward {
                    return Ok(Value::Bool(selector_matches(recv, &selectors)));
                }
                Ok(closest(recv, &selectors)
                    .map(Value::DomNode)
                    .unwrap_or(Value::Null))
            }))
        }
        "querySelector" => Ok(dom_method(
            "querySelector",
            node,
            js,
            move |_it, recv, _js, args| {
                let found = query_one(recv, &arg_str(&args, 0))?;
                Ok(found.map(Value::DomNode).unwrap_or(Value::Null))
            },
        )),
        "querySelectorAll" => Ok(dom_method(
            "querySelectorAll",
            node,
            js,
            move |_it, recv, _js, args| Ok(nodes(query_all(recv, &arg_str(&args, 0))?)),
        )),
        "getElementsByTagName" => Ok(dom_method(
            "getElementsByTagName",
            node,
            js,
            |_it, recv, _js, args| Ok(nodes(by_tag_name(recv, &arg_str(&args, 0)))),
        )),
        "getElementsByClassName" => Ok(dom_method(
            "getElementsByClassName",
            node,
            js,
            |_it, recv, _js, args| Ok(nodes(by_class_names(recv, &arg_str(&args, 0)))),
        )),
        "addEventListener" => Ok(dom_method(
            "addEventListener",
            node,
            js,
            |_it, recv, js, args| {
                let (kind, func, opts) = listen_args(&args);
                add_listener(js, TargetKey::Node(recv.borrow().id), kind, func, opts);
                Ok(Value::Undefined)
            },
        )),
        "removeEventListener" => Ok(dom_method(
            "removeEventListener",
            node,
            js,
            |_it, recv, js, args| {
                let (kind, func, _) = listen_args(&args);
                let capture = args.get(2).and_then(removal_capture);
                remove_listener(js, TargetKey::Node(recv.borrow().id), kind, &func, capture);
                Ok(Value::Undefined)
            },
        )),
        "dispatchEvent" => Ok(dom_method(
            "dispatchEvent",
            node,
            js,
            |it, recv, js, args| {
                let event = arg_event(args.first())?;
                let target = EventTarget::Node(recv.clone());
                Ok(dispatch_given(it, js, &event, &target))
            },
        )),
        "focus" => Ok(dom_method("focus", node, js, |it, recv, js, _args| {
            if is_focusable(recv) {
                change_focus(it, js, Some(recv));
            }
            Ok(Value::Undefined)
        })),
        "blur" => Ok(dom_method("blur", node, js, |it, recv, js, _args| {
            let focused = js.focus.borrow().to_owned();
            if focused.is_some_and(|f| Rc::ptr_eq(&f, recv)) {
                change_focus(it, js, None);
            }
            Ok(Value::Undefined)
        })),
        "click" => Ok(dom_method("click", node, js, |it, recv, js, _args| {
            click_element(it, js, recv);
            Ok(Value::Undefined)
        })),
        "getBoundingClientRect" => {
            let browser = browser.clone();
            Ok(dom_method(
                "getBoundingClientRect",
                node,
                js,
                move |_it, recv, js, _args| {
                    let rect = measure(&browser, js, |b| b.client_rect(recv)).unwrap_or_default();
                    Ok(rect_object(rect))
                },
            ))
        }
        "scrollIntoView" => {
            let browser = browser.clone();
            Ok(dom_method(
                "scrollIntoView",
                node,
                js,
                move |_it, recv, js, _args| {
                    {
                        let mut b = browser.borrow_mut();
                        fresh_layout(&mut b, js);
                        if let Some(g) = b.geometry(recv) {
                            let top = f64::from(g.border.y);
                            let bottom = f64::from(g.border.y + g.border.h);
                            let current = f64::from(b.scroll_css());
                            let view = f64::from(b.page_view_h()) / f64::from(b.css_scale());
                            // already in view: stay; else align its top with the viewport
                            if top < current || bottom > current + view {
                                b.set_scroll_css(top);
                            }
                        }
                    }
                    js.repaint.set(true);
                    Ok(Value::Undefined)
                },
            ))
        }
        // unknown properties reflect the element's attributes (href, src, alt, ...)
        _ => Ok(uf_dom::attr(node, &key.to_ascii_lowercase())
            .map(Value::Str)
            .unwrap_or(Value::Undefined)),
    }
}

/// The single `Node` argument of `appendChild`/`insertBefore`/`replaceChild`.
fn first_node(js: &JsState, arg: Option<&Value>, method: &str) -> Result<NodeRef, String> {
    let head = arg.cloned().unwrap_or(Value::Undefined);
    arg_nodes(js, std::slice::from_ref(&head), false)?
        .into_iter()
        .next()
        .ok_or_else(|| format!("TypeError: Failed to execute '{method}' on 'Node': parameter 1 is not of type 'Node'."))
}

fn node_set(
    node: &NodeRef,
    key: &str,
    value: Value,
    browser: &BrowserRef,
    js: &JsState,
) -> Result<(), String> {
    let document = is_document_node(node);
    if let Some(kind) = key.strip_prefix("on").filter(|k| !k.is_empty()) {
        // elements and the document carry `on*` handlers
        if !uf_dom::is_element(node) && !document {
            return Ok(());
        }
        // `el.onclick = fn` replaces the previous handler; anything that is
        // not callable (null included) clears it
        let handler = match value {
            Value::Null | Value::Undefined => Value::Null,
            Value::Function(_) | Value::Native(_) | Value::Object(_) => value,
            _ => Value::Null,
        };
        js.note_type(kind);
        js.prop_handlers
            .borrow_mut()
            .insert((node.borrow().id, kind.to_string()), handler);
        return Ok(());
    }
    if document {
        document_set(key, value, browser, js);
        return Ok(());
    }
    match key {
        "textContent" | "innerText" | "data" | "nodeValue" => {
            set_text_content(node, &value.str_value());
            js.dirty.set(true);
        }
        "innerHTML" => {
            if uf_dom::is_element(node) || matches!(node.borrow().kind, NodeKind::Document) {
                let fragment = uf_html::parse_fragment(&value.str_value());
                for n in &fragment {
                    js.note_inline(n);
                }
                uf_dom::truncate_children(node);
                for n in fragment {
                    uf_dom::append_child(node, n);
                }
                js.dirty.set(true);
            }
        }
        "id" => set_attr_and_dirty(node, "id", &value.str_value(), js),
        "className" => set_attr_and_dirty(node, "class", &value.str_value(), js),
        "style" => set_attr_and_dirty(node, "style", value.str_value().trim(), js),
        // boolean attributes: any other value than false sets them
        "hidden" | "disabled" | "checked" | "selected" | "readOnly" | "required" | "multiple"
        | "open" => {
            let name = key.to_ascii_lowercase();
            if value.truthy() {
                set_attr_and_dirty(node, &name, "", js);
            } else {
                remove_attribute(node, &name, js);
            }
        }
        "tabIndex" => set_attr_and_dirty(node, "tabindex", &uf_js::fmt_num(value.num()), js),
        "scrollTop" | "scrollLeft" => {
            if key == "scrollTop" {
                // the page scroll, as `document.documentElement.scrollTop` sees
                // it, or where a scroll container's content is scrolled to
                if matches!(uf_dom::tag_name(node).as_str(), "html" | "body") {
                    browser.borrow_mut().set_scroll_css(value.num());
                    publish_scroll(&js.window_obj, browser);
                } else {
                    browser
                        .borrow_mut()
                        .set_element_scroll_css(node, value.num());
                }
                js.repaint.set(true);
            }
        }
        // common reflected attributes: el.href = "...", el.value = "...", ...
        _ => {
            if REFLECTED.contains(&key) {
                set_attr_and_dirty(node, key, &value.str_value(), js);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- globals

/// `addEventListener`, `removeEventListener` and `dispatchEvent` on the
/// window (the document has them like every node).
fn target_methods(target: &Object, key: TargetKey, js: &JsRef) {
    for name in ["addEventListener", "removeEventListener", "dispatchEvent"] {
        let js = js.clone();
        let key = key.clone();
        target.borrow_mut().set(
            name,
            native(name, move |it, args| {
                let state = js.borrow();
                match name {
                    "addEventListener" => {
                        let (kind, func, opts) = listen_args(&args);
                        add_listener(&state, key.clone(), kind, func, opts);
                        Ok(Value::Undefined)
                    }
                    "removeEventListener" => {
                        let (kind, func, _) = listen_args(&args);
                        let capture = args.get(2).and_then(removal_capture);
                        remove_listener(&state, key.clone(), kind, &func, capture);
                        Ok(Value::Undefined)
                    }
                    _ => {
                        let event = arg_event(args.first())?;
                        let target = match key {
                            TargetKey::Document => EventTarget::Document,
                            _ => EventTarget::Window,
                        };
                        Ok(dispatch_given(it, &state, &event, &target))
                    }
                }
            }),
        );
    }
}

/// What an event constructor copies out of its `init` dictionary.
const INIT_KEYS: &[&str] = &[
    "bubbles",
    "cancelable",
    "composed",
    "detail",
    "clientX",
    "clientY",
    "screenX",
    "screenY",
    "button",
    "buttons",
    "ctrlKey",
    "altKey",
    "shiftKey",
    "metaKey",
    "key",
    "code",
    "keyCode",
    "charCode",
    "which",
    "repeat",
    "deltaX",
    "deltaY",
    "deltaZ",
    "deltaMode",
];

/// The `Event`, `CustomEvent`, `MouseEvent` and `KeyboardEvent` constructors.
fn event_ctor(name: &'static str, js: &JsRef, defaults: Vec<(&'static str, Value)>) -> Value {
    let js = js.clone();
    native(name, move |_it, args| {
        let o = Object::default();
        {
            let mut p = o.borrow_mut();
            p.set("type", text(arg_str(&args, 0)));
            for flag in [
                "bubbles",
                "cancelable",
                "composed",
                "isTrusted",
                "defaultPrevented",
            ] {
                p.set(flag, Value::Bool(false));
            }
            for null in ["target", "srcElement", "currentTarget", "relatedTarget"] {
                p.set(null, Value::Null);
            }
            p.set("eventPhase", Value::Num(0.0));
            p.set("detail", Value::Num(0.0));
            p.set("timeStamp", Value::Num(js.borrow().now_ms()));
            for (k, v) in &defaults {
                p.set(k, v.clone());
            }
            if let Some(Value::Object(init)) = args.get(1) {
                for k in INIT_KEYS {
                    let v = init.borrow().get(k);
                    if !matches!(v, Value::Undefined) {
                        p.set(k, v);
                    }
                }
            }
        }
        event_methods(&o);
        Ok(Value::Object(o))
    })
}

/// `getComputedStyle(el)`: on a layout that reflects what the script changed.
fn computed_style_native(name: &'static str, browser: &BrowserRef, js: &JsRef) -> Value {
    let browser = browser.clone();
    let js = js.clone();
    native(name, move |_it, args| {
        let Some(Value::DomNode(el)) = args.first() else {
            return Err("TypeError: parameter 1 is not of type 'Element'.".into());
        };
        let (style, root_font, used) = {
            let state = js.borrow();
            (
                measure(&browser, &state, |b| {
                    b.computed_style(el).unwrap_or_default()
                }),
                measure(&browser, &state, |b| b.root_font()),
                measure(&browser, &state, |b| {
                    b.geometry(el)
                        .filter(|g| g.own_box)
                        .map(|g| (g.content.w, g.content.h))
                }),
            )
        };
        Ok(Value::Object(style_object(&style, root_font, used)))
    })
}

/// `scrollTo`/`scroll`/`scrollBy`: `(x, y)`, or `{ left, top }`.
fn scroll_native(name: &'static str, by: bool, browser: &BrowserRef, js: &JsRef) -> Value {
    let browser = browser.clone();
    let js = js.clone();
    native(name, move |_it, args| {
        // `scrollTo(x, y)`, or `scrollTo({ left, top })`; the page scrolls
        // vertically only
        let top = match args.first() {
            Some(Value::Object(o)) => o.borrow().get("top").num(),
            _ => args.get(1).map(|v| v.num()).unwrap_or(0.0),
        };
        let top = if top.is_nan() { 0.0 } else { top };
        {
            let mut b = browser.borrow_mut();
            let target = if by {
                f64::from(b.scroll_css()) + top
            } else {
                top
            };
            b.set_scroll_css(target);
        }
        publish_scroll(&js.borrow().window_obj, &browser);
        js.borrow().repaint.set(true);
        Ok(Value::Undefined)
    })
}

/// Tell the page where the page is scrolled, as `window.scrollY` reports it,
/// without waiting for the next turn to publish it.
fn publish_scroll(window: &Object, browser: &BrowserRef) {
    let y = f64::from(browser.borrow().scroll_css());
    let mut w = window.borrow_mut();
    w.set("scrollY", Value::Num(y));
    w.set("pageYOffset", Value::Num(y));
}

fn install_globals(js: &JsRef, browser: &BrowserRef) {
    let g = js.borrow().interp.borrow().global.clone();
    // `document` is the document node; until a page loads, an empty one
    let document = Value::DomNode(js.borrow().no_document.clone());
    let window = js.borrow().window_obj.clone();
    let location = Object::default();

    // ---- window
    {
        let mut w = window.borrow_mut();
        w.set("innerWidth", Value::Num(0.0));
        w.set("innerHeight", Value::Num(0.0));
        w.set("document", document.clone());
        w.set("location", Value::Object(location.clone()));
        // `assign`, `replace`, `reload`
        for (name, method) in crate::web::location_methods(js) {
            location.borrow_mut().set(name, method);
        }
        // the window is its own `self`, `top`, `parent` and `frames`
        for alias in ["self", "window", "top", "parent", "frames"] {
            w.set(alias, Value::Object(window.clone()));
        }
        w.set("navigator", Value::Object(navigator()));
        w.set("performance", Value::Object(performance(js)));
    }
    target_methods(&window, TargetKey::Window, js);
    {
        let mut w = window.borrow_mut();
        w.set(
            "getComputedStyle",
            computed_style_native("getComputedStyle", browser, js),
        );
        for name in ["scrollTo", "scroll"] {
            w.set(name, scroll_native(name, false, browser, js));
        }
        w.set("scrollBy", scroll_native("scrollBy", true, browser, js));
        let noop = native("focus", |_it, _args| Ok(Value::Undefined));
        w.set("focus", noop.clone());
        w.set("blur", noop);
    }

    // ---- timers (on the globals and on the window)
    let timer = |name: &'static str, every: bool, cancel: bool| {
        let js = js.clone();
        native(name, move |_it, args| {
            let state = js.borrow();
            if cancel {
                state.cancel_timer(args.first().map(|v| v.num()).unwrap_or(-1.0));
                return Ok(Value::Undefined);
            }
            let delay = args
                .get(1)
                .map(|v| v.num())
                .unwrap_or(if every { 1000.0 } else { 0.0 });
            let interval = if every { Some(delay) } else { None };
            let id = state.set_timer(first_arg(&args), delay, interval, false);
            Ok(Value::Num(id as f64))
        })
    };
    let timers = [
        timer("setTimeout", false, false),
        timer("setInterval", true, false),
        timer("clearTimeout", false, true),
        timer("clearInterval", true, true),
    ];
    let frame = {
        let js = js.clone();
        native("requestAnimationFrame", move |_it, args| {
            // one frame: the callback runs on the next turn with the time in ms
            let id = js.borrow().set_timer(first_arg(&args), 16.0, None, true);
            Ok(Value::Num(id as f64))
        })
    };
    let cancel_frame = timers[2].clone();
    for (name, value) in [
        ("setTimeout", &timers[0]),
        ("setInterval", &timers[1]),
        ("clearTimeout", &timers[2]),
        ("clearInterval", &timers[3]),
        ("requestAnimationFrame", &frame),
        ("cancelAnimationFrame", &cancel_frame),
    ] {
        g.declare(name, value.clone());
        window.borrow_mut().set(name, value.clone());
    }

    // ---- events
    let mods = [
        ("ctrlKey", Value::Bool(false)),
        ("altKey", Value::Bool(false)),
        ("shiftKey", Value::Bool(false)),
        ("metaKey", Value::Bool(false)),
    ];
    let mut mouse: Vec<(&'static str, Value)> = [
        ("clientX", 0.0),
        ("clientY", 0.0),
        ("screenX", 0.0),
        ("screenY", 0.0),
        ("button", 0.0),
        ("buttons", 0.0),
    ]
    .into_iter()
    .map(|(k, v)| (k, Value::Num(v)))
    .collect();
    let mut key: Vec<(&'static str, Value)> = mods.to_vec();
    mouse.extend(mods);
    key.push(("repeat", Value::Bool(false)));
    key.push(("keyCode", Value::Num(0.0)));
    key.push(("charCode", Value::Num(0.0)));
    key.push(("key", text("")));
    key.push(("code", text("")));
    for (name, defaults) in [
        ("Event", Vec::new()),
        ("CustomEvent", vec![("detail", Value::Null)]),
        ("MouseEvent", mouse),
        ("KeyboardEvent", key),
    ] {
        let ctor = event_ctor(name, js, defaults);
        g.declare(name, ctor.clone());
        window.borrow_mut().set(name, ctor);
    }

    g.declare("document", document);
    g.declare("window", Value::Object(window.clone()));
    g.declare("location", Value::Object(location));
    g.declare("navigator", prop(&window, "navigator"));
    g.declare("performance", prop(&window, "performance"));
    g.declare("getComputedStyle", prop(&window, "getComputedStyle"));
    crate::net::install(js);
    crate::web::install(js);
    crate::images::install(js);
}

fn navigator() -> Object {
    let o = Object::default();
    {
        let mut p = o.borrow_mut();
        p.set(
            "userAgent",
            text(concat!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) ultrafast/",
                env!("CARGO_PKG_VERSION")
            )),
        );
        p.set("language", text("en-US"));
        p.set(
            "languages",
            Value::Array(Array::new(vec![text("en-US"), text("en")])),
        );
        p.set("platform", text("Win32"));
        p.set("cookieEnabled", Value::Bool(true));
        p.set("onLine", Value::Bool(true));
        p.set("hardwareConcurrency", Value::Num(8.0));
    }
    o
}

fn performance(js: &JsRef) -> Object {
    let now = {
        let js = js.clone();
        native("now", move |_it, _args| {
            Ok(Value::Num(js.borrow().now_ms()))
        })
    };
    let o = Object::default();
    {
        let mut p = o.borrow_mut();
        p.set("now", now);
        p.set("timing", Value::Object(Object::default()));
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::find_layout_box;
    use uf_css::{Length, LengthUnit};
    use uf_layout::{CanvasOp, CanvasTextAlign, GradientKind, Matrix, PaintStyle};

    macro_rules! assert_near {
        ($a:expr, $b:expr) => {
            assert!(near($a, $b), "{} is not {}", $a, $b)
        };
    }

    fn dom(html: &str) -> NodeRef {
        uf_html::parse_document(html)
    }

    /// The element with `id` under `root`.
    fn by_id(root: &NodeRef, id: &str) -> NodeRef {
        uf_dom::find_by_id(root, id).unwrap_or_else(|| panic!("no #{id} in the document"))
    }

    fn tags(list: &[NodeRef]) -> Vec<String> {
        list.iter().map(uf_dom::tag_name).collect()
    }

    fn ids(list: &[NodeRef]) -> Vec<String> {
        list.iter()
            .map(|n| uf_dom::attr(n, "id").unwrap_or_default())
            .collect()
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn obj(pairs: &[(&str, Value)]) -> Value {
        let o = Object::default();
        for (k, v) in pairs {
            o.borrow_mut().set(k, v.clone());
        }
        Value::Object(o)
    }

    fn same(found: Option<NodeRef>, want: &NodeRef) -> bool {
        found.is_some_and(|f| Rc::ptr_eq(&f, want))
    }

    // ---- events

    #[test]
    fn event_path_goes_window_document_ancestors_then_target() {
        let doc = dom("<div id=\"a\"><span id=\"b\"><b id=\"c\"></b></span></div>");
        let names = |path: &[EventTarget]| -> Vec<String> {
            path.iter()
                .map(|stop| match stop {
                    EventTarget::Window => "window".to_string(),
                    EventTarget::Document => "document".to_string(),
                    EventTarget::Node(n) => match uf_dom::attr(n, "id") {
                        Some(id) if !id.is_empty() => format!("{}#{id}", uf_dom::tag_name(n)),
                        _ => uf_dom::tag_name(n),
                    },
                })
                .collect()
        };
        let c = by_id(&doc, "c");
        assert_eq!(
            names(&event_path(&EventTarget::Node(c.clone()))),
            ["window", "document", "html", "body", "div#a", "span#b", "b#c"]
        );
        assert_eq!(names(&event_path(&EventTarget::Window)), ["window"]);
        assert_eq!(
            names(&event_path(&EventTarget::Document)),
            ["window", "document"]
        );
        // outside the document: only the element's own ancestors
        let loose = Node::element("p");
        let span = Node::element("span");
        uf_dom::append_child(&loose, span.clone());
        assert_eq!(names(&event_path(&EventTarget::Node(span))), ["p", "span"]);
        // a text node is not a target: its element is
        let text = Node::text("hi");
        uf_dom::append_child(&c, text.clone());
        assert!(matches!(
            EventTarget::element(&text),
            EventTarget::Node(n) if Rc::ptr_eq(&n, &c)
        ));
    }

    #[test]
    fn event_phases_capture_target_then_bubble() {
        let full: Vec<(usize, u8)> = vec![(0, 1), (1, 1), (2, 1), (3, 2), (2, 3), (1, 3), (0, 3)];
        assert_eq!(event_phases(4, true), full);
        assert_eq!(event_phases(4, false), [(0, 1), (1, 1), (2, 1), (3, 2)]);
        assert_eq!(event_phases(1, true), [(0, 2)]);
        assert_eq!(event_phases(2, true), [(0, 1), (1, 2), (0, 3)]);
        assert!(event_phases(0, true).is_empty());
    }

    #[test]
    fn event_types_bubble_and_cancel_as_in_a_browser() {
        for kind in ["click", "keydown", "mousedown", "mouseover", "wheel"] {
            assert_eq!(event_flags(kind), (true, true), "{kind}");
        }
        assert_eq!(event_flags("input"), (true, false));
        assert_eq!(event_flags("scroll"), (true, false));
        for kind in [
            "load",
            "DOMContentLoaded",
            "resize",
            "focus",
            "blur",
            "something-custom",
        ] {
            assert_eq!(event_flags(kind), (false, false), "{kind}");
        }
    }

    #[test]
    fn listen_options_come_from_a_boolean_or_a_dictionary() {
        assert_eq!(
            parse_listen_options(&Value::Bool(true)),
            ListenOptions {
                capture: true,
                once: false,
                passive: None
            }
        );
        assert_eq!(
            parse_listen_options(&Value::Undefined),
            ListenOptions::default()
        );
        let dict = obj(&[
            ("capture", Value::Num(1.0)),
            ("once", Value::Bool(true)),
            ("passive", Value::Bool(true)),
        ]);
        assert_eq!(
            parse_listen_options(&dict),
            ListenOptions {
                capture: true,
                once: true,
                passive: Some(true)
            }
        );
        assert_eq!(removal_capture(&Value::Bool(true)), Some(true));
        assert_eq!(removal_capture(&Value::Undefined), None);
        assert_eq!(removal_capture(&dict), Some(true));
        let (kind, func, opts) = listen_args(&[text("click"), Value::Null, Value::Bool(true)]);
        assert_eq!((kind.as_str(), opts.capture), ("click", true));
        assert!(matches!(func, Value::Null));
        assert!(passive_by_default(&TargetKey::Window, "wheel"));
        assert!(passive_by_default(&TargetKey::Document, "touchmove"));
        assert!(!passive_by_default(&TargetKey::Node(7), "wheel"));
        assert!(!passive_by_default(&TargetKey::Document, "click"));
    }

    // ---- keyboard

    fn key(label: KeyLabel, physical: Option<&str>, typed: Option<&str>, m: Modifiers) -> KeyInfo {
        key_info(label, physical, typed, m, false)
    }

    #[test]
    fn key_names_follow_the_browser() {
        let plain = Modifiers::default();
        let a = key(KeyLabel::Character("a"), Some("KeyA"), Some("a"), plain);
        assert_eq!((a.key.as_str(), a.code.as_str()), ("a", "KeyA"));
        assert_near!(a.key_code, 65.0);
        assert_eq!(keypress(&a), Some(("a".to_string(), 97.0)));
        // the platform already applied Shift: the key is the typed character
        let shifted = key(
            KeyLabel::Character("A"),
            Some("KeyA"),
            Some("A"),
            Modifiers {
                shift: true,
                ..plain
            },
        );
        assert_eq!(shifted.key, "A");
        // a command combo reports the unmodified key and types nothing
        let ctrl = key(
            KeyLabel::Character("C"),
            Some("KeyC"),
            None,
            Modifiers {
                ctrl: true,
                ..plain
            },
        );
        assert_eq!((ctrl.key.as_str(), ctrl.character), ("c", None));
        assert!(keypress(&ctrl).is_none());
        let enter = key(KeyLabel::Named("Enter"), Some("Enter"), Some("\r"), plain);
        assert_eq!((enter.key.as_str(), enter.character), ("Enter", Some('\r')));
        assert_near!(enter.key_code, 13.0);
        assert_eq!(keypress(&enter), Some(("Enter".to_string(), 13.0)));
        let space = key(KeyLabel::Named("Space"), Some("Space"), Some(" "), plain);
        assert_eq!(space.key, " ");
        assert_near!(space.key_code, 32.0);
        let meta = key(KeyLabel::Named("Super"), Some("SuperLeft"), None, plain);
        assert_eq!(
            (meta.key.as_str(), meta.code.as_str()),
            ("Meta", "MetaLeft")
        );
        let unknown = key(KeyLabel::Unidentified, None, None, plain);
        assert_eq!(
            (unknown.key.as_str(), unknown.code.as_str()),
            ("Unidentified", "Unidentified")
        );
        // the same key held down repeats
        let again = key_info(
            KeyLabel::Character("a"),
            Some("KeyA"),
            Some("a"),
            plain,
            true,
        );
        assert!(again.repeat);
        assert!(!a.repeat);
        let event = EventInit::key("keydown", EventTarget::Window, &a);
        let fields: Vec<&str> = event.data.iter().map(|(k, _)| k.as_str()).collect();
        for name in [
            "key", "code", "keyCode", "which", "charCode", "repeat", "shiftKey",
        ] {
            assert!(fields.contains(&name), "{name}");
        }
    }

    #[test]
    fn legacy_key_codes_match_the_old_tables() {
        for (code, want) in [
            ("KeyA", 65.0),
            ("KeyZ", 90.0),
            ("Digit0", 48.0),
            ("Digit9", 57.0),
            ("Numpad0", 96.0),
            ("Numpad9", 105.0),
            ("Backspace", 8.0),
            ("Tab", 9.0),
            ("Enter", 13.0),
            ("NumpadEnter", 13.0),
            ("ShiftLeft", 16.0),
            ("ControlRight", 17.0),
            ("AltLeft", 18.0),
            ("Escape", 27.0),
            ("Space", 32.0),
            ("PageUp", 33.0),
            ("PageDown", 34.0),
            ("End", 35.0),
            ("Home", 36.0),
            ("ArrowLeft", 37.0),
            ("ArrowUp", 38.0),
            ("ArrowRight", 39.0),
            ("ArrowDown", 40.0),
            ("Insert", 45.0),
            ("Delete", 46.0),
            ("MetaLeft", 91.0),
            ("NumpadAdd", 107.0),
            ("NumpadSubtract", 109.0),
            ("NumpadDecimal", 110.0),
            ("NumpadDivide", 111.0),
            ("F1", 112.0),
            ("F12", 123.0),
            ("F24", 135.0),
            ("NumLock", 144.0),
            ("Semicolon", 186.0),
            ("Equal", 187.0),
            ("Comma", 188.0),
            ("Minus", 189.0),
            ("Period", 190.0),
            ("Slash", 191.0),
            ("Backquote", 192.0),
            ("BracketLeft", 219.0),
            ("Backslash", 220.0),
            ("BracketRight", 221.0),
            ("Quote", 222.0),
            // nothing legacy to report
            ("IntlRo", 0.0),
            ("F25", 0.0),
            ("Unidentified", 0.0),
        ] {
            assert_near!(legacy_key_code(code), want);
        }
        assert_eq!(key_code_name("SuperLeft"), "MetaLeft");
        assert_eq!(key_code_name("SuperRight"), "MetaRight");
        assert_eq!(key_code_name("KeyA"), "KeyA");
    }

    // ---- pointer

    #[test]
    fn pointer_fields_tell_client_page_and_offset_coordinates() {
        let pointer = PointerAttrs {
            client_x: 10.5,
            client_y: 20.0,
            screen_x: 110.5,
            screen_y: 164.0,
            scroll_x: 0.0,
            scroll_y: 300.0,
            target_origin: Some((10.0, 18.0)),
            button: 0.0,
            buttons: 1,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            delta: Some((0.0, -48.0)),
        };
        let fields: HashMap<String, String> = pointer_fields(&pointer)
            .into_iter()
            .map(|(k, v)| (k, v.str_value()))
            .collect();
        for (name, want) in [
            ("clientX", "10.5"),
            ("clientY", "20"),
            ("pageX", "10.5"),
            ("pageY", "320"),
            ("screenX", "110.5"),
            ("screenY", "164"),
            ("offsetX", "0.5"),
            ("offsetY", "2"),
            ("button", "0"),
            ("buttons", "1"),
            ("shiftKey", "true"),
            ("ctrlKey", "false"),
            ("deltaY", "-48"),
            ("deltaMode", "0"),
        ] {
            assert_eq!(fields[name], want, "{name}");
        }
        // no wheel travel, no delta fields
        let plain: Vec<String> = pointer_fields(&PointerAttrs::default())
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert!(plain.iter().all(|k| !k.starts_with("delta")));
        let (x, y) = client_point(200.0, 144.0, 2.0, 44.0);
        assert_near!(x, 100.0);
        assert_near!(y, 28.0);
        let click = EventInit::pointer("click", EventTarget::Window, &PointerAttrs::default());
        let detail = click
            .data
            .iter()
            .find(|(k, _)| k == "detail")
            .map(|(_, v)| v.clone());
        assert_eq!(detail, Some(Value::Num(1.0)));
    }

    // ---- classList

    #[test]
    fn class_list_edits_the_class_attribute() {
        assert_eq!(class_tokens("  a   b ").join(","), "a,b");
        assert_eq!(class_tokens("a  b\tc\nd").join(","), "a,b,c,d");
        assert_eq!(class_add("a b", &["b", "c"]).unwrap(), "a b c");
        assert_eq!(class_add("", &["x"]).unwrap(), "x");
        assert!(class_add("a", &["a b"]).is_err());
        assert!(class_add("a", &[""]).is_err());
        assert_eq!(class_remove("a b c", &["b", "zz"]).unwrap(), "a c");
        assert_eq!(class_remove("a b", &["a", "b"]).unwrap(), "");
        assert_eq!(
            class_toggle("a b", "a", None).unwrap(),
            ("b".to_string(), false)
        );
        assert_eq!(
            class_toggle("a b", "c", None).unwrap(),
            ("a b c".to_string(), true)
        );
        assert_eq!(
            class_toggle("a", "a", Some(true)).unwrap(),
            ("a".to_string(), true)
        );
        assert_eq!(
            class_toggle("a", "b", Some(false)).unwrap(),
            ("a".to_string(), false)
        );
        assert!(class_toggle("a", "b c", None).is_err());
        assert!(class_contains("a b", "b"));
        assert!(!class_contains("a b", "a b"));
        assert!(!class_contains("a b", ""));
        assert!(is_class_token("btn-1"));
        assert!(!is_class_token("btn 1"));
    }

    // ---- dataset

    #[test]
    fn dataset_keys_map_to_data_attributes() {
        assert_eq!(
            dataset_attr("firstName").as_deref(),
            Some("data-first-name")
        );
        assert_eq!(dataset_attr("x2").as_deref(), Some("data-x2"));
        assert_eq!(dataset_attr("Age"), None);
        assert_eq!(dataset_attr("-x"), None);
        assert_eq!(dataset_attr("a b"), None);
        assert_eq!(dataset_key("data-first-name").as_deref(), Some("firstName"));
        assert_eq!(dataset_key("data-x2").as_deref(), Some("x2"));
        assert_eq!(dataset_key("data-a-b-c").as_deref(), Some("aBC"));
        assert_eq!(dataset_key("data-"), None);
        assert_eq!(dataset_key("href"), None);
    }

    // ---- inline style

    #[test]
    fn inline_style_edits_declarations() {
        let decls = parse_inline_style(
            "color: red; BACKGROUND : url(\"data:image/png;base64,AA==\") !IMPORTANT ; \
             margin : 0",
        );
        assert_eq!(decls.len(), 3);
        assert_eq!(
            decls[0],
            StyleDecl {
                name: "color".to_string(),
                value: "red".to_string(),
                important: false
            }
        );
        assert_eq!(decls[1].name, "background");
        assert!(decls[1].important);
        assert_eq!(decls[1].value, "url(\"data:image/png;base64,AA==\")");
        assert_eq!(decls[2].value, "0");
        // what is not a `name: value` pair is dropped
        assert!(parse_inline_style("color red; ; : x; width:").is_empty());
        assert!(parse_inline_style("").is_empty());

        let attr = style_set_prop("color: red", "background-color", "blue", false);
        assert_eq!(attr, "color: red; background-color: blue;");
        // an existing declaration is replaced where it stood
        let attr = style_set_prop(&attr, "color", "green", true);
        assert_eq!(attr, "color: green !important; background-color: blue;");
        let (attr, removed) = style_remove_prop(&attr, "background-color");
        assert_eq!(attr, "color: green !important;");
        assert_eq!(removed, Some(("blue".to_string(), false)));
        assert_eq!(
            style_get_prop(&attr, "color"),
            Some(("green".to_string(), true))
        );
        assert_eq!(style_get_prop(&attr, "width"), None);
        // removing what is not there changes nothing
        assert_eq!(
            style_remove_prop(&attr, "width"),
            ("color: green !important;".to_string(), None)
        );
        assert_eq!(
            style_item("color: red; width: 2px", 1).as_deref(),
            Some("width")
        );
        assert_eq!(style_item("color: red", 5), None);
        assert_eq!(
            serialize_inline_style(&parse_inline_style("a: 1; b: 2")),
            "a: 1; b: 2;"
        );
        // a `;` inside a string or a URL does not end the declaration
        let keep = parse_inline_style("background: url(\"data:image/png;base64,AA==\"); x: 1");
        assert_eq!(keep.len(), 2);
        assert_eq!(
            style_set_prop(
                "background: url(\"data:image/png;base64,AA==\")",
                "x",
                "1",
                false
            ),
            "background: url(\"data:image/png;base64,AA==\"); x: 1;"
        );
    }

    #[test]
    fn important_is_recognised_at_the_end_of_a_value() {
        assert_eq!(
            split_important("red  !important "),
            ("red".to_string(), true)
        );
        assert_eq!(split_important("!important"), (String::new(), true));
        assert_eq!(split_important("red"), ("red".to_string(), false));
        assert_eq!(
            split_important(" red !important; ".trim().trim_end_matches(';')),
            ("red".to_string(), true)
        );
        assert_eq!(
            split_important("important"),
            ("important".to_string(), false)
        );
    }

    #[test]
    fn property_names_are_css_names() {
        for name in [
            "color",
            "-webkit-transform",
            "--brand",
            "background-color",
            "-x",
        ] {
            assert!(is_css_property_name(name), "{name}");
        }
        for name in ["", "-", "2x", "background color", "1"] {
            assert!(!is_css_property_name(name), "{name:?}");
        }
    }

    #[test]
    fn camel_and_kebab_case_convert_both_ways() {
        assert_eq!(camel_to_kebab("backgroundColor"), "background-color");
        assert_eq!(camel_to_kebab("WebkitTransform"), "-webkit-transform");
        assert_eq!(camel_to_kebab("background-color"), "background-color");
        assert_eq!(camel_to_kebab("width"), "width");
        assert_eq!(kebab_to_camel("background-color"), "backgroundColor");
        assert_eq!(kebab_to_camel("-webkit-transform"), "WebkitTransform");
        assert_eq!(kebab_to_camel("width"), "width");
        for kebab in ["color", "margin-left", "border-top-width", "padding-left"] {
            assert_eq!(camel_to_kebab(&kebab_to_camel(kebab)), kebab);
        }
    }

    // ---- css text

    #[test]
    fn css_text_formats_like_get_computed_style() {
        assert_eq!(format_number(16.0), "16");
        assert_eq!(format_number(18.5), "18.5");
        assert_eq!(format_number(0.333333), "0.33");
        assert_eq!(format_number(-0.001), "0");
        assert_eq!(format_number(-12.25), "-12.25");
        assert_eq!(format_px(12.0), "12px");
        assert_eq!(format_color(Color::rgb(1, 2, 3)), "rgb(1, 2, 3)");
        assert_eq!(
            format_color(Color::rgba(255, 0, 0, 128)),
            "rgba(255, 0, 0, 0.5)"
        );
        assert_eq!(format_color(Color::TRANSPARENT), "rgba(0, 0, 0, 0)");
        let sum = |px: f32, percent: f32, em: f32| CalcLength {
            px,
            percent,
            em,
            rem: 0.0,
            vw: 0.0,
            vh: 0.0,
        };
        assert_eq!(calc_css(&sum(10.0, 0.0, 0.0), 16.0, 16.0), "10px");
        assert_eq!(calc_css(&sum(0.0, 50.0, 0.0), 16.0, 16.0), "50%");
        assert_eq!(
            calc_css(&sum(-20.0, 100.0, 0.0), 16.0, 16.0),
            "calc(-20px + 100%)"
        );
        // `em` resolves against the element's own font size
        assert_eq!(
            calc_css(&sum(0.0, 100.0, 2.0), 10.0, 16.0),
            "calc(20px + 100%)"
        );
        assert_eq!(calc_css(&CalcLength::ZERO, 16.0, 16.0), "0px");
        assert_eq!(
            calc_css(
                &CalcLength::from(Length(50.0, LengthUnit::Percent)),
                16.0,
                16.0
            ),
            "50%"
        );
    }

    #[test]
    fn style_object_reports_the_computed_style() {
        let style = ComputedStyle::default();
        let o = style_object(&style, 16.0, None);
        for (name, want) in [
            ("display", "inline"),
            ("color", "rgb(0, 0, 0)"),
            ("backgroundColor", "rgba(0, 0, 0, 0)"),
            ("fontSize", "16px"),
            ("fontWeight", "400"),
            ("fontFamily", "sans-serif"),
            ("lineHeight", "normal"),
            ("width", "auto"),
            ("height", "auto"),
            ("marginTop", "0px"),
            ("paddingLeft", "0px"),
            ("borderTopWidth", "0px"),
            ("borderTopStyle", "none"),
            ("visibility", "visible"),
            ("position", "static"),
            ("top", "auto"),
            ("opacity", "1"),
            ("zIndex", "auto"),
            ("overflow", "visible"),
            ("overflowX", "visible"),
            ("boxSizing", "content-box"),
            ("backgroundImage", "none"),
            ("maxWidth", "none"),
            ("textAlign", "left"),
            ("whiteSpace", "normal"),
            ("flexDirection", "row"),
            ("justifyContent", "flex-start"),
            ("flexGrow", "0"),
            ("flexShrink", "1"),
            ("flexBasis", "auto"),
            ("flexWrap", "nowrap"),
            ("order", "0"),
            ("alignItems", "stretch"),
            ("alignSelf", "auto"),
            ("alignContent", "stretch"),
        ] {
            assert_eq!(prop(&o, name), text(want), "{name}");
        }
        // laid out: the used width and height
        let laid = style_object(&ComputedStyle::default(), 16.0, Some((100.0, 20.5)));
        assert_eq!(prop(&laid, "width"), text("100px"));
        assert_eq!(prop(&laid, "height"), text("20.5px"));
        // what a page declares, as a browser reports it (shorthands split up)
        let p = Page::new(
            "<div id=\"x\" style=\"display: flex; flex: 2 0 100px; flex-wrap: wrap-reverse; order: 3; \
             align-self: flex-end; align-content: space-evenly; justify-content: space-around\"></div>",
        );
        for (name, want) in [
            ("flexGrow", "2"),
            ("flexShrink", "0"),
            ("flexBasis", "100px"),
            ("flexWrap", "wrap-reverse"),
            ("order", "3"),
            ("alignSelf", "flex-end"),
            ("alignContent", "space-evenly"),
            ("justifyContent", "space-around"),
            ("alignItems", "stretch"),
            ("flexDirection", "row"),
        ] {
            p.expect(
                &format!("getComputedStyle(document.getElementById('x')).{name}"),
                want,
            );
        }
        // `getPropertyValue` takes the CSS spelling
        let Value::Native(n) = prop(&laid, "getPropertyValue") else {
            panic!("getComputedStyle() has no getPropertyValue");
        };
        let mut it = Interp::new();
        assert_eq!(
            (n.f)(&mut it, vec![text("font-size")]).unwrap(),
            text("16px")
        );
        assert_eq!((n.f)(&mut it, vec![text("nope")]).unwrap(), text(""));
        assert_eq!((n.f)(&mut it, vec![]).unwrap(), text(""));
    }

    // ---- selectors

    const SELECTORS_HTML: &str = "<div id=\"main\" class=\"box big\"><p class=\"intro\">one</p>\
        <ul><li class=\"a\">1</li><li class=\"b\">2</li><li class=\"a b\">3</li></ul>\
        <p>two<span class=\"hi\">!</span></p><a href=\"/x\" class=\"link\">go</a>\
        <i data-x=\"a,b\">it</i></div>";

    #[test]
    fn selectors_query_a_document_like_a_browser() {
        let doc = dom(SELECTORS_HTML);
        let all = |selector: &str| tags(&query_all(&doc, selector).unwrap());
        assert_eq!(all("p"), ["p", "p"]);
        assert_eq!(all("#main p"), ["p", "p"]);
        assert_eq!(all(".box > p"), ["p", "p"]);
        assert_eq!(all("ul > li.a"), ["li", "li"]);
        assert_eq!(all("li.b"), ["li", "li"]);
        assert_eq!(all("div, a"), ["div", "a"]);
        assert_eq!(all("a[href]"), ["a"]);
        assert_eq!(all("[data-x=\"a,b\"]"), ["i"]);
        // document order decides, not the order of the selector list
        assert_eq!(all("a, div"), ["div", "a"]);
        assert_eq!(all(".nope"), Vec::<String>::new());
        // a pseudo-class this engine cannot evaluate never matches
        assert!(all(":hover").is_empty());
        assert!(all("p:hover").is_empty());
        assert_eq!(
            all("*").len(),
            uf_dom::walk(&doc)
                .iter()
                .filter(|n| uf_dom::is_element(n))
                .count()
        );
        // not a selector: the error `querySelector` throws
        assert!(query_all(&doc, "").is_err());
        assert!(query_all(&doc, "p,").is_err());
        assert!(parse_selector_list("").is_err());
        assert!(query_all(&doc, "p >> a").is_err());
        assert!(query_one(&doc, "nope").unwrap().is_none());
        // scoped to an element: its descendants, with every ancestor counted
        let main = by_id(&doc, "main");
        assert_eq!(
            tags(&query_all(&main, "ul li").unwrap()),
            ["li", "li", "li"]
        );
        assert!(query_all(&main, "div").unwrap().is_empty());
        let list = uf_dom::find_by_tag(&main, "ul").unwrap();
        assert_eq!(query_all(&list, "#main li").unwrap().len(), 3);
        // the element itself is never its own descendant
        let p = uf_dom::find_by_tag(&doc, "p").unwrap();
        assert!(query_all(&p, "p").unwrap().is_empty());
        // document order for `querySelector`
        let second = by_tag_name(&doc, "li").remove(1);
        assert!(same(
            query_one(&doc, "li.b").unwrap(),
            &uf_dom::find_by_class(&doc, "b").unwrap()
        ));
        assert!(!same(
            Some(second),
            &uf_dom::find_by_class(&doc, "a").unwrap()
        ));

        assert_eq!(tags(&by_tag_name(&doc, "LI")), ["li", "li", "li"]);
        assert_eq!(tags(&by_class_names(&doc, "a b")), ["li"]);
        assert_eq!(by_class_names(&doc, "box").len(), 1);
        assert!(by_tag_name(&main, "div").is_empty());
    }

    #[test]
    fn matches_and_closest_follow_the_full_tree() {
        let doc = dom(SELECTORS_HTML);
        let list = |selector: &str| parse_selector_list(selector).unwrap();
        let span = uf_dom::find_by_class(&doc, "hi").unwrap();
        assert!(selector_matches(&span, &list(".box p span")));
        assert!(!selector_matches(&span, &list(".box > span")));
        let link = uf_dom::find_by_class(&doc, "link").unwrap();
        assert!(selector_matches(&link, &list("a.link[href]")));
        assert!(same(closest(&link, &list(".big")), &by_id(&doc, "main")));
        assert!(same(closest(&link, &list("a")), &link));
        assert!(closest(&by_id(&doc, "main"), &list(".link")).is_none());
        // a list matches through any of its selectors
        let selectors = list("p, .link");
        assert!(selector_matches(
            &uf_dom::find_by_tag(&doc, "p").unwrap(),
            &selectors
        ));
        assert!(selector_matches(&link, &selectors));
        assert!(!selector_matches(&span, &selectors));
        // only elements match
        assert!(!selector_matches(&Node::text("x"), &list("*")));
        // a comma inside brackets or a function does not split the list
        assert_eq!(list("[data-x=\"a,b\"]").len(), 1);
        assert_eq!(list(":not(.a, .b), p").len(), 2);
        assert_eq!(split_outside("a, \"b,c\", d", ',').len(), 3);
        assert_eq!(split_outside("rgb(1, 2) ; x", ';').len(), 2);
    }

    // ---- focus

    const FOCUS_HTML: &str = "<a href=\"/\">home</a><p>text <button id=\"b\">go</button></p>\
        <input disabled><select><option>1</option></select><div tabindex=\"-1\">skip</div>\
        <div tabindex=\"0\" id=\"d\"></div><a>no href</a><textarea></textarea>\
        <div hidden tabindex=\"0\"></div><span tabindex=\"2\">later</span>";

    #[test]
    fn tab_order_visits_focusable_elements_in_document_order() {
        let doc = dom(FOCUS_HTML);
        let order = tab_order(&doc);
        assert_eq!(
            tags(&order),
            ["a", "button", "select", "div", "textarea", "span"]
        );
        assert_eq!(ids(&order), ["", "b", "", "d", "", ""]);
        // programmatic focus is wider than the Tab sequence
        let skipped = uf_dom::walk(&doc)
            .into_iter()
            .find(|n| uf_dom::attr(n, "tabindex").as_deref() == Some("-1"))
            .unwrap();
        assert!(is_focusable(&skipped));
        assert!(!in_tab_order(&skipped));
        let links = by_tag_name(&doc, "a");
        let hidden = uf_dom::walk(&doc)
            .into_iter()
            .find(|n| uf_dom::attr(n, "hidden").is_some())
            .unwrap();
        for not in [
            uf_dom::find_by_tag(&doc, "input").unwrap(),
            links[1].clone(),
            uf_dom::find_by_tag(&doc, "option").unwrap(),
            uf_dom::find_by_tag(&doc, "p").unwrap(),
            hidden,
            Node::text("x"),
            doc.clone(),
        ] {
            assert!(!is_focusable(&not), "{}", uf_dom::tag_name(&not));
        }
        assert!(is_focusable(&links[0]));
        // positive `tabindex` values keep document order
        assert_eq!(
            tags(&tab_order(&doc)).last().map(String::as_str),
            Some("span")
        );
        // no focusable content at all
        assert!(tab_order(&dom("<p>text</p>")).is_empty());
    }

    #[test]
    fn text_controls_and_activation_targets_are_told_apart() {
        let doc = dom("<input id=\"t\"><input type=\"checkbox\" id=\"c\"><textarea></textarea>\
            <select><option>1</option></select><div contenteditable=\"true\"></div>\
            <a id=\"l\" href=\"/x\">x</a><a id=\"plain\">y</a><button id=\"btn\">z</button>\
            <input type=\"submit\" id=\"s\"><input type=\"button\" id=\"ib\"><button disabled id=\"off\"></button>");
        assert!(is_text_control(&by_id(&doc, "t")));
        assert!(!is_text_control(&by_id(&doc, "c")));
        assert!(!is_text_control(&by_id(&doc, "ib")));
        assert!(is_text_control(
            &uf_dom::find_by_tag(&doc, "textarea").unwrap()
        ));
        assert!(is_text_control(
            &uf_dom::find_by_tag(&doc, "select").unwrap()
        ));
        assert!(is_text_control(&uf_dom::find_by_tag(&doc, "div").unwrap()));
        assert!(!is_text_control(&doc));
        assert!(!is_text_control(
            &uf_dom::find_by_tag(&doc, "option").unwrap()
        ));
        // Enter activates a link, a button or a submit control
        for id in ["l", "btn", "s", "ib"] {
            let node = by_id(&doc, id);
            assert!(
                same(activation_target(&node), &node),
                "{id} should activate"
            );
        }
        assert!(activation_target(&by_id(&doc, "plain")).is_none());
        assert!(activation_target(&by_id(&doc, "t")).is_none());
        assert!(!is_focusable(&by_id(&doc, "off")));
        // `tabIndex`
        assert_eq!(tab_index(&by_id(&doc, "l")), 0.0);
        assert_eq!(tab_index(&by_id(&doc, "t")), 0.0);
        assert_eq!(
            tab_index(&uf_dom::find_by_tag(&doc, "option").unwrap()),
            -1.0
        );
        let explicit = dom("<div tabindex=\"3\"></div><div tabindex=\"-1\"></div><p></p>");
        let divs = by_tag_name(&explicit, "div");
        assert_eq!(tab_index(&divs[0]), 3.0);
        assert_eq!(tab_index(&divs[1]), -1.0);
        assert_eq!(
            tab_index(&uf_dom::find_by_tag(&explicit, "p").unwrap()),
            -1.0
        );
    }

    #[test]
    fn click_focus_follows_the_nearest_focusable_element() {
        let doc = dom("<div><a href=\"/x\"><span>text</span></a></div>");
        let span = uf_dom::find_by_tag(&doc, "span").unwrap();
        let link = uf_dom::find_by_tag(&doc, "a").unwrap();
        assert!(same(focusable_ancestor(&span), &link));
        assert!(same(focusable_ancestor(&link), &link));
        assert!(focusable_ancestor(&uf_dom::find_by_tag(&doc, "div").unwrap()).is_none());
    }

    // ---- cookies

    #[test]
    fn cookie_strings_are_name_value_pairs_joined_by_semicolons() {
        assert_eq!(format_cookie_string(&[]), "");
        assert_eq!(
            format_cookie_string(&[
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "2".to_string())
            ]),
            "a=1; b=2"
        );
        assert_eq!(
            cookie_pair("a=1; path=/; Max-Age=60"),
            Some(("a".to_string(), "1".to_string()))
        );
        assert_eq!(
            cookie_pair("  token = abc "),
            Some(("token".to_string(), "abc".to_string()))
        );
        // attributes without a pair set nothing
        assert_eq!(cookie_pair("; path=/"), None);
        assert_eq!(cookie_pair(""), None);
        // a pair without `=` is a cookie with an empty name
        assert_eq!(
            cookie_pair("value; path=/"),
            Some((String::new(), "value".to_string()))
        );
    }

    // ---- tree

    #[test]
    fn tree_helpers_walk_children_and_siblings() {
        use Neighbor::*;
        let doc = dom("<div id=\"p\">t1<b id=\"a\"></b>t2<i id=\"b\"></i><!--c--></div>");
        let (p, a, b) = (by_id(&doc, "p"), by_id(&doc, "a"), by_id(&doc, "b"));
        let text_of = |n: Option<NodeRef>| match n.map(|n| n.borrow().kind.clone()) {
            Some(NodeKind::Text(t)) => Some(t),
            _ => None,
        };
        assert_eq!(text_of(neighbor(&p, FirstChild)).as_deref(), Some("t1"));
        let t1 = neighbor(&p, FirstChild).unwrap();
        let t2 = neighbor(&a, NextSibling).unwrap();
        assert_eq!(text_of(Some(t2.clone())).as_deref(), Some("t2"));
        assert!(same(neighbor(&a, PreviousSibling), &t1));
        assert!(same(neighbor(&t2, PreviousSibling), &a));
        assert!(same(neighbor(&p, FirstElement), &a));
        assert!(same(neighbor(&p, LastElement), &b));
        assert!(same(neighbor(&a, NextElement), &b));
        assert!(same(neighbor(&b, PreviousElement), &a));
        assert!(same(
            neighbor(&b, NextSibling),
            &neighbor(&p, LastChild).unwrap()
        ));
        assert!(matches!(
            neighbor(&p, LastChild).map(|n| n.borrow().kind.clone()),
            Some(NodeKind::Comment(_))
        ));
        assert!(neighbor(&p, LastChild)
            .and_then(|n| neighbor(&n, NextSibling))
            .is_none());
        assert!(neighbor(&a, NextElement).is_some());
        // the only element in `body`: nothing before it
        assert!(neighbor(&p, PreviousElement).is_none());
        for (key, want) in [
            ("firstChild", FirstChild),
            ("lastChild", LastChild),
            ("nextSibling", NextSibling),
            ("previousSibling", PreviousSibling),
            ("firstElementChild", FirstElement),
            ("lastElementChild", LastElement),
            ("nextElementSibling", NextElement),
            ("previousElementSibling", PreviousElement),
        ] {
            assert_eq!(neighbor_of(key), Some(want), "{key}");
        }
        assert_eq!(neighbor_of("childNodes"), None);
    }

    #[test]
    fn tree_helpers_tell_ancestry_and_copy_subtrees() {
        let doc = dom("<div id=\"p\" class=\"c\"><b id=\"a\">x</b><i></i></div>");
        let (p, a) = (by_id(&doc, "p"), by_id(&doc, "a"));
        assert!(same(parent_element(&a), &p));
        assert!(same(
            parent_element(&p),
            &uf_dom::find_by_tag(&doc, "body").unwrap()
        ));
        assert!(parent_element(&doc).is_none());
        assert!(parent_element(&Node::text("x")).is_none());
        assert!(contains_node(&p, &a));
        assert!(contains_node(&p, &p));
        assert!(!contains_node(&a, &p));
        assert!(is_connected(&a));
        assert!(is_connected(&doc));
        assert!(!is_connected(&Node::element("p")));
        assert_eq!(child_index(&p, &a), Some(0));
        assert_eq!(child_index(&a, &p), None);
        // a shallow copy has the attributes but no children; a deep one the subtree
        let shallow = clone_node(&p, false);
        let deep = clone_node(&p, true);
        assert!(shallow.borrow().children.is_empty());
        assert_eq!(deep.borrow().children.len(), 2);
        assert_eq!(uf_dom::attr(&shallow, "id").as_deref(), Some("p"));
        assert_ne!(shallow.borrow().id, p.borrow().id);
        assert_ne!(deep.borrow().children[0].borrow().id, a.borrow().id);
        assert!(parent_of(&deep).is_none());
        assert!(!is_connected(&deep));
        assert_eq!(text_content(&deep), "x");
        assert!(deep.borrow().parent.is_none());
        // node kinds
        assert_eq!((node_type(&p), node_type(&a), node_type(&doc)), (1, 1, 9));
        assert_eq!(node_name(&by_id(&doc, "p")), text("DIV"));
        assert_eq!(node_name(&doc), text("#document"));
        assert_eq!(node_type(&Node::text("x")), 3);
        assert_eq!(node_name(&Node::text("x")), text("#text"));
        assert_eq!(
            node_name(&Node::new(NodeKind::Comment("c".into()))),
            text("#comment")
        );
        assert_eq!(node_type(&Node::new(NodeKind::Comment("c".into()))), 8);
        // inline handlers of an element
        let button =
            dom("<button onclick=\"a()\" onmouseover=\"b()\" class=\"x\" one=\"y\">z</button>");
        let mut kinds = inline_kinds(&uf_dom::find_by_tag(&button, "button").unwrap());
        kinds.sort();
        assert_eq!(kinds, ["click", "mouseover"]);
        assert!(inline_kinds(&Node::text("x")).is_empty());
    }

    #[test]
    fn box_metrics_follow_the_offset_and_client_boxes() {
        let own = NodeGeometry {
            border: Rect {
                x: 10.0,
                y: 20.0,
                w: 130.0,
                h: 40.4,
            },
            padding: Rect {
                x: 12.0,
                y: 22.0,
                w: 126.0,
                h: 36.4,
            },
            content: Rect {
                x: 14.0,
                y: 30.0,
                w: 122.0,
                h: 26.4,
            },
            own_box: true,
        };
        let parent = NodeGeometry {
            padding: Rect {
                x: 10.0,
                y: 20.0,
                ..Rect::default()
            },
            ..NodeGeometry::default()
        };
        let m = box_metrics(&own, Some(&parent));
        assert_near!(m.field("offsetWidth"), 130.0);
        assert_near!(m.field("offsetHeight"), 40.0);
        assert_near!(m.field("offsetLeft"), 0.0);
        assert_near!(m.field("offsetTop"), 0.0);
        assert_near!(m.field("clientWidth"), 126.0);
        assert_near!(m.field("clientHeight"), 36.0);
        assert_near!(m.field("clientLeft"), 2.0);
        assert_near!(m.field("clientTop"), 2.0);
        assert_near!(m.field("scrollWidth"), 126.0);
        assert_near!(m.field("scrollHeight"), 36.0);
        // without an offsetParent, offsets are from the document
        assert_near!(box_metrics(&own, None).field("offsetLeft"), 10.0);
        assert_near!(box_metrics(&own, None).field("offsetTop"), 20.0);
        // inline content: offsets from its extent, and no client box
        let inline = NodeGeometry {
            border: Rect {
                x: 3.4,
                y: 5.6,
                w: 30.0,
                h: 18.0,
            },
            ..NodeGeometry::default()
        };
        let m = box_metrics(&inline, None);
        assert_near!(m.field("offsetWidth"), 30.0);
        assert_near!(m.field("offsetHeight"), 18.0);
        assert_near!(m.field("offsetLeft"), 3.0);
        assert_near!(m.field("clientWidth"), 0.0);
        assert_near!(m.field("scrollHeight"), 0.0);
        // nothing laid out: all zero
        assert_near!(BoxMetrics::default().field("offsetHeight"), 0.0);
        let r = rect_object(Rect {
            x: 1.5,
            y: 2.0,
            w: 10.0,
            h: 4.0,
        });
        let Value::Object(o) = r else {
            panic!("a DOMRect is an object");
        };
        assert_eq!(prop(&o, "right"), Value::Num(11.5));
        assert_eq!(prop(&o, "bottom"), Value::Num(6.0));
        assert_eq!(prop(&o, "left"), Value::Num(1.5));
    }

    // ------------------------------------------------ headless pages

    /// A loaded page and its JS engine, without a window.
    struct Page {
        browser: BrowserRef,
        js: JsRef,
    }

    impl Page {
        fn new(html: &str) -> Page {
            let browser: BrowserRef = Rc::new(RefCell::new(Browser::headless()));
            let js = JsState::new(&browser);
            {
                let mut b = browser.borrow_mut();
                b.resize(1024, 768, 1.0);
                b.ingest_document(&resource(html));
            }
            Page { browser, js }
        }

        /// Run a script the way the page does; its value.
        fn eval(&self, code: &str) -> Value {
            self.js
                .borrow()
                .run_script(code)
                .unwrap_or_else(|e| panic!("script failed: {e}\n{code}"))
        }

        /// `code` evaluated and printed (`"true"`, `"42"`, ...).
        fn got(&self, code: &str) -> String {
            self.eval(code).str_value()
        }

        /// Assert what `code` evaluates to.
        fn expect(&self, code: &str, want: &str) {
            assert_eq!(self.got(code), want, "{code}");
        }

        /// The element with that `id`.
        fn id(&self, id: &str) -> NodeRef {
            match self.eval(&format!("document.getElementById('{id}')")) {
                Value::DomNode(n) => n,
                other => panic!("no element #{id}: {other:?}"),
            }
        }

        fn fire(&self, init: EventInit) -> Outcome {
            self.js.borrow().dispatch(init)
        }

        fn click(&self, target: &NodeRef) -> Outcome {
            self.fire(pointer_at("click", target))
        }

        /// A key event for whatever has the focus.
        fn key(&self, kind: &str, info: &KeyInfo) -> Outcome {
            let target = self.js.borrow().key_target();
            self.fire(EventInit::key(kind, target, info))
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

    fn resource(html: &str) -> uf_net::Resource {
        uf_net::Resource {
            url: "http://test.local/page.html".to_string(),
            status: 200,
            headers: vec![(
                "content-type".to_string(),
                "text/html; charset=utf-8".to_string(),
            )],
            bytes: html.as_bytes().to_vec(),
        }
    }

    /// A pointer event (no button involved) at `target`.
    fn pointer_at(kind: &str, target: &NodeRef) -> EventInit {
        let pointer = PointerAttrs {
            button: -1.0,
            ..PointerAttrs::default()
        };
        EventInit::pointer(kind, EventTarget::element(target), &pointer)
    }

    /// A wheel event scrolling down at `target`.
    fn wheel_at(target: &NodeRef) -> EventInit {
        let pointer = PointerAttrs {
            button: -1.0,
            delta: Some((0.0, 120.0)),
            ..PointerAttrs::default()
        };
        EventInit::pointer("wheel", EventTarget::element(target), &pointer)
    }

    /// A plain key press.
    fn press(label: KeyLabel, physical: Option<&str>, typed: Option<&str>) -> KeyInfo {
        key_info(label, physical, typed, Modifiers::default(), false)
    }

    /// Every case loads its own page. Loading the system fonts takes seconds,
    /// so the pages share one text system: all cases run here, one after another.
    #[test]
    fn headless_pages() {
        let cases: &[(&str, fn())] = &[
            ("events run in browser order", events_run_in_browser_order),
            (
                "events that do not bubble stop at the target",
                events_that_do_not_bubble_stop_at_the_target,
            ),
            (
                "event objects carry target, phase and coordinates",
                event_objects_carry_target_phase_and_coordinates,
            ),
            (
                "stopPropagation ends the dispatch, not the other listeners",
                stop_propagation_ends_the_dispatch_not_the_other_listeners,
            ),
            (
                "preventDefault and returning false cancel the default action",
                prevent_default_and_returning_false_cancel_the_default_action,
            ),
            (
                "removeEventListener removes the function that was added",
                remove_event_listener_removes_the_function_that_was_added,
            ),
            (
                "once listeners run a single time",
                once_listeners_run_a_single_time,
            ),
            (
                "passive listeners cannot cancel",
                passive_listeners_cannot_cancel,
            ),
            (
                "property handlers replace the previous one; null removes it",
                property_handlers_replace_and_null_removes,
            ),
            (
                "a throwing handler does not stop the others",
                a_throwing_handler_does_not_stop_the_others,
            ),
            (
                "handlers may change the DOM, the listeners and the timers",
                handlers_may_change_the_dom_the_listeners_and_the_timers,
            ),
            (
                "listeners fire events and remove listeners from inside a handler",
                listeners_fire_events_and_remove_listeners_from_inside_a_handler,
            ),
            (
                "focus moves between elements and fires events",
                focus_moves_between_elements,
            ),
            (
                "Tab moves the focus in document order",
                tab_moves_the_focus_in_document_order,
            ),
            (
                "keyboard events reach the focused element, else the body",
                keyboard_events_reach_the_focused_element,
            ),
            (
                "a click gives the focus to the element under it",
                a_click_focuses_the_element,
            ),
            (
                "dispatchEvent runs script-made events",
                dispatch_event_runs_script_made_events,
            ),
            (
                "classList adds, removes and toggles tokens",
                class_list_adds_removes_and_toggles,
            ),
            (
                "dataset reads and writes data-* attributes",
                dataset_reads_and_writes,
            ),
            (
                "element traversal follows the tree",
                element_traversal_follows_the_tree,
            ),
            (
                "mutation methods insert, replace and remove",
                mutation_methods_insert_replace_remove,
            ),
            (
                "attribute methods and boolean properties",
                attribute_methods_and_boolean_properties,
            ),
            (
                "selector queries over the live document",
                selector_queries_over_the_live_document,
            ),
            (
                "inline style is a declaration block",
                inline_style_is_a_declaration_block,
            ),
            (
                "getComputedStyle reports the laid-out style",
                get_computed_style_reports_the_style,
            ),
            (
                "geometry is reported in viewport pixels",
                geometry_is_reported_in_viewport_pixels,
            ),
            (
                "lifecycle fires DOMContentLoaded, then load, once",
                lifecycle_fires_load_events_once,
            ),
            (
                "document.cookie goes through the jar",
                document_cookie_goes_through_the_jar,
            ),
            ("scrolling tells the page", scrolling_tells_the_page),
            (
                "scroll containers report their own scroll",
                scroll_containers_report_their_own_scroll,
            ),
            (
                "history moves within the page",
                history_moves_within_the_page,
            ),
            (
                "location methods and parts ask the browser",
                location_methods_and_parts_ask_the_browser,
            ),
            (
                "the URL class parses and comes apart",
                the_url_class_parses_and_comes_apart,
            ),
            (
                "postMessage reaches the page on a later turn",
                post_message_reaches_the_page_on_a_later_turn,
            ),
            (
                "timers and animation frames run on later turns",
                timers_run_on_later_turns,
            ),
            (
                "document.title and location reach the shell",
                title_and_location_reach_the_shell,
            ),
            (
                "the 2D context records its draws",
                the_2d_context_records_its_draws,
            ),
            (
                "the 2D context's state saves and restores",
                the_context_state_saves_and_restores,
            ),
            (
                "the 2D context transforms and builds paths",
                the_context_transforms_and_builds_paths,
            ),
            (
                "the 2D context measures text and makes gradients",
                the_context_measures_text_and_makes_gradients,
            ),
            (
                "a canvas made a different size starts over",
                a_resized_canvas_starts_over,
            ),
            (
                "a script's images load, and it is told",
                a_scripts_images_load_and_tell_it,
            ),
        ];
        let mut failed = Vec::new();
        for (name, case) in cases {
            if std::panic::catch_unwind(case).is_err() {
                failed.push(*name);
            }
        }
        assert!(failed.is_empty(), "failing cases: {failed:?}");
    }

    // ---- events

    fn events_run_in_browser_order() {
        let p = Page::new("<div id=\"outer\"><button id=\"inner\">x</button></div>");
        p.eval(
            r#"
            var log = [];
            function rec(tag) {
                return function (e) {
                    var here = this === window ? 'window' : (this === document ? 'document' : this.id);
                    log.push(tag + '@' + e.eventPhase + '@' + here);
                };
            }
            window.addEventListener('click', rec('win-cap'), true);
            document.addEventListener('click', rec('doc-cap'), true);
            document.addEventListener('click', rec('doc-bub'));
            window.addEventListener('click', rec('win-bub'));
            var outer = document.getElementById('outer');
            var inner = document.getElementById('inner');
            outer.addEventListener('click', rec('out-cap'), true);
            outer.addEventListener('click', rec('out-bub'));
            inner.addEventListener('click', rec('in-1'));
            inner.addEventListener('click', rec('in-2'));
            "#,
        );
        let inner = p.id("inner");
        let out = p.click(&inner);
        assert!(out.ran && !out.prevented);
        p.expect(
            "log.join('|')",
            "win-cap@1@window|doc-cap@1@document|out-cap@1@outer|in-1@2@inner|in-2@2@inner|\
             out-bub@3@outer|doc-bub@3@document|win-bub@3@window",
        );
        // listeners stay registered
        p.click(&inner);
        p.expect("log.length", "16");
        // a click on the outer element starts and ends there
        p.eval("log = [];");
        p.click(&p.id("outer"));
        p.expect(
            "log.join('|')",
            "win-cap@1@window|doc-cap@1@document|out-cap@2@outer|out-bub@2@outer|doc-bub@3@document|win-bub@3@window",
        );
    }

    fn events_that_do_not_bubble_stop_at_the_target() {
        let p = Page::new("<div id=\"outer\"><input id=\"inner\"></div>");
        p.eval(
            r#"
            var log = [];
            function rec(tag) {
                return function (e) { log.push(tag + '@' + e.eventPhase + '@' + e.type); };
            }
            window.addEventListener('focus', rec('win'), true);
            document.addEventListener('focus', rec('doc-cap'), true);
            document.addEventListener('focus', rec('doc-bub'));
            var outer = document.getElementById('outer');
            outer.addEventListener('focus', rec('out-cap'), true);
            outer.addEventListener('focus', rec('out-bub'));
            document.getElementById('inner').addEventListener('focus', rec('in'));
            "#,
        );
        // capture listeners all the way down, then the target: nothing bubbles back
        p.fire(EventInit::new("focus", EventTarget::Node(p.id("inner"))));
        p.expect(
            "log.join('|')",
            "win@1@focus|doc-cap@1@focus|out-cap@1@focus|in@2@focus",
        );
        // an event on the window itself has the window alone
        p.eval("log = []; window.addEventListener('resize', rec('resize'));");
        p.fire(EventInit::new("resize", EventTarget::Window));
        p.expect("log.join('|')", "resize@2@resize");
    }

    fn event_objects_carry_target_phase_and_coordinates() {
        let p = Page::new("<div id=\"outer\"><button id=\"inner\">x</button></div>");
        p.eval(
            r#"
            var log = [];
            var inner = document.getElementById('inner');
                inner.addEventListener('mousedown', function (e) {
                    log.push(e.type, e.target === inner, e.currentTarget === inner, e.eventPhase,
                          e.bubbles, e.cancelable, e.defaultPrevented, typeof e.timeStamp,
                          e.clientX, e.clientY, e.pageY, e.offsetX, e.button, e.buttons,
                          e.shiftKey, e.altKey);
                });
            document.getElementById('outer').addEventListener('mousedown', function (e) {
                log.push(e.target === inner, e.currentTarget === this, e.eventPhase);
            });
            "#,
        );
        let pointer = PointerAttrs {
            client_x: 5.0,
            client_y: 7.0,
            scroll_y: 100.0,
            target_origin: Some((1.0, 2.0)),
            button: 0.0,
            buttons: 1,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            ..PointerAttrs::default()
        };
        p.fire(EventInit::pointer(
            "mousedown",
            EventTarget::element(&p.id("inner")),
            &pointer,
        ));
        p.expect(
            "log.slice(0, 16).join(',')",
            "mousedown,true,true,2,true,true,false,number,5,7,107,4,0,1,true,false",
        );
        p.expect("log.slice(16).join(',')", "true,true,3");
        // at rest again
        p.expect(
            "event.eventPhase + ',' + (event.currentTarget === null) + ',' + (event.target === inner)",
            "0,true,true",
        );
        // keys: keydown reports the key, keypress the character it types
        p.eval(
            r#"
            inner.focus();
            inner.addEventListener('keydown', function (e) {
                log.push(e.key, e.code, e.keyCode, e.ctrlKey, e.repeat);
            });
            inner.addEventListener('keypress', function (e) {
                log.push('kp', e.key, e.keyCode, e.charCode, e.target === inner);
            });
            "#,
        );
        let a = press(KeyLabel::Character("a"), Some("KeyA"), Some("a"));
        p.key("keydown", &a);
        p.key("keypress", &a);
        p.expect(
            "log.slice(19).join(',')",
            "a,KeyA,65,false,false,kp,a,97,97,true",
        );
    }

    fn stop_propagation_ends_the_dispatch_not_the_other_listeners() {
        let p = Page::new("<div id=\"outer\"><button id=\"inner\">x</button></div>");
        p.eval(
            r#"
            var log = [];
            function rec(tag) {
                return function () { log.push(tag); };
            }
            document.addEventListener('click', rec('doc'), true);
            var outer = document.getElementById('outer');
            outer.addEventListener('click', rec('out-cap'), true);
            outer.addEventListener('click', rec('out-bub'));
            var inner = document.getElementById('inner');
            inner.addEventListener('click', function (e) { log.push('stop'); e.stopPropagation(); });
            inner.addEventListener('click', rec('after-stop'));
            inner.addEventListener('click', function (e) { log.push('immediate'); e.stopImmediatePropagation(); });
            inner.addEventListener('click', rec('never'));
            "#,
        );
        p.click(&p.id("inner"));
        p.expect("log.join('|')", "doc|out-cap|stop|after-stop|immediate");
    }

    fn prevent_default_and_returning_false_cancel_the_default_action() {
        let p = Page::new(
            "<a id=\"l\" href=\"/x\">go</a><button id=\"no\" onclick=\"return false\">n</button>\
             <button id=\"yes\" onclick=\"return true\">y</button><button id=\"plain\"></button>",
        );
        p.eval(
            r#"
            var seen;
            var l = document.getElementById('l');
            l.addEventListener('click', function (e) { e.preventDefault(); });
            l.addEventListener('click', function (e) { seen = e.defaultPrevented; });
            l.addEventListener('ping', function (e) { e.preventDefault(); seen = e.defaultPrevented; });
            "#,
        );
        let (l, no, yes, plain) = (p.id("l"), p.id("no"), p.id("yes"), p.id("plain"));
        assert!(p.click(&l).prevented);
        p.expect("seen", "true");
        assert!(
            p.click(&no).prevented,
            "an inline handler returning false cancels"
        );
        assert!(!p.click(&yes).prevented);
        assert!(!p.click(&plain).prevented);
        // an event that cannot be cancelled ignores preventDefault
        assert!(
            !p.fire(EventInit::new("ping", EventTarget::Node(l)))
                .prevented
        );
        p.expect("seen", "false");
        assert!(!p.js.borrow().prevent_default.get());
    }

    fn remove_event_listener_removes_the_function_that_was_added() {
        let p = Page::new("<button id=\"b\">x</button>");
        p.eval(
            r#"
            var n = 0, hits = 0;
            function f() { n++; }
            function g() { hits++; }
            var b = document.getElementById('b');
            b.addEventListener('click', f);
            b.addEventListener('click', g);
            "#,
        );
        let b = p.id("b");
        p.click(&b);
        // another function with the same shape removes nothing
        p.eval("b.removeEventListener('click', function () {});");
        p.click(&b);
        p.expect("n + ',' + hits", "2,2");
        p.eval("b.removeEventListener('click', f);");
        p.click(&b);
        p.expect("n + ',' + hits", "2,3");
        // the capture flag tells registrations apart
        p.eval("b.addEventListener('click', f, true);");
        p.click(&b);
        p.expect("n", "3");
        p.eval("b.removeEventListener('click', f, false);");
        p.click(&b);
        p.expect("n", "4");
        p.eval("b.removeEventListener('click', f, true); b.removeEventListener('click', g);");
        assert!(!p.click(&b).ran);
    }

    fn once_listeners_run_a_single_time() {
        let p = Page::new("<button id=\"b\">x</button>");
        p.eval(
            r#"
            var n = 0, m = 0, k = 0;
            var b = document.getElementById('b');
            function f() { n++; }
            b.addEventListener('click', f, { once: true });
            "#,
        );
        let b = p.id("b");
        p.click(&b);
        p.click(&b);
        p.expect("n", "1");
        // a once-listener may register itself again
        p.eval(
            r#"
            function again() {
                m++;
                b.addEventListener('click', again, { once: true });
            }
            b.addEventListener('click', again, { once: true });
            "#,
        );
        p.click(&b);
        p.click(&b);
        p.click(&b);
        p.expect("m", "3");
        p.eval("b.removeEventListener('click', again);");
        p.click(&b);
        p.expect("m", "3");
        // the same function with the same options is registered once
        p.eval(
            r#"
            function h() { k++; }
            b.addEventListener('click', h);
            b.addEventListener('click', h);
            "#,
        );
        p.click(&b);
        p.expect("k", "1");
    }

    fn passive_listeners_cannot_cancel() {
        let p = Page::new("<div id=\"d\">x</div>");
        p.eval(
            r#"
            var seen = true;
            var d = document.getElementById('d');
            function quiet(e) { e.preventDefault(); seen = e.defaultPrevented; }
            function loud(e) { e.preventDefault(); }
            d.addEventListener('wheel', quiet, { passive: true });
            "#,
        );
        let d = p.id("d");
        assert!(!p.fire(wheel_at(&d)).prevented);
        p.expect("seen", "false");
        p.eval("d.addEventListener('wheel', loud);");
        assert!(p.fire(wheel_at(&d)).prevented);
        // on the window and the document, wheel listeners are passive unless they say otherwise
        p.eval(
            r#"
            d.removeEventListener('wheel', quiet);
            d.removeEventListener('wheel', loud);
            window.addEventListener('wheel', quiet);
            "#,
        );
        assert!(!p.fire(wheel_at(&d)).prevented);
        p.expect("seen", "false");
        p.eval("window.addEventListener('wheel', loud, { passive: false });");
        assert!(p.fire(wheel_at(&d)).prevented);
    }

    fn property_handlers_replace_and_null_removes() {
        let p = Page::new(
            "<button id=\"b\" onclick=\"log.push('inline:' + this.id + ':' + event.type + ':' + \
             (this === document.getElementById('b')))\">x</button>",
        );
        p.eval(
            r#"
            var log = [];
            var b = document.getElementById('b');
            function one() { log.push('one'); }
            function two() { log.push('two'); }
            "#,
        );
        let b = p.id("b");
        p.click(&b);
        p.expect("log.join('|')", "inline:b:click:true");
        p.expect("typeof b.onclick", "function");
        // the last assignment wins: the handlers do not stack
        p.eval("b.onclick = one; b.onclick = two;");
        p.expect("b.onclick === two", "true");
        p.click(&b);
        p.expect("log.slice(1).join('|')", "two");
        p.eval("b.onclick = null;");
        p.expect("b.onclick === null", "true");
        p.click(&b);
        p.expect("log.length", "2");
        // a fresh attribute is a handler again; removing it is the end of it
        p.eval("b.setAttribute('onclick', \"log.push('again')\");");
        p.click(&b);
        p.expect("log.slice(2).join('|')", "again");
        p.eval("b.removeAttribute('onclick');");
        assert!(!p.click(&b).ran);
        // window and document handlers
        p.eval(
            r#"
            window.onload = function (e) {
                log.push('load:' + (this === window) + ':' + e.type + ':' + (e.target === window));
            };
            document.onkeydown = function (e) { log.push('key:' + (this === document)); };
            document.onclick = function () { log.push('doc-click'); };
            "#,
        );
        p.fire(EventInit::new("load", EventTarget::Window));
        p.key(
            "keydown",
            &press(KeyLabel::Character("a"), Some("KeyA"), Some("a")),
        );
        p.click(&b);
        p.expect(
            "log.slice(3).join('|')",
            "load:true:load:true|key:true|doc-click",
        );
        // the shell only builds events somebody listens for
        assert!(p.js.borrow().wants_event("load"));
        assert!(p.js.borrow().wants_event("keydown"));
        assert!(p.js.borrow().wants_event("click"));
        assert!(!p.js.borrow().wants_event("mousemove"));
        p.eval("window.onmousemove = function () {};");
        assert!(p.js.borrow().wants_event("mousemove"));
        p.eval("window.onload = null; document.onkeydown = null; document.onclick = null; window.onmousemove = null;");
        assert!(!p.js.borrow().wants_event("load"));
        p.fire(EventInit::new("load", EventTarget::Window));
        p.expect("log.length", "6");
    }

    fn a_throwing_handler_does_not_stop_the_others() {
        let p = Page::new("<button id=\"b\">x</button>");
        p.eval(
            r#"
            var log = [];
            var b = document.getElementById('b');
            b.addEventListener('click', function () { throw 'boom'; });
            b.addEventListener('click', function () { log.push('after'); });
            "#,
        );
        assert!(p.click(&p.id("b")).ran);
        p.expect("log.join('|')", "after");
    }

    /// The regression: an inline handler used to run while the listener
    /// registry was borrowed, so any `addEventListener` inside it panicked.
    fn handlers_may_change_the_dom_the_listeners_and_the_timers() {
        let p = Page::new(
            r#"<div id="outer" onclick="
                var inner = document.getElementById('inner');
                inner.addEventListener('click', function () { log.push('added'); });
                this.addEventListener('mouseover', function () { log.push('over'); });
                document.body.appendChild(document.createElement('p'));
                inner.classList.add('seen');
                setTimeout(function () { log.push('timer'); }, 0);
                log.push('inline');"><button id="inner">x</button></div>"#,
        );
        p.eval("var log = [];");
        let (inner, outer) = (p.id("inner"), p.id("outer"));
        p.click(&inner);
        p.expect("log.join('|')", "inline");
        assert!(p.js.borrow().dirty.get(), "the handler changed the page");
        p.click(&inner);
        p.expect("log.join('|')", "inline|added|inline");
        p.fire(pointer_at("mouseover", &outer));
        p.expect("log[log.length - 1]", "over");
        // each of the two clicks appended a paragraph
        p.expect(
            "document.getElementById('inner').className + '/' + document.getElementsByTagName('p').length",
            "seen/2",
        );
        // timers set from a handler run on a later turn
        let due = p.js.borrow().take_due();
        assert_eq!(due.len(), 2);
        for timer in &due {
            p.js.borrow().run_callback(&timer.func, false).unwrap();
        }
        p.expect("log.slice(-2).join('|')", "timer|timer");
    }

    fn listeners_fire_events_and_remove_listeners_from_inside_a_handler() {
        let p =
            Page::new("<div id=\"o\" onclick=\"log.push('o')\"><button id=\"b\">x</button></div>");
        p.eval(
            r#"
            var log = [];
            var b = document.getElementById('b');
            var o = document.getElementById('o');
            function second() { log.push('second'); }
            function third() { log.push('third'); }
            function first() {
                log.push('first');
                b.removeEventListener('click', second);
                b.addEventListener('click', third);
                o.click();
                b.focus();
            }
            b.addEventListener('click', first);
            b.addEventListener('click', second);
            b.addEventListener('focus', function () { log.push('focus'); });
            "#,
        );
        let b = p.id("b");
        // the click on `b` bubbles to `o`, whose inline handler logs as well
        p.click(&b);
        p.expect("log.join('|')", "first|o|focus|o");
        // `second` was removed before it ran and never runs; `third`, added
        // during that dispatch, runs from the next one on
        p.click(&b);
        p.expect("log.slice(4).join('|')", "first|o|third|o");
        p.expect("log.indexOf('second')", "-1");
    }

    // ---- focus

    fn focus_moves_between_elements() {
        let p = Page::new(
            "<div id=\"d\"><input id=\"i\"><button id=\"b\">x</button><div id=\"plain\"></div>\
             <div id=\"tab\" tabindex=\"0\"></div></div>",
        );
        p.eval(
            r#"
            var log = [];
            ['i', 'b', 'tab'].forEach(function (id) {
                var el = document.getElementById(id);
                ['focus', 'blur', 'focusin', 'focusout'].forEach(function (kind) {
                    el.addEventListener(kind, function (e) {
                        log.push(e.type + ':' + e.target.id + ':' + (this === el));
                    });
                });
            });
            "#,
        );
        p.expect("document.activeElement === document.body", "true");
        p.eval("document.getElementById('i').focus();");
        p.expect("document.activeElement.id", "i");
        p.expect("log.join('|')", "focus:i:true|focusin:i:true");
        p.eval("document.getElementById('b').focus();");
        p.expect(
            "log.slice(2).join('|')",
            "blur:i:true|focusout:i:true|focus:b:true|focusin:b:true",
        );
        p.eval("document.activeElement.blur();");
        p.expect("document.activeElement === document.body", "true");
        p.expect("log.slice(6).join('|')", "blur:b:true|focusout:b:true");
        // what is not focusable leaves the focus where it is
        p.eval("document.getElementById('plain').focus();");
        p.expect("document.activeElement === document.body", "true");
        p.eval("document.getElementById('tab').focus();");
        p.expect("document.activeElement.id", "tab");
        // `focusin` bubbles up to the document
        p.eval(
            r#"
            document.addEventListener('focusin', function (e) { log.push('doc-saw:' + e.target.id); });
            document.getElementById('b').focus();
            "#,
        );
        p.expect("log[log.length - 1]", "doc-saw:b");
        // a focused element that leaves the document takes the focus with it
        p.eval(
            r#"
            var gone = document.createElement('input');
            document.body.appendChild(gone);
            gone.focus();
            gone.remove();
            "#,
        );
        p.expect("document.activeElement === document.body", "true");
    }

    fn tab_moves_the_focus_in_document_order() {
        let p = Page::new(
            "<a id=\"a\" href=\"/x\">a</a><button id=\"b\">b</button><input id=\"c\">\
             <div id=\"skip\" tabindex=\"-1\"></div><textarea id=\"d\"></textarea>",
        );
        p.eval("var log = []; document.addEventListener('focusin', function (e) { log.push(e.target.id); });");
        let js = p.js.clone();
        assert!(js.borrow().focus_next(false));
        p.expect("document.activeElement.id", "a");
        for id in ["b", "c", "d", "a"] {
            assert!(js.borrow().focus_next(false));
            p.expect("document.activeElement.id", id);
        }
        assert!(js.borrow().focus_next(true));
        p.expect("document.activeElement.id", "d");
        assert!(js.borrow().focus_next(true));
        p.expect("document.activeElement.id", "c");
        p.expect("log.join('|')", "a|b|c|d|a|d|c");
        // nothing focusable: nothing moves
        let bare = Page::new("<p>text</p>");
        assert!(!bare.js.borrow().focus_next(false));
        assert!(!bare.js.borrow().focus_next(true));
    }

    fn keyboard_events_reach_the_focused_element() {
        let p = Page::new("<input id=\"i\"><button id=\"b\">x</button>");
        p.eval(
            r#"
            var log = [];
            document.body.id = 'body';
            document.addEventListener('keydown', function (e) { log.push(e.target.id); });
            document.getElementById('i').addEventListener('keydown', function (e) {
                if (e.key === 'Enter') e.preventDefault();
            });
            "#,
        );
        let a = press(KeyLabel::Character("a"), Some("KeyA"), Some("a"));
        let enter = press(KeyLabel::Named("Enter"), Some("Enter"), Some("\r"));
        p.key("keydown", &a);
        p.eval("document.getElementById('b').focus();");
        p.key("keydown", &a);
        p.eval("document.getElementById('i').focus();");
        assert!(!p.key("keydown", &a).prevented);
        p.expect("log.join('|')", "body|b|i");
        assert!(p.key("keydown", &enter).prevented);
        // a text field keeps the keys that move a caret
        assert!(p.js.borrow().text_control_focused());
        p.eval("document.getElementById('b').focus();");
        assert!(!p.js.borrow().text_control_focused());
    }

    fn a_click_focuses_the_element() {
        let p = Page::new(
            "<div id=\"wrap\"><a id=\"l\" href=\"/x\"><span id=\"s\">text</span></a>\
             <button id=\"b\">x</button></div>",
        );
        p.eval(
            r#"
            var log = [];
            ['l', 'b'].forEach(function (id) {
                var el = document.getElementById(id);
                el.addEventListener('focus', function () { log.push(id); });
                el.addEventListener('blur', function () { log.push('-' + id); });
            });
            "#,
        );
        let js = p.js.clone();
        // the text inside the link focuses the link
        js.borrow().focus_from_click(&p.id("s"));
        p.expect("document.activeElement.id + '/' + log.join('|')", "l/l");
        js.borrow().focus_from_click(&p.id("b"));
        p.expect(
            "document.activeElement.id + '/' + log.join('|')",
            "b/l|-l|b",
        );
        // a click on nothing focusable takes the focus away
        js.borrow().focus_from_click(&p.id("wrap"));
        p.expect(
            "(document.activeElement === document.body) + '/' + log.join('|')",
            "true/l|-l|b|-b",
        );
    }

    fn dispatch_event_runs_script_made_events() {
        let p = Page::new("<div id=\"o\"><button id=\"i\">x</button></div>");
        p.eval(
            r#"
            var log = [];
            var i = document.getElementById('i');
            var o = document.getElementById('o');
            o.addEventListener('custom', function (e) { log.push('outer:' + e.detail); });
            i.addEventListener('custom', function (e) {
                log.push('inner:' + e.detail + ':' + (e.target === i) + ':' + e.isTrusted);
            });
            var e = new CustomEvent('custom', { bubbles: true, detail: 7 });
            var ok = i.dispatchEvent(e);
            log.push(ok, e.defaultPrevented, e.eventPhase);
            var cancel = new Event('cancel-me', { cancelable: true });
            i.addEventListener('cancel-me', function (ev) { ev.preventDefault(); });
            log.push(i.dispatchEvent(cancel));
            var mouse = new MouseEvent('click', { clientX: 7, bubbles: true });
            log.push(mouse.clientX, mouse.bubbles, new Event('x').bubbles, mouse.ctrlKey);
            var k = new KeyboardEvent('keydown', { key: 'a', keyCode: 65 });
            log.push(k.key, k.keyCode);
            // no listeners: nothing is dispatched, nothing cancelled
            log.push(window.dispatchEvent(new Event('nobody')));
            "#,
        );
        p.expect(
            "log.join('|')",
            "inner:7:true:false|outer:7|true|false|0|false|7|true|false|false|a|65|true",
        );
        // the window is a target of its own
        p.eval(
            r#"
            log = [];
            window.addEventListener('app-ready', function (e) { log.push('win:' + e.type + ':' + (this === window)); });
            window.dispatchEvent(new Event('app-ready'));
            document.dispatchEvent(new Event('app-ready'));
            "#,
        );
        p.expect("log.join('|')", "win:app-ready:true");
    }

    // ---- DOM

    fn class_list_adds_removes_and_toggles() {
        let p = Page::new("<div id=\"d\" class=\"old  box\"></div>");
        p.eval("var d = document.getElementById('d'); var cl = d.classList;");
        p.expect(
            "cl.add('new', 'box') || d.className + '/' + cl.length",
            "old box new/3",
        );
        p.expect("[cl.contains('box'), cl.contains('nope'), cl.item(0), cl[1], cl.item(9) === null, cl[9] === undefined].join(',')", "true,false,old,box,true,true");
        p.expect("cl.toString()", "old box new");
        p.expect("[cl.toggle('old'), cl.toggle('old', true), cl.toggle('old', false), d.className].join(',')", "false,true,false,box new");
        p.eval("cl.remove('box', 'nope');");
        p.expect("d.className", "new");
        p.eval("cl.value = 'a b';");
        p.expect(
            "d.className + '/' + cl.value + '/' + cl.length",
            "a b/a b/2",
        );
        p.eval("d.className = 'z';");
        p.expect("cl.length + '/' + (d.classList === cl)", "1/true");
        p.eval("var err = ''; try { cl.add('a b'); } catch (e) { err = 'threw'; } err += '/' + d.className;");
        p.expect("err", "threw/z");
    }

    fn dataset_reads_and_writes() {
        let p = Page::new("<div id=\"d\" data-first-name=\"Ada\" data-x=\"1\"></div>");
        p.eval("var d = document.getElementById('d');");
        p.expect("d.dataset.firstName + '/' + d.dataset.x", "Ada/1");
        p.eval("d.dataset.age = 36; d.setAttribute('data-last-name', 'Lovelace');");
        p.expect(
            "d.getAttribute('data-age') + '/' + typeof d.dataset.age + '/' + d.dataset.lastName",
            "36/string/Lovelace",
        );
        p.expect("d.dataset['firstName'] + '/' + (d.dataset.missing === undefined) + '/' + (d.dataset === d.dataset)", "Ada/true/true");
    }

    fn element_traversal_follows_the_tree() {
        let p = Page::new(
            "<div id=\"list\"><i id=\"a\"></i>text<b id=\"c\"></b><!--x--><u id=\"d\"></u></div>",
        );
        p.eval("var list = document.getElementById('list'); var a = document.getElementById('a'); var c = document.getElementById('c');");
        p.expect(
            "[list.firstElementChild.id, list.lastElementChild.id, c.previousElementSibling.id, c.nextElementSibling.id, \
             a.nextElementSibling.id, a.previousElementSibling === null, list.children.length, list.childNodes.length, \
             list.firstChild === a, list.hasChildNodes()].join(',')",
            "a,d,a,d,c,true,3,5,true,true",
        );
        p.expect(
            "[a.nextSibling.nodeValue, a.nextSibling.nodeType, c.nextSibling.nodeType, c.parentNode === list, \
             c.parentElement === list, list.parentElement === document.body, c.tagName, c.nodeName, c.nodeType, \
             c.localName, c.nextSibling.nodeValue === null, document.getElementById('list').nodeValue].join(',')",
            "text,3,8,true,true,true,B,B,1,b,true,",
        );
        p.expect(
            "[a.contains(c), list.contains(c), list.contains(list), c.isConnected, \
             document.createElement('p').isConnected, document.body.ownerDocument === document, \
             c.ownerDocument === document, document.nodeType, document.nodeName].join(',')",
            "false,true,true,true,false,true,true,9,#document",
        );
    }

    fn mutation_methods_insert_replace_remove() {
        let p = Page::new("<ul id=\"list\"><li id=\"a\">a</li><li id=\"c\">c</li></ul>");
        p.eval(
            r#"
            var list = document.getElementById('list');
            function make(id) {
                var li = document.createElement('li');
                li.id = id;
                li.textContent = id;
                return li;
            }
            function ids() {
                var out = [], k = list.children;
                for (var j = 0; j < k.length; j++) { out.push(k[j].id); }
                return out.join(',');
            }
            "#,
        );
        p.eval("var b = make('b'); list.insertBefore(b, document.getElementById('c')); ids()");
        p.expect("ids() + '/' + (b.parentNode === list)", "a,b,c/true");
        p.eval("list.insertBefore(make('z'), null); var y = list.appendChild(make('y')); ids() + '/' + (y.textContent === 'y')");
        p.expect("ids()", "a,b,c,z,y");
        p.eval("var swapped = list.replaceChild(make('c2'), document.getElementById('c')); ids() + '/' + swapped.id");
        p.expect("ids()", "a,b,c2,z,y");
        p.eval("list.replaceChild(make('bb'), b); list.removeChild(document.getElementById('z')); ids()");
        p.expect("ids()", "a,bb,c2,y");
        p.eval("document.getElementById('y').remove(); list.prepend(make('0')); list.append(make('9'), 'tail text'); ids() + '/' + list.childNodes.length");
        p.expect("ids() + '/' + list.childNodes.length", "0,a,bb,c2,9/6");
        p.eval(
            r#"
            var bb = document.getElementById('bb');
            bb.before(make('-1'), 'txt');
            bb.after(make('1'));
            "#,
        );
        p.expect("ids()", "0,a,-1,bb,1,c2,9");
        // a node has one parent: inserting moves it
        p.eval("var moved = document.getElementById('bb'); document.body.appendChild(moved); list.insertBefore(moved, list.firstChild); ids() + '/' + moved.parentNode.parentNode.tagName");
        p.expect(
            "ids() + '/' + moved.parentNode.parentNode.tagName",
            "bb,0,a,-1,1,c2,9/BODY",
        );
        p.eval(
            "list.replaceChildren(make('n1'), make('n2')); ids() + '/' + list.childNodes.length",
        );
        p.expect("ids() + '/' + list.childNodes.length", "n1,n2/2");
        // errors a page can catch
        p.eval(
            r#"
            var err = '';
            try { list.insertBefore(make('q'), document.body); } catch (e) { err += 'not-found '; }
            try { list.appendChild(list); } catch (e) { err += 'self '; }
            try { document.getElementById('n2').appendChild(list); } catch (e) { err += 'cycle '; }
            try { list.appendChild('text'); } catch (e) { err += 'not-a-node '; }
            try { list.replaceChild(make('q'), document.body); } catch (e) { err += 'replaced-not-found'; }
            "#,
        );
        p.expect("err", "not-found self cycle not-a-node replaced-not-found");
        p.expect("ids()", "n1,n2");
        // copies
        p.eval(
            r#"
            var copy = list.cloneNode(true);
            var shell = list.cloneNode();
            "#,
        );
        p.expect(
            "[copy.children.length, copy.childNodes.length, copy.isConnected, copy.id, shell.children.length, copy.textContent].join(',')",
            "2,2,false,list,0,n1n2",
        );
        assert!(
            p.js.borrow().dirty.get(),
            "DOM changes ask for a new layout"
        );
    }

    fn attribute_methods_and_boolean_properties() {
        let p = Page::new("<input id=\"i\" type=\"text\" value=\"v\" disabled>");
        p.eval("var i = document.getElementById('i');");
        p.expect(
            "[i.hasAttribute('type'), i.hasAttribute('nope'), i.hasAttributes(), i.getAttributeNames().join(','), i.getAttribute('type'), i.getAttribute('nope') === null].join('|')",
            "true|false|true|id,type,value,disabled|text|true",
        );
        p.eval("i.removeAttribute('disabled'); i.setAttribute('placeholder', 'hi'); i.placeholder = 'ho';");
        p.expect(
            "[i.hasAttribute('disabled'), i.disabled, i.getAttribute('placeholder'), i.placeholder, i.value, i.type].join(',')",
            "false,false,ho,ho,v,text",
        );
        p.eval("i.hidden = true; var on = i.hidden + ',' + i.getAttribute('hidden'); i.hidden = false;");
        p.expect(
            "on + '/' + i.hasAttribute('hidden') + '/' + i.hidden",
            "true,/false/false",
        );
        p.eval("i.tabIndex = 3; var attrs = i.attributes;");
        p.expect("attrs.length + '/' + attrs[0].name + '/' + attrs[attrs.length - 1].name + '/' + i.tabIndex", "5/id/tabindex/3");
        p.eval("var fresh = document.createElement('p');");
        p.expect("[fresh.hasAttributes(), fresh.getAttribute('x') === null, fresh.tabIndex, fresh.hidden].join(',')", "false,true,-1,false");
    }

    fn selector_queries_over_the_live_document() {
        let p = Page::new(
            "<ul id=\"list\" class=\"menu\"><li class=\"item\">1</li><li class=\"item selected\">2</li></ul><p id=\"p\">x</p>",
        );
        p.eval("var list = document.getElementById('list'); var p = document.getElementById('p');");
        p.eval("var list = document.getElementById('list'); var p = document.getElementById('p');\
                function names(list) { var out = []; for (var i = 0; i < list.length; i++) { out.push(list[i].tagName); } return out.join(','); }");
        p.expect(
            "names(document.getElementsByTagName('*'))",
            "HTML,HEAD,BODY,UL,LI,LI,P",
        );
        p.expect(
            "[document.querySelectorAll('li.item').length, document.querySelector('li.selected').textContent, \
             document.querySelector('.none') === null, document.getElementById('p').innerHTML, \
             document.getElementsByClassName('item selected').length, document.getElementsByTagName('LI').length, \
             document.getElementsByTagName('*').length, document.body.getElementsByTagName('*').length].join('|')",
            "2|2|true|x|1|2|7|4",
        );
        p.expect(
            "[list.querySelector('li').textContent, list.querySelectorAll('li').length, p.querySelector('li') === null, \
             list.matches('.menu'), p.matches('.menu li')].join('|')",
            "1|2|true|true|false",
        );
        p.eval("var first = list.querySelector('li'); var second = document.querySelector('li.selected');");
        p.expect(
            "[first.matches('.menu li'), first.matches('.selected'), first.closest('ul') === list, first.closest('li') === first, \
             first.closest('body') === document.body, list.closest('li') === null].join(',')",
            "true,false,true,true,true,true",
        );
        p.eval("var err = ''; try { document.querySelector('>>'); } catch (e) { err = 'invalid'; } err += '/' + document.querySelector('li:not(.selected)').textContent;");
        p.expect("err", "invalid/1");
        // results are snapshots, and the queries see the page as it is now
        p.eval(
            r#"
            var all = document.querySelectorAll('li');
            var kids = list.children;
            list.appendChild(document.createElement('li'));
            var frozen = all.length + ',' + kids.length + ',' + document.querySelectorAll('li').length;
            "#,
        );
        p.expect("frozen", "2,2,3");
    }

    fn inline_style_is_a_declaration_block() {
        let p = Page::new("<div id=\"d\" style=\"color: red; width: 10px\"></div>");
        p.eval("var d = document.getElementById('d'); var s = d.style;");
        p.expect(
            "[s.length, s.item(0), s[1], s.cssText, s.getPropertyValue('color'), s.backgroundColor, s['background-color']].join('|')",
            "2|color|width|color: red; width: 10px|red||",
        );
        p.eval("s.backgroundColor = 'blue'; s.setProperty('margin-top', '4px'); s.setProperty('z-index', '9', 'important');");
        p.expect(
            "[s.length, s.getPropertyValue('background-color'), s.getPropertyValue('backgroundColor'), s.getPropertyPriority('z-index'), \
             s.getPropertyPriority('color'), s.item(1), s.item(2), s.item(3)].join('|')",
            "5|blue||important||width|background-color|margin-top",
        );
        p.eval("var removed = s.removeProperty('color'); s.removeProperty('color');");
        p.expect(
            "removed + '/' + s.removeProperty('nope') + '/' + s.length + '/' + s.color",
            "red//4/",
        );
        // an empty value removes; camelCase and vendor prefixes work
        p.eval("s.fontSize = '12px'; s.WebkitTransform = 'scale(2)'; s.width = '';");
        p.expect(
            "[s.length, s.getPropertyValue('font-size'), s.getPropertyValue('-webkit-transform'), s.WebkitTransform, s.width].join('|')",
            "5|12px|scale(2)|scale(2)|",
        );
        // members of the declaration block are not properties
        p.eval("s.length = 99; s.item = 1; s.setProperty = 2;");
        p.expect(
            "s.length + '/' + d.style.length + '/' + (typeof s.item)",
            "5/5/function",
        );
        p.expect("d.getAttribute('style')", "background-color: blue; margin-top: 4px; z-index: 9 !important; font-size: 12px; -webkit-transform: scale(2);");
        p.eval("s.cssText = 'color: green';");
        p.expect(
            "[s.length, s.color, d.style.cssText].join('|')",
            "1|green|color: green",
        );
        assert!(p.js.borrow().dirty.get());
    }

    fn get_computed_style_reports_the_style() {
        let p = Page::new(
            "<style>\
             #d { color: rgb(10, 20, 30); background-color: rgba(0, 0, 255, 0.5); font-size: 20px; font-weight: bold;\
                   margin-top: 1em; padding-left: 4px; border: 2px solid rgb(1, 2, 3); width: 100px; height: 30px;\
                   visibility: hidden; --brand: teal; text-align: right; }\
             #s { font-weight: 300 }\
             </style><div id=\"d\">x</div><span id=\"s\">y</span>",
        );
        p.eval("var d = document.getElementById('d'); var cs = getComputedStyle(d);");
        p.expect(
            "[cs.color, cs.backgroundColor, cs.fontSize, cs.fontWeight, cs.marginTop, cs.paddingLeft, cs.borderTopWidth, \
             cs.borderTopStyle, cs.borderTopColor, cs.width, cs.height, cs.display, cs.visibility, cs.position, cs.opacity, \
             cs.textAlign, cs.getPropertyValue('--brand'), cs.getPropertyValue('font-size'), cs.getPropertyValue('fontSize')].join('|')",
            "rgb(10, 20, 30)|rgba(0, 0, 255, 0.5)|20px|700|20px|4px|2px|solid|rgb(1, 2, 3)|100px|30px|block|hidden|static|1|right|teal|20px|",
        );
        // inline content is styled by the cascade even without a box of its own
        p.expect(
            "[getComputedStyle(document.getElementById('s')).display, getComputedStyle(document.getElementById('s')).fontWeight, \
             getComputedStyle(document.getElementById('s')).color].join('|')",
            "inline|300|rgb(0, 0, 0)",
        );
        // a detached element gets the initial values, through either entry point
        p.eval("var loose = getComputedStyle(document.createElement('p'));");
        p.expect(
            "[loose.display, loose.color, loose.width, window.getComputedStyle(d).fontSize].join('|')",
            "block|rgb(0, 0, 0)|auto|20px",
        );
        // a change shows at once
        p.eval(
            "d.style.display = 'none'; d.style.fontSize = '8px'; var now = getComputedStyle(d);",
        );
        p.expect("[now.display, now.fontSize].join('|')", "none|8px");
    }

    fn geometry_is_reported_in_viewport_pixels() {
        let p = Page::new(
            "<style>#box { width: 200px; height: 100px; margin-top: 300px; padding: 10px; border: 5px solid black; }\
             #tail { height: 1200px; }</style>\
             <div id=\"box\">hello <span id=\"s\">wide world</span></div><div id=\"tail\"></div>",
        );
        p.eval("var box = document.getElementById('box'); var s = document.getElementById('s'); var r = box.getBoundingClientRect();");
        // the border box: 200px of content, 10px of padding and 5px of border on each side,
        // 8px down from the body's margin
        p.expect(
            "[r.left, r.top, r.width, r.height, r.right, r.bottom].join(',')",
            "8,308,230,130,238,438",
        );
        p.expect(
            "[box.offsetWidth, box.offsetHeight, box.clientWidth, box.clientHeight, box.clientLeft, box.clientTop, \
             box.offsetLeft, box.offsetTop, box.offsetParent === document.body].join(',')",
            "230,130,220,120,5,5,0,300,true",
        );
        // inline content: the extent of its text, and no client box
        p.eval(
            "var sr = s.getBoundingClientRect(); var tr = s.firstChild.getBoundingClientRect();",
        );
        p.expect(
            "[(sr.width > 30), (sr.height > 10), (tr.width > 10), (tr.top === sr.top), s.offsetWidth === Math.round(sr.width), s.clientWidth].join(',')",
            "true,true,true,true,true,0",
        );
        // scrolled: viewport coordinates
        p.eval("window.scrollTo(0, 100);");
        p.expect(
            "[box.getBoundingClientRect().top, window.scrollY, document.documentElement.scrollTop, window.pageYOffset].join(',')",
            "208,100,100,100",
        );
        // measuring after a change reflects the change
        p.eval(
            r#"
            box.style.width = '50px';
            box.style.paddingTop = '20px';
            var changed = [box.offsetWidth, box.offsetHeight, box.clientWidth, box.clientTop].join(',');
            var cs = getComputedStyle(box);
            changed += ' ' + [cs.width, cs.paddingTop, cs.borderTopWidth, cs.borderTopStyle, cs.boxSizing].join(' ');
            "#,
        );
        p.expect("changed", "80,140,70,5 50px 20px 5px solid content-box");
        p.eval("window.scrollTo(0, 600); box.scrollIntoView(); var after = box.getBoundingClientRect().top;");
        p.expect("after", "0");
        p.expect(
            "[(document.documentElement.scrollHeight > 1500), document.body.scrollHeight === document.documentElement.scrollHeight].join(',')",
            "true,true",
        );
        // a detached element has no geometry
        p.eval("var loose = document.createElement('div');");
        p.expect("[loose.offsetWidth, loose.getBoundingClientRect().width, loose.offsetParent === null].join(',')", "0,0,true");
        // a smaller window
        p.browser.borrow_mut().resize(500, 600, 1.0);
        p.expect(
            "[window.innerWidth, window.innerHeight, window.devicePixelRatio].join(',')",
            "500,556,1",
        );
    }

    fn lifecycle_fires_load_events_once() {
        let p = Page::new(
            "<script>\
             var log = [], seen = [];\
             seen.push(document.readyState);\
             document.addEventListener('DOMContentLoaded', function () {\
                 log.push('dcl:' + document.readyState + ':' + (this === document) + ':' + (event.target === document));\
             });\
             function onLoad(e) {\
                 log.push('load:' + document.readyState + ':' + (this === window) + ':' + (event.target === window));\
             }\
             window.addEventListener('load', onLoad);\
             window.onload = function () { log.push('onload'); }\
             </script><p>page</p>",
        );
        assert!(p.js.borrow().run_ready_scripts());
        p.expect("seen.join(',')", "loading");
        p.expect("document.readyState", "loading");
        let mut life = Lifecycle::default();
        assert!(p.js.borrow().advance_lifecycle(&mut life));
        p.expect("log.join('|')", "dcl:interactive:true:true");
        p.expect("document.readyState", "interactive");
        assert!(p.js.borrow().advance_lifecycle(&mut life));
        p.expect(
            "log.join('|')",
            "dcl:interactive:true:true|load:complete:true:true|onload",
        );
        p.expect("document.readyState", "complete");
        assert!(!p.js.borrow().advance_lifecycle(&mut life));
        p.expect("log.length", "3");
        // a page without handlers loads just the same
        let quiet = Page::new("<p>x</p>");
        let mut life = Lifecycle::default();
        assert!(quiet.js.borrow().advance_lifecycle(&mut life));
        assert!(quiet.js.borrow().advance_lifecycle(&mut life));
        assert!(!quiet.js.borrow().advance_lifecycle(&mut life));
        quiet.expect("document.readyState", "complete");
    }

    fn document_cookie_goes_through_the_jar() {
        let p = Page::new("<p>x</p>");
        p.expect("document.cookie", "");
        // every assignment lands at once
        p.eval(
            "document.cookie = 'a=1; path=/'; document.cookie = 'b=2'; var seen = document.cookie;",
        );
        p.expect("seen", "a=1; b=2");
        p.expect("document.cookie", "a=1; b=2");
        // junk stores nothing
        p.eval(
            "document.cookie = '; path=/'; document.cookie = ''; document.cookie = 'gone; path=/';",
        );
        p.expect("document.cookie", "a=1; b=2");
        let jar = p
            .browser
            .borrow()
            .loader
            .cookie_pairs("http://test.local/page.html");
        assert_eq!(
            jar,
            [
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "2".to_string())
            ]
        );
        // other hosts see none of it
        assert!(p
            .browser
            .borrow()
            .loader
            .cookie_pairs("http://other.invalid/")
            .is_empty());
    }

    fn scrolling_tells_the_page() {
        let p = Page::new("<div style=\"height: 3000px\"></div>");
        p.eval(
            r#"
            var log = [];
            window.onscroll = function (e) { log.push('scroll:' + (this === window) + ':' + e.type); };
            document.addEventListener('scroll', function (e) {
                log.push('doc:' + (e.target === document) + ':' + window.scrollY);
            });
            window.scrollTo(0, 250);
            "#,
        );
        assert_eq!(p.browser.borrow().scroll, 250.0);
        p.fire(EventInit::new("scroll", EventTarget::Document));
        p.expect("log.join('|')", "doc:true:250|scroll:true:scroll");
        // `window.scrollY` says at once where a scroll put the page; it
        // scrolls as far as it can
        p.eval("window.scrollBy(0, 50); var y = window.scrollY; window.scrollTo(0, 99999); var far = window.scrollY; document.documentElement.scrollTop = 20;");
        p.expect("y + '/' + window.scrollY", "300/20");
        p.expect("window.scrollY + '/' + document.body.scrollTop", "20/20");
        assert!(
            p.got("far").parse::<f64>().unwrap() > 2200.0,
            "clamped to the page: {}",
            p.got("far")
        );
    }

    fn history_moves_within_the_page() {
        let p = Page::new("<p id=\"sec\">x</p>");
        // as a load of the page leaves it
        p.browser
            .borrow_mut()
            .add_entry("http://test.local/page.html", false);
        p.expect("history.length + '/' + (history.state === null)", "1/true");
        p.expect(
            "location.host + ' ' + location.origin + ' ' + location.port",
            "test.local http://test.local ",
        );
        // pushState: an entry of its own, the address changes, nothing loads
        p.eval("history.pushState({page: 2}, '', '/page2.html?x=1#sec');");
        p.expect(
            "location.pathname + location.search + location.hash",
            "/page2.html?x=1#sec",
        );
        p.expect("history.length + '/' + history.state.page", "2/2");
        {
            let b = p.browser.borrow();
            assert_eq!(b.url_bar, "http://test.local/page2.html?x=1#sec");
            assert!(!b.loading, "nothing was asked for");
            assert!(b.js_navigate.is_none());
        }
        // replaceState: the entry the page is on, another address and state
        p.eval("history.replaceState({page: 1}, 't', '/one.html');");
        p.expect(
            "location.href + ' ' + history.length + ' ' + history.state.page",
            "http://test.local/one.html 2 1",
        );
        p.eval("history.pushState({page: 2}, '', '/two.html');");
        p.eval("history.pushState({page: 3}, '', '/three.html');");
        p.expect(
            "location.href + ' ' + history.length",
            "http://test.local/three.html 4",
        );
        // another origin: refused, and nothing changes
        p.eval("var err = ''; try { history.pushState({}, '', 'http://other.invalid/x.html'); } catch (e) { err = '' + e; }");
        p.expect("err.indexOf('SecurityError') === 0", "true");
        p.expect(
            "location.href + ' ' + history.state.page + ' ' + history.length",
            "http://test.local/three.html 3 4",
        );
        // back: the entry before, reached without a load — the page is told
        p.eval("var seen = []; window.onpopstate = function (e) { seen.push(e.state.page + ':' + location.pathname); }; history.back();");
        p.expect(
            "location.href + ' ' + history.state.page",
            "http://test.local/two.html 2",
        );
        let at = p.browser.borrow_mut().take_popstate();
        assert_eq!(at, Some(2), "the third entry");
        assert!(!p.browser.borrow().loading, "nothing was asked for");
        p.fire(crate::web::popstate(&p.js, at.unwrap()));
        p.expect("seen.join()", "2:/two.html");
        // forward again: the state it was given comes back
        p.eval("history.forward();");
        let at = p.browser.borrow_mut().take_popstate();
        assert_eq!(at, Some(3));
        p.fire(crate::web::popstate(&p.js, at.unwrap()));
        p.expect(
            "seen.join() + ' ' + history.state.page",
            "2:/two.html,3:/three.html 3",
        );
        // go: by a delta — twice back to where replaceState was — and
        // nothing at all when there is nowhere to go
        p.eval("history.go(-2);");
        let at = p.browser.borrow_mut().take_popstate();
        assert_eq!(at, Some(1));
        p.fire(crate::web::popstate(&p.js, at.unwrap()));
        p.expect(
            "location.href + ' ' + history.state.page",
            "http://test.local/one.html 1",
        );
        p.eval("history.go(5); history.go(0); history.go(-9);");
        assert_eq!(
            p.browser.borrow_mut().take_popstate(),
            None,
            "nothing moved"
        );
        p.expect(
            "location.href + ' ' + history.length",
            "http://test.local/one.html 4",
        );
        // the end-of-turn check on `location` does not take a new address for
        // an assignment back
        assert!(p.browser.borrow().js_navigate.is_none());
        // back to an entry a document was loaded from loads it again
        p.eval("history.back();");
        assert_eq!(
            p.browser.borrow_mut().take_popstate(),
            None,
            "no popstate for a load"
        );
        let b = p.browser.borrow();
        assert!(
            b.loading && b.history_idx == 0,
            "the document is asked for again"
        );
    }

    fn location_methods_and_parts_ask_the_browser() {
        let p = Page::new("<p id=\"sec\">x</p>");
        p.browser
            .borrow_mut()
            .add_entry("http://test.local/page.html", false);
        let asked = |p: &Page| {
            let b = p.browser.borrow();
            (
                b.js_navigate.clone(),
                b.js_replace.clone(),
                b.url_bar.clone(),
                b.history.len(),
            )
        };
        // assign: a new entry after the turn; replace and reload: in place
        p.eval("location.assign('/next.html');");
        assert_eq!(asked(&p).0.as_deref(), Some("http://test.local/next.html"));
        p.browser.borrow_mut().js_navigate = None;
        p.eval("location.replace('/other.html');");
        assert_eq!(asked(&p).1.as_deref(), Some("http://test.local/other.html"));
        p.browser.borrow_mut().js_replace = None;
        p.eval("location.reload();");
        assert_eq!(asked(&p).1.as_deref(), Some("http://test.local/page.html"));
        p.browser.borrow_mut().js_replace = None;
        // a part: the address is put together again from the parts
        p.eval("location.pathname = '/part.html';");
        assert_eq!(asked(&p).0.as_deref(), Some("http://test.local/part.html"));
        p.browser.borrow_mut().js_navigate = None;
        p.eval("location.search = '?q=1';");
        assert_eq!(
            asked(&p).0.as_deref(),
            Some("http://test.local/page.html?q=1")
        );
        p.browser.borrow_mut().js_navigate = None;
        p.eval("location.hostname = 'elsewhere.invalid'; location.protocol = 'https:';");
        assert_eq!(
            asked(&p).0.as_deref(),
            Some("https://elsewhere.invalid/page.html")
        );
        p.browser.borrow_mut().js_navigate = None;
        // the fragment alone stays within the page: an entry of its own, and
        // a scroll to the anchor
        p.eval("location.hash = '#sec';");
        let (nav, replace, bar, entries) = asked(&p);
        assert!(
            nav.is_none() && replace.is_none(),
            "no load: {nav:?} {replace:?}"
        );
        assert_eq!(bar, "http://test.local/page.html#sec");
        assert_eq!(entries, 2);
        p.expect("location.hash", "#sec");
        // setting a part to what it already is asks for nothing
        p.eval("location.pathname = '/page.html'; location.hash = '#sec';");
        assert!(asked(&p).0.is_none());
    }

    fn the_url_class_parses_and_comes_apart() {
        let p = Page::new("<p>x</p>");
        p.expect(
            "var u = new URL('/a/b?q=1#f', 'http://test.local/page.html'); [u.href, u.protocol, u.host, u.hostname, u.port, u.pathname, u.search, u.hash, u.origin].join(' ')",
            "http://test.local/a/b?q=1#f http: test.local test.local  /a/b ?q=1 #f http://test.local",
        );
        p.expect(
            "var v = new URL('https://user:pw@Host.Example.com:8443/p%20q?a=b&a=c'); [v.host, v.hostname, v.port, v.username, v.password, v.origin, v.pathname].join(' ')",
            "host.example.com:8443 host.example.com 8443 user pw https://host.example.com:8443 /p%20q",
        );
        // (the engine turns no object into a primitive for `+`:
        // `toString()` is the way with a URL)
        p.expect(
            "[u.toString(), u.toJSON(), new URL(u).href].join(' ')",
            "http://test.local/a/b?q=1#f http://test.local/a/b?q=1#f http://test.local/a/b?q=1#f",
        );
        // what does not parse is a TypeError
        p.expect("(function () { try { new URL('not a url'); return 'no'; } catch (e) { return ('' + e).indexOf('TypeError') === 0; } })()", "true");
        // searchParams
        p.expect(
            "var q = u.searchParams; q.get('q') + ' ' + q.toString()",
            "1 q=1",
        );
        p.expect(
            "var a = v.searchParams; a.getAll('a').join() + ' ' + a.has('a') + ' ' + a.has('z')",
            "b,c true false",
        );
        p.expect(
            "a.append('x', 'y z'); a.set('q', '2'); a.toString()",
            "a=b&a=c&x=y+z&q=2",
        );
        p.expect(
            "a.delete('a'); a.getAll('a').length + ' ' + a.get('q') + ' ' + a.get('none')",
            "0 2 null",
        );
        p.expect(
            "new URLSearchParams('a=1&b=2&a=3&flag').toString()",
            "a=1&b=2&a=3&flag=",
        );
        p.expect(
            "new URLSearchParams([['x', '1'], ['y', '2']]).toString()",
            "x=1&y=2",
        );
        p.expect(
            "var o = new URLSearchParams({x: '1', y: '2'}); o.get('x') + o.get('y')",
            "12",
        );
        p.expect("new URLSearchParams('r=%C3%A9+s%2Bt').get('r')", "é s+t");
    }

    fn post_message_reaches_the_page_on_a_later_turn() {
        let p = Page::new("<p>x</p>");
        p.eval(
            "var got = []; window.onmessage = function (e) { got.push([e.data.n !== undefined ? 'obj' : e.data, e.origin, e.source === window, e.type]); };\n\
             window.postMessage('hi'); window.postMessage({n: 1}, '*'); window.postMessage('dropped', 'http://other.invalid');",
        );
        p.expect("got.length", "0");
        // each message is a turn of its own, and the third never arrives:
        // its target origin is not this document's
        let first = crate::web::message(&p.js).expect("a message");
        p.fire(first);
        p.expect("got[0].join()", "hi,http://test.local,true,message");
        p.expect("got.length", "1");
        p.fire(crate::web::message(&p.js).expect("the second"));
        assert!(
            crate::web::message(&p.js).is_none(),
            "the third was dropped"
        );
        p.expect(
            "got[1].join() + ' ' + got.length",
            "obj,http://test.local,true,message 2",
        );
        // a message with no handler to hear it simply goes
        p.eval("window.onmessage = null; window.postMessage(42);");
        p.fire(crate::web::message(&p.js).expect("the fourth"));
        p.expect("got.length", "2");
    }

    fn scroll_containers_report_their_own_scroll() {
        let p = Page::new(
            "<style>body{margin:0}</style>\
             <div id=\"win\" style=\"height: 100px; overflow: auto\"><div style=\"height: 300px\"></div></div>",
        );
        p.expect(
            "var w = document.getElementById('win'); [w.scrollHeight, w.clientHeight, w.scrollTop].join('/')",
            "300/100/0",
        );
        p.expect("w.scrollTop = 9999; w.scrollTop", "200");
        p.expect("w.scrollTop = -5; w.scrollTop", "0");
        p.eval("w.scrollTop = 40;");
        p.expect("w.scrollTop", "40");
        // the page itself did not move
        p.expect("window.scrollY", "0");
        assert_eq!(p.browser.borrow().scroll, 0.0);
    }

    fn timers_run_on_later_turns() {
        let p = Page::new("<p>x</p>");
        p.eval(
            r#"
            var log = [];
            setTimeout(function () { log.push('timeout'); }, 0);
            var cancelled = setTimeout(function () { log.push('never'); }, 0);
            clearTimeout(cancelled);
            requestAnimationFrame(function (t) { log.push('frame:' + (typeof t === 'number')); });
            log.push('sync');
            "#,
        );
        p.expect("log.join('|')", "sync");
        let due = p.js.borrow().take_due();
        assert_eq!(due.len(), 1);
        for timer in &due {
            p.js.borrow()
                .run_callback(&timer.func, timer.stamped)
                .unwrap();
        }
        p.expect("log.join('|')", "sync|timeout");
        // the frame waits for its 16 ms
        std::thread::sleep(std::time::Duration::from_millis(40));
        let due = p.js.borrow().take_due();
        assert_eq!(due.len(), 1);
        assert!(due[0].stamped);
        p.js.borrow().run_callback(&due[0].func, true).unwrap();
        p.expect("log.join('|')", "sync|timeout|frame:true");
        assert!(p.js.borrow().take_due().is_empty());
        // intervals re-arm themselves
        p.eval("var ticks = 0; var id = setInterval(function () { ticks++; }, 10);");
        std::thread::sleep(std::time::Duration::from_millis(60));
        let due = p.js.borrow().take_due();
        assert_eq!(due[0].interval_ms, Some(10.0));
        p.js.borrow().run_callback(&due[0].func, false).unwrap();
        // the shell re-arms it under the same id, so `clearInterval` still finds it
        p.js.borrow().rearm(&due[0]);
        p.expect("ticks", "1");
        p.eval("clearInterval(id);");
        assert!(p.js.borrow().timers.borrow().is_empty());
    }

    fn title_and_location_reach_the_shell() {
        let p = Page::new("<title>Old</title><p>x</p>");
        p.expect("document.title", "Old");
        p.eval("document.title = 'New title';");
        assert_eq!(p.browser.borrow().doc_title, "New title");
        p.expect("document.title", "New title");
        p.expect(
            "document.URL + ' ' + location.pathname + ' ' + location.host + ' ' + (document.body.ownerDocument === document)",
            "http://test.local/page.html /page.html test.local true",
        );
        // relative hrefs resolve against the document
        p.eval("location.href = '/next.html';");
        assert_eq!(
            p.browser.borrow().js_navigate.as_deref(),
            Some("http://test.local/next.html")
        );
        // staying on the page asks for nothing
        p.browser.borrow_mut().js_navigate = None;
        p.eval("location.href = 'http://test.local/page.html';");
        assert!(p.browser.borrow().js_navigate.is_none());
    }

    /// The commands of the canvas `id` on `p`.
    fn commands_of(p: &Page, id: &str) -> Rc<RefCell<uf_layout::CanvasCommands>> {
        let id = p.id(id).borrow().id;
        p.browser
            .borrow()
            .canvases
            .get(&id)
            .cloned()
            .unwrap_or_else(|| panic!("canvas #{id} has no context"))
    }

    fn the_2d_context_records_its_draws() {
        let p = Page::new("<canvas id=\"c\" width=\"220\" height=\"90\"></canvas><p>x</p>");
        p.eval(
            "var ctx = document.getElementById('c').getContext('2d');
            ctx.fillStyle = '#e5484d';
            ctx.fillRect(10, 20, 30, 40);
            ctx.strokeStyle = 'rgb(20, 65, 125)';
            ctx.lineWidth = 4;
            ctx.strokeRect(1, 2, 3, 4);
            ctx.beginPath();
            ctx.moveTo(5, 5);
            ctx.lineTo(50, 5);
            ctx.arc(50, 30, 20, 0, 6.2832, false);
            ctx.fill();",
        );
        // the context is one object per canvas, and it knows its canvas
        p.expect(
            "document.getElementById('c').getContext('2d') === ctx",
            "true",
        );
        p.expect("ctx.canvas === document.getElementById('c')", "true");
        // a colour reads back in the form the browser writes it in
        p.expect("ctx.fillStyle", "#e5484d");
        p.expect("ctx.strokeStyle", "#14417d");
        p.expect("ctx.lineWidth", "4");
        // only the draws are in the list, each with the state it was made under
        let ops = commands_of(&p, "c").borrow().ops.clone();
        assert_eq!(ops.len(), 3, "fillRect, strokeRect and fill");
        let CanvasOp::Fill {
            path,
            even_odd,
            state,
        } = &ops[0]
        else {
            panic!("fillRect is a fill");
        };
        assert!(!even_odd);
        assert_eq!(path.bounds(), Some(((10.0, 20.0), (40.0, 60.0))));
        assert_eq!(state.fill, PaintStyle::Color(Color::rgb(0xe5, 0x48, 0x4d)));
        assert_eq!(state.line_width, 1.0, "it came before the width was set");
        let CanvasOp::Stroke { path, state } = &ops[1] else {
            panic!("strokeRect is a stroke");
        };
        assert_eq!(path.bounds(), Some(((1.0, 2.0), (4.0, 6.0))));
        assert_eq!(
            state.stroke,
            PaintStyle::Color(Color::rgb(0x14, 0x41, 0x7d))
        );
        assert_eq!(state.line_width, 4.0);
        let CanvasOp::Fill { path, state, .. } = &ops[2] else {
            panic!("fill() is a fill");
        };
        assert_eq!(path.subpaths.len(), 1, "the arc joins the line it followed");
        let points = &path.subpaths[0].points;
        assert_eq!(points[0], (5.0, 5.0));
        assert_eq!(points[1], (50.0, 5.0));
        assert!(points.len() > 50, "the arc is a run of pieces");
        let last = *points.last().expect("pieces");
        assert!(
            (f64::from(last.0) - 70.0).abs() < 0.01 && (f64::from(last.1) - 30.0).abs() < 0.01,
            "the full circle ends where it began: {last:?}"
        );
        assert_eq!(state.fill, PaintStyle::Color(Color::rgb(0xe5, 0x48, 0x4d)));

        // a canvas drawn after the first layout: its box picks the commands
        // up on the relayout the fresh context asks for
        p.eval(
            "var d = document.createElement('canvas');
            d.id = 'd'; d.width = 40; d.height = 30;
            document.body.appendChild(d);
            d.getContext('2d').fillRect(0, 0, 10, 10);",
        );
        p.browser.borrow_mut().relayout();
        let did = uf_dom::find_by_id(&p.browser.borrow().doc.as_ref().expect("doc").dom, "d")
            .expect("the added canvas")
            .borrow()
            .id;
        let browser = p.browser.borrow();
        let root = browser.doc.as_ref().and_then(|d| d.layout.root.as_ref());
        let box_ = find_layout_box(root, did).expect("the added canvas is laid out");
        assert!(
            box_.canvas.is_some(),
            "the new canvas's box carries its ops"
        );
        assert!(
            (box_.rect.w - 40.0).abs() < 0.01 && (box_.rect.h - 30.0).abs() < 0.01,
            "the new canvas is its attribute size, {}x{}",
            box_.rect.w,
            box_.rect.h
        );
    }

    fn the_context_state_saves_and_restores() {
        let p = Page::new("<canvas id=\"c\" width=\"220\" height=\"90\"></canvas>");
        p.eval(
            "var ctx = document.getElementById('c').getContext('2d');
            ctx.lineWidth = 3; ctx.lineCap = 'round'; ctx.lineJoin = 'bevel'; ctx.miterLimit = 5;
            ctx.setLineDash([1, 2, 3]); ctx.lineDashOffset = 1.5;
            ctx.font = 'italic bold 12px Arial'; ctx.textAlign = 'center'; ctx.textBaseline = 'top';
            ctx.globalAlpha = 0.25; ctx.translate(5, 6);
            ctx.save();
            ctx.lineWidth = 9; ctx.globalAlpha = 1; ctx.setLineDash([]); ctx.resetTransform();
            ctx.font = '20px serif'; ctx.textAlign = 'left'; ctx.lineCap = 'square'; ctx.lineDashOffset = -2;",
        );
        // under the save: everything changed
        p.expect(
            "[ctx.lineWidth, ctx.globalAlpha, ctx.getLineDash().length, ctx.font, ctx.textAlign, ctx.lineCap, ctx.lineDashOffset, ctx.getTransform().isIdentity].join('|')",
            "9|1|0|20px serif|left|square|-2|true",
        );
        p.eval("ctx.restore();");
        // and back again
        p.expect(
            "[ctx.lineWidth, ctx.globalAlpha, ctx.getLineDash().join(','), ctx.font, ctx.textAlign, ctx.textBaseline, ctx.lineCap, ctx.lineJoin, ctx.miterLimit, ctx.lineDashOffset, ctx.getTransform().e, ctx.getTransform().f].join('|')",
            "3|0.25|1,2,3,1,2,3|italic bold 12px Arial|center|top|round|bevel|5|1.5|5|6",
        );
        // a value the spec has the context ignore changes nothing
        p.eval(
            "ctx.lineWidth = 0; ctx.lineWidth = -1; ctx.lineWidth = NaN;
            ctx.globalAlpha = 2; ctx.globalAlpha = -0.5;
            ctx.miterLimit = 0; ctx.setLineDash([1, -2]); ctx.setLineDash([NaN]); ctx.lineDashOffset = Infinity;
            ctx.font = 'nonsense'; ctx.font = '12px'; ctx.lineCap = 'ROUND'; ctx.lineJoin = 'sharp';
            ctx.textAlign = 'middle'; ctx.textBaseline = 'centre'; ctx.fillStyle = 'notacolor'; ctx.strokeStyle = '';
            ctx.setTransform(NaN, 0, 0, 1, 0, 0); ctx.translate(Infinity, 1);",
        );
        p.expect(
            "[ctx.lineWidth, ctx.globalAlpha, ctx.miterLimit, ctx.getLineDash().join(','), ctx.lineDashOffset, ctx.font, ctx.lineCap, ctx.lineJoin, ctx.textAlign, ctx.textBaseline, ctx.fillStyle, ctx.strokeStyle, ctx.getTransform().e].join('|')",
            "3|0.25|5|1,2,3,1,2,3|1.5|italic bold 12px Arial|round|bevel|center|top|#000000|#000000|5",
        );
        // the path is not part of the state, and nothing drew yet
        p.eval("ctx.rect(0, 0, 5, 5); ctx.save(); ctx.beginPath(); ctx.restore();");
        assert!(
            commands_of(&p, "c").borrow().path().is_empty(),
            "beginPath is not undone by a restore: the path is not part of the state"
        );
        assert!(commands_of(&p, "c").borrow().is_empty());
        // with nothing saved, a restore does nothing
        p.eval("ctx.restore();");
        p.expect("ctx.lineWidth", "3");
        // a colour with alpha reads back as rgba(), at the eighth of a
        // percent a colour's alpha is kept to
        p.eval("ctx.fillStyle = 'rgba(10, 20, 30, 0.5)';");
        p.expect("ctx.fillStyle", "rgba(10, 20, 30, 0.5019607843137255)");
    }

    fn the_context_transforms_and_builds_paths() {
        let p = Page::new("<canvas id=\"c\" width=\"600\" height=\"600\"></canvas>");
        p.eval(
            "var ctx = document.getElementById('c').getContext('2d'); var err = '';
            ctx.translate(10, 20); ctx.scale(2, 3);
            var t = [ctx.getTransform().a, ctx.getTransform().b, ctx.getTransform().c, ctx.getTransform().d, ctx.getTransform().e, ctx.getTransform().f, ctx.getTransform().is2D].join(',');
            ctx.setTransform(1, 0, 0, 1, 0, 0);
            var identity = ctx.getTransform().isIdentity;
            ctx.transform(2, 0, 0, 2, 5, 5);
            ctx.rotate(0); ctx.scale(1, 1); ctx.translate(0, 0);
            var after = ctx.getTransform().a + ',' + ctx.getTransform().e;
            ctx.setTransform({a: 1, b: 0, c: 0, d: 1, e: 7, f: 8});
            var fromObject = ctx.getTransform().e + ',' + ctx.getTransform().f;
            try { ctx.arc(0, 0, -1, 0, 1, false); } catch (e) { err += 'arc:' + ('' + e).indexOf('IndexSizeError') + ' '; }
            try { ctx.ellipse(0, 0, -2, 1, 0, 0, 1, false); } catch (e) { err += 'ellipse:' + ('' + e).indexOf('IndexSizeError') + ' '; }
            try { ctx.arcTo(0, 0, 1, 1, -1); } catch (e) { err += 'arcTo:' + ('' + e).indexOf('IndexSizeError') + ' '; }
            try { ctx.arc(0, 0, 1, NaN, 1, false); err += 'no-throw '; } catch (e) { err += 'threw '; }
            try { ctx.setLineDash(5); } catch (e) { err += 'dash:' + ('' + e).indexOf('TypeError') + ' '; }
            try { document.getElementById('c').getContext('webgl'); } catch (e) { err += 'kind:' + ('' + e).indexOf('TypeError'); }",
        );
        p.expect("t", "2,0,0,3,10,20,true");
        p.expect("identity", "true");
        p.expect("after", "2,5");
        p.expect("fromObject", "7,8");
        p.expect("err", "arc:0 ellipse:0 arcTo:0 no-throw dash:0 kind:0");
        p.eval(
            "ctx.beginPath(); ctx.moveTo(0, 0);
            ctx.bezierCurveTo(0, 100, 100, 100, 100, 0);
            ctx.quadraticCurveTo(150, -50, 200, 0);
            ctx.arcTo(250, 0, 250, 50, 10);
            ctx.ellipse(300, 50, 10, 5, 0, 0, 6.2832, false);
            ctx.rect(400, 400, 10, 10);
            ctx.fill('evenodd');
            ctx.moveTo(NaN, 1); ctx.lineTo(2, Infinity); ctx.rect(0, 0, NaN, 1);
            ctx.stroke();",
        );
        let ops = commands_of(&p, "c").borrow().ops.clone();
        assert_eq!(ops.len(), 2, "a fill and a stroke");
        let CanvasOp::Fill {
            path,
            even_odd: true,
            ..
        } = &ops[0]
        else {
            panic!("the fill, by the even-odd rule");
        };
        let subpaths = &path.subpaths;
        assert_eq!(subpaths.len(), 2, "the curve run, and the rect of its own");
        let points = &subpaths[0].points;
        assert_eq!(points[0], (0.0, 0.0));
        // the cubic bows as far as the middle of its control polygon
        let deepest = points.iter().map(|q| q.1).fold(f32::MIN, f32::max);
        assert!(near(f64::from(deepest), 75.0), "deepest {deepest}");
        // it ends with the ellipse's last piece, on its rim about (300, 50)
        let last = *points.last().expect("pieces");
        let close = |x: f64, y: f64| {
            (f64::from(last.0) - x).abs() < 0.01 && (f64::from(last.1) - y).abs() < 0.01
        };
        assert!(close(310.0, 50.0) || close(300.0, 55.0), "last {last:?}");
        assert!(subpaths[1].closed);
        assert_eq!(
            subpaths[1].points,
            [
                (400.0, 400.0),
                (410.0, 400.0),
                (410.0, 410.0),
                (400.0, 410.0)
            ]
        );
        // the stroke was asked for after pieces that were not numbers: they
        // added nothing, so the path is the one that was filled
        let CanvasOp::Stroke { path, .. } = &ops[1] else {
            panic!("the stroke");
        };
        assert_eq!(path.subpaths.len(), 2);
        assert_eq!(path.subpaths[0].points.len(), points.len());
        // a draw with an argument that is not a number draws nothing
        p.eval("ctx.fillRect(NaN, 0, 10, 10); ctx.strokeRect(0, 0, Infinity, 1); ctx.clearRect();");
        assert_eq!(commands_of(&p, "c").borrow().ops.len(), 2);
    }

    fn the_context_measures_text_and_makes_gradients() {
        let p = Page::new("<canvas id=\"c\" width=\"220\" height=\"90\"></canvas>");
        p.eval(
            "var ctx = document.getElementById('c').getContext('2d'); var err = '';
            var w10 = ctx.measureText('Hello World').width;
            var small = ctx.measureText('Hi').width;
            ctx.font = 'bold 20px Arial';
            var w20 = ctx.measureText('Hello World').width;
            ctx.textAlign = 'right';
            var r = ctx.measureText('Hello World');
            var box = r.actualBoundingBoxLeft > r.actualBoundingBoxRight && r.actualBoundingBoxLeft > w20 / 2;
            var ascent = r.fontBoundingBoxAscent >= r.actualBoundingBoxAscent && r.alphabeticBaseline === 0;
            ctx.textAlign = 'start'; ctx.font = '10px sans-serif';
            var g = ctx.createLinearGradient(0, 0, 100, 0);
            g.addColorStop(1, 'rgba(0, 0, 255, 0.5)'); g.addColorStop(0, 'red');
            try { g.addColorStop(1.5, 'red'); } catch (e) { err += 'offset:' + ('' + e).indexOf('IndexSizeError') + ' '; }
            try { g.addColorStop(0.5, 'notacolor'); } catch (e) { err += 'colour:' + ('' + e).indexOf('SyntaxError') + ' '; }
            ctx.fillStyle = g;
            ctx.fillRect(0, 0, 10, 10);
            var isGradient = ctx.fillStyle;
            g.addColorStop(0.5, 'lime');
            var other = ctx.createRadialGradient(0, 0, 0, 10, 10, 5);
            ctx.strokeStyle = other;
            ctx.fillText('Hi', 5, 6); ctx.strokeText('Ho', 1, 2, 50);
            ctx.fillText(NaN, 0, 0); ctx.strokeText('x', 1, NaN); ctx.fillText('y', 1, 2, NaN);
            try { ctx.createRadialGradient(0, 0, -1, 0, 0, 5); } catch (e) { err += 'radial:' + ('' + e).indexOf('IndexSizeError') + ' '; }
            try { ctx.createLinearGradient(NaN, 0, 1, 1); } catch (e) { err += 'linear:' + ('' + e).indexOf('TypeError'); }
            ctx.fillStyle = {a: 1}; ctx.fillStyle = 5;",
        );
        // the wider the font and the longer the text, the wider the measure
        p.expect("w10 > small && w20 > w10", "true");
        // right-aligned, the glyphs' box is measured back from the right edge
        p.expect("box", "true");
        p.expect("ascent", "true");
        p.expect("isGradient", "[object CanvasGradient]");
        p.expect("err", "offset:0 colour:0 radial:0 linear:0");

        let commands = commands_of(&p, "c");
        let ops = commands.borrow().ops.clone();
        // a fill and three lines of text: the text argument is a string, so
        // `NaN` draws as "NaN" — but a coordinate or a width that is not a
        // number draws nothing
        assert_eq!(ops.len(), 4, "{ops:#?}");
        let CanvasOp::FillText { text, .. } = &ops[3] else {
            panic!("the last draw is a fillText");
        };
        assert_eq!(&**text, "NaN");
        let CanvasOp::Fill { state, .. } = &ops[0] else {
            panic!("the fill");
        };
        let PaintStyle::Gradient(gradient) = &state.fill else {
            panic!("filled with the gradient");
        };
        let gradient = gradient.borrow();
        assert_eq!(
            gradient.kind,
            GradientKind::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 0.0
            }
        );
        assert_eq!(gradient.space, Matrix::IDENTITY);
        // the stops by offset, whichever way round they came; the one added
        // after the draw is in the same gradient the draw holds
        assert_eq!(
            gradient.stops.iter().map(|s| s.0).collect::<Vec<_>>(),
            [0.0, 0.5, 1.0]
        );
        assert_eq!(gradient.stops[1].1, Color::rgb(0, 255, 0));
        assert_eq!(gradient.stops[2].1, Color::rgba(0, 0, 255, 128));
        drop(gradient);
        let CanvasOp::FillText {
            x,
            y,
            text,
            max_width,
            state,
        } = &ops[1]
        else {
            panic!("fillText");
        };
        assert_eq!((*x, *y), (5.0, 6.0));
        assert_eq!(&**text, "Hi");
        assert!(max_width.is_none());
        assert_eq!(state.font.css, "10px sans-serif");
        assert_eq!(state.text_align, CanvasTextAlign::Start);
        let CanvasOp::StrokeText {
            text,
            max_width,
            state,
            ..
        } = &ops[2]
        else {
            panic!("strokeText");
        };
        assert_eq!(&**text, "Ho");
        assert_eq!(*max_width, Some(50.0));
        // stroked with the other gradient, a radial one
        let PaintStyle::Gradient(radial) = &state.stroke else {
            panic!("stroked with the gradient");
        };
        assert!(matches!(
            radial.borrow().kind,
            GradientKind::Radial {
                x1: 10.0,
                y1: 10.0,
                r1: 5.0,
                ..
            }
        ));
        // a style handed something it cannot read keeps the one it had
        let commands = commands.borrow();
        let state = commands.state();
        assert!(matches!(state.fill, PaintStyle::Gradient(_)));
        assert!(matches!(state.stroke, PaintStyle::Gradient(_)));
    }

    fn a_resized_canvas_starts_over() {
        let p = Page::new("<canvas id=\"c\" width=\"220\" height=\"90\"></canvas>");
        p.eval(
            "var c = document.getElementById('c'); var ctx = c.getContext('2d');
            ctx.fillStyle = 'red'; ctx.fillRect(0, 0, 10, 10); ctx.translate(5, 5); ctx.lineWidth = 7;
            c.width = 300;
            var after = [c.getContext('2d') === ctx, ctx.lineWidth, ctx.fillStyle, ctx.getTransform().isIdentity, c.width].join('|');",
        );
        // the context is the same object, back in the state it began with
        p.expect("after", "true|1|#000000|true|300");
        assert!(
            commands_of(&p, "c").borrow().is_empty(),
            "the drawing was cleared with the bitmap"
        );
        // set to the size it already had, a canvas starts over all the same
        p.eval("ctx.fillRect(1, 1, 2, 2); c.height = 90;");
        assert!(commands_of(&p, "c").borrow().is_empty());
        // another attribute leaves the drawing alone
        p.eval("ctx.fillRect(1, 1, 2, 2); c.title = 'chart'; c.id = 'k';");
        assert_eq!(commands_of(&p, "k").borrow().ops.len(), 1);
        // and leaving the page forgets its contexts: the next one's are not
        // mistaken for them
        let Value::DomNode(before) = p.eval("c.getContext('2d')") else {
            panic!("a context");
        };
        p.js.borrow().reset_for_navigation();
        assert!(p.js.borrow().canvas.is_empty());
        let Value::DomNode(after) = p.eval("c.getContext('2d')") else {
            panic!("a context");
        };
        assert!(!Rc::ptr_eq(&after, &before));
    }

    /// `bytes` in base64 (the one encoding a test needs, and nowhere else).
    fn base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            let chars = [(n >> 18) & 63, (n >> 12) & 63, (n >> 6) & 63, n & 63]
                .map(|c| TABLE[c as usize] as char);
            out.push(chars[0]);
            out.push(chars[1]);
            out.push(if chunk.len() > 1 { chars[2] } else { '=' });
            out.push(if chunk.len() > 2 { chars[3] } else { '=' });
        }
        out
    }

    fn a_scripts_images_load_and_tell_it() {
        // a 3 x 2 red PNG, as a data: URL: decoded on the spot, with no network
        let mut pixmap = tiny_skia::Pixmap::new(3, 2).expect("pixmap");
        pixmap.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
        let url = format!(
            "data:image/png;base64,{}",
            base64(&pixmap.encode_png().expect("png"))
        );
        let p = Page::new(
            "<img id=\"in\" src=\"missing.png\"><img id=\"holder\"><canvas id=\"c\" width=\"60\" height=\"40\"></canvas>",
        );
        p.eval(&format!(
            r#"
            var log = [], fired = '';
            var img = new Image(7, 8);
            log.push([img.tagName, img.getAttribute('width'), img.getAttribute('height'), img.complete,
                      img.naturalWidth, img.parentNode === null].join(' '));
            img.onload = function () {{
                fired = ['prop', img.naturalWidth, img.naturalHeight, img.complete].join(':');
            }};
            img.addEventListener('load', function () {{ log.push('listener'); }});
            img.onerror = function () {{ fired = 'error'; }};
            img.src = '{url}';
            // the image is in the store already, though the element is told only once this turn is over
            log.push('set ' + img.complete + ' ' + img.naturalWidth + ' ' + fired);
            "#
        ));
        // once the script has let go: told as a property handler, and as a listener — once each
        p.expect("fired", "prop:3:2:true");
        p.expect("log.join('|')", "IMG 7 8 true 0 true|set true 3 |listener");
        // an image that is not in yet, and one that cannot be had
        p.expect("document.getElementById('in').complete", "false");
        p.eval(
            "var bad = new Image(); var badLog = [];
            bad.onload = function () { badLog.push('load'); };
            bad.onerror = function () { badLog.push('error:' + bad.complete + ':' + bad.naturalWidth); };
            bad.src = 'data:image/png;base64,i_am_not_a_png';",
        );
        p.expect("badLog.join(',')", "error:true:0");
        // the same image asked for again is on hand: told without a new arrival, once
        p.eval(
            "var again = new Image(), againLog = [];
            again.onload = function () { againLog.push('load'); };
            again.src = img.src;",
        );
        p.expect("againLog.join(',')", "load");
        // an element of the document, its source set through the attribute: told once
        // by each kind of handler
        p.eval(
            "var held = document.getElementById('holder'), heldLog = [];
            held.onload = function () { heldLog.push('prop'); };
            held.addEventListener('load', function () { heldLog.push('listener'); });
            held.setAttribute('src', img.src);",
        );
        // (listeners run before an on* handler, whatever the registration order)
        p.expect("heldLog.join(',')", "listener,prop");
        p.expect(
            "[held.complete, held.naturalWidth, held.naturalHeight].join('x')",
            "truex3x2",
        );

        // ---- drawImage, in the onload the image has just arrived in
        p.eval(
            "var ctx = document.getElementById('c').getContext('2d'); var err = '';
            ctx.drawImage(img, 1, 2, 30, 20);
            ctx.drawImage(held, 5, 5);
            try { ctx.drawImage(img, 0, 0, -1, 1, 0, 0, 1, 1); } catch (e) { err += 'neg:' + ('' + e).indexOf('IndexSizeError') + ' '; }
            try { ctx.drawImage(img, 0, 0, 0, 1, 0, 0, 1, 1); } catch (e) { err += 'flat:' + ('' + e).indexOf('IndexSizeError') + ' '; }
            try { ctx.drawImage({}, 0, 0); } catch (e) { err += 'arg:' + ('' + e).indexOf('TypeError') + ' '; }
            ctx.drawImage(document.getElementById('c'), 0, 0);
            ctx.drawImage(img, NaN, 0);
            var incomplete = new Image();
            ctx.drawImage(incomplete, 0, 0);",
        );
        let id = p.id("c").borrow().id;
        let commands = p
            .browser
            .borrow()
            .canvases
            .get(&id)
            .cloned()
            .expect("a context");
        let ops = commands.borrow().ops.clone();
        // the canvas-source and NaN draw drew nothing; an image that is not
        // in yet drew nothing
        assert_eq!(ops.len(), 2, "{ops:#?}");
        let CanvasOp::DrawImage {
            bitmap,
            source,
            dx,
            dy,
            dw,
            dh,
            ..
        } = &ops[0]
        else {
            panic!("drawImage recorded");
        };
        assert_eq!((bitmap.width, bitmap.height), (3, 2));
        assert!(source.is_none());
        assert_eq!((*dx, *dy), (1.0, 2.0));
        assert_eq!((*dw, *dh), (Some(30.0), Some(20.0)));
        let CanvasOp::DrawImage { source, dw, dh, .. } = &ops[1] else {
            panic!("drawImage recorded");
        };
        assert!(source.is_none());
        assert_eq!((*dw, *dh), (None, None), "at its own size");
        p.expect("err", "neg:0 flat:0 arg:0 ");
        // and leaving the page forgets what was waiting
        p.js.borrow().reset_for_navigation();
        assert!(p.js.borrow().images.is_empty());
        assert!(p.js.borrow().canvas.is_empty());
    }
}
