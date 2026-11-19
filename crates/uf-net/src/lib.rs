//! Networking: http(s) via reqwest, file://, charset detection.

#[allow(dead_code)]
fn url_smoke() -> Result<url::Url, url::ParseError> {
    url::Url::parse("https://example.com/")
}

#[cfg(test)]
mod smoke {
    #[test]
    fn url_parse() {
        assert!(super::url_smoke().is_ok());
        let _t = std::marker::PhantomData::<reqwest::Client>;
    }
}
