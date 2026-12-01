//! Browser state: documents, navigation history, the render pipeline, and
//! all painting (page content + chrome: omnibox, scrollbar, status).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use tiny_skia::Pixmap;
use uf_css::{Color, ComputedStyle, Position, StyleCtx, Stylesheet, Visibility};
use uf_dom::{NodeId, NodeKind, NodeRef};
use uf_layout::{LayoutBox, LayoutResult, Rect, CLIP_UNBOUNDED};
use uf_render::{clamp_scroll, paint, ImageStore};
use uf_text::TextSystem;

pub const OMNIBOX_H: f32 = 44.0;
pub const SCROLLBAR_W: f32 = 13.0;

/// Pseudo-URL of the "proceed anyway" link on the certificate interstitial.
const ALLOW_CERT_PREFIX: &str = "uf-allow-cert://";

/// `<script type>` values the engine executes (any other type is data).
const JS_TYPES: &[&str] = &[
    "",
    "text/javascript",
    "application/javascript",
    "text/ecmascript",
    "application/ecmascript",
    "module",
];

// ---------------------------------------------------------------- palette

const CHROME_BG: Color = Color::rgb(28, 30, 34);
const CHROME_FG: Color = Color::rgb(230, 232, 236);
const OMNIBOX_BG: Color = Color::rgb(48, 51, 57);
const OMNIBOX_BG_FOCUS: Color = Color::rgb(60, 64, 71);
const ACCENT: Color = Color::rgb(88, 101, 242);
const PAGE_BG: Color = Color::rgb(250, 250, 250);
const SCROLL_TRACK: Color = Color::rgb(226, 226, 230);
const SCROLL_THUMB: Color = Color::rgb(150, 150, 158);

// ---------------------------------------------------------------- welcome page

pub const WELCOME_URL: &str = "about:welcome";

pub const WELCOME_HTML: &str = r#"<!DOCTYPE html>
<html>
<head><style>
h1 { color: #2b3a67; }
.card { background-color: #eef2ff; border: 2px solid #5865f2; padding: 14px; margin: 16px 0; }
code { background-color: #ececec; padding: 2px 5px; }
a { color: #4338ca; }
</style></head>
<body>
<h1>ultrafast</h1>
<p>A from-scratch HTML/CSS/JS engine in Rust. No Chromium, no WebView2 &mdash;
the tokenizer, cascade engine, layout, rasterizer and JS interpreter are all
hand-built in this ~7&nbsp;MB binary.</p>
<div class="card">
<strong>Milestones shipped:</strong>
<ul>
<li>HTML5 tokenizer &amp; tree builder</li>
<li>CSS cascade with selectors, specificity &amp; UA sheet</li>
<li>Block + inline layout with word-wrapping</li>
<li>cosmic-text shaped glyphs, images, scrollbars</li>
<li>ES5-ish-plus JavaScript interpreter (M4)</li>
</ul>
</div>
<p>Try: <a href="https://example.com">example.com</a>,
<a href="https://en.wikipedia.org/wiki/Special:Random">a random Wikipedia article</a>,
or drop a local file: <code>ultrafast file:///C:/some/page.html</code></p>
<pre>preformatted    text
  keeps  its    spacing</pre>
<p>Scroll with the wheel, click links, focus the omnibox (Ctrl+L), reload (F5).</p>
</body>
</html>"#;

// ---------------------------------------------------------------- state

pub struct DocumentState {
    pub dom: NodeRef,
    pub url: String,
    pub layout: LayoutResult,
}

/// An author stylesheet's position in the document. Document order is cascade
/// order: `<link>` sheets and `<style>` blocks interleave exactly as written.
pub struct SheetSlot {
    pub node_id: NodeId,
    /// resolved URL of a `<link rel=stylesheet>`; None for inline `<style>`
    pub href: Option<String>,
    /// parsed external sheet once loaded (inline sheets are re-read at relayout)
    pub sheet: Option<Rc<Stylesheet>>,
    pub failed: bool,
}

/// A `<script>` of the current document. External scripts download in
/// parallel but run in document order.
pub struct ScriptJob {
    pub src: Option<String>,
    pub code: Option<String>,
    pub failed: bool,
}

/// A node's boxes from the last layout, in CSS pixels measured from the top
/// of the document. Inline elements and text nodes get no box of their own:
/// for them `border`, `padding` and `content` are all the extent of their text.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NodeGeometry {
    /// outermost box (the border box)
    pub border: Rect,
    /// inside the border
    pub padding: Rect,
    /// inside the padding
    pub content: Rect,
    /// whether layout gave the node a box of its own
    pub own_box: bool,
}

pub struct Browser {
    /// posts subresource results back to the UI thread; `None` when the
    /// browser is driven without an event loop (tests)
    pub proxy: Option<winit::event_loop::EventLoopProxy<ShellEvent>>,
    /// shaping + rasterization. Loading the system fonts takes seconds, so a
    /// headless browser shares its thread's text system instead of loading them again.
    pub text: Rc<RefCell<TextSystem>>,
    pub images: ImageStore,
    pub doc: Option<DocumentState>,
    pub scroll: f32,
    /// page area in device pixels (window minus the omnibox)
    pub viewport: (u32, u32),
    pub scale: f32,
    pub url_bar: String,
    pub omnibox_focus: bool,
    pub history: Vec<String>,
    pub history_idx: usize,
    pub status: String,
    pub loading: bool,
    /// <title> text of the current document (window title)
    pub doc_title: String,
    /// link currently under the cursor (hover feedback)
    pub hover: Option<uf_layout::LinkRect>,
    /// image store keys with a fetch in flight
    pub pending_images: Vec<String>,
    /// image store keys that failed to load (never retried within a document)
    pub failed_images: HashSet<String>,
    /// images that came in since the page's script last looked, each with
    /// whether it could be had — what tells an `<img>` its `load` or `error`
    pub image_arrivals: Vec<(String, bool)>,
    /// set at the end of every ingest_document (drives the screenshot timer)
    pub just_ingested: bool,
    /// author stylesheets of the current document, in document order
    pub sheets: Vec<SheetSlot>,
    /// the `@font-face` fonts seen so far, each with its resolved URL; those
    /// asked for already are not asked again
    pub font_faces: Vec<(String, String)>,
    /// family names registered in the text system (a second fetch of the
    /// same face is a no-op)
    pub web_fonts: Vec<String>,
    /// family names whose font file failed (404, bad bytes): asked no more
    pub failed_fonts: Vec<String>,
    pub scripts: Vec<ScriptJob>,
    /// index of the next script to execute
    pub next_script: usize,
    /// the layout is stale: recompute before the next paint
    pub needs_relayout: bool,
    /// navigation requested by a script (applied once the script returns)
    pub js_navigate: Option<String>,
    /// navigation a script asked for in the current entry's place
    /// (`location.replace`, `location.reload`); applied once the script returns
    pub js_replace: Option<String>,
    /// For each history entry: whether it was reached without loading a
    /// document (`history.pushState`, a fragment of the page), and the
    /// document that was showing then. Going back to one of this document's
    /// own only tells the page (`popstate`); to any other loads it.
    pub history_in_page: Vec<(bool, u64)>,
    /// the history entry the page is waiting to be told of with a `popstate`
    pub pending_popstate: Option<usize>,
    /// document whose certificate was rejected, if the user chooses to proceed
    pub cert_blocked: Option<String>,
    /// navigation generation: responses tagged with an older epoch are dropped
    pub epoch: u64,
    /// bumped by every `ingest_document`: tells the shell that the document
    /// it is talking to is a new one
    pub doc_epoch: u64,
    /// cookies + cache, confined to the UI thread
    pub loader: uf_net::Loader,
    /// `localStorage`: one file for every origin under the app's data
    /// folder; in memory when there is none (tests, or it cannot be written)
    pub local_storage: RefCell<uf_net::Storage>,
    /// `sessionStorage`: one store for as long as the browser runs
    pub session_storage: RefCell<uf_net::Storage>,
    /// without an event loop (tests): what threads reported for the page,
    /// waiting to be handed to it
    pub inbox: Arc<Mutex<VecDeque<ScriptMessage>>>,
    pub document_bg: Color,
    /// element holding the keyboard focus (painted with a focus ring)
    pub focus: Option<NodeRef>,
    /// how far each scroll container (`overflow: auto` or `scroll` with more
    /// content than room) is scrolled down, in device pixels
    pub scrolls: HashMap<NodeId, f32>,
    /// the drawing commands of each `<canvas>` element, by node id — shared
    /// with the page, which appends to them as its scripts draw
    pub canvases: HashMap<NodeId, Rc<RefCell<uf_layout::CanvasCommands>>>,
}

#[derive(Debug)]
pub enum ShellEvent {
    /// main document response
    Document {
        epoch: u64,
        url: String,
        result: Result<uf_net::Resource, uf_net::LoadError>,
    },
    /// subresource response
    Resource {
        epoch: u64,
        kind: SubResource,
        result: Result<uf_net::Resource, uf_net::LoadError>,
    },
    /// an image fetched on a thread and decoded there: the UI thread never
    /// pays for the decoder (never constructed under cfg(test): fetches
    /// are no-ops there)
    #[cfg_attr(test, allow(dead_code))]
    Image {
        epoch: u64,
        key: String,
        image: Result<Option<uf_render::DecodedImage>, uf_net::LoadError>,
    },
    /// something a script started on a thread finished
    Script { epoch: u64, message: ScriptMessage },
}

/// What a script's network work reports back to the page it was started from.
#[derive(Debug)]
pub enum ScriptMessage {
    /// an asynchronous XMLHttpRequest finished
    Xhr {
        id: u64,
        result: Result<uf_net::request::Response, uf_net::LoadError>,
    },
    /// the next thing that happened on a WebSocket
    Socket {
        id: u64,
        event: Result<uf_net::WsEvent, uf_net::TransportError>,
    },
}

/// Where a thread hands a [`ScriptMessage`] to. With an event loop it is
/// posted as an event of the navigation it was started in; without one
/// (tests) it waits in a queue until the test hands it over.
#[derive(Clone)]
pub enum ScriptSink {
    Loop(winit::event_loop::EventLoopProxy<ShellEvent>, u64),
    Queue(Arc<Mutex<VecDeque<ScriptMessage>>>),
}

impl ScriptSink {
    pub fn send(&self, message: ScriptMessage) {
        match self {
            ScriptSink::Loop(proxy, epoch) => {
                let _ = proxy.send_event(ShellEvent::Script {
                    epoch: *epoch,
                    message,
                });
            }
            ScriptSink::Queue(queue) => queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(message),
        }
    }

    /// What was queued, oldest first (nothing for an event loop).
    #[cfg(test)]
    pub fn take(&self) -> Vec<ScriptMessage> {
        match self {
            ScriptSink::Loop(..) => Vec::new(),
            ScriptSink::Queue(queue) => queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..)
                .collect(),
        }
    }
}

/// Where an image stands for a script that asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageState {
    /// decoded and in the store
    Loaded,
    /// it could not be had: not found, undecodable, or a local file a web page
    /// may not read
    Failed,
    /// on its way
    Pending,
}

/// What finished loading. Images are keyed by their store key (the `src` or
/// `url()` exactly as written in the document).
#[derive(Debug, Clone, PartialEq)]
pub enum SubResource {
    Image(String),
    Script(usize),
    Stylesheet(usize),
    /// a `@font-face` font file, by its family name
    Font(String),
}

/// Escape text for interpolation into generated HTML.
pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A synthetic in-memory HTML document.
fn html_document(url: &str, html: &str) -> uf_net::Resource {
    uf_net::Resource {
        url: url.to_string(),
        status: 200,
        headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
        bytes: html.as_bytes().to_vec(),
    }
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_else(|| url.to_string())
}

/// Hand an event to the UI thread; without an event loop there is nobody to tell.
#[cfg(not(test))]
fn post(proxy: Option<winit::event_loop::EventLoopProxy<ShellEvent>>, event: ShellEvent) {
    if let Some(p) = proxy {
        let _ = p.send_event(event);
    }
}

/// The rectangles of a `t`-thick outline around `(x, y, w, h)`, in window
/// coordinates, with everything above `clip_top` cut away.
pub fn stroke_edges(x: f32, y: f32, w: f32, h: f32, t: f32, clip_top: f32) -> Vec<Rect> {
    if w <= 0.0 || h <= 0.0 || y + h <= clip_top {
        return Vec::new();
    }
    let top = y.max(clip_top);
    let bottom = y + h;
    let t = t.min(w / 2.0).min(h / 2.0);
    vec![
        Rect {
            x,
            y: top,
            w,
            h: (y + t).max(clip_top) - top,
        },
        Rect {
            x,
            y: bottom - t,
            w,
            h: t,
        },
        Rect {
            x,
            y: top,
            w: t,
            h: bottom - top,
        },
        Rect {
            x: x + w - t,
            y: top,
            w: t,
            h: bottom - top,
        },
    ]
}

/// Outline the window rectangle `area` with a `t`-thick stroke of `color`.
fn stroke_rect(pixmap: &mut Pixmap, area: Rect, t: f32, clip_top: f32, color: Color) {
    for edge in stroke_edges(area.x, area.y, area.w, area.h, t, clip_top) {
        uf_render::fill_rect(pixmap, edge.x, edge.y, edge.w, edge.h, color);
    }
}

/// The node with `id` under `root`.
pub fn find_node_by_id(root: &NodeRef, id: NodeId) -> Option<NodeRef> {
    uf_dom::walk(root).into_iter().find(|n| n.borrow().id == id)
}

/// The element a node stands for: itself when it is one, otherwise its
/// nearest ancestor element (the `<a>` around a hit text node, say).
pub fn element_for(node: &NodeRef) -> NodeRef {
    if uf_dom::is_element(node) {
        return node.clone();
    }
    uf_dom::ancestors(node)
        .find(uf_dom::is_element)
        .unwrap_or_else(|| node.clone())
}

/// Deepest-last layout node under a document-space point (hit testing).
/// Content a scroll container moved is found where it was painted to, and
/// nothing a box's `overflow` cuts off is reachable. `y_doc` is the point in
/// the document, `page_scroll` how far the page itself is scrolled: what a
/// sticky box goes by.
pub fn node_at(
    root: &Option<uf_layout::LayoutBox>,
    x: f32,
    y_doc: f32,
    page_scroll: f32,
    scrolls: &HashMap<NodeId, f32>,
) -> Option<NodeId> {
    let root = root.as_ref()?;
    /// A visible region in document coordinates: left, top, right, bottom
    type Region = (f32, f32, f32, f32);
    const ALL: Region = (
        -CLIP_UNBOUNDED,
        -CLIP_UNBOUNDED,
        CLIP_UNBOUNDED,
        CLIP_UNBOUNDED,
    );
    #[allow(clippy::too_many_arguments)]
    fn walk(
        b: &uf_layout::LayoutBox,
        x: f32,
        y: f32,
        y_doc: f32,
        page_scroll: f32,
        clip: Region,
        port_scroll: f32,
        scrolls: &HashMap<NodeId, f32>,
        out: &mut Option<NodeId>,
    ) {
        // children and lines are this box's content, moved up by its scroll,
        // and its `overflow` cuts them off at its padding box
        let own = scrolls.get(&b.node_id).copied().unwrap_or(0.0);
        let content_y = y + own;
        let inner = match b.clip {
            Some(c) => (
                clip.0.max(c.x),
                clip.1.max(c.y),
                clip.2.min(c.x + c.w),
                clip.3.min(c.y + c.h),
            ),
            None => clip,
        };
        // how far the content down to here has been scrolled in all — the page,
        // then every scrolling box on the way — and, for a sticky box in `b`,
        // the scroll that moved the scrolling box it answers to (`b` itself
        // when it scrolls, else the one further up)
        let scrolled = page_scroll + (content_y - y_doc);
        let port_scroll = if b.scroll_extent.is_some() {
            scrolled - own
        } else {
            port_scroll
        };
        for c in &b.children {
            // a sticky box is where the scroll has put it, as it is painted
            let bb = c.border_box();
            let dy = c
                .sticky
                .map_or(0.0, |s| s.shift(bb.y, bb.h, scrolled, port_scroll));
            walk(
                c,
                x,
                content_y - dy,
                y_doc,
                page_scroll,
                inner,
                port_scroll,
                scrolls,
                out,
            );
        }
        for line in &b.all_lines {
            if content_y >= line.y
                && content_y <= line.y + line.height
                && y_doc >= inner.1
                && y_doc <= inner.3
            {
                for r in &line.runs {
                    // hidden inline content is not under the pointer
                    if x >= r.x && x <= r.x + r.width && !r.run.inline().hidden {
                        match &r.run {
                            uf_layout::Run::Text { node_id, .. } => *out = Some(*node_id),
                            uf_layout::Run::Image { node_id, .. } => *out = Some(*node_id),
                            uf_layout::Run::Box { node_id, .. } => *out = Some(*node_id),
                        }
                    }
                }
            }
        }
        // box body itself counts (backgrounds/buttons), within the clip of
        // the boxes around it — which is the one handed in; a hidden box does
        // not, though what it holds goes by its own visibility
        let bb = b.border_box();
        if b.tag != "html"
            && b.tag != "body"
            && b.style.visibility == Visibility::Visible
            && x >= bb.x
            && x <= bb.x + bb.w
            && y >= bb.y
            && y <= bb.y + bb.h
            && x >= clip.0
            && x <= clip.2
            && y_doc >= clip.1
            && y_doc <= clip.3
            && out.is_none()
        {
            *out = Some(b.node_id);
        }
    }
    let mut out = None;
    walk(
        root,
        x,
        y_doc,
        y_doc,
        page_scroll,
        ALL,
        0.0,
        scrolls,
        &mut out,
    );
    out
}

/// The store behind `localStorage`. With the app's data folder, it is the
/// file every origin's entries live in between runs; in a test, or when the
/// folder cannot be had or the file opened, it is kept in memory only.
fn open_local_storage() -> uf_net::Storage {
    #[cfg(test)]
    {
        uf_net::Storage::in_memory()
    }
    #[cfg(not(test))]
    {
        let Some(base) = std::env::var_os("LOCALAPPDATA") else {
            return uf_net::Storage::in_memory();
        };
        let dir = std::path::PathBuf::from(base).join("ultrafast-browser");
        if let Err(error) = std::fs::create_dir_all(&dir) {
            eprintln!("[storage] {dir:?} cannot be created, localStorage stays in memory: {error}");
            return uf_net::Storage::in_memory();
        }
        match uf_net::Storage::open(&dir.join("local-storage.json")) {
            Ok(store) => store,
            Err(error) => {
                eprintln!("[storage] the local storage file cannot be read, it is left alone and localStorage stays in memory: {error}");
                uf_net::Storage::in_memory()
            }
        }
    }
}

impl Browser {
    pub fn new(proxy: Option<winit::event_loop::EventLoopProxy<ShellEvent>>) -> Self {
        Self::with_text(proxy, Rc::new(RefCell::new(TextSystem::new())))
    }

    fn with_text(
        proxy: Option<winit::event_loop::EventLoopProxy<ShellEvent>>,
        text: Rc<RefCell<TextSystem>>,
    ) -> Self {
        Browser {
            proxy,
            text,
            images: ImageStore::new(),
            doc: None,
            scroll: 0.0,
            // page area; corrected on the first resize
            viewport: (1024, 1024 - OMNIBOX_H as u32),
            scale: 1.0,
            url_bar: String::new(),
            omnibox_focus: false,
            history: Vec::new(),
            history_idx: 0,
            status: String::from("ready"),
            loading: false,
            doc_title: String::new(),
            hover: None,
            pending_images: Vec::new(),
            failed_images: HashSet::new(),
            image_arrivals: Vec::new(),
            just_ingested: false,
            sheets: Vec::new(),
            font_faces: Vec::new(),
            web_fonts: Vec::new(),
            failed_fonts: Vec::new(),
            scripts: Vec::new(),
            next_script: 0,
            needs_relayout: false,
            js_navigate: None,
            js_replace: None,
            history_in_page: Vec::new(),
            pending_popstate: None,
            cert_blocked: None,
            epoch: 0,
            doc_epoch: 0,
            loader: uf_net::Loader::new(),
            local_storage: RefCell::new(open_local_storage()),
            session_storage: RefCell::new(uf_net::Storage::in_memory()),
            inbox: Arc::new(Mutex::new(VecDeque::new())),
            document_bg: PAGE_BG,
            focus: None,
            scrolls: HashMap::new(),
            canvases: HashMap::new(),
        }
    }

    /// Where work a script starts on a thread reports back to.
    pub fn script_sink(&self) -> ScriptSink {
        match &self.proxy {
            Some(proxy) => ScriptSink::Loop(proxy.clone(), self.epoch),
            None => ScriptSink::Queue(self.inbox.clone()),
        }
    }

    /// The origin the current document's storage belongs to; `None` for a
    /// document without one (about:, data:), which has no storage.
    pub fn storage_origin(&self) -> Option<String> {
        self.doc
            .as_ref()
            .and_then(|doc| uf_net::storage_origin(&doc.url))
    }

    pub fn content_height(&self) -> f32 {
        self.doc
            .as_ref()
            .map(|d| d.layout.content_height)
            .unwrap_or(0.0)
    }

    pub fn page_view_h(&self) -> f32 {
        self.viewport.1 as f32
    }

    /// Device pixels per CSS pixel.
    pub fn css_scale(&self) -> f32 {
        if self.scale > 0.0 {
            self.scale
        } else {
            1.0
        }
    }

    /// The page area in CSS pixels.
    pub fn css_viewport(&self) -> (f32, f32) {
        let s = self.css_scale();
        (self.viewport.0 as f32 / s, self.viewport.1 as f32 / s)
    }

    /// Page scroll offset in CSS pixels.
    pub fn scroll_css(&self) -> f32 {
        self.scroll / self.css_scale()
    }

    /// Scroll the page to `y` CSS pixels (clamped to the document).
    pub fn set_scroll_css(&mut self, y: f64) {
        self.scroll = (y as f32 * self.css_scale()).max(0.0);
        self.clamp_scroll();
    }

    /// How far a scroll container is scrolled down, in CSS pixels (`0` for
    /// elements that are not scroll containers).
    pub fn element_scroll_css(&self, node: &NodeRef) -> f32 {
        let id = node.borrow().id;
        self.scrolls.get(&id).copied().unwrap_or(0.0) / self.css_scale()
    }

    /// Scroll an element's content to `y` CSS pixels. Nothing happens to an
    /// element that is not a scroll container, or beyond what it has to scroll.
    pub fn set_element_scroll_css(&mut self, node: &NodeRef, y: f64) {
        let id = node.borrow().id;
        if let Some(max) = self.scroll_range(id) {
            let next = (y as f32 * self.css_scale()).clamp(0.0, max);
            self.scrolls.insert(id, next);
        }
    }

    /// How far the content of the scroll container `id` reaches below its
    /// top edge, in CSS pixels; `None` for anything that is not one.
    pub fn element_scroll_extent_css(&self, id: NodeId) -> Option<f32> {
        self.scrollable_size(id)
            .map(|(_, extent)| extent / self.css_scale())
    }

    /// How far a scroll container can be scrolled, in device pixels.
    fn scroll_range(&self, id: NodeId) -> Option<f32> {
        let (h, extent) = self.scrollable_size(id)?;
        Some((extent - h).max(0.0))
    }

    /// A scroll container's height and the reach of its content, in device
    /// pixels; `None` when the node does not clip overflowing content.
    fn scrollable_size(&self, id: NodeId) -> Option<(f32, f32)> {
        let doc = self.doc.as_ref()?;
        let b = find_layout_box(doc.layout.root.as_ref(), id)?;
        Some((b.rect.h, b.scroll_extent?))
    }

    /// Scroll what is under a window point by `dy` device pixels: the scroll
    /// container around that point whose range still has room in that
    /// direction, the innermost first. Whether one moved.
    pub fn scroll_element_under(&mut self, x: f32, y: f32, dy: f32) -> bool {
        if y < OMNIBOX_H * self.css_scale() {
            return false;
        }
        let Some(el) = self.element_at(x, y) else {
            return false;
        };
        let around: Vec<NodeId> = std::iter::once(el.clone())
            .chain(uf_dom::ancestors(&el))
            .map(|n| n.borrow().id)
            .collect();
        for id in around {
            let Some(max) = self.scroll_range(id) else {
                continue;
            };
            let now = self.scrolls.get(&id).copied().unwrap_or(0.0);
            let next = (now - dy).clamp(0.0, max);
            if next != now {
                self.scrolls.insert(id, next);
                return true;
            }
        }
        false
    }

    /// How far the scroll containers around `node` moved it up, in device
    /// pixels (a container's own scroll does not move the container).
    fn lifted_by_scrolls(&self, node: &NodeRef) -> f32 {
        uf_dom::ancestors(node)
            .filter_map(|a| self.scrolls.get(&a.borrow().id).copied())
            .sum()
    }

    /// Scroll what is under a window point by `dy` device pixels: the scroll
    /// container there, or else the page (which also takes over once every
    /// container around the point is at the end of its range).
    pub fn wheel_scroll(&mut self, x: f32, y: f32, dy: f32) {
        let by_container = self.scroll_element_under(x, y, dy);
        if !by_container {
            self.scroll -= dy;
            self.clamp_scroll();
        }
    }

    /// True once every script of the document has been executed (failed
    /// ones included): the document is `interactive`.
    pub fn scripts_done(&self) -> bool {
        self.next_script >= self.scripts.len()
    }

    /// The element under a window point (device pixels): the deepest laid-out
    /// node there, as an element; `None` over the chrome or outside the page.
    pub fn element_at(&self, x: f32, y: f32) -> Option<NodeRef> {
        let doc = self.doc.as_ref()?;
        let page_y = y - OMNIBOX_H * self.scale;
        if page_y < 0.0 {
            return None;
        }
        let hit = node_at(
            &doc.layout.root,
            x,
            page_y + self.scroll,
            self.scroll,
            &self.scrolls,
        )?;
        let node = find_node_by_id(&doc.dom, hit)?;
        Some(element_for(&node))
    }

    /// A node's rect relative to the page viewport, in CSS pixels.
    pub fn client_rect(&self, node: &NodeRef) -> Option<Rect> {
        let mut r = self.geometry(node)?.border;
        r.y -= self.scroll_css();
        Some(r)
    }

    /// A node's layout geometry, in CSS pixels from the top of the document.
    /// `None` for nodes that are not laid out (detached, `display: none`).
    pub fn geometry(&self, node: &NodeRef) -> Option<NodeGeometry> {
        let doc = self.doc.as_ref()?;
        let s = self.css_scale();
        // the scroll containers around the node painted it moved up
        let lift = self.lifted_by_scrolls(node);
        let id = node.borrow().id;
        if let Some(b) = find_layout_box(doc.layout.root.as_ref(), id) {
            let c = b.rect;
            let scale = |r: Rect| Rect {
                x: r.x / s,
                y: (r.y - lift) / s,
                w: r.w / s,
                h: r.h / s,
            };
            return Some(NodeGeometry {
                content: scale(c),
                padding: scale(Rect {
                    x: c.x - b.padding.left,
                    y: c.y - b.padding.top,
                    w: c.w + b.padding.left + b.padding.right,
                    h: c.h + b.padding.top + b.padding.bottom,
                }),
                border: scale(b.border_box()),
                own_box: true,
            });
        }
        // no box of its own (inline element, text node): the extent of the
        // text and images inside it
        let ids: HashSet<NodeId> = uf_dom::walk(node).iter().map(|n| n.borrow().id).collect();
        let mut union: Option<Rect> = None;
        let add = |union: &mut Option<Rect>, r: Rect| {
            *union = Some(match *union {
                None => r,
                Some(u) => Rect {
                    x: u.x.min(r.x),
                    y: u.y.min(r.y),
                    w: (u.x + u.w).max(r.x + r.w) - u.x.min(r.x),
                    h: (u.y + u.h).max(r.y + r.h) - u.y.min(r.y),
                },
            });
        };
        if let Some(root) = doc.layout.root.as_ref() {
            root.walk(&mut |b| {
                for line in &b.all_lines {
                    for run in &line.runs {
                        let run_node = match &run.run {
                            uf_layout::Run::Text { node_id, .. } => *node_id,
                            uf_layout::Run::Image { node_id, .. } => *node_id,
                            uf_layout::Run::Box { node_id, .. } => *node_id,
                        };
                        if ids.contains(&run_node) {
                            add(
                                &mut union,
                                Rect {
                                    x: run.x / s,
                                    y: (line.y - lift) / s,
                                    w: run.width / s,
                                    h: line.height / s,
                                },
                            );
                        }
                    }
                }
            });
        }
        let border = union?;
        Some(NodeGeometry {
            border,
            padding: border,
            content: border,
            own_box: false,
        })
    }

    /// The cascaded style of an element: what layout computed for it, or —
    /// for elements layout skipped (inline ones, `display: none`, detached) —
    /// the cascade run here against the document's stylesheets.
    pub fn computed_style(&self, node: &NodeRef) -> Option<ComputedStyle> {
        let doc = self.doc.as_ref()?;
        let root = doc.layout.root.as_ref();
        let id = node.borrow().id;
        if let Some(b) = find_layout_box(root, id) {
            return Some(b.style.clone());
        }
        if !uf_dom::is_element(node) {
            return None;
        }
        // the nearest laid-out ancestor supplies the inherited properties
        let parent_style = uf_dom::ancestors(node)
            .find_map(|a| find_layout_box(root, a.borrow().id).map(|b| b.style.clone()));
        let external: HashMap<NodeId, Rc<Stylesheet>> = self
            .sheets
            .iter()
            .filter_map(|s| s.sheet.clone().map(|sh| (s.node_id, sh)))
            .collect();
        let owned = author_sheets(&doc.dom, &external);
        let authors: Vec<&Stylesheet> = owned.iter().map(|s| &**s).collect();
        Some(uf_css::compute_styles_in(
            node,
            uf_css::ua_stylesheet(),
            &authors,
            parent_style.as_ref(),
            &StyleCtx {
                viewport_width: self.css_viewport().0,
                root_font: self.root_font(),
            },
        ))
    }

    /// The font size `rem` resolves against: the root element's.
    pub fn root_font(&self) -> f32 {
        self.doc
            .as_ref()
            .and_then(|d| d.layout.root.as_ref())
            .filter(|r| r.tag == "html")
            .map(|r| r.style.font_size)
            .unwrap_or(16.0)
    }

    /// `offsetParent`: the nearest positioned ancestor, else `body`; none for
    /// `body` and `html` themselves, or for an element outside the document.
    pub fn offset_parent(&self, node: &NodeRef) -> Option<NodeRef> {
        let doc = self.doc.as_ref()?;
        if !crate::js::contains_node(&doc.dom, node) {
            return None;
        }
        if matches!(uf_dom::tag_name(node).as_str(), "html" | "body") {
            return None;
        }
        let positioned = uf_dom::ancestors(node).find(|a| {
            self.computed_style(a)
                .is_some_and(|s| s.position != Position::Static)
        });
        positioned.or_else(|| uf_dom::find_by_tag(&doc.dom, "body"))
    }

    pub fn clamp_scroll(&mut self) {
        let vh = self.page_view_h();
        self.scroll = clamp_scroll(self.scroll, self.content_height(), vh);
    }

    /// Normalize user-typed input into a URL-ish string.
    pub fn normalize_url(input: &str) -> String {
        let input = input.trim();
        if input.is_empty() {
            return WELCOME_URL.into();
        }
        if input.starts_with("about:") || input.contains("://") {
            return input.to_string();
        }
        if input.starts_with("file:") || std::path::Path::new(input).exists() {
            let p = std::path::Path::new(input)
                .canonicalize()
                .unwrap_or_default();
            if let Ok(u) = url::Url::from_file_path(&p) {
                return u.to_string();
            }
        }
        format!("https://{input}")
    }

    /// Start navigating to `target` (a URL, or an `uf-allow-cert://` request
    /// from the certificate interstitial).
    pub fn navigate(&mut self, target: &str) {
        if target.starts_with(ALLOW_CERT_PREFIX) {
            if let Some(url) = self.cert_blocked.take() {
                self.loader.allow_invalid_certs_for(&url);
                self.load(&url);
            }
            return;
        }
        let url = Self::normalize_url(target);

        if let Some(cur_url) = self.doc.as_ref().map(|d| d.url.clone()) {
            let cur_base = cur_url.split('#').next().unwrap_or("").to_string();
            if let Some((base, frag)) = url.split_once('#') {
                // same-document fragment navigation (#anchor on the current page)
                if (base.is_empty() || base == cur_base) && !frag.is_empty() {
                    let frag = frag.to_string();
                    self.url_bar = url.clone();
                    if let Some(d) = self.doc.as_mut() {
                        d.url = url.clone();
                    }
                    // an entry of its own, as in a browser, to go back to
                    self.add_entry(&url, true);
                    self.scroll_to_fragment(&frag);
                    return;
                }
            } else if url == cur_base {
                return; // same document, nothing to do
            }
        }

        if let Some(cur) = self.history.get(self.history_idx) {
            if *cur == url {
                // reload-ish: just repaint
                return;
            }
        }
        self.add_entry(&url, false);
        self.load(&url);
    }

    /// Put `url` after the current entry as the new one to show, dropping
    /// whatever was ahead; `in_page` when it was reached without a load.
    pub fn add_entry(&mut self, url: &str, in_page: bool) {
        self.history.truncate(self.history_idx + 1);
        self.history_in_page.truncate(self.history_idx + 1);
        self.history.push(url.to_string());
        self.history_in_page.push((in_page, self.doc_epoch));
        self.history_idx = self.history.len() - 1;
    }

    /// `history.pushState(state, title, url)`: an entry for `url` after the
    /// current one, reached without loading it — the document is showing
    /// `url` from now on. Whether there was one to add.
    pub fn push_history(&mut self, url: &str) -> bool {
        if self.doc.is_none() {
            return false;
        }
        self.add_entry(url, true);
        self.show_url(url);
        true
    }

    /// `history.replaceState(state, title, url)`: the current entry is for
    /// `url` from now on, reached without loading it.
    pub fn replace_history(&mut self, url: &str) -> bool {
        if self.doc.is_none() || self.history.is_empty() {
            return false;
        }
        self.history[self.history_idx] = url.to_string();
        self.history_in_page
            .resize(self.history.len(), (false, self.doc_epoch));
        self.history_in_page[self.history_idx] = (true, self.doc_epoch);
        self.show_url(url);
        true
    }

    /// The document is showing `url`: the address bar and `location` say so.
    fn show_url(&mut self, url: &str) {
        self.url_bar = url.to_string();
        if let Some(d) = self.doc.as_mut() {
            d.url = url.to_string();
        }
    }

    /// The `popstate` the page is waiting for, if any: the history entry
    /// the user or a script went back or forward to.
    pub fn take_popstate(&mut self) -> Option<usize> {
        self.pending_popstate.take()
    }

    /// `history.go(delta)`: back by one on -1, forward on 1; nothing on 0.
    /// Whether the current entry changed.
    pub fn go(&mut self, delta: i32) -> bool {
        let target = self.history_idx as i64 + delta as i64;
        if target < 0 || target >= self.history.len() as i64 || delta == 0 {
            return false;
        }
        self.traverse_to(target as usize)
    }

    /// Show history entry `to`: an in-page one of this document's only moves
    /// within the page (and the page is told); anything else is loaded.
    fn traverse_to(&mut self, to: usize) -> bool {
        self.history_idx = to;
        let url = self.history[to].clone();
        if self.history_in_page.get(to) == Some(&(true, self.doc_epoch)) {
            self.show_url(&url);
            self.pending_popstate = Some(to);
        } else {
            self.load(&url);
        }
        true
    }

    /// Drop everything that belonged to the previous document.
    fn begin_navigation(&mut self) {
        self.scroll = 0.0;
        self.scrolls.clear();
        self.canvases.clear();
        self.hover = None;
        self.cert_blocked = None;
        self.sheets.clear();
        self.font_faces.clear();
        self.web_fonts.clear();
        self.failed_fonts.clear();
        self.scripts.clear();
        self.next_script = 0;
        self.pending_images.clear();
        self.failed_images.clear();
        self.js_navigate = None;
        self.image_arrivals.clear();
        self.js_replace = None;
        self.pending_popstate = None;
    }

    pub fn load(&mut self, url: &str) {
        self.begin_navigation();
        self.url_bar = url.to_string();
        if url == WELCOME_URL {
            self.ingest_document(&html_document(url, WELCOME_HTML));
            return;
        }
        self.loading = true;
        self.status = format!("loading {url}…");
        self.epoch += 1;
        let epoch = self.epoch;
        let target = url.to_string();
        let posted = target.clone();
        self.fetch_async(&target, move |result| ShellEvent::Document {
            epoch,
            url: posted,
            result,
        });
    }

    pub fn go_back(&mut self) -> bool {
        (self.history_idx > 0)
            .then(|| self.history_idx - 1)
            .is_some_and(|to| self.traverse_to(to))
    }

    pub fn go_forward(&mut self) -> bool {
        let to = self.history_idx + 1;
        (to < self.history.len())
            .then_some(to)
            .is_some_and(|to| self.traverse_to(to))
    }

    pub fn reload(&mut self) {
        if let Some(url) = self.history.get(self.history_idx) {
            let url = url.clone();
            self.load(&url);
        }
    }

    /// Parse + style + layout a loaded document and start its subresource
    /// loads. Runs on the UI thread.
    pub fn ingest_document(&mut self, resource: &uf_net::Resource) {
        self.loader.note_response(resource);
        let dom = uf_html::parse_document(&resource.text());
        let url = resource.url.clone();
        let status = resource.status;
        self.sheets = collect_sheets(&dom, &url);
        self.scripts = collect_scripts(&dom, &url);
        self.next_script = 0;
        self.js_navigate = None;
        self.js_replace = None;
        self.pending_popstate = None;

        // words of the previous document are never needed again
        self.text.borrow_mut().clear_cache();
        let layout = self.compute_layout(&dom);
        self.document_bg = PAGE_BG;
        self.scroll = 0.0;

        if std::env::var("UF_DEBUG_LAYOUT").is_ok() {
            eprintln!(
                "[layout] lines={} links={} images={} h={}",
                layout.root.as_ref().map(count_lines).unwrap_or(0),
                layout.links.len(),
                layout.images.len(),
                layout.content_height
            );
            if let Some(root) = layout.root.as_ref() {
                dump_lines(root, 0);
            }
        }
        let title = document_title(&dom);
        self.doc = Some(DocumentState { dom, url, layout });
        self.loading = false;
        self.doc_title = title;
        self.doc_epoch += 1;
        self.status = if status == 200 {
            format!("{} — done", resource.url)
        } else {
            format!("{} — HTTP {}", resource.url, status)
        };
        self.queue_missing_images();
        self.fetch_subresources();
        self.needs_relayout = false;
        self.just_ingested = true;
    }

    /// Replace the page with an error document for a failed navigation. A
    /// rejected certificate gets an interstitial with a "proceed anyway" link.
    pub fn show_error(&mut self, url: &str, error: &uf_net::LoadError) {
        self.loading = false;
        let host = host_of(url);
        let (title, detail, proceed) = match error {
            uf_net::LoadError::Certificate(msg) => {
                self.cert_blocked = Some(url.to_string());
                (
                    "Your connection is not private",
                    format!(
                        "The certificate presented by <strong>{}</strong> could not be \
                         verified: {}",
                        escape_html(&host),
                        escape_html(msg)
                    ),
                    format!(
                        "<p><a href=\"{ALLOW_CERT_PREFIX}proceed\">Proceed to {} (unsafe)</a></p>",
                        escape_html(&host)
                    ),
                )
            }
            other => (
                "Couldn't load page",
                escape_html(&other.to_string()),
                String::new(),
            ),
        };
        let page = format!(
            "<html><head><title>{title}</title></head><body>\
             <h1>{title}</h1>\
             <p>Couldn't load <code>{}</code></p><p>{detail}</p>{proceed}\
             <p><a href=\"{WELCOME_URL}\">back to welcome</a></p></body></html>",
            escape_html(url)
        );
        self.status = format!("failed: {error}");
        self.ingest_document(&html_document(url, &page));
    }

    /// Update the document title from a script's `document.title` assignment.
    pub fn set_document_title(&mut self, title: String) {
        self.doc_title = title;
    }

    /// Scroll to a named fragment (#id or <a name>) in the current document.
    pub fn scroll_to_fragment(&mut self, frag: &str) -> bool {
        let Some(doc) = self.doc.as_ref() else {
            return false;
        };
        let target = uf_dom::find_by_id(&doc.dom, frag).or_else(|| {
            // <a name="frag"> legacy
            uf_dom::walk(&doc.dom)
                .into_iter()
                .find(|n| uf_dom::attr(n, "name").map(|v| v == frag).unwrap_or(false))
        });
        let Some(node) = target else {
            return false;
        };
        let node_id = node.borrow().id;
        let rect = doc
            .layout
            .root
            .as_ref()
            .and_then(|root| find_layout_rect(root, node_id));
        if let Some(r) = rect {
            self.scroll = (r.y - 12.0).max(0.0);
            self.clamp_scroll();
            return true;
        }
        false
    }

    /// Style + layout `dom` with the document's stylesheets in cascade order.
    fn compute_layout(&mut self, dom: &NodeRef) -> LayoutResult {
        let external: HashMap<NodeId, Rc<Stylesheet>> = self
            .sheets
            .iter()
            .filter_map(|s| s.sheet.clone().map(|sh| (s.node_id, sh)))
            .collect();
        let authors = author_sheets(dom, &external);
        let authors: Vec<&Stylesheet> = authors.iter().map(|s| &**s).collect();
        let dims = self.images.dims_map();
        let mut text = self.text.borrow_mut();
        uf_layout::layout_with_canvases(
            dom,
            &authors,
            self.viewport.0 as f32,
            self.viewport.1 as f32,
            self.scale,
            &mut text,
            &dims,
            Some(&self.canvases),
        )
    }

    pub fn relayout(&mut self) {
        let Some(doc) = &self.doc else {
            return;
        };
        let dom = doc.dom.clone();
        let new_layout = self.compute_layout(&dom);
        if let Some(d) = self.doc.as_mut() {
            d.layout = new_layout;
        }
        self.clamp_scroll();
        self.clamp_element_scrolls();
        self.queue_missing_images();
        self.needs_relayout = false;
    }

    /// After a new layout: containers that no longer overflow forget their
    /// scroll offset, the others keep it within what they have to scroll.
    fn clamp_element_scrolls(&mut self) {
        if self.scrolls.is_empty() {
            return;
        }
        let Some(root) = self.doc.as_ref().and_then(|d| d.layout.root.as_ref()) else {
            return;
        };
        self.scrolls.retain(|id, offset| {
            match find_layout_box(Some(root), *id).and_then(|b| b.scroll_extent) {
                Some(extent) => {
                    let h = find_layout_box(Some(root), *id).map_or(0.0, |b| b.rect.h);
                    *offset = offset.clamp(0.0, (extent - h).max(0.0));
                    true
                }
                None => false,
            }
        });
    }

    /// True when something invalidated the layout since the last paint.
    pub fn take_relayout(&mut self) -> bool {
        std::mem::take(&mut self.needs_relayout)
    }

    /// Track the window size (device pixels) and scale factor; relayout when
    /// the page area (everything below the omnibox) changed. Returns whether
    /// it did (the shell turns that into a `resize` event).
    pub fn resize(&mut self, w: u32, h: u32, scale: f32) -> bool {
        let scale_changed = (scale - self.scale).abs() > f32::EPSILON;
        let bar = (OMNIBOX_H * scale) as u32;
        let page = (w, h.saturating_sub(bar));
        let size_changed = page != self.viewport;
        self.viewport = page;
        self.scale = scale;
        if self.doc.is_some() && (scale_changed || size_changed) {
            self.relayout();
        }
        scale_changed || size_changed
    }

    /// Start fetching every image the laid-out document references that is
    /// neither loaded nor known-failed. Store key = the URL as written.
    pub fn queue_missing_images(&mut self) {
        let Some(doc) = self.doc.as_ref() else {
            return;
        };
        let mut targets: Vec<(String, String)> = Vec::new();
        for img in &doc.layout.images {
            let src = &img.src;
            if !src.is_empty() && !self.images.images.contains_key(src) {
                if let Some(u) = uf_net::resolve(&doc.url, src) {
                    targets.push((src.clone(), u));
                }
            }
        }
        // background-image urls (stored under the url() as written)
        if let Some(root) = &doc.layout.root {
            root.walk(&mut |b| {
                if let Some(u) = &b.style.background_image {
                    if !u.is_empty() && !self.images.images.contains_key(u) {
                        if let Some(r) = uf_net::resolve(&doc.url, u) {
                            targets.push((u.clone(), r));
                        }
                    }
                }
            });
        }
        for (key, url) in targets {
            if self.pending_images.contains(&key) || self.failed_images.contains(&key) {
                continue;
            }
            self.pending_images.push(key.clone());
            self.fetch_resource(SubResource::Image(key), &url);
        }
    }

    /// Where the image a script asked for stands, by its `src` as written.
    /// One that is neither on hand nor on its way is asked for first — an
    /// element the script holds but the layout has not seen gets its image
    /// this way, from the same cache, `data:` and thread paths as the rest.
    pub fn image_state(&mut self, src: &str) -> ImageState {
        if !self.images.images.contains_key(src) && !self.failed_images.contains(src) {
            let url = self.doc.as_ref().and_then(|d| uf_net::resolve(&d.url, src));
            match url {
                // already on its way for the layout: nothing to start
                Some(url) if !self.pending_images.contains(&src.to_string()) => {
                    self.pending_images.push(src.to_string());
                    self.fetch_resource(SubResource::Image(src.to_string()), &url);
                }
                // a source that cannot be resolved to anything is not coming
                None => {
                    self.failed_images.insert(src.to_string());
                }
                Some(_) => {}
            }
        }
        if self.images.images.contains_key(src) {
            ImageState::Loaded
        } else if self.failed_images.contains(src) {
            ImageState::Failed
        } else {
            ImageState::Pending
        }
    }

    /// Kick off the fetches for external stylesheets and scripts.
    fn fetch_subresources(&mut self) {
        let mut jobs: Vec<(SubResource, String)> = Vec::new();
        for (i, s) in self.sheets.iter().enumerate() {
            if let Some(href) = &s.href {
                if s.sheet.is_none() && !s.failed {
                    jobs.push((SubResource::Stylesheet(i), href.clone()));
                }
            }
        }
        for (i, s) in self.scripts.iter().enumerate() {
            if let Some(src) = &s.src {
                if s.code.is_none() && !s.failed {
                    jobs.push((SubResource::Script(i), src.clone()));
                }
            }
        }
        for (kind, url) in jobs {
            self.fetch_resource(kind, &url);
        }
        self.queue_missing_fonts();
    }

    /// Collect the `@font-face` fonts of every stylesheet of the document —
    /// inline `<style>` blocks and loaded external sheets — and ask for the
    /// ones not here yet. Called whenever subresources are gathered, so a
    /// font declared in a sheet that has just landed is picked up too.
    fn queue_missing_fonts(&mut self) {
        let Some(doc) = self.doc.as_ref() else {
            return;
        };
        let base = doc.url.clone();
        let mut faces: Vec<(String, String)> = Vec::new();
        for node in uf_dom::walk(&doc.dom) {
            if uf_dom::tag_name(&node) == "style" {
                let css = element_text(&node);
                for face in Stylesheet::parse(&css).font_faces {
                    faces.push((face.family, face.src));
                }
            }
        }
        for slot in &self.sheets {
            if let Some(sheet) = &slot.sheet {
                for face in &sheet.font_faces {
                    faces.push((face.family.clone(), face.src.clone()));
                }
            }
        }
        for (name, src) in faces {
            if self.web_fonts.iter().any(|n| n == &name)
                || self.font_faces.iter().any(|(n, _)| n == &name)
            {
                continue;
            }
            let Some(url) = uf_net::resolve(&base, &src) else {
                continue;
            };
            self.font_faces.push((name.clone(), url.clone()));
            self.fetch_resource(SubResource::Font(name), &url);
        }
    }

    /// Fetch one subresource: from the cache when fresh, otherwise on a
    /// thread. The result is tagged with the current navigation epoch.
    /// Images take their own path: decoded on the fetch thread.
    fn fetch_resource(&mut self, kind: SubResource, url: &str) {
        if let SubResource::Image(key) = &kind {
            let key = key.clone();
            self.fetch_image(kind, key, url);
            return;
        }
        // a web page must not read local files through subresources
        let from_web = self
            .doc
            .as_ref()
            .map(|d| !d.url.starts_with("file:"))
            .unwrap_or(false);
        if from_web && url.starts_with("file:") {
            let e =
                uf_net::LoadError::Unsupported("local files are not available to web pages".into());
            self.on_resource(kind, Err(e));
            return;
        }
        if let Some(res) = self.loader.cached(url) {
            self.on_resource(kind, Ok(res));
            return;
        }
        // a data: URL decodes at once — no thread for it
        if url.starts_with("data:") {
            let res = uf_net::http_get(url, "", false);
            self.on_resource(kind, res);
            return;
        }
        let epoch = self.epoch;
        let target = url.to_string();
        self.fetch_async(&target, move |result| ShellEvent::Resource {
            epoch,
            kind,
            result,
        });
    }

    /// Fetch an image and decode it on the fetch thread: a multi-megapixel
    /// JPEG decoded on the UI thread is dropped frames. The cache, file:
    /// and data: paths come back on the UI thread and decode there.
    fn fetch_image(&mut self, kind: SubResource, key: String, url: &str) {
        let from_web = self
            .doc
            .as_ref()
            .map(|d| !d.url.starts_with("file:"))
            .unwrap_or(false);
        if from_web && url.starts_with("file:") {
            let e =
                uf_net::LoadError::Unsupported("local files are not available to web pages".into());
            self.on_resource(kind, Err(e));
            return;
        }
        if let Some(res) = self.loader.cached(url) {
            self.on_resource(kind, Ok(res));
            return;
        }
        if url.starts_with("data:") {
            let res = uf_net::http_get(url, "", false);
            self.on_resource(kind, res);
            return;
        }
        let epoch = self.epoch;
        let cookie = self.loader.cookie_header_for(url);
        let allow = self.loader.invalid_certs_allowed(url);
        let proxy = self.proxy.clone();
        let url = url.to_string();
        #[cfg(not(test))]
        std::thread::spawn(move || {
            let image = uf_net::http_get(&url, &cookie, allow).map(|res| {
                let mut store = uf_render::ImageStore::new();
                if res.bytes.is_empty() || !store.insert_bytes(&key, &res.bytes) {
                    None
                } else {
                    store.images.remove(&key)
                }
            });
            post(proxy, ShellEvent::Image { epoch, key, image });
        });
        #[cfg(test)]
        let _ = (epoch, key, url, cookie, allow, proxy);
    }

    /// Fetch `url` on a worker thread and post `tag(result)` back to the UI
    /// thread. Under `cargo test` nothing is fetched at all: tests must never
    /// touch the network, so the request simply never comes back.
    fn fetch_async(
        &self,
        url: &str,
        tag: impl FnOnce(Result<uf_net::Resource, uf_net::LoadError>) -> ShellEvent + Send + 'static,
    ) {
        let cookie = self.loader.cookie_header_for(url);
        let allow = self.loader.invalid_certs_allowed(url);
        let proxy = self.proxy.clone();
        let url = url.to_string();
        #[cfg(not(test))]
        std::thread::spawn(move || {
            let result = uf_net::http_get(&url, &cookie, allow);
            post(proxy, tag(result));
        });
        #[cfg(test)]
        let _ = (cookie, allow, proxy, url, tag);
    }

    /// Apply a subresource's result to the current document (cache hits call
    /// this directly on the UI thread).
    pub fn on_resource(
        &mut self,
        kind: SubResource,
        result: Result<uf_net::Resource, uf_net::LoadError>,
    ) {
        match &result {
            Ok(res) => self.loader.note_response(res),
            Err(e) => eprintln!("[net] {kind:?}: {e}"),
        }
        match kind {
            // (images arrive through on_image, decoded off the UI thread;
            // a cache or data: hit decoded here)
            SubResource::Image(key) => {
                self.pending_images.retain(|p| p != &key);
                match result {
                    Ok(res) => self.on_image(&key, Ok(Self::decode_image(&key, &res.bytes))),
                    Err(e) => self.on_image(&key, Err(e)),
                }
            }
            SubResource::Script(i) => {
                if let Some(job) = self.scripts.get_mut(i) {
                    match result {
                        Ok(res) => job.code = Some(res.text()),
                        Err(_) => job.failed = true,
                    }
                }
            }
            SubResource::Stylesheet(i) => {
                if let Some(slot) = self.sheets.get_mut(i) {
                    match result {
                        Ok(res) => {
                            slot.sheet = Some(Rc::new(Stylesheet::parse(&res.text())));
                        }
                        Err(_) => slot.failed = true,
                    }
                }
                self.needs_relayout = true;
            }
            SubResource::Font(name) => {
                // a data: URL comes through the cache path at once; either
                // way the bytes land here
                eprintln!("[fonts] arrived {name}");
                match result {
                    Ok(res) => {
                        if self.text.borrow_mut().register_web_font(&name, res.bytes) {
                            self.web_fonts.push(name);
                            self.needs_relayout = true;
                        }
                    }
                    Err(_) => self.failed_fonts.push(name),
                }
            }
        }
    }

    /// Apply an image's decoded pixels (the fetch thread decoded them; a
    /// cache or data: hit is decoded here). Nothing to lay out again when it
    /// failed or was empty.
    pub fn on_image(
        &mut self,
        key: &str,
        image: Result<Option<uf_render::DecodedImage>, uf_net::LoadError>,
    ) {
        self.pending_images.retain(|p| p != key);
        let ok = matches!(image, Ok(Some(_)));
        match image {
            Ok(Some(decoded)) => {
                self.images.images.insert(key.to_string(), decoded);
                self.needs_relayout = true;
            }
            _ => {
                self.failed_images.insert(key.to_string());
            }
        }
        self.image_arrivals.push((key.to_string(), ok));
    }

    /// Decode image bytes for `key`; `None` when there are no bytes or the
    /// decoder refuses them.
    fn decode_image(key: &str, bytes: &[u8]) -> Option<uf_render::DecodedImage> {
        if bytes.is_empty() {
            return None;
        }
        let mut store = uf_render::ImageStore::new();
        if store.insert_bytes(key, bytes) {
            store.images.remove(key)
        } else {
            None
        }
    }

    /// The code of the next document script to run, or None while the next
    /// one is still downloading (or all have run). Failed scripts are skipped.
    pub fn next_ready_script(&mut self) -> Option<String> {
        loop {
            let job = self.scripts.get_mut(self.next_script)?;
            if job.failed {
                self.next_script += 1;
                continue;
            }
            let code = job.code.take();
            if code.is_some() {
                self.next_script += 1;
            }
            return code;
        }
    }

    /// True once no script, stylesheet or image of the document is loading.
    pub fn subresources_settled(&self) -> bool {
        self.pending_images.is_empty()
            && self
                .scripts
                .iter()
                .skip(self.next_script)
                .all(|j| j.code.is_some() || j.failed)
            && self
                .sheets
                .iter()
                .all(|s| s.href.is_none() || s.sheet.is_some() || s.failed)
            && self
                .font_faces
                .iter()
                .all(|(n, _)| self.web_fonts.contains(n) || self.failed_fonts.contains(n))
    }

    /// Link under a window point: the `<a href>` what is there belongs to.
    pub fn link_at(&self, x: f32, y: f32) -> Option<uf_layout::LinkRect> {
        let doc = self.doc.as_ref()?;
        let page_y = y - OMNIBOX_H * self.scale;
        if page_y < 0.0 {
            return None;
        }
        let y_doc = page_y + self.scroll;
        let hit = node_at(&doc.layout.root, x, y_doc, self.scroll, &self.scrolls)?;
        let node = find_node_by_id(&doc.dom, hit)?;
        // the link is painted moved up by the scroll containers it is in
        let lift = self.lifted_by_scrolls(&node);
        if let Some(l) = doc.layout.links.iter().find(|l| l.node_id == hit) {
            let mut l = l.clone();
            l.rect.y -= lift;
            return Some(l);
        }
        // an image or a box inside a link has no run of its own
        let el = element_for(&node);
        let a = std::iter::once(el.clone())
            .chain(uf_dom::ancestors(&el))
            .find(|n| uf_dom::tag_name(n) == "a" && uf_dom::attr(n, "href").is_some())?;
        let href = uf_dom::attr(&a, "href")?;
        let s = self.css_scale();
        let css = self.geometry(&a)?.border;
        Some(uf_layout::LinkRect {
            rect: Rect {
                x: css.x * s,
                y: css.y * s,
                w: css.w * s,
                h: css.h * s,
            },
            node_id: hit,
            href,
        })
    }

    // ---------------------------------------------------------------- paint

    pub fn paint(&mut self, pixmap: &mut Pixmap) {
        let scale = self.scale;
        // containers that stopped overflowing forget their scroll offset
        self.clamp_element_scrolls();
        if let Some(d) = self.doc.as_mut() {
            d.layout.scrolls.clone_from(&self.scrolls);
        }
        let empty = LayoutResult {
            fixed: Vec::new(),
            root: None,
            content_height: 0.0,
            links: Vec::new(),
            images: Vec::new(),
            scale,
            scrolls: HashMap::new(),
        };
        let doc_layout = self.doc.as_ref().map(|d| &d.layout).unwrap_or(&empty);
        // page paints into the content region below the chrome bar
        let bar = (OMNIBOX_H * self.scale) as u32;
        let page_h = pixmap.height().saturating_sub(bar).max(1);
        if let Some(mut page) = Pixmap::new(pixmap.width(), page_h) {
            let mut text = self.text.borrow_mut();
            paint(
                doc_layout,
                &mut page,
                self.scroll,
                self.document_bg,
                &self.images,
                &mut text,
            );
            uf_render::blit_pixmap(pixmap, &page, 0, bar as i32);
        }

        // hover highlight under the cursor
        if let Some(hv) = &self.hover {
            let page_y = hv.rect.y - self.scroll + bar as f32;
            if page_y + hv.rect.h > bar as f32 && page_y < pixmap.height() as f32 {
                uf_render::fill_rect(
                    pixmap,
                    hv.rect.x,
                    page_y,
                    hv.rect.w,
                    hv.rect.h,
                    uf_css::Color::rgba(88, 101, 242, 40),
                );
            }
        }
        // keyboard focus ring, so Tab navigation is visible
        if let Some(node) = &self.focus {
            if let Some(g) = self.geometry(node) {
                let s = self.css_scale();
                let r = g.border;
                stroke_rect(
                    pixmap,
                    Rect {
                        x: r.x * s,
                        y: r.y * s - self.scroll + bar as f32,
                        w: r.w * s,
                        h: r.h * s,
                    },
                    2.0 * s,
                    bar as f32,
                    ACCENT,
                );
            }
        }
        self.paint_scrollbar(pixmap);
        self.paint_omnibox(pixmap);
    }

    fn paint_scrollbar(&self, pixmap: &mut Pixmap) {
        let w = pixmap.width() as f32;
        let h = pixmap.height() as f32;
        let bar_w = SCROLLBAR_W * self.scale;
        let top = OMNIBOX_H * self.scale;
        let content = self.content_height();
        let view = self.page_view_h();
        if content <= view {
            return;
        }
        uf_render::fill_rect(pixmap, w - bar_w, top, bar_w, h - top, SCROLL_TRACK);
        let track_h = h - top;
        let thumb_h = (view / content * track_h).clamp(30.0 * self.scale, track_h);
        let max_off = (content - view).max(1.0);
        let ty = top + (self.scroll / max_off) * (track_h - thumb_h);
        uf_render::fill_rect(
            pixmap,
            w - bar_w + 1.0,
            ty,
            bar_w - 2.0,
            thumb_h,
            SCROLL_THUMB,
        );
    }

    fn paint_omnibox(&mut self, pixmap: &mut Pixmap) {
        let w = pixmap.width() as f32;
        let s = self.scale;
        let bar_h = OMNIBOX_H * s;
        uf_render::fill_rect(pixmap, 0.0, 0.0, w, bar_h, CHROME_BG);
        // omnibox field
        let pad = 8.0 * s;
        let field_x = pad;
        let field_w = w - pad * 2.0;
        let field_y = pad * 0.5;
        let field_h = bar_h - pad;
        uf_render::fill_rect(
            pixmap,
            field_x,
            field_y,
            field_w,
            field_h,
            if self.omnibox_focus {
                OMNIBOX_BG_FOCUS
            } else {
                OMNIBOX_BG
            },
        );
        let text_color = if self.loading { ACCENT } else { CHROME_FG };
        let font_px = 14.0 * s;
        let spec = uf_text::FontSpec {
            size_px: font_px,
            weight: 400,
            italic: false,
            family: uf_text::FamilyKind::Sans,
            web: None,
        };
        let shown = if self.omnibox_focus {
            self.url_bar.clone()
        } else if let Some(h) = &self.hover {
            h.href.clone()
        } else {
            self.status.clone()
        };
        let shaped = self.text.borrow_mut().shape_word(&shown, &spec);
        let ty = field_y + (field_h - shaped.line_height) / 2.0;
        for patch in &shaped.patches {
            uf_render::blend_patch(pixmap, field_x + 10.0 * s, ty, patch, text_color);
        }
        // caret when focused
        if self.omnibox_focus {
            let caret_x = field_x + 10.0 * s + shaped.width + 2.0;
            uf_render::fill_rect(
                pixmap,
                caret_x,
                field_y + 4.0 * s,
                2.0 * s,
                field_h - 8.0 * s,
                ACCENT,
            );
        }
    }

    /// RGBA8 pixmap -> softbuffer u32 buffer (0x00RRGGBB).
    pub fn blit(&self, pixmap: &Pixmap, buffer: &mut [u32]) {
        let data = pixmap.data();
        for (i, out) in buffer.iter_mut().enumerate().take(data.len() / 4) {
            let idx = i * 4;
            let r = data[idx] as u32;
            let g = data[idx + 1] as u32;
            let b = data[idx + 2] as u32;
            *out = (r << 16) | (g << 8) | b;
        }
    }
}

// ---------------------------------------------------------------- document scanning

/// `<title>` text of a document.
fn document_title(dom: &NodeRef) -> String {
    uf_dom::find_by_tag(dom, "title")
        .map(|t| {
            t.borrow()
                .children
                .iter()
                .filter_map(|c| match &c.borrow().kind {
                    NodeKind::Text(t) => Some(t.trim().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// True inside `<template>` or `<noscript>`: their styles/scripts are not
/// part of the page.
fn in_inert_subtree(node: &NodeRef) -> bool {
    uf_dom::ancestors(node)
        .any(|a| matches!(uf_dom::tag_name(&a).as_str(), "template" | "noscript"))
}

fn element_text(node: &NodeRef) -> String {
    let mut out = String::new();
    for c in node.borrow().children.iter() {
        if let NodeKind::Text(t) = &c.borrow().kind {
            out.push_str(t);
        }
    }
    out
}

/// Author stylesheets in document order (`<style>` and `<link rel=stylesheet>`).
fn collect_sheets(dom: &NodeRef, base: &str) -> Vec<SheetSlot> {
    let mut out = Vec::new();
    for node in uf_dom::walk(dom) {
        if in_inert_subtree(&node) {
            continue;
        }
        match uf_dom::tag_name(&node).as_str() {
            "style" => out.push(SheetSlot {
                node_id: node.borrow().id,
                href: None,
                sheet: None,
                failed: false,
            }),
            "link" => {
                let rel = uf_dom::attr(&node, "rel")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !rel.split_whitespace().any(|r| r == "stylesheet") {
                    continue;
                }
                let href = uf_dom::attr(&node, "href")
                    .filter(|h| !h.trim().is_empty())
                    .and_then(|h| uf_net::resolve(base, &h));
                let failed = href.is_none();
                out.push(SheetSlot {
                    node_id: node.borrow().id,
                    href,
                    sheet: None,
                    failed,
                });
            }
            _ => {}
        }
    }
    out
}

/// Executable scripts in document order. Inline code is ready immediately;
/// external ones wait for their download.
fn collect_scripts(dom: &NodeRef, base: &str) -> Vec<ScriptJob> {
    let mut out = Vec::new();
    for node in uf_dom::walk(dom) {
        if uf_dom::tag_name(&node) != "script" || in_inert_subtree(&node) {
            continue;
        }
        if let Some(t) = uf_dom::attr(&node, "type") {
            let t = t.trim().to_ascii_lowercase();
            if !JS_TYPES.contains(&t.as_str()) {
                continue;
            }
        }
        match uf_dom::attr(&node, "src").filter(|s| !s.trim().is_empty()) {
            Some(src) => {
                let resolved = uf_net::resolve(base, &src);
                out.push(ScriptJob {
                    src: Some(resolved.clone().unwrap_or(src)),
                    code: None,
                    failed: resolved.is_none(),
                });
            }
            None => out.push(ScriptJob {
                src: None,
                code: Some(element_text(&node)),
                failed: false,
            }),
        }
    }
    out
}

/// The cascade input: inline `<style>` blocks parsed from their current text
/// (scripts may rewrite them), external sheets from their slots, all in
/// document order.
fn author_sheets(dom: &NodeRef, external: &HashMap<NodeId, Rc<Stylesheet>>) -> Vec<Rc<Stylesheet>> {
    let mut out: Vec<Rc<Stylesheet>> = Vec::new();
    for node in uf_dom::walk(dom) {
        match uf_dom::tag_name(&node).as_str() {
            "style" => {
                let css = element_text(&node);
                if !css.trim().is_empty() {
                    out.push(Rc::new(Stylesheet::parse(&css)));
                }
            }
            "link" => {
                if let Some(sheet) = external.get(&node.borrow().id) {
                    out.push(sheet.clone());
                }
            }
            _ => {}
        }
    }
    out
}

fn count_lines(b: &uf_layout::LayoutBox) -> usize {
    let mut n = b.all_lines.len();
    for c in &b.children {
        n += count_lines(c);
    }
    n
}

fn dump_lines(b: &uf_layout::LayoutBox, depth: usize) {
    let ind = "  ".repeat(depth);
    for (i, l) in b.all_lines.iter().enumerate() {
        let words: Vec<&str> = l
            .runs
            .iter()
            .map(|r| match &r.run {
                uf_layout::Run::Text { .. } => "<w>",
                uf_layout::Run::Image { .. } => "<img>",
                uf_layout::Run::Box { .. } => "<box>",
            })
            .collect();
        eprintln!(
            "[layout]{} {}#{} y={:.0} x={:.0} h={:.0} runs={} {:?}",
            ind,
            b.tag,
            i,
            l.y,
            l.runs.first().map(|r| r.x).unwrap_or(0.0),
            l.height,
            l.runs.len(),
            words
        );
    }
    for c in &b.children {
        dump_lines(c, depth + 1);
    }
}

// The text system of the headless browsers on this thread.
#[cfg(test)]
thread_local! {
    static TEST_TEXT: RefCell<Option<Rc<RefCell<TextSystem>>>> = const { RefCell::new(None) };
}

#[cfg(test)]
impl Browser {
    /// A browser without a window or an event loop, for tests. It shares its
    /// thread's text system: loading the system fonts takes seconds.
    pub fn headless() -> Self {
        let text = TEST_TEXT.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.get_or_insert_with(|| Rc::new(RefCell::new(TextSystem::new())))
                .clone()
        });
        Self::with_text(None, text)
    }
}

/// Find the layout box of a DOM node id.
pub fn find_layout_box(root: Option<&LayoutBox>, id: NodeId) -> Option<&LayoutBox> {
    let root = root?;
    fn walk(b: &LayoutBox, id: NodeId) -> Option<&LayoutBox> {
        if b.node_id == id {
            return Some(b);
        }
        b.children.iter().find_map(|c| walk(c, id))
    }
    walk(root, id)
}

/// Find the border-box of the first layout box for a DOM node id.
fn find_layout_rect(root: &LayoutBox, id: NodeId) -> Option<Rect> {
    find_layout_box(Some(root), id).map(LayoutBox::border_box)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uf_dom::Node;

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    /// A browser with `html` loaded and laid out at 1024×768 (scale 1).
    fn page(html: &str) -> Browser {
        let mut b = Browser::headless();
        b.resize(1024, 768, 1.0);
        b.ingest_document(&html_document("http://test.local/page.html", html));
        b
    }

    fn by_id(b: &Browser, id: &str) -> NodeRef {
        let dom = b.doc.as_ref().expect("a document").dom.clone();
        uf_dom::find_by_id(&dom, id).unwrap_or_else(|| panic!("no #{id}"))
    }

    #[test]
    fn focus_ring_edges_are_clipped_to_the_page_area() {
        let all = stroke_edges(10.0, 100.0, 50.0, 20.0, 2.0, 44.0);
        // top edge, bottom edge, left edge, right edge
        for (edge, (x, y, w, h)) in all.iter().zip([
            (10.0, 100.0, 50.0, 2.0),
            (10.0, 118.0, 50.0, 2.0),
            (10.0, 100.0, 2.0, 20.0),
            (58.0, 100.0, 2.0, 20.0),
        ]) {
            assert!(
                near(edge.x, x) && near(edge.y, y) && near(edge.w, w) && near(edge.h, h),
                "{edge:?}"
            );
        }
        // above the page area (under the omnibox): nothing
        assert!(stroke_edges(10.0, 10.0, 50.0, 20.0, 2.0, 44.0).is_empty());
        // partly under the chrome: the top edge is cut away, the sides start lower
        let clipped = stroke_edges(10.0, 40.0, 50.0, 20.0, 2.0, 44.0);
        assert!(near(clipped[0].y, 44.0) && near(clipped[0].h, 0.0));
        assert!(near(clipped[1].y, 58.0) && near(clipped[1].h, 2.0));
        assert!(near(clipped[2].y, 44.0) && near(clipped[2].h, 16.0));
        assert!(near(clipped[3].y, 44.0) && near(clipped[3].h, 16.0));
        // a ring is never thicker than the box it outlines
        for edge in stroke_edges(0.0, 100.0, 3.0, 2.0, 5.0, 0.0) {
            assert!(edge.x >= 0.0 && edge.x + edge.w <= 3.0);
            assert!(edge.y >= 100.0 && edge.y + edge.h <= 102.0);
        }
        assert!(stroke_edges(0.0, 0.0, 0.0, 5.0, 1.0, 0.0).is_empty());
        assert!(stroke_edges(0.0, 0.0, 5.0, 0.0, 1.0, 0.0).is_empty());
    }

    #[test]
    fn element_for_resolves_to_the_element_behind_a_node() {
        let doc = uf_html::parse_document("<p id=\"p\">hello <b>x</b></p>");
        let p = uf_dom::find_by_id(&doc, "p").unwrap();
        let text = p.borrow().children[0].clone();
        assert!(matches!(text.borrow().kind, NodeKind::Text(_)));
        assert!(Rc::ptr_eq(&element_for(&text), &p));
        assert!(Rc::ptr_eq(&element_for(&p), &p));
        // nothing above it: the node itself
        let loose = Node::text("x");
        assert!(Rc::ptr_eq(&element_for(&loose), &loose));
        assert!(find_node_by_id(&doc, p.borrow().id).is_some());
        assert!(find_node_by_id(&doc, usize::MAX).is_none());
    }

    // The cases below lay a page out, which needs the text system: loading
    // the fonts takes seconds, so they share one and run one after another.
    #[test]
    fn layout_facing_helpers() {
        let cases: &[(&str, fn())] = &[
            ("resize reports a changed page area", resize_reports_changes),
            ("the page scrolls in CSS pixels", page_scrolls_in_css_pixels),
            (
                "element_at finds the element under a point",
                element_at_finds_elements,
            ),
            (
                "geometry covers blocks, inline content and text",
                geometry_covers_everything_laid_out,
            ),
            (
                "offsetParent is the nearest positioned ancestor",
                offset_parent_is_positioned_ancestor,
            ),
            (
                "a scroll container scrolls before the page does",
                a_scroll_container_scrolls_before_the_page_does,
            ),
            (
                "links inside a scroll container follow their content",
                links_inside_a_scroll_container_follow_their_content,
            ),
            (
                "a sticky box is found where the scroll put it",
                a_sticky_box_is_found_where_the_scroll_put_it,
            ),
            (
                "computed styles come from layout or the cascade",
                computed_styles_come_from_layout,
            ),
            ("tests never fetch", tests_never_fetch),
        ];
        let mut failed = Vec::new();
        for (name, case) in cases {
            if std::panic::catch_unwind(case).is_err() {
                failed.push(*name);
            }
        }
        assert!(failed.is_empty(), "failing cases: {failed:?}");
    }

    fn resize_reports_changes() {
        let mut b = Browser::headless();
        // the default page area is not 800×556
        assert!(b.resize(800, 600, 1.0));
        assert!(!b.resize(800, 600, 1.0));
        // the scale factor changes the page area in CSS pixels
        assert!(b.resize(800, 600, 2.0));
        let (w, h) = b.css_viewport();
        assert!(near(w, 400.0) && near(h, 256.0), "{w}x{h}");
        assert!(near(b.css_scale(), 2.0));
        assert!(b.resize(801, 600, 2.0));
        assert!(!b.resize(801, 600, 2.0));
        // a zero scale would divide by nothing: one CSS pixel per device pixel
        let mut raw = Browser::headless();
        raw.scale = 0.0;
        assert_eq!(raw.css_scale(), 1.0);
    }

    fn page_scrolls_in_css_pixels() {
        let mut b = page("<div style=\"height: 3000px\"></div>");
        b.set_scroll_css(100.0);
        assert!(near(b.scroll_css(), 100.0));
        b.set_scroll_css(-50.0);
        assert!(near(b.scroll_css(), 0.0));
        // as far as the content goes: the page and the body margins, less the viewport
        b.set_scroll_css(1e9);
        let max = b.content_height() / b.css_scale() - 724.0;
        assert!(max > 2200.0, "{max}");
        assert!(near(b.scroll_css(), max), "{} vs {max}", b.scroll_css());
        assert_eq!(
            b.doc.as_ref().map(|d| d.url.as_str()),
            Some("http://test.local/page.html")
        );
    }

    /// A 100px window over three stacked 100px blocks, at the top of the page.
    const SCROLLER: &str = "<style>body{margin:0}</style>\
        <div id=\"win\" style=\"width: 200px; height: 100px; overflow: auto\">\
        <div id=\"a\" style=\"height: 100px\"></div><div id=\"b\" style=\"height: 100px\"></div>\
        <div id=\"c\" style=\"height: 100px\"></div></div><div id=\"after\" style=\"height: 40px\"></div>";

    fn a_scroll_container_scrolls_before_the_page_does() {
        let mut b = page(&format!("{SCROLLER}<div style=\"height: 3000px\"></div>"));
        let win = by_id(&b, "win");
        let name = |n: Option<NodeRef>| n.map(|n| uf_dom::attr(&n, "id").unwrap_or_default());
        assert!(near(
            b.element_scroll_extent_css(win.borrow().id).unwrap(),
            300.0
        ));
        // 60px down the window (below the 44px omnibox): the first block
        assert_eq!(name(b.element_at(50.0, 104.0)).as_deref(), Some("a"));
        // the block past the window is cut off: the page below is reached
        assert_eq!(name(b.element_at(50.0, 294.0)).as_deref(), Some(""));
        assert_eq!(name(b.element_at(50.0, 164.0)).as_deref(), Some("after"));
        // the wheel over the window scrolls the window, not the page
        b.wheel_scroll(50.0, 104.0, -140.0);
        assert!(near(b.element_scroll_css(&win), 140.0));
        assert!(near(b.scroll, 0.0));
        // the pointer finds what moved into the window
        assert_eq!(name(b.element_at(50.0, 100.0)).as_deref(), Some("b"));
        assert_eq!(name(b.element_at(50.0, 110.0)).as_deref(), Some("c"));
        // and a script measures the content where it is painted
        assert!(near(b.geometry(&by_id(&b, "c")).unwrap().border.y, 60.0));
        // the range ends at 200: 300 of content in a 100px window
        b.wheel_scroll(50.0, 104.0, -400.0);
        assert!(near(b.element_scroll_css(&win), 200.0));
        assert!(near(b.scroll, 0.0), "still the window that moved");
        // past that, the wheel goes to the page
        b.wheel_scroll(50.0, 104.0, -400.0);
        assert!(near(b.element_scroll_css(&win), 200.0));
        assert!(near(b.scroll, 400.0));
        // back up: the page first (the window is off screen by now)
        b.wheel_scroll(50.0, 104.0, 400.0);
        assert!(near(b.scroll, 0.0));
        assert!(near(b.element_scroll_css(&win), 200.0));
        b.wheel_scroll(50.0, 104.0, 400.0);
        assert!(near(b.element_scroll_css(&win), 0.0));
        // a script's scroll stays within range; other elements are left alone
        b.set_element_scroll_css(&win, 50.0);
        assert!(near(b.element_scroll_css(&win), 50.0));
        b.set_element_scroll_css(&win, 9999.0);
        assert!(near(b.element_scroll_css(&win), 200.0));
        let a = by_id(&b, "a");
        b.set_element_scroll_css(&a, 50.0);
        assert!(near(b.element_scroll_css(&a), 0.0));
    }

    fn a_sticky_box_is_found_where_the_scroll_put_it() {
        let mut b = page(
            "<style>body{margin:0} #bar{position:sticky;top:0;height:30px}</style>\
             <div style=\"height:300px\"></div><div id=\"bar\"></div><div style=\"height:400px\"></div>",
        );
        let name = |n: Option<NodeRef>| n.map(|n| uf_dom::attr(&n, "id").unwrap_or_default());
        // unscrolled: 300px down the page, where it is laid out
        assert_eq!(
            name(b.element_at(50.0, 44.0 + 315.0)).as_deref(),
            Some("bar")
        );
        // scrolled past: stuck to the top of the page area
        b.scroll = 400.0;
        assert_eq!(
            name(b.element_at(50.0, 44.0 + 15.0)).as_deref(),
            Some("bar")
        );
        // ... and what scrolled to where it was laid out is found instead
        assert_eq!(name(b.element_at(50.0, 44.0 + 290.0)).as_deref(), Some(""));
    }

    fn links_inside_a_scroll_container_follow_their_content() {
        let mut b = page(
            "<style>body{margin:0} a{display:block; height:100px}</style>\
             <div id=\"win\" style=\"height: 100px; overflow: auto\">\
             <a id=\"l1\" href=\"/one\">one</a><a id=\"l2\" href=\"/two\">two</a></div>\
             <a id=\"l3\" href=\"/three\">three</a>",
        );
        let win = by_id(&b, "win");
        assert_eq!(b.link_at(50.0, 94.0).map(|l| l.href), Some("/one".into()));
        // a block past the window, without text of its own in the link list
        assert_eq!(
            b.link_at(50.0, 164.0).map(|l| l.href),
            Some("/three".into())
        );
        b.set_element_scroll_css(&win, 100.0);
        // the second link moved up into the window, the first one out of it
        assert_eq!(b.link_at(50.0, 49.0).map(|l| l.href), Some("/two".into()));
        // its rect is where it is painted now: the top of the page area
        let l2 = b.link_at(50.0, 94.0).expect("the second link");
        assert_eq!(l2.href, "/two");
        assert!(near(l2.rect.y, 0.0), "{:?}", l2.rect);
        assert_eq!(
            b.link_at(50.0, 194.0).map(|l| l.href),
            Some("/three".into())
        );
    }

    #[test]
    fn element_at_finds_elements() {
        let mut b = page(
            "<div id=\"a\" style=\"margin: 0; height: 40px; width: 200px\">alpha</div>\
             <p id=\"p\" style=\"margin: 0\">hello world</p><div style=\"height: 3000px\"></div>",
        );
        let name = |n: Option<NodeRef>| n.map(|n| uf_dom::attr(&n, "id").unwrap_or_default());
        // the page area starts below the 44px omnibox; `a` sits at 8..48
        assert_eq!(name(b.element_at(50.0, 80.0)).as_deref(), Some("a"));
        assert_eq!(name(b.element_at(50.0, 100.0)).as_deref(), Some("p"));
        assert!(
            b.element_at(50.0, 10.0).is_none(),
            "the omnibox is not the page"
        );
        // a scroll moves the document up under the pointer
        b.set_scroll_css(20.0);
        assert_eq!(name(b.element_at(50.0, 80.0)).as_deref(), Some("p"));
    }

    fn geometry_covers_everything_laid_out() {
        let mut b = page(
            "<div id=\"box\" style=\"width: 200px; height: 100px; padding: 10px; border: 5px solid black\">\
             hello <span id=\"s\">wide world</span></div><p id=\"gone\" style=\"display: none\">x</p>\
             <div style=\"height: 1200px\"></div>",
        );
        let g = b.geometry(&by_id(&b, "box")).expect("laid out");
        assert!(g.own_box);
        // the border box: 8px in from the body's margin (document coordinates
        // start at the top of the page area)
        assert!(
            near(g.border.x, 8.0)
                && near(g.border.y, 8.0)
                && near(g.border.w, 230.0)
                && near(g.border.h, 130.0),
            "{:?}",
            g.border
        );
        assert!(near(g.padding.x, 13.0) && near(g.padding.w, 220.0));
        assert!(near(g.content.x, 23.0) && near(g.content.w, 200.0));
        // inline content: the extent of its text, and no box of its own
        let s = b.geometry(&by_id(&b, "s")).expect("inline extent");
        assert!(!s.own_box);
        assert!(s.border.w > 30.0 && s.border.h > 10.0, "{:?}", s.border);
        assert!(s.border.x > 23.0, "after \"hello \"");
        let text = by_id(&b, "s").borrow().children[0].clone();
        let t = b.geometry(&text).expect("text extent");
        assert!(t.border.w > 10.0 && near(t.border.y, s.border.y));
        // hidden or detached: nothing
        assert!(b.geometry(&by_id(&b, "gone")).is_none());
        assert!(b.geometry(&Node::element("p")).is_none());
        // viewport coordinates follow the scroll
        let r = b.client_rect(&by_id(&b, "box")).unwrap();
        assert!(near(r.y, 8.0));
        b.set_scroll_css(20.0);
        let r = b.client_rect(&by_id(&b, "box")).unwrap();
        assert!(near(r.y, -12.0) && near(r.x, 8.0));
    }

    fn offset_parent_is_positioned_ancestor() {
        let b = page(
            "<div id=\"rel\" style=\"position: relative\"><p id=\"p\">x</p></div><a id=\"l\" href=\"/x\">y</a>",
        );
        let name = |n: Option<NodeRef>| {
            n.map(|n| uf_dom::attr(&n, "id").unwrap_or_else(|| uf_dom::tag_name(&n)))
        };
        assert_eq!(
            name(b.offset_parent(&by_id(&b, "p"))).as_deref(),
            Some("rel")
        );
        assert_eq!(
            name(b.offset_parent(&by_id(&b, "l"))).as_deref(),
            Some("body")
        );
        assert_eq!(
            name(b.offset_parent(&by_id(&b, "rel"))).as_deref(),
            Some("body")
        );
        let body = uf_dom::find_by_tag(&b.doc.as_ref().unwrap().dom, "body").unwrap();
        assert!(b.offset_parent(&body).is_none());
        assert!(b.offset_parent(&Node::element("p")).is_none());
    }

    fn computed_styles_come_from_layout() {
        let b = page(
            "<style>#d { color: rgb(1, 2, 3); width: 120px } .hidden { display: none }\
             #s { font-weight: 800 }</style><div id=\"d\">x<span id=\"s\">y</span></div>\
             <p id=\"h\" class=\"hidden\">z</p>",
        );
        let d = b.computed_style(&by_id(&b, "d")).unwrap();
        assert_eq!(d.color, Color::rgb(1, 2, 3));
        assert_eq!(d.display, uf_css::Display::Block);
        // inline and hidden elements are styled by the cascade alone
        let s = b.computed_style(&by_id(&b, "s")).unwrap();
        assert_eq!(s.font_weight, 800);
        assert_eq!(s.display, uf_css::Display::Inline);
        assert_eq!(s.color, Color::rgb(1, 2, 3));
        let h = b.computed_style(&by_id(&b, "h")).unwrap();
        assert_eq!(h.display, uf_css::Display::None);
        assert!(b.geometry(&by_id(&b, "h")).is_none());
        // a detached element gets the initial values
        let loose = b.computed_style(&Node::element("p")).unwrap();
        assert_eq!(loose.display, uf_css::Display::Block);
        assert!(b.computed_style(&Node::text("x")).is_none());
        assert_eq!(b.root_font(), 16.0);
    }

    fn tests_never_fetch() {
        let mut b = Browser::headless();
        b.resize(1024, 768, 1.0);
        let html = "<link rel=\"stylesheet\" href=\"http://test.local/a.css\">\
                    <img src=\"http://test.local/a.png\" width=\"10\" height=\"10\">\
                    <script src=\"http://test.local/a.js\"></script>";
        b.ingest_document(&html_document("http://test.local/page.html", html));
        // under `cargo test` the requests are never answered, and none is sent
        assert_eq!(b.pending_images.len(), 1);
        assert!(!b.scripts_done());
        assert!(!b.subresources_settled());
        assert!(b.next_ready_script().is_none());
        assert!(b.sheets[0].sheet.is_none());
        // every ingest is a new document (the old page's pending image is
        // only dropped by a navigation, which this bypasses)
        let before = b.doc_epoch;
        b.ingest_document(&html_document(
            "http://test.local/page.html",
            "<p>again</p>",
        ));
        assert_eq!(b.doc_epoch, before + 1);
        assert!(b.scripts_done());
        assert!(b.sheets.is_empty());
    }
}
