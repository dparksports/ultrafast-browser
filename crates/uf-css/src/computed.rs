//! Computed style: cascade across origins (UA < author < inline), specificity,
//! source order; inheritance of inheritable properties.
//!
//! Margin sides are `Option<Length>`: `None` = `auto` (used for centering).
//! Padding sides are always concrete.

use crate::parser::{parse_declarations, Specificity, Stylesheet};
use crate::values::{Color, Length, LengthUnit, Sides, Value};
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
/// and the parent's computed style for inheritance.
pub fn compute_styles(
    node: &NodeRef,
    ua: &Stylesheet,
    authors: &[&Stylesheet],
    parent: Option<&ComputedStyle>,
    viewport_width: f32,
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
        viewport_width,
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
            viewport_width,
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
    for c in &candidates {
        apply(&mut partial, c.decl, parent);
    }
    // inline style attribute — highest origin, always wins per-property
    if let Some(style_attr) = uf_dom::attr(node, "style") {
        for decl in parse_declarations(&style_attr) {
            apply(&mut partial, &decl, parent);
        }
    }

    finish(partial, parent)
}

fn finish(p: Partial, parent: Option<&ComputedStyle>) -> ComputedStyle {
    // opacity inherits multiply? No 2014 per spec opacity is NOT inherited; default 1.0
    let def = ComputedStyle::default();
    let inherit = |set: Option<Color>, fb: Color, inheritable: bool| -> Color {
        set.or_else(|| {
            if inheritable {
                parent.map(|x| x.color)
            } else {
                None
            }
        })
        .unwrap_or(fb)
    };
    let _ = inherit;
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
            .unwrap_or(def.font_size),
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
        border_width: p.border_width.unwrap_or(def.border_width),
        border_color: p.border_color.unwrap_or(def.border_color),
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

fn resolve_px(l: &Length, parent_font: f32) -> f32 {
    l.resolve(parent_font, 16.0, 0.0)
}

fn apply(p: &mut Partial, decl: &Declaration, parent: Option<&ComputedStyle>) {
    let parent_font = parent.map(|x| x.font_size).unwrap_or(16.0);
    let name = decl.name.as_str();
    let v = &decl.value;
    match name {
        "display" => {
            p.display = match v {
                Value::Keyword(k) => match k.as_str() {
                    "block" => Some(Display::Block),
                    "inline" => Some(Display::Inline),
                    "list-item" => Some(Display::ListItem),
                    "flex" => Some(Display::Flex),
                    "none" => Some(Display::None),
                    // table/grid/... degrade to block for now
                    _ => Some(Display::Block),
                },
                Value::None => Some(Display::None),
                _ => None,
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
        "font-size" => match v {
            Value::Length(l) => p.font_size = Some(resolve_px(l, parent_font).max(1.0)),
            Value::Number(n) => p.font_size = Some((*n).max(1.0)),
            Value::Keyword(k) => match k.as_str() {
                "smaller" => p.font_size = Some(parent_font * 0.8),
                "larger" => p.font_size = Some(parent_font * 1.2),
                "x-small" => p.font_size = Some(10.0),
                "small" => p.font_size = Some(13.0),
                "medium" => p.font_size = Some(16.0),
                "large" => p.font_size = Some(18.0),
                "x-large" => p.font_size = Some(24.0),
                "xx-large" => p.font_size = Some(32.0),
                _ => {}
            },
            _ => {}
        },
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
        "margin" => {
            if let Some(sides) = margin_sides_from(v) {
                p.margin = Some(sides);
            }
        }
        "margin-top" => set_margin_side(&mut p.margin, v, Side::Top),
        "margin-right" => set_margin_side(&mut p.margin, v, Side::Right),
        "margin-bottom" => set_margin_side(&mut p.margin, v, Side::Bottom),
        "margin-left" => set_margin_side(&mut p.margin, v, Side::Left),
        "padding" => {
            if let Some(sides) = length_sides_from(v) {
                p.padding = Some(sides);
            }
        }
        "padding-top" => set_padding_side(&mut p.padding, v, Side::Top),
        "padding-right" => set_padding_side(&mut p.padding, v, Side::Right),
        "padding-bottom" => set_padding_side(&mut p.padding, v, Side::Bottom),
        "padding-left" => set_padding_side(&mut p.padding, v, Side::Left),
        "border" => {
            // `1px solid red` — width + style + color in any order
            let text = match v {
                Value::Keyword(k) if k.contains(' ') => k.clone(),
                _ => return,
            };
            for tok in text.split_whitespace() {
                if let Some(Value::Length(l)) = crate::parser::parse_value(tok) {
                    p.border_width = Some(Sides::uniform(resolve_px(&l, parent_font)));
                } else if let Some(c) = crate::values::parse_color(tok) {
                    p.border_color = Some(c);
                }
                // style keywords (solid/dashed...) ignored
            }
        }
        "border-width" => {
            if let Some(sides) = length_sides_from(v) {
                p.border_width = Some(Sides {
                    top: resolve_px(&sides.top, parent_font),
                    right: resolve_px(&sides.right, parent_font),
                    bottom: resolve_px(&sides.bottom, parent_font),
                    left: resolve_px(&sides.left, parent_font),
                });
            }
        }
        "border-color" => {
            if let Value::Color(c) = v {
                p.border_color = Some(*c);
            }
        }
        "width" => match v {
            Value::Length(l) => p.width = Some(*l),
            Value::Auto | Value::None => p.width = None,
            _ => {}
        },
        "max-width" => match v {
            Value::Length(l) => p.max_width = Some(*l),
            Value::None => p.max_width = None,
            _ => {}
        },
        "min-width" => match v {
            Value::Length(l) => p.min_width = Some(*l),
            Value::None => p.min_width = None,
            _ => {}
        },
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
        "height" => match v {
            Value::Length(l) => p.height = Some(*l),
            Value::Auto | Value::None => p.height = None,
            _ => {}
        },
        "line-height" => match v {
            Value::Number(n) => p.line_height = Some(LineHeight::Number(*n)),
            Value::Length(l) => p.line_height = Some(LineHeight::Length(*l)),
            Value::Keyword(k) if k == "normal" => p.line_height = Some(LineHeight::Normal),
            _ => {}
        },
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
            if let Value::Length(l) = v {
                p.gap = Some(*l);
            }
        }
        "border-radius" => {
            if let Value::Length(l) = v {
                p.border_radius = Some(*l);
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
            let mut s = p.offsets.unwrap_or_default();
            let slot = match name {
                "top" => &mut s.top,
                "right" => &mut s.right,
                "bottom" => &mut s.bottom,
                _ => &mut s.left,
            };
            *slot = match v {
                Value::Length(l) => Some(*l),
                Value::Number(n) if *n == 0.0 => Some(Length(0.0, LengthUnit::Px)),
                Value::Auto | Value::None => None,
                _ => None,
            };
            p.offsets = Some(s);
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
enum Side {
    Top,
    Right,
    Bottom,
    Left,
}

fn margin_sides_from(v: &Value) -> Option<MarginSides> {
    let conv = |x: Value| -> Option<Option<Length>> {
        match x {
            Value::Length(l) => Some(Some(l)),
            Value::Number(0.0) => Some(Some(zero_px())), // unitless 0
            Value::Auto | Value::None => Some(None),
            _ => None,
        }
    };
    match v {
        Value::Keyword(k) if k.contains(' ') => {
            let sides = crate::parser::parse_sides(k)?;
            Some(Sides {
                top: conv(sides.top)?,
                right: conv(sides.right)?,
                bottom: conv(sides.bottom)?,
                left: conv(sides.left)?,
            })
        }
        Value::Length(l) => Some(Sides::uniform(Some(*l))),
        Value::Auto | Value::None => Some(Sides::uniform(None)),
        _ => None,
    }
}

fn length_sides_from(v: &Value) -> Option<Sides<Length>> {
    let conv = |x: Value| -> Option<Length> {
        match x {
            Value::Length(l) => Some(l),
            Value::Number(0.0) => Some(zero_px()),
            Value::Auto | Value::None => Some(zero_px()),
            _ => None,
        }
    };
    match v {
        Value::Keyword(k) if k.contains(' ') => {
            let sides = crate::parser::parse_sides(k)?;
            Some(Sides {
                top: conv(sides.top)?,
                right: conv(sides.right)?,
                bottom: conv(sides.bottom)?,
                left: conv(sides.left)?,
            })
        }
        Value::Length(l) => Some(Sides::uniform(*l)),
        _ => None,
    }
}

fn margin_sides_or_zero(slot: &Option<MarginSides>) -> MarginSides {
    slot.unwrap_or(Sides {
        top: Some(zero_px()),
        right: Some(zero_px()),
        bottom: Some(zero_px()),
        left: Some(zero_px()),
    })
}

fn set_margin_side(slot: &mut Option<MarginSides>, v: &Value, side: Side) {
    if let Value::Length(l) = v {
        let mut s = margin_sides_or_zero(slot);
        match side {
            Side::Top => s.top = Some(*l),
            Side::Right => s.right = Some(*l),
            Side::Bottom => s.bottom = Some(*l),
            Side::Left => s.left = Some(*l),
        }
        *slot = Some(s);
    }
}

fn set_padding_side(slot: &mut Option<Sides<Length>>, v: &Value, side: Side) {
    if let Value::Length(l) = v {
        let mut s = slot.unwrap_or_else(|| Sides::uniform(zero_px()));
        match side {
            Side::Top => s.top = *l,
            Side::Right => s.right = *l,
            Side::Bottom => s.bottom = *l,
            Side::Left => s.left = *l,
        }
        *slot = Some(s);
    }
}

fn family_from_keywords(k: &str) -> FamilyKind {
    for tok in k.split_whitespace() {
        match tok {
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
