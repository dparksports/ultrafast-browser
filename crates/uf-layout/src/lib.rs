//! Layout: style -> boxes -> geometry.

#[cfg(test)]
mod smoke {
    #[test]
    fn uses_deps() {
        let el = uf_dom::Node::element("p");
        assert_eq!(uf_dom::tag_name(&el), "p");
        let _sheet = uf_css::default_stylesheet_text();
        let _metrics = uf_text::default_metrics();
    }
}
