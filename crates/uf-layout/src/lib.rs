//! Layout: style -> boxes -> geometry.

#[cfg(test)]
mod smoke {
    #[test]
    fn uses_deps() {
        let el = uf_dom::Node::element("p");
        assert_eq!(uf_dom::tag_name(&el), "p");
        let _ua = uf_css::ua_stylesheet();
        let _metrics = uf_text::default_metrics();
    }
}
