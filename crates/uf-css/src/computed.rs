//! Computed style: cascade across origins (UA < author < inline), specificity,
//! source order; inheritance of inheritable properties.
//!
//! Margin sides are `Option<Length>`: `None` = `auto` (used for centering).
//! Padding sides are always concrete.

use crate::parser::{components, parse_declarations, parse_value, Specificity, Stylesheet};
use crate::values::{expand_sides, Color, Length, LengthUnit, ResolveCtx, Sides, Value};
use uf_dom::{ancestors, element_data, NodeRef};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Display {
    Block,
    Inline,
    ListItem,
    Flex,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FontStyle {
    Normal,
    Italic,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FamilyKind {
    Sans,
    Serif,
    Mono,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LineHeight {
    Normal,
    Number(f32),
    Length(Length),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WhiteSpace {
    Normal,
    Pre,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TextTransform {
    None,
    Uppercase,
    Lowercase,
    Capitalize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlexDirection {
    Row,
    Column,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JustifyContent {
    FlexStart,
    Center,
    FlexEnd,
    SpaceBetween,
}

/// How a border side is drawn. `None` and `Hidden` sides are not drawn: their
/// computed `border_width` is 0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BorderStyle {
    None,
    Solid,
    Dashed,
    Dotted,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
    Hidden,
}

impl BorderStyle {
    /// The style a keyword of the `border` properties names, if it is one.
    pub fn from_keyword(keyword: &str) -> Option<BorderStyle> {
        Some(match keyword {
            "none" => BorderStyle::None,
            "hidden" => BorderStyle::Hidden,
            "solid" => BorderStyle::Solid,
            "dashed" => BorderStyle::Dashed,
            "dotted" => BorderStyle::Dotted,
            "double" => BorderStyle::Double,
            "groove" => BorderStyle::Groove,
            "ridge" => BorderStyle::Ridge,
            "inset" => BorderStyle::Inset,
            "outset" => BorderStyle::Outset,
            _ => return None,
        })
    }

    /// Whether a side with this style is drawn at all.
    pub fn is_visible(self) -> bool {
        !matches!(self, BorderStyle::None | BorderStyle::Hidden)
    }
}

pub type MarginSides = Sides<Option<Length>>;

#[derive(Debug, Clone, PartialEq)]
pub struct ComputedStyle {
    pub display: Display,
    pub background_color: Color,
    pub color: Color,
    pub font_size: f32,
    pub font_weight: u16,
    pub font_style: FontStyle,
    pub font_family: FamilyKind,
    pub text_align: TextAlign,
    pub underline: bool,
    pub margin: MarginSides,
    pub padding: Sides<Length>,
    pub border_width: Sides<f32>,
    pub border_color: Color,
    pub border_style: Sides<BorderStyle>,
    pub width: Option<Length>,
    pub max_width: Option<Length>,
    pub min_width: Option<Length>,
    pub height: Option<Length>,
    pub line_height: LineHeight,
    pub text_transform: TextTransform,
    pub white_space: WhiteSpace,
    pub flex_direction: FlexDirection,
    pub justify_content: JustifyContent,
    pub gap: Option<Length>,
    pub border_radius: Option<Length>,
    pub background_image: Option<String>,
    pub opacity: f32,
    pub position: Position,
    pub offsets: Sides<Option<Length>>,
}

/// What computed lengths are resolved against at cascade time.
#[derive(Debug, Clone, Copy)]
pub struct StyleCtx {
    pub viewport_width: f32,
    /// Font size of the root element, which `rem` is relative to.
    pub root_font: f32,
}

fn zero_px() -> Length {
    Length(0.0, LengthUnit::Px)
}

impl Default for ComputedStyle {
    fn default() -> Self {
        ComputedStyle {
            display: Display::Inline,
            background_color: Color::TRANSPARENT,
            color: Color::BLACK,
            font_size: 16.0,
            font_weight: 400,
            font_style: FontStyle::Normal,
            font_family: FamilyKind::Sans,
            text_align: TextAlign::Left,
            underline: false,
            margin: Sides {
                top: Some(zero_px()),
                right: Some(zero_px()),
                bottom: Some(zero_px()),
                left: Some(zero_px()),
            },
            padding: Sides::uniform(zero_px()),
            border_width: Sides::uniform(0.0),
            border_color: Color::BLACK,
            border_style: Sides::uniform(BorderStyle::None),
            width: None,
            max_width: None,
            min_width: None,
            height: None,
            line_height: LineHeight::Normal,
            text_transform: TextTransform::None,
            white_space: WhiteSpace::Normal,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::FlexStart,
            gap: None,
            border_radius: None,
            background_image: None,
            opacity: 1.0,
            position: Position::Static,
            offsets: Sides {
                top: None,
                right: None,
                bottom: None,
                left: None,
            },
        }
    }
}

impl ComputedStyle {
    pub fn border_visible(&self) -> bool {
        self.border_width.top > 0.0
            || self.border_width.right > 0.0
            || self.border_width.bottom > 0.0
            || self.border_width.left > 0.0
    }

    /// True when left+right margins are both `auto` (centering request).
    pub fn margins_auto_center(&self) -> bool {
        // `width` OR a clamping `max-width` + auto side margins = centering request
        (self.width.is_some() || self.max_width.is_some())
            && self.margin.left.is_none()
            && self.margin.right.is_none()
    }
}

#[derive(Default)]
struct Partial {
    display: Option<Display>,
    background_color: Option<Color>,
    color: Option<Color>,
    font_size: Option<f32>,
    font_weight: Option<u16>,
    font_style: Option<FontStyle>,
    font_family: Option<FamilyKind>,
    text_align: Option<TextAlign>,
    underline: Option<bool>,
    margin: Option<MarginSides>,
    padding: Option<Sides<Length>>,
    border_width: Option<Sides<f32>>,
    border_color: Option<Color>,
    border_style: Option<Sides<BorderStyle>>,
    width: Option<Length>,
    max_width: Option<Length>,
    min_width: Option<Length>,
    height: Option<Length>,
    line_height: Option<LineHeight>,
    white_space: Option<WhiteSpace>,
    text_transform: Option<TextTransform>,
    flex_direction: Option<FlexDirection>,
    justify_content: Option<JustifyContent>,
    gap: Option<Length>,
    border_radius: Option<Length>,
    background_image: Option<String>,
    opacity: Option<f32>,
    position: Option<Position>,
    offsets: Option<Sides<Option<Length>>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Origin {
    UserAgent = 0,
    Author = 1,
}

struct Candidate<'a> {
    origin: Origin,
    important: bool,
    specificity: Specificity,
    order: usize,
    decl: &'a Declaration,
}

use crate::parser::Declaration;

/// Add every declaration of every matching rule in `sheet` to `out`.
#[allow(clippy::too_many_arguments)]
fn collect_sheet<'a>(
    sheet: &'a Stylesheet,
    origin: Origin,
    order: &mut usize,
    out: &mut Vec<Candidate<'a>>,
    viewport_width: f32,
    tag: &str,
    node_id: Option<&str>,
    node_classes: &[String],
    chain_tags: &[&str],
    chain_ids: &[Option<&str>],
    chain_classes: &[Vec<String>],
) {
    for rule in &sheet.rules {
        if let Some(mq) = &rule.media {
            if !mq.matches(viewport_width) {
                continue;
            }
        }
        for sel in &rule.selectors {
            if sel.matches(
                tag,
                node_id,
                node_classes,
                chain_tags,
                chain_ids,
                chain_classes,
            ) {
                for decl in &rule.declarations {
                    out.push(Candidate {
                        origin,
                        important: decl.important,
                        specificity: sel.specificity(),
                        order: *order,
                        decl,
                    });
                    *order += 1;
                }
            }
        }
    }
}

/// Compute the style for `node` given the UA sheet, author sheets (in order),
/// and the parent's computed style for inheritance. The root font size is the
/// default 16px; use `compute_styles_in` to supply it.
pub fn compute_styles(
    node: &NodeRef,
    ua: &Stylesheet,
    authors: &[&Stylesheet],
    parent: Option<&ComputedStyle>,
    viewport_width: f32,
) -> ComputedStyle {
    compute_styles_in(
        node,
        ua,
        authors,
        parent,
        &StyleCtx {
            viewport_width,
            root_font: 16.0,
        },
    )
}

/// `compute_styles` with an explicit context: the viewport width that media
/// queries and `vw` resolve against, and the root font size that `rem` uses.
pub fn compute_styles_in(
    node: &NodeRef,
    ua: &Stylesheet,
    authors: &[&Stylesheet],
    parent: Option<&ComputedStyle>,
    ctx: &StyleCtx,
) -> ComputedStyle {
    let Some(elem) = element_data(node) else {
        return parent.cloned().unwrap_or_default();
    };
    let tag = elem.name.clone();
    let id = elem.attr("id").map(|s| s.to_string());
    let classes: Vec<String> = elem.classes().map(|s| s.to_string()).collect();
    drop(elem);

    // ancestor chains (root first, node itself excluded) — owned, then viewed
    let chain: Vec<NodeRef> = ancestors(node).collect();
    let mut chain_tags: Vec<String> = Vec::with_capacity(chain.len());
    let mut chain_ids: Vec<Option<String>> = Vec::with_capacity(chain.len());
    let mut chain_classes: Vec<Vec<String>> = Vec::with_capacity(chain.len());
    for anc in chain.iter().rev() {
        if let Some(e) = element_data(anc) {
            chain_tags.push(e.name.clone());
            chain_ids.push(e.attr("id").map(|s| s.to_string()));
            chain_classes.push(e.classes().map(|s| s.to_string()).collect());
        }
    }
    let chain_tags_ref: Vec<&str> = chain_tags.iter().map(|s| s.as_str()).collect();
    let chain_ids_ref: Vec<Option<&str>> = chain_ids.iter().map(|s| s.as_deref()).collect();

    let node_id: Option<&str> = id.as_deref();
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut order = 0usize;
    collect_sheet(
        ua,
        Origin::UserAgent,
        &mut order,
        &mut candidates,
        ctx.viewport_width,
        &tag,
        node_id,
        &classes,
        &chain_tags_ref,
        &chain_ids_ref,
        &chain_classes,
    );
    for sheet in authors {
        collect_sheet(
            sheet,
            Origin::Author,
            &mut order,
            &mut candidates,
            ctx.viewport_width,
            &tag,
            node_id,
            &classes,
            &chain_tags_ref,
            &chain_ids_ref,
            &chain_classes,
        );
    }

    // sort: origin, then importance, then specificity, then source order
    candidates.sort_by(|a, b| {
        (a.origin as u8, a.important)
            .cmp(&(b.origin as u8, b.important))
            .then_with(|| a.specificity.ids.cmp(&b.specificity.ids))
            .then_with(|| a.specificity.classes.cmp(&b.specificity.classes))
            .then_with(|| a.specificity.elements.cmp(&b.specificity.elements))
            .then_with(|| a.order.cmp(&b.order))
    });

    let mut partial = Partial::default();
    // whether an author or inline rule set `display`: that beats `hidden`
    let mut author_display = false;
    for c in &candidates {
        author_display |= c.origin == Origin::Author && sets_display(c.decl);
        apply(&mut partial, c.decl, parent, ctx);
    }
    // inline style attribute — highest origin, always wins per-property
    if let Some(style_attr) = uf_dom::attr(node, "style") {
        for decl in parse_declarations(&style_attr) {
            author_display |= sets_display(&decl);
            apply(&mut partial, &decl, parent, ctx);
        }
    }
    // the `hidden` attribute hides the element unless the author says otherwise
    if !author_display && uf_dom::attr(node, "hidden").is_some() {
        partial.display = Some(Display::None);
    }

    finish(partial, parent, ctx)
}

/// Whether a declaration sets a `display` value.
fn sets_display(decl: &Declaration) -> bool {
    decl.name == "display" && display_from(&decl.value).is_some()
}

fn finish(p: Partial, parent: Option<&ComputedStyle>, ctx: &StyleCtx) -> ComputedStyle {
    let def = ComputedStyle::default();
    // a `none`/`hidden` side is not drawn: report it with zero width. A width
    // nobody declared is `medium`, the initial border-width.
    let border_style = p.border_style.unwrap_or(def.border_style);
    let widths = p.border_width.unwrap_or(Sides::uniform(MEDIUM_PX));
    let drawn = |width: f32, style: BorderStyle| {
        if style.is_visible() {
            width
        } else {
            0.0
        }
    };
    ComputedStyle {
        display: p.display.unwrap_or(def.display),
        background_color: p.background_color.unwrap_or(def.background_color),
        color: p
            .color
            .or_else(|| parent.map(|x| x.color))
            .unwrap_or(def.color),
        font_size: p
            .font_size
            .or_else(|| parent.map(|x| x.font_size))
            .unwrap_or(ctx.root_font),
        font_weight: p
            .font_weight
            .or_else(|| parent.map(|x| x.font_weight))
            .unwrap_or(def.font_weight),
        font_style: p
            .font_style
            .or_else(|| parent.map(|x| x.font_style))
            .unwrap_or(def.font_style),
        font_family: p
            .font_family
            .or_else(|| parent.map(|x| x.font_family))
            .unwrap_or(def.font_family),
        text_align: p
            .text_align
            .or_else(|| parent.map(|x| x.text_align))
            .unwrap_or(def.text_align),
        underline: p
            .underline
            .or_else(|| parent.map(|x| x.underline))
            .unwrap_or(def.underline),
        margin: p.margin.unwrap_or(def.margin),
        padding: p.padding.unwrap_or(def.padding),
        border_width: Sides {
            top: drawn(widths.top, border_style.top),
            right: drawn(widths.right, border_style.right),
            bottom: drawn(widths.bottom, border_style.bottom),
            left: drawn(widths.left, border_style.left),
        },
        border_color: p.border_color.unwrap_or(def.border_color),
        border_style,
        width: p.width,
        max_width: p.max_width,
        min_width: p.min_width,
        height: p.height,
        line_height: p
            .line_height
            .or_else(|| parent.map(|x| x.line_height.clone()))
            .unwrap_or(def.line_height),
        white_space: p
            .white_space
            .or_else(|| parent.map(|x| x.white_space))
            .unwrap_or(def.white_space),
        text_transform: p
            .text_transform
            .or_else(|| parent.map(|x| x.text_transform))
            .unwrap_or(def.text_transform),
        flex_direction: p.flex_direction.unwrap_or(def.flex_direction),
        justify_content: p.justify_content.unwrap_or(def.justify_content),
        gap: p.gap,
        border_radius: p.border_radius,
        background_image: p.background_image.clone(),
        // opacity is NOT inherited (spec)
        opacity: p.opacity.unwrap_or(1.0),
        position: p.position.unwrap_or(def.position),
        offsets: p.offsets.unwrap_or(def.offsets),
    }
}

/// Resolve a length at compute time (font size, border widths). There is no
/// containing block yet, so percentages resolve to 0 — font-size percentages
/// are relative to the parent font size and handled by `font_size_px`.
fn resolve_px(l: &Length, ctx: &StyleCtx, parent_font: f32) -> f32 {
    l.resolve_in(&ResolveCtx {
        parent_font,
        root_font: ctx.root_font,
        container_width: 0.0,
        viewport: (ctx.viewport_width, 0.0),
    })
}

fn apply(p: &mut Partial, decl: &Declaration, parent: Option<&ComputedStyle>, ctx: &StyleCtx) {
    let parent_font = parent.map(|x| x.font_size).unwrap_or(ctx.root_font);
    let name = decl.name.as_str();
    let v = &decl.value;
    match name {
        "display" => {
            if let Some(d) = display_from(v) {
                p.display = Some(d);
            }
        }
        "background-color" => {
            if let Value::Color(c) = v {
                p.background_color = Some(*c);
            }
        }
        "color" => {
            if let Value::Color(c) = v {
                p.color = Some(*c);
            }
        }
        "font-size" => {
            if let Some(px) = font_size_px(v, parent_font, ctx) {
                p.font_size = Some(px);
            }
        }
        "font-weight" => match v {
            Value::Number(n) => p.font_weight = Some(n.round().clamp(100.0, 900.0) as u16),
            Value::Keyword(k) => match k.as_str() {
                "normal" => p.font_weight = Some(400),
                "bold" | "bolder" => p.font_weight = Some(700),
                _ => {}
            },
            _ => {}
        },
        "font-style" => {
            if let Value::Keyword(k) = v {
                if k == "italic" || k == "oblique" {
                    p.font_style = Some(FontStyle::Italic);
                } else if k == "normal" {
                    p.font_style = Some(FontStyle::Normal);
                }
            }
        }
        "font-family" => {
            if let Value::Keyword(k) = v {
                p.font_family = Some(family_from_keywords(k));
            }
        }
        "font" => apply_font_shorthand(p, v, parent_font, ctx),
        "text-align" => {
            if let Value::Keyword(k) = v {
                p.text_align = match k.as_str() {
                    "center" => Some(TextAlign::Center),
                    "right" => Some(TextAlign::Right),
                    "left" | "start" | "justify" => Some(TextAlign::Left),
                    _ => None,
                };
            }
        }
        "text-decoration" | "text-decoration-line" => {
            if let Value::Keyword(k) = v {
                if k.contains("underline") {
                    p.underline = Some(true);
                } else if k == "none" {
                    p.underline = Some(false);
                }
            }
        }
        // each shorthand only overwrites its slot when the whole value is valid
        "margin" => {
            if let Some(sides) = sides_from(v, margin_component) {
                p.margin = Some(sides);
            }
        }
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            if let Some(m) = margin_component(v) {
                set_side(&mut p.margin, Some(zero_px()), side_of(name), m);
            }
        }
        "padding" => {
            if let Some(sides) = sides_from(v, length_or_zero) {
                p.padding = Some(sides);
            }
        }
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
            if let Some(l) = length_or_zero(v) {
                set_side(&mut p.padding, zero_px(), side_of(name), l);
            }
        }
        "border" => {
            if let Some((width, style, color)) = border_shorthand(v) {
                p.border_width = Some(Sides::uniform(resolve_px(&width, ctx, parent_font)));
                p.border_style = Some(Sides::uniform(style));
                if let Some(c) = color {
                    p.border_color = Some(c);
                }
            }
        }
        "border-top" | "border-right" | "border-bottom" | "border-left" => {
            if let Some((width, style, color)) = border_shorthand(v) {
                let side = side_of(name);
                set_border_width(p, side, resolve_px(&width, ctx, parent_font));
                set_side(&mut p.border_style, BorderStyle::None, side, style);
                if let Some(c) = color {
                    p.border_color = Some(c);
                }
            }
        }
        "border-width" => {
            if let Some(widths) = sides_from(v, |x| {
                border_width_component(x).map(|l| resolve_px(&l, ctx, parent_font))
            }) {
                p.border_width = Some(widths);
            }
        }
        "border-top-width" | "border-right-width" | "border-bottom-width" | "border-left-width" => {
            if let Some(l) = border_width_component(v) {
                set_border_width(p, side_of(name), resolve_px(&l, ctx, parent_font));
            }
        }
        "border-style" => {
            if let Some(styles) = sides_from(v, border_style_component) {
                p.border_style = Some(styles);
            }
        }
        "border-top-style" | "border-right-style" | "border-bottom-style" | "border-left-style" => {
            if let Some(s) = border_style_component(v) {
                set_side(&mut p.border_style, BorderStyle::None, side_of(name), s);
            }
        }
        "border-color" => {
            // one color field for all four sides: the last of the list wins
            if let Some(colors) = sides_from(v, color_component) {
                p.border_color = Some(colors.left);
            }
        }
        "border-top-color" | "border-right-color" | "border-bottom-color" | "border-left-color" => {
            if let Some(c) = color_component(v) {
                p.border_color = Some(c);
            }
        }
        "width" | "height" | "max-width" | "min-width" => {
            let slot = match name {
                "width" => &mut p.width,
                "height" => &mut p.height,
                "max-width" => &mut p.max_width,
                _ => &mut p.min_width,
            };
            match v {
                Value::Auto | Value::None => *slot = None,
                _ => {
                    if let Some(l) = length_or_zero(v) {
                        *slot = Some(l);
                    }
                }
            }
        }
        "text-transform" => {
            if let Value::Keyword(k) = v {
                p.text_transform = match k.as_str() {
                    "uppercase" => Some(TextTransform::Uppercase),
                    "lowercase" => Some(TextTransform::Lowercase),
                    "capitalize" => Some(TextTransform::Capitalize),
                    "none" => Some(TextTransform::None),
                    _ => None,
                };
            }
        }
        "line-height" => {
            if let Some(lh) = line_height_from(v) {
                p.line_height = Some(lh);
            }
        }
        "white-space" => {
            if let Value::Keyword(k) = v {
                p.white_space = match k.as_str() {
                    "pre" | "pre-wrap" => Some(WhiteSpace::Pre),
                    "normal" | "nowrap" => Some(WhiteSpace::Normal),
                    _ => None,
                };
            }
        }
        "flex-direction" => {
            if let Value::Keyword(k) = v {
                p.flex_direction = match k.as_str() {
                    "row" => Some(FlexDirection::Row),
                    "column" => Some(FlexDirection::Column),
                    _ => None,
                };
            }
        }
        "justify-content" => {
            if let Value::Keyword(k) = v {
                p.justify_content = match k.as_str() {
                    "flex-start" | "start" => Some(JustifyContent::FlexStart),
                    "center" => Some(JustifyContent::Center),
                    "flex-end" | "end" => Some(JustifyContent::FlexEnd),
                    "space-between" => Some(JustifyContent::SpaceBetween),
                    _ => None,
                };
            }
        }
        "gap" => {
            if let Some(l) = length_or_zero(v) {
                p.gap = Some(l);
            }
        }
        "border-radius" => {
            if let Some(l) = length_or_zero(v) {
                p.border_radius = Some(l);
            }
        }
        "background-image" => {
            if let Value::Url(u) = v {
                p.background_image = Some(u.clone());
            }
        }
        "background" => {
            if let Value::Url(u) = v {
                p.background_image = Some(u.clone());
            } else if let Value::Color(c) = v {
                p.background_color = Some(*c);
            }
        }
        "opacity" => {
            if let Value::Number(n) = v {
                p.opacity = Some(n.clamp(0.0, 1.0));
            }
        }
        "position" => {
            if let Value::Keyword(k) = v {
                p.position = match k.as_str() {
                    "relative" => Some(Position::Relative),
                    "absolute" => Some(Position::Absolute),
                    "fixed" => Some(Position::Fixed),
                    // static and sticky (degraded) are normal-flow
                    "sticky" | "static" => Some(Position::Static),
                    _ => None,
                };
            }
        }
        "top" | "right" | "bottom" | "left" => {
            set_side(&mut p.offsets, None, side_of(name), length_or_zero(v));
        }
        _ => {}
    }
}

/// The `display` a value sets; unknown keywords degrade to block.
fn display_from(v: &Value) -> Option<Display> {
    Some(match v {
        Value::Keyword(k) => match k.as_str() {
            "block" => Display::Block,
            "inline" => Display::Inline,
            "list-item" => Display::ListItem,
            "flex" => Display::Flex,
            "none" => Display::None,
            // table/grid/... degrade to block for now
            _ => Display::Block,
        },
        Value::None => Display::None,
        _ => return None,
    })
}

/// `font-size` in px. A percentage is relative to the parent's font size and
/// `vw` to the viewport; the keyword sizes are the legacy absolute ones.
/// Floored at 1px.
fn font_size_px(v: &Value, parent_font: f32, ctx: &StyleCtx) -> Option<f32> {
    let px = match v {
        Value::Length(Length(pct, LengthUnit::Percent)) => pct / 100.0 * parent_font,
        Value::Length(l) => resolve_px(l, ctx, parent_font),
        Value::Number(n) => *n,
        Value::Keyword(k) => match k.as_str() {
            "smaller" => parent_font * 0.8,
            "larger" => parent_font * 1.2,
            "x-small" => 10.0,
            "small" => 13.0,
            "medium" => 16.0,
            "large" => 18.0,
            "x-large" => 24.0,
            "xx-large" => 32.0,
            _ => return None,
        },
        _ => return None,
    };
    Some(px.max(1.0))
}

/// `line-height` as computed: a percentage is relative to the element's own
/// font size, which is exactly what the plain number form means.
fn line_height_from(v: &Value) -> Option<LineHeight> {
    match v {
        Value::Number(n) => Some(LineHeight::Number(*n)),
        Value::Length(Length(pct, LengthUnit::Percent)) => Some(LineHeight::Number(pct / 100.0)),
        Value::Length(l) => Some(LineHeight::Length(*l)),
        Value::Keyword(k) if k == "normal" => Some(LineHeight::Normal),
        _ => None,
    }
}

/// `font: [style] [variant] [weight] size[/line-height] family`, e.g.
/// `font: italic small-caps bold 16px/2 cursive`. The parts it leaves out are
/// reset to their initial values, as the shorthand does in a browser. Values
/// this engine cannot model (system fonts, `inherit`) change nothing.
fn apply_font_shorthand(p: &mut Partial, v: &Value, parent_font: f32, ctx: &StyleCtx) {
    let Some(parts) = components(v) else {
        return;
    };
    // style, variant, stretch and weight come first, in any order, once each
    let mut style = None;
    let mut weight = None;
    let mut rest = parts.as_slice();
    while let Some((part, tail)) = rest.split_first() {
        match part {
            Value::Keyword(k)
                if style.is_none() && matches!(k.as_str(), "italic" | "oblique" | "normal") =>
            {
                style = Some(if k == "normal" {
                    FontStyle::Normal
                } else {
                    FontStyle::Italic
                })
            }
            Value::Keyword(k)
                if weight.is_none()
                    && matches!(k.as_str(), "bold" | "bolder" | "lighter" | "normal") =>
            {
                weight = Some(if matches!(k.as_str(), "bold" | "bolder") {
                    700
                } else {
                    400
                })
            }
            // font-variant and font-stretch keywords: not modelled, skipped
            Value::Keyword(k)
                if matches!(
                    k.as_str(),
                    "small-caps"
                        | "ultra-condensed"
                        | "extra-condensed"
                        | "condensed"
                        | "semi-condensed"
                        | "semi-expanded"
                        | "expanded"
                        | "extra-expanded"
                        | "ultra-expanded"
                ) => {}
            Value::Number(n)
                if weight.is_none() && (100.0..=900.0).contains(n) && n.fract() == 0.0 =>
            {
                weight = Some(*n as u16);
            }
            _ => break,
        }
        rest = tail;
    }
    let Some((size_part, mut rest)) = rest.split_first() else {
        return;
    };
    let mut size = size_part.clone();
    let mut line_height = None;
    // `16px/2`: the line-height shares the size's component, or follows a
    // spaced-out slash as its own
    if let Value::Keyword(k) = size_part {
        if let Some((s, lh)) = k.split_once('/') {
            let (Some(s), Some(lh)) = (parse_value(s), parse_value(lh)) else {
                return;
            };
            size = s;
            line_height = Some(lh);
        }
    }
    if line_height.is_none() {
        if let Some((slash, tail)) = rest.split_first() {
            if *slash == Value::Keyword("/".to_string()) {
                let Some((lh, tail)) = tail.split_first() else {
                    return;
                };
                line_height = Some(lh.clone());
                rest = tail;
            }
        }
    }
    let Some(px) = font_size_px(&size, parent_font, ctx) else {
        return;
    };
    let line_height = match line_height {
        Some(v) => line_height_from(&v),
        None => Some(LineHeight::Normal),
    };
    let (Some(line_height), Some(family)) = (line_height, family_from(rest)) else {
        return;
    };
    p.font_size = Some(px);
    p.line_height = Some(line_height);
    p.font_weight = Some(weight.unwrap_or(400));
    p.font_style = Some(style.unwrap_or(FontStyle::Normal));
    p.font_family = Some(family_from_keywords(&family));
}

/// The family list at the end of a `font` shorthand, as one string. None
/// unless every component is a keyword.
fn family_from(rest: &[Value]) -> Option<String> {
    let keywords: Option<Vec<&str>> = rest
        .iter()
        .map(|part| match part {
            Value::Keyword(k) => Some(k.as_str()),
            _ => None,
        })
        .collect();
    // `font: 14px` has no family: invalid
    keywords.filter(|ks| !ks.is_empty()).map(|ks| ks.join(" "))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Side {
    Top,
    Right,
    Bottom,
    Left,
}

/// The side a per-side property names (`margin-top`, `border-left-width`).
fn side_of(property: &str) -> Side {
    let names = |side: &str| property.split('-').any(|word| word == side);
    if names("right") {
        Side::Right
    } else if names("bottom") {
        Side::Bottom
    } else if names("left") {
        Side::Left
    } else {
        Side::Top
    }
}

fn side_slot<T>(sides: &mut Sides<T>, side: Side) -> &mut T {
    match side {
        Side::Top => &mut sides.top,
        Side::Right => &mut sides.right,
        Side::Bottom => &mut sides.bottom,
        Side::Left => &mut sides.left,
    }
}

/// Set one side of a 1-4 value slot; the other sides start out as `blank`.
fn set_side<T: Clone>(slot: &mut Option<Sides<T>>, blank: T, side: Side, value: T) {
    let mut sides = slot.take().unwrap_or_else(|| Sides::uniform(blank));
    *side_slot(&mut sides, side) = value;
    *slot = Some(sides);
}

/// A 1-4 value shorthand (`margin: 1px 2px`) expanded clockwise. Every
/// component goes through `conv`; one that `conv` rejects invalidates the
/// whole value.
fn sides_from<T: Clone>(v: &Value, conv: impl Fn(&Value) -> Option<T>) -> Option<Sides<T>> {
    let parts = components(v)?;
    let values: Vec<T> = parts.iter().map(conv).collect::<Option<_>>()?;
    expand_sides(&values)
}

/// A length, or the unitless `0` (the only unitless length CSS allows).
fn length_or_zero(v: &Value) -> Option<Length> {
    match v {
        Value::Length(l) => Some(*l),
        Value::Number(n) if *n == 0.0 => Some(zero_px()),
        _ => None,
    }
}

/// One margin component: `Some(Some(len))` for a length, `Some(None)` for
/// `auto`, `None` when the value is not a valid margin.
fn margin_component(v: &Value) -> Option<Option<Length>> {
    match v {
        Value::Auto => Some(None),
        other => length_or_zero(other).map(Some),
    }
}

/// One component of a `border` shorthand: `<line-width> || <line-style> || <color>`.
enum BorderPiece {
    Width(Length),
    Style(BorderStyle),
    Color(Color),
}

/// `medium`, the initial border width; `thin` is 1px and `thick` 5px.
const MEDIUM_PX: f32 = 3.0;

/// A `<line-width>`: a length, the unitless `0`, or `thin` / `medium` / `thick`.
fn border_width_component(v: &Value) -> Option<Length> {
    match v {
        Value::Keyword(k) => Some(Length(
            match k.as_str() {
                "thin" => 1.0,
                "medium" => MEDIUM_PX,
                "thick" => 5.0,
                _ => return None,
            },
            LengthUnit::Px,
        )),
        other => length_or_zero(other),
    }
}

fn border_style_component(v: &Value) -> Option<BorderStyle> {
    match v {
        Value::None => Some(BorderStyle::None),
        Value::Keyword(k) => BorderStyle::from_keyword(k),
        _ => None,
    }
}

fn color_component(v: &Value) -> Option<Color> {
    match v {
        Value::Color(c) => Some(*c),
        _ => None,
    }
}

fn set_border_width(p: &mut Partial, side: Side, width: f32) {
    set_side(&mut p.border_width, 0.0, side, width);
}

/// `border` / `border-top`…: width, style and color in any order, each at most
/// once. A style that is left out is `solid` unless the width is zero — how
/// browsers read `border: 1px red` and `border: 0`. A width that is left out
/// is `medium` for a drawn style.
fn border_shorthand(v: &Value) -> Option<(Length, BorderStyle, Option<Color>)> {
    let (mut width, mut style, mut color) = (None, None, None);
    for part in components(v)? {
        let piece = match &part {
            Value::None => BorderPiece::Style(BorderStyle::None),
            Value::Color(c) => BorderPiece::Color(*c),
            Value::Keyword(k) => match BorderStyle::from_keyword(k) {
                Some(s) => BorderPiece::Style(s),
                None => BorderPiece::Width(border_width_component(&part)?),
            },
            other => BorderPiece::Width(border_width_component(other)?),
        };
        match piece {
            BorderPiece::Width(l) if width.is_none() => width = Some(l),
            BorderPiece::Style(s) if style.is_none() => style = Some(s),
            BorderPiece::Color(c) if color.is_none() => color = Some(c),
            _ => return None, // unknown or repeated component
        }
    }
    let zero = matches!(width, Some(l) if l.0 == 0.0);
    let style = style.unwrap_or(if zero {
        BorderStyle::None
    } else {
        BorderStyle::Solid
    });
    let width = width.unwrap_or(if style.is_visible() {
        Length(MEDIUM_PX, LengthUnit::Px)
    } else {
        zero_px()
    });
    Some((width, style, color))
}

fn family_from_keywords(k: &str) -> FamilyKind {
    // family names may be quoted and end with a comma: `"Arial", sans-serif`
    for tok in k.split_whitespace() {
        match tok.trim_matches(|c| c == '"' || c == '\'' || c == ',') {
            "monospace" | "mono" | "courier" | "consolas" => return FamilyKind::Mono,
            "serif" | "georgia" | "times" | "garamond" => return FamilyKind::Serif,
            "sans-serif" | "sans" | "arial" | "helvetica" | "verdana" | "system-ui" => {
                return FamilyKind::Sans
            }
            _ => {}
        }
    }
    FamilyKind::Sans
}
