//! Computed style: cascade across origins (UA < author < inline), specificity,
//! source order; inheritance of inheritable properties.
//!
//! Margin sides are `Option<Length>`: `None` = `auto` (used for centering).
//! Padding sides are always concrete.
//!
//! A `calc()` sum of more than one term cannot be a `Length`, because a
//! percentage only resolves against the box's containing block. Such a value
//! is kept in the `calc` field, in the slot of its property, and the `used_*`
//! accessors of `ComputedStyle` read the plain field and its shadow as one.

use crate::grid::GridLine;
use crate::parser::unquote;
use crate::parser::{components, parse_declarations, parse_value};
use crate::parser::{SelectorTarget, Specificity, Stylesheet};
use crate::values::{
    expand_sides, parse_linear_gradient_stops, split_top_level, CalcLength, Color, Length,
    LengthUnit, LinearGradient, ResolveCtx, Sides, Value,
};
use std::collections::BTreeMap;
use std::rc::Rc;
use uf_dom::{ancestors, NodeRef};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Display {
    Block,
    Inline,
    /// A block of its own, laid out in a line like one big character.
    InlineBlock,
    ListItem,
    Flex,
    /// A grid: its items share a grid of tracks. (`inline-grid` computes to
    /// this too, and lays out in a block of its own.)
    Grid,
    /// A table: its rows' cells share a grid of columns.
    Table,
    /// A table laid out in a line, like an inline-block.
    InlineTable,
    TableRow,
    /// `thead`, `tbody` and `tfoot`: rows that belong together.
    TableRowGroup,
    TableCell,
    TableCaption,
    None,
}

impl Display {
    /// A table, in a block of its own or in a line.
    pub fn is_table(self) -> bool {
        matches!(self, Display::Table | Display::InlineTable)
    }

    /// The parts a table is built from (the table itself apart).
    pub fn is_table_part(self) -> bool {
        matches!(
            self,
            Display::TableRow | Display::TableRowGroup | Display::TableCell | Display::TableCaption
        )
    }
}

/// `border-collapse`: whether a table's cells each keep their own border,
/// with `border-spacing` between them, or the borders are one grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BorderCollapse {
    Separate,
    Collapse,
}

/// `float`: the side a box is taken out of the flow to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Float {
    None,
    Left,
    Right,
}

/// `clear`: the sides whose floats a box is put below.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Clear {
    None,
    Left,
    Right,
    Both,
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
    /// Every line but the last of a block reaches both edges: the gaps
    /// between its words share the room.
    Justify,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LineHeight {
    Normal,
    Number(f32),
    Length(Length),
}

/// `white-space`: how the spaces and newlines of the text are treated, and
/// whether lines wrap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WhiteSpace {
    /// Spaces collapse to one, lines wrap.
    Normal,
    /// Nothing collapses and nothing wraps: only the newlines in the text break.
    Pre,
    /// As `normal`, but nothing wraps: only an explicit break breaks.
    NoWrap,
    /// As `pre`, and lines also wrap.
    PreWrap,
    /// Spaces collapse, the newlines in the text break, lines wrap.
    PreLine,
}

impl WhiteSpace {
    /// Whether a line may wrap without an explicit break.
    pub fn wraps(self) -> bool {
        !matches!(self, WhiteSpace::Pre | WhiteSpace::NoWrap)
    }

    /// Whether the spaces of the text are kept as written.
    pub fn preserves_spaces(self) -> bool {
        matches!(self, WhiteSpace::Pre | WhiteSpace::PreWrap)
    }

    /// Whether a newline in the text is a line break.
    pub fn preserves_newlines(self) -> bool {
        matches!(
            self,
            WhiteSpace::Pre | WhiteSpace::PreWrap | WhiteSpace::PreLine
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
    /// In the flow until the page scrolls it to its `top` (or `bottom`):
    /// from then on it stays there, within the box it is in.
    Sticky,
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
    /// The main axis runs right to left.
    RowReverse,
    Column,
    /// The main axis runs bottom to top.
    ColumnReverse,
}

impl FlexDirection {
    /// True when the main axis is horizontal.
    pub fn is_row(self) -> bool {
        matches!(self, FlexDirection::Row | FlexDirection::RowReverse)
    }

    /// True when the main axis starts at what is usually its end.
    pub fn is_reversed(self) -> bool {
        matches!(
            self,
            FlexDirection::RowReverse | FlexDirection::ColumnReverse
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JustifyContent {
    FlexStart,
    Center,
    FlexEnd,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

/// `align-items` and `align-self`: where an item sits on the cross axis of
/// its line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlignItems {
    /// Fill the line (`auto` cross size only; anything else sits at the start).
    Stretch,
    FlexStart,
    Center,
    FlexEnd,
    /// First baselines line up (a row); otherwise as `flex-start`.
    Baseline,
}

/// `align-content`: where the lines of a flex container that wraps sit on
/// its cross axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlignContent {
    /// The lines share the cross size out equally.
    Stretch,
    FlexStart,
    Center,
    FlexEnd,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlexWrap {
    NoWrap,
    Wrap,
    /// As `wrap`, with the lines stacked from the cross end.
    WrapReverse,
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

/// `box-sizing`: what `width` and `height` measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoxSizing {
    /// The content box; padding and border come on top (the initial value).
    #[default]
    ContentBox,
    /// The border box; padding and border come out of it.
    BorderBox,
}

/// `visibility`, which is inherited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Visibility {
    #[default]
    Visible,
    /// The box keeps its space, but neither it nor anything in it is painted.
    Hidden,
    /// As `hidden` outside table layout.
    Collapse,
}

/// `overflow` on one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Overflow {
    /// Content that does not fit shows.
    #[default]
    Visible,
    /// Content that does not fit is cut off at the padding box.
    Hidden,
    /// As `hidden`, with a scrollbar when content overflows.
    Auto,
    /// As `hidden`, with a scrollbar always.
    Scroll,
    /// As `hidden`, but the box cannot be scrolled.
    Clip,
}

impl Overflow {
    /// Whether the axis cuts its content off.
    pub fn clips(self) -> bool {
        self != Overflow::Visible
    }
}

/// `z-index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZIndex {
    /// No layer of its own: the box paints in tree order.
    #[default]
    Auto,
    /// A stacking level: lower paints first, negative below the box's content.
    Integer(i32),
}

/// `vertical-align` of an inline box.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum VerticalAlign {
    #[default]
    Baseline,
    /// Below the baseline.
    Sub,
    /// Above the baseline.
    Super,
    /// The top of the line box.
    Top,
    TextTop,
    /// The middle of the line box.
    Middle,
    /// The bottom of the line box.
    Bottom,
    TextBottom,
    /// A length raises the box (a negative one lowers it); a percentage is of
    /// the line height.
    Length(Length),
}

/// `text-overflow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextOverflow {
    #[default]
    Clip,
    Ellipsis,
}

/// The custom properties (`--name: value`) an element sees: what it declares
/// over what it inherits. A style shares its parent's set unless it declares
/// any, so a large `:root` block costs nothing per element.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CustomProps(BTreeMap<String, String>);

impl CustomProps {
    /// The value of a custom property, as it was written.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Every property, by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// What an element sees: what it inherits, with its own declarations over
    /// them (`None` declares a variable undefined). An element that declares
    /// none shares its parent's set.
    fn resolve(own: BTreeMap<String, Option<String>>, parent: Option<&ComputedStyle>) -> Rc<Self> {
        if own.is_empty() {
            return parent.map_or_default(|p| Rc::clone(&p.custom));
        }
        let mut all = parent.map(|p| (*p.custom).clone()).unwrap_or_default();
        for (name, value) in own {
            match value {
                Some(value) => {
                    all.0.insert(name, value);
                }
                None => {
                    all.0.remove(&name);
                }
            }
        }
        Rc::new(all)
    }
}

/// The `calc()` sums of the length-valued properties. A slot is set when the
/// property's cascaded value is a sum of more than one term; the plain field
/// of the same name is then at its `auto`/zero value, and the `used_*`
/// accessor of `ComputedStyle` returns the sum.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CalcSizes {
    pub width: Option<CalcLength>,
    pub height: Option<CalcLength>,
    pub max_width: Option<CalcLength>,
    pub min_width: Option<CalcLength>,
    pub max_height: Option<CalcLength>,
    pub min_height: Option<CalcLength>,
    /// Per side: `None` where that margin is a plain length or `auto`.
    pub margin: Sides<Option<CalcLength>>,
    pub padding: Sides<Option<CalcLength>>,
    /// `top`, `right`, `bottom`, `left`.
    pub offsets: Sides<Option<CalcLength>>,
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
    /// The first family a `font-family` names, as written (without quotes):
    /// what a `@font-face` font is looked up by.
    pub font_family_name: Option<Rc<str>>,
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
    /// `flex-grow`, `flex-shrink`: how gladly a flex item takes, or gives
    /// up, room on the main axis.
    pub flex_grow: f32,
    pub flex_shrink: f32,
    /// `flex-basis`: the main size a flex item starts from; `None` is `auto`,
    /// its `width`/`height` or else what its content needs.
    pub flex_basis: Option<Length>,
    /// `align-items`: the default for the items of a flex container.
    pub align_items: AlignItems,
    /// `align-self`, declared on the item; `None` (`auto`) defers to the
    /// container's `align-items`.
    pub align_self: Option<AlignItems>,
    pub align_content: AlignContent,
    pub flex_wrap: FlexWrap,
    /// `order`: items of a lower order come first on the main axis.
    pub order: i32,
    pub border_collapse: BorderCollapse,
    /// `border-spacing`: the room between a table's cells, across and down.
    pub border_spacing: (Length, Length),
    pub float: Float,
    pub clear: Clear,
    pub grid_template_columns: Vec<crate::grid::TemplatePart>,
    pub grid_template_rows: Vec<crate::grid::TemplatePart>,
    pub grid_auto_columns: crate::grid::Track,
    pub grid_auto_rows: crate::grid::Track,
    pub grid_auto_flow: crate::grid::GridAutoFlow,
    /// `grid-column` and `grid-row`: where an item starts and ends.
    pub grid_column: (crate::grid::GridLine, crate::grid::GridLine),
    pub grid_row: (crate::grid::GridLine, crate::grid::GridLine),
    /// `justify-items`: the default for the items along their track.
    pub justify_items: AlignItems,
    pub justify_self: Option<AlignItems>,
    pub border_radius: Option<Length>,
    pub background_image: Option<String>,
    pub opacity: f32,
    pub position: Position,
    pub offsets: Sides<Option<Length>>,
    /// The custom properties the element sees, inherited unless it declares
    /// its own value: what `var()` reads.
    pub custom: Rc<CustomProps>,
    /// `calc()` sums; see the module notes.
    pub calc: CalcSizes,
    pub box_sizing: BoxSizing,
    pub min_height: Option<Length>,
    pub max_height: Option<Length>,
    /// `overflow-x` and `overflow-y`. A clipped axis makes a `visible` one
    /// compute to `auto`.
    pub overflow_x: Overflow,
    pub overflow_y: Overflow,
    pub z_index: ZIndex,
    pub visibility: Visibility,
    pub vertical_align: VerticalAlign,
    /// A `line-through` text decoration.
    pub line_through: bool,
    /// Stored for scripts and `getComputedStyle`; layout does not apply it.
    pub text_overflow: TextOverflow,
    /// A `linear-gradient()` background, painted over `background_color`.
    pub background_gradient: Option<LinearGradient>,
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
            font_family_name: None,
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
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: None,
            align_items: AlignItems::Stretch,
            align_self: None,
            align_content: AlignContent::Stretch,
            flex_wrap: FlexWrap::NoWrap,
            order: 0,
            border_collapse: BorderCollapse::Separate,
            border_spacing: (zero_px(), zero_px()),
            float: Float::None,
            clear: Clear::None,
            grid_template_columns: Vec::new(),
            grid_template_rows: Vec::new(),
            grid_auto_flow: crate::grid::GridAutoFlow::Row,
            grid_column: (GridLine::Auto, GridLine::Auto),
            grid_row: (GridLine::Auto, GridLine::Auto),
            justify_self: None,
            grid_auto_columns: crate::grid::Track {
                min: crate::grid::TrackSize::Auto,
                max: crate::grid::TrackSize::Auto,
            },
            grid_auto_rows: crate::grid::Track {
                min: crate::grid::TrackSize::Auto,
                max: crate::grid::TrackSize::Auto,
            },
            justify_items: AlignItems::Stretch,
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
            custom: Rc::default(),
            calc: CalcSizes::default(),
            box_sizing: BoxSizing::ContentBox,
            min_height: None,
            max_height: None,
            overflow_x: Overflow::Visible,
            overflow_y: Overflow::Visible,
            z_index: ZIndex::Auto,
            visibility: Visibility::Visible,
            vertical_align: VerticalAlign::Baseline,
            line_through: false,
            text_overflow: TextOverflow::Clip,
            background_gradient: None,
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
        (self.used_width().is_some() || self.used_max_width().is_some())
            && self.margin.left.is_none()
            && self.margin.right.is_none()
    }

    // ---- used values: the plain field, or the `calc()` sum declared for it ----

    /// `width` as declared (`None` = `auto`).
    pub fn used_width(&self) -> Option<CalcLength> {
        self.calc.width.or_else(|| self.width.map(CalcLength::from))
    }

    /// `height` as declared (`None` = `auto`).
    pub fn used_height(&self) -> Option<CalcLength> {
        self.calc
            .height
            .or_else(|| self.height.map(CalcLength::from))
    }

    pub fn used_max_width(&self) -> Option<CalcLength> {
        self.calc
            .max_width
            .or_else(|| self.max_width.map(CalcLength::from))
    }

    pub fn used_min_width(&self) -> Option<CalcLength> {
        self.calc
            .min_width
            .or_else(|| self.min_width.map(CalcLength::from))
    }

    pub fn used_max_height(&self) -> Option<CalcLength> {
        self.calc
            .max_height
            .or_else(|| self.max_height.map(CalcLength::from))
    }

    pub fn used_min_height(&self) -> Option<CalcLength> {
        self.calc
            .min_height
            .or_else(|| self.min_height.map(CalcLength::from))
    }

    /// The four margins; `None` on a side is `auto`.
    pub fn used_margin(&self) -> Sides<Option<CalcLength>> {
        Sides {
            top: self
                .calc
                .margin
                .top
                .or_else(|| self.margin.top.map(CalcLength::from)),
            right: self
                .calc
                .margin
                .right
                .or_else(|| self.margin.right.map(CalcLength::from)),
            bottom: self
                .calc
                .margin
                .bottom
                .or_else(|| self.margin.bottom.map(CalcLength::from)),
            left: self
                .calc
                .margin
                .left
                .or_else(|| self.margin.left.map(CalcLength::from)),
        }
    }

    pub fn used_padding(&self) -> Sides<CalcLength> {
        Sides {
            top: self
                .calc
                .padding
                .top
                .unwrap_or_else(|| CalcLength::from(self.padding.top)),
            right: self
                .calc
                .padding
                .right
                .unwrap_or_else(|| CalcLength::from(self.padding.right)),
            bottom: self
                .calc
                .padding
                .bottom
                .unwrap_or_else(|| CalcLength::from(self.padding.bottom)),
            left: self
                .calc
                .padding
                .left
                .unwrap_or_else(|| CalcLength::from(self.padding.left)),
        }
    }

    /// `top`, `right`, `bottom`, `left`; `None` on a side is `auto`.
    pub fn used_offsets(&self) -> Sides<Option<CalcLength>> {
        Sides {
            top: self
                .calc
                .offsets
                .top
                .or_else(|| self.offsets.top.map(CalcLength::from)),
            right: self
                .calc
                .offsets
                .right
                .or_else(|| self.offsets.right.map(CalcLength::from)),
            bottom: self
                .calc
                .offsets
                .bottom
                .or_else(|| self.offsets.bottom.map(CalcLength::from)),
            left: self
                .calc
                .offsets
                .left
                .or_else(|| self.offsets.left.map(CalcLength::from)),
        }
    }

    /// The value of a custom property, as it was written.
    pub fn custom_prop(&self, name: &str) -> Option<&str> {
        self.custom.get(name)
    }
}

/// A colour a property was declared with.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ColorValue {
    Fixed(Color),
    /// `currentColor`: the element's own `color`, known once the cascade is done.
    Current,
}

/// A `background-image`: nothing, an image, or a gradient. A gradient notes
/// which of its stops said `currentColor`, to resolve once `color` is known.
#[derive(Debug, Clone, PartialEq)]
enum BgImage {
    None,
    Url(String),
    Gradient {
        gradient: LinearGradient,
        current_color_stops: Vec<usize>,
    },
}

/// The properties while they cascade: `None` until a declaration sets one.
#[derive(Default)]
struct Partial {
    display: Option<Display>,
    background_color: Option<ColorValue>,
    color: Option<ColorValue>,
    font_size: Option<f32>,
    font_weight: Option<u16>,
    font_style: Option<FontStyle>,
    font_family: Option<FamilyKind>,
    font_family_name: Option<Rc<str>>,
    text_align: Option<TextAlign>,
    underline: Option<bool>,
    line_through: Option<bool>,
    margin: Option<MarginSides>,
    padding: Option<Sides<Length>>,
    border_width: Option<Sides<f32>>,
    border_color: Option<ColorValue>,
    border_style: Option<Sides<BorderStyle>>,
    width: Option<Length>,
    max_width: Option<Length>,
    min_width: Option<Length>,
    height: Option<Length>,
    max_height: Option<Length>,
    min_height: Option<Length>,
    line_height: Option<LineHeight>,
    white_space: Option<WhiteSpace>,
    text_transform: Option<TextTransform>,
    flex_direction: Option<FlexDirection>,
    justify_content: Option<JustifyContent>,
    flex_grow: Option<f32>,
    flex_shrink: Option<f32>,
    /// `None` until declared; `Some(FlexBasis::Auto)` once it is `auto`.
    flex_basis: Option<FlexBasis>,
    align_items: Option<AlignItems>,
    align_self: Option<AlignItems>,
    align_content: Option<AlignContent>,
    flex_wrap: Option<FlexWrap>,
    border_collapse: Option<BorderCollapse>,
    border_spacing: Option<(Length, Length)>,
    float: Option<Float>,
    clear: Option<Clear>,
    grid_template_columns: Option<Vec<crate::grid::TemplatePart>>,
    grid_template_rows: Option<Vec<crate::grid::TemplatePart>>,
    grid_auto_columns: Option<crate::grid::Track>,
    grid_auto_rows: Option<crate::grid::Track>,
    grid_auto_flow: Option<crate::grid::GridAutoFlow>,
    grid_column_start: Option<crate::grid::GridLine>,
    grid_column_end: Option<crate::grid::GridLine>,
    grid_row_start: Option<crate::grid::GridLine>,
    grid_row_end: Option<crate::grid::GridLine>,
    justify_items: Option<AlignItems>,
    justify_self: Option<AlignItems>,
    order: Option<i32>,
    gap: Option<Length>,
    border_radius: Option<Length>,
    background_image: Option<BgImage>,
    opacity: Option<f32>,
    position: Option<Position>,
    offsets: Option<Sides<Option<Length>>>,
    box_sizing: Option<BoxSizing>,
    visibility: Option<Visibility>,
    overflow_x: Option<Overflow>,
    overflow_y: Option<Overflow>,
    z_index: Option<ZIndex>,
    vertical_align: Option<VerticalAlign>,
    text_overflow: Option<TextOverflow>,
    /// The `calc()` shadows of the plain fields above.
    calc: CalcSizes,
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
fn collect_sheet<'a>(
    sheet: &'a Stylesheet,
    origin: Origin,
    order: &mut usize,
    out: &mut Vec<Candidate<'a>>,
    viewport_width: f32,
    target: &SelectorTarget<'_>,
) {
    for rule in &sheet.rules {
        if let Some(mq) = &rule.media {
            if !mq.matches(viewport_width) {
                continue;
            }
        }
        for sel in &rule.selectors {
            if sel.matches_target(target) {
                let specificity = sel.specificity();
                for decl in &rule.declarations {
                    out.push(Candidate {
                        origin,
                        important: decl.important,
                        specificity,
                        order: *order,
                        decl,
                    });
                    *order += 1;
                }
            }
        }
    }
}

/// Every declaration of every rule in `ua` and `authors` that matches `node`,
/// in cascade order: origin, then importance, then specificity, then source
/// order.
fn collect_candidates<'a>(
    node: &NodeRef,
    ua: &'a Stylesheet,
    authors: &[&'a Stylesheet],
    viewport_width: f32,
) -> Vec<Candidate<'a>> {
    let mut chain: Vec<NodeRef> = ancestors(node).collect();
    chain.reverse(); // root first
    let target = SelectorTarget::new(node, &chain);
    let mut candidates = Vec::new();
    let mut order = 0usize;
    collect_sheet(
        ua,
        Origin::UserAgent,
        &mut order,
        &mut candidates,
        viewport_width,
        &target,
    );
    for sheet in authors {
        collect_sheet(
            sheet,
            Origin::Author,
            &mut order,
            &mut candidates,
            viewport_width,
            &target,
        );
    }
    candidates.sort_by(|a, b| {
        (a.origin as u8, a.important)
            .cmp(&(b.origin as u8, b.important))
            .then_with(|| a.specificity.ids.cmp(&b.specificity.ids))
            .then_with(|| a.specificity.classes.cmp(&b.specificity.classes))
            .then_with(|| a.specificity.elements.cmp(&b.specificity.elements))
            .then_with(|| a.order.cmp(&b.order))
    });
    candidates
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
///
/// The parent's style is what the element inherits, custom properties
/// included: an element sees its own `--name` declarations over `parent`'s set.
pub fn compute_styles_in(
    node: &NodeRef,
    ua: &Stylesheet,
    authors: &[&Stylesheet],
    parent: Option<&ComputedStyle>,
    ctx: &StyleCtx,
) -> ComputedStyle {
    if !uf_dom::is_element(node) {
        return parent.cloned().unwrap_or_default();
    }
    let candidates = collect_candidates(node, ua, authors, ctx.viewport_width);
    let inline = uf_dom::attr(node, "style")
        .map(|style| parse_declarations(&style))
        .unwrap_or_default();

    // the custom properties cascade first: every other value may read them
    let mut own = BTreeMap::new();
    for decl in candidates.iter().map(|c| c.decl).chain(&inline) {
        if decl.name.starts_with("--") {
            set_custom(&mut own, &decl.name, &decl.value);
        }
    }
    let vars = Vars {
        own: &own,
        inherited: parent.map(|p| p.custom.as_ref()),
    };
    let env = Env {
        parent,
        ctx,
        def: ComputedStyle::default(),
    };
    let mut partial = Partial::default();
    // whether an author or inline rule set `display`: that beats `hidden`
    let mut author_display = false;
    let from_sheets = candidates.iter().map(|c| (c.decl, c.origin));
    let from_inline = inline.iter().map(|decl| (decl, Origin::Author));
    for (decl, origin) in from_sheets.chain(from_inline) {
        if decl.name.starts_with("--") {
            continue;
        }
        if let Some(value) = resolve_vars(decl, &vars) {
            // applied whatever the origin; only an author's `display` counts against `hidden`
            let sets_display = apply(&mut partial, &decl.name, &value, &env);
            author_display |= sets_display && origin == Origin::Author;
        }
    }
    // the `hidden` attribute hides the element unless the author says otherwise
    if !author_display && uf_dom::attr(node, "hidden").is_some() {
        partial.display = Some(Display::None);
    }

    finish(partial, parent, ctx, CustomProps::resolve(own, parent))
}

/// The custom properties a `var()` may read during one element's cascade.
struct Vars<'a> {
    /// The element's own cascaded declarations; `None` declared it undefined.
    own: &'a BTreeMap<String, Option<String>>,
    /// What the element inherits.
    inherited: Option<&'a CustomProps>,
}

impl Vars<'_> {
    fn get(&self, name: &str) -> Option<&str> {
        match self.own.get(name) {
            Some(Some(value)) => return Some(value),
            // `initial`: undefined, whatever is inherited
            Some(None) => return None,
            None => {}
        }
        self.inherited.and_then(|props| props.get(name))
    }
}

/// Record a custom property declaration. `initial` makes the variable
/// undefined; the other CSS-wide keywords leave the inherited value alone.
fn set_custom(own: &mut BTreeMap<String, Option<String>>, name: &str, value: &Value) {
    let Value::Raw(text) = value else {
        return;
    };
    let value = text.trim();
    match value.to_ascii_lowercase().as_str() {
        "initial" => {
            own.insert(name.to_string(), None);
        }
        "inherit" | "unset" | "revert" => {}
        _ => {
            own.insert(name.to_string(), Some(value.to_string()));
        }
    }
}

/// A reference may nest this deep, in a variable's value or in a fallback,
/// before `var()` gives up: two variables that refer to each other never end.
const MAX_VAR_DEPTH: usize = 32;

/// The value of a declaration once its `var()` calls are substituted. None
/// when a variable is undefined and has no fallback: the declaration is
/// invalid and is ignored.
fn resolve_vars(decl: &Declaration, vars: &Vars<'_>) -> Option<Value> {
    match &decl.value {
        Value::Raw(text) => parse_value(&substitute_vars(text, vars, 0)?),
        value => Some(value.clone()),
    }
}

/// `text` with every `var(--name)` replaced by the variable's value, and
/// every `var(--name, fallback)` whose variable is undefined by the fallback.
fn substitute_vars(text: &str, vars: &Vars<'_>, depth: usize) -> Option<String> {
    if depth > MAX_VAR_DEPTH {
        return None;
    }
    let mut out = text.to_string();
    // a variable's value may be a `var()` itself: go on until none is left
    for _ in 0..MAX_VAR_DEPTH {
        let Some(open) = find_var(&out) else {
            return Some(out);
        };
        let close = closing_paren(&out, open + 3)?;
        let mut parts = split_top_level(&out[open + 4..close], ',');
        let name = parts.remove(0);
        let replacement = match vars.get(name.trim()) {
            Some(value) => value.trim().to_string(),
            None => {
                let fallback = parts.join(",");
                substitute_vars(&fallback, vars, depth + 1)?
            }
        };
        out = format!("{}{}{}", &out[..open], replacement, &out[close + 1..]);
    }
    None
}

/// Where the next `var(` of `text` starts: those characters where an
/// identifier could not continue, so not inside a longer name.
fn find_var(text: &str) -> Option<usize> {
    text.match_indices("var(")
        .find(|(i, _)| {
            i.checked_sub(1).is_none_or(|before| {
                let b = text.as_bytes()[before];
                !b.is_ascii_alphanumeric() && b != b'-' && b != b'_' && b.is_ascii()
            })
        })
        .map(|(i, _)| i)
}

/// The `)` that closes the `(` at `open`.
fn closing_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    text.char_indices()
        .skip_while(|(i, _)| *i < open)
        .find_map(|(i, c)| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            (c == ')' && depth == 0).then_some(i)
        })
}

/// What a declaration is applied with: the parent to inherit from, what the
/// units resolve against, and the initial values to reset to.
struct Env<'a> {
    parent: Option<&'a ComputedStyle>,
    ctx: &'a StyleCtx,
    def: ComputedStyle,
}

impl Env<'_> {
    fn parent_font(&self) -> f32 {
        self.parent.map_or(self.ctx.root_font, |p| p.font_size)
    }
}

/// Whether a property takes its parent's value when it is not declared.
/// `text-decoration` is not inherited in CSS, but this engine carries
/// `underline` and `line_through` down the tree, so `unset` follows suit.
fn is_inherited(property: &str) -> bool {
    matches!(
        property,
        "color"
            | "font"
            | "font-size"
            | "font-weight"
            | "font-style"
            | "font-family"
            | "line-height"
            | "text-align"
            | "text-decoration"
            | "text-decoration-line"
            | "text-transform"
            | "white-space"
            | "visibility"
    )
}

fn finish(
    p: Partial,
    parent: Option<&ComputedStyle>,
    ctx: &StyleCtx,
    custom: Rc<CustomProps>,
) -> ComputedStyle {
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
    // the colour comes first: `currentColor` elsewhere is the element's own
    let color = match p.color {
        Some(ColorValue::Fixed(c)) => c,
        // not declared, or declared `currentColor`: the inherited colour
        _ => parent.map(|x| x.color).unwrap_or(def.color),
    };
    let resolve = |declared: Option<ColorValue>, initial: Color| match declared {
        Some(ColorValue::Fixed(c)) => c,
        Some(ColorValue::Current) => color,
        None => initial,
    };
    // a border colour nobody declared is `currentColor`, its initial value
    let border_color = resolve(p.border_color, color);
    let background_color = resolve(p.background_color, def.background_color);
    let (background_image, background_gradient) = match p.background_image {
        Some(BgImage::Gradient {
            mut gradient,
            current_color_stops,
        }) => {
            for &i in &current_color_stops {
                if let Some(stop) = gradient.stops.get_mut(i) {
                    stop.color = color;
                }
            }
            (None, Some(gradient))
        }
        Some(BgImage::Url(url)) => (Some(url), None),
        Some(BgImage::None) | None => (None, None),
    };
    // one scrolling axis makes a `visible` one `auto`: it cannot stay open.
    // `clip` does not: it only cuts its own axis off.
    let (mut overflow_x, mut overflow_y) = (
        p.overflow_x.unwrap_or(def.overflow_x),
        p.overflow_y.unwrap_or(def.overflow_y),
    );
    let scrolls = |o: Overflow| o != Overflow::Visible && o != Overflow::Clip;
    if overflow_x == Overflow::Visible && scrolls(overflow_y) {
        overflow_x = Overflow::Auto;
    } else if overflow_y == Overflow::Visible && scrolls(overflow_x) {
        overflow_y = Overflow::Auto;
    }
    let position = p.position.unwrap_or(def.position);
    ComputedStyle {
        display: blockified(
            p.display.unwrap_or(def.display),
            position,
            p.float.unwrap_or(def.float),
        ),
        background_color,
        color,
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
        font_family_name: p
            .font_family_name
            .clone()
            .or_else(|| parent.and_then(|x| x.font_family_name.clone()))
            .or_else(|| def.font_family_name.clone()),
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
        border_color,
        border_style,
        width: p.width,
        max_width: p.max_width,
        min_width: p.min_width,
        height: p.height,
        min_height: p.min_height,
        max_height: p.max_height,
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
        flex_grow: p.flex_grow.unwrap_or(def.flex_grow),
        flex_shrink: p.flex_shrink.unwrap_or(def.flex_shrink),
        flex_basis: match p.flex_basis {
            Some(FlexBasis::Length(l)) => Some(l),
            _ => None,
        },
        align_items: p.align_items.unwrap_or(def.align_items),
        align_self: p.align_self,
        align_content: p.align_content.unwrap_or(def.align_content),
        flex_wrap: p.flex_wrap.unwrap_or(def.flex_wrap),
        border_collapse: p.border_collapse.unwrap_or(def.border_collapse),
        border_spacing: p.border_spacing.unwrap_or(def.border_spacing),
        float: p.float.unwrap_or(def.float),
        clear: p.clear.unwrap_or(def.clear),
        grid_template_columns: p.grid_template_columns.unwrap_or_default(),
        grid_template_rows: p.grid_template_rows.unwrap_or_default(),
        grid_auto_columns: p.grid_auto_columns.unwrap_or(def.grid_auto_columns),
        grid_auto_rows: p.grid_auto_rows.unwrap_or(def.grid_auto_rows),
        grid_auto_flow: p.grid_auto_flow.unwrap_or(def.grid_auto_flow),
        grid_column: (
            p.grid_column_start.unwrap_or(GridLine::Auto),
            p.grid_column_end.unwrap_or(GridLine::Auto),
        ),
        grid_row: (
            p.grid_row_start.unwrap_or(GridLine::Auto),
            p.grid_row_end.unwrap_or(GridLine::Auto),
        ),
        justify_items: p.justify_items.unwrap_or(def.justify_items),
        justify_self: p.justify_self,
        order: p.order.unwrap_or(def.order),
        gap: p.gap,
        border_radius: p.border_radius,
        background_image,
        background_gradient,
        // opacity is NOT inherited (spec)
        opacity: p.opacity.unwrap_or(1.0),
        position,
        offsets: p.offsets.unwrap_or(def.offsets),
        custom,
        calc: p.calc,
        box_sizing: p.box_sizing.unwrap_or(def.box_sizing),
        overflow_x,
        overflow_y,
        z_index: p.z_index.unwrap_or(def.z_index),
        visibility: p
            .visibility
            .or_else(|| parent.map(|x| x.visibility))
            .unwrap_or(def.visibility),
        vertical_align: p.vertical_align.unwrap_or(def.vertical_align),
        line_through: p
            .line_through
            .or_else(|| parent.map(|x| x.line_through))
            .unwrap_or(def.line_through),
        text_overflow: p.text_overflow.unwrap_or(def.text_overflow),
    }
}

/// The `display` of a box taken out of the flow — absolutely positioned,
/// fixed, or floating: it is block-level whatever it says. `inline` and
/// `inline-block` lay out as `block`, `inline-table` as `table`, and the
/// parts of a table as plain blocks.
fn blockified(display: Display, position: Position, float: Float) -> Display {
    let out_of_flow =
        matches!(position, Position::Absolute | Position::Fixed) || float != Float::None;
    match (display, out_of_flow) {
        (Display::Inline | Display::InlineBlock, true) => Display::Block,
        (Display::InlineTable, true) => Display::Table,
        (
            Display::TableRow | Display::TableRowGroup | Display::TableCell | Display::TableCaption,
            true,
        ) => Display::Block,
        _ => display,
    }
}

/// Apply one cascaded declaration, `v` being `name`'s value after `var()`
/// substitution. Returns whether it set `display`, which decides against the
/// `hidden` attribute.
fn apply(p: &mut Partial, name: &str, v: &Value, env: &Env<'_>) -> bool {
    // the CSS-wide keywords
    if let Value::Keyword(k) = v {
        if matches!(k.as_str(), "inherit" | "initial" | "unset") {
            let inherit = match k.as_str() {
                "inherit" => true,
                "unset" => is_inherited(name),
                _ => false,
            };
            let source = if inherit {
                env.parent.unwrap_or(&env.def)
            } else {
                &env.def
            };
            return reset(p, name, source) && name == "display";
        }
    }
    let parent_font = env.parent_font();
    let ctx = env.ctx;
    match name {
        "display" => {
            if let Some(d) = display_from(v) {
                p.display = Some(d);
                return true;
            }
        }
        "background-color" => {
            if let Some(c) = color_component(v) {
                p.background_color = Some(c);
            }
        }
        "color" => {
            if let Some(c) = color_component(v) {
                p.color = Some(c);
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
                // the first name in the list is what a web font is looked up by
                let first = k.split(',').next().unwrap_or("").trim();
                p.font_family_name = (!first.is_empty())
                    .then(|| Rc::from(first.trim_matches(|c| c == '"' || c == '\'')));
            }
        }
        "font" => apply_font_shorthand(p, v, parent_font, ctx),
        "text-align" => {
            if let Value::Keyword(k) = v {
                p.text_align = match k.as_str() {
                    "center" => Some(TextAlign::Center),
                    "right" => Some(TextAlign::Right),
                    "justify" => Some(TextAlign::Justify),
                    "left" | "start" => Some(TextAlign::Left),
                    _ => None,
                };
            }
        }
        "text-decoration" | "text-decoration-line" => match v {
            // `none` is its own value kind, not a keyword
            Value::None => {
                p.underline = Some(false);
                p.line_through = Some(false);
            }
            Value::Keyword(k) => {
                let k = k.as_str();
                let is_decoration =
                    k.contains("underline") || k.contains("line-through") || k.contains("overline");
                if is_decoration {
                    // the property names both lines; one it does not name is off
                    p.underline = Some(k.contains("underline"));
                    p.line_through = Some(k.contains("line-through"));
                }
            }
            _ => {}
        },
        // each shorthand only overwrites its slot when the whole value is valid
        "margin" => {
            if let Some(sides) = sides_from(v, margin_component) {
                for (side, size) in sides_of(sides) {
                    set_margin(p, side, size);
                }
            }
        }
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            if let Some(size) = margin_component(v) {
                set_margin(p, side_of(name), size);
            }
        }
        "padding" => {
            if let Some(sides) = sides_from(v, padding_component) {
                for (side, size) in sides_of(sides) {
                    set_padding(p, side, size);
                }
            }
        }
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
            if let Some(size) = padding_component(v) {
                set_padding(p, side_of(name), size);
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
        "width" | "height" | "max-width" | "min-width" | "max-height" | "min-height" => {
            if let (Some(slot), Some(size)) = (SizeSlot::of(name), box_size_value(v)) {
                set_box_size(p, slot, size);
            }
        }
        "top" | "right" | "bottom" | "left" => {
            if let Some(size) = size_value(v, true) {
                set_offset(p, side_of(name), size);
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
                p.white_space = white_space_from(k);
            }
        }
        "flex-direction" => {
            if let Value::Keyword(k) = v {
                p.flex_direction = match k.as_str() {
                    "row" => Some(FlexDirection::Row),
                    "row-reverse" => Some(FlexDirection::RowReverse),
                    "column" => Some(FlexDirection::Column),
                    "column-reverse" => Some(FlexDirection::ColumnReverse),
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
                    "space-around" => Some(JustifyContent::SpaceAround),
                    "space-evenly" => Some(JustifyContent::SpaceEvenly),
                    _ => None,
                };
            }
        }
        "flex-grow" => {
            if let Value::Number(n) = v {
                p.flex_grow = Some(n.max(0.0));
            }
        }
        "flex-shrink" => {
            if let Value::Number(n) = v {
                p.flex_shrink = Some(n.max(0.0));
            }
        }
        "flex-basis" => p.flex_basis = Some(flex_basis_from(v)),
        "flex" => apply_flex_shorthand(p, v),
        "align-items" => p.align_items = align_from(v),
        // `align-self: auto` (`None`) follows the container's `align-items`
        "align-self" => p.align_self = align_from(v),
        "align-content" => {
            if let Value::Keyword(k) = v {
                p.align_content = match k.as_str() {
                    "stretch" => Some(AlignContent::Stretch),
                    "flex-start" | "start" => Some(AlignContent::FlexStart),
                    "center" => Some(AlignContent::Center),
                    "flex-end" | "end" => Some(AlignContent::FlexEnd),
                    "space-between" => Some(AlignContent::SpaceBetween),
                    "space-around" => Some(AlignContent::SpaceAround),
                    "space-evenly" => Some(AlignContent::SpaceEvenly),
                    _ => None,
                };
            }
        }
        // one or two keywords: the first for `align-content`, the second for
        // `justify-content` and defaulting to the first
        "place-content" => {
            if let Some(parts) = components(v) {
                if parts.is_empty() || parts.len() > 2 {
                    return false;
                }
                apply(p, "align-content", &parts[0], env);
                let justify = parts.get(1).unwrap_or(&parts[0]);
                apply(p, "justify-content", justify, env);
            }
        }
        // `align-items` and `justify-items`; a flex container has no use for
        // the latter (its items are lined up by `justify-content`)
        // `align-items` and `justify-items`; a flex container has no use for
        // the latter (its items are lined up by `justify-content`)
        "place-items" => {
            if let Some(parts) = components(v) {
                if parts.is_empty() || parts.len() > 2 {
                    return false;
                }
                apply(p, "align-items", &parts[0], env);
                if let Some(justify) = parts.get(1) {
                    apply(p, "justify-items", justify, env);
                }
            }
        }
        // `align-self` and `justify-self`
        "place-self" => {
            if let Some(parts) = components(v) {
                if parts.is_empty() || parts.len() > 2 {
                    return false;
                }
                apply(p, "align-self", &parts[0], env);
                apply(p, "justify-self", parts.get(1).unwrap_or(&parts[0]), env);
            }
        }
        "flex-wrap" => {
            if let Value::Keyword(k) = v {
                p.flex_wrap = match k.as_str() {
                    "nowrap" => Some(FlexWrap::NoWrap),
                    "wrap" => Some(FlexWrap::Wrap),
                    "wrap-reverse" => Some(FlexWrap::WrapReverse),
                    _ => None,
                };
            }
        }
        "border-collapse" => {
            if let Value::Keyword(k) = v {
                p.border_collapse = match k.as_str() {
                    "separate" => Some(BorderCollapse::Separate),
                    "collapse" => Some(BorderCollapse::Collapse),
                    _ => None,
                };
            }
        }
        // one length for both axes, or across then down
        "border-spacing" => {
            if let Some(parts) = components(v) {
                let lengths: Vec<Option<Length>> = parts.iter().map(length_or_zero).collect();
                match lengths.as_slice() {
                    [Some(across)] => p.border_spacing = Some((*across, *across)),
                    [Some(across), Some(down)] => p.border_spacing = Some((*across, *down)),
                    _ => {}
                }
            }
        }
        // accepted; a `fixed` layout lays out like the automatic one
        "table-layout" => {}
        "float" => {
            p.float = match v {
                Value::None => Some(Float::None),
                Value::Keyword(k) => match k.as_str() {
                    "left" => Some(Float::Left),
                    "right" => Some(Float::Right),
                    "none" => Some(Float::None),
                    _ => None,
                },
                _ => None,
            };
        }
        "grid-template-columns" => {
            if let Some(t) = crate::grid::parse_template(v) {
                p.grid_template_columns = Some(t);
            }
        }
        "grid-template-rows" => {
            if let Some(t) = crate::grid::parse_template(v) {
                p.grid_template_rows = Some(t);
            }
        }
        "grid-auto-columns" => {
            if let Some(t) = crate::grid::parse_track(v) {
                p.grid_auto_columns = Some(t);
            }
        }
        "grid-auto-rows" => {
            if let Some(t) = crate::grid::parse_track(v) {
                p.grid_auto_rows = Some(t);
            }
        }
        "grid-auto-flow" => {
            if let Some(parts) = components(v) {
                let known = |part: &Value| matches!(part, Value::Keyword(k) if matches!(k.as_str(), "row" | "column" | "dense"));
                if parts.is_empty() || parts.len() > 2 || !parts.iter().all(known) {
                    return false;
                }
                let says = |word: &str| {
                    parts
                        .iter()
                        .any(|part| matches!(part, Value::Keyword(k) if k == word))
                };
                p.grid_auto_flow = Some(match (says("column"), says("dense")) {
                    (false, false) => crate::grid::GridAutoFlow::Row,
                    (true, false) => crate::grid::GridAutoFlow::Column,
                    (false, true) => crate::grid::GridAutoFlow::RowDense,
                    (true, true) => crate::grid::GridAutoFlow::ColumnDense,
                });
            }
        }
        "grid-column" => {
            if let Some((start, end)) = crate::grid::parse_placement(v) {
                p.grid_column_start = Some(start);
                p.grid_column_end = Some(end);
            }
        }
        "grid-row" => {
            if let Some((start, end)) = crate::grid::parse_placement(v) {
                p.grid_row_start = Some(start);
                p.grid_row_end = Some(end);
            }
        }
        "grid-column-start" => set_line(v, &mut p.grid_column_start),
        "grid-column-end" => set_line(v, &mut p.grid_column_end),
        "grid-row-start" => set_line(v, &mut p.grid_row_start),
        "grid-row-end" => set_line(v, &mut p.grid_row_end),
        "justify-items" => p.justify_items = crate::grid::parse_align(v),
        "justify-self" => p.justify_self = crate::grid::parse_align(v),
        "clear" => {
            if let Value::Keyword(k) = v {
                p.clear = match k.as_str() {
                    "none" => Some(Clear::None),
                    "left" => Some(Clear::Left),
                    "right" => Some(Clear::Right),
                    "both" => Some(Clear::Both),
                    _ => None,
                };
            }
        }
        "order" => {
            if let Value::Number(n) = v {
                p.order = Some(n.round() as i32);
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
            if let Some(image) = bg_image_component(v) {
                p.background_image = Some(image);
            }
        }
        "background" => apply_background_shorthand(p, v),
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
                    "sticky" => Some(Position::Sticky),
                    "static" => Some(Position::Static),
                    _ => None,
                };
            }
        }
        "box-sizing" => {
            if let Value::Keyword(k) = v {
                p.box_sizing = match k.as_str() {
                    "border-box" => Some(BoxSizing::BorderBox),
                    "content-box" | "padding-box" => Some(BoxSizing::ContentBox),
                    _ => None,
                };
            }
        }
        "visibility" => {
            if let Value::Keyword(k) = v {
                p.visibility = match k.as_str() {
                    "visible" => Some(Visibility::Visible),
                    "hidden" => Some(Visibility::Hidden),
                    "collapse" => Some(Visibility::Collapse),
                    _ => None,
                };
            }
        }
        "overflow" => {
            if let Some(o) = overflow_from(v) {
                p.overflow_x = Some(o);
                p.overflow_y = Some(o);
            }
        }
        "overflow-x" => p.overflow_x = overflow_from(v),
        "overflow-y" => p.overflow_y = overflow_from(v),
        "z-index" => p.z_index = z_index_from(v),
        "vertical-align" => p.vertical_align = vertical_align_from(v),
        "text-overflow" => {
            if let Value::Keyword(k) = v {
                p.text_overflow = if k.contains("ellipsis") {
                    Some(TextOverflow::Ellipsis)
                } else if k.contains("clip") {
                    Some(TextOverflow::Clip)
                } else {
                    None
                };
            }
        }
        _ => {}
    }
    false
}

/// The `background` shorthand: a colour and an image or a gradient, in any
/// order, among the parts this engine does not model (position, size, …). The
/// parts it leaves out are reset, as the shorthand does in a browser.
fn apply_background_shorthand(p: &mut Partial, v: &Value) {
    let mut color = None;
    let mut image = None;
    for part in components(v).into_iter().flatten() {
        if let Some(c) = color_component(&part) {
            color = Some(c);
        } else if let Some(i) = bg_image_component(&part) {
            image = Some(i);
        }
    }
    if color.is_some() || image.is_some() {
        p.background_color = Some(color.unwrap_or(ColorValue::Fixed(Color::TRANSPARENT)));
        p.background_image = Some(image.unwrap_or(BgImage::None));
    }
}

/// The `background-image` a value declares.
fn bg_image_component(v: &Value) -> Option<BgImage> {
    Some(match v {
        Value::None => BgImage::None,
        Value::Url(url) => BgImage::Url(url.clone()),
        // `parse_value` lower-cases keywords, so the function name is too
        Value::Keyword(k) => {
            let args = k.strip_prefix("linear-gradient(")?.strip_suffix(')')?;
            let (gradient, current_color_stops) = parse_linear_gradient_stops(args, Color::BLACK)?;
            BgImage::Gradient {
                gradient,
                current_color_stops,
            }
        }
        _ => return None,
    })
}

/// The `background-image` a computed style carries.
fn bg_image_of(s: &ComputedStyle) -> BgImage {
    if let Some(url) = &s.background_image {
        BgImage::Url(url.clone())
    } else if let Some(gradient) = &s.background_gradient {
        BgImage::Gradient {
            gradient: gradient.clone(),
            current_color_stops: Vec::new(),
        }
    } else {
        BgImage::None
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

/// Set every slot of `property` to the value it has in `source`: the parent's
/// style for `inherit`, the initial values for `initial`. False for a
/// property this engine does not compute.
fn reset(p: &mut Partial, property: &str, s: &ComputedStyle) -> bool {
    match property {
        "display" => p.display = Some(s.display),
        "color" => p.color = Some(ColorValue::Fixed(s.color)),
        "background-color" => p.background_color = Some(ColorValue::Fixed(s.background_color)),
        "background-image" => p.background_image = Some(bg_image_of(s)),
        "background" => {
            p.background_image = Some(bg_image_of(s));
            p.background_color = Some(ColorValue::Fixed(s.background_color));
        }
        "font" => {
            p.font_size = Some(s.font_size);
            p.font_weight = Some(s.font_weight);
            p.font_style = Some(s.font_style);
            p.font_family = Some(s.font_family);
            p.font_family_name = s.font_family_name.clone();
            p.line_height = Some(s.line_height.clone());
        }
        "font-size" => p.font_size = Some(s.font_size),
        "font-weight" => p.font_weight = Some(s.font_weight),
        "font-style" => p.font_style = Some(s.font_style),
        "font-family" => {
            p.font_family = Some(s.font_family);
            p.font_family_name = s.font_family_name.clone();
        }
        "text-align" => p.text_align = Some(s.text_align),
        "text-decoration" | "text-decoration-line" => {
            p.underline = Some(s.underline);
            p.line_through = Some(s.line_through);
        }
        "margin" => {
            for (side, size) in sides_of(s.used_margin()) {
                set_margin(p, side, Size::used(size));
            }
        }
        "margin-top" => set_margin(p, Side::Top, Size::used(s.used_margin().top)),
        "margin-right" => set_margin(p, Side::Right, Size::used(s.used_margin().right)),
        "margin-bottom" => set_margin(p, Side::Bottom, Size::used(s.used_margin().bottom)),
        "margin-left" => set_margin(p, Side::Left, Size::used(s.used_margin().left)),
        "padding" => {
            for (side, size) in sides_of(s.used_padding()) {
                set_padding(p, side, Size::used(Some(size)));
            }
        }
        "padding-top" => set_padding(p, Side::Top, Size::used(Some(s.used_padding().top))),
        "padding-right" => set_padding(p, Side::Right, Size::used(Some(s.used_padding().right))),
        "padding-bottom" => set_padding(p, Side::Bottom, Size::used(Some(s.used_padding().bottom))),
        "padding-left" => set_padding(p, Side::Left, Size::used(Some(s.used_padding().left))),
        "border" => {
            p.border_width = Some(s.border_width);
            p.border_style = Some(s.border_style);
            p.border_color = Some(ColorValue::Fixed(s.border_color));
        }
        "border-top" | "border-right" | "border-bottom" | "border-left" => {
            let side = side_of(property);
            set_border_width(p, side, side_value(&s.border_width, side));
            set_side(
                &mut p.border_style,
                BorderStyle::None,
                side,
                side_value(&s.border_style, side),
            );
            p.border_color = Some(ColorValue::Fixed(s.border_color));
        }
        "border-width" => p.border_width = Some(s.border_width),
        "border-top-width" | "border-right-width" | "border-bottom-width" | "border-left-width" => {
            let side = side_of(property);
            set_border_width(p, side, side_value(&s.border_width, side));
        }
        "border-style" => p.border_style = Some(s.border_style),
        "border-top-style" | "border-right-style" | "border-bottom-style" | "border-left-style" => {
            let side = side_of(property);
            set_side(
                &mut p.border_style,
                BorderStyle::None,
                side,
                side_value(&s.border_style, side),
            );
        }
        "border-color"
        | "border-top-color"
        | "border-right-color"
        | "border-bottom-color"
        | "border-left-color" => p.border_color = Some(ColorValue::Fixed(s.border_color)),
        "width" => set_box_size(p, SizeSlot::Width, Size::used(s.used_width())),
        "height" => set_box_size(p, SizeSlot::Height, Size::used(s.used_height())),
        "max-width" => set_box_size(p, SizeSlot::MaxWidth, Size::used(s.used_max_width())),
        "min-width" => set_box_size(p, SizeSlot::MinWidth, Size::used(s.used_min_width())),
        "max-height" => set_box_size(p, SizeSlot::MaxHeight, Size::used(s.used_max_height())),
        "min-height" => set_box_size(p, SizeSlot::MinHeight, Size::used(s.used_min_height())),
        "top" => set_offset(p, Side::Top, Size::used(s.used_offsets().top)),
        "right" => set_offset(p, Side::Right, Size::used(s.used_offsets().right)),
        "bottom" => set_offset(p, Side::Bottom, Size::used(s.used_offsets().bottom)),
        "left" => set_offset(p, Side::Left, Size::used(s.used_offsets().left)),
        "line-height" => p.line_height = Some(s.line_height.clone()),
        "text-transform" => p.text_transform = Some(s.text_transform),
        "white-space" => p.white_space = Some(s.white_space),
        "flex-direction" => p.flex_direction = Some(s.flex_direction),
        "justify-content" => p.justify_content = Some(s.justify_content),
        "flex-grow" => p.flex_grow = Some(s.flex_grow),
        "flex-shrink" => p.flex_shrink = Some(s.flex_shrink),
        "flex-basis" => p.flex_basis = Some(flex_basis_of(s)),
        "flex" => {
            p.flex_grow = Some(s.flex_grow);
            p.flex_shrink = Some(s.flex_shrink);
            p.flex_basis = Some(flex_basis_of(s));
        }
        "align-items" => p.align_items = Some(s.align_items),
        "align-self" => p.align_self = s.align_self,
        "align-content" => p.align_content = Some(s.align_content),
        "place-content" => {
            p.align_content = Some(s.align_content);
            p.justify_content = Some(s.justify_content);
        }
        "place-items" => p.align_items = Some(s.align_items),
        "flex-wrap" => p.flex_wrap = Some(s.flex_wrap),
        "border-collapse" => p.border_collapse = Some(s.border_collapse),
        "border-spacing" => p.border_spacing = Some(s.border_spacing),
        "table-layout" => {}
        "order" => p.order = Some(s.order),
        "gap" => p.gap = s.gap,
        "border-radius" => p.border_radius = s.border_radius,
        "opacity" => p.opacity = Some(s.opacity),
        "position" => p.position = Some(s.position),
        "box-sizing" => p.box_sizing = Some(s.box_sizing),
        "visibility" => p.visibility = Some(s.visibility),
        "overflow" => {
            p.overflow_x = Some(s.overflow_x);
            p.overflow_y = Some(s.overflow_y);
        }
        "overflow-x" => p.overflow_x = Some(s.overflow_x),
        "overflow-y" => p.overflow_y = Some(s.overflow_y),
        "z-index" => p.z_index = Some(s.z_index),
        "vertical-align" => p.vertical_align = Some(s.vertical_align),
        "float" => p.float = Some(s.float),
        "clear" => p.clear = Some(s.clear),
        "grid-template-columns" => p.grid_template_columns = Some(s.grid_template_columns.clone()),
        "grid-template-rows" => p.grid_template_rows = Some(s.grid_template_rows.clone()),
        "grid-auto-columns" => p.grid_auto_columns = Some(s.grid_auto_columns),
        "grid-auto-rows" => p.grid_auto_rows = Some(s.grid_auto_rows),
        "grid-auto-flow" => p.grid_auto_flow = Some(s.grid_auto_flow),
        "grid-column" => {
            p.grid_column_start = Some(s.grid_column.0);
            p.grid_column_end = Some(s.grid_column.1);
        }
        "grid-row" => {
            p.grid_row_start = Some(s.grid_row.0);
            p.grid_row_end = Some(s.grid_row.1);
        }
        "grid-column-start" => p.grid_column_start = Some(s.grid_column.0),
        "grid-column-end" => p.grid_column_end = Some(s.grid_column.1),
        "grid-row-start" => p.grid_row_start = Some(s.grid_row.0),
        "grid-row-end" => p.grid_row_end = Some(s.grid_row.1),
        "justify-items" => p.justify_items = Some(s.justify_items),
        "justify-self" => p.justify_self = s.justify_self,
        "text-overflow" => p.text_overflow = Some(s.text_overflow),
        _ => return false,
    }
    true
}

/// The `display` a value sets; unknown keywords degrade to block.
fn display_from(v: &Value) -> Option<Display> {
    Some(match v {
        Value::Keyword(k) => match k.as_str() {
            "block" => Display::Block,
            "inline" => Display::Inline,
            "inline-block" => Display::InlineBlock,
            "list-item" => Display::ListItem,
            "flex" => Display::Flex,
            "grid" | "inline-grid" => Display::Grid,
            "table" => Display::Table,
            "inline-table" => Display::InlineTable,
            "table-row" => Display::TableRow,
            "table-row-group" | "table-header-group" | "table-footer-group" => {
                Display::TableRowGroup
            }
            "table-cell" => Display::TableCell,
            "table-caption" => Display::TableCaption,
            "none" => Display::None,
            // grid and the rest degrade to block for now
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
        Value::Calc(c) => c.resolve_in(&ResolveCtx {
            parent_font,
            root_font: ctx.root_font,
            // a percentage of a font size is of the parent's font
            container_width: parent_font,
            viewport: (ctx.viewport_width, 0.0),
        }),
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
        Value::Calc(c) => c.single_term().map(LineHeight::Length),
        Value::Keyword(k) if k == "normal" => Some(LineHeight::Normal),
        _ => None,
    }
}

fn white_space_from(k: &str) -> Option<WhiteSpace> {
    Some(match k {
        "normal" => WhiteSpace::Normal,
        "pre" => WhiteSpace::Pre,
        "nowrap" => WhiteSpace::NoWrap,
        "pre-wrap" | "break-spaces" => WhiteSpace::PreWrap,
        "pre-line" => WhiteSpace::PreLine,
        _ => return None,
    })
}

fn overflow_from(v: &Value) -> Option<Overflow> {
    Some(match v {
        // `auto` is its own value kind, not a keyword
        Value::Auto => Overflow::Auto,
        Value::Keyword(k) => match k.as_str() {
            "visible" => Overflow::Visible,
            "hidden" => Overflow::Hidden,
            "auto" | "overlay" => Overflow::Auto,
            "scroll" => Overflow::Scroll,
            "clip" => Overflow::Clip,
            _ => return None,
        },
        _ => return None,
    })
}

fn z_index_from(v: &Value) -> Option<ZIndex> {
    match v {
        Value::Auto => Some(ZIndex::Auto),
        Value::Number(n) => Some(ZIndex::Integer(
            n.round().clamp(i32::MIN as f32, i32::MAX as f32) as i32,
        )),
        _ => None,
    }
}

fn vertical_align_from(v: &Value) -> Option<VerticalAlign> {
    use VerticalAlign::*;
    Some(match v {
        Value::Keyword(k) => match k.as_str() {
            "baseline" => Baseline,
            "sub" => Sub,
            "super" => Super,
            "top" => Top,
            "text-top" => TextTop,
            "middle" => Middle,
            "bottom" => Bottom,
            "text-bottom" => TextBottom,
            _ => return None,
        },
        other => Length(length_or_zero(other)?),
    })
}

/// `font: [style] [variant] [weight] size[/line-height] family`, e.g.
/// `font: italic small-caps bold 16px/2 cursive`. The parts it leaves out are
/// reset to their initial values, as the shorthand does in a browser. Values
/// this engine cannot model (system fonts) change nothing.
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
    // the shorthand names the family too
    p.font_family_name = (!family.is_empty()).then(|| Rc::from(unquote(&family)));
}

/// A declared `flex-basis`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FlexBasis {
    Auto,
    Length(Length),
}

fn flex_basis_of(s: &ComputedStyle) -> FlexBasis {
    s.flex_basis.map_or(FlexBasis::Auto, FlexBasis::Length)
}

/// `flex-basis`: a length, or `auto` (`content`, and anything else, size
/// the item from its content as well).
fn flex_basis_from(v: &Value) -> FlexBasis {
    match size_value(v, true) {
        Some(Size::Plain(l)) => FlexBasis::Length(l),
        // a sum of several terms is not modelled for a basis
        Some(Size::Calc(c)) => c.single_term().map_or(FlexBasis::Auto, FlexBasis::Length),
        Some(Size::Auto) | None => FlexBasis::Auto,
    }
}

/// The `flex` shorthand: a grow factor, a shrink factor and a basis, in that
/// order, any of them left out. Left out they are `1`, `1` and `0` — except
/// for `auto` (`1 1 auto`) and `none` (`0 0 auto`).
fn apply_flex_shorthand(p: &mut Partial, v: &Value) {
    let Some(parts) = components(v) else {
        return;
    };
    let (mut grow, mut shrink, mut basis): (Option<f32>, Option<f32>, Option<FlexBasis>) =
        (None, None, None);
    for part in &parts {
        match part {
            Value::Number(n) if *n >= 0.0 && grow.is_none() => grow = Some(*n),
            Value::Number(n) if *n >= 0.0 && shrink.is_none() => shrink = Some(*n),
            // the unitless zero is the one number a basis can be
            Value::Number(z) if *z == 0.0 && basis.is_none() => {
                basis = Some(FlexBasis::Length(zero_px()))
            }
            Value::None if parts.len() == 1 => {
                grow = Some(0.0);
                shrink = Some(0.0);
                basis = Some(FlexBasis::Auto);
            }
            Value::Auto | Value::Keyword(_) | Value::Length(_) | Value::Calc(_)
                if basis.is_none() =>
            {
                basis = Some(flex_basis_from(part))
            }
            _ => return,
        }
    }
    p.flex_grow = Some(grow.unwrap_or(1.0));
    p.flex_shrink = Some(shrink.unwrap_or(1.0));
    p.flex_basis = Some(basis.unwrap_or(FlexBasis::Length(zero_px())));
}

/// `align-items` and `align-self`; `None` for `auto` and anything unknown.
/// `grid-column-start` and friends: one line, when it is one.
fn set_line(v: &Value, slot: &mut Option<GridLine>) {
    if let Some((start, _)) = crate::grid::parse_placement(v) {
        *slot = Some(start);
    }
}

pub(crate) fn align_from(v: &Value) -> Option<AlignItems> {
    if let Value::Keyword(k) = v {
        match k.as_str() {
            "stretch" => return Some(AlignItems::Stretch),
            "flex-start" | "start" => return Some(AlignItems::FlexStart),
            "center" => return Some(AlignItems::Center),
            "flex-end" | "end" => return Some(AlignItems::FlexEnd),
            "baseline" => return Some(AlignItems::Baseline),
            _ => {}
        }
    }
    None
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

/// The `side` of a `Sides` value.
fn side_value<T: Copy>(sides: &Sides<T>, side: Side) -> T {
    match side {
        Side::Top => sides.top,
        Side::Right => sides.right,
        Side::Bottom => sides.bottom,
        Side::Left => sides.left,
    }
}

/// The four sides of a `Sides` value, clockwise.
fn sides_of<T>(sides: Sides<T>) -> [(Side, T); 4] {
    [
        (Side::Top, sides.top),
        (Side::Right, sides.right),
        (Side::Bottom, sides.bottom),
        (Side::Left, sides.left),
    ]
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

/// What a length-valued property was declared as.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Size {
    /// `auto` (`none`, for the `max-*` properties).
    Auto,
    Plain(Length),
    /// A `calc()` sum of more than one term.
    Calc(CalcLength),
}

impl Size {
    /// The `Size` of a used value, which is `auto` or a length.
    fn used(value: Option<CalcLength>) -> Self {
        match value {
            None => Size::Auto,
            Some(c) => c.single_term().map_or(Size::Calc(c), Size::Plain),
        }
    }
}

/// A declared value for a length-valued property; `auto` is one when `auto` is
/// set.
fn size_value(v: &Value, auto: bool) -> Option<Size> {
    Some(match v {
        Value::Auto if auto => Size::Auto,
        Value::Length(l) => Size::Plain(*l),
        Value::Number(n) if *n == 0.0 => Size::Plain(zero_px()),
        // a one-term `calc()` is that term
        Value::Calc(c) => match c.single_term() {
            Some(l) => Size::Plain(l),
            None => Size::Calc(*c),
        },
        _ => return None,
    })
}

/// `size_value` for `width`, `height` and the `min-*`/`max-*` properties,
/// where `none` means `auto`.
fn box_size_value(v: &Value) -> Option<Size> {
    if matches!(v, Value::None) {
        Some(Size::Auto)
    } else {
        size_value(v, true)
    }
}

/// A length, or the unitless `0` (the only unitless length CSS allows). A
/// `calc()` counts when it is one term.
fn length_or_zero(v: &Value) -> Option<Length> {
    match v {
        Value::Length(l) => Some(*l),
        Value::Number(n) if *n == 0.0 => Some(zero_px()),
        Value::Calc(c) => c.single_term(),
        _ => None,
    }
}

/// One margin component; `None` when the value is not a valid margin.
fn margin_component(v: &Value) -> Option<Size> {
    size_value(v, true)
}

/// One padding component; `auto` is not a padding.
fn padding_component(v: &Value) -> Option<Size> {
    size_value(v, false)
}

/// The six sizing properties.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SizeSlot {
    Width,
    Height,
    MaxWidth,
    MinWidth,
    MaxHeight,
    MinHeight,
}

impl SizeSlot {
    fn of(property: &str) -> Option<Self> {
        Some(match property {
            "width" => SizeSlot::Width,
            "height" => SizeSlot::Height,
            "max-width" => SizeSlot::MaxWidth,
            "min-width" => SizeSlot::MinWidth,
            "max-height" => SizeSlot::MaxHeight,
            "min-height" => SizeSlot::MinHeight,
            _ => return None,
        })
    }

    /// The property's two slots: its plain field and its `calc()` shadow.
    fn slots(self, p: &mut Partial) -> (&mut Option<Length>, &mut Option<CalcLength>) {
        match self {
            SizeSlot::Width => (&mut p.width, &mut p.calc.width),
            SizeSlot::Height => (&mut p.height, &mut p.calc.height),
            SizeSlot::MaxWidth => (&mut p.max_width, &mut p.calc.max_width),
            SizeSlot::MinWidth => (&mut p.min_width, &mut p.calc.min_width),
            SizeSlot::MaxHeight => (&mut p.max_height, &mut p.calc.max_height),
            SizeSlot::MinHeight => (&mut p.min_height, &mut p.calc.min_height),
        }
    }
}

/// Store a declared width or height: in its plain slot, or in the shadow when
/// it is a multi-term `calc()` (the plain slot is then `auto`).
fn set_box_size(p: &mut Partial, slot: SizeSlot, size: Size) {
    let (plain, calc) = slot.slots(p);
    *calc = None;
    *plain = match size {
        Size::Plain(l) => Some(l),
        Size::Auto | Size::Calc(_) => None,
    };
    if let Size::Calc(c) = size {
        *calc = Some(c);
    }
}

/// Store a declared margin side.
fn set_margin(p: &mut Partial, side: Side, size: Size) {
    // a `calc()` side keeps its value in the shadow; it is a length, not `auto`
    set_side(
        &mut p.margin,
        Some(zero_px()),
        side,
        match size {
            Size::Auto => None,
            Size::Plain(l) => Some(l),
            Size::Calc(_) => Some(zero_px()),
        },
    );
    *side_slot(&mut p.calc.margin, side) = match size {
        Size::Calc(c) => Some(c),
        _ => None,
    };
}

/// Store a declared padding side.
fn set_padding(p: &mut Partial, side: Side, size: Size) {
    set_side(
        &mut p.padding,
        zero_px(),
        side,
        match size {
            Size::Plain(l) => l,
            // a `calc()` side keeps its value in the shadow
            Size::Calc(_) | Size::Auto => zero_px(),
        },
    );
    *side_slot(&mut p.calc.padding, side) = match size {
        Size::Calc(c) => Some(c),
        _ => None,
    };
}

/// Store a declared offset (`top`, `right`, `bottom`, `left`).
fn set_offset(p: &mut Partial, side: Side, size: Size) {
    set_side(
        &mut p.offsets,
        None,
        side,
        match size {
            Size::Plain(l) => Some(l),
            Size::Auto | Size::Calc(_) => None,
        },
    );
    *side_slot(&mut p.calc.offsets, side) = match size {
        Size::Calc(c) => Some(c),
        _ => None,
    };
}

/// One component of a `border` shorthand: `<line-width> || <line-style> || <color>`.
enum BorderPiece {
    Width(Length),
    Style(BorderStyle),
    Color(ColorValue),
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

fn color_component(v: &Value) -> Option<ColorValue> {
    match v {
        Value::Color(c) => Some(ColorValue::Fixed(*c)),
        // `parse_value` lower-cases keywords
        Value::Keyword(k) if k == "currentcolor" => Some(ColorValue::Current),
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
fn border_shorthand(v: &Value) -> Option<(Length, BorderStyle, Option<ColorValue>)> {
    let (mut width, mut style, mut color) = (None, None, None);
    for part in components(v)? {
        let piece = match &part {
            Value::None => BorderPiece::Style(BorderStyle::None),
            Value::Color(c) => BorderPiece::Color(ColorValue::Fixed(*c)),
            Value::Keyword(k) => match BorderStyle::from_keyword(k) {
                Some(s) => BorderPiece::Style(s),
                None if k == "currentcolor" => BorderPiece::Color(ColorValue::Current),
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
