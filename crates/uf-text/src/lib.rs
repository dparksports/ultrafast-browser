//! Text shaping via cosmic-text.

/// Default text metrics (real shaping system lands with the text crate).
pub fn default_metrics() -> cosmic_text::Metrics {
    cosmic_text::Metrics::new(16.0, 20.0)
}

#[cfg(test)]
mod smoke {
    #[test]
    fn metrics_construct() {
        let m = super::default_metrics();
        assert_eq!(m.font_size, 16.0);
    }
}
