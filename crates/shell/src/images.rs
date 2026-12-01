//! Images a script loads itself: `new Image()`, and what setting an `<img>`'s
//! `src` does when a script does it — the fetch, and the `load` or `error`
//! event that reports how it went.
//!
//! The browser fetches and decodes (see `Browser::fetch_resource`), and
//! records every image that comes in, however it came ([`Browser::image_arrivals`]).
//! An `<img>` of the document is seen by the layout, which asks for it; an
//! element a script holds but has not put in the document — a `new Image()`
//! — is seen by nobody, so the script's setting of its source asks for it
//! here. Either way, when the image is in, every `<img>` waiting for it is
//! told — in a `load` event, or an `error` — once the script's turn is over.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use uf_dom::{Node, NodeId, NodeKind, NodeRef};
use uf_js::Value;

use crate::browser::ImageState;
use crate::js::{native, EventInit, EventTarget, JsRef, JsState};

/// What the page's script-loaded images keep, on the JS state.
#[derive(Default)]
pub(crate) struct Images {
    /// elements a script gave a source that is still on its way, by that
    /// source as written
    waiting: RefCell<HashMap<String, Vec<NodeRef>>>,
    /// the `load`/`error` events to fire once the script's turn is over
    due: RefCell<VecDeque<(NodeRef, &'static str)>>,
}

impl Images {
    /// Forget the previous document's.
    pub(crate) fn reset(&self) {
        self.waiting.borrow_mut().clear();
        self.due.borrow_mut().clear();
    }

    /// Whether nothing is kept.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.waiting.borrow().is_empty() && self.due.borrow().is_empty()
    }
}

/// `Image` on the globals and the window: `new Image(width?, height?)` is a
/// new `<img>` element, not in the document.
pub(crate) fn install(js: &JsRef) {
    let image = native("Image", move |_it, args| {
        let node = Node::element("img");
        for (name, at) in [("width", 0), ("height", 1)] {
            if let Some(value) = args
                .get(at)
                .filter(|v| v.num().is_finite() && v.num() > 0.0)
            {
                set_attr(&node, name, &uf_js::fmt_num(value.num().floor()));
            }
        }
        Ok(Value::DomNode(node))
    });
    let (global, window) = {
        let state = js.borrow();
        let global = state.interp.borrow().global.clone();
        (global, state.window_obj.clone())
    };
    global.declare("Image", image.clone());
    window.borrow_mut().set("Image", image);
}

/// An attribute an element had changed by a script: an `<img>`'s `src` asks
/// for the image (from a property, `setAttribute`, or markup a script parsed).
pub(crate) fn attribute_changed(node: &NodeRef, name: &str, js: &JsState) {
    if name == "src" && uf_dom::tag_name(node) == "img" {
        source_set(node, js);
    }
}

/// An `<img>`'s source as a script changed it: ask for the image, and see the
/// element told when it is in (or that it could not be). One that comes in on
/// the spot — from the cache, or a `data:` URL — is recorded like any other,
/// and told about at the end of the turn; one that was in already is told
/// then too.
pub(crate) fn source_set(node: &NodeRef, js: &JsState) {
    let src = attr_of(node, "src");
    let src = src.trim();
    if src.is_empty() {
        return;
    }
    let before = js.browser.borrow().image_arrivals.len();
    let state = js.browser.borrow_mut().image_state(src);
    // it just came in: the end of the turn tells every element waiting for it
    let just_arrived = js.browser.borrow().image_arrivals[before..]
        .iter()
        .any(|(arrived, _)| arrived == src);
    if state == ImageState::Pending || just_arrived {
        // on its way — or in this very moment, which is reported like any
        // other arrival, to the elements waiting for it
        js.images
            .waiting
            .borrow_mut()
            .entry(src.to_string())
            .or_default()
            .push(node.clone());
    } else {
        let kind = if state == ImageState::Loaded {
            "load"
        } else {
            "error"
        };
        tell(js, node, kind);
    }
}

/// Queue an event for an element, to fire once the script's turn is over.
fn tell(js: &JsState, node: &NodeRef, kind: &'static str) {
    js.images.due.borrow_mut().push_back((node.clone(), kind));
}

/// Tell every `<img>` waiting for an image — the elements a script is
/// holding, and those of the document, which the layout asked for on their
/// own — that it is in (`ok`), or that it could not be had.
fn tell_all(src: &str, ok: bool, js: &JsState) {
    let kind = if ok { "load" } else { "error" };
    let waiting = js
        .images
        .waiting
        .borrow_mut()
        .remove(src)
        .unwrap_or_default();
    // an element the script holds and has since put in the document is told once
    let mut told: Vec<NodeId> = Vec::new();
    for node in waiting {
        told.push(node.borrow().id);
        tell(js, &node, kind);
    }
    for node in uf_dom::walk(&js.document_node()) {
        if uf_dom::tag_name(&node) != "img" || attr_of(&node, "src").trim() != src {
            continue;
        }
        let id = node.borrow().id;
        if !told.contains(&id) {
            told.push(id);
            tell(js, &node, kind);
        }
    }
}

/// Report the images that came in since this last ran, and fire the events
/// queued for images, oldest first. Called once a script's turn is over, and
/// when the shell has taken an image in.
pub(crate) fn fire_due(js: &JsState) {
    let arrivals = std::mem::take(&mut js.browser.borrow_mut().image_arrivals);
    for (src, ok) in arrivals {
        tell_all(&src, ok, js);
    }
    loop {
        let next = js.images.due.borrow_mut().pop_front();
        let Some((node, kind)) = next else {
            return;
        };
        js.dispatch(EventInit::new(kind, EventTarget::Node(node)));
    }
}

/// `img.complete`: nothing to load, or loaded, or given up on.
pub(crate) fn complete(node: &NodeRef, js: &JsState) -> bool {
    let src = attr_of(node, "src");
    let src = src.trim();
    src.is_empty() || !matches!(state_of(src, js), ImageState::Pending)
}

/// `img.naturalWidth` and `img.naturalHeight`: the image's own size in px
/// (0 by 0 until it is in).
pub(crate) fn natural_size(node: &NodeRef, js: &JsState) -> (f64, f64) {
    let src = attr_of(node, "src");
    let browser = js.browser.borrow();
    match browser.images.images.get(src.trim()) {
        Some(image) => (f64::from(image.width), f64::from(image.height)),
        None => (0.0, 0.0),
    }
}

/// Where the image `src` stands, without asking for it.
fn state_of(src: &str, js: &JsState) -> ImageState {
    let browser = js.browser.borrow();
    if browser.images.images.contains_key(src) {
        ImageState::Loaded
    } else if browser.failed_images.contains(src) {
        ImageState::Failed
    } else {
        ImageState::Pending
    }
}

/// An element's attribute, empty when it has none.
fn attr_of(node: &NodeRef, name: &str) -> String {
    uf_dom::attr(node, name).unwrap_or_default()
}

fn set_attr(node: &NodeRef, name: &str, value: &str) {
    if let NodeKind::Element(element) = &mut node.borrow_mut().kind {
        element.set_attr(name, value);
    }
}
