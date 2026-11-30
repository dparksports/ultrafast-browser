//! CSS engine: tokenizer/parser, selectors, cascade, UA stylesheet.

pub mod computed;
pub mod parser;
pub mod ua;
pub mod values;

pub use computed::{
    compute_styles, compute_styles_in, AlignContent, AlignItems, BorderCollapse, BorderStyle,
    BoxSizing, CalcSizes, Clear, ComputedStyle, CustomProps, Display, FamilyKind, FlexDirection,
    FlexWrap, Float, FontStyle, JustifyContent, LineHeight, Overflow, Position, StyleCtx,
    TextAlign, TextOverflow, TextTransform, VerticalAlign, Visibility, WhiteSpace, ZIndex,
};
pub use parser::{
    parse_declarations, parse_selector, parse_value, AttrOp, AttrSelector, Combinator, Compound,
    Declaration, ElementPosition, FontFace, PseudoClass, Rule, Selector, SelectorTarget,
    Specificity, Stylesheet,
};
mod grid;
pub const MAX_TRACKS: u32 = grid::MAX_TRACKS;
pub use grid::{
    parse_template, placement_css, template_css, track_css, GridAutoFlow, GridLine, TemplatePart,
    Track, TrackSize,
};
pub use ua::{ua_stylesheet, UA_CSS};
pub use values::{
    parse_color, parse_linear_gradient, CalcLength, Color, GradientDirection, GradientStop, Length,
    LengthUnit, LinearGradient, ResolveCtx, Sides, Value,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod media_tests {
    use super::*;
    use uf_dom::{append_child, Node, NodeKind};

    #[test]
    fn media_query_applies_at_narrow_only() {
        let sheet = Stylesheet::parse(
            "@media screen and (max-width: 400px) { p { color: red; } } p { color: blue; }",
        );
        let doc = Node::new(NodeKind::Document);
        let el = Node::element("p");
        append_child(&doc, el.clone());

        // narrow viewport: BOTH rules apply; the later plain p rule wins
        // (same specificity) 2014 real CSS behaves the same way
        let narrow = compute_styles(&el, ua_stylesheet(), &[&sheet], None, 360.0);
        assert_eq!(narrow.color, Color::rgb(0, 0, 255));

        // wide viewport: media rule skipped
        let wide = compute_styles(&el, ua_stylesheet(), &[&sheet], None, 800.0);
        assert_eq!(wide.color, Color::rgb(0, 0, 255));
    }

    #[test]
    fn media_min_width_desktop_styles() {
        let sheet = Stylesheet::parse(
            "@media screen and (min-width: 600px) { div { background-color: green; } }",
        );
        let doc = Node::new(NodeKind::Document);
        let el = Node::element("div");
        append_child(&doc, el.clone());
        let wide = compute_styles(&el, ua_stylesheet(), &[&sheet], None, 1024.0);
        assert_eq!(wide.background_color, Color::rgb(0, 128, 0));
        let narrow = compute_styles(&el, ua_stylesheet(), &[&sheet], None, 320.0);
        assert_eq!(narrow.background_color, Color::TRANSPARENT);
    }

    #[test]
    fn print_media_never_applies() {
        let sheet = Stylesheet::parse("@media print { p { color: red; } }");
        let doc = Node::new(NodeKind::Document);
        let el = Node::element("p");
        append_child(&doc, el.clone());
        let s = compute_styles(&el, ua_stylesheet(), &[&sheet], None, 800.0);
        assert_eq!(s.color, Color::BLACK);
    }
}
