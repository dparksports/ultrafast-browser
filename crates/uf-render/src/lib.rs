//! CPU rasterizer: layout tree -> RGBA pixels.
//!
//! Backgrounds + borders as solid fills, glyph bitmaps alpha-blended,
//! images scaled and blitted, links underlined. Viewport clipping via
//! scroll offset + bounds checks.

use std::collections::HashMap;

use tiny_skia::Pixmap;
use uf_layout::{LayoutBox, LayoutResult, LineBox, Rect, Run};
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
    let mut painter = Painter {
        scale: result.scale,
        images,
        text,
    };
    paint_box(&mut painter, root, pixmap, scroll_y);
    // position:fixed boxes are viewport-anchored: painted without scroll
    for fb in &result.fixed {
        paint_box(&mut painter, fb, pixmap, 0.0);
    }
}

/// What the recursive box painters share: the device scale (styles are in CSS
/// px, layout and the pixmap in device px), the image store and the shaper.
struct Painter<'a> {
    scale: f32,
    images: &'a ImageStore,
    text: &'a mut TextSystem,
}

fn visible(y: f32, h: f32, view_h: f32) -> bool {
    let top = y;
    let bottom = y + h;
    bottom >= -1.0 && top <= view_h + 1.0
}

/// Paint one border side. `rect` is the side's full extent; `horizontal` sides
/// (top/bottom) run along x, the others along y.
fn paint_border_side(
    pixmap: &mut Pixmap,
    rect: Rect,
    horizontal: bool,
    style: uf_css::BorderStyle,
    color: uf_css::Color,
) {
    let Rect { x, y, w, h } = rect;
    let (thickness, len) = if horizontal { (h, w) } else { (w, h) };
    if thickness <= 0.0 || len <= 0.0 {
        return;
    }
    let seg = |pixmap: &mut Pixmap, start: f32, length: f32| {
        if horizontal {
            fill_rect(pixmap, x + start, y, length, h, color);
        } else {
            fill_rect(pixmap, x, y + start, w, length, color);
        }
    };
    match style {
        uf_css::BorderStyle::None | uf_css::BorderStyle::Hidden => {}
        uf_css::BorderStyle::Solid
        | uf_css::BorderStyle::Groove
        | uf_css::BorderStyle::Ridge
        | uf_css::BorderStyle::Inset
        | uf_css::BorderStyle::Outset => seg(pixmap, 0.0, len),
        uf_css::BorderStyle::Double => {
            // two lines with a gap of about the same thickness between them
            let t = (thickness / 3.0).max(1.0);
            if horizontal {
                fill_rect(pixmap, x, y, w, t, color);
                fill_rect(pixmap, x, y + h - t, w, t, color);
            } else {
                fill_rect(pixmap, x, y, t, h, color);
                fill_rect(pixmap, x + w - t, y, t, h, color);
            }
        }
        uf_css::BorderStyle::Dashed | uf_css::BorderStyle::Dotted => {
            let (on, off) = if style == uf_css::BorderStyle::Dashed {
                ((thickness * 3.0).max(3.0), (thickness * 2.0).max(2.0))
            } else {
                (thickness.max(1.0), thickness.max(1.0))
            };
            let mut start = 0.0;
            while start < len {
                seg(pixmap, start, on.min(len - start));
                start += on + off;
            }
        }
    }
}

fn paint_box(painter: &mut Painter, b: &LayoutBox, pixmap: &mut Pixmap, scroll_y: f32) {
    // element opacity: paint the subtree into an offscreen layer, then
    // composite with the alpha factor
    if b.style.opacity < 1.0 {
        paint_opacity_layer(painter, b, pixmap, scroll_y);
        return;
    }
    paint_box_inner(painter, b, pixmap, scroll_y);
}

fn paint_line(line: &LineBox, pixmap: &mut Pixmap, scroll_y: f32, images: &ImageStore) {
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

/// Alpha-blend one glyph bitmap at absolute position. Mask glyphs are tinted
/// with `color`; colour glyphs (emoji) keep their own pixels.
pub fn blend_patch(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    patch: &uf_text::GlyphPatch,
    color: uf_css::Color,
) {
    let (w, h) = (patch.w as i32, patch.h as i32);
    if w <= 0 || h <= 0 {
        return;
    }
    let px = x as i32 + patch.x;
    let py = y as i32 + patch.y;
    if px + w <= 0 || py + h <= 0 {
        return;
    }
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    if px >= pw || py >= ph {
        return;
    }
    let stride = patch.w as usize;
    let bpp = if patch.color { 4 } else { 1 };
    // only the part of the glyph inside the pixmap is visited
    let (row0, row1) = ((-py).max(0), (ph - py).min(h));
    let (col0, col1) = ((-px).max(0), (pw - px).min(w));
    let data = pixmap.data_mut();
    for row in row0..row1 {
        let dy = py + row;
        for col in col0..col1 {
            let dx = px + col;
            let i = (row as usize * stride + col as usize) * bpp;
            let (cov, tint) = if patch.color {
                (
                    patch.data[i + 3] as u32,
                    [patch.data[i], patch.data[i + 1], patch.data[i + 2]],
                )
            } else {
                (patch.data[i] as u32, [color.r, color.g, color.b])
            };
            if cov == 0 {
                continue;
            }
            let idx = ((dy * pw + dx) * 4) as usize;
            let sa = (cov * color.a as u32) / 255;
            let inv = 255 - sa;
            for (c, sv) in tint.iter().enumerate() {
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
    if w <= 0.0 || h <= 0.0 || img.rgba.is_empty() || img.width == 0 || img.height == 0 {
        return;
    }
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let (w, h) = (w as i32, h as i32);
    let (x0, y0) = (x.floor() as i32, y.floor() as i32);
    // only the visible part of the destination rect is iterated
    let (row0, row1) = ((-y0).max(0), (ph - y0).min(h));
    let (col0, col1) = ((-x0).max(0), (pw - x0).min(w));
    let data = pixmap.data_mut();
    for row in row0..row1 {
        let dy = y0 + row;
        let sy = ((row as f32 / h as f32) * img.height as f32) as u32 % img.height;
        for col in col0..col1 {
            let dx = x0 + col;
            let sx = ((col as f32 / w as f32) * img.width as f32) as u32 % img.width;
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

    #[test]
    fn glyphs_land_inside_their_line_boxes() {
        // text must be drawn where layout put the lines: a glyph positioned
        // relative to the baseline instead of the line top lands a line higher
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        let p = Node::element("p");
        append_text(&p, "Hamburgefonstiv lorem ipsum dolor sit amet consectetur");
        append_child(&body, p);
        let mut text = TextSystem::new();
        let result = uf_layout::layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new());
        let mut pixmap = Pixmap::new(400, 600).expect("pixmap");
        paint(
            &result,
            &mut pixmap,
            0.0,
            Color::WHITE,
            &ImageStore::new(),
            &mut text,
        );

        let p = &result.root.as_ref().unwrap().children[0].children[0];
        let first = &p.all_lines[0];
        let last = p.all_lines.last().unwrap();
        let (mut dark, mut outside) = (0usize, 0usize);
        let (mut left, mut right) = (f32::MAX, f32::MIN);
        for (i, px) in pixmap.data().as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = ((i % 400) as f32, (i / 400) as f32);
            if x < p.rect.x || x >= p.rect.x + p.rect.w || px[0] >= 128 {
                continue;
            }
            dark += 1;
            // the body and paragraph margins sit above the first line box
            if y < first.y || y >= last.y + last.height {
                outside += 1;
            }
            if y >= first.y && y < first.y + first.height {
                left = left.min(x);
                right = right.max(x);
            }
        }
        assert!(
            dark > 200,
            "expected painted text, found {dark} dark pixels"
        );
        assert_eq!(
            outside, 0,
            "text painted outside the paragraph's line boxes"
        );
        // ...and spread along the line: glyphs drawn at their word's origin
        // instead of their own pen position collapse every word into a blob
        let tail = first.runs.last().unwrap();
        let laid_out = tail.x + tail.width - first.runs[0].x;
        assert!(
            right - left >= 0.6 * laid_out,
            "painted span {:.1}px of a {:.1}px line",
            right - left,
            laid_out
        );
    }

    #[test]
    fn glyphs_of_a_word_are_spread_along_its_advance() {
        // each word is one shaped run: glyphs drawn at the word's origin
        // instead of their own pen position collapse the word into a blob
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        let p = Node::element("p");
        append_text(&p, "Hamburgefonstiv");
        append_child(&body, p);
        let mut text = TextSystem::new();
        let result = uf_layout::layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new());
        let mut pixmap = Pixmap::new(400, 600).expect("pixmap");
        paint(
            &result,
            &mut pixmap,
            0.0,
            Color::WHITE,
            &ImageStore::new(),
            &mut text,
        );

        let p = &result.root.as_ref().unwrap().children[0].children[0];
        let line = &p.all_lines[0];
        let word = &line.runs[0];
        let (mut left, mut right) = (f32::MAX, f32::MIN);
        for (i, px) in pixmap.data().as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = ((i % 400) as f32, (i / 400) as f32);
            if y < line.y || y >= line.y + line.height || px[0] >= 128 {
                continue;
            }
            left = left.min(x);
            right = right.max(x);
        }
        let span = right - left;
        assert!(
            span >= 0.6 * word.width && span <= word.width + 2.0,
            "painted span {span:.1}px of a {:.1}px word",
            word.width
        );
    }
}

/// Fill a rounded rectangle (single radius) via a cubic-bezier path.
pub fn fill_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    color: uf_css::Color,
) {
    let r = radius.min(w / 2.0).min(h / 2.0);
    if r <= 0.5 {
        fill_rect(pixmap, x, y, w, h, color);
        return;
    }
    let k = 0.552_284_7 * r; // circle kappa
    let mut pb = tiny_skia::PathBuilder::new();
    // start at top edge, clockwise
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(color.r, color.g, color.b, color.a);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::EvenOdd,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// Paint a subtree with element `opacity` into an offscreen layer and
/// composite it over the target with the alpha factor.
fn paint_opacity_layer(painter: &mut Painter, b: &LayoutBox, target: &mut Pixmap, scroll_y: f32) {
    let (w, h) = (target.width(), target.height());
    let Some(mut layer) = Pixmap::new(w, h) else {
        return;
    };
    // paint subtree without opacity recursion
    paint_box_inner(painter, b, &mut layer, scroll_y);
    let alpha = (b.style.opacity * 255.0).round() as u16;
    if alpha == 0 {
        return;
    }
    let src = layer.data();
    let dst = target.data_mut();
    for (d, s) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        #[allow(clippy::needless_range_loop)]
        let sa = s[3] as u32 * alpha as u32 / 255;
        if sa == 0 {
            continue;
        }
        let inv = 255 - sa;
        for c in 0..3 {
            let sp = (s[c] as u32 * sa + 127) / 255;
            d[c] = (sp + d[c] as u32 * inv / 255).min(255) as u8;
        }
        let da = d[3] as u32;
        d[3] = (sa + da * inv / 255).min(255) as u8;
    }
}

/// paint_box without the opacity wrapper (recursion core).
fn paint_box_inner(painter: &mut Painter, b: &LayoutBox, pixmap: &mut Pixmap, scroll_y: f32) {
    let view_h = pixmap.height() as f32;
    let scale = painter.scale;
    let bb = b.border_box();
    let bb_y = bb.y - scroll_y;
    let bg = b.style.background_color;
    // percentages are of the (device px) box, everything else is CSS px
    let radius = b
        .style
        .border_radius
        .as_ref()
        .map(|l| {
            if l.1 == uf_css::LengthUnit::Percent {
                l.0 / 100.0 * bb.w
            } else {
                l.resolve(b.style.font_size, 16.0, bb.w) * scale
            }
        })
        .unwrap_or(0.0);
    let bg_image = b.style.background_image.clone();
    if bg.a > 0 && visible(bb_y, bb.h, view_h) {
        if radius > 0.0 {
            fill_rounded_rect(pixmap, bb.x, bb_y, bb.w, bb.h, radius, bg);
        } else {
            fill_rect(pixmap, bb.x, bb_y, bb.w, bb.h, bg);
        }
    }
    if let Some(url) = &bg_image {
        if visible(bb_y, bb.h, view_h) {
            if let Some(img) = painter.images.images.get(url) {
                blit_scaled(pixmap, bb.x, bb_y, bb.w, bb.h, img);
            }
        }
    }
    let border = b.style.border_color;
    if b.style.border_visible() && visible(bb_y, bb.h, view_h) {
        let style = b.style.border_style;
        // top, right, bottom, left
        paint_border_side(
            pixmap,
            Rect {
                x: bb.x,
                y: bb_y,
                w: bb.w,
                h: b.border.top,
            },
            true,
            style.top,
            border,
        );
        paint_border_side(
            pixmap,
            Rect {
                x: bb.x + bb.w - b.border.right,
                y: bb_y,
                w: b.border.right,
                h: bb.h,
            },
            false,
            style.right,
            border,
        );
        paint_border_side(
            pixmap,
            Rect {
                x: bb.x,
                y: bb_y + bb.h - b.border.bottom,
                w: bb.w,
                h: b.border.bottom,
            },
            true,
            style.bottom,
            border,
        );
        paint_border_side(
            pixmap,
            Rect {
                x: bb.x,
                y: bb_y,
                w: b.border.left,
                h: bb.h,
            },
            false,
            style.left,
            border,
        );
    }
    if let Some(m) = &b.marker {
        let spec = FontSpec {
            size_px: b.style.font_size * scale,
            weight: b.style.font_weight,
            italic: false,
            family: FamilyKind::Sans,
        };
        let shaped = painter.text.shape_word(m, &spec);
        let space = painter.text.space_width(&spec);
        let mx = b.rect.x - space - shaped.width;
        let first_line_y = b
            .all_lines
            .first()
            .map(|l| l.y)
            .unwrap_or(b.rect.y + (b.style.font_size * scale * 0.25));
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
    for line in &b.all_lines {
        paint_line(line, pixmap, scroll_y, painter.images);
    }
    for child in &b.children {
        paint_box(painter, child, pixmap, scroll_y);
    }
}

#[cfg(test)]
mod iter3_tests {
    use super::*;
    use uf_css::Color;

    #[test]
    fn rounded_fill_transparent_corners() {
        let mut pm = Pixmap::new(40, 40).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(255, 255, 255, 255));
        fill_rounded_rect(&mut pm, 0.0, 0.0, 40.0, 40.0, 12.0, Color::rgb(255, 0, 0));
        let data = pm.data();
        let idx = 0; // corner pixel (0,0) stays WHITE
        assert!(
            data[idx] == 255 && data[idx + 1] == 255,
            "corner should be white bg: r={} g={}",
            data[idx],
            data[idx + 1]
        );
        let center = (20 * 40 + 20) * 4;
        assert_eq!(data[center], 255); // center red
    }

    #[test]
    fn opacity_layer_blends() {
        // paint subtree: red box at 50% opacity over white
        let doc = uf_dom::Node::new(uf_dom::NodeKind::Document);
        let html = uf_dom::Node::element("html");
        let body = uf_dom::Node::element("body");
        uf_dom::append_child(&doc, html.clone());
        uf_dom::append_child(&html, body.clone());
        let d = uf_dom::Node::element("div");
        if let uf_dom::NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr(
                "style",
                "width: 20px; height: 20px; background-color: red; opacity: 0.5",
            );
        }
        uf_dom::append_child(&body, d);
        let mut text = TextSystem::new();
        let r = uf_layout::layout(&doc, &[], 100.0, 100.0, 1.0, &mut text, &HashMap::new());
        let mut pm = Pixmap::new(100, 100).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(255, 255, 255, 255));
        paint(
            &r,
            &mut pm,
            0.0,
            Color::WHITE,
            &ImageStore::new(),
            &mut text,
        );
        // center of the div ≈ (8+10, 8+10): red channel ~255, green ~128
        let data = pm.data();
        let idx = ((8 + 10) * 100 + (8 + 10)) * 4;
        let (rr, gg) = (data[idx], data[idx + 1]);
        assert!(rr > 240, "red {rr}");
        assert!((120..=140).contains(&gg), "green {gg} (expected ~128)");
    }

    #[test]
    fn background_image_paints() {
        // 4x4 blue image
        let img = {
            let mut pm = Pixmap::new(4, 4).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(0, 0, 255, 255));
            pm.encode_png().unwrap()
        };
        let mut store = ImageStore::new();
        store.insert_bytes("bg.png", &img);

        let doc = uf_dom::Node::new(uf_dom::NodeKind::Document);
        let html = uf_dom::Node::element("html");
        let body = uf_dom::Node::element("body");
        uf_dom::append_child(&doc, html.clone());
        uf_dom::append_child(&html, body.clone());
        let d = uf_dom::Node::element("div");
        if let uf_dom::NodeKind::Element(e) = &mut d.borrow_mut().kind {
            e.set_attr(
                "style",
                "width: 20px; height: 20px; background-image: url('bg.png')",
            );
        }
        uf_dom::append_child(&body, d);
        let mut text = TextSystem::new();
        let r = uf_layout::layout(&doc, &[], 100.0, 100.0, 1.0, &mut text, &HashMap::new());
        let mut pm = Pixmap::new(100, 100).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(255, 255, 255, 255));
        paint(&r, &mut pm, 0.0, Color::WHITE, &store, &mut text);
        let data = pm.data();
        let idx = ((8 + 10) * 100 + (8 + 10)) * 4;
        assert!(
            data[idx + 2] > 200,
            "blue bg image expected: b={}",
            data[idx + 2]
        );
    }
}
