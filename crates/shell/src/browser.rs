//! Browser state: documents, navigation history, the render pipeline, and
//! all painting (page content + chrome: omnibox, scrollbar, status).

use std::sync::OnceLock;

use tiny_skia::Pixmap;
use uf_css::{Color, Stylesheet};
use uf_dom::{NodeId, NodeKind, NodeRef};
use uf_layout::{layout, LayoutResult};
use uf_render::{clamp_scroll, hit_link, paint, ImageStore};
use uf_text::TextSystem;

pub const OMNIBOX_H: f32 = 44.0;
pub const SCROLLBAR_W: f32 = 13.0;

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
hand-built in this ~7~20&nbsp;MB binarynbsp;MB binary.</p>
<div class="card">
<strong>Milestones shipped:</strong>
<ul>
<li>HTML5 tokenizer &amp; tree builder</li>
<li>CSS cascade with selectors, specificity &amp; UA sheet</li>
<li>Block + inline layout with word-wrapping</li>
<li>cosmic-text shaped glyphs, images, scrollbars</li>
<li>ES5-ish JavaScript interpreter (M4)</li>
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
    #[allow(dead_code)]
    pub url: String,
    pub layout: LayoutResult,
}

pub struct Browser {
    pub proxy: winit::event_loop::EventLoopProxy<ShellEvent>,
    pub text: TextSystem,
    pub images: ImageStore,
    pub doc: Option<DocumentState>,
    pub scroll: f32,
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
    pub pending_images: Vec<String>,
    /// set at the end of every ingest_document (sync or event-driven)
    pub just_ingested: bool,
    /// author stylesheets fetched via <link rel=stylesheet>
    pub extra_sheets: Vec<uf_css::Stylesheet>,
    /// queued navigation requested from JS (applied after script returns)
    /// queued navigation requested from JS (M4; wired next milestone)
    #[allow(dead_code)]
    pub js_navigate: Option<String>,
    pub document_bg: Color,
}

#[derive(Debug)]
pub enum ShellEvent {
    Loaded {
        url: String,
        body: String,
        final_url: String,
        status: u16,
    },
    Failed {
        url: String,
        error: String,
    },
    ImageLoaded {
        src: String,
        bytes: Vec<u8>,
    },
    ScriptLoaded {
        code: String,
    },
    StylesheetLoaded {
        css: String,
    },
}

/// Deepest-last layout node under a document-space point (hit testing).
pub fn node_at(root: &Option<uf_layout::LayoutBox>, x: f32, y_doc: f32) -> Option<NodeId> {
    let root = root.as_ref()?;
    fn walk(b: &uf_layout::LayoutBox, x: f32, y: f32, out: &mut Option<NodeId>) {
        for c in &b.children {
            walk(c, x, y, out);
        }
        for line in &b.all_lines {
            if y >= line.y && y <= line.y + line.height {
                for r in &line.runs {
                    if x >= r.x && x <= r.x + r.width {
                        match &r.run {
                            uf_layout::Run::Text { node_id, .. } => *out = Some(*node_id),
                            uf_layout::Run::Image { node_id, .. } => *out = Some(*node_id),
                        }
                    }
                }
            }
        }
        // box body itself counts (backgrounds/buttons)
        let bb = b.border_box();
        if b.tag != "html"
            && b.tag != "body"
            && x >= bb.x
            && x <= bb.x + bb.w
            && y >= bb.y
            && y <= bb.y + bb.h
            && out.is_none()
        {
            *out = Some(b.node_id);
        }
    }
    let mut out = None;
    walk(root, x, y_doc, &mut out);
    out
}

impl Browser {
    pub fn new(proxy: winit::event_loop::EventLoopProxy<ShellEvent>) -> Self {
        Browser {
            proxy,
            text: TextSystem::new(),
            images: ImageStore::new(),
            doc: None,
            scroll: 0.0,
            viewport: (1024, 768),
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
            just_ingested: false,
            extra_sheets: Vec::new(),
            js_navigate: None,
            document_bg: PAGE_BG,
        }
    }

    pub fn content_height(&self) -> f32 {
        self.doc
            .as_ref()
            .map(|d| d.layout.content_height)
            .unwrap_or(0.0)
    }

    pub fn page_view_h(&self) -> f32 {
        (self.viewport.1 as f32).max(1.0)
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

    /// Start loading a URL (async fetch for network, sync for about:).
    pub fn navigate(&mut self, target: &str) {
        let url = Self::normalize_url(target);

        // same-document fragment navigation (#anchor on the current page)
        if let Some(cur_url) = self.doc.as_ref().map(|d| d.url.clone()) {
            if let Some(hash) = url.find('#') {
                let base = &url[..hash];
                let frag = &url[hash + 1..];
                let base = if base.is_empty() {
                    cur_url.clone()
                } else {
                    base.to_string()
                };
                if base == cur_url && !frag.is_empty() {
                    self.scroll_to_fragment(frag);
                    return;
                }
            }
            if url == cur_url {
                return; // same document, nothing to do
            }
        }

        if let Some(cur) = self.history.get(self.history_idx) {
            if *cur == url {
                // reload-ish: just repaint
                return;
            }
        }
        self.history.truncate(self.history_idx + 1);
        self.history.push(url.clone());
        self.history_idx = self.history.len() - 1;
        self.load(&url);
    }

    pub fn load(&mut self, url: &str) {
        self.scroll = 0.0;
        self.hover = None;
        // per-document stylesheets
        self.extra_sheets.clear();
        self.url_bar = url.to_string();
        if url == WELCOME_URL {
            self.ingest_document(url, WELCOME_HTML.to_string(), url.to_string(), 200);
            return;
        }
        self.loading = true;
        self.status = format!("loading {url}…");
        let proxy = self.proxy.clone();
        let url = url.to_string();
        std::thread::spawn(move || match uf_net::fetch(&url) {
            Ok(resp) => {
                let _ = proxy.send_event(ShellEvent::Loaded {
                    url,
                    body: resp.body,
                    final_url: resp.url,
                    status: resp.status,
                });
            }
            Err(err) => {
                let _ = proxy.send_event(ShellEvent::Failed { url, error: err });
            }
        });
    }

    pub fn go_back(&mut self) -> bool {
        if self.history_idx > 0 {
            self.history_idx -= 1;
            let url = self.history[self.history_idx].clone();
            self.load(&url);
            true
        } else {
            false
        }
    }

    pub fn go_forward(&mut self) -> bool {
        if self.history_idx + 1 < self.history.len() {
            self.history_idx += 1;
            let url = self.history[self.history_idx].clone();
            self.load(&url);
            true
        } else {
            false
        }
    }

    pub fn reload(&mut self) {
        if let Some(url) = self.history.get(self.history_idx) {
            let url = url.clone();
            self.load(&url);
        }
    }

    /// Parse + style + layout + start image loads. Runs on the UI thread.
    pub fn ingest_document(&mut self, _url: &str, body: String, final_url: String, status: u16) {
        let dom = uf_html::parse_document(&body);
        let author = author_sheets(&dom);
        let authors: Vec<&Stylesheet> = author.iter().collect();

        // layout pass 1 (image dims may be unknown)
        let dims = self.images.dims_map();
        let authors_all: Vec<&uf_css::Stylesheet> = authors
            .into_iter()
            .chain(self.extra_sheets.iter())
            .collect();
        let layout = layout(
            &dom,
            &authors_all,
            self.viewport.0 as f32,
            self.viewport.1 as f32,
            self.scale,
            &mut self.text,
            &dims,
        );
        self.document_bg = PAGE_BG;
        self.scroll = 0.0;

        // queue image fetches
        self.pending_images.clear();
        for img in &layout.images {
            let src = &img.src;
            if src.is_empty() || self.images.images.contains_key(src) {
                continue;
            }
            if let Some(resolved) = uf_net::resolve(&final_url, src) {
                if self.pending_images.contains(&resolved) {
                    continue;
                }
                self.pending_images.push(resolved);
            }
        }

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
        self.doc = Some(DocumentState {
            dom,
            url: final_url.clone(),
            layout,
        });
        self.loading = false;
        self.doc_title = self
            .doc
            .as_ref()
            .and_then(|d| uf_dom::find_by_tag(&d.dom, "title"))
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
            .unwrap_or_default();
        self.status = if status == 200 {
            format!("{} — done", final_url)
        } else {
            format!("{} — HTTP {}", final_url, status)
        };
        self.queue_background_images();
        self.text.clear_cache();
        self.fetch_pending_images();
        self.just_ingested = true;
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

    // collect background-image urls from the laid-out tree and queue fetches
    fn queue_background_images(&mut self) {
        let Some(d) = self.doc.as_ref() else { return };
        let mut urls: Vec<String> = Vec::new();
        if let Some(root) = &d.layout.root {
            root.walk(&mut |b| {
                if let Some(u) = &b.style.background_image {
                    if !u.is_empty() && !self.images.images.contains_key(u) && !urls.contains(u) {
                        urls.push(u.clone());
                    }
                }
            });
        }
        self.pending_images.extend(urls);
    }

    fn fetch_pending_images(&mut self) {
        let pending = std::mem::take(&mut self.pending_images);
        for resolved in pending {
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let bytes = fetch_image_bytes(&resolved);
                let _ = proxy.send_event(ShellEvent::ImageLoaded {
                    src: resolved,
                    bytes: bytes.unwrap_or_default(),
                });
            });
        }
    }

    pub fn on_image_loaded(&mut self, src: &str, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.images.insert_bytes(src, bytes);
        self.relayout();
    }

    pub fn relayout(&mut self) {
        let Some(doc) = &self.doc else { return };
        let author = author_sheets(&doc.dom);
        let authors_all: Vec<&Stylesheet> = author.iter().chain(self.extra_sheets.iter()).collect();
        let dims = self.images.dims_map();
        let dom = doc.dom.clone();
        let new_layout = layout(
            &dom,
            &authors_all,
            self.viewport.0 as f32,
            self.viewport.1 as f32,
            self.scale,
            &mut self.text,
            &dims,
        );
        if let Some(d) = self.doc.as_mut() {
            d.layout = new_layout;
        }
        self.clamp_scroll();
    }

    pub fn resize(&mut self, w: u32, h: u32, scale: f32) {
        let scale_changed = (scale - self.scale).abs() > f32::EPSILON;
        self.viewport = (w, h);
        self.scale = scale;
        if scale_changed || w != self.viewport.0 {
            self.relayout();
        }
    }

    /// Link under viewport point (chrome offset + scroll applied).
    pub fn link_at(&self, x: f32, y: f32) -> Option<uf_layout::LinkRect> {
        let doc = self.doc.as_ref()?;
        let page_y = y - OMNIBOX_H * self.scale;
        hit_link(&doc.layout.links, x, page_y, self.scroll).cloned()
    }

    // ---------------------------------------------------------------- paint

    pub fn paint(&mut self, pixmap: &mut Pixmap) {
        let empty = LayoutResult {
            fixed: Vec::new(),
            root: None,
            content_height: 0.0,
            links: Vec::new(),
            images: Vec::new(),
        };
        let doc_layout = self.doc.as_ref().map(|d| &d.layout).unwrap_or(&empty);
        // page paints into the content region below the chrome bar
        let bar = (OMNIBOX_H * self.scale) as u32;
        let page_h = pixmap.height().saturating_sub(bar).max(1);
        if let Some(mut page) = Pixmap::new(pixmap.width(), page_h) {
            paint(
                doc_layout,
                &mut page,
                self.scroll,
                self.document_bg,
                &self.images,
                &mut self.text,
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
        };
        let shown = if self.omnibox_focus {
            self.url_bar.clone()
        } else if let Some(h) = &self.hover {
            h.href.clone()
        } else {
            self.status.clone()
        };
        let shaped = self.text.shape_word(&shown, &spec);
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

/// Extract + parse <style> blocks from a document.
pub fn author_sheets(dom: &NodeRef) -> Vec<Stylesheet> {
    let mut css = String::new();
    for node in uf_dom::walk(dom) {
        if uf_dom::tag_name(&node) == "style" {
            for child in node.borrow().children.iter() {
                if let NodeKind::Text(t) = &child.borrow().kind {
                    css.push_str(t);
                }
            }
        }
    }
    if css.is_empty() {
        Vec::new()
    } else {
        vec![Stylesheet::parse(&css)]
    }
}

/// Raw image bytes (bypassing charset decoding).
pub fn fetch_image_bytes(url: &str) -> Result<Vec<u8>, String> {
    let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
    match parsed.scheme() {
        "http" | "https" => {
            let client = reqwest_client();
            let resp = client.get(parsed).send().map_err(|e| e.to_string())?;
            let bytes = resp.bytes().map_err(|e| e.to_string())?;
            Ok(bytes.to_vec())
        }
        "file" => {
            let path = parsed
                .to_file_path()
                .map_err(|_| "bad file url".to_string())?;
            std::fs::read(&path).map_err(|e| e.to_string())
        }
        s => Err(format!("unsupported image scheme: {s}")),
    }
}

fn reqwest_client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .user_agent("ultrafast-browser/0.1 (+rust engine)")
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .expect("client")
    })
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

/// Find the border-box of the first layout box for a DOM node id.
fn find_layout_rect(root: &uf_layout::LayoutBox, id: uf_dom::NodeId) -> Option<uf_layout::Rect> {
    fn walk(b: &uf_layout::LayoutBox, id: uf_dom::NodeId) -> Option<uf_layout::Rect> {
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

/// Collect `<link rel=stylesheet>` hrefs from the current document.
pub fn collect_stylesheet_links(dom: &NodeRef, base_url: &str) -> Vec<String> {
    let mut out = Vec::new();
    for node in uf_dom::walk(dom) {
        if uf_dom::tag_name(&node) == "link" {
            let rel = uf_dom::attr(&node, "rel")
                .unwrap_or_default()
                .to_ascii_lowercase();
            if rel.split_whitespace().any(|r| r == "stylesheet") {
                if let Some(href) = uf_dom::attr(&node, "href") {
                    if let Some(resolved) = uf_net::resolve(base_url, &href) {
                        if !out.contains(&resolved) {
                            out.push(resolved);
                        }
                    }
                }
            }
        }
    }
    out
}
