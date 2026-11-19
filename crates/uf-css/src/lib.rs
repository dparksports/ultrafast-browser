//! CSS tokenizer, parser, selectors, cascade.

/// Placeholder UA stylesheet (real sheet lands with the cascade engine).
pub fn default_stylesheet_text() -> &'static str {
    ""
}

#[cfg(test)]
mod smoke {
    #[test]
    fn uses_dom() {
        let el = uf_dom::Node::element("div");
        assert_eq!(uf_dom::tag_name(&el), "div");
    }
}
