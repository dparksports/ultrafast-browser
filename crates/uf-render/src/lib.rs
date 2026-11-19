//! CPU rasterizer: layout tree -> pixels.

#[allow(dead_code)]
fn pixmap_smoke() -> tiny_skia::Pixmap {
    tiny_skia::Pixmap::new(1, 1).expect("1x1 pixmap")
}

#[cfg(test)]
mod smoke {
    #[test]
    fn pixmap_construct() {
        let pm = super::pixmap_smoke();
        assert_eq!(pm.width(), 1);
        let _f = image::ImageFormat::Png;
    }
}
