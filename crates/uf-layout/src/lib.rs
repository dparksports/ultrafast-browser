//! Layout engine: DOM + computed styles -> boxes, lines, geometry.
//!
//! Block layout: margins/padding/borders, width/height, auto centering.
//! Inline layout: word-packing line breaker over cached shaped words,
//! mixed-font runs, <br>, <pre>, images, list markers, text-align.
//! Flex layout: row/column, gap, justify-content, cross-stretch; loose
//! inline content of a flex container becomes an anonymous block item.
//! All geometry in device pixels, document coordinates (y grows down).

mod canvas;
mod flex;
mod grid;
mod table;

pub use canvas::{
    arc_points, parse_font, CanvasBitmap, CanvasCommands, CanvasFont, CanvasLineCap,
    CanvasLineJoin, CanvasOp, CanvasState, CanvasTextAlign, CanvasTextBaseline, ClipRegion,
    Gradient, GradientKind, Matrix, PaintStyle, Path, Subpath,
};

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use uf_css::{
    compute_styles_in, ua_stylesheet, AlignContent, AlignItems, BorderCollapse, BoxSizing,
    CalcLength, Clear, Color, ComputedStyle, Display, FlexWrap, Float, FontStyle, JustifyContent,
    Length, LengthUnit, Position, StyleCtx, Stylesheet, TextAlign, VerticalAlign, Visibility,
    WhiteSpace, ZIndex,
};
use uf_dom::{NodeId, NodeKind, NodeRef};
use uf_text::{FontSpec, ShapedWord, TextSystem};

/// Tag of the anonymous block that wraps a flex container's inline run.
const ANON_TAG: &str = "__anon";

/// Font size the `rem` unit refers to (CSS px).
const ROOT_FONT_PX: f32 = 16.0;

/// How far `vertical-align: super` and `sub` move an inline box, in em.
const SUPER_EM: f32 = 0.34;
const SUB_EM: f32 = 0.2;

/// The extent of a clip axis that is not clipped: `LayoutBox::clip` is a
/// rectangle, and a box clipping one axis only spans this on the other.
pub const CLIP_UNBOUNDED: f32 = 1.0e9;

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

/// What the renderer needs to paint the inline element a run belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InlinePaint {
    /// Background colour behind the run; `TRANSPARENT` paints none.
    pub background: Color,
    /// How wide that background is: the run, and the spaces of the same
    /// inline element that follow it on its line.
    pub bg_w: f32,
    pub line_through: bool,
    /// Baseline shift in device px, positive = raised (`vertical-align`).
    pub shift: f32,
    /// Font size of the inline box in device px: where the strike-through sits.
    pub font_px: f32,
    /// The inline element is `visibility: hidden`: the run takes its room
    /// on the line, but nothing of it is painted.
    pub hidden: bool,
}

/// Inline content atom with resolved paint data.
#[derive(Debug, Clone)]
pub enum Run {
    Text {
        shaped: Rc<ShapedWord>,
        color: Color,
        underline: bool,
        node_id: NodeId,
        inline: InlinePaint,
    },
    Image {
        node_id: NodeId,
        src: String,
        w: f32,
        h: f32,
        inline: InlinePaint,
    },
    /// An inline-block taking its room on the line. It paints nothing here:
    /// the box itself is one of the containing block's children, at the
    /// place this run says.
    Box {
        node_id: NodeId,
        /// Size of the border box.
        w: f32,
        h: f32,
        /// Its baseline, from the top of the border box: the last line's,
        /// or the bottom edge when there is no line or the box clips.
        baseline: f32,
        inline: InlinePaint,
    },
}

impl Run {
    /// How the inline element the run belongs to is painted behind it.
    pub fn inline(&self) -> &InlinePaint {
        match self {
            Run::Text { inline, .. } | Run::Image { inline, .. } | Run::Box { inline, .. } => {
                inline
            }
        }
    }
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
    Word(WordAtom),
    Image {
        node_id: NodeId,
        src: String,
        w: f32,
        h: f32,
        inline: InlinePaint,
        /// From a `white-space: nowrap` element.
        nowrap: bool,
        /// How `vertical-align` places it, when not by a shift.
        align: VAlign,
        /// The inline element it belongs to: the one a space extends.
        owner: NodeId,
    },
    /// An inline-block, laid out as a block of its own when the line it sits
    /// on is built (see `build_lines`).
    InlineBox {
        node: NodeRef,
        /// Its computed style, boxed to keep the atom small: what its box
        /// is built and placed with.
        style: Box<ComputedStyle>,
        /// How far down the tree it is, for the depth cap.
        depth: u32,
        /// How its own `vertical-align` places it on the line.
        align: VAlign,
        shift: f32,
    },
    Break,
    /// `count` spaces of the inline element `owner`. Collapsible ones merge
    /// with their neighbours and hang at the start of a line; preserved ones
    /// (`pre-wrap`) always take their width.
    Space {
        spec: FontSpec,
        count: u32,
        preserved: bool,
        owner: NodeId,
        /// The element it belongs to is `white-space: nowrap`.
        nowrap: bool,
    },
}

/// A word, shaped and ready to place.
#[derive(Debug, Clone)]
struct WordAtom {
    shaped: Rc<ShapedWord>,
    color: Color,
    underline: bool,
    node_id: NodeId,
    inline: InlinePaint,
    /// From a `white-space: nowrap` element: it does not start a new line
    /// after another atom of the same element.
    nowrap: bool,
    align: VAlign,
    owner: NodeId,
}

/// How `vertical-align` places an inline box on its line.
#[derive(Debug, Clone, Copy, PartialEq)]
enum VAlign {
    /// On the baseline, raised or lowered by `InlinePaint::shift`.
    Shifted,
    Top,
    Middle,
    Bottom,
}

/// Flow item order inside a block container (anonymous-block model).
#[derive(Debug, Clone, Copy)]
enum Flow {
    /// inline_segments[index] forms an anonymous block of lines.
    Inline(usize),
    /// children[index] is a laid-out block child.
    Block(usize),
    /// An absolutely positioned (or fixed) child, out of the flow: where it
    /// stands in the flow is its static position, recorded as the flow
    /// passes it. The index is into the container's `positioned` boxes.
    Positioned(usize),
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
    /// Where `overflow` cuts this box's content off: its padding box, in
    /// document coordinates. `None` when nothing is clipped; an axis that
    /// stays `visible` spans `CLIP_UNBOUNDED`.
    pub clip: Option<Rect>,
    /// Stacking level for painting: the computed `z-index` of a positioned
    /// box or a flex item, else 0 (`auto`). Among a box's children, lower
    /// paints first and negative paints below the box's own content.
    pub z_index: i32,
    /// How far the box's content reaches below the top of its content box,
    /// when the box cuts its overflow off vertically: a scroll container,
    /// whose content is reached by scrolling up to this less its height.
    /// `None` for any other box.
    pub scroll_extent: Option<f32>,
    /// What a `position: sticky` box needs to know to be placed once the page
    /// is scrolled; `None` for any other box.
    pub sticky: Option<Sticky>,
    /// An `<svg>` element: the picture it is, laid out as one box of its own.
    pub svg: Option<Rc<uf_svg::Picture>>,
    /// A `<canvas>` element: the drawing commands its 2D context recorded.
    pub canvas: Option<Rc<RefCell<CanvasCommands>>>,
    /// A replaced element's own size in CSS px: a `<canvas>`'s `width`/
    /// `height` attributes. What the box is when CSS says nothing.
    pub intrinsic: Option<(f32, f32)>,
    /// How many columns a table cell spans (`colspan`, 1 unless said).
    pub colspan: u32,
    /// Where an out-of-flow box stood in the flow it was taken out of: the
    /// box that flow was in (its node id), and the corner of its border box
    /// from that box's content corner. What a missing `top`/`left` means.
    static_pos: Option<(NodeId, f32, f32)>,
    inline_segments: Vec<Vec<Atom>>,
    used_h: Option<f32>,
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
            clip: None,
            z_index: 0,
            scroll_extent: None,
            sticky: None,
            canvas: None,
            intrinsic: None,
            svg: None,
            colspan: 1,
            static_pos: None,
            inline_segments: Vec::new(),
            used_h: None,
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
    /// How far each scroll container is scrolled down, in device px, by its
    /// node id. The host fills it in; painting moves what is inside.
    pub scrolls: HashMap<NodeId, f32>,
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
    /// the drawing commands of the canvases seen so far, by element id —
    /// shared with the page, which appends to them as it draws
    canvases: Option<&'a HashMap<NodeId, Rc<RefCell<CanvasCommands>>>>,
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
    /// absolutely positioned boxes on their way up to their containing block:
    /// the nearest positioned ancestor, or the initial containing block when
    /// there is none. Each box appends its own when it takes them out of the
    /// flow, and takes back what its subtree collected once it is laid out.
    absolute: Vec<LayoutBox>,
    /// images of unknown size shown as their `alt` text instead:
    /// (img node id, src, extent of that text) — still reported in
    /// `images` so the shell starts loading them.
    alt_images: Vec<(NodeId, String, Option<Rect>)>,
    /// The floats of the formatting context being laid out, in document
    /// coordinates: what the lines beside them have to keep clear of. A box
    /// that starts a context of its own lays its floats out in an empty one.
    floats: Vec<FloatBox>,
    /// the document being laid out, for what needs its whole tree (`<use>` of an id)
    document: NodeRef,
}

/// A floated box, by its border box, once it is placed.
#[derive(Debug, Clone, Copy)]
struct FloatBox {
    /// At the left edge of the context (`false`: at the right edge).
    left: bool,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// What a `position: sticky` box works from, once it is laid out: everything
/// in document pixels, known before the page is scrolled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sticky {
    /// The top of the scrolling box it answers to — the nearest one that cuts
    /// its overflow off, else the page itself — and how tall that one is.
    pub port_top: f32,
    pub port_h: f32,
    /// The top and the bottom of the padding box of the box it is in: it
    /// never leaves that, however far the page is scrolled.
    pub room_top: f32,
    pub room_bottom: f32,
    /// Its `top` and `bottom`: how far below the port's top edge, or above
    /// its bottom edge, it stays (`None` when not given).
    pub top: Option<f32>,
    pub bottom: Option<f32>,
}

impl Sticky {
    /// How far down the box is drawn when the content around it has been
    /// scrolled by `scroll` (the port's own scrolling included) while the
    /// port itself sits where a scroll of `port_scroll` puts it: `bb_y` and
    /// `bb_h` are the box's border box as laid out.
    pub fn shift(&self, bb_y: f32, bb_h: f32, scroll: f32, port_scroll: f32) -> f32 {
        // where the box, and the port's edges, are now
        let view_top = bb_y - scroll;
        let port_top = self.port_top - port_scroll;
        let mut dy = 0.0f32;
        if let Some(top) = self.top {
            dy = dy.max(port_top + top - view_top);
        }
        if let Some(bottom) = self.bottom {
            dy = dy.min(port_top + self.port_h - bottom - bb_h - view_top);
        }
        // never out of the box it is in
        let least = self.room_top - bb_y;
        let most = (self.room_bottom - bb_h - bb_y).max(least);
        dy.clamp(least, most)
    }
}

/// Note what every `position: sticky` box under `b` has to know: the
/// scrolling box it answers to (`port_top`..`port_top + port_h`, the page's
/// own being the viewport) and the room it has in the box it is in.
fn mark_sticky(b: &mut LayoutBox, port_top: f32, port_h: f32, ctx: &Ctx) {
    let room = padding_box(b);
    let (port_top, port_h) = if b.scroll_extent.is_some() {
        (room.y, room.h)
    } else {
        (port_top, port_h)
    };
    for c in &mut b.children {
        if c.style.position == Position::Sticky {
            let font = c.style.font_size;
            let edge = |l: &Option<CalcLength>| {
                l.as_ref()
                    .and_then(|l| ctx.resolve_used_v(l, font, room.w, Some(port_h)))
            };
            let offsets = c.style.used_offsets();
            c.sticky = Some(Sticky {
                port_top,
                port_h,
                room_top: room.y,
                room_bottom: room.y + room.h,
                top: edge(&offsets.top),
                bottom: edge(&offsets.bottom),
            });
        }
        mark_sticky(c, port_top, port_h, ctx);
    }
}

/// Whether a box with this style holds its own floats, and the floats of
/// what is inside it: it starts a block formatting context.
fn establishes_bfc(style: &ComputedStyle) -> bool {
    style.float != Float::None
        || matches!(
            style.position,
            uf_css::Position::Absolute | uf_css::Position::Fixed
        )
        || style.overflow_x.clips()
        || style.overflow_y.clips()
        || matches!(
            style.display,
            Display::InlineBlock
                | Display::Table
                | Display::InlineTable
                | Display::TableCell
                | Display::TableCaption
                | Display::Flex
                | Display::Grid
        )
}

impl Ctx<'_> {
    /// The room the floats take on a line that starts at document `y`, of a
    /// block spanning `x0..x1`: from its left edge, and from its right one.
    fn float_inset(&self, y: f32, x0: f32, x1: f32) -> (f32, f32) {
        let (mut left, mut right) = (0.0f32, 0.0f32);
        for f in &self.floats {
            if y >= f.y && y < f.y + f.h && f.x < x1 && f.x + f.w > x0 {
                if f.left {
                    left = left.max(f.x + f.w - x0);
                } else {
                    right = right.max(x1 - f.x);
                }
            }
        }
        (left.max(0.0), right.max(0.0))
    }

    /// The first place at or below `y` where the floats leave `w` of a line
    /// spanning `x0..x1`.
    fn float_spot(&self, y: f32, w: f32, x0: f32, x1: f32) -> f32 {
        let mut at = y;
        loop {
            let (left, right) = self.float_inset(at, x0, x1);
            if x1 - x0 - left - right + 0.01 >= w {
                return at;
            }
            // below the lowest edge of the floats in the way
            let next = self
                .floats
                .iter()
                .filter(|f| at >= f.y && at < f.y + f.h && f.x < x1 && f.x + f.w > x0)
                .map(|f| f.y + f.h)
                .fold(f32::INFINITY, f32::min);
            if !next.is_finite() {
                return at;
            }
            at = next;
        }
    }

    /// The lowest edge of the floats on the sides `clear` names, when any.
    fn cleared_y(&self, clear: Clear) -> Option<f32> {
        self.floats
            .iter()
            .filter(|f| {
                matches!(clear, Clear::Both)
                    || (f.left && clear == Clear::Left)
                    || (!f.left && clear == Clear::Right)
            })
            .map(|f| f.y + f.h)
            .reduce(f32::max)
    }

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
            // a `@font-face` font the page has loaded: its declared name
            // maps to the family the face itself carries
            web: style
                .font_family_name
                .as_ref()
                .and_then(|name| self.text.web_family_name(name)),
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

    /// A length that may be a `calc()` sum, against the containing block's width.
    fn resolve_used(&self, c: &CalcLength, parent_font: f32, container_w: f32) -> f32 {
        match c.single_term() {
            Some(l) => self.resolve_len(&l, parent_font, container_w),
            None => {
                c.resolve_in(&uf_css::ResolveCtx {
                    parent_font,
                    root_font: self.root_font,
                    container_width: container_w / self.scale,
                    viewport: self.viewport,
                }) * self.scale
            }
        }
    }

    /// `resolve_used` for a height: a percentage is of the containing block's
    /// height, and the value is `auto` (`None`) while that is indefinite.
    fn resolve_used_v(
        &self,
        c: &CalcLength,
        parent_font: f32,
        container_w: f32,
        container_h: Option<f32>,
    ) -> Option<f32> {
        match c.single_term() {
            Some(l) => self.resolve_v(&l, parent_font, container_w, container_h),
            // a sum without a percentage does not depend on the height
            None if c.percent == 0.0 => Some(self.resolve_used(c, parent_font, container_w)),
            None => container_h.map(|h| {
                c.resolve_in(&uf_css::ResolveCtx {
                    parent_font,
                    root_font: self.root_font,
                    container_width: h / self.scale,
                    viewport: self.viewport,
                }) * self.scale
            }),
        }
    }

    /// Horizontal padding + border of a style whose box is not laid out yet.
    fn frame_width(&self, style: &ComputedStyle, container_w: f32) -> f32 {
        let pad = style.used_padding();
        (style.border_width.left + style.border_width.right) * self.scale
            + self.resolve_used(&pad.left, style.font_size, container_w)
            + self.resolve_used(&pad.right, style.font_size, container_w)
    }

    /// The content height of a box: what its content asks for, under its
    /// declared `height`, then clamped to its `max-height` and `min-height`.
    /// `declared` is that height as a content size: a floor for a box that
    /// shows its overflow, and exact for one that cuts it off.
    fn clamp_height(
        &self,
        b: &LayoutBox,
        content_h: f32,
        declared: Option<f32>,
        containing_w: f32,
        containing_h: Option<f32>,
    ) -> f32 {
        let font = b.style.font_size;
        // a `border-box` height includes the padding and border
        let frame = b.padding.top + b.padding.bottom + b.border.top + b.border.bottom;
        let inner = |h: f32| {
            if b.style.box_sizing == BoxSizing::BorderBox {
                (h - frame).max(0.0)
            } else {
                h
            }
        };
        let mut h = match declared {
            // a box that cuts its content off does not grow to fit it
            Some(h) if b.style.overflow_y.clips() => h,
            Some(h) => content_h.max(h),
            None => content_h,
        }
        .max(0.0);
        if let Some(max) = b.style.used_max_height() {
            if let Some(max) = self.resolve_used_v(&max, font, containing_w, containing_h) {
                h = h.min(inner(max));
            }
        }
        if let Some(min) = b.style.used_min_height() {
            if let Some(min) = self.resolve_used_v(&min, font, containing_w, containing_h) {
                h = h.max(inner(min));
            }
        }
        h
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
/// Canvases without drawing commands (no `<canvas>` in the page) — use
/// [`layout_with_canvases`] when a page draws.
pub fn layout(
    dom_root: &NodeRef,
    author_sheets: &[&Stylesheet],
    viewport_width: f32,
    viewport_height: f32,
    scale: f32,
    text: &mut TextSystem,
    image_dims: &HashMap<String, (u32, u32)>,
) -> LayoutResult {
    layout_with_canvases(
        dom_root,
        author_sheets,
        viewport_width,
        viewport_height,
        scale,
        text,
        image_dims,
        None,
    )
}

/// The same, with the `<canvas>` drawing commands a page has issued (by
/// element id): each canvas box carries its own list for the renderer.
#[allow(clippy::too_many_arguments)]
pub fn layout_with_canvases(
    dom_root: &NodeRef,
    author_sheets: &[&Stylesheet],
    viewport_width: f32,
    viewport_height: f32,
    scale: f32,
    text: &mut TextSystem,
    image_dims: &HashMap<String, (u32, u32)>,
    canvases: Option<&HashMap<NodeId, Rc<RefCell<CanvasCommands>>>>,
) -> LayoutResult {
    let hrefs = collect_hrefs(dom_root);
    let mut ctx = Ctx {
        scale,
        viewport: (viewport_width / scale, viewport_height / scale),
        root_font: ROOT_FONT_PX,
        text,
        image_dims,
        canvases,
        hrefs: &hrefs,
        ua: ua_stylesheet(),
        authors: author_sheets,
        style_cache: HashMap::new(),
        links: Vec::new(),
        images: Vec::new(),
        fixed_boxes: Vec::new(),
        absolute: Vec::new(),
        alt_images: Vec::new(),
        floats: Vec::new(),
        document: dom_root.clone(),
    };
    ctx.document = dom_root.clone();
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
                scrolls: HashMap::new(),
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
    // absolutely positioned boxes no ancestor of theirs holds: against the
    // initial containing block, the viewport at the document's origin. They
    // are kept with the root, for painting
    place_absolute(
        &mut box_root,
        std::mem::take(&mut ctx.absolute),
        Rect {
            x: 0.0,
            y: 0.0,
            w: viewport_width,
            h: viewport_height,
        },
        &mut ctx,
    );
    // links/images are read off the finished tree, so shifted boxes (absolute,
    // fixed, column justify) report them where they are painted
    //
    // what the sticky boxes need to know, now that everything is in place:
    // the page itself is the scrolling box they answer to
    mark_sticky(&mut box_root, 0.0, viewport_height, &ctx);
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
    // how far down anything can be scrolled to: the flow's end, or further
    // when a box sits or spills below it
    let scrollable = y.max(lowest_edge(&box_root, None));
    LayoutResult {
        root: Some(box_root),
        content_height: scrollable,
        links: ctx.links,
        images: ctx.images,
        fixed,
        scrolls: HashMap::new(),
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
        clip: None,
        z_index: 0,
        scroll_extent: None,
        sticky: None,
        svg: None,
        canvas: None,
        intrinsic: None,
        colspan: 1,
        inline_segments: Vec::new(),
        used_h: None,
        static_pos: None,
        flow: Vec::new(),
    };
    // how many columns a cell says it spans
    if lb.tag == "td" || lb.tag == "th" {
        lb.colspan = uf_dom::int_attr(node, "colspan")
            .filter(|n| *n > 0)
            .unwrap_or(1)
            .clamp(1, 1000) as u32;
    }
    // An `<svg>` is one picture (see `uf-svg`): its content is not laid out,
    // only a box is found for it.
    if lb.tag == "svg" {
        lb.svg = Some(Rc::new(uf_svg::build(node, &ctx.document, lb.style.color)));
        return Some(lb);
    }
    // A `<canvas>` is one painted area: its content is the commands its 2D
    // context has recorded (see `shell`), and only a box is found for it.
    if lb.tag == "canvas" {
        lb.canvas = ctx.canvases.and_then(|m| m.get(&node_id)).cloned();
        lb.intrinsic = Some(CanvasCommands::pixel_size(&|name| uf_dom::attr(node, name)));
        return Some(lb);
    }

    // `visibility: hidden` is laid out like anything else — the box keeps
    // the room its content takes — and only not painted (see `uf-render`)

    // `a > div` and friends: inline element with block content behaves as block
    let has_block_child = uf_dom::child_elements(node)
        .iter()
        .any(|c| ctx.style_for(c, Some(&lb.style)).display == Display::Block);
    let display = if lb.style.display == Display::Inline && has_block_child {
        Display::Block
    } else {
        lb.style.display
    };

    match display {
        Display::None => unreachable!("pruned above"),
        Display::Block
        | Display::ListItem
        | Display::Inline
        | Display::InlineBlock
        | Display::Flex
        | Display::Table
        | Display::InlineTable
        | Display::TableRow
        | Display::TableRowGroup
        | Display::TableCell
        | Display::TableCaption
        | Display::Grid => {
            if display == Display::ListItem {
                lb.marker = Some(marker_for(node));
            }
            // DOM-order walk: text + inline elements -> current inline segment;
            // block children flush the segment (anonymous-block model).
            // Inside a flex container every element child is an item, so only
            // text (and an image, which has no box of its own) can start an
            // inline run.
            let is_flex = display == Display::Flex;
            // a table and its rows hold cells, nothing inline: the whitespace
            // between their tags lays out as nothing
            let is_table_struct = matches!(
                display,
                Display::Table | Display::TableRow | Display::TableRowGroup
            );
            let box_style = lb.style.clone();
            let mut cur: Vec<Atom> = Vec::new();
            // an `<img>` of its own block carries the image as its inline
            // content: `img { display: block }` still draws the picture
            if lb.tag == "img" {
                append_atom(
                    &mut cur,
                    node,
                    &box_style,
                    ctx,
                    false,
                    depth,
                    InlineCtx::none(node_id, &box_style),
                );
            }
            // an <input> has no text of its own: its value (a button's label,
            // a text field's content) stands in for it. A box to tick or
            // choose shows nothing.
            if lb.tag == "input" {
                let kind = uf_dom::attr(node, "type")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if kind != "checkbox" && kind != "radio" && kind != "hidden" {
                    let value = uf_dom::attr(node, "value").unwrap_or_default();
                    append_words(
                        &mut cur,
                        &value,
                        &box_style,
                        node_id,
                        ctx,
                        false,
                        InlineCtx::none(node_id, &box_style),
                    );
                }
            }
            for c in node.borrow().children.iter() {
                let kind = c.borrow().kind.clone();
                match kind {
                    NodeKind::Text(_) => {
                        if !is_table_struct {
                            append_atom(
                                &mut cur,
                                c,
                                &box_style,
                                ctx,
                                false,
                                depth,
                                InlineCtx::none(node_id, &box_style),
                            );
                        }
                    }
                    NodeKind::Comment(_) | NodeKind::Doctype(_) => {}
                    NodeKind::Element(_) => {
                        let cs = ctx.style_for(c, Some(&box_style));
                        match cs.display {
                            Display::None => {}
                            // an <img> item of its own, holding the image
                            Display::Inline if is_flex && uf_dom::tag_name(c) == "img" => {
                                flush_segment(&mut lb, &mut cur);
                                append_atom(
                                    &mut cur,
                                    c,
                                    &box_style,
                                    ctx,
                                    false,
                                    depth,
                                    InlineCtx::none(node_id, &box_style),
                                );
                                flush_segment(&mut lb, &mut cur);
                            }
                            Display::Inline
                                if !is_flex && !element_has_block_child(c, &box_style, ctx) =>
                            {
                                append_atom(
                                    &mut cur,
                                    c,
                                    &box_style,
                                    ctx,
                                    false,
                                    depth,
                                    InlineCtx::none(node_id, &box_style),
                                );
                            }
                            // an inline-block takes its room on the line it
                            // sits on (in a flex container it is an item, like
                            // any block); so does an inline table
                            Display::InlineBlock | Display::InlineTable if !is_flex => {
                                append_atom(
                                    &mut cur,
                                    c,
                                    &box_style,
                                    ctx,
                                    false,
                                    depth,
                                    InlineCtx::none(node_id, &box_style),
                                );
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
        line_through: parent.line_through,
        visibility: parent.visibility,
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

/// What an inline element hands down to the content inside it.
#[derive(Debug, Clone, Copy)]
struct InlineCtx {
    /// Background of the nearest inline ancestor that has one: a background
    /// is not inherited, but it shows behind everything inside the element.
    background: Color,
    /// Baseline shift accumulated from the inline ancestors.
    shift: f32,
    /// The element the content belongs to: the one a following space extends.
    owner: NodeId,
    /// The element's content is `white-space: nowrap`.
    nowrap: bool,
    /// How the element's `vertical-align` places it on the line.
    align: VAlign,
    /// The element is `visibility: hidden`.
    hidden: bool,
}

impl InlineCtx {
    /// For content directly in a block container laid out with `style`:
    /// nothing is painted behind it, and it is hidden when the box is.
    fn none(owner: NodeId, style: &ComputedStyle) -> Self {
        InlineCtx {
            background: Color::TRANSPARENT,
            shift: 0.0,
            owner,
            nowrap: false,
            align: VAlign::Shifted,
            hidden: style.visibility != Visibility::Visible,
        }
    }

    /// For the content of the inline element `owner`, with `style`: it adds
    /// its own background and its own `vertical-align`.
    fn inside(self, style: &ComputedStyle, owner: NodeId, ctx: &mut Ctx) -> Self {
        let (align, shift) = valign(style, ctx);
        InlineCtx {
            background: if style.background_color.a > 0 {
                style.background_color
            } else {
                self.background
            },
            shift: self.shift + shift,
            owner,
            nowrap: style.white_space == WhiteSpace::NoWrap,
            align,
            hidden: style.visibility != Visibility::Visible,
        }
    }

    /// The paint data of a run of this element (`bg_w` is set once placed).
    fn paint(self, style: &ComputedStyle, ctx: &Ctx) -> InlinePaint {
        InlinePaint {
            background: self.background,
            bg_w: 0.0,
            line_through: style.line_through,
            shift: self.shift,
            font_px: style.font_size * ctx.scale,
            hidden: self.hidden,
        }
    }
}

/// How `vertical-align` places `style`'s inline box: by a shift (returned in
/// device px, positive = raised), or against the line box once it is complete.
fn valign(style: &ComputedStyle, ctx: &mut Ctx) -> (VAlign, f32) {
    let font = style.font_size * ctx.scale;
    match style.vertical_align {
        VerticalAlign::Super => (VAlign::Shifted, SUPER_EM * font),
        VerticalAlign::Sub => (VAlign::Shifted, -SUB_EM * font),
        VerticalAlign::Length(l) => {
            // a percentage is of the line height
            let spec = ctx.spec_for(style);
            let line = ctx.text.shape_word("", &spec).line_height;
            (VAlign::Shifted, ctx.resolve_len(&l, style.font_size, line))
        }
        VerticalAlign::Top | VerticalAlign::TextTop => (VAlign::Top, 0.0),
        VerticalAlign::Middle => (VAlign::Middle, 0.0),
        VerticalAlign::Bottom | VerticalAlign::TextBottom => (VAlign::Bottom, 0.0),
        VerticalAlign::Baseline => (VAlign::Shifted, 0.0),
    }
}

/// Push a collapsible space atom of the inline element `inline`, merging it
/// with the one before it.
fn push_space(atoms: &mut Vec<Atom>, spec: &FontSpec, inline: InlineCtx) {
    if !matches!(atoms.last(), Some(Atom::Space { .. })) {
        atoms.push(Atom::Space {
            spec: spec.clone(),
            count: 1,
            preserved: false,
            owner: inline.owner,
            nowrap: inline.nowrap,
        });
    }
}

/// Push `w`, shaped with `spec`, as a word atom of the inline element
/// `inline` describes.
fn push_word(
    atoms: &mut Vec<Atom>,
    w: &str,
    spec: &FontSpec,
    style: &ComputedStyle,
    node_id: NodeId,
    ctx: &mut Ctx,
    inline: InlineCtx,
) {
    atoms.push(Atom::Word(WordAtom {
        shaped: ctx.text.shape_word(w, spec),
        color: style.color,
        underline: style.underline,
        node_id,
        inline: inline.paint(style, ctx),
        nowrap: inline.nowrap,
        align: inline.align,
        owner: inline.owner,
    }));
}

/// `text-transform` applies when a word is shaped.
fn transform_word(style: &ComputedStyle, w: &str) -> String {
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

/// The lines a text is cut into by its newlines: all of it when `ws` does not
/// break at newlines (a newline is then just more whitespace).
fn lines_of(ws: WhiteSpace, text: &str) -> Vec<&str> {
    if ws.preserves_newlines() {
        text.split('\n').collect()
    } else {
        vec![text]
    }
}

/// Break the line before the `i`-th stretch of a text run (`i` > 0).
fn start_line(atoms: &mut Vec<Atom>, i: usize) {
    if i > 0 {
        atoms.push(Atom::Break);
    }
}

/// Append the words of a text run, as its `white-space` says. `<pre>` keeps
/// its line structure; `pre-wrap` keeps that and wraps too; `pre-line` breaks
/// at its newlines; other text wraps at whitespace and at the break
/// opportunities inside a token.
fn append_words(
    atoms: &mut Vec<Atom>,
    text: &str,
    style: &ComputedStyle,
    node_id: NodeId,
    ctx: &mut Ctx,
    in_pre: bool,
    inline: InlineCtx,
) {
    let spec = ctx.spec_for(style);
    let ws = if in_pre {
        WhiteSpace::Pre
    } else {
        style.white_space
    };
    match ws {
        WhiteSpace::Pre => {
            for (i, line) in lines_of(ws, text).into_iter().enumerate() {
                start_line(atoms, i);
                if !line.is_empty() {
                    push_word(atoms, line, &spec, style, node_id, ctx, inline);
                }
            }
        }
        WhiteSpace::PreWrap => {
            for (i, line) in lines_of(ws, text).into_iter().enumerate() {
                start_line(atoms, i);
                preserved_line(atoms, line, &spec, style, node_id, ctx, inline);
            }
        }
        _ => {
            for (i, line) in lines_of(ws, text).into_iter().enumerate() {
                start_line(atoms, i);
                collapsed_line(atoms, line, &spec, style, node_id, ctx, inline);
            }
        }
    }
}

/// A stretch of text whose spaces collapse: single spaces between the words,
/// and a space where it meets its neighbours.
fn collapsed_line(
    atoms: &mut Vec<Atom>,
    text: &str,
    spec: &FontSpec,
    style: &ComputedStyle,
    node_id: NodeId,
    ctx: &mut Ctx,
    inline: InlineCtx,
) {
    // space before the node if it starts with whitespace
    if !atoms.is_empty() && text.starts_with(|c: char| c.is_ascii_whitespace()) {
        push_space(atoms, spec, inline);
    }
    // words separated by single spaces
    for (i, raw) in text.split_ascii_whitespace().enumerate() {
        if i > 0 {
            push_space(atoms, spec, inline);
        }
        let transformed = transform_word(style, raw);
        break_token(&transformed, &mut |piece| {
            push_word(atoms, piece, spec, style, node_id, ctx, inline);
        });
    }
    // trailing space flows into the next node
    if !atoms.is_empty() && text.ends_with(|c: char| c.is_ascii_whitespace()) {
        push_space(atoms, spec, inline);
    }
}

/// A stretch of `pre-wrap` text: every run of spaces is kept as written, and
/// the words wrap.
fn preserved_line(
    atoms: &mut Vec<Atom>,
    text: &str,
    spec: &FontSpec,
    style: &ComputedStyle,
    node_id: NodeId,
    ctx: &mut Ctx,
    inline: InlineCtx,
) {
    let is_space = |c: char| c.is_ascii_whitespace();
    let mut rest = text;
    while !rest.is_empty() {
        let space_end = rest.find(|c| !is_space(c)).unwrap_or(rest.len());
        if space_end > 0 {
            atoms.push(Atom::Space {
                spec: spec.clone(),
                count: rest[..space_end].chars().count() as u32,
                preserved: true,
                owner: inline.owner,
                nowrap: inline.nowrap,
            });
            rest = &rest[space_end..];
        }
        let word_end = rest.find(is_space).unwrap_or(rest.len());
        if word_end > 0 {
            let transformed = transform_word(style, &rest[..word_end]);
            break_token(&transformed, &mut |piece| {
                push_word(atoms, piece, spec, style, node_id, ctx, inline);
            });
            rest = &rest[word_end..];
        }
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
    inline: InlineCtx,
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
        atoms.push(Atom::Image {
            node_id,
            src,
            w,
            h,
            inline: inline.paint(style, ctx),
            nowrap: inline.nowrap,
            align: inline.align,
            owner: inline.owner,
        });
        return;
    }
    // nothing is known about its size: show the alternative text (the image
    // is still reported in `images` once layout is done, so it gets loaded)
    ctx.alt_images.push((node_id, src, None));
    let alt = uf_dom::attr(node, "alt").unwrap_or_default();
    append_words(atoms, &alt, style, node_id, ctx, in_pre, inline);
}

/// Depth-first collection of inline atoms (words/images/breaks/spaces).
/// `inline` describes the inline element the content belongs to.
fn append_atom(
    atoms: &mut Vec<Atom>,
    node: &NodeRef,
    style: &ComputedStyle,
    ctx: &mut Ctx,
    in_pre: bool,
    depth: u32,
    inline: InlineCtx,
) {
    if depth > MAX_TREE_DEPTH {
        return;
    }
    let kind = node.borrow().kind.clone();
    match &kind {
        NodeKind::Text(text) => {
            append_words(atoms, text, style, node.borrow().id, ctx, in_pre, inline);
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
            // an inline-block is laid out as a whole when its line is built
            if child_style.display == Display::InlineBlock || tag == "svg" || tag == "canvas" {
                let (align, shift) = valign(&child_style, ctx);
                atoms.push(Atom::InlineBox {
                    node: node.clone(),
                    style: Box::new(child_style),
                    depth,
                    align,
                    shift,
                });
                return;
            }
            // from here on the content is inside this element
            let inside = inline.inside(&child_style, node.borrow().id, ctx);
            if tag == "img" {
                append_image(atoms, node, &child_style, ctx, in_pre, inside);
                return;
            }
            let pre_child = in_pre || child_style.white_space == WhiteSpace::Pre;
            for c in node.borrow().children.iter() {
                match &c.borrow().kind {
                    NodeKind::Comment(_) | NodeKind::Doctype(_) => {}
                    _ => append_atom(atoms, c, &child_style, ctx, pre_child, depth + 1, inside),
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
    let font = b.style.font_size;
    // resolve spacing: percentages and `calc()` against the containing width
    let pad = b.style.used_padding();
    b.padding = SidesF {
        top: ctx.resolve_used(&pad.top, font, containing_width),
        right: ctx.resolve_used(&pad.right, font, containing_width),
        bottom: ctx.resolve_used(&pad.bottom, font, containing_width),
        left: ctx.resolve_used(&pad.left, font, containing_width),
    };
    b.border = SidesF {
        top: b.style.border_width.top * ctx.scale,
        right: b.style.border_width.right * ctx.scale,
        bottom: b.style.border_width.bottom * ctx.scale,
        left: b.style.border_width.left * ctx.scale,
    };
    let margin = b.style.used_margin();
    let margin_res = |m: &Option<CalcLength>| {
        m.as_ref()
            .map(|c| ctx.resolve_used(c, font, containing_width))
    };
    let mt = margin_res(&margin.top).unwrap_or(0.0);
    let mb = margin_res(&margin.bottom).unwrap_or(0.0);
    let ml_resolved = margin_res(&margin.left);
    let mr_resolved = margin_res(&margin.right);

    // `box-sizing: border-box`: a declared size includes padding and border
    let border_box = b.style.box_sizing == BoxSizing::BorderBox;
    let frame_w = b.padding.left + b.padding.right + b.border.left + b.border.right;
    let frame_h = b.padding.top + b.padding.bottom + b.border.top + b.border.bottom;
    let content_of = |declared: f32, frame: f32| {
        if border_box {
            (declared - frame).max(0.0)
        } else {
            declared
        }
    };

    // `width: auto` = containing - margins - padding - border
    let mut width = used_width
        .or_else(|| {
            b.style
                .used_width()
                .map(|c| content_of(ctx.resolve_used(&c, font, containing_width), frame_w))
        })
        .unwrap_or(
            containing_width - ml_resolved.unwrap_or(0.0) - mr_resolved.unwrap_or(0.0) - frame_w,
        );
    width = width.max(0.0);
    // a picture goes by its own size when nothing else says how wide it is
    if let Some(pic) = &b.svg {
        if used_width.is_none() && b.style.used_width().is_none() {
            width = pic.intrinsic.0 * ctx.scale;
        }
    }
    // a canvas goes by its attribute size when nothing else says how wide it is
    if let Some((own_w, _)) = b.intrinsic {
        if used_width.is_none() && b.style.used_width().is_none() {
            width = own_w * ctx.scale;
        }
    }

    // clamp to min/max-width (max-width + auto margins centers too)
    if let Some(mw) = b.style.used_max_width() {
        width = width.min(content_of(
            ctx.resolve_used(&mw, font, containing_width),
            frame_w,
        ));
    }
    if let Some(mw) = b.style.used_min_width() {
        width = width.max(content_of(
            ctx.resolve_used(&mw, font, containing_width),
            frame_w,
        ));
    }

    // explicit height: percentages resolve against the containing block's
    // HEIGHT, and are `auto` while that height is indefinite. A flex
    // container hands a column item its height down in place of one.
    let explicit_h = b
        .used_h
        .take()
        .or_else(|| {
            b.style
                .used_height()
                .and_then(|h| ctx.resolve_used_v(&h, font, containing_width, containing_h))
        })
        .map(|h| content_of(h, frame_h));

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
        let offsets = b.style.used_offsets();
        // top/bottom percentages resolve against the containing block's height
        let off_v = |c: &CalcLength| {
            ctx.resolve_used_v(c, font, containing_width, containing_h)
                .unwrap_or(0.0)
        };
        let off = |c: &CalcLength| ctx.resolve_used(c, font, containing_width);
        if let Some(t) = offsets.top {
            by += off_v(&t);
        }
        if let Some(bt) = offsets.bottom {
            by -= off_v(&bt);
        }
        if let Some(lf) = offsets.left {
            bx += off(&lf);
        }
        if let Some(rt) = offsets.right {
            bx -= off(&rt);
        }
    }
    b.rect.x = bx;
    b.rect.y = by;
    b.rect.w = width;

    // what this subtree's absolute boxes wait in: they are taken back below
    let mark = ctx.absolute.len();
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
                        new_flow.push(Flow::Positioned(positioned.len() - 1));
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

    // the floats inside a box that starts a formatting context of its own
    // are nobody else's to keep clear of: they are laid out in a context
    // of their own, put back when the box is done
    let bfc = establishes_bfc(&b.style);
    let outer_floats = if bfc {
        std::mem::take(&mut ctx.floats)
    } else {
        Vec::new()
    };

    if b.style.display.is_table() {
        let inner_h = table::layout_table(b, width, explicit_h, bx, by, ctx);
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
    } else if b.style.display == Display::Grid {
        let inner_h = grid::layout_grid(b, width, explicit_h, bx, by, ctx);
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
    } else if b.style.display == Display::Flex {
        // a flex container has no flow spot for an out-of-flow child: its
        // static position is the corner the items start from
        for out in &mut positioned {
            out.static_pos = Some((b.node_id, 0.0, 0.0));
        }
        let inner_h = flex::layout_flex(b, width, explicit_h, bx, by, ctx);
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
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
        let mut inline_blocks: Vec<LayoutBox> = Vec::new();
        for item in &b.flow {
            match item {
                Flow::Inline(seg) => {
                    let atoms = &b.inline_segments[*seg];
                    let (mut lines, lines_h, mut inline_boxes) = build_lines(
                        atoms,
                        width - marker_w,
                        bx + marker_w,
                        inner_y,
                        &b.style,
                        ctx,
                    );
                    for line in &mut lines {
                        line.y += inner_y;
                    }
                    // the inline-blocks of the segment come down with its lines
                    for r#box in &mut inline_boxes {
                        shift_box(r#box, 0.0, inner_y);
                    }
                    inner_y += lines_h;
                    all_lines.extend(lines);
                    inline_blocks.extend(inline_boxes);
                }
                Flow::Block(ci) => {
                    let (float, clear) = (children[*ci].style.float, children[*ci].style.clear);
                    if float != Float::None {
                        lay_float(
                            &mut children[*ci],
                            float,
                            width,
                            explicit_h,
                            bx,
                            inner_y,
                            ctx,
                        );
                    } else {
                        // `clear`: below the floats that came before it
                        if let Some(below) = ctx.cleared_y(clear) {
                            inner_y = inner_y.max(below);
                        }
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
                // out of the flow: it takes no room, but where it stood is
                // where it goes when no offset says otherwise
                Flow::Positioned(pi) => {
                    let style = &positioned[*pi].style;
                    let margin = style.used_margin();
                    let side = |m: &Option<CalcLength>| {
                        m.as_ref()
                            .map_or(0.0, |m| ctx.resolve_used(m, style.font_size, width))
                    };
                    let at = (
                        b.node_id,
                        side(&margin.left),
                        inner_y - by + side(&margin.top),
                    );
                    positioned[*pi].static_pos = Some(at);
                }
            }
        }
        b.children = children;
        // after the blocks of the flow: painted with them, at their level
        b.children.extend(inline_blocks);
        b.all_lines = all_lines;
        // a picture is as tall as its own size says, in the width it got
        if let Some(pic) = &b.svg {
            if explicit_h.is_none() {
                let own = pic.intrinsic.0 * ctx.scale;
                inner_y = by + pic.intrinsic.1 * ctx.scale * (width / own.max(1e-6));
            }
        }
        // a canvas is as tall as its attribute size says, in the width it got
        if let Some((own_w, own_h)) = b.intrinsic {
            if explicit_h.is_none() {
                let scaled = own_w * ctx.scale;
                inner_y = by + own_h * ctx.scale * (width / scaled.max(1e-6));
            }
        }
        // a box that holds its own floats is as tall as they reach; in any
        // other box they hang below the flow, as they do in a browser
        if bfc {
            if let Some(low) = ctx.floats.iter().map(|f| f.y + f.h).reduce(f32::max) {
                inner_y = inner_y.max(low);
            }
        }
        let inner_h = ctx.clamp_height(b, inner_y - by, explicit_h, width, containing_h);
        b.rect.h = inner_h;
        *y_top +=
            mt + b.border.top + b.padding.top + inner_h + b.padding.bottom + b.border.bottom + mb;
    }

    // what painting needs to know about this box, once its size is final
    b.z_index = z_level(&b.style, false);
    b.clip = clip_rect(b);

    // out-of-flow children: a fixed one against the viewport, at once. An
    // absolute one against its containing block: this box, if it is
    // positioned; otherwise it goes on up with the rest of the subtree's
    let mut absolute = Vec::new();
    for mut pb in positioned {
        if pb.style.position == uf_css::Position::Fixed {
            let vw = ctx.viewport.0 * ctx.scale;
            let vh = ctx.viewport.1 * ctx.scale;
            let mut yy = 0.0;
            layout_box(&mut pb, vw, Some(vh), None, 0.0, &mut yy, ctx);
            apply_offsets(&mut pb, 0.0, 0.0, vw, vh, (0.0, 0.0), ctx);
            ctx.fixed_boxes.push(pb);
        } else {
            absolute.push(pb);
        }
    }
    ctx.absolute.extend(absolute);
    if holds_absolute(&b.style) {
        let of = padding_box(b);
        place_absolute(b, ctx.absolute.split_off(mark), of, ctx);
    }
    if bfc {
        ctx.floats = outer_floats;
    }
    b.scroll_extent = scroll_extent(b);
}

/// Register every link and image of a laid-out subtree (its own lines, then
/// its children) at the positions they ended up at.
fn collect_paintables(b: &LayoutBox, ctx: &mut Ctx) {
    for line in &b.all_lines {
        for run in &line.runs {
            match &run.run {
                Run::Text {
                    node_id, inline, ..
                } => {
                    let rect = Rect {
                        x: run.x,
                        y: line.y,
                        w: run.width,
                        h: line.height,
                    };
                    // hidden text is not a link to follow
                    if let Some(href) = ctx.hrefs.get(node_id).filter(|_| !inline.hidden) {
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
                // an inline-block's own lines and children speak for it
                Run::Box { .. } => {}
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

/// What every line of one block is laid out to.
#[derive(Clone, Copy)]
struct LineRule {
    width: f32,
    /// Where a line of the block starts, beside whatever floats are there.
    x_start: f32,
    /// The least height a line takes: the author's `line-height`.
    lh_min: f32,
    x_height: f32,
    align: TextAlign,
}

/// The line being packed.
#[derive(Default)]
struct Pending {
    runs: Vec<PositionedRun>,
    /// How each run sits on the line: by its shift, or against the finished line.
    aligns: Vec<VAlign>,
    cur_x: f32,
    /// Where this line starts, and how much room it has: the block's width
    /// less what the floats take at its height.
    x0: f32,
    width: f32,
    /// The cursor after the last word, image or inline-block: a space that
    /// trails is not part of what a justified line must stretch.
    content_x: f32,
    /// The tallest run box above the baseline: where the line's baseline is.
    ascent: f32,
    /// The lowest run bottom below the baseline.
    descent: f32,
    /// The tallest line height among the runs.
    tallest: f32,
    /// The run a following space extends: it and the space share an inline element.
    last: Option<(usize, NodeId)>,
    /// The atom before the cursor refused to wrap.
    nowrap_tail: bool,
    /// A preserved space hangs past the right edge: the next word starts a new line.
    hung: bool,
}

impl Pending {
    /// A space of `w` after the element `owner`'s last word extends that
    /// word's background.
    fn extend(&mut self, owner: NodeId, w: f32) {
        if let Some((i, o)) = self.last {
            if o == owner {
                run_inline_mut(&mut self.runs[i]).bg_w += w;
            }
        }
    }

    /// Put the runs with `vertical-align: top`, `middle` or `bottom` where the
    /// line the other runs make leaves them.
    fn place_against_line(&mut self, x_height: f32) {
        let (mut ascent, mut descent) = (0.0f32, 0.0f32);
        for (run, align) in self.runs.iter().zip(&self.aligns) {
            if *align == VAlign::Shifted {
                let (up, down) = run_extent(run);
                ascent = ascent.max(up);
                descent = descent.max(down);
            }
        }
        for (run, align) in self.runs.iter_mut().zip(&self.aligns) {
            let (base, height) = run_box(run);
            let shift = match align {
                // the run's top at the line top, its bottom at the line bottom,
                // or its middle half an x-height above the baseline
                VAlign::Top => ascent - base,
                VAlign::Bottom => height - base - descent,
                VAlign::Middle => (height - 2.0 * base + x_height) / 2.0,
                VAlign::Shifted => continue,
            };
            run_inline_mut(run).shift = shift;
        }
        self.ascent = 0.0;
        self.descent = 0.0;
        for run in &self.runs {
            let (up, down) = run_extent(run);
            self.ascent = self.ascent.max(up);
            self.descent = self.descent.max(down);
        }
    }

    /// Start a line at `y` of a block whose lines begin at the document
    /// `y_doc`: beside the floats that are there at `x_start`, and below
    /// them (moving `y`) when they leave the line no room.
    fn begin(&mut self, y: &mut f32, ctx: &Ctx, y_doc: f32, x_start: f32, width: f32) {
        let mut top = y_doc + *y;
        let (mut left, mut right) = ctx.float_inset(top, x_start, x_start + width);
        while width - left - right < 1.0 {
            let next = ctx
                .floats
                .iter()
                .filter(|f| {
                    top >= f.y && top < f.y + f.h && f.x < x_start + width && f.x + f.w > x_start
                })
                .map(|f| f.y + f.h)
                .fold(f32::INFINITY, f32::min);
            if !next.is_finite() {
                break;
            }
            top = next;
            *y = top - y_doc;
            (left, right) = ctx.float_inset(top, x_start, x_start + width);
        }
        self.x0 = x_start + left;
        self.width = (width - left - right).max(1.0);
    }

    /// End the line: align it and advance `y`. `None` when it holds nothing.
    /// A justified `align` stretches a line that wrapped (`justify`), never
    /// the last line of a block.
    fn take_line(&mut self, y: &mut f32, rule: LineRule, justify: bool) -> Option<LineBox> {
        if self.runs.is_empty() {
            return None;
        }
        if self.aligns.iter().any(|a| *a != VAlign::Shifted) {
            self.place_against_line(rule.x_height);
        }
        let shift = match rule.align {
            TextAlign::Left | TextAlign::Justify => 0.0,
            TextAlign::Center => ((self.width - self.cur_x) / 2.0).max(0.0),
            TextAlign::Right => (self.width - self.cur_x).max(0.0),
        };
        // the room left over on a justified line, shared by the gaps between
        // its runs (a trailing space is not part of what must reach the edge)
        let gaps = self.runs.len().saturating_sub(1);
        let stretch = if justify && rule.align == TextAlign::Justify && gaps > 0 {
            (self.width - self.content_x).max(0.0) / gaps as f32
        } else {
            0.0
        };
        for (i, run) in self.runs.iter_mut().enumerate() {
            run.x += shift + stretch * i as f32;
            // a run whose background covers the space after it grows with it
            if stretch > 0.0 && run.run.inline().bg_w > run.width {
                run_inline_mut(run).bg_w += stretch;
            }
        }
        // every run box fits the line, and so does the author's line-height
        let height = self
            .tallest
            .max(self.ascent + self.descent)
            .max(rule.lh_min);
        let line = LineBox {
            y: *y,
            height,
            baseline: self.ascent,
            runs: std::mem::take(&mut self.runs),
        };
        *y += height;
        *self = Pending::default();
        Some(line)
    }
}

/// A run's box before its baseline shift: the ascent above the baseline, and
/// the height.
fn run_box(run: &PositionedRun) -> (f32, f32) {
    match &run.run {
        Run::Text { shaped, .. } => (shaped.baseline_y, shaped.line_height),
        Run::Image { h, .. } => (*h, *h),
        Run::Box { baseline, h, .. } => (*baseline, *h),
    }
}

/// How far a run reaches above and below the baseline, its shift applied.
fn run_extent(run: &PositionedRun) -> (f32, f32) {
    let (base, height) = run_box(run);
    let shift = run.run.inline().shift;
    ((base + shift).max(0.0), (height - base - shift).max(0.0))
}

fn run_inline_mut(run: &mut PositionedRun) -> &mut InlinePaint {
    match &mut run.run {
        Run::Text { inline, .. } | Run::Image { inline, .. } | Run::Box { inline, .. } => inline,
    }
}

/// Pack atoms into lines of `line_width` that start at `x_start`, on a block
/// whose lines begin at the document `y_doc`; returns the lines, their total
/// height, and the inline-blocks on them, in the order their runs come,
/// placed where those runs are (from a top of 0). A line keeps clear of the
/// floats beside it.
fn build_lines(
    atoms: &[Atom],
    line_width: f32,
    x_start: f32,
    y_doc: f32,
    style: &ComputedStyle,
    ctx: &mut Ctx,
) -> (Vec<LineBox>, f32, Vec<LayoutBox>) {
    // author line-height: minimum line-box height (Number × font, or Length)
    let lh_min = match &style.line_height {
        uf_css::LineHeight::Normal => 0.0,
        uf_css::LineHeight::Number(n) => *n * style.font_size * ctx.scale,
        uf_css::LineHeight::Length(l) => ctx.resolve_len(l, style.font_size, line_width),
    };
    // the block's own font: measures a blank line, and `vertical-align: middle`
    let spec = ctx.spec_for(style);
    let x_height = 0.5 * style.font_size * ctx.scale;
    let rule = LineRule {
        width: line_width,
        x_start,
        lh_min,
        x_height,
        align: style.text_align,
    };
    // a line only wraps when the block's text allows it
    let wraps = style.white_space.wraps();
    let mut pending = Pending::default();
    let mut lines: Vec<LineBox> = Vec::new();
    let mut boxes: Vec<LayoutBox> = Vec::new();
    let mut y = 0.0f32;
    pending.begin(&mut y, ctx, y_doc, x_start, line_width);
    for atom in atoms {
        match atom {
            Atom::Break => {
                let blank = pending.runs.is_empty();
                // the line ends whether or not it holds anything
                flush_into(&mut pending, &mut lines, &mut y, rule, false, ctx, y_doc);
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
                // the next line starts where this one ended
                pending.begin(&mut y, ctx, y_doc, x_start, line_width);
            }
            Atom::Space {
                spec,
                count,
                preserved,
                owner,
                nowrap,
            } => {
                let w = ctx.text.space_width(spec) * *count as f32;
                // a collapsible space at the start of a line (after a break or
                // a wrap) hangs instead of indenting the line
                if !*preserved && pending.runs.is_empty() {
                    continue;
                }
                if *preserved {
                    // a preserved space at the end of a full line hangs: its
                    // background shows, but it is not measured
                    let full = pending.cur_x > 0.0 && pending.cur_x + w > pending.width;
                    if pending.hung || full {
                        if !pending.hung {
                            pending.extend(*owner, w);
                            pending.hung = true;
                        }
                        continue;
                    }
                }
                pending.cur_x += w;
                pending.extend(*owner, w);
                pending.nowrap_tail = *nowrap;
            }
            Atom::Word(word) => {
                // a `nowrap` word sticks to the atom before it from the same element
                let stick = word.nowrap && pending.nowrap_tail;
                let breaks = must_break(&pending, wraps, stick, word.shaped.width, pending.width);
                if breaks {
                    flush_into(&mut pending, &mut lines, &mut y, rule, true, ctx, y_doc);
                }
                let shift = word.inline.shift;
                pending.ascent = pending.ascent.max(word.shaped.baseline_y + shift);
                pending.descent = pending
                    .descent
                    .max(word.shaped.line_height - word.shaped.baseline_y - shift);
                pending.tallest = pending.tallest.max(word.shaped.line_height).max(lh_min);
                let mut inline = word.inline;
                inline.bg_w = word.shaped.width;
                pending.runs.push(PositionedRun {
                    x: pending.x0 + pending.cur_x,
                    width: word.shaped.width,
                    run: Run::Text {
                        shaped: word.shaped.clone(),
                        color: word.color,
                        underline: word.underline,
                        node_id: word.node_id,
                        inline,
                    },
                });
                pending.aligns.push(word.align);
                pending.last = Some((pending.runs.len() - 1, word.owner));
                pending.nowrap_tail = word.nowrap;
                pending.cur_x += word.shaped.width;
                pending.content_x = pending.cur_x;
            }
            Atom::Image {
                node_id,
                src,
                w,
                h,
                inline,
                nowrap,
                align,
                owner,
            } => {
                let img_h = (*h).max(16.0 * ctx.scale);
                let stick = *nowrap && pending.nowrap_tail;
                if must_break(&pending, wraps, stick, *w, pending.width) {
                    flush_into(&mut pending, &mut lines, &mut y, rule, true, ctx, y_doc);
                }
                pending.ascent = pending.ascent.max(img_h + inline.shift);
                pending.descent = pending.descent.max(-(inline.shift));
                pending.tallest = pending.tallest.max(img_h);
                let mut inline = *inline;
                inline.bg_w = *w;
                pending.runs.push(PositionedRun {
                    x: pending.x0 + pending.cur_x,
                    width: *w,
                    run: Run::Image {
                        node_id: *node_id,
                        src: src.clone(),
                        w: *w,
                        h: *h,
                        inline,
                    },
                });
                pending.aligns.push(*align);
                pending.last = Some((pending.runs.len() - 1, *owner));
                pending.nowrap_tail = *nowrap;
                pending.cur_x += *w;
                pending.content_x = pending.cur_x;
            }
            Atom::InlineBox {
                node,
                style: box_style,
                depth,
                align,
                shift,
            } => {
                let Some(laid) = layout_inline_box(node, box_style, *depth, line_width, ctx) else {
                    continue;
                };
                // its side margins take room on the line too
                let bb = laid.border_box();
                let advance = laid.margin.left + bb.w + laid.margin.right;
                if must_break(&pending, wraps, false, advance, pending.width) {
                    flush_into(&mut pending, &mut lines, &mut y, rule, true, ctx, y_doc);
                }
                // after the break, if there was one: where the line starts now
                let x = pending.x0 + pending.cur_x;
                // its baseline sits on the line's, raised or lowered as it says
                let (h, baseline, shift) = (bb.h, inline_baseline(&laid), *shift);
                pending.ascent = pending.ascent.max(baseline + shift);
                pending.descent = pending.descent.max(h - baseline - shift);
                pending.tallest = pending.tallest.max(h);
                let inline = InlinePaint {
                    background: Color::TRANSPARENT,
                    bg_w: 0.0,
                    line_through: false,
                    shift,
                    font_px: 0.0,
                    // the box is painted, or not, by its own visibility
                    hidden: false,
                };
                pending.runs.push(PositionedRun {
                    x,
                    width: advance,
                    run: Run::Box {
                        node_id: node.borrow().id,
                        w: bb.w,
                        h,
                        baseline,
                        inline,
                    },
                });
                pending.aligns.push(*align);
                // a space after it is nobody's to extend
                pending.last = None;
                pending.nowrap_tail = false;
                pending.cur_x += advance;
                pending.content_x = pending.cur_x;
                boxes.push(laid);
            }
        }
    }
    flush_into(&mut pending, &mut lines, &mut y, rule, false, ctx, y_doc);
    // each inline-block goes where its run is: its border box's left past
    // its margin, its baseline (shift applied) on the line's
    let mut boxes = boxes.into_iter();
    let mut placed = Vec::new();
    for line in &lines {
        for run in &line.runs {
            if let Run::Box {
                baseline, inline, ..
            } = &run.run
            {
                let Some(mut r#box) = boxes.next() else {
                    break;
                };
                let bb = r#box.border_box();
                let left = run.x + r#box.margin.left;
                let top = line.y + line.baseline - inline.shift - baseline;
                shift_box(&mut r#box, left - bb.x, top - bb.y);
                placed.push(r#box);
            }
        }
    }
    (lines, y, placed)
}

/// Lay an inline-block out as a block of its own: as wide as it says, or as
/// wide as its content needs within `avail` (it shrinks to fit, as an absolute
/// box with no offsets does), from the containing block's left edge and a
/// top of 0; where its line puts it is decided afterwards. `None` when there
/// is no box to lay out.
fn layout_inline_box(
    node: &NodeRef,
    style: &ComputedStyle,
    depth: u32,
    avail: f32,
    ctx: &mut Ctx,
) -> Option<LayoutBox> {
    let mut b = build_tree(node, Some(style), depth, ctx)?;
    let fit = fitted_width(&b, avail, ctx);
    let mut y = 0.0;
    layout_box(&mut b, avail, None, fit, 0.0, &mut y, ctx);
    Some(b)
}

/// Where the baseline of an inline-block is, from the top of its border box:
/// the baseline of its last line, when it shows its overflow and has a line;
/// otherwise its bottom edge.
fn inline_baseline(b: &LayoutBox) -> f32 {
    let bb = b.border_box();
    match (&b.all_lines.last(), &b.clip) {
        (Some(line), None) => line.y + line.baseline - bb.y,
        _ => bb.h,
    }
}

/// Whether the next atom, `width` wide, has to start a new line: the text
/// wraps, the line has content it does not fit after, and the atom is not
/// glued to what precedes it — or a preserved space is already hanging.
fn must_break(pending: &Pending, wraps: bool, stick: bool, width: f32, line_width: f32) -> bool {
    pending.hung || (wraps && !stick && pending.cur_x > 0.0 && pending.cur_x + width > line_width)
}

/// End the line in `pending`, and start the next one where this one ended,
/// beside the floats that are there.
fn flush_into(
    pending: &mut Pending,
    lines: &mut Vec<LineBox>,
    y: &mut f32,
    rule: LineRule,
    justify: bool,
    ctx: &Ctx,
    y_doc: f32,
) {
    if let Some(line) = pending.take_line(y, rule, justify) {
        lines.push(line);
    } else {
        *pending = Pending::default();
    }
    pending.begin(y, ctx, y_doc, rule.x_start, rule.width);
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
            Run::Image { .. } | Run::Box { .. } => {
                panic!("expected a text run, got an image")
            }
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
            web: None,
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

    #[test]
    fn a_block_level_img_still_draws() {
        // `img { display: block }`: the image is the block's inline content
        let img = element(
            "img",
            &[
                ("src", "pic.png"),
                ("width", "64"),
                ("height", "32"),
                ("style", "display: block; margin: 4px"),
            ],
        );
        let doc = doc_with(&[img]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let img_box = &r.root.unwrap().children[0].children[0];
        // the image run, at the box's content origin, with the margin around
        assert!(
            is_image(&img_box.all_lines[0].runs[0], 64.0, 32.0),
            "a block img draws its picture"
        );
        // and it is registered so the shell fetches it
        assert!(r.images.iter().any(|i| i.src == "pic.png"));
        // the run sits within the img's own border box (the 4px margin
        // between them, wherever the anonymous line puts it)
        let rx = img_box.all_lines[0].runs[0].x;
        let bb = img_box.border_box();
        assert!(
            rx >= bb.x - 0.5 && rx + 64.0 <= bb.x + bb.w + 0.5,
            "run at {rx} outside {bb:?}"
        );
        // and the box is as tall as the image (32): the margins hang around
        // it in the flow
        assert!(img_box.rect.h >= 32.0, "h {}", img_box.rect.h);
    }

    #[test]
    fn a_canvas_is_the_size_its_attributes_say() {
        let mut text = make_text();
        // block canvas with a size: the box is that size
        let c = element(
            "canvas",
            &[
                ("width", "220"),
                ("height", "90"),
                ("style", "display: block"),
            ],
        );
        let doc = doc_with(&[c]);
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let c = &r.root.unwrap().children[0].children[0];
        assert!(
            (c.rect.w - 220.0).abs() < 0.01 && (c.rect.h - 90.0).abs() < 0.01,
            "a canvas's box is its attribute size, got {}x{}",
            c.rect.w,
            c.rect.h
        );
        // no attributes at all, in inline flow: 300 x 150, per the spec
        let c = element("canvas", &[]);
        let doc = doc_with(&[c]);
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let c = &r.root.unwrap().children[0].children[0];
        assert!(
            (c.rect.w - 300.0).abs() < 0.01 && (c.rect.h - 150.0).abs() < 0.01,
            "a canvas with no attributes is 300x150, got {}x{}",
            c.rect.w,
            c.rect.h
        );
        // CSS says otherwise: the CSS wins
        let c = element(
            "canvas",
            &[
                ("width", "220"),
                ("height", "90"),
                ("style", "display: block; width: 110px; height: 45px"),
            ],
        );
        let doc = doc_with(&[c]);
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let c = &r.root.unwrap().children[0].children[0];
        assert!(
            (c.rect.w - 110.0).abs() < 0.01 && (c.rect.h - 45.0).abs() < 0.01,
            "CSS width/height override the attributes, got {}x{}",
            c.rect.w,
            c.rect.h
        );
    }

    #[test]
    fn a_canvas_box_carries_its_drawing_commands() {
        let c = element("canvas", &[("width", "220"), ("height", "90")]);
        let id = c.borrow().id;
        let mut commands = CanvasCommands::new();
        commands.fill_rect(0.0, 0.0, 220.0, 90.0);
        let mut canvases = HashMap::new();
        canvases.insert(id, Rc::new(RefCell::new(commands)));
        let doc = doc_with(&[c]);
        let mut text = make_text();
        let r = layout_with_canvases(
            &doc,
            &[],
            800.0,
            600.0,
            1.0,
            &mut text,
            &HashMap::new(),
            Some(&canvases),
        );
        let c = &r.root.unwrap().children[0].children[0];
        assert!(c.canvas.is_some(), "the canvas's box carries its commands");
        // a canvas that has not drawn yet carries none
        let c = element("canvas", &[("width", "10")]);
        let doc = doc_with(&[c]);
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let c = &r.root.unwrap().children[0].children[0];
        assert!(c.canvas.is_none(), "an undrawn canvas has no commands");
    }
}

/// Lay the floated box `b` out beside the floats already in the context,
/// starting at the flow's `y` (document px), in a block whose content spans
/// `x..x + width`: as wide as its content needs or as it says, at the left
/// or the right edge of the room the other floats leave, and on the
/// context's list of floats from then on. The flow itself does not move.
#[allow(clippy::too_many_arguments)]
fn lay_float(
    b: &mut LayoutBox,
    float: Float,
    width: f32,
    containing_h: Option<f32>,
    x: f32,
    y: f32,
    ctx: &mut Ctx,
) {
    let style = b.style.clone();
    let font = style.font_size;
    let margin = style.used_margin();
    let side =
        |m: &Option<CalcLength>| m.as_ref().map_or(0.0, |m| ctx.resolve_used(m, font, width));
    let (ml, mr, mt) = (side(&margin.left), side(&margin.right), side(&margin.top));
    // `clear` on a float puts it below the floats that came before it
    let mut top = y + mt;
    if let Some(below) = ctx.cleared_y(style.clear) {
        top = top.max(below);
    }
    // shrink to fit: what the content needs, or the `width` it declares
    let fit = fitted_width(b, width, ctx);
    let frame = ctx.frame_width(&style, width);
    let declared = style
        .used_width()
        .map(|w| ctx.resolve_used(&w, font, width))
        .map(|d| {
            if style.box_sizing == BoxSizing::BorderBox {
                d
            } else {
                d + frame
            }
        });
    let border_w = fit.map_or(declared.unwrap_or(0.0), |c| c + frame);
    let outer = border_w + ml + mr;
    let (x0, x1) = (x, x + width);
    let top = ctx.float_spot(top, outer, x0, x1);
    let (left, right) = ctx.float_inset(top, x0, x1);
    let border_x = if float == Float::Left {
        x0 + left + ml
    } else {
        x1 - right - mr - border_w
    };
    let mut scratch = top - mt;
    layout_box(
        b,
        width,
        containing_h,
        fit,
        border_x - ml,
        &mut scratch,
        ctx,
    );
    let bb = b.border_box();
    ctx.floats.push(FloatBox {
        left: float == Float::Left,
        x: bb.x,
        y: bb.y,
        w: bb.w,
        h: bb.h,
    });
}

/// Translate a laid-out subtree (used by column justify, and by the flex
/// container, which lays its items out where they happen to land and moves
/// them into their line afterwards).
fn shift_box(b: &mut LayoutBox, dx: f32, dy: f32) {
    b.rect.x += dx;
    b.rect.y += dy;
    if let Some(clip) = &mut b.clip {
        clip.x += dx;
        clip.y += dy;
    }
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

/// The stacking level of a box: its `z-index` when it is positioned, or a
/// flex item (where `z-index` counts as well); else 0, however it is declared.
fn z_level(style: &ComputedStyle, flex_item: bool) -> i32 {
    let positioned = matches!(
        style.position,
        uf_css::Position::Relative
            | uf_css::Position::Absolute
            | uf_css::Position::Fixed
            | uf_css::Position::Sticky
    );
    match style.z_index {
        ZIndex::Integer(z) if positioned || flex_item => z,
        _ => 0,
    }
}

/// Where a box's `overflow` cuts its content off: its padding box. `None`
/// when neither axis clips; an axis that stays `visible` is unbounded.
fn clip_rect(b: &LayoutBox) -> Option<Rect> {
    let (x_clips, y_clips) = (b.style.overflow_x.clips(), b.style.overflow_y.clips());
    if !x_clips && !y_clips {
        return None;
    }
    let unbounded = |at: f32| (at - CLIP_UNBOUNDED, 2.0 * CLIP_UNBOUNDED);
    let (x, w) = if x_clips {
        (
            b.rect.x - b.padding.left,
            b.rect.w + b.padding.left + b.padding.right,
        )
    } else {
        unbounded(b.rect.x)
    };
    let (y, h) = if y_clips {
        (
            b.rect.y - b.padding.top,
            b.rect.h + b.padding.top + b.padding.bottom,
        )
    } else {
        unbounded(b.rect.y)
    };
    Some(Rect { x, y, w, h })
}

/// Place an out-of-flow box by its offsets against its containing block
/// (the padding box `cx, cy, cw, ch`), shifting the laid-out subtree. The
/// offsets measure to the box's margin edges. An axis with no offset puts
/// the box at `static_pos`: where it stood in the flow it came out of.
fn apply_offsets(
    child: &mut LayoutBox,
    cx: f32,
    cy: f32,
    cw: f32,
    ch: f32,
    static_pos: (f32, f32),
    ctx: &Ctx,
) {
    let off = &child.style.used_offsets();
    let f = child.style.font_size;
    // left/right percentages resolve against the containing block's width,
    // top/bottom against its height
    let res = |c: &CalcLength| ctx.resolve_used(c, f, cw);
    let res_v = |c: &CalcLength| ctx.resolve_used_v(c, f, cw, Some(ch)).unwrap_or(0.0);
    let bb = child.border_box();
    let dx = if let Some(l) = &off.left {
        cx + res(l) + child.margin.left - bb.x
    } else if let Some(r) = &off.right {
        cx + cw - res(r) - child.margin.right - bb.w - bb.x
    } else {
        static_pos.0 - bb.x
    };
    let dy = if let Some(t) = &off.top {
        cy + res_v(t) + child.margin.top - bb.y
    } else if let Some(bt) = &off.bottom {
        cy + ch - res_v(bt) - child.margin.bottom - bb.h - bb.y
    } else {
        static_pos.1 - bb.y
    };
    if dx != 0.0 || dy != 0.0 {
        shift_box(child, dx, dy);
    }
}

/// The box laid out for the element `id` in a laid-out subtree.
fn find_box(b: &LayoutBox, id: NodeId) -> Option<&LayoutBox> {
    if b.node_id == id {
        return Some(b);
    }
    b.children.iter().find_map(|c| find_box(c, id))
}

/// How far down anything in a box tree is drawn: the lowest edge of a
/// border box or of a line, stopping where an `overflow` box cuts it off.
/// `clip` is the band of the page, top to bottom, that the boxes above
/// still show.
fn lowest_edge(b: &LayoutBox, clip: Option<(f32, f32)>) -> f32 {
    // the lowest point of `top..bottom` that `band` still shows
    let seen = |band: Option<(f32, f32)>, top: f32, bottom: f32| -> Option<f32> {
        let end = band.map_or(bottom, |(_, to)| bottom.min(to));
        let start = band.map_or(top, |(from, _)| top.max(from));
        (end > start).then_some(end)
    };
    let bb = b.border_box();
    let Some(mut low) = seen(clip, bb.y, bb.y + bb.h) else {
        return 0.0;
    };
    // from here on, this box's own `overflow` cuts off too
    let inside = match (&b.clip, clip) {
        (Some(c), None) => Some((c.y, c.y + c.h)),
        (Some(c), Some((from, to))) => Some((from.max(c.y), to.min(c.y + c.h))),
        (None, inside) => inside,
    };
    if let Some(line) = b.all_lines.last() {
        if let Some(end) = seen(inside, line.y, line.y + line.height) {
            low = low.max(end);
        }
    }
    for child in &b.children {
        low = low.max(lowest_edge(child, inside));
    }
    low
}

/// Whether absolutely positioned descendants are placed against a box with
/// this style: it is `relative`, `absolute` or `fixed`.
fn holds_absolute(style: &ComputedStyle) -> bool {
    matches!(
        style.position,
        uf_css::Position::Relative
            | uf_css::Position::Absolute
            | uf_css::Position::Fixed
            | uf_css::Position::Sticky
    )
}

/// How far a box's content reaches below the top of its content box, when
/// the box cuts its overflow off vertically; `None` for any other box.
/// Lines and in-flow children count (their margin boxes), and so does the
/// box's bottom padding, as a browser's `scrollHeight` does.
fn scroll_extent(b: &LayoutBox) -> Option<f32> {
    // an axis that stays visible spans the unbounded range
    b.clip.filter(|c| c.h < 2.0 * CLIP_UNBOUNDED).map(|_| {
        let top = b.rect.y;
        let mut bottom = top;
        for line in &b.all_lines {
            bottom = bottom.max(line.y + line.height);
        }
        for child in &b.children {
            let bb = child.border_box();
            bottom = bottom.max(bb.y + bb.h + child.margin.bottom);
        }
        bottom + b.padding.bottom - top
    })
}

/// The padding box of a laid-out box: what its absolutely positioned
/// descendants are placed against, sizes and offsets both.
fn padding_box(b: &LayoutBox) -> Rect {
    Rect {
        x: b.rect.x - b.padding.left,
        y: b.rect.y - b.padding.top,
        w: b.rect.w + b.padding.left + b.padding.right,
        h: b.rect.h + b.padding.top + b.padding.bottom,
    }
}

/// Lay absolutely positioned `boxes` out against their containing block
/// `of` (its padding box), and keep them as `owner`'s children, for
/// painting. In document order: a node's id is given as the node is made,
/// so for what the parser built an order by id is an order by position in
/// the source.
fn place_absolute(owner: &mut LayoutBox, mut boxes: Vec<LayoutBox>, of: Rect, ctx: &mut Ctx) {
    boxes.sort_by_key(|b| b.node_id);
    for mut pb in boxes {
        let fit = fitted_width(&pb, of.w, ctx);
        let mut y_top = of.y;
        layout_box(&mut pb, of.w, Some(of.h), fit, of.x, &mut y_top, ctx);
        // where it stood in the flow, as laid out: from the content corner
        // of the box that flow was in, by now in its final place
        let static_pos = match pb.static_pos {
            Some((parent, x, y)) => {
                let (ox, oy) = if parent == owner.node_id {
                    (owner.rect.x, owner.rect.y)
                } else {
                    find_box(owner, parent)
                        .map_or((owner.rect.x, owner.rect.y), |p| (p.rect.x, p.rect.y))
                };
                (ox + x, oy + y)
            }
            None => (of.x, of.y),
        };
        apply_offsets(&mut pb, of.x, of.y, of.w, of.h, static_pos, ctx);
        owner.children.push(pb);
    }
}

/// The content width to lay an absolutely positioned box out with when it
/// declares none: what its content needs, within the room its offsets and
/// margins leave of a block `containing_w` wide (CSS 2.1, 10.3.7: "shrink
/// to fit"). With both offsets given, it is that room. `None` for a box
/// with a width of its own.
fn fitted_width(b: &LayoutBox, containing_w: f32, ctx: &mut Ctx) -> Option<f32> {
    let style = &b.style;
    if style.used_width().is_some() {
        return None;
    }
    // a picture has a size of its own
    if let Some(pic) = &b.svg {
        return Some(pic.intrinsic.0 * ctx.scale);
    }
    // a canvas too, by its attributes
    if let Some((own_w, _)) = b.intrinsic {
        return Some(own_w * ctx.scale);
    }
    let font = style.font_size;
    let offsets = style.used_offsets();
    let margin = style.used_margin();
    let mut taken = 0.0;
    for length in [&offsets.left, &offsets.right, &margin.left, &margin.right]
        .into_iter()
        .flatten()
    {
        taken += ctx.resolve_used(length, font, containing_w);
    }
    let room = (containing_w - taken).max(0.0);
    let pad = style.used_padding();
    let frame = (style.border_width.left + style.border_width.right) * ctx.scale
        + ctx.resolve_used(&pad.left, font, containing_w)
        + ctx.resolve_used(&pad.right, font, containing_w);
    let widest = if offsets.left.is_some() && offsets.right.is_some() {
        room
    } else {
        max_content_width(b, containing_w, ctx).min(room)
    };
    Some((widest - frame).max(0.0))
}

/// The `max-content` width of a box's border box, estimated from the atoms
/// and children it was built with, before anything is laid out: every line
/// unwrapped, every child as wide as this says it needs. A percentage
/// resolves against `containing_w`, whatever the box's own width turns out
/// to be; inline elements' own padding and borders are not counted.
fn max_content_width(b: &LayoutBox, containing_w: f32, ctx: &mut Ctx) -> f32 {
    let style = &b.style;
    // a table is as wide as its columns together
    if style.display.is_table() {
        return table::intrinsic_width(b, containing_w, true, ctx);
    }
    if style.display == Display::Grid {
        return grid::intrinsic_width(b, containing_w, ctx);
    }
    let font = style.font_size;
    let pad = style.used_padding();
    let frame = (style.border_width.left + style.border_width.right) * ctx.scale
        + ctx.resolve_used(&pad.left, font, containing_w)
        + ctx.resolve_used(&pad.right, font, containing_w);
    if let Some(width) = style.used_width() {
        let declared = ctx.resolve_used(&width, font, containing_w);
        return if style.box_sizing == BoxSizing::BorderBox {
            declared
        } else {
            declared + frame
        };
    }
    let (mut content, mut line): (f32, f32) = (0.0, 0.0);
    for segment in &b.inline_segments {
        for atom in segment {
            match atom {
                Atom::Word(word) => line += word.shaped.width,
                Atom::Image { w, .. } => line += *w,
                // what an inline-block needs is only known once it is laid
                // out, which this is ahead of: it is not counted here
                Atom::InlineBox { .. } => {}
                Atom::Space {
                    spec,
                    count,
                    preserved,
                    ..
                } => {
                    let space = ctx.text.space_width(spec);
                    line += if *preserved {
                        space * *count as f32
                    } else {
                        space
                    };
                }
                Atom::Break => {
                    content = content.max(line);
                    line = 0.0;
                }
            }
        }
        content = content.max(line);
        line = 0.0;
    }
    if let Some(marker) = &b.marker {
        let spec = ctx.spec_for(style);
        let shaped = ctx.text.shape_word(marker, &spec);
        content = content.max(shaped.width + ctx.text.space_width(&spec));
    }
    // a flex row is as wide as its items together, anything else as wide as
    // its widest child

    // (a row that runs the other way still needs the same room)
    let row = style.display == Display::Flex && style.flex_direction.is_row();
    let (mut widest, mut items, mut count): (f32, f32, usize) = (0.0, 0.0, 0);
    for child in &b.children {
        if matches!(
            child.style.position,
            uf_css::Position::Absolute | uf_css::Position::Fixed
        ) {
            continue;
        }
        let child_style = &child.style;
        let child_font = child_style.font_size;
        let child_margin = child_style.used_margin();
        let mut outer = 0.0;
        for length in [&child_margin.left, &child_margin.right]
            .into_iter()
            .flatten()
        {
            outer += ctx.resolve_used(length, child_font, containing_w);
        }
        outer += max_content_width(child, containing_w, ctx);
        count += 1;
        if row {
            items += outer;
        } else {
            widest = widest.max(outer);
        }
    }
    if row {
        if let Some(gap) = style.gap {
            items += ctx.resolve_len(&gap, font, containing_w) * count.saturating_sub(1) as f32;
        }
        widest = widest.max(items);
    }
    frame + content.max(widest)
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

    fn flex_box(r: &LayoutResult) -> &LayoutBox {
        &r.root.as_ref().unwrap().children[0].children[0]
    }

    fn flex_children(r: &LayoutResult) -> &[LayoutBox] {
        &flex_box(r).children
    }

    /// A flex container `style`d its own way, with `children`, in a 400px
    /// window (384px of body content).
    fn flex_with(style: &str, children: &[NodeRef]) -> LayoutResult {
        let flex = Node::element("div");
        if let NodeKind::Element(e) = &mut flex.borrow_mut().kind {
            e.set_attr("style", &format!("display: flex; width: 100%; {style}"));
        }
        for c in children {
            append_child(&flex, c.clone());
        }
        lay_raw(&[flex], 400.0)
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.1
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
    fn flex_items_keep_their_padding_and_border_in_the_row() {
        // an item's declared width is its content: its frame goes after it
        let frame = "padding: 5px; border: 1px solid black";
        let r = lay(
            &[
                div(&format!("width: 60px; {frame}"), "a"),
                div(&format!("width: 60px; {frame}"), "b"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        let (a, b) = (kids[0].border_box(), kids[1].border_box());
        assert!((a.w - 72.0).abs() < 0.01, "border box {a:?}");
        assert!(
            (b.x - (a.x + a.w)).abs() < 0.01,
            "the second starts where the first ends"
        );
        // items that grow share the row with their frames: the two fill it
        // exactly; without `flex-grow` they would hug their text
        let r = lay(
            &[
                div(&format!("{frame}; flex: 1"), "a"),
                div(&format!("{frame}; flex: 1"), "b"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        let (a, b) = (kids[0].border_box(), kids[1].border_box());
        assert!((a.w - 192.0).abs() < 0.01, "half of the row: {a:?}");
        assert!((b.x - (a.x + a.w)).abs() < 0.01, "no overlap: {b:?}");
        assert!(
            (b.x + b.w - (a.x + 384.0)).abs() < 0.01,
            "the row is full: {b:?}"
        );
    }

    #[test]
    fn flex_items_without_a_width_take_what_their_content_needs() {
        let r = lay(&[div("", "a"), div("", "b"), div("", "c")], 400.0);
        let kids = flex_children(&r);
        // as a browser lays them out: each as wide as its word, the next
        // one right after it — the spare room is nobody's
        let w = kids[0].rect.w;
        assert!(w > 0.0 && w < 384.0 / 3.0, "content width {w}");
        assert!((kids[1].rect.x - (kids[0].rect.x + w)).abs() < 0.01);
        assert!((kids[2].rect.x - (kids[1].rect.x + kids[1].rect.w)).abs() < 0.01);
        // growing from a basis of 0, they are equal thirds of the 384 row
        let r = lay(
            &[
                div("flex: 1", "a"),
                div("flex: 1", "b"),
                div("flex: 1", "c"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        let w = kids[0].rect.w;
        assert!((w - 384.0 / 3.0).abs() < 0.01, "a third: {w}");
        assert!((kids[1].rect.x - (kids[0].rect.x + w)).abs() < 0.01);
    }

    #[test]
    fn flex_grow_shares_the_spare_room_by_factor() {
        // 100px of items in a 384px row leaves 284, split 1:3
        let r = lay(
            &[
                div("width: 50px; flex-grow: 1", ""),
                div("width: 50px; flex-grow: 3", ""),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[0].rect.w, 121.0), "{}", kids[0].rect.w);
        assert!(near(kids[1].rect.w, 263.0), "{}", kids[1].rect.w);
        assert!(near(kids[1].rect.x, kids[0].rect.x + 121.0));
        // a factor below one does not fill the row: half of the room, at most
        let r = lay(
            &[
                div("width: 50px; flex-grow: 0.5", ""),
                div("width: 50px", ""),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[0].rect.w, 192.0), "{}", kids[0].rect.w);
        assert!(near(kids[1].rect.x, kids[0].rect.x + 192.0));
    }

    #[test]
    fn flex_shrink_is_scaled_by_the_base_size() {
        // 500px of items in a 384px row: 116 too many, borne in proportion
        // to shrink factor x base size, 300:200
        let r = lay(&[div("width: 300px", ""), div("width: 200px", "")], 400.0);
        let kids = flex_children(&r);
        assert!(near(kids[0].rect.w, 230.4), "{}", kids[0].rect.w);
        assert!(near(kids[1].rect.w, 153.6), "{}", kids[1].rect.w);
        // one that will not shrink leaves it all to the other
        let r = lay(
            &[
                div("width: 300px", ""),
                div("width: 200px; flex-shrink: 0", ""),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[0].rect.w, 184.0), "{}", kids[0].rect.w);
        assert!(near(kids[1].rect.w, 200.0), "{}", kids[1].rect.w);
    }

    #[test]
    fn the_automatic_minimum_holds_an_item_at_its_longest_word() {
        // how wide the word is on its own
        let word = flex_children(&lay(
            &[div("", "Supercalifragilisticexpialidocious")],
            400.0,
        ))[0]
            .rect
            .w;
        assert!(word > 150.0, "the word is wide: {word}");
        // an item with a width of its own is held at that width ...
        let r = lay(
            &[
                div("width: 384px", ""),
                div("width: 100px", "Supercalifragilisticexpialidocious"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[1].rect.w, 100.0), "{}", kids[1].rect.w);
        assert!(near(kids[0].rect.w, 284.0), "{}", kids[0].rect.w);
        // ... one sized by its content at the word itself: the other item
        // gives up all the room
        let r = lay(
            &[
                div("width: 384px", ""),
                div("", "Supercalifragilisticexpialidocious"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[1].rect.w, word), "{} vs {word}", kids[1].rect.w);
        assert!(near(kids[0].rect.w, 384.0 - word), "{}", kids[0].rect.w);
        // `min-width: 0` lets it go narrower and wrap (overflowing its word)
        let r = lay(
            &[
                div("width: 384px", ""),
                div("min-width: 0", "Supercalifragilisticexpialidocious"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        let total = 384.0 + word;
        let shrunk = word * 384.0 / total;
        assert!(
            near(kids[1].rect.w, shrunk),
            "{} vs {shrunk}",
            kids[1].rect.w
        );
    }

    #[test]
    fn flex_basis_is_where_an_item_starts() {
        // the same basis and the same factor: equal shares, whatever the content
        let r = lay(
            &[
                div("flex-basis: 100px; flex-grow: 1", ""),
                div("flex: 1 1 100px", "some words here"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[0].rect.w, 192.0), "{}", kids[0].rect.w);
        assert!(near(kids[1].rect.w, 192.0), "{}", kids[1].rect.w);
        // a basis of 0 grows from nothing: the content does not count
        let r = lay(
            &[div("flex: 1 1 0", ""), div("flex: 1 1 0", "mmmmmmmmmm")],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[0].rect.w, 192.0) && near(kids[1].rect.w, 192.0));
        // a `border-box` basis includes the frame; `none` keeps the content size
        let r = lay(
            &[
                div(
                    "flex: none; box-sizing: border-box; padding: 10px; width: 100px",
                    "",
                ),
                div("flex: none", "mmmmmmmmmm"),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        assert!(near(kids[0].rect.w, 80.0), "{}", kids[0].rect.w);
        let alone = flex_children(&lay(&[div("", "mmmmmmmmmm")], 400.0))[0]
            .rect
            .w;
        assert!(near(kids[1].rect.w, alone));
    }

    #[test]
    fn align_items_places_items_across_the_row() {
        // the row is 100px tall: one item fills it, one sits in the middle,
        // one at the end
        let r = flex_with(
            "height: 100px",
            &[
                div("width: 50px", ""),
                div("width: 50px; height: 20px; align-self: center", ""),
                div("width: 50px; height: 20px; align-self: flex-end", ""),
            ],
        );
        let (top, kids) = (flex_box(&r).rect.y, flex_children(&r));
        assert!(near(kids[0].rect.h, 100.0), "{}", kids[0].rect.h);
        assert!(near(kids[1].rect.y - top, 40.0), "{}", kids[1].rect.y - top);
        assert!(near(kids[2].rect.y - top, 80.0), "{}", kids[2].rect.y - top);
        // on the container, for every item without a say of its own
        let r = flex_with(
            "height: 100px; align-items: center",
            &[div("width: 50px; height: 20px", ""), div("width: 50px", "")],
        );
        let (top, kids) = (flex_box(&r).rect.y, flex_children(&r));
        assert!(near(kids[0].rect.y - top, 40.0));
        let h = kids[1].rect.h;
        assert!(h < 100.0, "not stretched under `center`: {h}");
        assert!(near(kids[1].rect.y - top, (100.0 - h) / 2.0));
        // a margin moves the item in from the edge it is placed at
        let r = flex_with(
            "height: 100px",
            &[div("width: 50px; height: 20px; margin-top: 10px", "")],
        );
        let (top, kids) = (flex_box(&r).rect.y, flex_children(&r));
        assert!(near(kids[0].rect.y - top, 10.0));
        // an `auto` margin takes the room: the item ends up in the middle
        let r = flex_with(
            "height: 100px",
            &[div(
                "width: 50px; height: 20px; margin-top: auto; margin-bottom: auto",
                "",
            )],
        );
        let (top, kids) = (flex_box(&r).rect.y, flex_children(&r));
        assert!(near(kids[0].rect.y - top, 40.0), "{}", kids[0].rect.y - top);
    }

    #[test]
    fn align_items_baseline_lines_the_text_up() {
        // a tall item and a short one: both first lines at the same height
        let r = flex_with(
            "align-items: baseline",
            &[
                div("width: 50px; padding-top: 30px", "mmmm"),
                div("width: 50px", "mmmm"),
            ],
        );
        let kids = flex_children(&r);
        let (a, b) = (&kids[0].all_lines[0], &kids[1].all_lines[0]);
        assert!(
            near(a.y + a.baseline, b.y + b.baseline),
            "{} vs {}",
            a.y + a.baseline,
            b.y + b.baseline
        );
        assert!(
            kids[0].border_box().y < kids[1].border_box().y,
            "the padded one starts higher"
        );
    }

    #[test]
    fn flex_wrap_breaks_the_row_into_lines() {
        // five 150px items with 10px gaps in 384px: two to a line, then one
        let items: Vec<NodeRef> = (0..5)
            .map(|_| div("width: 150px; height: 30px", ""))
            .collect();
        let r = flex_with("gap: 10px; flex-wrap: wrap", &items);
        let kids = flex_children(&r);
        assert!(near(kids[1].rect.x - kids[0].rect.x, 160.0));
        assert!(
            near(kids[2].rect.x, kids[0].rect.x),
            "a new line starts at the edge"
        );
        assert!(
            near(kids[2].rect.y - kids[0].rect.y, 40.0),
            "30 and the 10px gap"
        );
        assert!(near(kids[4].rect.y - kids[0].rect.y, 80.0));
        assert!(near(flex_box(&r).rect.h, 110.0), "{}", flex_box(&r).rect.h);
        // a definite height: the lines start from the top, or the middle
        let r = flex_with(
            "gap: 10px; flex-wrap: wrap; height: 160px; align-content: center",
            &items,
        );
        let (top, kids) = (flex_box(&r).rect.y, flex_children(&r));
        assert!(near(kids[0].rect.y - top, 25.0), "{}", kids[0].rect.y - top);
        assert!(near(kids[4].rect.y - top, 105.0));
        // from the bottom up with `wrap-reverse`: the first line lowest
        let r = flex_with("gap: 10px; flex-wrap: wrap-reverse", &items);
        let kids = flex_children(&r);
        assert!(
            near(kids[0].rect.y - kids[4].rect.y, 80.0),
            "{}",
            kids[0].rect.y - kids[4].rect.y
        );
    }

    #[test]
    fn order_and_reversed_axes_decide_what_comes_first() {
        let r = lay(
            &[
                div("width: 50px; order: 2", ""),
                div("width: 50px; order: 1", ""),
                div("width: 50px", ""),
            ],
            400.0,
        );
        let kids = flex_children(&r);
        let x = |i: usize| kids[i].border_box().x;
        assert!(x(2) < x(1) && x(1) < x(0), "by order, then document order");
        // the main axis runs right to left: the first item is at the right edge
        let r = flex_with(
            "flex-direction: row-reverse",
            &[div("width: 50px", ""), div("width: 100px", "")],
        );
        let (kids, box_) = (flex_children(&r), flex_box(&r).border_box());
        assert!(
            near(kids[0].border_box().x + 50.0, box_.x + box_.w),
            "{}",
            kids[0].border_box().x
        );
        assert!(near(kids[1].border_box().x + 100.0, kids[0].border_box().x));
        // bottom to top: the first item is at the bottom edge
        let r = flex_with(
            "flex-direction: column-reverse; height: 100px",
            &[div("height: 30px", ""), div("height: 30px", "")],
        );
        let (kids, box_) = (flex_children(&r), flex_box(&r).border_box());
        assert!(
            near(kids[0].border_box().y + 30.0, box_.y + box_.h),
            "{}",
            kids[0].border_box().y
        );
        assert!(near(kids[1].border_box().y + 30.0, kids[0].border_box().y));
    }

    #[test]
    fn a_column_grows_downwards() {
        // two items share a 100px column equally from a basis of 0 (`flex: 1`
        // is `1 1 0`): the line of text each holds does not count
        let r = flex_with(
            "flex-direction: column; height: 100px",
            &[div("flex: 1", "mm"), div("flex: 1", "mm")],
        );
        let kids = flex_children(&r);
        let (a, b) = (kids[0].rect.h, kids[1].rect.h);
        assert!(near(a, 50.0) && near(b, 50.0), "{a} + {b}");
        // with `flex: 1 1 auto` the line is where an item starts: each gets
        // half of what is left after both lines
        let line = kids[0].all_lines[0].height;
        let r = flex_with(
            "flex-direction: column; height: 100px",
            &[div("flex: 1 1 0", "mm"), div("flex: 1 1 auto", "mm")],
        );
        let kids = flex_children(&r);
        let (a, b) = (kids[0].rect.h, kids[1].rect.h);
        assert!(near(a + b, 100.0), "{a} + {b}");
        assert!(near(b - a, line), "the line one of them started from");
        assert!(near(kids[1].border_box().y - kids[0].border_box().y, a));
        // across: full width unless the item says otherwise
        assert!(near(kids[0].rect.w, 384.0), "{}", kids[0].rect.w);
        let r = flex_with(
            "flex-direction: column; height: 100px; align-items: flex-start",
            &[div("", "mmmm"), div("flex: 1", "mmmm")],
        );
        let kids = flex_children(&r);
        let hug = flex_children(&lay(&[div("", "mmmm")], 400.0))[0].rect.w;
        assert!(near(kids[0].rect.w, hug), "{} vs {hug}", kids[0].rect.w);
        // an item cannot be shrunk below its content without `min-height: 0`
        let r = flex_with(
            "flex-direction: column; height: 20px",
            &[div("width: 50px", "mm"), div("width: 50px", "mm")],
        );
        let kids = flex_children(&r);
        let line = kids[0].all_lines[0].height;
        assert!(
            near(kids[0].rect.h, line) && near(kids[1].rect.h, line),
            "both keep their line"
        );
        // `min-height: 0` lets them be shrunk: they are placed 10px apart
        // (this engine keeps a box at least as tall as its content, by design)
        let r = flex_with(
            "flex-direction: column; height: 20px",
            &[
                div("width: 50px; min-height: 0", "mm"),
                div("width: 50px; min-height: 0", "mm"),
            ],
        );
        let kids = flex_children(&r);
        assert!(
            near(kids[1].border_box().y - kids[0].border_box().y, 10.0),
            "{}",
            kids[1].border_box().y - kids[0].border_box().y
        );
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
        assert_eq!(style.flex_direction, uf_css::FlexDirection::Column);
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
        // [fixed 100px][as wide as its word][fixed 100px]: the spare room
        // is shared out between the items, the middle one centred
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
            mid.rect.w > 0.0 && mid.rect.w < 184.0,
            "content width {}",
            mid.rect.w
        );
        let spare = 184.0 - mid.rect.w;
        assert!(
            (mid.rect.x - (left.rect.x + 100.0 + spare / 2.0)).abs() < 0.01,
            "the middle child sits in the middle: {}",
            mid.rect.x
        );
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
mod float_tests {
    use super::*;
    use uf_dom::{append_child, append_text, Node, NodeKind};

    fn el(tag: &str, style: &str, text: &str) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            e.set_attr("style", style);
        }
        if !text.is_empty() {
            append_text(&n, text);
        }
        n
    }

    fn lay(children: &[NodeRef]) -> LayoutResult {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for c in children {
            append_child(&body, c.clone());
        }
        let mut text = TextSystem::new();
        layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new())
    }

    /// The box laid out for `node` under `root`.
    fn find<'a>(root: &'a LayoutBox, node: &NodeRef) -> Option<&'a LayoutBox> {
        let id = node.borrow().id;
        let mut found = None;
        root.walk(&mut |b| {
            if b.node_id == id {
                found = Some(b);
            }
        });
        found
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.6
    }

    const WORDS: &str = "one two three four five six seven eight nine ten eleven twelve thirteen";

    #[test]
    fn text_wraps_beside_a_float_and_the_float_leaves_the_flow() {
        // <div style="width: 320px"><span style="float: left; width: 100px; height: 50px"/>
        //   one two three ... </div><p>after</p>
        let float = el("span", "float: left; width: 100px; height: 50px", "");
        let text = el("div", "width: 320px", "");
        append_child(&text, float.clone());
        append_text(&text, WORDS);
        let after = el("p", "", "after");
        let r = lay(&[text.clone(), after.clone()]);
        let root = r.root.as_ref().unwrap();
        let (t, f, a) = (
            find(root, &text).unwrap(),
            find(root, &float).unwrap(),
            find(root, &after).unwrap(),
        );
        let fb = f.border_box();
        assert!(
            close(fb.x, t.rect.x) && close(fb.y, t.rect.y),
            "{fb:?} {:?}",
            t.rect
        );
        assert!(close(fb.w, 100.0) && close(fb.h, 50.0), "{fb:?}");
        // an inline element floated is laid out as a block of its own
        assert_eq!(f.style.display, Display::Block);
        // the lines beside it start after it, the lines below it at the edge
        let lines = &t.all_lines;
        assert!(lines.len() >= 3, "{} lines", lines.len());
        for line in lines {
            let beside = line.y < fb.y + fb.h;
            let x0 = line.runs[0].x;
            assert!(
                if beside {
                    close(x0, fb.x + fb.w)
                } else {
                    close(x0, t.rect.x)
                },
                "line at {} starts at {x0}",
                line.y - t.rect.y
            );
        }
        // a plain block does not hold its floats: what follows sits at once
        // below the text, whatever the float reaches to
        assert!(a.border_box().y >= lines.last().unwrap().y);
    }

    #[test]
    fn a_context_of_its_own_holds_its_floats() {
        // <div style="overflow: hidden"><div style="float: left; height: 50px; width: 40px"/></div>
        let float = el("div", "float: left; height: 50px; width: 40px", "");
        let holder = el("div", "overflow: hidden", "");
        append_child(&holder, float.clone());
        let after = el("p", "", "after");
        let r = lay(&[holder.clone(), after.clone()]);
        let root = r.root.as_ref().unwrap();
        let (h, a) = (find(root, &holder).unwrap(), find(root, &after).unwrap());
        assert!(close(h.rect.h, 50.0), "{}", h.rect.h);
        // (the paragraph's own margin sits between: its margin edge, not its border)
        assert!(close(a.rect.y - a.margin.top, h.rect.y + 50.0));
        // a plain block's floats hang below it, as they do in a browser
        let holder = el("div", "", "");
        append_child(&holder, float.clone());
        let r = lay(&[holder.clone(), after.clone()]);
        let root = r.root.as_ref().unwrap();
        let (h, f, a) = (
            find(root, &holder).unwrap(),
            find(root, &float).unwrap(),
            find(root, &after).unwrap(),
        );
        assert!(close(h.rect.h, 0.0), "{}", h.rect.h);
        assert!(close(f.border_box().y, h.rect.y));
        assert!(
            close(a.rect.y - a.margin.top, h.rect.y),
            "nothing made room for the float"
        );
    }

    #[test]
    fn floats_line_up_and_wrap_onto_the_next_row() {
        // three floats of 150px in a 320px row that holds them, then a right one
        let holder = el("div", "overflow: hidden; width: 320px", "");
        let lefts: Vec<NodeRef> = (0..3)
            .map(|i| {
                el(
                    "div",
                    &format!("float: left; width: 150px; height: {}px", 20 + i * 10),
                    "",
                )
            })
            .collect();
        for l in &lefts {
            append_child(&holder, l.clone());
        }
        let right = el("div", "float: right; width: 60px; height: 30px", "");
        append_child(&holder, right.clone());
        let r = lay(std::slice::from_ref(&holder));
        let root = r.root.as_ref().unwrap();
        let (h, right) = (find(root, &holder).unwrap(), find(root, &right).unwrap());
        let bbs: Vec<Rect> = lefts
            .iter()
            .map(|l| find(root, l).unwrap().border_box())
            .collect();
        assert!(close(bbs[0].x, h.rect.x) && close(bbs[0].y, h.rect.y));
        assert!(close(bbs[1].x, bbs[0].x + bbs[0].w), "beside the first");
        // the third does not fit beside two: below them
        assert!(
            close(bbs[2].x, h.rect.x) && close(bbs[2].y, bbs[0].y + 30.0),
            "{:?}",
            bbs[2]
        );
        // the right one does not fit on the first row either (150 + 150 + 60
        // is more than the row): below it, at the right edge
        let rb = right.border_box();
        assert!(
            close(rb.x + rb.w, h.rect.x + h.rect.w) && close(rb.y, bbs[0].y + 30.0),
            "{rb:?}"
        );
        // the holder is as tall as the floats reach
        assert!(close(h.rect.h, 30.0 + 40.0), "{}", h.rect.h);
    }

    #[test]
    fn clear_puts_a_box_below_the_floats() {
        // <div style="overflow: hidden"><div style="float: left; height: 40px"/>
        //   <div style="clear: both; height: 10px" id="cleared"/></div>
        let float = el("div", "float: left; height: 40px; width: 30px", "");
        let cleared = el("div", "clear: both; height: 10px", "");
        let holder = el("div", "overflow: hidden", "");
        append_child(&holder, float.clone());
        append_child(&holder, cleared.clone());
        let r = lay(std::slice::from_ref(&holder));
        let root = r.root.as_ref().unwrap();
        let (h, f, c) = (
            find(root, &holder).unwrap(),
            find(root, &float).unwrap(),
            find(root, &cleared).unwrap(),
        );
        assert!(close(c.border_box().y, f.border_box().y + 40.0));
        assert!(close(h.rect.h, 50.0), "{}", h.rect.h);
        // without `clear` the box is laid out over the float, from the top
        let plain = el("div", "height: 10px", "");
        let holder = el("div", "overflow: hidden", "");
        append_child(&holder, float.clone());
        append_child(&holder, plain.clone());
        let r = lay(std::slice::from_ref(&holder));
        let root = r.root.as_ref().unwrap();
        let (h, p) = (find(root, &holder).unwrap(), find(root, &plain).unwrap());
        assert!(close(p.border_box().y, h.rect.y));
        assert!(
            close(h.rect.h, 40.0),
            "tall as the float that hangs below the box: {}",
            h.rect.h
        );
    }
}

#[cfg(test)]
mod grid_tests {
    use super::*;
    use uf_dom::{append_child, append_text, Node, NodeKind};

    fn el(tag: &str, style: &str, text: &str) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            e.set_attr("style", style);
        }
        if !text.is_empty() {
            append_text(&n, text);
        }
        n
    }

    /// A grid `style`d its own way holding `items`, in a page 400px wide
    /// (384px of body content).
    fn lay(style: &str, items: &[NodeRef]) -> (LayoutResult, NodeRef) {
        let grid = el("div", &format!("display: grid; {style}"), "");
        for item in items {
            append_child(&grid, item.clone());
        }
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        append_child(&body, grid.clone());
        let mut text = TextSystem::new();
        let r = layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new());
        (r, grid)
    }

    fn find<'a>(root: &'a LayoutBox, node: &NodeRef) -> Option<&'a LayoutBox> {
        let id = node.borrow().id;
        let mut found = None;
        root.walk(&mut |b| {
            if b.node_id == id {
                found = Some(b);
            }
        });
        found
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.2
    }

    #[test]
    fn fr_tracks_share_the_room_by_their_factor() {
        let (r, grid) = lay(
            "width: 300px; grid-template-columns: 1fr 2fr; gap: 10px",
            &[el("div", "", "one"), el("div", "", "two")],
        );
        let root = r.root.as_ref().unwrap();
        let g = find(root, &grid).unwrap();
        let (a, b) = (&g.children[0].border_box(), &g.children[1].border_box());
        // 290px to share, 1 : 2, and the items stretch to their tracks
        assert!(
            near(a.w, 290.0 / 3.0) && near(b.w, 580.0 / 3.0),
            "{a:?} {b:?}"
        );
        assert!(near(b.x, a.x + a.w + 10.0));
        assert!(near(a.x, g.rect.x) && near(g.border_box().w, 300.0));
    }

    #[test]
    fn items_flow_row_by_row_and_stretch_to_their_row() {
        // five items in two columns: the second is tall, so the first row is
        let items = [
            el("div", "", "a"),
            el("div", "height: 50px", "b"),
            el("div", "", "c"),
            el("div", "", "d"),
            el("div", "", "e"),
        ];
        let (r, grid) = lay("grid-template-columns: 100px 100px; gap: 4px", &items);
        let root = r.root.as_ref().unwrap();
        let g = find(root, &grid).unwrap();
        let bb: Vec<Rect> = g.children.iter().map(LayoutBox::border_box).collect();
        assert_eq!(bb.len(), 5);
        assert!(near(bb[0].x, g.rect.x) && near(bb[0].y, g.rect.y));
        assert!(near(bb[1].x, bb[0].x + 104.0) && near(bb[0].w, 100.0) && near(bb[1].w, 100.0));
        // the first item stretches to the row the tall one made ...
        assert!(near(bb[0].h, 50.0), "{}", bb[0].h);
        // ... the third starts the second row, the fifth the third
        assert!(
            near(bb[2].x, bb[0].x) && near(bb[2].y, bb[0].y + 54.0),
            "{:?}",
            bb[2]
        );
        assert!(near(bb[3].x, bb[1].x) && near(bb[3].y, bb[2].y));
        assert!(near(bb[4].y, bb[2].y + bb[2].h + 4.0));
        // and a row of plain text is as tall as its text
        assert!(
            near(bb[2].h, bb[2].h) && bb[2].h > 15.0 && bb[2].h < 30.0,
            "{}",
            bb[2].h
        );
    }

    #[test]
    fn lines_and_spans_place_items() {
        // three columns: one item over all of them, one over two, one auto
        // after it, one on a line of its own
        let items = [
            el("div", "grid-column: 1 / -1", "wide"),
            el("div", "grid-column: span 2", "two"),
            el("div", "", "three"),
            el("div", "grid-column: 2; grid-row: 4", "four"),
        ];
        let (r, grid) = lay("grid-template-columns: repeat(3, 100px)", &items);
        let root = r.root.as_ref().unwrap();
        let g = find(root, &grid).unwrap();
        let bb: Vec<Rect> = g.children.iter().map(LayoutBox::border_box).collect();
        assert!(near(bb[0].w, 300.0), "all three columns: {:?}", bb[0]);
        assert!(
            near(bb[1].w, 200.0) && near(bb[1].x, bb[0].x),
            "{:?}",
            bb[1]
        );
        // the auto item goes on after the spanning one, on its row
        assert!(
            near(bb[2].x, bb[0].x + 200.0) && near(bb[2].y, bb[1].y) && near(bb[2].w, 100.0),
            "{bb:?}"
        );
        // the empty row before line 4 takes no room: the item follows the
        // row above it directly
        assert!(
            near(bb[3].x, bb[0].x + 100.0) && near(bb[3].y, bb[2].y + bb[2].h),
            "{bb:?}"
        );
    }

    #[test]
    fn auto_fill_repeats_as_often_as_the_room_allows() {
        let one = el("div", "", "x");
        let (r, grid) = lay(
            "width: 350px; grid-template-columns: repeat(auto-fill, minmax(100px, 1fr))",
            std::slice::from_ref(&one),
        );
        let root = r.root.as_ref().unwrap();
        let g = find(root, &grid).unwrap();
        // three of at least 100px fit; being `1fr`, they share the full width
        assert!(
            near(g.children[0].border_box().w, 350.0 / 3.0),
            "{}",
            g.children[0].border_box().w
        );
        let (r, grid) = lay(
            "width: 250px; grid-template-columns: repeat(auto-fill, minmax(100px, 1fr))",
            std::slice::from_ref(&one),
        );
        let root = r.root.as_ref().unwrap();
        let g = find(root, &grid).unwrap();
        assert!(
            near(g.children[0].border_box().w, 125.0),
            "{}",
            g.children[0].border_box().w
        );
    }

    #[test]
    fn items_sit_in_their_area_by_align_and_justify() {
        // a 100px square cell with an item of 40px in it
        let items = [
            el("div", "width: 40px; height: 40px", "s"),
            el(
                "div",
                "width: 40px; height: 40px; justify-self: center; align-self: end",
                "se",
            ),
            el(
                "div",
                "width: 40px; height: 40px; justify-self: end; align-self: center",
                "ec",
            ),
        ];
        let (r, grid) = lay(
            "grid-template-columns: 100px; grid-template-rows: repeat(3, 100px); width: 100px",
            &items,
        );
        let root = r.root.as_ref().unwrap();
        let g = find(root, &grid).unwrap();
        let bb: Vec<Rect> = g.children.iter().map(LayoutBox::border_box).collect();
        // a sized item keeps its size, at the start of its area
        assert!(near(bb[0].x, g.rect.x) && near(bb[0].y, g.rect.y) && near(bb[0].w, 40.0));
        assert!(
            near(bb[1].x, g.rect.x + 30.0) && near(bb[1].y, g.rect.y + 160.0),
            "{:?}",
            bb[1]
        );
        assert!(
            near(bb[2].x, g.rect.x + 60.0) && near(bb[2].y, g.rect.y + 230.0),
            "{:?}",
            bb[2]
        );
    }

    #[test]
    fn content_sized_tracks_go_by_their_items() {
        let long = el("div", "", "mmmmmmmmmmmmmmmm");
        let (r, grid) = lay(
            "grid-template-columns: auto 100px; width: 384px",
            &[long.clone(), el("div", "", "b")],
        );
        let root = r.root.as_ref().unwrap();
        let g = find(root, &grid).unwrap();
        let (a, b) = (&g.children[0].border_box(), &g.children[1].border_box());
        assert!(near(b.w, 100.0));
        let spec = FontSpec {
            size_px: 16.0,
            weight: 400,
            italic: false,
            family: uf_text::FamilyKind::Sans,
            web: None,
        };
        let word = TextSystem::new()
            .shape_word("mmmmmmmmmmmmmmmm", &spec)
            .width;
        assert!(
            near(a.w, word) && a.w > 150.0,
            "as wide as its word: {} vs {word}",
            a.w
        );
        assert!(near(b.x, a.x + a.w));
        // without a width of its own, a grid takes the room there is (block-level)
        assert!(near(g.border_box().w, 384.0));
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

    /// The box laid out for `node`, under `root`.
    fn box_of<'a>(root: &'a LayoutBox, node: &NodeRef) -> Option<&'a LayoutBox> {
        let id = node.borrow().id;
        let mut found = None;
        root.walk(&mut |b| {
            if b.node_id == id {
                found = Some(b);
            }
        });
        found
    }

    #[test]
    fn absolute_offsets_position_and_skip_flow() {
        // no positioned ancestor anywhere: the containing block is the initial
        // one, the viewport at the document's origin (the body's margin, or
        // the parent's box, do not come into it)
        let abs = styled_div(
            "position: absolute; top: 40px; left: 100px; width: 50px; height: 20px",
            "abs",
        );
        let flow = plain_div();
        let doc = doc_with(&[abs, flow]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let body = &root.children[0];
        assert_eq!(body.children.len(), 1, "the absolute box is not the body's");
        // laid absolute boxes are appended after the root's in-flow children
        let abs_box = root.children.last().unwrap();
        assert_eq!(abs_box.rect.x, 100.0);
        assert_eq!(abs_box.rect.y, 40.0);
        // the flow sibling is NOT pushed down by the absolute box
        assert_eq!(body.children[0].rect.y, 8.0);
    }

    #[test]
    fn absolute_is_placed_against_the_nearest_positioned_ancestor() {
        // <div style="position: relative; margin-left: 40px; width: 200px; height: 100px; padding: 10px; border: 2px solid">
        //   <div style="width: 150px; height: 50px; margin-left: 20px">
        //     <div style="position: absolute; left: 0; top: 0; width: 50px; height: 20px">
        let abs = styled_div(
            "position: absolute; left: 0; top: 0; width: 50px; height: 20px",
            "",
        );
        let middle = styled_div("width: 150px; height: 50px; margin-left: 20px", "");
        append_child(&middle, abs.clone());
        let outer = styled_div(
            "position: relative; margin-left: 40px; width: 200px; height: 100px; padding: 10px; border: 2px solid black",
            "",
        );
        append_child(&outer, middle.clone());
        let doc = doc_with(std::slice::from_ref(&outer));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let outer_box = box_of(root, &outer).unwrap();
        // the containing block is the outer box's padding box
        assert_eq!(
            (
                outer_box.rect.x - outer_box.padding.left,
                outer_box.rect.y - outer_box.padding.top
            ),
            (8.0 + 40.0 + 2.0, 8.0 + 2.0)
        );
        let middle_box = box_of(root, &middle).unwrap();
        let abs_box = box_of(root, &abs).unwrap();
        assert_eq!(
            (abs_box.rect.x, abs_box.rect.y),
            (50.0, 10.0),
            "the outer padding box's corner, not its parent's"
        );
        // in the box tree it hangs off its containing block, after the flow
        assert!(middle_box.children.is_empty(), "not off its parent");
        assert_eq!(outer_box.children.len(), 2);
        assert!(std::ptr::eq(outer_box.children.last().unwrap(), abs_box));
        // the box it came from is where the flow puts it
        assert!((middle_box.rect.x - (50.0 + 10.0 + 20.0)).abs() < 0.01);
    }

    #[test]
    fn absolute_with_no_width_fits_its_content_or_the_room_it_has() {
        // <div style="position: absolute; left: 260px; top: 12px; padding: 4px 8px">ABS badge</div>
        let badge = styled_div(
            "position: absolute; left: 260px; top: 12px; padding: 4px 8px",
            "ABS badge",
        );
        let doc = doc_with(std::slice::from_ref(&badge));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let badge_box = box_of(r.root.as_ref().unwrap(), &badge).unwrap();
        // `left` places the border edge
        let x = badge_box.border_box().x;
        let w = badge_box.rect.w;
        assert!((x - 260.0).abs() < 0.01, "x {x}");
        // as wide as its one line, and no wider: not stretched across the page
        let last = badge_box.all_lines[0].runs.last().unwrap();
        let extent = last.x + last.width - badge_box.rect.x;
        assert!((w - extent).abs() < 1.0, "width {w}, line {extent}");
        assert!(w < 120.0, "width {w}");
        assert_eq!(badge_box.padding.left, 8.0);

        // a declared width is kept; between two offsets the box is stretched
        let declared = styled_div("position: absolute; left: 100px; width: 300px", "x");
        let stretched = styled_div("position: absolute; left: 100px; right: 50px", "x");
        // more content than the room its offset leaves: it wraps, inside the room
        let long = styled_div(
            "position: absolute; left: 700px",
            "one two three four five six seven eight nine ten",
        );
        let doc = doc_with(&[declared.clone(), stretched.clone(), long.clone()]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        assert_eq!(box_of(root, &declared).unwrap().rect.w, 300.0);
        assert_eq!(box_of(root, &stretched).unwrap().rect.w, 800.0 - 150.0);
        let long_box = box_of(root, &long).unwrap();
        assert!(
            (long_box.rect.w - 100.0).abs() < 0.01,
            "{:?}",
            long_box.rect
        );
        assert!(long_box.all_lines.len() > 1, "it wrapped");

        // a block inside takes the fitted width with it
        let inner = styled_div("", "short");
        let menu = styled_div(
            "position: absolute; left: 20px; border: 1px solid black",
            "",
        );
        append_child(&menu, inner.clone());
        let doc = doc_with(std::slice::from_ref(&menu));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let menu_box = box_of(root, &menu).unwrap();
        let inner_box = box_of(root, &inner).unwrap();
        let last = inner_box.all_lines[0].runs.last().unwrap();
        let extent = last.x + last.width - inner_box.rect.x;
        assert!(
            (menu_box.rect.w - extent).abs() < 1.0,
            "{:?}",
            menu_box.rect
        );
    }

    #[test]
    fn content_below_the_flow_extends_the_scrollable_height() {
        // an absolute box well below the flow, and a line spilling out of a
        // box too short for it
        let abs = styled_div("position: absolute; top: 500px; height: 20px", "");
        let short = styled_div("height: 10px", "one two three");
        let doc = doc_with(&[abs, short.clone()]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        assert!(
            (r.content_height - 520.0).abs() < 0.01,
            "{}",
            r.content_height
        );
        // the line counts where it is seen ...
        let doc = doc_with(std::slice::from_ref(&short));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let line_bottom = 8.0 + 10.0 + 2.0;
        assert!(r.content_height > line_bottom, "{}", r.content_height);
        // ... and not where an overflow box cuts it off
        let cut = styled_div("height: 10px; overflow: hidden", "one two three");
        let doc = doc_with(std::slice::from_ref(&cut));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        assert!(
            (r.content_height - (8.0 + 10.0 + 8.0)).abs() < 0.01,
            "{}",
            r.content_height
        );
    }

    #[test]
    fn absolute_boxes_keep_document_order_in_their_containing_block() {
        // <div style="position: relative">
        //   <div style="position: absolute" id=a1>
        //   <div><div style="position: absolute" id=a2></div>
        //   <div style="position: absolute" id=a3>
        let a1 = styled_div("position: absolute", "a1");
        let a2 = styled_div("position: absolute", "a2");
        let middle = Node::element("div");
        append_child(&middle, a2.clone());
        let a3 = styled_div("position: absolute", "a3");
        let outer = styled_div("position: relative", "");
        for kid in [&a1, &middle, &a3] {
            append_child(&outer, kid.clone());
        }
        let doc = doc_with(std::slice::from_ref(&outer));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let ids: Vec<NodeId> = box_of(root, &outer)
            .unwrap()
            .children
            .iter()
            .map(|b| b.node_id)
            .collect();
        let id = |n: &NodeRef| n.borrow().id;
        assert_eq!(
            ids,
            vec![id(&middle), id(&a1), id(&a2), id(&a3)],
            "the in-flow box, then the absolute ones in document order"
        );
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.05
    }

    #[test]
    fn an_absolute_box_without_an_offset_sits_where_the_flow_would_put_it() {
        // <div style="position: relative">
        //   <div style="height: 30px"></div>
        //   <div style="position: absolute; margin-top: 10px">abs</div>
        //   <div style="height: 50px"></div>
        let first = styled_div("height: 30px", "");
        let abs = styled_div("position: absolute; margin-top: 10px", "abs");
        let last = styled_div("height: 50px", "");
        let outer = styled_div("position: relative", "");
        for kid in [&first, &abs, &last] {
            append_child(&outer, kid.clone());
        }
        let doc = doc_with(std::slice::from_ref(&outer));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let (outer, first, abs, last) = (
            box_of(root, &outer).unwrap(),
            box_of(root, &first).unwrap(),
            box_of(root, &abs).unwrap(),
            box_of(root, &last).unwrap(),
        );
        let (at, bb) = (abs.border_box(), first.border_box());
        assert!(
            near(at.y, bb.y + 40.0),
            "below the first box, by its margin: {} vs {}",
            at.y,
            bb.y + 40.0
        );
        assert!(near(at.x, outer.rect.x), "at the left edge of the content");
        // the flow closed over it: the last box follows the first directly
        assert!(near(last.rect.y, first.rect.y + 30.0));
    }

    #[test]
    fn a_static_position_reaches_through_the_boxes_in_between() {
        // <div style="position: relative">
        //   <div style="margin-top: 20px"><p>line<div style="position: absolute; left: 5px">abs</div></p></div>
        let abs = styled_div("position: absolute; left: 5px", "abs");
        let p = Node::element("p");
        append_text(&p, "line");
        append_child(&p, abs.clone());
        let middle = styled_div("margin-top: 20px", "");
        append_child(&middle, p.clone());
        let outer = styled_div("position: relative", "");
        append_child(&outer, middle.clone());
        let doc = doc_with(std::slice::from_ref(&outer));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let (outer, p, abs) = (
            box_of(root, &outer).unwrap(),
            box_of(root, &p).unwrap(),
            box_of(root, &abs).unwrap(),
        );
        // the containing block is the outer box (so `left` is from it), but
        // where it stands is inside the <p>, after its line of text
        let at = abs.border_box();
        assert!(near(at.x, outer.rect.x + 5.0), "{}", at.x);
        assert!(
            near(at.y, p.rect.y + p.all_lines[0].height),
            "{} vs {}",
            at.y,
            p.rect.y + p.all_lines[0].height
        );
    }

    #[test]
    fn a_sticky_box_sticks_within_its_section() {
        // <div style="height: 400px">              the section
        //   <div style="height: 300px"/>           room above it
        //   <div style="position: sticky; top: 10px; height: 30px" id=s/>
        //   <div style="height: 300px"/>
        // </div>
        let section = styled_div("height: 400px", "");
        let bar = styled_div("position: sticky; top: 10px; height: 30px", "");
        for kid in [
            styled_div("height: 300px", ""),
            bar.clone(),
            styled_div("height: 300px", ""),
        ] {
            append_child(&section, kid);
        }
        let doc = doc_with(std::slice::from_ref(&section));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let (s, section) = (box_of(root, &bar).unwrap(), box_of(root, &section).unwrap());
        // in the flow, where it stands: nothing moves it
        let (top, h) = (s.border_box().y, s.border_box().h);
        assert!((top - section.rect.y - 300.0).abs() < 0.01);
        let sticky = s.sticky.expect("marked as sticky");
        assert_eq!(
            (sticky.port_top, sticky.port_h),
            (0.0, 600.0),
            "the page is its port"
        );
        assert!((sticky.room_top - section.rect.y).abs() < 0.01);
        let shift = |scroll: f32| sticky.shift(top, h, scroll, 0.0);
        assert_eq!(shift(0.0), 0.0);
        assert_eq!(shift(100.0), 0.0, "not yet at the top edge");
        // 10px below the top of the page once it would go past it ...
        assert!((shift(300.0) - 2.0).abs() < 0.01, "{}", shift(300.0));
        assert!((shift(500.0) - 202.0).abs() < 0.01, "{}", shift(500.0));
        // ... and no further than the bottom of the section it is in
        let most = section.rect.y + section.rect.h - 30.0 - top;
        assert!(
            (shift(600.0) - most).abs() < 0.01,
            "{} vs {most}",
            shift(600.0)
        );
        assert!((shift(900.0) - most).abs() < 0.01);
        // a box whose parent is no taller than itself has nowhere to go: the
        // room it may move in is the box it is in
        let tight = styled_div("height: 20px", "");
        append_child(&tight, bar.clone());
        let doc = doc_with(std::slice::from_ref(&tight));
        let r = layout(
            &doc,
            &[],
            800.0,
            600.0,
            1.0,
            &mut TextSystem::new(),
            &HashMap::new(),
        );
        let s = box_of(r.root.as_ref().unwrap(), &bar).unwrap();
        assert_eq!(
            s.sticky.unwrap().shift(s.border_box().y, 30.0, 500.0, 0.0),
            0.0
        );
        // in a tall one, `top: 0` holds it at the top of the page from the moment
        // the scroll reaches it
        let tall = styled_div("height: 600px", "");
        append_child(&tall, bar.clone());
        let doc = doc_with(std::slice::from_ref(&tall));
        let r = layout(
            &doc,
            &[],
            800.0,
            600.0,
            1.0,
            &mut TextSystem::new(),
            &HashMap::new(),
        );
        let s = box_of(r.root.as_ref().unwrap(), &bar).unwrap();
        let sticky = s.sticky.unwrap();
        let top = s.border_box().y;
        // (its `top` is 10px: it keeps that far below the page's top edge)
        assert!((sticky.shift(top, 30.0, 100.0, 0.0) - (110.0 - top)).abs() < 0.01);
    }

    #[test]
    fn absolute_offsets_measure_to_the_margin_edges() {
        // <div style="position: relative; width: 200px; height: 100px">
        //   <div style="position: absolute; top: 10px; left: 20px; margin: 5px"></div>
        //   <div style="position: absolute; bottom: 10px; right: 20px; margin: 5px; height: 20px"></div>
        let corner = styled_div("position: absolute; top: 10px; left: 20px; margin: 5px", "");
        let far = styled_div(
            "position: absolute; bottom: 10px; right: 20px; margin: 5px; height: 20px",
            "",
        );
        let outer = styled_div("position: relative; width: 200px; height: 100px", "");
        for kid in [&corner, &far] {
            append_child(&outer, kid.clone());
        }
        let doc = doc_with(std::slice::from_ref(&outer));
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        let root = r.root.as_ref().unwrap();
        let (o, c, f) = (
            box_of(root, &outer).unwrap(),
            box_of(root, &corner).unwrap().border_box(),
            box_of(root, &far).unwrap().border_box(),
        );
        assert!(
            near(c.x, o.rect.x + 25.0) && near(c.y, o.rect.y + 15.0),
            "{c:?}"
        );
        assert!(
            near(f.x + f.w, o.rect.x + 200.0 - 25.0) && near(f.y + f.h, o.rect.y + 100.0 - 15.0),
            "{f:?}"
        );
    }

    #[test]
    fn absolute_inside_a_fixed_box_is_placed_against_it() {
        // <div style="position: fixed; top: 0; left: 0; width: 100px; height: 100px">
        //   <div style="position: absolute; right: 0; bottom: 0; width: 20px; height: 10px">
        let abs = styled_div(
            "position: absolute; right: 0; bottom: 0; width: 20px; height: 10px",
            "",
        );
        let bar = styled_div(
            "position: fixed; top: 0; left: 0; width: 100px; height: 100px",
            "",
        );
        append_child(&bar, abs.clone());
        let doc = doc_with(&[bar, plain_div()]);
        let mut text = make_text();
        let r = layout(&doc, &[], 800.0, 600.0, 1.0, &mut text, &HashMap::new());
        assert_eq!(r.fixed.len(), 1);
        assert_eq!(r.fixed[0].children.len(), 1, "it is the fixed box's child");
        let abs_box = &r.fixed[0].children[0];
        assert!(
            ((abs_box.rect.x + abs_box.rect.w) - 100.0).abs() < 0.01
                && ((abs_box.rect.y + abs_box.rect.h) - 100.0).abs() < 0.01,
            "{:?}",
            abs_box.rect
        );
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
        // no positioned ancestor: the initial containing block, the viewport
        let abs_box = r.root.as_ref().unwrap().children.last().unwrap();
        assert!(
            (abs_box.rect.x + abs_box.rect.w - (800.0 - 10.0)).abs() < 0.01,
            "{:?}",
            abs_box.rect
        );
        assert!(
            (abs_box.rect.y + abs_box.rect.h - (600.0 - 10.0)).abs() < 0.01,
            "{:?}",
            abs_box.rect
        );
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

        // absolute top: 50% inside a 100px *positioned* parent (its
        // containing block) = 50px down
        let abs = styled_div("position: absolute; top: 50%; left: 0; width: 10px", "");
        let outer = styled_div("position: relative; height: 100px", "");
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
            .stack_size(16 * 1024 * 1024)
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

/// Geometry of the properties this engine gained: `box-sizing`, `calc()`,
/// min/max-height, visibility, overflow, z-index, the `white-space` modes, and
/// what inline runs carry for the renderer.
#[cfg(test)]
mod css_layout_tests {
    use super::*;
    use uf_css::{BoxSizing, GradientDirection, Visibility};
    use uf_dom::{append_child, append_text, Node, NodeKind};

    fn make_text() -> TextSystem {
        TextSystem::new()
    }

    /// `html > body` with `children` in the body.
    fn doc_with(children: &[&NodeRef]) -> NodeRef {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for c in children {
            append_child(&body, NodeRef::clone(c));
        }
        doc
    }

    /// An element with a `style` attribute.
    fn styled(tag: &str, style: &str) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            e.set_attr("style", style);
        }
        n
    }

    /// An element with `attrs`.
    fn el(tag: &str, attrs: &[(&str, &str)]) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            for (k, v) in attrs {
                e.set_attr(k, v);
            }
        }
        n
    }

    /// An element holding `text`.
    fn with_text(node: &NodeRef, text: &str) -> NodeRef {
        append_text(node, text);
        node.clone()
    }

    /// Lay the document out at `width` under one author sheet.
    fn lay(doc: &NodeRef, width: f32, text: &mut TextSystem, css: &str) -> LayoutResult {
        let sheet = Stylesheet::parse(css);
        layout(doc, &[&sheet], width, 600.0, 1.0, text, &HashMap::new())
    }

    /// The box laid out for the element `node`.
    fn box_of<'a>(r: &'a LayoutResult, node: &NodeRef) -> Option<&'a LayoutBox> {
        let id = node.borrow().id;
        let mut found = None;
        r.root.as_ref()?.walk(&mut |b| {
            if b.node_id == id {
                found = Some(b);
            }
        });
        found
    }

    /// The text runs of a box, line by line flattened: (x, width, paint data).
    fn words(b: &LayoutBox) -> Vec<(f32, f32, InlinePaint)> {
        b.all_lines
            .iter()
            .flat_map(|line| line.runs.iter())
            .filter_map(|run| match &run.run {
                Run::Text { .. } => Some((run.x, run.width, *run.run.inline())),
                Run::Image { .. } | Run::Box { .. } => None,
            })
            .collect()
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn border_box_sizes_include_padding_and_border() {
        // <div style="box-sizing: border-box; width: 200px; height: 100px;
        //              padding: 20px; border: 5px solid black">
        let d = styled(
            "div",
            "box-sizing: border-box; width: 200px; height: 100px; padding: 20px; border: 5px solid black",
        );
        let r = lay(&doc_with(&[&d]), 800.0, &mut make_text(), "");
        let d = box_of(&r, &d).unwrap();
        assert_eq!(d.style.box_sizing, BoxSizing::BorderBox);
        assert_eq!(d.rect.w, 200.0 - 40.0 - 10.0);
        assert_eq!(d.rect.h, 100.0 - 40.0 - 10.0);
        assert_eq!(d.border_box().w, 200.0);
        assert_eq!(d.border_box().h, 100.0);

        // the initial `content-box` adds the frame to the declared size instead
        let d = styled(
            "div",
            "width: 200px; height: 100px; padding: 20px; border: 5px solid black",
        );
        let r = lay(&doc_with(&[&d]), 800.0, &mut make_text(), "");
        let d = box_of(&r, &d).unwrap();
        assert_eq!(d.rect.w, 200.0);
        assert_eq!(d.border_box().w, 250.0);

        // a frame wider than the size leaves no content, never a negative one
        let d = styled("div", "box-sizing: border-box; width: 10px; padding: 20px");
        let r = lay(&doc_with(&[&d]), 800.0, &mut make_text(), "");
        assert_eq!(box_of(&r, &d).unwrap().rect.w, 0.0);

        // min/max-width are border-box sizes too
        let d = styled(
            "div",
            "box-sizing: border-box; max-width: 100px; padding: 10px",
        );
        let r = lay(&doc_with(&[&d]), 800.0, &mut make_text(), "");
        assert_eq!(box_of(&r, &d).unwrap().rect.w, 80.0);

        // a percentage, and centering by auto margins: the border box is centered
        let d = styled(
            "div",
            "box-sizing: border-box; width: 50%; padding: 16px; margin: 0 auto",
        );
        let r = lay(&doc_with(&[&d]), 800.0, &mut make_text(), "");
        let d = box_of(&r, &d).unwrap();
        assert_eq!(d.rect.w, 392.0 - 32.0);
        assert_eq!(d.border_box().w, 392.0);
        assert_eq!(d.border_box().x, 8.0 + (784.0 - 392.0) / 2.0);
    }

    #[test]
    fn calc_resolves_against_the_containing_block() {
        // the body's content box is 784 wide
        let d = styled(
            "div",
            "width: calc(100% - 40px); margin-left: calc(1em + 10px); \
             padding-right: calc(50% - 300px); font-size: 20px",
        );
        let r = lay(&doc_with(&[&d]), 800.0, &mut make_text(), "");
        let d = box_of(&r, &d).unwrap();
        assert!(close(d.rect.w, 784.0 - 40.0));
        assert!(close(d.margin.left, 20.0 + 10.0));
        assert!(close(d.padding.right, 392.0 - 300.0));
        assert!(close(d.rect.x, 8.0 + 30.0));

        // heights: a percentage is of a definite containing height, and
        // `auto` below an indefinite one
        let inner = styled("div", "height: calc(50% - 20px)");
        let outer = with_text(&styled("div", "height: 400px"), "");
        append_child(&outer, inner.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut make_text(), "");
        assert_eq!(box_of(&r, &inner).unwrap().rect.h, 180.0);
        let inner = with_text(&styled("div", "height: calc(50% - 20px)"), "x");
        let outer = Node::element("div");
        append_child(&outer, inner.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut make_text(), "");
        assert!(box_of(&r, &inner).unwrap().rect.h > 10.0); // its text's height
                                                            // a sum without a percentage needs no containing height
        let inner = styled("div", "height: calc(100px + 1em)");
        let outer = Node::element("div");
        append_child(&outer, inner.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut make_text(), "");
        assert_eq!(box_of(&r, &inner).unwrap().rect.h, 116.0);

        // a relative offset by calc()
        let rel = styled(
            "div",
            "position: relative; top: calc(50% - 10px); left: calc(1rem + 4px)",
        );
        let outer = styled("div", "height: 200px");
        append_child(&outer, rel.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut make_text(), "");
        let rel = box_of(&r, &rel).unwrap();
        assert!(close(rel.rect.y, 8.0 + 90.0));
        assert!(close(rel.rect.x, 8.0 + 20.0));
    }

    #[test]
    fn min_and_max_height_clamp_the_content_height() {
        let mut text = make_text();
        // a short box grows to `min-height`
        let d = with_text(&styled("div", "min-height: 120px"), "x");
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        assert_eq!(box_of(&r, &d).unwrap().rect.h, 120.0);

        // a tall box stops at `max-height`; its content is laid out regardless
        let d = with_text(
            &styled("div", "max-height: 30px"),
            "one two three four five six seven eight nine ten eleven twelve",
        );
        let r = lay(&doc_with(&[&d]), 200.0, &mut text, "");
        let b = box_of(&r, &d).unwrap();
        assert!(b.all_lines.len() > 1);
        assert_eq!(b.rect.h, 30.0);
        let last = b.all_lines.last().unwrap();
        assert!(
            last.y + last.height > b.rect.y + b.rect.h,
            "the text overflows"
        );

        // `min-height` wins over `max-height`; `height` is a floor
        for (style, want) in [
            ("min-height: 80px; max-height: 40px", 80.0),
            ("height: 50px; min-height: 80px", 80.0),
            ("height: 50px; max-height: 30px", 30.0),
            ("max-height: none", 0.0),
        ] {
            let d = styled("div", style);
            let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
            assert_eq!(box_of(&r, &d).unwrap().rect.h, want, "{style}");
        }

        // a percentage is of a definite containing height ...
        let inner = styled("div", "min-height: 50%");
        let outer = styled("div", "height: 400px");
        append_child(&outer, inner.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut text, "");
        assert_eq!(box_of(&r, &inner).unwrap().rect.h, 200.0);
        // ... where `max-height` only ever makes a box shorter
        let inner = styled("div", "height: 300px; max-height: 25%");
        let outer = styled("div", "height: 400px");
        append_child(&outer, inner.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut text, "");
        assert_eq!(box_of(&r, &inner).unwrap().rect.h, 100.0);
        // ... and ignored below an indefinite one
        let inner = styled("div", "height: 300px; max-height: 50%");
        let outer = Node::element("div");
        append_child(&outer, inner.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut text, "");
        assert_eq!(box_of(&r, &inner).unwrap().rect.h, 300.0);

        // the next box moves down by the clamped height
        let tall = with_text(&styled("div", "min-height: 90px"), "x");
        let after = with_text(&styled("p", ""), "after");
        let r = lay(&doc_with(&[&tall, &after]), 800.0, &mut text, "");
        let (tall, after) = (box_of(&r, &tall).unwrap(), box_of(&r, &after).unwrap());
        assert!(close(after.rect.y - after.margin.top, tall.rect.y + 90.0));
    }

    #[test]
    fn visibility_hidden_is_laid_out_and_only_not_painted() {
        let mut text = make_text();
        // <div style="visibility: hidden; width: 100px; height: 50px">text<p>child</p></div>,
        // and the same box shown, to measure it against
        let hidden = with_text(
            &styled("div", "visibility: hidden; width: 100px; height: 50px"),
            "text",
        );
        append_child(&hidden, with_text(&Node::element("p"), "child"));
        let twin = with_text(&styled("div", "width: 100px; height: 50px"), "text");
        append_child(&twin, with_text(&Node::element("p"), "child"));
        let after = with_text(&styled("p", ""), "after");
        let r = lay(&doc_with(&[&hidden, &twin, &after]), 800.0, &mut text, "");
        let b = box_of(&r, &hidden).unwrap();
        assert_eq!(b.style.visibility, Visibility::Hidden);
        // laid out as anything else, as a browser does: its text is on a
        // line, its child has a box of its own
        assert_eq!(b.all_lines.len(), 1);
        assert_eq!(b.children.len(), 1);
        // ... the line's run says it is hidden: nothing of it is painted
        assert!(b.all_lines[0].runs.iter().all(|r| r.run.inline().hidden));
        assert_eq!(b.children[0].style.visibility, Visibility::Hidden);
        // ... to the size its shown twin has (here more than the 50px it
        // asked for: what it holds is taller)
        let twin = box_of(&r, &twin).unwrap();
        assert!(b.rect.h > 50.0, "{}", b.rect.h);
        assert!(close(b.rect.w, twin.rect.w) && close(b.rect.h, twin.rect.h));
        // ... and the box keeps its space
        let after = box_of(&r, &after).unwrap();
        assert!(close(
            after.rect.y - after.margin.top,
            twin.rect.y + twin.rect.h
        ));

        // without a size it is as tall as what it holds, a shown one's twin
        let hidden = with_text(&styled("div", "visibility: hidden; padding: 6px"), "text");
        let shown = with_text(&styled("div", "padding: 6px"), "text");
        let r = lay(&doc_with(&[&hidden, &shown]), 800.0, &mut text, "");
        let (hidden, shown) = (box_of(&r, &hidden).unwrap(), box_of(&r, &shown).unwrap());
        assert!(hidden.rect.h > 0.0);
        assert!(close(hidden.rect.h, shown.rect.h));
        assert!(close(hidden.border_box().h, shown.border_box().h));
        // `collapse` hides the same way
        let hidden = with_text(&styled("div", "visibility: collapse"), "text");
        let r = lay(&doc_with(&[&hidden]), 800.0, &mut text, "");
        assert!(box_of(&r, &hidden).unwrap().all_lines[0]
            .runs
            .iter()
            .all(|r| r.run.inline().hidden));

        // an inline element keeps its words' room on the line, hidden
        let p = Node::element("p");
        append_text(&p, "aa ");
        append_child(
            &p,
            with_text(&styled("span", "visibility: hidden"), "hidden"),
        );
        append_text(&p, " bb");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let first = words(box_of(&r, &p).unwrap());
        assert_eq!(first.len(), 3, "`aa`, `hidden`, `bb`");
        assert!(!first[0].2.hidden && first[1].2.hidden && !first[2].2.hidden);
        // the hidden word's room is kept: it is as wide as ever, and `bb`
        // starts after it
        assert!(first[1].1 > 20.0, "{}", first[1].1);
        assert!(first[2].0 >= first[1].0 + first[1].1);

        // what says `visible` inside a hidden element is shown after all
        let outer = with_text(&styled("span", "visibility: hidden"), "x");
        append_child(
            &outer,
            with_text(&styled("span", "visibility: visible"), "y"),
        );
        let p = Node::element("p");
        append_child(&p, outer);
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let runs = words(box_of(&r, &p).unwrap());
        assert_eq!(runs.len(), 2);
        assert!(runs[0].2.hidden, "the hidden element's own word");
        assert!(!runs[1].2.hidden, "the one that opted back in");
    }

    #[test]
    fn overflow_records_the_padding_box_clip() {
        let mut text = make_text();
        // nothing clips by default
        let d = with_text(&styled("div", ""), "x");
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        assert!(box_of(&r, &d).unwrap().clip.is_none());

        let d = styled(
            "div",
            "overflow: hidden; width: 200px; height: 100px; padding: 10px; border: 4px solid black",
        );
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        let b = box_of(&r, &d).unwrap();
        let clip = b.clip.unwrap();
        assert!((close(clip.x, b.rect.x - 10.0)) && close(clip.w, b.rect.w + 20.0));
        assert!((close(clip.y, b.rect.y - 10.0)) && close(clip.h, b.rect.h + 20.0));
        // the padding box, not the border box
        assert!(clip.w < b.border_box().w && clip.h < b.border_box().h);

        // `clip` cuts one axis off and leaves the other unbounded
        let d = styled("div", "overflow-x: clip");
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        let clip = box_of(&r, &d).unwrap().clip.unwrap();
        assert!(close(clip.x, 8.0) && close(clip.w, 784.0));
        assert_eq!((clip.y, clip.h), (-CLIP_UNBOUNDED, 2.0 * CLIP_UNBOUNDED));

        // every clipping keyword records one
        for v in ["hidden", "auto", "scroll", "clip"] {
            let d = styled("div", &format!("overflow: {v}"));
            let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
            assert!(box_of(&r, &d).unwrap().clip.is_some(), "{v}");
        }

        // the box is not resized: its content still overflows
        let d = with_text(
            &styled("div", "overflow: hidden; height: 20px"),
            "one two three four five six seven",
        );
        let r = lay(&doc_with(&[&d]), 120.0, &mut text, "");
        let b = box_of(&r, &d).unwrap();
        assert_eq!(b.rect.h, 20.0);
        let last = b.all_lines.last().unwrap();
        assert!(last.y + last.height > b.rect.y + 20.0);
        // a box that shows its overflow still grows to fit it, as before
        let d = with_text(
            &styled("div", "height: 20px"),
            "one two three four five six seven",
        );
        let r = lay(&doc_with(&[&d]), 120.0, &mut text, "");
        assert!(box_of(&r, &d).unwrap().rect.h > 20.0);

        // nested boxes each carry their own
        let inner = styled("div", "overflow: hidden; height: 10px");
        let outer = styled("div", "overflow: auto");
        append_child(&outer, inner.clone());
        let r = lay(&doc_with(&[&outer]), 800.0, &mut text, "");
        assert!(box_of(&r, &inner).unwrap().clip.is_some());
    }

    #[test]
    fn z_index_is_recorded_for_positioned_boxes() {
        let mut text = make_text();
        for (style, want) in [
            ("position: absolute; z-index: 10", 10),
            ("position: relative; z-index: -1", -1),
            // not positioned: tree order, whatever `z-index` says
            ("z-index: 5", 0),
            ("position: absolute; z-index: 2.6", 3),
        ] {
            let d = styled("div", style);
            let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
            assert_eq!(box_of(&r, &d).unwrap().z_index, want, "{style}");
        }
        // a fixed box is laid out apart, with its level
        let d = styled("div", "position: fixed; z-index: 7");
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        assert_eq!(r.fixed[0].z_index, 7);
        // a flex item stacks by its `z-index` too
        let flex = styled("div", "display: flex");
        for style in ["z-index: 3", "z-index: -2", ""] {
            append_child(&flex, styled("div", style));
        }
        let r = lay(&doc_with(&[&flex]), 800.0, &mut text, "");
        let levels: Vec<i32> = box_of(&r, &flex)
            .unwrap()
            .children
            .iter()
            .map(|c| c.z_index)
            .collect();
        assert_eq!(levels, [3, -2, 0]);
    }

    fn font_16() -> FontSpec {
        FontSpec {
            size_px: 16.0,
            weight: 400,
            italic: false,
            family: uf_text::FamilyKind::Sans,
            web: None,
        }
    }

    /// True if `runs` holds `n` runs side by side with nothing between them.
    fn glued(runs: &[PositionedRun], n: usize) -> bool {
        runs.windows(n)
            .any(|w| w.windows(2).all(|p| close(p[1].x, p[0].x + p[0].width)))
    }

    #[test]
    fn nowrap_never_wraps() {
        let mut text = make_text();
        let long = "the quick brown fox jumps over the lazy dog again and again and again";
        // the text wraps by default ...
        let p = with_text(&Node::element("p"), long);
        let r = lay(&doc_with(&[&p]), 200.0, &mut text, "");
        assert!(box_of(&r, &p).unwrap().all_lines.len() > 1);
        // ... and stays on one line under `nowrap`, past the edge of its box
        let p = with_text(&styled("p", "white-space: nowrap"), long);
        let r = lay(&doc_with(&[&p]), 200.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        assert_eq!(b.all_lines.len(), 1);
        let last = b.all_lines[0].runs.last().unwrap();
        assert!(last.x + last.width > b.rect.x + b.rect.w);
        // an explicit break still breaks
        let p = styled("p", "white-space: nowrap");
        append_text(&p, "aaa");
        append_child(&p, Node::element("br"));
        append_text(&p, "bbb");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        assert_eq!(box_of(&r, &p).unwrap().all_lines.len(), 2);
        // it is inherited
        let d = styled("div", "white-space: nowrap");
        append_child(&d, with_text(&Node::element("p"), long));
        let r = lay(&doc_with(&[&d]), 200.0, &mut text, "");
        let lines = &r.root.as_ref().unwrap().children[0].children[0].children[0].all_lines;
        assert_eq!(lines.len(), 1);
        // a `nowrap` span in wrapping text stays whole while the rest wraps:
        // the pieces of a long URL sit side by side on one line
        let url = "https://example.com/a/b/c";
        let paragraph = |span_style: &str| {
            let p = Node::element("p");
            append_text(&p, "one two three four ");
            append_child(&p, with_text(&styled("span", span_style), url));
            append_text(&p, " eight nine ten eleven twelve");
            p
        };
        let p = paragraph("");
        let r = lay(&doc_with(&[&p]), 150.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        assert!(b.all_lines.len() > 1);
        assert!(
            !b.all_lines.iter().any(|l| glued(&l.runs, 7)),
            "a plain long token breaks at its slashes"
        );
        let p = paragraph("white-space: nowrap");
        let r = lay(&doc_with(&[&p]), 150.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        assert!(b.all_lines.len() > 1, "the paragraph still wraps");
        let line = b
            .all_lines
            .iter()
            .find(|l| glued(&l.runs, 7))
            .expect("the URL on one line");
        let last = line.runs.last().unwrap();
        assert!(last.x + last.width > b.rect.x + b.rect.w);
    }

    #[test]
    fn pre_wrap_keeps_spaces_and_newlines_and_wraps() {
        let mut text = make_text();
        let space = text.space_width(&font_16());
        let p = with_text(&styled("p", "white-space: pre-wrap"), "a  b\n c");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        let lines = &b.all_lines;
        assert_eq!(lines.len(), 2, "the newline breaks");
        let (a, second) = (&lines[0].runs[0], &lines[0].runs[1]);
        assert!(
            close(second.x - a.x - a.width, 2.0 * space),
            "both spaces are kept"
        );
        // the new line starts with the space that precedes `c`
        assert!(close(lines[1].runs[0].x, b.rect.x + space));
        // by default the same text is `a b c` on one line, one space apart
        let p = with_text(&Node::element("p"), "a  b\n c");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        assert_eq!(b.all_lines.len(), 1);
        let (a, second, c) = (
            &b.all_lines[0].runs[0],
            &b.all_lines[0].runs[1],
            &b.all_lines[0].runs[2],
        );
        assert!(close(second.x - a.x - a.width, space));
        assert!(close(c.x - second.x - second.width, space));
        // and `pre-wrap` wraps too
        let p = with_text(
            &styled("p", "white-space: pre-wrap"),
            "one  two  three  four  five  six  seven  eight  nine  ten",
        );
        let r = lay(&doc_with(&[&p]), 160.0, &mut text, "");
        assert!(box_of(&r, &p).unwrap().all_lines.len() > 1);
    }

    #[test]
    fn pre_line_keeps_newlines_and_collapses_spaces() {
        let mut text = make_text();
        let space = text.space_width(&font_16());
        let p = with_text(&styled("p", "white-space: pre-line"), "a  b\n\n c");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        let lines = &b.all_lines;
        // `a b`, a blank line, `c`
        assert_eq!(lines.len(), 3);
        assert!(lines[1].runs.is_empty());
        let (a, second) = (&lines[0].runs[0], &lines[0].runs[1]);
        assert!(
            close(second.x - a.x - a.width, space),
            "the spaces collapse"
        );
        assert!(
            close(lines[2].runs[0].x, b.rect.x),
            "no indent from the space"
        );
        // it wraps
        let p = with_text(
            &styled("p", "white-space: pre-line"),
            "one two three four five six seven eight nine ten eleven twelve",
        );
        let r = lay(&doc_with(&[&p]), 160.0, &mut text, "");
        assert!(box_of(&r, &p).unwrap().all_lines.len() > 1);
    }

    #[test]
    fn an_inline_element_after_a_link_keeps_its_own_style() {
        // <p><a href="x">link</a>, <code>after</code></p>
        let p = Node::element("p");
        let a = el("a", &[("href", "x")]);
        append_text(&a, "link");
        append_child(&p, a);
        append_text(&p, ", ");
        let code = Node::element("code");
        append_text(&code, "after");
        append_child(&p, code);
        let mut text = make_text();
        let r = lay(
            &doc_with(&[&p]),
            800.0,
            &mut text,
            "a { text-decoration: underline; } code { background-color: rgb(255, 255, 0); font-size: 24px; }",
        );
        let runs = &box_of(&r, &p).unwrap().all_lines[0].runs;
        let of = |i: usize| match &runs[i].run {
            Run::Text {
                underline, inline, ..
            } => (*underline, inline.background, inline.font_px),
            Run::Image { .. } | Run::Box { .. } => panic!("text expected"),
        };
        assert_eq!(runs.len(), 3, "link, comma, code");
        assert_eq!(of(0), (true, Color::TRANSPARENT, 16.0), "the link");
        assert_eq!(of(1), (false, Color::TRANSPARENT, 16.0), "the comma");
        assert_eq!(
            of(2),
            (false, Color::rgb(255, 255, 0), 24.0),
            "the code keeps its style"
        );

        // ... also when the link's own text breaks at its punctuation
        let p = Node::element("p");
        let a = el("a", &[("href", "https://example.com")]);
        append_text(&a, "example.com");
        append_child(&p, a);
        append_text(&p, ", ");
        let code = Node::element("code");
        append_text(&code, "after");
        append_child(&p, code);
        let mut text = make_text();
        let r = lay(
            &doc_with(&[&p]),
            800.0,
            &mut text,
            "a { text-decoration: underline; } code { background-color: rgb(255, 255, 0); font-size: 24px; }",
        );
        let runs = &box_of(&r, &p).unwrap().all_lines[0].runs;
        let of = |i: usize| match &runs[i].run {
            Run::Text {
                underline, inline, ..
            } => (*underline, inline.background, inline.font_px),
            Run::Image { .. } | Run::Box { .. } => panic!("text expected"),
        };
        let last = runs.len() - 1;
        assert_eq!(
            of(last),
            (false, Color::rgb(255, 255, 0), 24.0),
            "the code keeps its style: {last} runs"
        );
    }

    /// The inline-block run and the box laid out for it, on `node`.
    fn inline_box<'a>(
        r: &'a LayoutResult,
        line: &'a LineBox,
        node: &NodeRef,
    ) -> (&'a PositionedRun, &'a LayoutBox) {
        let id = node.borrow().id;
        let run = line
            .runs
            .iter()
            .find(|run| matches!(&run.run, Run::Box { node_id, .. } if *node_id == id))
            .unwrap_or_else(|| panic!("no inline-block run for {:?}", node.borrow().id));
        (run, box_of(r, node).unwrap())
    }

    /// The border box of the inline-block `run`, where the line puts it.
    fn placed(run: &PositionedRun, line: &LineBox) -> Rect {
        let Run::Box {
            w,
            h,
            baseline,
            inline,
            ..
        } = &run.run
        else {
            panic!("not an inline-block run");
        };
        Rect {
            x: run.x,
            y: line.y + line.baseline - inline.shift - baseline,
            w: *w,
            h: *h,
        }
    }

    #[test]
    fn an_inline_block_is_a_box_on_the_line() {
        // <p>before <span style="display: inline-block; width: 60px; height: 30px; border: 2px solid">in</span> after</p>
        let span = with_text(
            &styled(
                "span",
                "display: inline-block; width: 60px; height: 30px; border: 2px solid black",
            ),
            "in",
        );
        let p = Node::element("p");
        append_text(&p, "before ");
        append_child(&p, span.clone());
        append_text(&p, " after");
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        assert_eq!(para.all_lines.len(), 1, "it stays in the line");
        let line = &para.all_lines[0];
        assert_eq!(line.runs.len(), 3, "before, the box, after");
        let (run, laid) = inline_box(&r, line, &span);
        // content 60x30 and a 2px border all round
        assert!(
            close(run.width, 64.0) && close(run.width, 64.0),
            "{}",
            run.width
        );
        assert_eq!((laid.border.top, laid.border.left), (2.0, 2.0));
        // the box is where its run is, and is the paragraph's child
        let at = placed(run, line);
        assert!(
            close(laid.border_box().x, at.x) && close(laid.border_box().y, at.y),
            "{:?} vs {at:?}",
            laid.border_box()
        );
        assert!(para.children.iter().any(|c| c.node_id == span.borrow().id));
        // what follows starts after it (and the space between them), and the
        // line grew to hold it
        let after = line.runs[2].x;
        assert!(
            after >= run.x + run.width && after < run.x + run.width + 6.0,
            "{after}"
        );
        assert!(close(line.height, 34.0), "{}", line.height);
        assert!(close(para.rect.h, 34.0), "{}", para.rect.h);
        // its own content is laid out inside it
        assert_eq!(laid.all_lines.len(), 1);
        assert!(laid.all_lines[0].runs[0].x >= laid.rect.x);
    }

    #[test]
    fn an_inline_block_fits_its_content_unless_it_says_how_wide() {
        // <span style="display: inline-block; padding: 4px 8px; border: 1px solid">Label</span>
        let span = with_text(
            &styled(
                "span",
                "display: inline-block; padding: 4px 8px; border: 1px solid black",
            ),
            "Label",
        );
        let fixed = with_text(
            &styled(
                "span",
                "display: inline-block; width: 120px; margin: 3px 5px",
            ),
            "Label",
        );
        let p = Node::element("p");
        append_child(&p, span.clone());
        append_child(&p, fixed.clone());
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        assert_eq!(para.all_lines.len(), 1);
        let line = &para.all_lines[0];
        let (run, laid) = inline_box(&r, line, &span);
        let bb = laid.border_box();
        let last = laid.all_lines[0].runs.last().unwrap();
        let extent = last.x + last.width - laid.rect.x;
        // as wide as its text and its frame, and no wider
        assert!(close(bb.w, extent + 18.0), "{bb:?} vs {extent}");
        assert!(bb.w < 100.0, "{bb:?}");
        assert!(bb.h > 20.0, "{bb:?}");
        assert_eq!(run.width, bb.w);
        // a declared width is kept, and its margins take room on the line
        let (run, laid) = inline_box(&r, line, &fixed);
        assert!(close(laid.border_box().w, 120.0), "{:?}", laid.border_box());
        assert!(close(run.width, 120.0 + 10.0), "{}", run.width);
        assert!(close(laid.border_box().x, run.x + 5.0));
    }

    #[test]
    fn a_button_is_an_inline_block_with_a_look_of_its_own() {
        // <p>a <button>Go</button> b</p>, with only the UA sheet
        let button = with_text(&Node::element("button"), "Go");
        let p = Node::element("p");
        append_text(&p, "a ");
        append_child(&p, button.clone());
        append_text(&p, " b");
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        assert_eq!(
            para.all_lines.len(),
            1,
            "in the line, not a block of its own"
        );
        let (_, laid) = inline_box(&r, &para.all_lines[0], &button);
        assert_eq!(laid.border.top, 1.0);
        assert_eq!(laid.padding.left, 6.0);
        assert_ne!(laid.style.background_color.a, 0);
        assert_eq!(laid.style.color, Color::BLACK);
        assert_eq!(laid.all_lines.len(), 1);
    }

    #[test]
    fn inline_blocks_wrap_like_words() {
        // two boxes of 60px in a 100px paragraph: one to a line
        let first = styled("span", "display: inline-block; width: 60px; height: 10px");
        let second = styled("span", "display: inline-block; width: 60px; height: 10px");
        let p = styled("p", "width: 100px");
        append_child(&p, first.clone());
        append_text(&p, " ");
        append_child(&p, second.clone());
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        assert_eq!(para.all_lines.len(), 2, "one box per line");
        let (one, _) = inline_box(&r, &para.all_lines[0], &first);
        let (two, two_box) = inline_box(&r, &para.all_lines[1], &second);
        // each starts its line at the paragraph's left edge
        assert!(close(one.x, two.x) && close(one.x, 8.0), "{one:?}");
        assert!(two_box.border_box().y >= para.all_lines[1].y);
        assert!(close(para.rect.h, 20.0), "{}", para.rect.h);
    }

    #[test]
    fn the_baseline_of_an_inline_block_is_its_last_line() {
        // two lines of text in a 40px-wide box: the second line's baseline
        // is the box's
        let tall = with_text(
            &styled("span", "display: inline-block; width: 40px"),
            "one two",
        );
        let p = Node::element("p");
        append_child(&p, tall.clone());
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        let (run, laid) = inline_box(&r, &para.all_lines[0], &tall);
        assert_eq!(laid.all_lines.len(), 2, "it wraps inside");
        let last = laid.all_lines.last().unwrap();
        let Run::Box { baseline, .. } = &run.run else {
            unreachable!();
        };
        let expected = last.y + last.baseline - laid.border_box().y;
        assert!(close(*baseline, expected), "{baseline} vs {expected}");
        // a box that clips its content, or has no line, sits on its bottom
        let clipped = with_text(
            &styled(
                "span",
                "display: inline-block; width: 40px; height: 8px; overflow: hidden",
            ),
            "one two",
        );
        let p = Node::element("p");
        append_child(&p, clipped.clone());
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        let (run, _) = inline_box(&r, &para.all_lines[0], &clipped);
        let Run::Box { baseline, h, .. } = &run.run else {
            unreachable!();
        };
        assert!(close(*baseline, *h) && close(*h, 8.0), "{baseline} {h}");
    }

    #[test]
    fn an_inline_block_holds_blocks_of_its_own() {
        // <span style="display: inline-block"><div>one</div><div>two</div></span>
        let span = styled("span", "display: inline-block");
        let one = with_text(&Node::element("div"), "one");
        let two = with_text(&Node::element("div"), "two");
        append_child(&span, one.clone());
        append_child(&span, two.clone());
        let p = Node::element("p");
        append_text(&p, "x ");
        append_child(&p, span.clone());
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        let (_, laid) = inline_box(&r, &para.all_lines[0], &span);
        assert_eq!(laid.children.len(), 2, "the blocks are stacked in it");
        assert_eq!(laid.all_lines.len(), 0, "and are not part of the line");
        let (a, b) = (box_of(&r, &one).unwrap(), box_of(&r, &two).unwrap());
        assert!(close(a.rect.x, b.rect.x) && b.rect.y > a.rect.y);
        // narrow as the wider of the two
        let wider = a.rect.w.max(b.rect.w);
        assert!(close(laid.rect.w, wider), "{} vs {wider}", laid.rect.w);
    }

    #[test]
    fn an_input_shows_its_value() {
        // <p><input value="hi"> <input type="submit" value="Go"> <input type="checkbox"></p>
        let field = el("input", &[("value", "hi")]);
        let submit = el("input", &[("type", "submit"), ("value", "Go")]);
        let tick = el("input", &[("type", "checkbox"), ("value", "on")]);
        let p = Node::element("p");
        append_child(&p, field.clone());
        append_text(&p, " ");
        append_child(&p, submit.clone());
        append_text(&p, " ");
        append_child(&p, tick.clone());
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        assert_eq!(para.all_lines.len(), 1, "all three in one line");
        let line = &para.all_lines[0];
        let (_, field_box) = inline_box(&r, line, &field);
        // the text field: its value inside, the UA sheet's width and frame
        assert_eq!(field_box.all_lines.len(), 1);
        assert!(close(field_box.rect.w, 150.0), "{}", field_box.rect.w);
        assert_eq!((field_box.border.left, field_box.padding.left), (1.0, 3.0));
        let (_, submit_box) = inline_box(&r, line, &submit);
        // a submit button: as wide as its label, with a button's padding
        assert_eq!(submit_box.all_lines.len(), 1);
        assert_eq!(submit_box.padding.left, 6.0);
        assert!(
            submit_box.border_box().w < 60.0,
            "{:?}",
            submit_box.border_box()
        );
        // a box to tick shows no value
        let (_, tick_box) = inline_box(&r, line, &tick);
        assert!(tick_box.all_lines.is_empty());
    }

    #[test]
    fn justified_lines_reach_both_edges_except_the_last() {
        // <p style="width: 130px; text-align: justify">one two three ... </p>
        let p = styled("p", "width: 130px; text-align: justify");
        append_text(
            &p,
            "one two three four five six seven eight nine ten eleven twelve thirteen",
        );
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        let lines = &para.all_lines;
        assert!(lines.len() > 2, "{} lines", lines.len());
        let (left, right) = (para.rect.x, para.rect.x + para.rect.w);
        for (i, line) in lines.iter().enumerate() {
            let first = &line.runs[0];
            let last = line.runs.last().unwrap();
            let gaps: Vec<f32> = line
                .runs
                .windows(2)
                .map(|pair| pair[1].x - (pair[0].x + pair[0].width))
                .collect();
            assert!(close(first.x, left), "line {i} starts at the left edge");
            if i + 1 < lines.len() {
                assert!(
                    close(last.x + last.width, right),
                    "line {i} reaches the right edge: {} vs {right}",
                    last.x + last.width
                );
                // and it is the gaps that grew, by the same amount each
                let (min, max): (f32, f32) = gaps
                    .iter()
                    .fold((f32::MAX, 0.0), |(a, b), g| (a.min(*g), b.max(*g)));
                assert!(min > 4.0 && max - min < 0.5, "line {i} gaps {gaps:?}");
            } else {
                // the last line keeps its word spaces and stops short
                assert!(
                    last.x + last.width < right - 10.0,
                    "{:?}",
                    last.x + last.width
                );
                assert!(gaps.iter().all(|g| *g < 8.0), "{gaps:?}");
            }
        }

        // a line that ends at a forced break is a last line too
        let p = styled("p", "width: 200px; text-align: justify");
        append_text(&p, "one two three four");
        append_child(&p, Node::element("br"));
        append_text(&p, "five six seven eight");
        let mut text = make_text();
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let para = box_of(&r, &p).unwrap();
        assert_eq!(para.all_lines.len(), 2);
        for line in &para.all_lines {
            let last = line.runs.last().unwrap();
            assert!(
                last.x + last.width < para.rect.x + 150.0,
                "{:?}",
                last.x + last.width
            );
        }
    }

    #[test]
    fn a_clipping_box_reports_how_far_its_content_reaches() {
        // <div style="height: 50px; overflow: auto; padding: 4px">
        //   <div style="height: 200px; margin-bottom: 10px"></div></div>
        let inner = styled("div", "height: 200px; margin-bottom: 10px");
        let window = styled("div", "height: 50px; overflow: auto; padding: 4px");
        append_child(&window, inner.clone());
        let doc = doc_with(&[&window.clone()]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text, "");
        let w = box_of(&r, &window).unwrap();
        assert_eq!(w.rect.h, 50.0, "the declared height, not the content's");
        // the child's margin box and the box's bottom padding, as scrollHeight
        assert_eq!(w.scroll_extent, Some(214.0));
        // a box that shows its content has nothing to scroll to
        let open = styled("div", "height: 50px");
        append_child(&open, inner.clone());
        let doc = doc_with(&[&open.clone()]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text, "");
        assert_eq!(box_of(&r, &open).unwrap().scroll_extent, None);
        // an axis left `visible` next to one that clips computes to `auto`,
        // so it clips (and scrolls) too
        let sideways = styled(
            "div",
            "height: 50px; overflow-x: hidden; overflow-y: visible",
        );
        append_child(&sideways, inner.clone());
        let doc = doc_with(&[&sideways.clone()]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text, "");
        let s = box_of(&r, &sideways).unwrap();
        assert!(s.clip.is_some(), "it clips");
        assert_eq!(
            s.scroll_extent,
            Some(210.0),
            "down as well: no bottom padding"
        );

        // nested containers each measure their own content
        let leaf = styled("div", "width: 20px; height: 300px");
        let nested = styled("div", "height: 60px; overflow: auto; margin: 10px");
        append_child(&nested, leaf.clone());
        let outer = styled("div", "height: 60px; overflow: auto");
        append_child(&outer, nested.clone());
        let doc = doc_with(&[&outer.clone()]);
        let mut text = make_text();
        let r = lay(&doc, 800.0, &mut text, "");
        let (o, n) = (box_of(&r, &outer).unwrap(), box_of(&r, &nested).unwrap());
        assert_eq!(o.scroll_extent, Some(80.0), "60 and its 20 of margins");
        assert_eq!(n.scroll_extent, Some(300.0));
    }

    #[test]
    fn inline_runs_carry_their_elements_paint_data() {
        let mut text = make_text();
        let yellow = Color::rgb(255, 255, 0);
        // <p>aa <span style="background: yellow; text-decoration: line-through">bb cc</span> dd</p>
        let span = with_text(
            &styled("span", "background: yellow; text-decoration: line-through"),
            "bb cc",
        );
        let p = Node::element("p");
        append_text(&p, "aa ");
        append_child(&p, span);
        append_text(&p, " dd");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let ws = words(box_of(&r, &p).unwrap());
        assert_eq!(ws.len(), 4);
        let plain = (Color::TRANSPARENT, false);
        assert_eq!((ws[0].2.background, ws[0].2.line_through), plain);
        assert_eq!((ws[3].2.background, ws[3].2.line_through), plain);
        for w in &ws[1..3] {
            assert_eq!((w.2.background, w.2.line_through), (yellow, true));
            assert!(close(w.2.font_px, 16.0));
        }
        // the background covers the span's own spaces, and only those
        let space = text.space_width(&font_16());
        assert!(
            close(ws[1].2.bg_w, ws[1].1 + space),
            "{} vs {}",
            ws[1].2.bg_w,
            ws[1].1 + space
        );
        // ... and the span's background stops with the span: the space after
        // `cc` is the <p>'s, and nothing follows `dd`
        for i in [2, 3] {
            assert!(close(ws[i].2.bg_w, ws[i].1), "word {i}");
        }
        // (the <p>'s own space after `aa` extends that word, which paints nothing)
        assert!(close(ws[0].2.bg_w, ws[0].1 + space));
        // a nested inline element shows the outer background
        let outer = styled("span", "background: yellow");
        append_child(&outer, with_text(&Node::element("b"), "x"));
        let p = append_inline(&Node::element("p"), &[&outer]);
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        assert_eq!(words(box_of(&r, &p).unwrap())[0].2.background, yellow);
        // a block's own background is not repeated behind its words
        let d = with_text(&styled("div", "background: pink"), "x");
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        assert_eq!(
            words(box_of(&r, &d).unwrap())[0].2.background,
            Color::TRANSPARENT
        );
        // the words of a link are underlined, and its image carries the paint data
        let a = el("a", &[("href", "https://e.test/")]);
        append_text(&a, "link");
        let p = append_inline(&Node::element("p"), &[&a]);
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let run = &box_of(&r, &p).unwrap().all_lines[0].runs[0];
        assert!(matches!(
            &run.run,
            Run::Text {
                underline: true,
                ..
            }
        ));
    }

    /// A `p` holding the inline elements `inner`, and nothing else.
    fn append_inline(p: &NodeRef, inner: &[&NodeRef]) -> NodeRef {
        for node in inner {
            append_child(p, (*node).clone());
        }
        p.clone()
    }

    #[test]
    fn inline_background_covers_every_line() {
        let mut text = make_text();
        let yellow = Color::rgb(255, 255, 0);
        // <p style="width: 120px">xx <span style="background: yellow">aa bb cc dd ee</span> yy</p>
        let span = with_text(&styled("span", "background: yellow"), "aa bb cc dd ee");
        let p = styled("p", "width: 120px");
        append_text(&p, "xx ");
        append_child(&p, span);
        append_text(&p, " yy");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        assert!(b.all_lines.len() > 1, "the span wraps");
        let painted = |line: &LineBox| {
            line.runs
                .iter()
                .filter(|run| run.run.inline().background == yellow)
                .count()
        };
        let on_first = painted(&b.all_lines[0]);
        let on_last = painted(b.all_lines.last().unwrap());
        assert!(
            on_first > 0 && on_last > 0,
            "{on_first} and {on_last} yellow runs"
        );
        assert_eq!(
            b.all_lines.iter().map(painted).sum::<usize>(),
            5,
            "each word once"
        );
    }

    #[test]
    fn vertical_align_moves_runs_off_the_baseline() {
        let mut text = make_text();
        let plain = with_text(&Node::element("p"), "xy");
        let r = lay(&doc_with(&[&plain]), 800.0, &mut text, "");
        let flat = box_of(&r, &plain).unwrap().all_lines[0].clone();

        // <p>x<sup>2</sup>y</p>: raised, in a smaller font, and the line grows
        // above the baseline to hold it
        let sup = with_text(&Node::element("sup"), "2");
        let p = Node::element("p");
        append_text(&p, "x");
        append_child(&p, sup);
        append_text(&p, "y");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        let ws = words(b);
        assert!(close(ws[1].2.shift, 0.34 * ws[1].2.font_px));
        assert!(ws[1].2.font_px < 16.0, "`font-size: smaller`");
        assert_eq!((ws[0].2.shift, ws[2].2.shift), (0.0, 0.0));
        assert!(b.all_lines[0].baseline > flat.baseline);
        assert!(b.all_lines[0].height > flat.height);

        // <sub> is lowered: the line grows below an unmoved baseline
        let sub = with_text(&Node::element("sub"), "2");
        let p = Node::element("p");
        append_text(&p, "x");
        append_child(&p, sub);
        append_text(&p, "y");
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let b = box_of(&r, &p).unwrap();
        assert!(words(b)[1].2.shift < 0.0);
        assert!(close(b.all_lines[0].baseline, flat.baseline));
        assert!(b.all_lines[0].height > flat.height);

        // explicit lengths, and a percentage of the line height
        for (value, want) in [("5px", 5.0), ("-3px", -3.0), ("50%", 0.5 * flat.height)] {
            let span = with_text(&styled("span", &format!("vertical-align: {value}")), "2");
            let p = Node::element("p");
            append_text(&p, "x");
            append_child(&p, span);
            append_text(&p, "y");
            let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
            let shift = words(box_of(&r, &p).unwrap())[1].2.shift;
            assert!(close(shift, want), "{value}: {shift}");
        }
        // nested raises add up
        let inner = with_text(&styled("span", "vertical-align: super"), "y");
        let outer = styled("span", "vertical-align: super");
        append_child(&outer, inner);
        let p = append_inline(&Node::element("p"), &[&outer]);
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let raised = words(box_of(&r, &p).unwrap())[0].2.shift;
        assert!(close(raised, 2.0 * 0.34 * 16.0), "{raised}");
    }

    #[test]
    fn vertical_align_places_an_image_against_the_line() {
        let mut text = make_text();
        // a line of text with an image 20x8 in the middle of it
        let line_with = |align: &str| {
            let img = el(
                "img",
                &[
                    ("src", "pic.png"),
                    ("width", "20"),
                    ("height", "8"),
                    ("style", &format!("vertical-align: {align}")),
                ],
            );
            let p = Node::element("p");
            append_text(&p, "x ");
            append_child(&p, img);
            append_text(&p, " y");
            p
        };
        // Where the image sits: (its top, its bottom, the line's baseline and
        // height), all from the top of the line.
        let mut image_box = |p: &NodeRef| {
            let r = lay(&doc_with(&[p]), 800.0, &mut text, "");
            let line = &box_of(&r, p).unwrap().all_lines[0];
            let shift = line.runs[1].run.inline().shift;
            let top = line.baseline - (8.0 + shift);
            (top, top + 8.0, line.baseline, line.height)
        };
        // a line of the same text without the image
        let (_, _, baseline, height) = image_box(&with_text(&Node::element("p"), "x y"));
        assert!(close(height, 21.6), "{height}");

        // on the baseline: the image's bottom is the baseline, however the
        // image is placed by default
        let (top, bottom, _, _) = image_box(&line_with("baseline"));
        assert!(close(bottom, baseline) && close(top, baseline - 8.0));
        // `top`: the top of the line
        let (top, bottom, _, _) = image_box(&line_with("top"));
        assert!(close(top, 0.0) && close(bottom, 8.0), "{top}..{bottom}");
        // `bottom`: the bottom of the line the text alone would make
        let (top, bottom, _, _) = image_box(&line_with("bottom"));
        assert!(
            close(bottom, height) && close(top, height - 8.0),
            "{top}..{bottom}"
        );
        // `middle`: its centre half an x-height (8px) above the baseline
        let (top, bottom, mid_baseline, _) = image_box(&line_with("middle"));
        assert!(close(top + 4.0, mid_baseline - 4.0), "{top}..{bottom}");
        // none of them changes the line's own baseline or height
        for align in ["top", "bottom", "middle"] {
            let (_, _, b, h) = image_box(&line_with(align));
            assert!(
                close(b, baseline) && close(h, height),
                "{align}: {b} in {h}"
            );
        }
    }

    #[test]
    fn gradients_reach_the_box() {
        let mut text = make_text();
        let d = styled(
            "div",
            "background: linear-gradient(to right, red 10%, blue)",
        );
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        let style = &box_of(&r, &d).unwrap().style;
        let g = style.background_gradient.as_ref().unwrap();
        assert_eq!(g.direction, GradientDirection::Angle(90.0));
        assert_eq!(g.stops.len(), 2);
        assert_eq!(style.background_color, Color::TRANSPARENT);
        assert!(style.background_image.is_none());
        // from a variable, and with a stop that follows the box's own colour
        let css = ":root { --bg: linear-gradient(currentColor, blue); } \
                   div { color: rgb(0, 128, 0); background: var(--bg); }";
        let d = Node::element("div");
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, css);
        let style = &box_of(&r, &d).unwrap().style;
        assert_eq!(
            style.background_gradient.as_ref().unwrap().stops[0].color,
            style.color
        );
        // an image is still an image
        let d = styled("div", "background: red url(a.png)");
        let r = lay(&doc_with(&[&d]), 800.0, &mut text, "");
        let style = &box_of(&r, &d).unwrap().style;
        assert_eq!(style.background_image.as_deref(), Some("a.png"));
        assert!(style.background_gradient.is_none());
    }

    #[test]
    fn custom_properties_and_selectors_drive_layout() {
        let mut text = make_text();
        let css = ":root { --wide: 300px; --gap: 100px; } \
                   div { width: var(--wide); } \
                   li + li { min-height: 77px; } \
                   li:first-child { margin-top: var(--gap); } \
                   [data-x] { width: 123px; }";
        let d = Node::element("div");
        let items: Vec<NodeRef> = (0..3)
            .map(|_| with_text(&Node::element("li"), "x"))
            .collect();
        let ul = Node::element("ul");
        for item in &items {
            append_child(&ul, item.clone());
        }
        let x = el("div", &[("data-x", "")]);
        let r = lay(&doc_with(&[&d, &ul, &x]), 800.0, &mut text, css);
        assert!(
            close(box_of(&r, &d).unwrap().rect.w, 300.0),
            "var() in a rule"
        );
        let natural = box_of(&r, &items[0]).unwrap().rect.h;
        assert!(natural < 77.0, "one line of text: {natural}");
        for (i, item) in items.iter().enumerate() {
            let b = box_of(&r, item).unwrap();
            assert_eq!(b.rect.h, if i == 0 { natural } else { 77.0 }, "li {i}");
            assert_eq!(b.margin.top, if i == 0 { 100.0 } else { 0.0 }, "li {i}");
        }
        assert!(close(box_of(&r, &x).unwrap().rect.w, 123.0), "[data-x]");
    }

    #[test]
    fn ua_sup_mark_s_and_th_reach_layout() {
        let mut text = make_text();
        let yellow = Color::rgb(255, 255, 0);
        // <p>aa <mark>bb</mark> <s>cc</s> <sup>dd</sup></p>
        let p = Node::element("p");
        append_text(&p, "aa ");
        append_child(&p, with_text(&Node::element("mark"), "bb"));
        append_text(&p, " ");
        append_child(&p, with_text(&Node::element("s"), "cc"));
        append_text(&p, " ");
        append_child(&p, with_text(&Node::element("sup"), "dd"));
        let r = lay(&doc_with(&[&p]), 800.0, &mut text, "");
        let runs: Vec<&PositionedRun> = box_of(&r, &p)
            .unwrap()
            .all_lines
            .iter()
            .flat_map(|line| line.runs.iter())
            .collect();
        let paint = |i: usize| *runs[i].run.inline();
        let color = |i: usize| match &runs[i].run {
            Run::Text { color, .. } => *color,
            _ => panic!("expected text"),
        };
        assert_eq!(paint(1).background, yellow, "<mark> is highlighted");
        assert_eq!(color(1), Color::BLACK, "... in black");
        assert_eq!(
            (paint(2).background, paint(2).line_through),
            (Color::TRANSPARENT, true)
        );
        assert!(paint(3).shift > 0.0 && paint(3).font_px < 16.0, "<sup>");
        assert_eq!(
            (paint(0).background, paint(0).line_through, paint(0).shift),
            (Color::TRANSPARENT, false, 0.0)
        );
        // <th> is centred
        let th = with_text(&Node::element("th"), "head");
        let table = Node::element("table");
        let tr = Node::element("tr");
        append_child(&tr, th.clone());
        append_child(&table, tr);
        let r = lay(&doc_with(&[&table]), 800.0, &mut text, "");
        assert_eq!(box_of(&r, &th).unwrap().style.text_align, TextAlign::Center);
    }
}
