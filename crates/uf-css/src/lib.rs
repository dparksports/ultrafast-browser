//! CSS engine: tokenizer/parser, selectors, cascade, UA stylesheet.

pub mod computed;
pub mod parser;
pub mod ua;
pub mod values;

pub use computed::{
    compute_styles, ComputedStyle, Display, FamilyKind, FlexDirection, FontStyle, JustifyContent,
    LineHeight, Position, TextAlign, TextTransform, WhiteSpace,
};
pub use parser::{
    parse_declarations, parse_selector, parse_value, Combinator, Compound, Declaration, Rule,
    Selector, Specificity, Stylesheet,
};
pub use ua::{ua_stylesheet, UA_CSS};
pub use values::{parse_color, Color, Length, LengthUnit, ResolveCtx, Sides, Value};

#[cfg(test)]
mod tests;
