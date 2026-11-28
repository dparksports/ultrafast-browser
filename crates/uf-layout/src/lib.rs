//! Layout engine: DOM + computed styles -> boxes, lines, geometry.
//!
//! Block layout: margins/padding/borders, width/height, auto centering.
//! Inline layout: word-packing line breaker over cached shaped words,
//! mixed-font runs, <br>, <pre>, images, list markers, text-align.
//! Flex layout: row/column, gap, justify-content, cross-stretch; loose
//! inline content of a flex container becomes an anonymous block item.
//! All geometry in device pixels, document coordinates (y grows down).

use std::collections::HashMap;
use std::rc::Rc;

use uf_css::{
    compute_styles_in, ua_stylesheet, Color, ComputedStyle, Display, FlexDirection, FontStyle,
    JustifyContent, Length, LengthUnit, StyleCtx, Stylesheet, TextAlign, WhiteSpace,
};
use uf_dom::{NodeId, NodeKind, NodeRef};
use uf_text::{FontSpec, ShapedWord, TextSystem};

/// Tag of the anonymous block that wraps a flex container's inline run.
const ANON_TAG: &str = "__anon";

/// Font size the `rem` unit refers to (CSS px).
const ROOT_FONT_PX: f32 = 16.0;

/// Element nesting the recursive tree walks descend to. The HTML parser stops
/// at 512 levels; scripts can nest deeper, and the box tree is walked
/// recursively when it is painted and freed.
const MAX_TREE_DEPTH: u32 = 512;

#[cfg(test)]
thread_local! {
    /// `compute_styles` calls made by `Ctx::style_for` on this thread.
    static STYLE_COMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SidesF {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

/// A positioned inline item inside a line.
#[derive(Debug, Clone)]
pub struct PositionedRun {
    /// Absolute document x.
    pub x: f32,
    pub width: f32,
    pub run: Run,
}

/// Inline content atom with resolved paint data.
#[derive(Debug, Clone)]
pub enum Run {
    Text {
        shaped: Rc<ShapedWord>,
        color: Color,
        underline: bool,
        node_id: NodeId,
    },
    Image {
        node_id: NodeId,
        src: String,
        w: f32,
        h: f32,
    },
}

#[derive(Debug, Clone)]
pub struct LineBox {
    /// Top of the line box, absolute document y.
    pub y: f32,
    pub height: f32,
    /// Baseline distance from line top.
    pub baseline: f32,
    pub runs: Vec<PositionedRun>,
}

/// Inline atoms collected at build time; packed into lines at layout time.
#[derive(Debug, Clone)]
enum Atom {
    Word(Rc<ShapedWord>, Color, bool, NodeId),
    Image {
        node_id: NodeId,
        src: String,
        w: f32,
        h: f32,
    },
    Break,
    Space(FontSpec),
}

/// Flow item order inside a block container (anonymous-block model).
#[derive(Debug, Clone, Copy)]
enum Flow {
    /// inline_segments[index] forms an anonymous block of lines.
    Inline(usize),
    /// children[index] is a laid-out block child.
    Block(usize),
}

/// A block-level box in the layout tree.
#[derive(Debug)]
pub struct LayoutBox {
    pub node_id: NodeId,
    pub tag: String,
    pub style: ComputedStyle,
    /// Content box (inside border+padding), document coords.
    pub rect: Rect,
    pub padding: SidesF,
    pub border: SidesF,
    pub margin: SidesF,
    /// Block children (in flow order via `flow`).
    pub children: Vec<LayoutBox>,
    /// All inline segments' lines (document coords after layout).
    pub all_lines: Vec<LineBox>,
    /// List marker text ("•" or "1."), if display:list-item.
    pub marker: Option<String>,
    inline_segments: Vec<Vec<Atom>>,
    flow: Vec<Flow>,
}

impl LayoutBox {
    /// Empty placeholder (used to vacate slots when moving children).
    pub fn empty_box() -> LayoutBox {
        LayoutBox {
            node_id: 0,
            tag: String::new(),
            style: ComputedStyle::default(),
            rect: Rect::default(),
            padding: SidesF::default(),
            border: SidesF::default(),
            margin: SidesF::default(),
            children: Vec::new(),
            all_lines: Vec::new(),
            marker: None,
            inline_segments: Vec::new(),
            flow: Vec::new(),
        }
    }

    /// Border box = content box expanded by padding + border.
    pub fn border_box(&self) -> Rect {
        Rect {
            x: self.rect.x - self.padding.left - self.border.left,
            y: self.rect.y - self.padding.top - self.border.top,
            w: self.rect.w
                + self.padding.left
                + self.padding.right
                + self.border.left
                + self.border.right,
            h: self.rect.h
                + self.padding.top
                + self.padding.bottom
                + self.border.top
                + self.border.bottom,
        }
    }

    /// Depth-first iteration over the box tree.
    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a LayoutBox)) {
        f(self);
        for c in &self.children {
            c.walk(f);
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkRect {
    pub rect: Rect,
    pub node_id: NodeId,
    pub href: String,
}

#[derive(Debug, Clone)]
pub struct ImageRect {
    pub rect: Rect,
    pub src: String,
}

pub struct LayoutResult {
    pub root: Option<LayoutBox>,
    pub content_height: f32,
    pub links: Vec<LinkRect>,
    pub images: Vec<ImageRect>,
    // position:fixed boxes laid out in viewport coordinates (painted without scroll)
    pub fixed: Vec<LayoutBox>,
    /// device pixels per CSS px: computed styles are CSS px, geometry device px
    pub scale: f32,
}

struct Ctx<'a> {
    scale: f32,
    // CSS-pixel viewport (for vh/vw)
    viewport: (f32, f32),
    /// font size of the root element in CSS px: what `rem` resolves against
    root_font: f32,
    text: &'a mut TextSystem,
    image_dims: &'a HashMap<String, (u32, u32)>,
    /// text-node-id / img-id -> href, precomputed from the DOM
    hrefs: &'a HashMap<NodeId, String>,
    /// the document's UA + author sheets: every element, inline or not,
    /// cascades against the same set
    ua: &'a Stylesheet,
    authors: &'a [&'a Stylesheet],
    /// computed styles by node id (a style depends only on the node and its
    /// parent's style, so each node cascades once per layout)
    style_cache: HashMap<NodeId, ComputedStyle>,
    links: Vec<LinkRect>,
    images: Vec<ImageRect>,
    fixed_boxes: Vec<LayoutBox>,
    /// images of unknown size shown as their `alt` text instead:
    /// (img node id, src, extent of that text) — still reported in
    /// `images` so the shell starts loading them.
    alt_images: Vec<(NodeId, String, Option<Rect>)>,
}

impl Ctx<'_> {
    fn spec_for(&self, style: &ComputedStyle) -> FontSpec {
        FontSpec {
            size_px: style.font_size * self.scale,
            weight: style.font_weight,
            italic: style.font_style == FontStyle::Italic,
            family: match style.font_family {
                uf_css::FamilyKind::Sans => uf_text::FamilyKind::Sans,
                uf_css::FamilyKind::Serif => uf_text::FamilyKind::Serif,
                uf_css::FamilyKind::Mono => uf_text::FamilyKind::Mono,
            },
        }
    }

    /// Resolve a length to device pixels. Font sizes and the viewport are CSS
    /// px and are scaled here, once; the container dimension is already in
    /// device pixels, so a percentage of it must not be scaled again.
    fn resolve_len(&self, l: &Length, parent_font: f32, container_w: f32) -> f32 {
        if l.1 == LengthUnit::Percent {
            return l.0 / 100.0 * container_w;
        }
        l.resolve_in(&uf_css::ResolveCtx {
            parent_font,
            root_font: self.root_font,
            container_width: container_w,
            viewport: self.viewport,
        }) * self.scale
    }

    /// Resolve against the containing block's HEIGHT (`height`, `top`,
    /// `bottom`). A percentage needs a definite containing height: inside an
    /// `auto` chain it is `auto` (None).
    fn resolve_v(
        &self,
        l: &Length,
        parent_font: f32,
        container_w: f32,
        container_h: Option<f32>,
    ) -> Option<f32> {
        if l.1 == LengthUnit::Percent {
            // of the height, where other percentages are of the width
            return container_h.map(|h| self.resolve_len(l, parent_font, h));
        }
        Some(self.resolve_len(l, parent_font, container_w))
    }

    /// Computed style of `node`: cascaded against the UA + author sheets the
    /// first time it is seen in this layout, served from the cache after.
    fn style_for(&mut self, node: &NodeRef, parent: Option<&ComputedStyle>) -> ComputedStyle {
        let id = node.borrow().id;
        if let Some(cached) = self.style_cache.get(&id) {
            return cached.clone();
        }
        let style = compute_styles_in(
            node,
            self.ua,
            self.authors,
            parent,
            &StyleCtx {
                viewport_width: self.viewport.0,
                root_font: self.root_font,
            },
        );
        #[cfg(test)]
        STYLE_COMPUTES.with(|n| n.set(n.get() + 1));
        self.style_cache.insert(id, style.clone());
        style
    }

    /// Fix `root_font` from the root element's computed font size. The root's
    /// own `rem` units resolve against the initial size (16px), per spec.
    fn set_root_font(&mut self, dom_root: &NodeRef) {
        let root = uf_dom::child_elements(dom_root).into_iter().next();
        let Some(root) = root else {
            return;
        };
        let initial = StyleCtx {
            viewport_width: self.viewport.0,
            root_font: ROOT_FONT_PX,
        };
        let style = compute_styles_in(&root, self.ua, self.authors, None, &initial);
        #[cfg(test)]
        STYLE_COMPUTES.with(|n| n.set(n.get() + 1));
        self.root_font = style.font_size;
        self.style_cache.insert(root.borrow().id, style);
    }
}

/// Public entry: lay out a document into `viewport_width` device pixels.
pub fn layout(
    dom_root: &NodeRef,
    author_sheets: &[&Stylesheet],
    viewport_width: f32,
    viewport_height: f32,
    scale: f32,
    text: &mut TextSystem,
    image_dims: &HashMap<String, (u32, u32)>,
) -> LayoutResult {
    let hrefs = collect_hrefs(dom_root);
    let mut ctx = Ctx {
        scale,
        viewport: (viewport_width / scale, viewport_height / scale),
        root_font: ROOT_FONT_PX,
        text,
        image_dims,
        hrefs: &hrefs,
        ua: ua_stylesheet(),
        authors: author_sheets,
        style_cache: HashMap::new(),
        links: Vec::new(),
        images: Vec::new(),
        fixed_boxes: Vec::new(),
        alt_images: Vec::new(),
    };
    ctx.set_root_font(dom_root);
    let built = build_tree(dom_root, None, 0, &mut ctx);
    let mut box_root = match built {
        Some(b) => b,
        None => {
            return LayoutResult {
                root: None,
                content_height: 0.0,
                fixed: Vec::new(),
                links: Vec::new(),
                images: Vec::new(),
                scale,
            }
        }
    };
    let mut y = 0.0f32;
    // the root's containing block is the viewport
    layout_box(
        &mut box_root,
        viewport_width,
        Some(viewport_height),
        None,
        0.0,
        &mut y,
        &mut ctx,
    );
    // links/images are read off the finished tree, so shifted boxes (absolute,
    // fixed, column justify) report them where they are painted
    collect_paintables(&box_root, &mut ctx);
    let fixed = std::mem::take(&mut ctx.fixed_boxes);
    for fb in &fixed {
        collect_paintables(fb, &mut ctx);
    }
    for (_, src, extent) in std::mem::take(&mut ctx.alt_images) {
        ctx.images.push(ImageRect {
            rect: extent.unwrap_or_default(),
            src,
        });
    }
    LayoutResult {
        root: Some(box_root),
        content_height: y,
        links: ctx.links,
        images: ctx.images,
        fixed,
        scale,
    }
}

/// Map every text-node / img-node id to the href of its nearest <a> ancestor.
fn collect_hrefs(dom_root: &NodeRef) -> HashMap<NodeId, String> {
    let mut map = HashMap::new();
    for node in uf_dom::walk(dom_root) {
        let tag = uf_dom::tag_name(&node);
        if tag == "a" {
            if let Some(href) = uf_dom::attr(&node, "href") {
                for desc in uf_dom::walk(&node) {
                    let id = desc.borrow().id;
                    map.entry(id).or_insert_with(|| href.clone());
                }
            }
        }
    }
    map
}

// ---------------------------------------------------------------- build

/// Build the layout box tree (styles resolved per element; display:none
/// pruned). Returns None for invisible nodes.
fn build_tree(
    node: &NodeRef,
    parent_style: Option<&ComputedStyle>,
    depth: u32,
    ctx: &mut Ctx,
) -> Option<LayoutBox> {
    if depth > MAX_TREE_DEPTH {
        return None;
    }
    // synthetic wrappers (document / fragment container) pass through
    let is_container =
        matches!(node.borrow().kind, NodeKind::Document) || uf_dom::tag_name(node) == "__fragment";
    if is_container {
        for child in uf_dom::child_elements(node) {
            if let Some(b) = build_tree(&child, parent_style, depth, ctx) {
                return Some(b);
            }
        }
        return None;
    }
    let style = ctx.style_for(node, parent_style);
    if style.display == Display::None {
        return None;
    }

    let tag = uf_dom::tag_name(node);
    let node_id = node.borrow().id;
    let has_block_child = uf_dom::child_elements(node)
        .iter()
        .any(|c| ctx.style_for(c, Some(&style)).display == Display::Block);

    // `a > div` and friends: inline element with block content behaves as block
    let display = if style.display == Display::Inline && has_block_child {
        Display::Block
    } else {
        style.display
    };

    let mut lb = LayoutBox {
        node_id,
        tag,
        style,
        rect: Rect::default(),
        padding: SidesF::default(),
        border: SidesF::default(),
        margin: SidesF::default(),
        children: Vec::new(),
        all_lines: Vec::new(),
        marker: None,
        inline_segments: Vec::new(),
        flow: Vec::new(),
    };

    match display {
        Display::None => unreachable!("pruned above"),
        Display::Block | Display::ListItem | Display::Inline | Display::Flex => {
            if display == Display::ListItem {
                lb.marker = Some(marker_for(node));
            }
            // DOM-order walk: text + inline elements -> current inline segment;
            // block children flush the segment (anonymous-block model).
            // Inside a flex container every element child is an item, so only
            // text (and an image, which has no box of its own) can start an
            // inline run.
            let is_flex = display == Display::Flex;
            let box_style = lb.style.clone();
            let mut cur: Vec<Atom> = Vec::new();
            for c in node.borrow().children.iter() {
                let kind = c.borrow().kind.clone();
                match kind {
                    NodeKind::Text(_) => {
                        append_atom(&mut cur, c, &box_style, ctx, false, depth);
                    }
                    NodeKind::Comment(_) | NodeKind::Doctype(_) => {}
                    NodeKind::Element(_) => {
                        let cs = ctx.style_for(c, Some(&box_style));
                        match cs.display {
                            Display::None => {}
                            // an <img> item of its own, holding the image
                            Display::Inline if is_flex && uf_dom::tag_name(c) == "img" => {
                                flush_segment(&mut lb, &mut cur);
                                append_atom(&mut cur, c, &box_style, ctx, false, depth);
                                flush_segment(&mut lb, &mut cur);
                            }
                            Display::Inline
                                if !is_flex && !element_has_block_child(c, &box_style, ctx) =>
                            {
                                append_atom(&mut cur, c, &box_style, ctx, false, depth);
                            }
                            _ => {
                                flush_segment(&mut lb, &mut cur);
                                if let Some(cb) = build_tree(c, Some(&box_style), depth + 1, ctx) {
                                    lb.children.push(cb);
                                    lb.flow.push(Flow::Block(lb.children.len() - 1));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            flush_segment(&mut lb, &mut cur);
            Some(lb)
        }
    }
}

/// True if any element child computes to block-level display.
fn element_has_block_child(node: &NodeRef, parent: &ComputedStyle, ctx: &mut Ctx) -> bool {
    uf_dom::child_elements(node).iter().any(|c| {
        matches!(
            ctx.style_for(c, Some(parent)).display,
            Display::Block | Display::ListItem
        )
    })
}

fn marker_for(node: &NodeRef) -> String {
    let parent = node.borrow().parent.as_ref().and_then(|w| w.upgrade());
    if let Some(p) = parent {
        if uf_dom::tag_name(&p) == "ol" {
            let start = uf_dom::int_attr(&p, "start").unwrap_or(1);
            let n = uf_dom::child_elements(&p)
                .iter()
                .position(|c| {
                    let pid = node.borrow().id;
                    c.borrow().id == pid
                })
                .unwrap_or(0);
            return format!("{}.", start + n as i64);
        }
    }
    "\u{2022}".to_string()
}

/// Style of the anonymous block wrapping a flex container's inline run: the
/// container's inherited (text) properties on a plain, undecorated block.
fn anon_block_style(parent: &ComputedStyle) -> ComputedStyle {
    ComputedStyle {
        display: Display::Block,
        color: parent.color,
        font_size: parent.font_size,
        font_weight: parent.font_weight,
        font_style: parent.font_style,
        font_family: parent.font_family,
        text_align: parent.text_align,
        underline: parent.underline,
        line_height: parent.line_height.clone(),
        text_transform: parent.text_transform,
        white_space: parent.white_space,
        ..ComputedStyle::default()
    }
}

/// Flush the current inline atom run. A block container keeps it as an
/// anonymous inline segment; a flex container wraps it in an anonymous block
/// appended to `children`/`flow` right here, so it lays out as a flex item.
fn flush_segment(lb: &mut LayoutBox, cur: &mut Vec<Atom>) {
    if cur.is_empty() {
        return;
    }
    let atoms = std::mem::take(cur);
    if lb.style.display == Display::Flex {
        let mut anon = LayoutBox::empty_box();
        anon.tag = ANON_TAG.to_string();
        // the container's own node, so box hit-testing resolves to it
        anon.node_id = lb.node_id;
        anon.style = anon_block_style(&lb.style);
        anon.inline_segments.push(atoms);
        anon.flow.push(Flow::Inline(0));
        lb.children.push(anon);
        lb.flow.push(Flow::Block(lb.children.len() - 1));
    } else {
        lb.inline_segments.push(atoms);
        lb.flow.push(Flow::Inline(lb.inline_segments.len() - 1));
    }
}

// Push a space atom, collapsing consecutive spaces.
fn push_space(atoms: &mut Vec<Atom>, spec: &FontSpec) {
    if !matches!(atoms.last(), Some(Atom::Space(_))) {
        atoms.push(Atom::Space(spec.clone()));
    }
}

// Push `w`, shaped with `spec`, as a word atom.
fn push_word(
    atoms: &mut Vec<Atom>,
    w: &str,
    spec: &FontSpec,
    style: &ComputedStyle,
    node_id: NodeId,
    ctx: &mut Ctx,
) {
    atoms.push(Atom::Word(
        ctx.text.shape_word(w, spec),
        style.color,
        style.underline,
        node_id,
    ));
}

/// Whitespace-free tokens up to this length stay whole unless they contain
/// CJK characters.
const LONG_TOKEN_CHARS: usize = 24;

/// Scripts that break between any two characters: CJK radicals, kana and
/// punctuation (U+2E80–U+303F), ideographs (U+3040–U+9FFF), compatibility
/// ideographs (U+F900–U+FAFF), fullwidth forms (U+FF00–U+FFEF) and hangul
/// syllables (U+AC00–U+D7AF).
fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{2E80}'..='\u{303F}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3100}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF00}'..='\u{FFEF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

/// Punctuation a long URL / identifier may wrap after.
fn breaks_after(c: char) -> bool {
    matches!(c, '/' | '?' | '&' | '=' | '-' | '_' | '.' | ';')
}

/// Split a whitespace-free token where a line may end (there is no space
/// between the pieces): every CJK character stands alone, and a token longer
/// than `LONG_TOKEN_CHARS` also breaks after URL / identifier punctuation.
fn break_token<'t>(token: &'t str, f: &mut impl FnMut(&'t str)) {
    let long = token.chars().count() > LONG_TOKEN_CHARS;
    let mut start = 0;
    for (i, c) in token.char_indices() {
        let after = i + c.len_utf8();
        let cjk = is_cjk(c);
        // break before a CJK character ...
        if cjk && i > start {
            f(&token[start..i]);
            start = i;
        }
        // ... and after it, or after punctuation in a long token
        if after > start && after < token.len() && (cjk || (long && breaks_after(c))) {
            f(&token[start..after]);
            start = after;
        }
    }
    if start < token.len() {
        f(&token[start..]);
    }
}

/// Append the words of a text run. `<pre>` keeps its line structure; other
/// text wraps at whitespace and at the break opportunities inside a token.
fn append_words(
    atoms: &mut Vec<Atom>,
    text: &str,
    style: &ComputedStyle,
    node_id: NodeId,
    ctx: &mut Ctx,
    in_pre: bool,
) {
    let spec = ctx.spec_for(style);
    let pre = in_pre || style.white_space == WhiteSpace::Pre;
    if pre {
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                atoms.push(Atom::Break);
            }
            if !line.is_empty() {
                push_word(atoms, line, &spec, style, node_id, ctx);
            }
        }
        return;
    }
    // space before the node if it starts with whitespace
    if !atoms.is_empty() && text.starts_with(|c: char| c.is_ascii_whitespace()) {
        push_space(atoms, &spec);
    }
    // words separated by single spaces
    // text-transform applies at shaping time
    let transform_word = |w: &str| -> String {
        match style.text_transform {
            uf_css::TextTransform::None => w.to_string(),
            uf_css::TextTransform::Uppercase => w.to_uppercase(),
            uf_css::TextTransform::Lowercase => w.to_lowercase(),
            uf_css::TextTransform::Capitalize => {
                let mut c = w.chars();
                match c.next() {
                    Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                    None => String::new(),
                }
            }
        }
    };
    for (i, raw) in text.split_ascii_whitespace().enumerate() {
        if i > 0 {
            push_space(atoms, &spec);
        }
        let transformed = transform_word(raw);
        break_token(&transformed, &mut |piece| {
            push_word(atoms, piece, &spec, style, node_id, ctx);
        });
    }
    // trailing space flows into the next node
    if !atoms.is_empty() && text.ends_with(|c: char| c.is_ascii_whitespace()) {
        push_space(atoms, &spec);
    }
}

/// Append an `<img>`: an image atom once its size is known (intrinsic size,
/// or a `width`/`height` attribute); until then its `alt` text as words.
fn append_image(
    atoms: &mut Vec<Atom>,
    node: &NodeRef,
    style: &ComputedStyle,
    ctx: &mut Ctx,
    in_pre: bool,
) {
    let src = uf_dom::attr(node, "src").unwrap_or_default();
    let node_id = node.borrow().id;
    let w_attr = uf_dom::int_attr(node, "width");
    let h_attr = uf_dom::int_attr(node, "height");
    let (iw, ih) = ctx.image_dims.get(&src).copied().unwrap_or((0, 0));
    let scale = ctx.scale;
    let w = w_attr
        .map(|v| v as f32 * scale)
        .unwrap_or(iw as f32 * scale);
    let h = h_attr
        .map(|v| v as f32 * scale)
        .unwrap_or(ih as f32 * scale);
    if ctx.image_dims.contains_key(&src) || w_attr.is_some() || h_attr.is_some() {
        atoms.push(Atom::Image { node_id, src, w, h });
        return;
    }
    // nothing is known about its size: show the alternative text (the image
    // is still reported in `images` once layout is done, so it gets loaded)
    ctx.alt_images.push((node_id, src, None));
    let alt = uf_dom::attr(node, "alt").unwrap_or_default();
    append_words(atoms, &alt, style, node_id, ctx, in_pre);
}

/// Depth-first collection of inline atoms (words/images/breaks/spaces).
fn append_atom(
    atoms: &mut Vec<Atom>,
    node: &NodeRef,
    style: &ComputedStyle,
    ctx: &mut Ctx,
    in_pre: bool,
    depth: u32,
) {
    if depth > MAX_TREE_DEPTH {
        return;
    }
    let kind = node.borrow().kind.clone();
    match &kind {
        NodeKind::Text(text) => {
            append_words(atoms, text, style, node.borrow().id, ctx, in_pre);
        }
        NodeKind::Element(_) => {
            let child_style = ctx.style_for(node, Some(style));
            if child_style.display == Display::None {
                return;
            }
            let tag = uf_dom::tag_name(node);
            if tag == "br" {
                atoms.push(Atom::Break);
                return;
            }
            if tag == "img" {
                append_image(atoms, node, &child_style, ctx, in_pre);
                return;
            }
            let pre_child = in_pre || child_style.white_space == WhiteSpace::Pre;
            for c in node.borrow().children.iter() {
                match &c.borrow().kind {
                    NodeKind::Comment(_) | NodeKind::Doctype(_) => {}
                    _ => append_atom(atoms, c, &child_style, ctx, pre_child, depth + 1),
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- layout pass

/// Lay out `b` inside a containing block `containing_width` wide (device
/// px) and, when that block's height is definite, `containing_h` tall.
/// `used_width` overrides the box's own `width` (a flex row decides its
/// items' widths up front). `y_top` advances past the box's bottom margin edge.
fn layout_box(
    b: &mut LayoutBox,
    containing_width: f32,
    containing_h: Option<f32>,
    used_width: Option<f32>,
    x: f32,
    y_top: &mut f32,
    ctx: &mut Ctx,
) {
    // resolve spacing (percentages resolve against containing width)
    let res = |l: &Length| ctx.resolve_len(l, b.style.font_size, containing_width);
    b.padding = SidesF {
        top: res(&b.style.padding.top),
        right: res(&b.style.padding.right),
        bottom: res(&b.style.padding.bottom),
        left: res(&b.style.padding.left),
    };
    b.border = SidesF {
        top: b.style.border_width.top * ctx.scale,
        right: b.style.border_width.right * ctx.scale,
        bottom: b.style.border_width.bottom * ctx.scale,
        left: b.style.border_width.left * ctx.scale,
    };
    let margin_res = |l: &Option<Length>| l.as_ref().map(&res);
    let mt = margin_res(&b.style.margin.top).unwrap_or(0.0);
    let mb = margin_res(&b.style.margin.bottom).unwrap_or(0.0);
    let ml_resolved = margin_res(&b.style.margin.left);
    let mr_resolved = margin_res(&b.style.margin.right);

    // `width: auto` = containing - margins - padding - border
    let mut width = used_width
        .or_else(|| b.style.width.as_ref().map(res))
        .unwrap_or(
            containing_width
                - ml_resolved.unwrap_or(0.0)
                - mr_resolved.unwrap_or(0.0)
                - b.padding.left
                - b.padding.right
                - b.border.left
                - b.border.right,
        );
    width = width.max(0.0);

    // clamp to min/max-width (max-width + auto margins centers too)
    if let Some(mw) = &b.style.max_width {
        width = width.min(ctx.resolve_len(mw, b.style.font_size, containing_width));
    }
    if let Some(mw) = &b.style.min_width {
        width = width.max(ctx.resolve_len(mw, b.style.font_size, containing_width));
    }

    // explicit height: percentages resolve against the containing block's
    // HEIGHT, and are `auto` while that height is indefinite
    let explicit_h = b
        .style
        .height
        .as_ref()
        .and_then(|h| ctx.resolve_v(h, b.style.font_size, containing_width, containing_h));

    let mut ml = ml_resolved.unwrap_or(0.0);
    let mut mr = mr_resolved.unwrap_or(0.0);

    // `width` + auto side margins => center
    if b.style.margins_auto_center() {
        let total = width + b.padding.left + b.padding.right + b.border.left + b.border.right;
        let free = (containing_width - total).max(0.0);
        ml = free / 2.0;
        mr = free / 2.0;
    }
    b.margin = SidesF {
        top: mt,
        right: mr,
        bottom: mb,
        left: ml,
    };

    // position:relative shifts the box (and everything in it) from its
    // normal spot; children laid after this point follow the shift.
    let (mut bx, mut by) = (
        x + ml + b.border.left + b.padding.left,
        *y_top + mt + b.border.top + b.padding.top,
    );
    if b.style.position == uf_css::Position::Relative {
        let off = |l: &Length| ctx.resolve_len(l, b.style.font_size, containing_width);
        // top/bottom percentages resolve against the containing block's height
        let off_v = |l: &Length| {
            ctx.resolve_v(l, b.style.font_size, containing_width, containing_h)
                .unwrap_or(0.0)
        };
        if let Some(t) = b.style.offsets.top {
            by += off_v(&t);
        }
        if let Some(bt) = b.style.offsets.bottom {
            by -= off_v(&bt);
        }
        if let Some(lf) = b.style.offsets.left {
            bx += off(&lf);
        }
        if let Some(rt) = b.style.offsets.right {
            bx -= off(&rt);
        }
    }
    b.rect.x = bx;
    b.rect.y = by;
    b.rect.w = width;

    // partition out-of-flow children (absolute/fixed) from the flow
    let mut positioned: Vec<LayoutBox> = Vec::new();
    {
        let mut children = std::mem::take(&mut b.children);
        let flow = std::mem::take(&mut b.flow);
        let mut new_children: Vec<LayoutBox> = Vec::new();
        let mut new_flow: Vec<Flow> = Vec::new();
        for item in flow {
            match item {
                Flow::Block(ci) => {
                    let child = std::mem::replace(&mut children[ci], LayoutBox::empty_box());
                    if matches!(
                        child.style.position,
                        uf_css::Position::Absolute | uf_css::Position::Fixed
                    ) {
                        positioned.push(child);
                    } else {
                        new_children.push(child);
                        new_flow.push(Flow::Block(new_children.len() - 1));
                    }
                }
                other => new_flow.push(other),
            }
        }
        b.children = new_children;
        b.flow = new_flow;
    }

    // flex container (subset: row/column, gap, justify-content, auto-width
    // children share free space, cross-stretch for row)
    if b.style.display == Display::Flex {
        let gap = b
            .style
            .gap
            .map(|g| ctx.resolve_len(&g, b.style.font_size, width))
            .unwrap_or(0.0);
        let n = b.children.len();
        let gaps_total = gap * n.saturating_sub(1) as f32;

        if b.style.flex_direction == FlexDirection::Row {
            // fixed vs auto child widths: the fixed ones first, then the auto
            // children share what is left of the main axis
            let mut widths = Vec::with_capacity(n);
            let mut fixed_total = 0.0f32;
            let mut auto_count = 0usize;
            for c in &b.children {
                match c.style.width.as_ref() {
                    Some(l) => {
                        let w = ctx.resolve_len(l, c.style.font_size, width);
                        fixed_total += w;
                        widths.push(Some(w));
                    }
                    None => {
                        widths.push(None);
                        auto_count += 1;
                    }
                }
            }
            let auto_w = if auto_count > 0 {
                (width - fixed_total - gaps_total).max(0.0) / auto_count as f32
            } else {
                0.0
            };
            let total: f32 = widths.iter().map(|w| w.unwrap_or(auto_w)).sum::<f32>();
            // what the main axis has left once EVERY child has its width
            let leftover = (width - total - gaps_total).max(0.0);
            let (start_x, spacing) = match b.style.justify_content {
                JustifyContent::Center => (bx + leftover / 2.0, gap),
                JustifyContent::FlexEnd => (bx + leftover, gap),
                JustifyContent::SpaceBetween => {
                    let sp = if n > 1 {
                        gap + leftover / (n - 1) as f32
                    } else {
                        gap
                    };
                    (bx, sp)
                }
                JustifyContent::FlexStart => (bx, gap),
            };
            let mut x_cursor = start_x;
            // tallest margin box: the cross size every item stretches to
            let mut max_h = 0.0f32;
            for (i, child) in b.children.iter_mut().enumerate() {
                let cw = widths[i].unwrap_or(auto_w);
                let mut cy = by;
                // its width is decided: a percentage must not resolve twice
                layout_box(child, cw, explicit_h, Some(cw), x_cursor, &mut cy, ctx);
                max_h = max_h.max(cy - by);
                x_cursor += cw + spacing;
            }
            // cross-stretch (align-items: stretch): fill the tallest margin
            // box less the child's own margins/border/padding; an explicit
            // height is left alone
            for child in &mut b.children {
                if child.style.height.is_some() {
                    continue;
                }
                let extra = child.margin.top
                    + child.margin.bottom
                    + child.border.top
                    + child.border.bottom
                    + child.padding.top
                    + child.padding.bottom;
                child.rect.h = (max_h - extra).max(0.0);
            }
            let inner_h = max_h.max(explicit_h.unwrap_or(0.0));
            b.rect.h = inner_h;
            *y_top += mt
                + b.border.top
                + b.padding.top
                + inner_h
                + b.padding.bottom
                + b.border.bottom
                + mb;
        } else {
            // column: stack with gap, then vertical justify via shift
            let mut inner_y = by;
            for child in &mut b.children {
                layout_box(child, width, explicit_h, None, bx, &mut inner_y, ctx);
                inner_y += gap;
            }
            if n > 0 {
                inner_y -= gap; // no trailing gap
            }
            if n > 1 && b.style.justify_content != JustifyContent::FlexStart {
                let total = inner_y - by;
                let container_h = explicit_h.unwrap_or(total);
                let free = (container_h - total).max(0.0);
                let dy = match b.style.justify_content {
                    JustifyContent::Center => free / 2.0,
                    JustifyContent::FlexEnd => free,
                    _ => 0.0,
                };
                if dy > 0.0 {
                    for child in &mut b.children {
                        shift_box(child, 0.0, dy);
                    }
                    inner_y += dy;
                }
            }
            let inner_h = (inner_y - by).max(explicit_h.unwrap_or(0.0));
            b.rect.h = inner_h;
            *y_top += mt
                + b.border.top
                + b.padding.top
                + inner_h
                + b.padding.bottom
                + b.border.bottom
                + mb;
        }
    } else {
        // flow content: inline segments + block children interleaved in DOM order
        let marker_w = if let Some(m) = &b.marker {
            let spec = ctx.spec_for(&b.style);
            let shaped = ctx.text.shape_word(m, &spec);
            shaped.width + ctx.text.space_width(&spec)
        } else {
            0.0
        };
        let mut children = std::mem::take(&mut b.children);
        let mut inner_y = by;
        let mut all_lines: Vec<LineBox> = Vec::new();
        for item in &b.flow {
            match item {
                Flow::Inline(seg) => {
                    let atoms = &b.inline_segments[*seg];
                    let (mut lines, lines_h) =
                        build_lines(atoms, width - marker_w, bx + marker_w, &b.style, ctx);
                    for line in &mut lines {
                        line.y += inner_y;
                    }
                    inner_y += lines_h;
                    all_lines.extend(lines);
                }
                Flow::Block(ci) => {
                    layout_box(
                        &mut children[*ci],
                        width,
                        explicit_h,
                        None,
                        bx,
                        &mut inner_y,
                        ctx,
                    );
                }
            }
        }
        b.children = children;
        b.all_lines = all_lines;
        let inner_h = (inner_y - by).max(explicit_h.unwrap_or(0.0));
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
    }

    // out-of-flow children: absolute against this box, fixed against viewport
    let (cw, ch, cx, cy) = (b.rect.w, b.rect.h, b.rect.x, b.rect.y);
    for pb in positioned.iter_mut() {
        if pb.style.position == uf_css::Position::Fixed {
            let vw = ctx.viewport.0 * ctx.scale;
            let vh = ctx.viewport.1 * ctx.scale;
            let mut yy = 0.0;
            layout_box(pb, vw, Some(vh), None, 0.0, &mut yy, ctx);
            apply_offsets(pb, 0.0, 0.0, vw, vh, ctx);
            ctx.fixed_boxes
                .push(std::mem::replace(pb, LayoutBox::empty_box()));
        } else {
            let mut yy = cy;
            layout_box(pb, cw, Some(ch), None, cx, &mut yy, ctx);
            apply_offsets(pb, cx, cy, cw, ch, ctx);
            // retain the laid-out box for painting (document-anchored)
            let laid = std::mem::replace(pb, LayoutBox::empty_box());
            b.children.push(laid);
        }
    }
}

/// Register every link and image of a laid-out subtree (its own lines, then
/// its children) at the positions they ended up at.
fn collect_paintables(b: &LayoutBox, ctx: &mut Ctx) {
    for line in &b.all_lines {
        for run in &line.runs {
            match &run.run {
                Run::Text { node_id, .. } => {
                    let rect = Rect {
                        x: run.x,
                        y: line.y,
                        w: run.width,
                        h: line.height,
                    };
                    if let Some(href) = ctx.hrefs.get(node_id) {
                        ctx.links.push(LinkRect {
                            rect,
                            node_id: *node_id,
                            href: href.clone(),
                        });
                    }
                    // alt text stands in for an image of unknown size
                    if let Some(alt) = ctx.alt_images.iter_mut().find(|alt| alt.0 == *node_id) {
                        alt.2 = Some(match alt.2 {
                            Some(extent) => rect_union(extent, rect),
                            None => rect,
                        });
                    }
                }
                Run::Image { src, w, h, .. } => {
                    ctx.images.push(ImageRect {
                        rect: Rect {
                            x: run.x,
                            y: line.y + (line.baseline - h).max(0.0),
                            w: *w,
                            h: *h,
                        },
                        src: src.clone(),
                    });
                }
            }
        }
    }
    for c in &b.children {
        collect_paintables(c, ctx);
    }
}

/// Smallest rect containing both `a` and `b`.
fn rect_union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect {
        x,
        y,
        w: (a.x + a.w).max(b.x + b.w) - x,
        h: (a.y + a.h).max(b.y + b.h) - y,
    }
}

// ---------------------------------------------------------------- line builder

fn build_lines(
    atoms: &[Atom],
    line_width: f32,
    x_start: f32,
    style: &ComputedStyle,
    ctx: &mut Ctx,
) -> (Vec<LineBox>, f32) {
    // author line-height: minimum line-box height (Number × font, or Length)
    let lh_min = match &style.line_height {
        uf_css::LineHeight::Normal => 0.0,
        uf_css::LineHeight::Number(n) => *n * style.font_size * ctx.scale,
        uf_css::LineHeight::Length(l) => ctx.resolve_len(l, style.font_size, line_width),
    };
    // the block's own font: measures a blank line
    let spec = ctx.spec_for(style);
    struct Pending {
        runs: Vec<PositionedRun>,
        cur_x: f32,
        max_h: f32,
        baseline: f32,
    }
    let mut pending = Pending {
        runs: Vec::new(),
        cur_x: 0.0,
        max_h: 0.0,
        baseline: 0.0,
    };
    let mut lines: Vec<LineBox> = Vec::new();
    let mut y = 0.0f32;

    macro_rules! flush {
        () => {{
            if !pending.runs.is_empty() {
                let total_w = pending.cur_x;
                let shift = match style.text_align {
                    TextAlign::Left => 0.0,
                    TextAlign::Center => ((line_width - total_w) / 2.0).max(0.0),
                    TextAlign::Right => (line_width - total_w).max(0.0),
                };
                for r in &mut pending.runs {
                    r.x += shift;
                }
                lines.push(LineBox {
                    y,
                    height: pending.max_h,
                    baseline: pending.baseline,
                    runs: std::mem::take(&mut pending.runs),
                });
                y += pending.max_h;
                pending.cur_x = 0.0;
                pending.max_h = 0.0;
                pending.baseline = 0.0;
            }
        }};
    }

    for atom in atoms {
        match atom {
            Atom::Break => {
                let blank = pending.runs.is_empty();
                flush!();
                if blank {
                    // a break on an empty line leaves a blank line behind
                    // (a<br><br>b, empty lines in <pre>)
                    let empty = ctx.text.shape_word("", &spec);
                    let h = empty.line_height.max(lh_min);
                    lines.push(LineBox {
                        y,
                        height: h,
                        baseline: empty.baseline_y,
                        runs: Vec::new(),
                    });
                    y += h;
                }
            }
            Atom::Space(spec) => {
                // a space at the start of a line (after a break or a wrap)
                // hangs instead of indenting the line
                if !pending.runs.is_empty() {
                    let w = ctx.text.space_width(spec);
                    pending.cur_x += w;
                }
            }
            Atom::Word(shaped, color, underline, node_id) => {
                let fits = pending.cur_x == 0.0 || pending.cur_x + shaped.width <= line_width;
                if !fits {
                    flush!();
                }
                pending.max_h = pending.max_h.max(shaped.line_height).max(lh_min);
                pending.baseline = pending.baseline.max(shaped.baseline_y);
                pending.runs.push(PositionedRun {
                    x: x_start + pending.cur_x,
                    width: shaped.width,
                    run: Run::Text {
                        shaped: shaped.clone(),
                        color: *color,
                        underline: *underline,
                        node_id: *node_id,
                    },
                });
                pending.cur_x += shaped.width;
            }
            Atom::Image { node_id, src, w, h } => {
                let img_h = (*h).max(16.0 * ctx.scale);
                let fits = pending.cur_x == 0.0 || pending.cur_x + *w <= line_width;
                if !fits {
                    flush!();
                }
                pending.max_h = pending.max_h.max(img_h);
                pending.baseline = pending.baseline.max(img_h);
                pending.runs.push(PositionedRun {
                    x: x_start + pending.cur_x,
                    width: *w,
                    run: Run::Image {
                        node_id: *node_id,
                        src: src.clone(),
                        w: *w,
                        h: *h,
                    },
                });
                pending.cur_x += *w;
            }
        }
    }
    flush!();
    (lines, y)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use uf_css::LengthUnit;
    use uf_dom::{append_child, append_text, Node};

    fn make_text() -> TextSystem {
        TextSystem::new()
    }

    fn doc_with(children: &[NodeRef]) -> NodeRef {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for c in children {
            append_child(&body, c.clone());
        }
        doc
    }

    fn p_with_text(s: &str) -> NodeRef {
        let p = Node::element("p");
        append_text(&p, s);
        p
    }

    fn lay(doc: &NodeRef, width: f32, text: &mut TextSystem) -> LayoutResult {
        layout(doc, &[], width, 600.0, 1.0, text, &HashMap::new())
    }

    #[test]
    fn blocks_stack_vertically() {
        let doc = doc_with(&[p_with_text("first"), p_with_text("second")]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let root = r.root.expect("root");
        assert!(r.content_height > 0.0);
        let body = &root.children[0];
        assert_eq!(body.tag, "body");
        assert_eq!(body.children.len(), 2);
        let p0 = &body.children[0];
        let p1 = &body.children[1];
        assert!(p1.rect.y >= p0.rect.y + p0.rect.h - 1.0);
    }

    #[test]
    fn block_fills_width() {
        let doc = doc_with(&[p_with_text("hello world")]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        // content width = 800 - body's 8px margins
        assert_eq!(p.rect.w, 784.0);
        assert_eq!(p.rect.x, 8.0);
    }

    #[test]
    fn body_margin_from_ua_sheet() {
        let doc = doc_with(&[p_with_text("x")]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let html = &r.root.unwrap();
        let body = &html.children[0];
        assert_eq!(body.margin.top, 8.0);
        assert_eq!(body.rect.x, 8.0);
    }

    #[test]
    fn lines_wrap_in_narrow_viewport() {
        let doc = doc_with(&[p_with_text(
            "the quick brown fox jumps over the lazy dog again and again",
        )]);
        let mut text = make_text();
        let r = lay(&doc, 220.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        assert!(
            p.all_lines.len() > 1,
            "expected wrap, got {} lines",
            p.all_lines.len()
        );
        for line in &p.all_lines {
            let total: f32 = line.runs.iter().map(|r| r.width).sum();
            assert!(total <= 220.0 + 60.0, "line too wide: {total}");
        }
    }

    #[test]
    fn text_align_center_shifts() {
        let p = Node::element("p");
        if let NodeKind::Element(e) = &mut p.borrow_mut().kind {
            e.set_attr("style", "text-align: center");
        }
        append_text(&p, "hi");
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = lay(&doc, 400.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        let line = &p.all_lines[0];
        let first_x = line.runs[0].x - p.rect.x;
        assert!(first_x > 50.0, "expected centered, x offset {first_x}");
    }

    #[test]
    fn display_none_prunes_subtree() {
        let hidden = Node::element("div");
        if let NodeKind::Element(e) = &mut hidden.borrow_mut().kind {
            e.set_attr("style", "display: none");
        }
        append_text(&hidden, "invisible");
        let visible = p_with_text("visible");
        let doc = doc_with(&[hidden, visible]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        assert_eq!(body.children.len(), 1, "hidden div must be pruned");
    }

    #[test]
    fn width_percent_and_auto_center() {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", "width: 50%; margin: 0 auto");
        }
        append_text(&d, "centered");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = lay(&doc, 400.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        // body content width = 400 - 16 = 384; 50% = 192; centered in 384
        assert_eq!(d.rect.w, 192.0);
        assert_eq!(d.rect.x, 8.0 + 96.0);
    }

    #[test]
    fn padding_and_border_expand_box() {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr(
                "style",
                "padding: 10px; border: 2px solid black; width: 100px",
            );
        }
        append_text(&d, "x");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        let bb = d.border_box();
        assert_eq!(d.rect.w, 100.0);
        assert_eq!(bb.w, 124.0);
        assert_eq!(bb.h, d.rect.h + 24.0);
    }

    #[test]
    fn br_forces_break() {
        let p = Node::element("p");
        append_text(&p, "line one");
        let br = Node::element("br");
        append_child(&p, br);
        append_text(&p, "line two");
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        assert_eq!(p.all_lines.len(), 2);
    }

    #[test]
    fn pre_preserves_newlines() {
        let pre = Node::element("pre");
        append_text(&pre, "one\ntwo\nthree");
        let doc = doc_with(&[pre]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let pre = &body.children[0];
        assert_eq!(pre.all_lines.len(), 3);
    }

    #[test]
    fn h1_ua_styles_apply() {
        let h1 = Node::element("h1");
        append_text(&h1, "Title");
        let doc = doc_with(&[h1]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let h1 = &body.children[0];
        assert_eq!(h1.style.font_size, 32.0);
        assert_eq!(h1.style.font_weight, 700);
        // em margin from UA sheet resolves: 0.67em * 32px = 21.44
        assert!((h1.margin.top - 0.67 * 32.0).abs() < 0.01);
    }

    #[test]
    fn em_margin_resolves_at_own_font_size() {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", "font-size: 20px; margin-top: 2em");
        }
        append_text(&d, "x");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        assert_eq!(d.margin.top, 40.0);
    }

    #[test]
    fn length_units_resolve() {
        // 50% margin against 800px viewport (minus body margin 8 -> 784 content)
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", "margin-left: 10%");
        }
        append_text(&d, "x");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        // containing width = 800 - 8*2 = 784
        assert_eq!(d.margin.left, 78.4);
        assert_eq!(d.rect.x, 8.0 + 78.4);
        let _ = LengthUnit::Px;
    }

    #[test]
    fn inline_elements_flow_in_line() {
        let p = Node::element("p");
        append_text(&p, "plain ");
        let b = Node::element("b");
        append_text(&b, "bold");
        append_child(&p, b);
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        assert!(!p.all_lines.is_empty());
        let line = &p.all_lines[0];
        assert!(line.runs.len() >= 2, "expected words from both spans");
    }

    #[test]
    fn list_item_marker() {
        let ul = Node::element("ul");
        let li = Node::element("li");
        append_text(&li, "item");
        append_child(&ul, li);
        let doc = doc_with(&[ul]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let ul = &body.children[0];
        let li = &ul.children[0];
        assert_eq!(li.marker.as_deref(), Some("\u{2022}"));
    }

    #[test]
    fn ol_numbering() {
        let ol = Node::element("ol");
        for _ in 0..3 {
            let li = Node::element("li");
            append_text(&li, "x");
            append_child(&ol, li);
        }
        let doc = doc_with(&[ol]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let ol = &body.children[0];
        assert_eq!(ol.children[0].marker.as_deref(), Some("1."));
        assert_eq!(ol.children[2].marker.as_deref(), Some("3."));
    }

    #[test]
    fn links_collected_with_hrefs() {
        let p = Node::element("p");
        append_text(&p, "go to ");
        let a = Node::element("a");
        if let NodeKind::Element(e) = &mut a.borrow_mut().kind {
            e.set_attr("href", "https://example.com");
        }
        append_text(&a, "example");
        append_child(&p, a);
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        assert_eq!(r.links.len(), 1, "one link rect expected");
        assert_eq!(r.links[0].href, "https://example.com");
        assert!(r.links[0].rect.w > 0.0);
    }

    #[test]
    fn nested_blocks_and_mixed_content() {
        // <div>text<p>para</p>more</div>
        let d = Node::element("div");
        append_text(&d, "before");
        let p = p_with_text("para");
        append_child(&d, p);
        append_text(&d, "after");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        assert_eq!(d.children.len(), 1, "p is the sole block child");
        // "before" + "after" words live in d's own inline flow
        assert!(!d.all_lines.is_empty());
        assert!(!d.children[0].all_lines.is_empty());
    }

    #[test]
    fn scale_factor_applies() {
        let doc = doc_with(&[p_with_text("hello world hello world hello world")]);
        let mut text = make_text();
        let r = layout(&doc, &[], 1600.0, 900.0, 2.0, &mut text, &HashMap::new());
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        let word_w = p.all_lines[0].runs[0].width;
        assert!(word_w > 15.0, "scaled word width {word_w}");
    }

    #[test]
    fn percentages_and_rem_scale_once() {
        // at 2x the 8px body margins are 16 device px, so the body is 768 wide
        let d = element(
            "div",
            &[("style", "width: 50%; margin-top: 2rem; padding-left: 10%")],
        );
        append_text(&d, "x");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 2.0, &mut text, &HashMap::new());
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        assert_eq!(body.rect.w, 768.0);
        assert_eq!(d.rect.w, 384.0, "50% of the body's width");
        assert!(
            (d.padding.left - 76.8).abs() < 0.01,
            "10% of the body's width: {}",
            d.padding.left
        );
        assert_eq!(d.margin.top, 64.0, "2rem = 2 x 16 CSS px, at 2x");
    }

    /// Element with attributes set (`[("src", "a.png"), ..]`).
    fn element(tag: &str, attrs: &[(&str, &str)]) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            for (k, v) in attrs {
                e.set_attr(k, v);
            }
        }
        n
    }

    /// `<p>` of `text`, a `<br>`, then `after` (`a<br>b` when `after` is "").
    fn p_with_break(text: &str, after: &str) -> NodeRef {
        let p = p_with_text(text);
        append_child(&p, Node::element("br"));
        append_text(&p, after);
        p
    }

    // every run of a box's lines ends at or before the box's right edge
    fn assert_no_overflow(b: &LayoutBox, what: &str) {
        let right = b.rect.x + b.rect.w;
        for line in &b.all_lines {
            for run in &line.runs {
                assert!(
                    run.x + run.width <= right + 0.5,
                    "{what}: run ends at {} past the right edge {right}",
                    run.x + run.width
                );
            }
        }
    }

    // Color of a text run (so a failing assertion prints the color only)
    fn text_color(run: &PositionedRun) -> Color {
        match &run.run {
            Run::Text { color, .. } => *color,
            Run::Image { .. } => panic!("expected a text run, got an image"),
        }
    }

    // True if `run` is an image of exactly `w` x `h` device px
    fn is_image(run: &PositionedRun, w: f32, h: f32) -> bool {
        matches!(&run.run, Run::Image { w: rw, h: rh, .. } if *rw == w && *rh == h)
    }

    #[test]
    fn author_sheet_reaches_inline_elements() {
        // <p>plain <span>REDX</span></p>, span { color: red; font-size: 24px }
        let sheet = Stylesheet::parse("span { color: rgb(255, 0, 0); font-size: 24px; }");
        let p = p_with_text("plain ");
        let span = Node::element("span");
        append_text(&span, "REDX");
        append_child(&p, span);
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = layout(
            &doc,
            &[&sheet],
            800.0,
            600.0,
            1.0,
            &mut text,
            &HashMap::new(),
        );
        let p = &r.root.unwrap().children[0].children[0];
        let line = &p.all_lines[0];
        assert_eq!(line.runs.len(), 2, "plain + REDX");
        assert_eq!(text_color(&line.runs[0]), Color::BLACK);
        assert_eq!(
            text_color(&line.runs[1]),
            Color::rgb(255, 0, 0),
            "the span must take the author sheet's color"
        );
        // ... and its 24px font, i.e. wider than the inherited 16px
        let spec16 = FontSpec {
            size_px: 16.0,
            weight: 400,
            italic: false,
            family: uf_text::FamilyKind::Sans,
        };
        let at_16px = text.shape_word("REDX", &spec16).width;
        assert!(
            line.runs[1].width > at_16px * 1.2,
            "span word width {} vs {} at 16px",
            line.runs[1].width,
            at_16px
        );
    }

    #[test]
    fn styles_are_cascaded_once_per_node() {
        // <div><p>a <span>b</span></p><p>c</p></div>: html, body, div, p,
        // span, p — six elements, six cascades
        let span = Node::element("span");
        append_text(&span, "b");
        let first = p_with_text("a ");
        append_child(&first, span);
        let d = Node::element("div");
        append_child(&d, first);
        append_child(&d, p_with_text("c"));
        let doc = doc_with(&[d]);
        let mut text = make_text();
        STYLE_COMPUTES.with(|n| n.set(0));
        let r = lay(&doc, 800.0, &mut text);
        assert_eq!(
            STYLE_COMPUTES.with(|n| n.get()),
            6,
            "every element is cascaded exactly once per layout"
        );
        // the cached styles still build the full tree
        let d = &r.root.unwrap().children[0].children[0];
        assert_eq!(d.children.len(), 2);
        assert_eq!(d.children[0].all_lines[0].runs.len(), 2);
    }

    #[test]
    fn consecutive_breaks_leave_a_blank_line() {
        // <p>a<br><br>b</p>
        let p = p_with_break("a", "");
        append_child(&p, Node::element("br"));
        append_text(&p, "b");
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let p = &r.root.unwrap().children[0].children[0];
        assert_eq!(p.all_lines.len(), 3, "a, a blank line, b");
        assert!(p.all_lines[1].runs.is_empty(), "the middle line is blank");
        let h = p.all_lines[0].height;
        assert!(
            (p.all_lines[1].height - h).abs() < 0.01,
            "the blank line is one natural line high: {} vs {h}",
            p.all_lines[1].height
        );
        assert!((p.all_lines[2].y - p.all_lines[0].y - 2.0 * h).abs() < 0.01);
        assert_eq!(p.all_lines[2].runs.len(), 1);
    }

    #[test]
    fn leading_space_does_not_indent_line() {
        // <p>a<br> b</p>: the space after the break starts a line and hangs
        let doc = doc_with(&[p_with_break("a", " b")]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let p = &r.root.unwrap().children[0].children[0];
        assert_eq!(p.all_lines.len(), 2);
        assert_eq!(p.all_lines[1].runs.len(), 1);
        assert_eq!(p.all_lines[0].runs[0].x, p.rect.x);
        assert_eq!(
            p.all_lines[1].runs[0].x, p.rect.x,
            "no indent after the break"
        );
    }

    #[test]
    fn cjk_text_wraps_between_characters() {
        let paragraph = "这是一段很长的中文文本用来测试排版引擎能否在汉字之间自动换行而不是把整段文字溢出到容器外面".repeat(2);
        let doc = doc_with(&[p_with_text(&paragraph)]);
        let mut text = make_text();
        let r = lay(&doc, 300.0, &mut text);
        let p = &r.root.unwrap().children[0].children[0];
        assert!(
            p.all_lines.len() > 1,
            "a CJK paragraph must wrap, got {} line(s)",
            p.all_lines.len()
        );
        assert_no_overflow(p, "cjk");
    }

    #[test]
    fn long_url_wraps_after_punctuation() {
        let url = "https://example.com/a/very/long/path/that-keeps_going.and?query=one&other=two";
        let doc = doc_with(&[p_with_text(url)]);
        let mut text = make_text();
        let r = lay(&doc, 220.0, &mut text);
        let p = &r.root.unwrap().children[0].children[0];
        assert!(
            p.all_lines.len() > 1,
            "a long URL must wrap, got {} line(s)",
            p.all_lines.len()
        );
        assert_no_overflow(p, "url");
    }

    #[test]
    fn break_token_pieces() {
        fn pieces(token: &str) -> Vec<&str> {
            let mut out = Vec::new();
            break_token(token, &mut |piece| out.push(piece));
            out
        }
        // short tokens stay whole
        assert_eq!(pieces("word"), ["word"]);
        assert_eq!(pieces("short/path"), ["short/path"]);
        // every CJK character stands alone, latin runs stay together
        assert_eq!(pieces("abc中文def"), ["abc", "中", "文", "def"]);
        assert_eq!(pieces("日本語"), ["日", "本", "語"]);
        // long tokens break after URL / identifier punctuation
        assert_eq!(
            pieces("https://example.com/a/b/c"),
            ["https:/", "/", "example.", "com/", "a/", "b/", "c"]
        );
        // whatever the rule, no character is lost or repeated
        for token in [
            "abc中文def",
            "https://example.com/a/b/c",
            "x".repeat(40).as_str(),
        ] {
            assert_eq!(pieces(token).concat(), token);
        }
    }

    #[test]
    fn image_without_known_size_shows_alt_text() {
        // <p><img src="missing.png" alt="ALT TEXT"></p>
        let img = element("img", &[("src", "missing.png"), ("alt", "ALT TEXT")]);
        let p = Node::element("p");
        append_child(&p, img);
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text);
        let p = &r.root.unwrap().children[0].children[0];
        let line = &p.all_lines[0];
        assert_eq!(line.runs.len(), 2, "ALT TEXT is two words");
        for run in &line.runs {
            assert!(
                matches!(run.run, Run::Text { .. }),
                "the alt text must be text runs"
            );
            assert!(run.width > 0.0, "the alt text must be visible");
        }
        // ... and the image is still reported, so the shell loads it
        assert!(r.images.iter().any(|i| i.src == "missing.png"));
    }

    #[test]
    fn image_with_a_size_stays_an_image() {
        // intrinsic size known: intrinsic size
        let mut dims = HashMap::new();
        dims.insert("pic.png".to_string(), (32, 16));
        let p = Node::element("p");
        append_child(&p, element("img", &[("src", "pic.png"), ("alt", "pic")]));
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &dims);
        let p = &r.root.unwrap().children[0].children[0];
        assert!(
            is_image(&p.all_lines[0].runs[0], 32.0, 16.0),
            "an image of known intrinsic size keeps that size"
        );

        // size unknown but a width/height attribute: the placeholder as before
        let p = Node::element("p");
        append_child(
            &p,
            element(
                "img",
                &[
                    ("src", "missing.png"),
                    ("width", "64"),
                    ("height", "32"),
                    ("alt", "ALT"),
                ],
            ),
        );
        let doc = doc_with(&[p]);
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let p = &r.root.unwrap().children[0].children[0];
        assert!(
            is_image(&p.all_lines[0].runs[0], 64.0, 32.0),
            "width/height attributes give the image its size"
        );
    }
}

/// Translate a laid-out subtree vertically by `dy` (used by column justify).
fn shift_box(b: &mut LayoutBox, dx: f32, dy: f32) {
    b.rect.x += dx;
    b.rect.y += dy;
    for line in &mut b.all_lines {
        line.y += dy;
        for r in &mut line.runs {
            r.x += dx;
        }
    }
    for c in &mut b.children {
        shift_box(c, dx, dy);
    }
}

// Apply absolute/fixed offset properties, shifting the laid-out subtree.
fn apply_offsets(child: &mut LayoutBox, cx: f32, cy: f32, cw: f32, ch: f32, ctx: &Ctx) {
    let off = &child.style.offsets;
    let f = child.style.font_size;
    // left/right percentages resolve against the containing block's width,
    // top/bottom against its height
    let res = |l: &Length| ctx.resolve_len(l, f, cw);
    let res_v = |l: &Length| ctx.resolve_v(l, f, cw, Some(ch)).unwrap_or(0.0);
    let bb = child.border_box();
    let mut dx = 0.0;
    let mut dy = 0.0;
    if let Some(l) = &off.left {
        dx = cx + res(l) - bb.x;
    } else if let Some(r) = &off.right {
        dx = cx + cw - bb.w - res(r) - bb.x;
    }
    if let Some(t) = &off.top {
        dy = cy + res_v(t) - bb.y;
    } else if let Some(bt) = &off.bottom {
        dy = cy + ch - bb.h - res_v(bt) - bb.y;
    }
    if dx != 0.0 || dy != 0.0 {
        shift_box(child, dx, dy);
    }
}

#[cfg(test)]
mod flex_tests {
    use super::*;
    use uf_dom::{append_child, append_text, Node};

    fn div(style: &str, text: &str) -> NodeRef {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", style);
        }
        append_text(&d, text);
        d
    }

    fn lay_raw(doc_children: &[NodeRef], width: f32) -> LayoutResult {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for c in doc_children {
            append_child(&body, c.clone());
        }
        let mut text = TextSystem::new();
        layout(&doc, &[], width, 600.0, 1.0, &mut text, &HashMap::new())
    }

    fn lay(children: &[NodeRef], width: f32) -> LayoutResult {
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr("style", "display: flex; width: 100%");
        }
        for c in children {
            append_child(&flex, c.clone());
        }
        lay_raw(&[flex], width)
    }

    fn flex_children(r: &LayoutResult) -> &[LayoutBox] {
        let html = r.root.as_ref().unwrap();
        let body = &html.children[0];
        &body.children[0].children
    }

    #[test]
    fn flex_row_places_children_side_by_side() {
        let a = div("width: 100px; height: 30px", "a");
        let b = div("width: 120px; height: 30px", "b");
        let r = lay(&[a, b], 400.0);
        let kids = flex_children(&r);
        assert_eq!(kids.len(), 2);
        assert_eq!(kids[0].rect.x, 8.0); // body margin
        assert!((kids[1].rect.x - (kids[0].rect.x + 100.0)).abs() < 0.01);
    }

    #[test]
    fn flex_gap_separates_children() {
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr("style", "display: flex; width: 100%; gap: 20px");
        }
        append_child(&flex, div("width: 100px", "a"));
        append_child(&flex, div("width: 100px", "b"));
        let r = lay_raw(&[flex], 400.0);
        let kids = flex_children(&r);
        assert!((kids[1].rect.x - kids[0].rect.x - kids[0].rect.w - 20.0).abs() < 0.01);
    }

    #[test]
    fn flex_auto_children_share_free_space() {
        let r = lay(&[div("", "a"), div("", "b"), div("", "c")], 400.0);
        let kids = flex_children(&r);
        // body content 784 -> each child 784/3
        let w = kids[0].rect.w;
        assert!((w - 384.0 / 3.0).abs() < 0.5, "auto width {w}");
        assert!((kids[1].rect.x - kids[0].rect.x - w).abs() < 0.5);
    }

    #[test]
    fn flex_justify_center() {
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr(
                "style",
                "display: flex; width: 100%; justify-content: center",
            );
        }
        append_child(&flex, div("width: 100px", "x"));
        let r = lay_raw(&[flex], 400.0);
        let kids = flex_children(&r);
        // centered in 384: x = 8 + (384-100)/2
        assert!(
            (kids[0].rect.x - (8.0 + (384.0 - 100.0) / 2.0)).abs() < 0.01,
            "center x={}",
            kids[0].rect.x
        );
    }

    #[test]
    fn flex_space_between_pushes_last_to_edge() {
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr(
                "style",
                "display: flex; width: 100%; justify-content: space-between",
            );
        }
        append_child(&flex, div("width: 100px", "l"));
        append_child(&flex, div("width: 100px", "r"));
        let r = lay_raw(&[flex], 400.0);
        let kids = flex_children(&r);
        let right_edge = kids[1].rect.x + kids[1].rect.w;
        assert!((right_edge - (8.0 + 384.0)).abs() < 0.01);
    }

    #[test]
    fn flex_column_stacks_with_gap() {
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr(
                "style",
                "display: flex; flex-direction: column; width: 100%; gap: 10px",
            );
        }
        append_child(&flex, div("height: 40px", "a"));
        append_child(&flex, div("height: 40px", "b"));
        let doc = Node::new(NodeKind::Document);
        let body = Node::element("body");
        let html = Node::element("html");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        append_child(&body, flex);
        let mut text = TextSystem::new();
        let r = layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new());
        let html_box = r.root.as_ref().unwrap();
        let body = &html_box.children[0];
        let flex = &body.children[0];
        let kids = &flex.children;
        assert!(kids[1].rect.y >= kids[0].rect.y + kids[0].rect.h + 9.0);
    }

    #[test]
    fn css_flex_properties_parse() {
        let sheet = uf_css::Stylesheet::parse(
            "div { display: flex; flex-direction: column; justify-content: center; gap: 8px; }",
        );
        let doc = Node::new(NodeKind::Document);
        let el = Node::element("div");
        append_child(&doc, el.clone());
        let style = uf_css::compute_styles(&el, uf_css::ua_stylesheet(), &[&sheet], None, 800.0);
        assert_eq!(style.display, Display::Flex);
        assert_eq!(style.flex_direction, FlexDirection::Column);
        assert_eq!(style.justify_content, JustifyContent::Center);
        assert_eq!(style.gap, Some(Length(8.0, uf_css::LengthUnit::Px)));
    }

    #[test]
    fn flex_text_becomes_an_anonymous_item() {
        // <div style="display:flex">Hello <b>bold</b> tail</div>
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr("style", "display: flex; width: 100%; color: rgb(0, 128, 0)");
        }
        append_text(&flex, "Hello ");
        let b = Node::element("b");
        append_text(&b, "bold");
        append_child(&flex, b);
        append_text(&flex, " tail");
        let flex_id = flex.borrow().id;
        let r = lay_raw(&[flex], 400.0);
        let kids = flex_children(&r);
        assert_eq!(kids.len(), 3, "text, <b>, text");
        let (hello, bold, tail) = (&kids[0], &kids[1], &kids[2]);
        assert_eq!(hello.tag, "__anon");
        assert_eq!(tail.tag, "__anon");
        assert_eq!(bold.tag, "b");
        assert_eq!(
            hello.node_id, flex_id,
            "box hit-testing resolves to the container"
        );
        assert_eq!(hello.style.display, Display::Block);
        // inherited (text) properties come from the container ...
        assert_eq!(hello.style.color, Color::rgb(0, 128, 0));
        // ... its box properties do not
        assert!(
            hello.style.width.is_none(),
            "container width leaked into the item"
        );
        assert_eq!(hello.padding.top, 0.0);
        // and its words are laid out
        for anon in [hello, tail] {
            assert_eq!(anon.all_lines.len(), 1);
            assert_eq!(anon.all_lines[0].runs.len(), 1);
            assert!(anon.all_lines[0].runs[0].width > 0.0);
        }
        // in DOM order, side by side
        assert!(bold.rect.x >= hello.rect.x + hello.rect.w - 0.01);
        assert!(tail.rect.x >= bold.rect.x + bold.rect.w - 0.01);
    }

    #[test]
    fn flex_space_between_with_auto_width_children() {
        // [fixed 100px][auto][fixed 100px]: the auto child already took all
        // the free space, so none is left to distribute between the items
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr(
                "style",
                "display: flex; width: 100%; justify-content: space-between",
            );
        }
        append_child(&flex, div("width: 100px; height: 30px", "l"));
        append_child(&flex, div("height: 30px", "m"));
        append_child(&flex, div("width: 100px; height: 30px", "r"));
        let r = lay_raw(&[flex], 400.0);
        let kids = flex_children(&r);
        let (left, mid, right) = (&kids[0], &kids[1], &kids[2]);
        assert!(
            (mid.rect.w - 184.0).abs() < 0.01,
            "auto width {}",
            mid.rect.w
        );
        assert!(
            (mid.rect.x - (left.rect.x + 100.0)).abs() < 0.01,
            "the auto child must follow the fixed one: {} vs {}",
            mid.rect.x,
            left.rect.x + 100.0
        );
        assert!((right.rect.x - (mid.rect.x + mid.rect.w)).abs() < 0.01);
        assert!(
            (right.rect.x + right.rect.w - (left.rect.x + 384.0)).abs() < 0.01,
            "the last child must end at the container edge: {}",
            right.rect.x + right.rect.w
        );
    }

    #[test]
    fn flex_space_between_keeps_its_gap() {
        // [100px][100px] in 384 with a 20px gap: 164 left over -> 184 between,
        // and the last child still ends at the container edge
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr(
                "style",
                "display: flex; width: 100%; justify-content: space-between; gap: 20px",
            );
        }
        append_child(&flex, div("width: 100px", "l"));
        append_child(&flex, div("width: 100px", "r"));
        let r = lay_raw(&[flex], 400.0);
        let kids = flex_children(&r);
        assert!((kids[1].rect.x - (kids[0].rect.x + 100.0 + 184.0)).abs() < 0.01);
        assert!((kids[1].rect.x + kids[1].rect.w - (kids[0].rect.x + 384.0)).abs() < 0.01);
    }

    #[test]
    fn flex_stretch_excludes_the_child_extra() {
        // the padded + bordered child sets the row height; the plain one is
        // stretched to the same BORDER-box height, not the same content height
        let padded = div("width: 100px; padding: 10px; border: 2px solid black", "p");
        let plain = div("width: 100px", "x");
        // no content, so its height is exactly the explicit one
        let explicit = div("width: 100px; height: 10px", "");
        let r = lay(&[padded, plain, explicit], 600.0);
        let kids = flex_children(&r);
        let (padded, plain, explicit) = (&kids[0], &kids[1], &kids[2]);
        let natural = padded.all_lines[0].height;
        assert!(
            (padded.rect.h - natural).abs() < 0.01,
            "the padded child keeps its own content height: {} vs {natural}",
            padded.rect.h
        );
        assert!(
            (plain.rect.h - padded.border_box().h).abs() < 0.01,
            "stretched to the padded child's border box: {} vs {}",
            plain.rect.h,
            padded.border_box().h
        );
        assert_eq!(
            explicit.rect.h, 10.0,
            "an item with an explicit height is not stretched"
        );
    }

    #[test]
    fn empty_flex_column_takes_no_space() {
        // no items: the gap must not turn into a negative height
        let r = lay_raw(
            &[
                div("display: flex; flex-direction: column; gap: 10px", ""),
                div("", "after"),
            ],
            400.0,
        );
        let body = &r.root.as_ref().unwrap().children[0];
        let (flex, after) = (&body.children[0], &body.children[1]);
        assert_eq!(flex.rect.h, 0.0);
        assert!(
            (after.rect.y - flex.rect.y).abs() < 0.01,
            "the next box moves up by the gap"
        );
    }

    fn img(src: &str, alt: &str) -> NodeRef {
        let n = Node::element("img");
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            e.set_attr("src", src);
            e.set_attr("alt", alt);
        }
        n
    }

    #[test]
    fn flex_item_percent_width_resolves_once() {
        // [width: 50%][width: 100px] in a 784px row: half the row, then the next
        let r = lay(
            &[
                div("width: 50%; height: 10px", ""),
                div("width: 100px; height: 10px", ""),
            ],
            800.0,
        );
        let kids = flex_children(&r);
        assert_eq!(
            kids[0].rect.w, 392.0,
            "50% of the row, not 50% of that again"
        );
        assert!((kids[1].rect.x - (kids[0].rect.x + 392.0)).abs() < 0.01);
    }

    #[test]
    fn image_in_flex_becomes_an_item() {
        // <div style="display:flex"><img src="missing.png" alt="ALT TEXT"></div>:
        // an image has no box of its own, so it gets an anonymous item —
        // which shows its alt text and reports it for loading
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr("style", "display: flex; width: 100%");
        }
        append_child(&flex, img("missing.png", "ALT TEXT"));
        let r = lay_raw(&[flex], 400.0);
        let kids = flex_children(&r);
        assert_eq!(kids.len(), 1, "the image is an item, not an empty box");
        assert_eq!(kids[0].tag, "__anon");
        let runs = &kids[0].all_lines[0].runs;
        assert_eq!(runs.len(), 2, "ALT TEXT is two words");
        assert!(runs
            .iter()
            .all(|r| matches!(r.run, Run::Text { .. }) && r.width > 0.0));
        assert!(r.images.iter().any(|i| i.src == "missing.png"));

        // once its size is known, the item holds the image itself
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr("style", "display: flex; width: 100%");
        }
        append_child(&flex, img("pic.png", "pic"));
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        append_child(&body, flex);
        let mut dims = HashMap::new();
        dims.insert("pic.png".to_string(), (32, 16));
        let mut text = TextSystem::new();
        let r = layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &dims);
        let item = &flex_children(&r)[0];
        assert_eq!(item.tag, "__anon");
        assert!(
            matches!(
                &item.all_lines[0].runs[0].run,
                Run::Image {
                    w: 32.0,
                    h: 16.0,
                    ..
                }
            ),
            "expected the 32x16 image inside its item"
        );
        assert!(
            item.rect.h >= 16.0,
            "the item is at least as tall as the image"
        );
    }
}

#[cfg(test)]
mod iter1_tests {
    use super::*;
    use uf_dom::{append_child, append_text, Node};

    fn make_text() -> TextSystem {
        TextSystem::new()
    }

    fn doc_with(children: &[NodeRef]) -> NodeRef {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for c in children {
            append_child(&body, c.clone());
        }
        doc
    }

    fn lay(doc: &NodeRef, w: f32, h: f32, text: &mut TextSystem) -> LayoutResult {
        layout(doc, &[], w, h, 1.0, text, &HashMap::new())
    }

    #[test]
    fn max_width_clamps_auto_width() {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", "max-width: 300px");
        }
        append_text(&d, "auto width child");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, 600.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        assert_eq!(d.rect.w, 300.0);
    }

    #[test]
    fn max_width_with_auto_margins_centers() {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", "max-width: 300px; margin: 0 auto");
        }
        append_text(&d, "centered");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, 600.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        assert_eq!(d.rect.w, 300.0);
        // centered in 784 body content: x = 8 + (784-300)/2
        assert!((d.rect.x - (8.0 + 242.0)).abs() < 0.01);
    }

    #[test]
    fn vh_padding_resolves_against_viewport() {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", "padding-top: 25vh");
        }
        append_text(&d, "x");
        let doc = doc_with(&[d]);
        let mut text = make_text();
        // 25% of 600 = 150
        let r = lay(&doc, 800.0, 600.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let d = &body.children[0];
        assert_eq!(d.padding.top, 150.0);
    }

    #[test]
    fn line_height_number_grows_lines() {
        let p = Node::element("p");
        if let NodeKind::Element(e) = &mut p.borrow_mut().kind {
            e.set_attr("style", "line-height: 2");
        }
        append_text(&p, "one two three");
        let doc = doc_with(&[p]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, 600.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        assert!(
            matches!(p.style.line_height, uf_css::LineHeight::Number(n) if (n - 2.0).abs() < 0.01),
            "computed lh = {:?}",
            p.style.line_height
        );
        // 2 * 16px = 32px line boxes
        assert!(
            p.all_lines[0].height >= 31.0,
            "line height {}",
            p.all_lines[0].height
        );
    }

    #[test]
    fn ol_start_attr_numbers_markers() {
        let ol = Node::element("ol");
        if let NodeKind::Element(e) = &mut ol.borrow_mut().kind {
            e.set_attr("start", "5");
        }
        for _ in 0..2 {
            let li = Node::element("li");
            append_text(&li, "x");
            append_child(&ol, li);
        }
        let doc = doc_with(&[ol]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, 600.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let ol = &body.children[0];
        assert_eq!(ol.children[0].marker.as_deref(), Some("5."));
        assert_eq!(ol.children[1].marker.as_deref(), Some("6."));
    }

    #[test]
    fn table_rows_lay_out_side_by_side() {
        // UA sheet maps tr -> flex, td -> block cell
        let table = Node::element("table");
        let tr = Node::element("tr");
        let td1 = Node::element("td");
        append_text(&td1, "left");
        let td2 = Node::element("td");
        append_text(&td2, "right");
        append_child(&tr, td1);
        append_child(&tr, td2);
        append_child(&table, tr);
        let doc = doc_with(&[table]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, 600.0, &mut text);
        let body = &r.root.unwrap().children[0];
        let table = &body.children[0];
        let tr = &table.children[0];
        let tds = &tr.children;
        assert_eq!(tds.len(), 2);
        assert_eq!(tds[0].rect.y, tds[1].rect.y, "cells share a row");
        assert!(tds[1].rect.x > tds[0].rect.x, "cells advance horizontally");
    }

    #[test]
    fn text_transform_uppercase_styles_parse() {
        let sheet = uf_css::Stylesheet::parse("h1 { text-transform: uppercase; max-width: 50em; }");
        let doc = Node::new(NodeKind::Document);
        let el = Node::element("h1");
        append_child(&doc, el.clone());
        let s = uf_css::compute_styles(&el, uf_css::ua_stylesheet(), &[&sheet], None, 800.0);
        assert_eq!(s.text_transform, uf_css::TextTransform::Uppercase);
        assert!(s.max_width.is_some());
    }
}

#[cfg(test)]
mod position_tests {
    use super::*;
    use uf_dom::{append_child, append_text, Node};

    fn make_text() -> TextSystem {
        TextSystem::new()
    }

    fn doc_with(children: &[NodeRef]) -> NodeRef {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for c in children {
            append_child(&body, c.clone());
        }
        doc
    }

    fn styled_div(style: &str, text: &str) -> NodeRef {
        let d = Node::element("div");
        if let NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr("style", style);
        }
        append_text(&d, text);
        d
    }

    fn plain_div() -> NodeRef {
        let d = Node::element("div");
        append_text(&d, "flow");
        d
    }

    #[test]
    fn absolute_offsets_position_and_skip_flow() {
        let abs = styled_div(
            "position: absolute; top: 40px; left: 100px; width: 50px; height: 20px",
            "abs",
        );
        let flow = plain_div();
        let doc = doc_with(&[abs, flow]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let body = &r.root.unwrap().children[0];
        let kids = &body.children;
        assert_eq!(kids.len(), 2);
        // laid absolute box is appended after in-flow children
        let abs_box = &kids[1];
        assert_eq!(abs_box.rect.x, 100.0 + 8.0); // body margin offset
        assert_eq!(abs_box.rect.y, 40.0 + 8.0);
        // flow sibling is NOT pushed down by the absolute box
        assert_eq!(kids[0].rect.y, 8.0);
    }

    #[test]
    fn fixed_boxes_collected_viewport_anchored() {
        let bar = styled_div(
            "position: fixed; top: 0; left: 0; width: 100%; height: 30px",
            "bar",
        );
        let doc = doc_with(&[bar, plain_div()]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        assert_eq!(r.fixed.len(), 1, "fixed box moved out of flow");
        let fb = &r.fixed[0];
        assert_eq!(fb.rect.y, 0.0, "viewport-anchored");
        assert_eq!(fb.rect.x, 0.0);
        assert_eq!(fb.rect.w, 800.0);
        // not painted inside the scrolling tree
        let body = &r.root.unwrap().children[0];
        assert_eq!(body.children.len(), 1, "only the flow sibling remains");
    }

    #[test]
    fn relative_offsets_shift_box() {
        let rel = styled_div("position: relative; top: 15px; left: 25px", "rel");
        let plain = plain_div();
        let doc = doc_with(&[rel, plain]);
        let mut text = make_text();
        let _r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let body = &r.root.unwrap().children[0];
        let kids = &body.children;
        assert_eq!(kids[0].rect.x, 8.0 + 25.0);
        assert_eq!(kids[0].rect.y, 8.0 + 15.0);
        // in-flow: the sibling still stacks right below the ORIGINAL slot
        assert_eq!(kids[1].rect.y, kids[0].rect.y - 15.0 + kids[0].rect.h);
    }

    #[test]
    fn absolute_bottom_right_align() {
        let abs = styled_div(
            "position: absolute; bottom: 10px; right: 10px; width: 60px; height: 20px",
            "corner",
        );
        let doc = doc_with(&[abs]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let body = &r.root.unwrap().children[0];
        let abs_box = &body.children[0];
        // body content spans x 8..792, y 8..8+h; container height = 20
        assert!((abs_box.rect.x + abs_box.rect.w - (792.0 - 10.0)).abs() < 0.01);
    }

    #[test]
    fn links_in_absolute_boxes_follow_the_shift() {
        // <div style="position: relative; width: 200px; height: 100px">
        //   <div style="position: absolute; top: 40px; left: 100px; width: 60px">
        //     <a href="https://abs.example/">abslink</a></div></div>
        let a = Node::element("a");
        if let NodeKind::Element(e) = &mut a.borrow_mut().kind {
            e.set_attr("href", "https://abs.example/");
        }
        append_text(&a, "abslink");
        let abs = styled_div(
            "position: absolute; top: 40px; left: 100px; width: 60px",
            "",
        );
        append_child(&abs, a);
        let outer = styled_div("position: relative; width: 200px; height: 100px", "");
        append_child(&outer, abs);
        let doc = doc_with(&[outer]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let body = &r.root.unwrap().children[0];
        let abs = body.children[0].children.last().unwrap();
        // the absolute box sits at its offsets (body margin 8px) ...
        assert!((abs.rect.x - 108.0).abs() < 0.01, "x {}", abs.rect.x);
        assert!((abs.rect.y - 48.0).abs() < 0.01, "y {}", abs.rect.y);
        // ... and so must its link
        assert_eq!(r.links.len(), 1, "one link rect expected");
        assert_eq!(r.links[0].href, "https://abs.example/");
        assert!(
            (r.links[0].rect.x - abs.rect.x).abs() < 0.01,
            "link x {}",
            r.links[0].rect.x
        );
        assert!(
            (r.links[0].rect.y - abs.rect.y).abs() < 0.01,
            "link y {}",
            r.links[0].rect.y
        );
    }

    #[test]
    fn links_in_fixed_boxes_are_collected() {
        let bar = styled_div(
            "position: fixed; top: 0; left: 0; width: 100%; height: 30px",
            "bar ",
        );
        let a = Node::element("a");
        if let NodeKind::Element(e) = &mut a.borrow_mut().kind {
            e.set_attr("href", "https://fixed.example/");
        }
        append_text(&a, "flink");
        append_child(&bar, a);
        let doc = doc_with(&[bar, plain_div()]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        assert_eq!(r.fixed.len(), 1);
        let link = r
            .links
            .iter()
            .find(|l| l.href == "https://fixed.example/")
            .expect("the link inside the fixed box");
        // viewport coordinates: the fixed line starts at y = 0, after "bar "
        assert!((link.rect.y - 0.0).abs() < 0.01, "y {}", link.rect.y);
        assert!(link.rect.x > 0.0);
    }

    #[test]
    fn percent_height_resolves_against_containing_height() {
        // <div style="height: 400px"><div style="height: 50%"><div style="height: 50%">x
        // -> 200 -> 100: a chain of explicit heights
        let inner = styled_div("height: 50%", "x");
        let middle = styled_div("height: 50%", "");
        append_child(&middle, inner);
        let outer = styled_div("height: 400px", "");
        append_child(&outer, middle);
        let doc = doc_with(&[outer]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let outer = &r.root.unwrap().children[0].children[0];
        let middle = &outer.children[0];
        let inner = &middle.children[0];
        assert_eq!(outer.rect.h, 400.0);
        assert_eq!(
            middle.rect.h, 200.0,
            "50% of the 400px parent, not of its width"
        );
        assert_eq!(inner.rect.h, 100.0, "50% of the 200px parent");
    }

    #[test]
    fn percent_height_is_auto_below_an_auto_height() {
        // <div><div style="height: 50%">x</div></div>: the parent's height
        // depends on its content, so the percentage behaves as `auto`
        let inner = styled_div("height: 50%", "x");
        let outer = Node::element("div");
        append_child(&outer, inner);
        let doc = doc_with(&[outer]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let inner = &r.root.unwrap().children[0].children[0].children[0];
        let natural = inner.all_lines[0].height;
        assert!(
            (inner.rect.h - natural).abs() < 0.01,
            "natural height {natural}, got {}",
            inner.rect.h
        );
    }

    #[test]
    fn percent_offsets_resolve_against_containing_height() {
        // relative top: 50% inside a 200px parent = 100px down
        let rel = styled_div("position: relative; top: 50%", "rel");
        let outer = styled_div("height: 200px", "");
        append_child(&outer, rel);
        let doc = doc_with(&[outer]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let rel = &r.root.unwrap().children[0].children[0].children[0];
        assert!(
            (rel.rect.y - (8.0 + 100.0)).abs() < 0.01,
            "y {}",
            rel.rect.y
        );

        // absolute top: 50% inside a 100px parent = 50px down
        let abs = styled_div("position: absolute; top: 50%; left: 0; width: 10px", "");
        let outer = styled_div("height: 100px", "");
        append_child(&outer, abs);
        let doc = doc_with(&[outer]);
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        // the absolute box is appended after the parent's in-flow children
        let outer = &r.root.unwrap().children[0].children[0];
        let abs = outer.children.last().unwrap();
        assert!((abs.rect.y - (8.0 + 50.0)).abs() < 0.01, "y {}", abs.rect.y);
    }
}

#[cfg(test)]
mod root_font_tests {
    use super::*;
    use uf_dom::{append_child, Node};

    #[test]
    fn rem_follows_the_root_font_size() {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        let p = Node::element("p");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        append_child(&body, p.clone());
        let sheet = Stylesheet::parse(
            "html { font-size: 20px; } p { margin-top: 1rem; padding-left: 2rem; font-size: 0.5rem; }",
        );
        let mut text = TextSystem::new();
        let r = layout(
            &doc,
            &[&sheet],
            800.0,
            600.0,
            1.0,
            &mut text,
            &HashMap::new(),
        );
        let p = &r.root.as_ref().unwrap().children[0].children[0];
        assert_eq!(p.margin.top, 20.0);
        assert_eq!(p.padding.left, 40.0);
        assert_eq!(p.style.font_size, 10.0);
    }
}

#[cfg(test)]
mod depth_cap_tests {
    use super::*;
    use uf_dom::{append_child, Node};

    fn box_depth(b: &LayoutBox) -> usize {
        b.children.iter().map(box_depth).max().map_or(0, |d| d + 1)
    }

    #[test]
    fn script_deep_trees_are_bounded() {
        // a script can nest elements far deeper than the parser allows; the
        // recursive layout walks must stop at the cap instead of overflowing
        let handle = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                let doc = Node::new(NodeKind::Document);
                let mut cur = Node::element("div");
                append_child(&doc, cur.clone());
                for _ in 0..5000 {
                    let child = Node::element("div");
                    append_child(&cur, child.clone());
                    cur = child;
                }
                drop(cur);
                let mut text = TextSystem::new();
                let r = layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new());
                let depth = box_depth(&r.root.expect("root"));
                assert!(depth <= MAX_TREE_DEPTH as usize + 1, "depth {depth}");
                assert!(depth >= MAX_TREE_DEPTH as usize - 1, "depth {depth}");
            })
            .unwrap();
        assert!(handle.join().is_ok());
    }
}
