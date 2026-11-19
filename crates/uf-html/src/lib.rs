//! HTML5 tokenizer + tree builder (simplified spec algorithm).

#[cfg(test)]
mod smoke {
    #[test]
    fn uses_dom() {
        let el = uf_dom::Node::element("html");
        assert_eq!(uf_dom::tag_name(&el), "html");
    }
}
