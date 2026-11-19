//! CPU rasterizer: layout tree -> RGBA pixels.
//!
//! Backgrounds + borders as solid fills, glyph bitmaps alpha-blended,
//! images scaled and blitted, links underlined. Viewport clipping via
//! scroll offset + bounds checks.

use std::collections::HashMap;

use tiny_skia::Pixmap;
use uf_layout::{LayoutBox, LayoutResult, LineBox, Run};
use uf_text::{FamilyKind, FontSpec, TextSystem};

/// Decoded images by src. Values are straight-alpha RGBA8 buffers.
pub struct ImageStore {
    pub images: HashMap<String, DecodedImage>,
}

pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl ImageStore {
    pub fn new() -> Self {
        ImageStore {
            images: HashMap::new(),
        }
    }

    /// Decode PNG/JPEG/GIF/WebP/BMP bytes.
    pub fn insert_bytes(&mut self, src: &str, bytes: &[u8]) -> bool {
        if let Ok(img) = image::load_from_memory(bytes) {
            let rgba = img.to_rgba8();
            self.images.insert(
                src.to_string(),
                DecodedImage {
                    width: rgba.width(),
                    height: rgba.height(),
                    rgba: rgba.into_raw(),
                },
            );
            true
        } else {
            false
        }
    }

    /// Intrinsic dimensions for layout (0,0 when unknown).
    pub fn dims(&self, src: &str) -> (u32, u32) {
        self.images
            .get(src)
            .map(|i| (i.width, i.height))
            .unwrap_or((0, 0))
    }

    pub fn dims_map(&self) -> HashMap<String, (u32, u32)> {
        self.images
            .iter()
            .map(|(k, v)| (k.clone(), (v.width, v.height)))
            .collect()
    }
}

impl Default for ImageStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Paint the whole document into `pixmap` (viewport-sized), translated by
/// `scroll_y`, with the given background color.
pub fn paint(
    result: &LayoutResult,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    background: uf_css::Color,
    images: &ImageStore,
    text: &mut TextSystem,
) {
    // document background
    pixmap.fill(tiny_skia::Color::from_rgba8(
        background.r,
        background.g,
        background.b,
        background.a,
    ));
    let Some(root) = &result.root else {
        return;
    };
    paint_box(root, pixmap, scroll_y, images, text);
}

fn visible(y: f32, h: f32, view_h: f32) -> bool {
    let top = y;
    let bottom = y + h;
    bottom >= -1.0 && top <= view_h + 1.0
}

fn paint_box(
    b: &LayoutBox,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    images: &ImageStore,
    text: &mut TextSystem,
) {
    let view_h = pixmap.height() as f32;

    // border box background
    let bb = b.border_box();
    let bb_y = bb.y - scroll_y;
    let bg = b.style.background_color;
    if bg.a > 0 && visible(bb_y, bb.h, view_h) {
        fill_rect(pixmap, bb.x, bb_y, bb.w, bb.h, bg);
    }
    // borders
    let border = b.style.border_color;
    if b.style.border_visible() && visible(bb_y, bb.h, view_h) {
        let bt = b.border.top;
        let br = b.border.right;
        let bbm = b.border.bottom;
        let bl = b.border.left;
        if bt > 0.0 {
            fill_rect(pixmap, bb.x, bb_y, bb.w, bt, border);
        }
        if br > 0.0 {
            fill_rect(pixmap, bb.x + bb.w - br, bb_y, br, bb.h, border);
        }
        if bbm > 0.0 {
            fill_rect(pixmap, bb.x, bb_y + bb.h - bbm, bb.w, bbm, border);
        }
        if bl > 0.0 {
            fill_rect(pixmap, bb.x, bb_y, bl, bb.h, border);
        }
    }

    // list marker
    if let Some(m) = &b.marker {
        let spec = FontSpec {
            size_px: b.style.font_size,
            weight: b.style.font_weight,
            italic: false,
            family: FamilyKind::Sans,
        };
        let shaped = text.shape_word(m, &spec);
        let space = text.space_width(&spec);
        let mx = b.rect.x - space - shaped.width;
        let first_line_y = b
            .all_lines
            .first()
            .map(|l| l.y)
            .unwrap_or(b.rect.y + (b.style.font_size * 0.25));
        let baseline = b
            .all_lines
            .first()
            .map(|l| l.y + l.baseline)
            .unwrap_or(first_line_y + shaped.baseline_y);
        let y0 = baseline - shaped.baseline_y - scroll_y;
        if visible(y0, shaped.line_height, view_h) {
            for patch in &shaped.patches {
                blend_patch(pixmap, mx, y0, patch, b.style.color);
            }
        }
    }

    // lines
    for line in &b.all_lines {
        paint_line(line, b, pixmap, scroll_y, images);
    }

    for child in &b.children {
        paint_box(child, pixmap, scroll_y, images, text);
    }
}

fn paint_line(
    line: &LineBox,
    b: &LayoutBox,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    images: &ImageStore,
) {
    let view_h = pixmap.height() as f32;
    let line_y = line.y - scroll_y;
    if !visible(line_y, line.height, view_h) {
        return;
    }
    for run in &line.runs {
        match &run.run {
            Run::Text {
                shaped,
                color,
                underline,
                ..
            } => {
                // align run baseline to line baseline
                let run_top = line_y + line.baseline - shaped.baseline_y;
                for patch in &shaped.patches {
                    // blend_patch adds patch.x/y internally
                    blend_patch(pixmap, run.x, run_top, patch, *color);
                }
                if *underline {
                    let uy = line_y + line.baseline + 1.5;
                    fill_rect(pixmap, run.x, uy, run.width, 1.2, *color);
                }
            }
            Run::Image { src, w, h, .. } => {
                if *w <= 0.0 || *h <= 0.0 {
                    continue;
                }
                let y = line_y + line.baseline - h.max(0.0);
                if let Some(img) = images.images.get(src) {
                    blit_scaled(pixmap, run.x, y, *w, *h, img);
                } else {
                    // placeholder box
                    fill_rect(
                        pixmap,
                        run.x,
                        y,
                        *w,
                        *h,
                        uf_css::Color::rgba(192, 192, 210, 255),
                    );
                }
            }
        }
    }
    let _ = b;
}

// ---------------------------------------------------------------- primitives

/// Solid fill, straight alpha, clipped to pixmap.
pub fn fill_rect(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: uf_css::Color) {
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let x0 = x.floor().max(0.0) as i32;
    let y0 = y.floor().max(0.0) as i32;
    let x1 = (x + w).ceil().min(pw as f32) as i32;
    let y1 = (y + h).ceil().min(ph as f32) as i32;
    if x1 <= x0 || y1 <= y0 || x0 >= pw || y0 >= ph {
        return;
    }
    let data = pixmap.data_mut();
    let sa = color.a as u32;
    for py in y0..y1 {
        let row = (py * pw) as usize;
        for px in x0..x1 {
            let idx = (row + px as usize) * 4;
            let da = data[idx + 3] as u32;
            let inv = 255 - sa;
            for (c, sv) in [color.r, color.g, color.b].iter().enumerate() {
                let src_p = (*sv as u32 * sa + 127) / 255;
                let dst_p = data[idx + c] as u32;
                data[idx + c] = (src_p + dst_p * inv / 255).min(255) as u8;
            }
            data[idx + 3] = (sa + da * inv / 255).min(255) as u8;
        }
    }
}

/// Alpha-blend one glyph patch at absolute position.
pub fn blend_patch(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    patch: &uf_text::GlyphPatch,
    color: uf_css::Color,
) {
    let px = x as i32 + patch.x;
    let py = y as i32 + patch.y;
    if px + (patch.w as i32) < 0 || py + (patch.h as i32) < 0 {
        return;
    }
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    if px >= pw || py >= ph {
        return;
    }
    let data = pixmap.data_mut();
    for row in 0..patch.h as i32 {
        let dy = py + row;
        if dy < 0 || dy >= ph {
            continue;
        }
        for col in 0..patch.w as i32 {
            let dx = px + col;
            if dx < 0 || dx >= pw {
                continue;
            }
            // glyph coverage from patch color's alpha (white mask * tint)
            let cov = patch.color[3] as u32;
            if cov == 0 {
                continue;
            }
            let idx = ((dy * pw + dx) * 4) as usize;
            // tint: glyph color = requested color at coverage
            let sa = (cov * color.a as u32) / 255;
            let inv = 255 - sa;
            for (c, sv) in [color.r, color.g, color.b].iter().enumerate() {
                let src_p = (*sv as u32 * sa + 127) / 255;
                let dst_p = data[idx + c] as u32;
                data[idx + c] = (src_p + dst_p * inv / 255).min(255) as u8;
            }
            let da = data[idx + 3] as u32;
            data[idx + 3] = (sa + da * inv / 255).min(255) as u8;
        }
    }
}

/// Scale (triangle filter is overkill at paint time — nearest is fine for v1)
/// and blit a decoded image into the target rect.
fn blit_scaled(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, img: &DecodedImage) {
    if w <= 0.0 || h <= 0.0 || img.rgba.is_empty() {
        return;
    }
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    for row in 0..h as i32 {
        let dy = y0 + row;
        if dy < 0 || dy >= ph {
            continue;
        }
        let sy = ((row as f32 / h) * img.height as f32) as u32 % img.height.max(1);
        for col in 0..w as i32 {
            let dx = x0 + col;
            if dx < 0 || dx >= pw {
                continue;
            }
            let sx = ((col as f32 / w) * img.width as f32) as u32 % img.width.max(1);
            let sidx = ((sy * img.width + sx) * 4) as usize;
            if sidx + 3 >= img.rgba.len() {
                continue;
            }
            let [r, g, b, a] = [
                img.rgba[sidx],
                img.rgba[sidx + 1],
                img.rgba[sidx + 2],
                img.rgba[sidx + 3],
            ];
            let sa = a as u32;
            let inv = 255 - sa;
            let didx = ((dy * pw + dx) * 4) as usize;
            let data = pixmap.data_mut();
            for (c, sv) in [r, g, b].iter().enumerate() {
                let src_p = (*sv as u32 * sa + 127) / 255;
                let dst_p = data[didx + c] as u32;
                data[didx + c] = (src_p + dst_p * inv / 255).min(255) as u8;
            }
            let da = data[didx + 3] as u32;
            data[didx + 3] = (sa + da * inv / 255).min(255) as u8;
        }
    }
}

/// Content height for scroll clamping convenience.
pub fn clamp_scroll(scroll: f32, content_height: f32, viewport_h: f32) -> f32 {
    scroll.clamp(0.0, (content_height - viewport_h).max(0.0))
}

/// Hit-test helper: link under a point (viewport coords, scroll applied).
pub fn hit_link(
    links: &[uf_layout::LinkRect],
    x: f32,
    y: f32,
    scroll_y: f32,
) -> Option<&uf_layout::LinkRect> {
    let vy = y + scroll_y;
    links.iter().find(|l| {
        x >= l.rect.x && x <= l.rect.x + l.rect.w && vy >= l.rect.y && vy <= l.rect.y + l.rect.h
    })
}

pub use uf_layout::Rect as PaintRect;

/// Copy `src` onto `dst` at (x, y), clipped. Both are premultiplied RGBA8.
pub fn blit_pixmap(dst: &mut Pixmap, src: &Pixmap, x: i32, y: i32) {
    let (dw, dh) = (dst.width() as i32, dst.height() as i32);
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let sdata = src.data();
    let ddata = dst.data_mut();
    for row in 0..sh {
        let dy = y + row;
        if dy < 0 || dy >= dh {
            continue;
        }
        for col in 0..sw {
            let dx = x + col;
            if dx < 0 || dx >= dw {
                continue;
            }
            let sidx = ((row * sw + col) * 4) as usize;
            let didx = ((dy * dw + dx) * 4) as usize;
            // opaque copy (page renders with its own solid background)
            ddata[didx..didx + 4].copy_from_slice(&sdata[sidx..sidx + 4]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uf_css::Color;
    use uf_dom::{append_child, append_text, Node, NodeKind};
    use uf_layout::Rect;

    fn sample_page() -> LayoutResult {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        let p = Node::element("p");
        append_text(&p, "hello render");
        append_child(&body, p);
        let mut text = TextSystem::new();
        uf_layout::layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new())
    }

    #[test]
    fn paints_text_pixels() {
        let result = sample_page();
        let mut pixmap = Pixmap::new(400, 300).expect("pixmap");
        let mut text = TextSystem::new();
        let images = ImageStore::new();
        paint(&result, &mut pixmap, 0.0, Color::WHITE, &images, &mut text);
        // count non-white pixels (text should be black on white)
        let data = pixmap.data();
        let non_white = data
            .chunks(4)
            .filter(|px| !(px[0] == 255 && px[1] == 255 && px[2] == 255))
            .count();
        assert!(
            non_white > 100,
            "expected painted text, got {non_white} dark pixels"
        );
    }

    #[test]
    fn fill_rect_clips_and_blends() {
        let mut pixmap = Pixmap::new(10, 10).expect("pixmap");
        pixmap.fill(tiny_skia::Color::from_rgba8(255, 255, 255, 255));
        // partially offscreen
        fill_rect(&mut pixmap, -5.0, -5.0, 15.0, 10.0, Color::rgb(255, 0, 0));
        let data = pixmap.data();
        assert_eq!(data[0], 255); // red
        assert_eq!(data[3], 255);
        // semi-transparent over red
        fill_rect(
            &mut pixmap,
            0.0,
            0.0,
            10.0,
            5.0,
            Color::rgba(0, 0, 255, 128),
        );
        let data = pixmap.data();
        let blue = data[2];
        assert!(blue > 100 && blue < 130, "blend result {blue}");
    }

    #[test]
    fn scroll_clamps() {
        assert_eq!(clamp_scroll(-10.0, 100.0, 300.0), 0.0);
        assert_eq!(clamp_scroll(999.0, 100.0, 300.0), 0.0);
        assert_eq!(clamp_scroll(50.0, 400.0, 300.0), 50.0);
        assert_eq!(clamp_scroll(500.0, 400.0, 300.0), 100.0);
    }

    #[test]
    fn hit_test_links() {
        let links = vec![uf_layout::LinkRect {
            rect: Rect {
                x: 10.0,
                y: 100.0,
                w: 50.0,
                h: 20.0,
            },
            node_id: 1,
            href: "https://x".into(),
        }];
        let hit = hit_link(&links, 20.0, 15.0, 100.0); // scrolled 100 => doc y 115
        assert!(hit.is_some());
        assert!(hit_link(&links, 20.0, 15.0, 0.0).is_none());
    }

    #[test]
    fn image_decode_and_store() {
        // 2x2 red PNG
        let png: Vec<u8> = {
            let mut pm = Pixmap::new(2, 2).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
            pm.encode_png().unwrap()
        };
        let mut store = ImageStore::new();
        assert!(store.insert_bytes("test.png", &png));
        assert_eq!(store.dims("test.png"), (2, 2));
        assert_eq!(store.dims("missing.png"), (0, 0));
    }
}
