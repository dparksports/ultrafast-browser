//! Layout engine: DOM + computed styles -> boxes, lines, geometry.
//!
//! Block layout: margins/padding/borders, width/height, auto centering.
//! Inline layout: word-packing line breaker over cached shaped words,
//! mixed-font runs, <br>, <pre>, images, list markers, text-align.
//! All geometry in device pixels, document coordinates (y grows down).

use std::collections::HashMap;
use std::rc::Rc;

use uf_css::{
    compute_styles, ua_stylesheet, Color, ComputedStyle, Display, FlexDirection, FontStyle,
    JustifyContent, Length, Stylesheet, TextAlign, WhiteSpace,
};
use uf_dom::{NodeId, NodeKind, NodeRef};
use uf_text::{FontSpec, ShapedWord, TextSystem};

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
    /// Lines of the LAST inline segment rendered here (kept for compat/tests;
    /// all segments are painted via their stored LineBoxes below).
    pub lines: Vec<LineBox>,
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
            lines: Vec::new(),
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
}

struct Ctx<'a> {
    scale: f32,
    root_font_px: f32,
    // CSS-pixel viewport (for vh/vw)
    viewport: (f32, f32),
    text: &'a mut TextSystem,
    image_dims: &'a HashMap<String, (u32, u32)>,
    /// text-node-id / img-id -> href, precomputed from the DOM
    hrefs: &'a HashMap<NodeId, String>,
    links: Vec<LinkRect>,
    images: Vec<ImageRect>,
    fixed_boxes: Vec<LayoutBox>,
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

    fn resolve_len(&self, l: &Length, parent_font: f32, container_w: f32) -> f32 {
        l.resolve_in(&uf_css::ResolveCtx {
            parent_font,
            root_font: self.root_font_px,
            container_width: container_w,
            viewport: self.viewport,
        }) * self.scale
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
    let root_font_px = 16.0 * scale;
    let hrefs = collect_hrefs(dom_root);
    let mut ctx = Ctx {
        scale,
        root_font_px,
        viewport: (viewport_width / scale, viewport_height / scale),
        text,
        image_dims,
        hrefs: &hrefs,
        links: Vec::new(),
        images: Vec::new(),
        fixed_boxes: Vec::new(),
    };
    let built = build_tree(dom_root, None, ua_stylesheet(), author_sheets, &mut ctx);
    let mut box_root = match built {
        Some(b) => b,
        None => {
            return LayoutResult {
                root: None,
                content_height: 0.0,
                fixed: Vec::new(),
                links: Vec::new(),
                images: Vec::new(),
            }
        }
    };
    let mut y = 0.0f32;
    layout_box(&mut box_root, viewport_width, 0.0, &mut y, &mut ctx);
    LayoutResult {
        root: Some(box_root),
        content_height: y,
        links: ctx.links,
        images: ctx.images,
        fixed: ctx.fixed_boxes,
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
    ua: &Stylesheet,
    authors: &[&Stylesheet],
    ctx: &mut Ctx,
) -> Option<LayoutBox> {
    // synthetic wrappers (document / fragment container) pass through
    let is_container =
        matches!(node.borrow().kind, NodeKind::Document) || uf_dom::tag_name(node) == "__fragment";
    if is_container {
        for child in uf_dom::child_elements(node) {
            if let Some(b) = build_tree(&child, parent_style, ua, authors, ctx) {
                return Some(b);
            }
        }
        return None;
    }
    let style = compute_styles(node, ua, authors, parent_style, ctx.viewport.0);
    if style.display == Display::None {
        return None;
    }

    let tag = uf_dom::tag_name(node);
    let node_id = node.borrow().id;
    let children = uf_dom::child_elements(node);
    let has_block_child = children.iter().any(|c| {
        compute_styles(c, ua, authors, Some(&style), ctx.viewport.0).display == Display::Block
    });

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
        lines: Vec::new(),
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
            let box_style = lb.style.clone();
            let mut cur: Vec<Atom> = Vec::new();
            for c in node.borrow().children.iter() {
                let kind = c.borrow().kind.clone();
                match kind {
                    NodeKind::Text(_) => {
                        append_atom(&mut cur, c, &box_style, ctx, false);
                    }
                    NodeKind::Comment(_) | NodeKind::Doctype(_) => {}
                    NodeKind::Element(_) => {
                        let cs = compute_styles(c, ua, authors, Some(&box_style), ctx.viewport.0);
                        match cs.display {
                            Display::None => {}
                            Display::Inline
                                if !element_has_block_child(
                                    c,
                                    ua,
                                    authors,
                                    &box_style,
                                    ctx.viewport.0,
                                ) && box_style.display != Display::Flex =>
                            {
                                append_atom(&mut cur, c, &box_style, ctx, false);
                            }
                            _ => {
                                flush_segment(&mut lb, &mut cur);
                                if let Some(cb) = build_tree(c, Some(&box_style), ua, authors, ctx)
                                {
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
fn element_has_block_child(
    node: &NodeRef,
    ua: &Stylesheet,
    authors: &[&Stylesheet],
    parent: &ComputedStyle,
    viewport: f32,
) -> bool {
    uf_dom::child_elements(node).iter().any(|c| {
        matches!(
            compute_styles(c, ua, authors, Some(parent), viewport).display,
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

/// Flush the current inline atom run as an anonymous segment.
fn flush_segment(lb: &mut LayoutBox, cur: &mut Vec<Atom>) {
    if !cur.is_empty() {
        lb.inline_segments.push(std::mem::take(cur));
        lb.flow.push(Flow::Inline(lb.inline_segments.len() - 1));
    }
}

// Push a space atom, collapsing consecutive spaces.
fn push_space(atoms: &mut Vec<Atom>, spec: &FontSpec) {
    if !matches!(atoms.last(), Some(Atom::Space(_))) {
        atoms.push(Atom::Space(spec.clone()));
    }
}

/// Depth-first collection of inline atoms (words/images/breaks/spaces).
fn append_atom(
    atoms: &mut Vec<Atom>,
    node: &NodeRef,
    style: &ComputedStyle,
    ctx: &mut Ctx,
    in_pre: bool,
) {
    let kind = node.borrow().kind.clone();
    match &kind {
        NodeKind::Text(text) => {
            let spec = ctx.spec_for(style);
            let pre = in_pre || style.white_space == WhiteSpace::Pre;
            if pre {
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        atoms.push(Atom::Break);
                    }
                    if !line.is_empty() {
                        atoms.push(Atom::Word(
                            ctx.text.shape_word(line, &spec),
                            style.color,
                            style.underline,
                            node.borrow().id,
                        ));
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
                atoms.push(Atom::Word(
                    ctx.text.shape_word(&transform_word(raw), &spec),
                    style.color,
                    style.underline,
                    node.borrow().id,
                ));
            }
            // trailing space flows into the next node
            if !atoms.is_empty() && text.ends_with(|c: char| c.is_ascii_whitespace()) {
                push_space(atoms, &spec);
            }
        }
        NodeKind::Element(_) => {
            let child_style =
                compute_styles(node, ua_stylesheet(), &[], Some(style), ctx.viewport.0);
            if child_style.display == Display::None {
                return;
            }
            let tag = uf_dom::tag_name(node);
            if tag == "br" {
                atoms.push(Atom::Break);
                return;
            }
            if tag == "img" {
                let src = uf_dom::attr(node, "src").unwrap_or_default();
                let (iw, ih) = ctx.image_dims.get(&src).copied().unwrap_or((0, 0));
                let scale = ctx.scale;
                let w = uf_dom::int_attr(node, "width")
                    .map(|v| (v as f32) * scale)
                    .unwrap_or((iw as f32) * scale);
                let h = uf_dom::int_attr(node, "height")
                    .map(|v| (v as f32) * scale)
                    .unwrap_or((ih as f32) * scale);
                atoms.push(Atom::Image {
                    node_id: node.borrow().id,
                    src,
                    w,
                    h,
                });
                return;
            }
            let pre_child = in_pre || child_style.white_space == WhiteSpace::Pre;
            for c in node.borrow().children.iter() {
                match &c.borrow().kind {
                    NodeKind::Comment(_) | NodeKind::Doctype(_) => {}
                    _ => append_atom(atoms, c, &child_style, ctx, pre_child),
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- layout pass

fn layout_box(b: &mut LayoutBox, containing_width: f32, x: f32, y_top: &mut f32, ctx: &mut Ctx) {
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
    let mut width = b.style.width.as_ref().map(res).unwrap_or(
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
        if let Some(t) = b.style.offsets.top {
            by += off(&t);
        }
        if let Some(bt) = b.style.offsets.bottom {
            by -= off(&bt);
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
        let mut flow = std::mem::take(&mut b.flow);
        let mut new_children: Vec<LayoutBox> = Vec::new();
        let mut new_flow: Vec<Flow> = Vec::new();
        for item in flow.drain(..) {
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
        // preserve any children not represented in flow (defensive)
        for c in children.into_iter().rev() {
            if c.node_id != 0 {
                new_children.insert(0, c);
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
            // fixed vs auto child widths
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
            let free = (width - fixed_total - gaps_total).max(0.0);
            let auto_w = if auto_count > 0 {
                free / auto_count as f32
            } else {
                0.0
            };
            let total: f32 = widths.iter().map(|w| w.unwrap_or(auto_w)).sum::<f32>() + gaps_total;
            let (start_x, spacing) = match b.style.justify_content {
                JustifyContent::Center => (bx + (width - total) / 2.0, gap),
                JustifyContent::FlexEnd => (bx + (width - total).max(0.0), gap),
                JustifyContent::SpaceBetween => {
                    let sp = if n > 1 { free / (n - 1) as f32 } else { 0.0 };
                    (bx, sp)
                }
                JustifyContent::FlexStart => (bx, gap),
            };
            let mut x_cursor = start_x;
            let mut max_h = 0.0f32;
            for (i, child) in b.children.iter_mut().enumerate() {
                let cw = widths[i].unwrap_or(auto_w);
                let mut cy = by;
                layout_box(child, cw, x_cursor, &mut cy, ctx);
                max_h = max_h.max(cy - by);
                x_cursor += cw + spacing;
            }
            // cross-stretch: equalize child heights (align-items: stretch)
            for child in &mut b.children {
                child.rect.h = max_h;
            }
            let mut inner_h = max_h;
            if let Some(h) = &b.style.height {
                let hh = ctx.resolve_len(h, b.style.font_size, width);
                inner_h = inner_h.max(hh);
            }
            b.rect.h = inner_h;
            *y_top += mt
                + b.border.top
                + b.padding.top
                + inner_h
                + b.padding.bottom
                + b.border.bottom
                + mb;
            // out-of-flow children against the flex box
            if !positioned.is_empty() {
                let cw = b.rect.w;
                let ch = b.rect.h;
                let cx = b.rect.x;
                let cy = b.rect.y;
                for pb in positioned.iter_mut() {
                    if pb.style.position == uf_css::Position::Fixed {
                        let vw = ctx.viewport.0 * ctx.scale;
                        let vh = ctx.viewport.1 * ctx.scale;
                        let mut yy = 0.0;
                        layout_box(pb, vw, 0.0, &mut yy, ctx);
                        apply_offsets(pb, 0.0, 0.0, vw, vh, ctx);
                        ctx.fixed_boxes
                            .push(std::mem::replace(pb, LayoutBox::empty_box()));
                    } else {
                        let mut yy = cy;
                        layout_box(pb, cw, cx, &mut yy, ctx);
                        apply_offsets(pb, cx, cy, cw, ch, ctx);
                        // retain the laid-out box for painting (document-anchored)
                        let laid = std::mem::replace(pb, LayoutBox::empty_box());
                        b.children.push(laid);
                    }
                }
            }
            return;
        }

        // column: stack with gap, then vertical justify via shift
        let mut inner_y = by;
        for child in &mut b.children {
            layout_box(child, width, bx, &mut inner_y, ctx);
            inner_y += gap;
        }
        inner_y -= gap; // no trailing gap
        if n > 1 && b.style.justify_content != JustifyContent::FlexStart {
            let total = inner_y - by;
            let container_h = b
                .style
                .height
                .as_ref()
                .map(|h| ctx.resolve_len(h, b.style.font_size, width))
                .unwrap_or(total);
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
        let mut inner_h = inner_y - by;
        if let Some(h) = &b.style.height {
            let hh = ctx.resolve_len(h, b.style.font_size, width);
            inner_h = inner_h.max(hh);
        }
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
        return;
    }

    // flow content: inline segments + block children interleaved in DOM order
    if !b.flow.is_empty() {
        let marker_w = if let Some(m) = &b.marker {
            let spec = ctx.spec_for(&b.style);
            let shaped = ctx.text.shape_word(m, &spec);
            shaped.width + ctx.text.space_width(&spec)
        } else {
            0.0
        };
        let children = std::mem::take(&mut b.children);
        let mut children_ref = children;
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
                    layout_box(&mut children_ref[*ci], width, bx, &mut inner_y, ctx);
                }
            }
        }
        b.children = children_ref;
        b.all_lines = all_lines;
        b.lines = b.all_lines.clone();
        let mut inner_h = inner_y - by;
        if let Some(h) = &b.style.height {
            let hh = ctx.resolve_len(h, b.style.font_size, containing_width);
            inner_h = inner_h.max(hh);
        }
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
        collect_own_paintables(b, ctx);
    } else {
        // block children
        let mut inner_y = by;
        for child in &mut b.children {
            layout_box(child, width, bx, &mut inner_y, ctx);
        }
        let mut inner_h = if b.children.is_empty() {
            0.0
        } else {
            inner_y - by
        };
        if let Some(h) = &b.style.height {
            let hh = ctx.resolve_len(h, b.style.font_size, containing_width);
            inner_h = inner_h.max(hh);
        }
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
    }

    // out-of-flow children: absolute against this box, fixed against viewport
    if !positioned.is_empty() {
        let cw = b.rect.w;
        let ch = b.rect.h;
        let cx = b.rect.x;
        let cy = b.rect.y;
        for pb in positioned.iter_mut() {
            if pb.style.position == uf_css::Position::Fixed {
                let vw = ctx.viewport.0 * ctx.scale;
                let vh = ctx.viewport.1 * ctx.scale;
                let mut yy = 0.0;
                layout_box(pb, vw, 0.0, &mut yy, ctx);
                apply_offsets(pb, 0.0, 0.0, vw, vh, ctx);
                ctx.fixed_boxes
                    .push(std::mem::replace(pb, LayoutBox::empty_box()));
            } else {
                let mut yy = cy;
                layout_box(pb, cw, cx, &mut yy, ctx);
                apply_offsets(pb, cx, cy, cw, ch, ctx);
                // retain the laid-out box for painting (document-anchored)
                let laid = std::mem::replace(pb, LayoutBox::empty_box());
                b.children.push(laid);
            }
        }
    }
}

/// Register links/images for this box's own lines (no recursion; children are
/// laid out — and registered — by their own layout_box calls).
fn collect_own_paintables(b: &LayoutBox, ctx: &mut Ctx) {
    for line in &b.lines {
        for run in &line.runs {
            match &run.run {
                Run::Text { node_id, .. } => {
                    if let Some(href) = ctx.hrefs.get(node_id) {
                        ctx.links.push(LinkRect {
                            rect: Rect {
                                x: run.x,
                                y: line.y,
                                w: run.width,
                                h: line.height,
                            },
                            node_id: *node_id,
                            href: href.clone(),
                        });
                    }
                }
                Run::Image { node_id, src, w, h } => {
                    let _ = node_id;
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
                flush!();
            }
            Atom::Space(spec) => {
                let w = ctx.text.space_width(spec);
                pending.cur_x += w;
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
            p.lines.len() > 1,
            "expected wrap, got {} lines",
            p.lines.len()
        );
        for line in &p.lines {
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
        let line = &p.lines[0];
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
        assert_eq!(p.lines.len(), 2);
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
        assert_eq!(pre.lines.len(), 3);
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
        assert!(!p.lines.is_empty());
        let line = &p.lines[0];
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
        assert!(!d.lines.is_empty());
        assert!(!d.children[0].lines.is_empty());
    }

    #[test]
    fn scale_factor_applies() {
        let doc = doc_with(&[p_with_text("hello world hello world hello world")]);
        let mut text = make_text();
        let r = layout(&doc, &[], 1600.0, 900.0, 2.0, &mut text, &HashMap::new());
        let body = &r.root.unwrap().children[0];
        let p = &body.children[0];
        let word_w = p.lines[0].runs[0].width;
        assert!(word_w > 15.0, "scaled word width {word_w}");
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
    b.lines = b.all_lines.clone();
    for c in &mut b.children {
        shift_box(c, dx, dy);
    }
}

// Apply absolute/fixed offset properties, shifting the laid-out subtree.
fn apply_offsets(child: &mut LayoutBox, cx: f32, cy: f32, cw: f32, ch: f32, ctx: &Ctx) {
    let off = &child.style.offsets;
    let f = child.style.font_size;
    let res = |l: &Length| ctx.resolve_len(l, f, cw);
    let bb = child.border_box();
    let mut dx = 0.0;
    let mut dy = 0.0;
    if let Some(l) = &off.left {
        dx = cx + res(l) - bb.x;
    } else if let Some(r) = &off.right {
        dx = cx + cw - bb.w - res(r) - bb.x;
    }
    if let Some(t) = &off.top {
        dy = cy + res(t) - bb.y;
    } else if let Some(bt) = &off.bottom {
        dy = cy + ch - bb.h - res(bt) - bb.y;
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
            p.lines[0].height >= 31.0,
            "line height {}",
            p.lines[0].height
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
}
