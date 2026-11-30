//! CPU rasterizer: layout tree -> RGBA pixels.
//!
//! Backgrounds, gradients and borders; glyph bitmaps alpha-blended, images
//! scaled and blitted, inline backgrounds and text decorations. Viewport
//! clipping via scroll offset + bounds checks, and a clip stack that cuts a
//! box's content off at its `overflow` padding box.

use std::collections::HashMap;

use tiny_skia::Pixmap;
use uf_css::{Color, Display, Float, LinearGradient, Position, Visibility};
use uf_dom::NodeId;
use uf_layout::{LayoutBox, LayoutResult, LineBox, Rect, Run};
use uf_text::{FamilyKind, FontSpec, TextSystem};

/// The clip painting starts from: the whole plane, so that nothing is cut off.
pub const UNCLIPPED: Rect = Rect {
    x: -uf_layout::CLIP_UNBOUNDED,
    y: -uf_layout::CLIP_UNBOUNDED,
    w: 2.0 * uf_layout::CLIP_UNBOUNDED,
    h: 2.0 * uf_layout::CLIP_UNBOUNDED,
};

/// The part of `a` that lies inside `b` (an empty rect when they are apart).
fn intersect(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    Rect {
        x,
        y,
        w: (a.x + a.w).min(b.x + b.w) - x,
        h: (a.y + a.h).min(b.y + b.h) - y,
    }
}

/// Decoded images by src. Values are straight-alpha RGBA8 buffers.
pub struct ImageStore {
    pub images: HashMap<String, DecodedImage>,
}

#[derive(Debug)]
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
        clip: UNCLIPPED,
        scrolls: &result.scrolls,
    };
    paint_box(&mut painter, root, pixmap, scroll_y, 0.0);
    // position:fixed boxes are viewport-anchored: painted without scroll
    for fb in &result.fixed {
        paint_box(&mut painter, fb, pixmap, 0.0, 0.0);
    }
}

/// What the recursive box painters share: the device scale (styles are in CSS
/// px, layout and the pixmap in device px), the image store, the shaper, and
/// the clip in force.
struct Painter<'a> {
    scale: f32,
    images: &'a ImageStore,
    text: &'a mut TextSystem,
    /// What the content being painted may paint into: the padding boxes of
    /// the `overflow` ancestors it is inside, intersected. Viewport coordinates.
    clip: Rect,
    /// How far each scroll container is scrolled down: what is inside it
    /// moves up by that.
    scrolls: &'a HashMap<NodeId, f32>,
}

impl Painter<'_> {
    /// Fill a rect under the clip in force.
    fn fill(&self, pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color) {
        fill_rect_in(pixmap, x, y, w, h, color, self.clip);
    }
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
    color: Color,
    clip: Rect,
) {
    let Rect { x, y, w, h } = rect;
    let (thickness, len) = if horizontal { (h, w) } else { (w, h) };
    if thickness <= 0.0 || len <= 0.0 {
        return;
    }
    let seg = |pixmap: &mut Pixmap, start: f32, length: f32| {
        if horizontal {
            fill_rect_in(pixmap, x + start, y, length, h, color, clip);
        } else {
            fill_rect_in(pixmap, x, y + start, w, length, color, clip);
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
                fill_rect_in(pixmap, x, y, w, t, color, clip);
                fill_rect_in(pixmap, x, y + h - t, w, t, color, clip);
            } else {
                fill_rect_in(pixmap, x, y, t, h, color, clip);
                fill_rect_in(pixmap, x + w - t, y, t, h, color, clip);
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

/// Paint a box and what is in it. `scroll_y` is how far the content around
/// it is scrolled (its own scrolling not included); `port_scroll` is the
/// scroll that has moved the scrolling box a sticky box in it answers to.
fn paint_box(
    painter: &mut Painter,
    b: &LayoutBox,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    port_scroll: f32,
) {
    // element opacity: paint the subtree into an offscreen layer, then
    // composite with the alpha factor
    if b.style.opacity < 1.0 {
        paint_opacity_layer(painter, b, pixmap, scroll_y, port_scroll);
        return;
    }
    paint_box_inner(painter, b, pixmap, scroll_y, port_scroll);
}

/// Paint a child of a box whose content is scrolled by `scroll_y` (the
/// scroll of a sticky child included): a sticky box goes where the scroll
/// has put it, everything else where it was laid out.
fn paint_child(
    painter: &mut Painter,
    c: &LayoutBox,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    port_scroll: f32,
) {
    let bb = c.border_box();
    let dy = c
        .sticky
        .map_or(0.0, |s| s.shift(bb.y, bb.h, scroll_y, port_scroll));
    // inside a scrolling box of its own, the port is that box
    let port_scroll = if c.scroll_extent.is_some() {
        scroll_y
    } else {
        port_scroll
    };
    paint_box(painter, c, pixmap, scroll_y - dy, port_scroll);
}

/// An underline: how far below the run's baseline, and how thick (device px).
const UNDERLINE: (f32, f32) = (1.5, 1.2);
/// A line-through is drawn through the middle of the x-height: this fraction
/// of the font size above the run's baseline.
const STRIKE_EM: f32 = 0.3;

/// Paint a line: the inline elements' backgrounds, then the text
/// decorations over them, then the glyphs and images.
fn paint_line(painter: &Painter, line: &LineBox, pixmap: &mut Pixmap, scroll_y: f32) {
    let view_h = pixmap.height() as f32;
    let line_y = line.y - scroll_y;
    if !visible(line_y, line.height, view_h) {
        return;
    }
    let clip = painter.clip;
    for run in &line.runs {
        let inline = run.run.inline();
        if inline.hidden {
            continue;
        }
        if inline.background.a > 0 && inline.bg_w > 0.0 {
            painter.fill(
                pixmap,
                run.x,
                line_y,
                inline.bg_w,
                line.height,
                inline.background,
            );
        }
    }
    for run in &line.runs {
        let inline = run.run.inline();
        if inline.hidden {
            continue;
        }
        let Run::Text {
            color, underline, ..
        } = &run.run
        else {
            continue;
        };
        // the run's own baseline, raised or lowered as `vertical-align` says
        let baseline = line_y + line.baseline - inline.shift;
        if *underline {
            painter.fill(
                pixmap,
                run.x,
                baseline + UNDERLINE.0,
                inline.bg_w,
                UNDERLINE.1,
                *color,
            );
        }
        if inline.line_through {
            let y = baseline - STRIKE_EM * inline.font_px - UNDERLINE.1 / 2.0;
            painter.fill(pixmap, run.x, y, inline.bg_w, UNDERLINE.1, *color);
        }
    }
    for run in &line.runs {
        // a hidden inline element keeps its room on the line, unpainted
        if run.run.inline().hidden {
            continue;
        }
        match &run.run {
            Run::Text {
                shaped,
                color,
                inline,
                ..
            } => {
                // align run baseline to line baseline
                let run_top = line_y + line.baseline - inline.shift - shaped.baseline_y;
                for patch in &shaped.patches {
                    // blend_patch adds patch.x/y internally
                    blend_patch_in(pixmap, run.x, run_top, patch, *color, clip);
                }
            }
            Run::Image {
                src, w, h, inline, ..
            } => {
                if *w <= 0.0 || *h <= 0.0 {
                    continue;
                }
                let y = line_y + line.baseline - inline.shift - h.max(0.0);
                if let Some(img) = painter.images.images.get(src) {
                    blit_scaled(pixmap, run.x, y, *w, *h, img, clip);
                } else {
                    // placeholder box
                    painter.fill(pixmap, run.x, y, *w, *h, Color::rgba(192, 192, 210, 255));
                }
            }
            // an inline-block is painted as the child box it is, with the
            // block's other children
            Run::Box { .. } => {}
        }
    }
}

// ---------------------------------------------------------------- primitives

/// The pixels of `rect` that are inside the pixmap and inside `clip`, as
/// (x0, y0, x1, y1): the first column and row, and one past the last.
fn clipped_span(pixmap: &Pixmap, rect: Rect, clip: Rect) -> Option<(i32, i32, i32, i32)> {
    let (pw, ph) = (pixmap.width() as f32, pixmap.height() as f32);
    let x0 = rect.x.max(clip.x).floor().max(0.0);
    let y0 = rect.y.max(clip.y).floor().max(0.0);
    let x1 = (rect.x + rect.w).min(clip.x + clip.w).ceil().min(pw);
    let y1 = (rect.y + rect.h).min(clip.y + clip.h).ceil().min(ph);
    if !(x0 < x1 && y0 < y1) {
        return None;
    }
    Some((x0 as i32, y0 as i32, x1 as i32, y1 as i32))
}

/// Blend a source of `color` and alpha `sa` (0..255) over the pixel at `idx`.
#[inline]
fn blend_over(data: &mut [u8], idx: usize, color: Color, sa: u32) {
    let da = data[idx + 3] as u32;
    let inv = 255 - sa;
    for (c, sv) in [color.r, color.g, color.b].iter().enumerate() {
        let src_p = (*sv as u32 * sa + 127) / 255;
        let dst_p = data[idx + c] as u32;
        data[idx + c] = (src_p + dst_p * inv / 255).min(255) as u8;
    }
    data[idx + 3] = (sa + da * inv / 255).min(255) as u8;
}

/// Solid fill, straight alpha, clipped to pixmap.
pub fn fill_rect(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color) {
    fill_rect_in(pixmap, x, y, w, h, color, UNCLIPPED);
}

/// `fill_rect` restricted to `clip` as well.
pub fn fill_rect_in(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color, clip: Rect) {
    let rect = Rect { x, y, w, h };
    let Some((x0, y0, x1, y1)) = clipped_span(pixmap, rect, clip) else {
        return;
    };
    let pw = pixmap.width() as i32;
    let data = pixmap.data_mut();
    for py in y0..y1 {
        let row = (py * pw) as usize;
        for px in x0..x1 {
            blend_over(data, (row + px as usize) * 4, color, color.a as u32);
        }
    }
}

/// Alpha-blend one glyph bitmap at absolute position. Mask glyphs are tinted
/// with `color`; colour glyphs (emoji) keep their own pixels.
pub fn blend_patch(pixmap: &mut Pixmap, x: f32, y: f32, patch: &uf_text::GlyphPatch, color: Color) {
    blend_patch_in(pixmap, x, y, patch, color, UNCLIPPED);
}

/// `blend_patch` restricted to `clip` as well: a glyph is cut off at its edge.
pub fn blend_patch_in(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    patch: &uf_text::GlyphPatch,
    color: Color,
    clip: Rect,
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
    // ... and inside the clip
    let (col0, col1) = (
        col0.max(clip.x.floor() as i32 - px),
        col1.min((clip.x + clip.w).ceil() as i32 - px),
    );
    let (row0, row1) = (
        row0.max(clip.y.floor() as i32 - py),
        row1.min((clip.y + clip.h).ceil() as i32 - py),
    );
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
/// and blit a decoded image into the target rect, cut off at `clip`.
fn blit_scaled(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    img: &DecodedImage,
    clip: Rect,
) {
    if w <= 0.0 || h <= 0.0 || img.rgba.is_empty() || img.width == 0 || img.height == 0 {
        return;
    }
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let (w, h) = (w as i32, h as i32);
    let (x0, y0) = (x.floor() as i32, y.floor() as i32);
    // only the visible part of the destination rect is iterated
    let (row0, row1) = ((-y0).max(0), (ph - y0).min(h));
    let (col0, col1) = ((-x0).max(0), (pw - x0).min(w));
    // ... and the part inside the clip
    let (col0, col1) = (
        col0.max(clip.x.floor() as i32 - x0),
        col1.min((clip.x + clip.w).ceil() as i32 - x0),
    );
    let (row0, row1) = (
        row0.max(clip.y.floor() as i32 - y0),
        row1.min((clip.y + clip.h).ceil() as i32 - y0),
    );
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
    fn canvas_ops_replay_into_pixels() {
        // a 100x100 canvas at (10, 10): blue over the whole of it, red in
        // the middle ring, clearRect wiping the innermost square back to the
        // backdrop (transparent: nothing was under the canvas)
        let cmds = uf_layout::CanvasCommands {
            ops: vec![
                uf_layout::CanvasOp::FillColor(Color::rgb(0x2a, 0x6f, 0xdb)),
                uf_layout::CanvasOp::FillRect {
                    x: 0.0,
                    y: 0.0,
                    w: 100.0,
                    h: 100.0,
                },
                uf_layout::CanvasOp::FillColor(Color::rgb(0xe5, 0x48, 0x4d)),
                uf_layout::CanvasOp::FillRect {
                    x: 20.0,
                    y: 20.0,
                    w: 60.0,
                    h: 60.0,
                },
                uf_layout::CanvasOp::ClearRect {
                    x: 30.0,
                    y: 30.0,
                    w: 40.0,
                    h: 40.0,
                },
            ],
        };
        let mut pixmap = Pixmap::new(200, 200).expect("pixmap");
        paint_canvas(
            &cmds,
            Some((100.0, 100.0)),
            &Rect {
                x: 10.0,
                y: 10.0,
                w: 100.0,
                h: 100.0,
            },
            0.0,
            &mut pixmap,
        );
        let px = |x: usize, y: usize| {
            let i = (y * 200 + x) * 4;
            let d = pixmap.data();
            (d[i], d[i + 1], d[i + 2], d[i + 3])
        };
        // the red ring, untouched by the clear
        assert_eq!(px(35, 35), (0xe5, 0x48, 0x4d, 255));
        // the wiped middle is the backdrop again
        assert_eq!(px(55, 55), (0, 0, 0, 0));
        // the outer ring is still the first fill
        assert_eq!(px(12, 12), (0x2a, 0x6f, 0xdb, 255));
        // nothing outside the box was touched
        assert_eq!(px(5, 5), (0, 0, 0, 0));
    }

    #[test]
    fn canvas_ops_scale_to_the_box() {
        // a 200x200 canvas laid out 100x100: its right/bottom quadrant fill
        // lands in the box's right/bottom quarter
        let cmds = uf_layout::CanvasCommands {
            ops: vec![
                uf_layout::CanvasOp::FillColor(Color::rgb(0x30, 0xa4, 0x6c)),
                uf_layout::CanvasOp::FillRect {
                    x: 100.0,
                    y: 100.0,
                    w: 100.0,
                    h: 100.0,
                },
            ],
        };
        let mut pixmap = Pixmap::new(100, 100).expect("pixmap");
        paint_canvas(
            &cmds,
            Some((200.0, 200.0)),
            &Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 100.0,
            },
            0.0,
            &mut pixmap,
        );
        let px = |x: usize, y: usize| {
            let i = (y * 100 + x) * 4;
            let d = pixmap.data();
            (d[i], d[i + 1], d[i + 2], d[i + 3])
        };
        assert_eq!(px(75, 75), (0x30, 0xa4, 0x6c, 255));
        assert_eq!(px(25, 25), (0, 0, 0, 0));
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

/// The rounded-rect path of `rect` with its corners rounded by `r`.
fn rounded_path(rect: Rect, r: f32) -> Option<tiny_skia::Path> {
    let Rect { x, y, w, h } = rect;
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
    pb.finish()
}

/// `clip` as a mask over `pixmap`, for a tiny-skia fill to paint through.
/// `None` when the clip changes nothing: it is the whole plane, or already
/// contains `rect`.
fn clip_mask(pixmap: &Pixmap, clip: Rect, rect: Rect) -> Option<tiny_skia::Mask> {
    let holds = |rect: Rect, clip: Rect| {
        rect.x >= clip.x
            && rect.y >= clip.y
            && rect.x + rect.w <= clip.x + clip.w
            && rect.y + rect.h <= clip.y + clip.h
    };
    if clip == UNCLIPPED || holds(rect, clip) {
        return None;
    }
    let area = tiny_skia::Rect::from_ltrb(clip.x, clip.y, clip.x + clip.w, clip.y + clip.h)?;
    let mut mask = tiny_skia::Mask::new(pixmap.width(), pixmap.height())?;
    mask.fill_path(
        &tiny_skia::PathBuilder::from_rect(area),
        tiny_skia::FillRule::Winding,
        false,
        tiny_skia::Transform::identity(),
    );
    Some(mask)
}

/// Fill a rounded rectangle (single radius) via a cubic-bezier path.
pub fn fill_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    color: Color,
) {
    let rect = Rect { x, y, w, h };
    fill_rounded_rect_in(pixmap, rect, radius, color, UNCLIPPED);
}

/// `fill_rounded_rect` restricted to `clip` as well.
pub fn fill_rounded_rect_in(
    pixmap: &mut Pixmap,
    rect: Rect,
    radius: f32,
    color: Color,
    clip: Rect,
) {
    let r = radius.min(rect.w / 2.0).min(rect.h / 2.0);
    if r <= 0.5 {
        fill_rect_in(pixmap, rect.x, rect.y, rect.w, rect.h, color, clip);
        return;
    }
    let Some(path) = rounded_path(rect, r) else {
        return;
    };
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(color.r, color.g, color.b, color.a);
    paint.anti_alias = true;
    let mask = clip_mask(pixmap, clip, rect);
    pixmap.fill_path(
        &path,
        &paint,
        tiny_skia::FillRule::EvenOdd,
        tiny_skia::Transform::identity(),
        mask.as_ref(),
    );
}

/// Paint a subtree with element `opacity` into an offscreen layer and
/// composite it over the target with the alpha factor.
fn paint_opacity_layer(
    painter: &mut Painter,
    b: &LayoutBox,
    target: &mut Pixmap,
    scroll_y: f32,
    port_scroll: f32,
) {
    let (w, h) = (target.width(), target.height());
    let Some(mut layer) = Pixmap::new(w, h) else {
        return;
    };
    // paint subtree without opacity recursion
    paint_box_inner(painter, b, &mut layer, scroll_y, port_scroll);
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
fn paint_box_inner(
    painter: &mut Painter,
    b: &LayoutBox,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    port_scroll: f32,
) {
    let view_h = pixmap.height() as f32;
    let scale = painter.scale;
    // the box's own paint is not cut off by its own `overflow`
    let clip = painter.clip;
    let bb = b.border_box();
    let bb_y = bb.y - scroll_y;
    let box_rect = Rect {
        x: bb.x,
        y: bb_y,
        w: bb.w,
        h: bb.h,
    };
    // `visibility: hidden`: the box's own background, border and marker are
    // not painted; what is inside it goes by its own visibility
    let own = b.style.visibility == Visibility::Visible;
    let shown = visible(bb_y, bb.h, view_h) && own;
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
    let bg = b.style.background_color;
    if bg.a > 0 && shown {
        if radius > 0.0 {
            fill_rounded_rect_in(pixmap, box_rect, radius, bg, clip);
        } else {
            fill_rect_in(pixmap, bb.x, bb_y, bb.w, bb.h, bg, clip);
        }
    }
    if shown {
        // a gradient over the colour, then an image over both
        if let Some(gradient) = &b.style.background_gradient {
            let font_px = b.style.font_size * scale;
            paint_gradient(pixmap, box_rect, radius, gradient, font_px, clip);
        }
        if let Some(img) = b
            .style
            .background_image
            .as_ref()
            .and_then(|url| painter.images.images.get(url))
        {
            blit_scaled(pixmap, bb.x, bb_y, bb.w, bb.h, img, clip);
        }
    }
    let border = b.style.border_color;
    if b.style.border_visible() && shown {
        let style = b.style.border_style;
        let side = |x: f32, y: f32, w: f32, h: f32| Rect { x, y, w, h };
        // top, right, bottom, left
        paint_border_side(
            pixmap,
            side(bb.x, bb_y, bb.w, b.border.top),
            true,
            style.top,
            border,
            clip,
        );
        paint_border_side(
            pixmap,
            side(bb.x + bb.w - b.border.right, bb_y, b.border.right, bb.h),
            false,
            style.right,
            border,
            clip,
        );
        paint_border_side(
            pixmap,
            side(bb.x, bb_y + bb.h - b.border.bottom, bb.w, b.border.bottom),
            true,
            style.bottom,
            border,
            clip,
        );
        paint_border_side(
            pixmap,
            side(bb.x, bb_y, b.border.left, bb.h),
            false,
            style.left,
            border,
            clip,
        );
    }
    // what is inside a scroll container has moved up by as much as it scrolled
    let content_scroll = scroll_y + painter.scrolls.get(&b.node_id).copied().unwrap_or(0.0);
    if let Some(m) = b.marker.as_deref().filter(|_| own) {
        let spec = FontSpec {
            size_px: b.style.font_size * scale,
            weight: b.style.font_weight,
            italic: false,
            family: FamilyKind::Sans,
            web: None,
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
        let y0 = baseline - shaped.baseline_y - content_scroll;
        if visible(y0, shaped.line_height, view_h) {
            for patch in &shaped.patches {
                blend_patch_in(pixmap, mx, y0, patch, b.style.color, clip);
            }
        }
    }
    // from here on the box's `overflow` cuts its content off at its padding box
    let outer = painter.clip;
    if let Some(c) = b.clip {
        painter.clip = intersect(
            outer,
            Rect {
                x: c.x,
                y: c.y - scroll_y,
                w: c.w,
                h: c.h,
            },
        );
    }
    // inside a scrolling box of its own, that box is the port for sticky content
    let port_scroll = if b.scroll_extent.is_some() {
        scroll_y
    } else {
        port_scroll
    };
    // an `<svg>` box's content is its picture, fitted into the padding box
    if let Some(pic) = &b.svg {
        if own {
            let into = padding_box_of(b);
            paint_picture(pic, &into, bb.y - into.y, pixmap);
        }
    }
    // a `<canvas>` box's content is its 2D commands, replayed into the box
    if let Some(canvas) = &b.canvas {
        if own {
            let into = padding_box_of(b);
            paint_canvas(&canvas.borrow(), b.intrinsic, &into, bb.y - into.y, pixmap);
        }
    }
    paint_content(painter, b, pixmap, content_scroll, port_scroll);
    painter.clip = outer;
}

/// The padding box of a laid-out box, in document coordinates.
fn padding_box_of(b: &LayoutBox) -> Rect {
    Rect {
        x: b.rect.x - b.padding.left,
        y: b.rect.y - b.padding.top,
        w: b.rect.w + b.padding.left + b.padding.right,
        h: b.rect.h + b.padding.top + b.padding.bottom,
    }
}

/// Paint an SVG picture into the box `into` (in document coordinates):
/// the drawing scaled to fit and centred, as `preserveAspectRatio`'s
/// `meet` does. The fitted drawing stays within the box, so the box's own
/// `overflow` needs no clip of its own here.
fn paint_picture(pic: &uf_svg::Picture, into: &Rect, scroll_y: f32, pixmap: &mut Pixmap) {
    if pic.shapes.is_empty() || into.w <= 0.0 || into.h <= 0.0 {
        return;
    }
    let view = (pic.view.0.max(1e-6), pic.view.1.max(1e-6));
    let scale = (into.w / view.0).min(into.h / view.1);
    let transform = uf_svg::fit(view, into.w, into.h).post_translate(into.x, into.y - scroll_y);
    for shape in &pic.shapes {
        let alpha = (shape.paint.opacity * 255.0).round() as u8;
        if alpha == 0 {
            continue;
        }
        if let Some(fill) = shape.paint.fill {
            let (r, g, b, a) = at_alpha(fill, alpha);
            let paint = tiny_skia::Paint {
                anti_alias: true,
                shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(r, g, b, a)),
                ..tiny_skia::Paint::default()
            };
            pixmap.fill_path(&shape.path, &paint, shape.paint.fill_rule, transform, None);
        }
        if let Some(stroke_colour) = shape.paint.stroke {
            let stroke = tiny_skia::Stroke {
                width: (shape.paint.stroke_width * scale).max(0.1),
                line_cap: shape.paint.line_cap,
                line_join: shape.paint.line_join,
                ..tiny_skia::Stroke::default()
            };
            let (r, g, b, a) = at_alpha(stroke_colour, alpha);
            let paint = tiny_skia::Paint {
                anti_alias: true,
                shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(r, g, b, a)),
                ..tiny_skia::Paint::default()
            };
            pixmap.stroke_path(&shape.path, &paint, &stroke, transform, None);
        }
    }
}

/// A colour at an extra `alpha` (0–255), straight as `set_color_rgba8`
/// wants it.
fn at_alpha(c: Color, alpha: u8) -> (u8, u8, u8, u8) {
    (c.r, c.g, c.b, (c.a as u16 * u16::from(alpha) / 255) as u8)
}

/// Replay a canvas's 2D commands into the box `into` (in document
/// coordinates): the canvas's own pixel coordinates (its `width`/`height`
/// attributes, `own`) scaled to the box, the area outside the drawing left
/// transparent as the spec says.
fn paint_canvas(
    canvas: &uf_layout::CanvasCommands,
    own: Option<(f32, f32)>,
    into: &Rect,
    scroll_y: f32,
    pixmap: &mut Pixmap,
) {
    use uf_layout::CanvasOp;
    if canvas.is_empty() || into.w <= 0.0 || into.h <= 0.0 {
        return;
    }
    // canvas px -> box px: the box's content size over the canvas's own
    // (1:1 while nothing says the canvas's pixel size)
    let (sx, sy) = own
        .map(|(w, h)| (into.w / w.max(1e-6), into.h / h.max(1e-6)))
        .unwrap_or((1.0, 1.0));
    let (mut fill, mut stroke) = (Color::rgb(0, 0, 0), None);
    let mut line_width = 1.0f32;
    let at = |x: f32, y: f32| (x * sx + into.x, y * sy + into.y - scroll_y);
    // the backdrop: the pixels under the box as they stood before the first
    // op — what a `clearRect` reveals is the page behind the canvas
    let (ox, oy) = (
        into.x.floor().max(0.0) as i32,
        into.y.floor().max(0.0) as i32,
    );
    let ex = (into.x + into.w).ceil().min(pixmap.width() as f32) as i32;
    let ey = (into.y + into.h).ceil().min(pixmap.height() as f32) as i32;
    let (snap_w, snap_h) = ((ex - ox).max(0) as usize, (ey - oy).max(0) as usize);
    let mut backdrop = vec![0u8; snap_w * snap_h * 4];
    if snap_w > 0 && snap_h > 0 {
        let (pw, data) = (pixmap.width() as usize, pixmap.data());
        for row in 0..snap_h {
            let src = ((oy as usize + row) * pw + ox as usize) * 4
                ..((oy as usize + row) * pw + ox as usize + snap_w) * 4;
            backdrop[row * snap_w * 4..(row + 1) * snap_w * 4].copy_from_slice(&data[src]);
        }
    }
    // the open path: the points collected since BeginPath
    let mut path: Vec<(f32, f32)> = Vec::new();
    let mut subpath_open = false;
    let mut start_point: Option<(f32, f32)> = None;
    for op in &canvas.ops {
        match op {
            CanvasOp::FillColor(c) => fill = *c,
            CanvasOp::StrokeColor(c) => stroke = Some(*c),
            CanvasOp::LineWidth(w) => line_width = *w * sx,
            CanvasOp::ClearRect { x, y, w, h } => {
                let (x, y) = at(*x, *y);
                restore_backdrop(
                    pixmap,
                    &backdrop,
                    (ox, oy, snap_w, snap_h),
                    Rect {
                        x,
                        y,
                        w: *w * sx,
                        h: *h * sy,
                    },
                );
            }
            CanvasOp::FillRect { x, y, w, h } => {
                let (x, y) = at(*x, *y);
                painter_fill(
                    pixmap,
                    Rect {
                        x,
                        y,
                        w: *w * sx,
                        h: *h * sy,
                    },
                    fill,
                );
            }
            CanvasOp::StrokeRect { x, y, w, h } => {
                let (x, y) = at(*x, *y);
                stroke_rect_outline(
                    pixmap,
                    Rect {
                        x,
                        y,
                        w: *w * sx,
                        h: *h * sy,
                    },
                    stroke.unwrap_or(fill),
                    line_width,
                );
            }
            CanvasOp::BeginPath => {
                path.clear();
                subpath_open = false;
                start_point = None;
            }
            CanvasOp::ClosePath => {
                // the path closes back to where the subpath began
                if let Some(start) = start_point {
                    path.push(start);
                }
                subpath_open = false;
            }
            CanvasOp::MoveTo { x, y } => {
                let p = at(*x, *y);
                path.push(p);
                start_point = Some(p);
                subpath_open = true;
            }
            CanvasOp::LineTo { x, y } => {
                let p = at(*x, *y);
                path.push(p);
                subpath_open = true;
            }
            CanvasOp::Arc {
                x,
                y,
                r,
                start,
                end,
                anticlockwise,
            } => {
                let pts = uf_layout::arc_points(*x, *y, *r * sx, *start, *end, *anticlockwise);
                if !subpath_open {
                    if let Some(first) = pts.first() {
                        let p = at(first.0, first.1);
                        path.push(p);
                    }
                }
                for p in pts {
                    let p = at(p.0, p.1);
                    path.push(p);
                }
                subpath_open = true;
            }
            CanvasOp::Fill => {
                if path.len() >= 3 {
                    painter_fill_polygon(pixmap, &path, fill);
                }
                path.clear();
                subpath_open = false;
            }
            CanvasOp::Stroke => {
                if path.len() >= 2 {
                    painter_stroke_polygon(pixmap, &path, stroke.unwrap_or(fill), line_width);
                }
                path.clear();
                subpath_open = false;
            }
        }
    }
}

/// Restore the canvas's backdrop over `rect`: what a canvas's `clearRect`
/// reveals is the page behind it, so the pixels under the box as they stood
/// before the first op are copied back. `snap` is the snapshot's origin and
/// size in pixmap pixels (the box's bounds, integer-clipped).
fn restore_backdrop(
    pixmap: &mut Pixmap,
    backdrop: &[u8],
    snap: (i32, i32, usize, usize),
    rect: Rect,
) {
    let (ox, oy, snap_w, snap_h) = snap;
    if snap_w == 0 || snap_h == 0 {
        return;
    }
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    let x0 = (rect.x.floor() as i32).max(ox);
    let y0 = (rect.y.floor() as i32).max(oy);
    let x1 = ((rect.x + rect.w).ceil() as i32)
        .min(ox + snap_w as i32)
        .min(pw);
    let y1 = ((rect.y + rect.h).ceil() as i32)
        .min(oy + snap_h as i32)
        .min(ph);
    for py in y0.max(0)..y1 {
        for px in x0.max(0)..x1 {
            let src = ((py - oy) as usize * snap_w + (px - ox) as usize) * 4;
            let dst = ((py * pw + px) * 4) as usize;
            let data = pixmap.data_mut();
            data[dst..dst + 4].copy_from_slice(&backdrop[src..src + 4]);
        }
    }
}

/// Fill a rectangle in a solid colour.
fn painter_fill(pixmap: &mut Pixmap, rect: Rect, colour: Color) {
    if colour.a == 0 {
        return;
    }
    crate::fill_rect(pixmap, rect.x, rect.y, rect.w, rect.h, colour);
}

/// Outline a rectangle with `width`-thick sides in one colour.
fn stroke_rect_outline(pixmap: &mut Pixmap, rect: Rect, colour: Color, width: f32) {
    if colour.a == 0 || width <= 0.0 {
        return;
    }
    let sides = [
        (rect.x, rect.y, rect.w, width),
        (rect.x, rect.y + rect.h - width, rect.w, width),
        (rect.x, rect.y, width, rect.h),
        (rect.x + rect.w - width, rect.y, width, rect.h),
    ];
    for (x, y, w, h) in sides {
        crate::fill_rect(pixmap, x, y, w, h, colour);
    }
}

/// Fill the polygon `points` enclose (a scanline fan: the point sequence is
/// treated as its outline).
fn painter_fill_polygon(pixmap: &mut Pixmap, points: &[(f32, f32)], colour: Color) {
    if points.len() < 3 || colour.a == 0 {
        return;
    }
    // scanlines: for each pixel row the polygon spans, the crossings sorted
    // pairwise fill the spans between them
    let min_y = points.iter().fold(f32::MAX, |m, p| m.min(p.1));
    let max_y = points.iter().fold(f32::MIN, |m, p| m.max(p.1));
    let mut y = min_y.ceil() as i32;
    let last_y = max_y.floor() as i32;
    while y <= last_y {
        let fy = y as f32 + 0.5;
        let mut crossings: Vec<f32> = Vec::new();
        for (a, b) in points
            .iter()
            .zip(points.iter().skip(1).chain(points.first()))
        {
            let (y0, y1) = (a.1, b.1);
            if (y0 <= fy && y1 > fy) || (y1 <= fy && y0 > fy) {
                let t = (fy - y0) / (y1 - y0);
                crossings.push(a.0 + t * (b.0 - a.0));
            }
        }
        crossings.sort_by(|a, b| a.partial_cmp(b).unwrap());
        for pair in crossings.as_chunks::<2>().0 {
            let (x0, x1) = (pair[0], pair[1]);
            if x1 > x0 {
                painter_fill(
                    pixmap,
                    Rect {
                        x: x0,
                        y: y as f32,
                        w: x1 - x0,
                        h: 1.0,
                    },
                    colour,
                );
            }
        }
        y += 1;
    }
}

/// Stroke the polyline `points` in `colour`, `width` thick.
fn painter_stroke_polygon(pixmap: &mut Pixmap, points: &[(f32, f32)], colour: Color, width: f32) {
    if colour.a == 0 || width <= 0.0 {
        return;
    }
    for (a, b) in points.iter().zip(points.iter().skip(1)) {
        stroke_segment(pixmap, *a, *b, colour, width);
    }
}

/// One thick segment: the line's bounding run of pixel rows, the span each
/// row covers.
fn stroke_segment(pixmap: &mut Pixmap, a: (f32, f32), b: (f32, f32), colour: Color, width: f32) {
    let (ax, ay) = a;
    let (bx, by) = b;
    let dx = bx - ax;
    let dy = by - ay;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-6 {
        // a dot
        let r = width / 2.0;
        painter_fill(
            pixmap,
            Rect {
                x: ax - r,
                y: ay - r,
                w: width,
                h: width,
            },
            colour,
        );
        return;
    }
    // the segment's half-thickness across its normal
    let half = width / 2.0;
    let y0 = (ay.min(by) - half).ceil() as i32;
    let y1 = (ay.max(by) + half).floor() as i32;
    let x0 = (ax.min(bx) - half).ceil() as i32;
    let x1 = (ax.max(bx) + half).floor() as i32;
    for py in y0..=y1 {
        for px in x0..=x1 {
            // distance from the pixel centre to the segment
            let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
            let t = ((cx - ax) * dx + (cy - ay) * dy) / (len * len);
            let t = t.clamp(0.0, 1.0);
            let (qx, qy) = (ax + t * dx, ay + t * dy);
            let dist = ((cx - qx).powi(2) + (cy - qy).powi(2)).sqrt();
            if dist <= half {
                blend_pixel(pixmap, px, py, colour);
            }
        }
    }
}

/// Blend one pixel in a colour (a tiny helper for the canvas strokes).
fn blend_pixel(pixmap: &mut Pixmap, x: i32, y: i32, colour: Color) {
    let (w, h) = (pixmap.width() as i32, pixmap.height() as i32);
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let i = ((y * w + x) * 4) as usize;
    let data = pixmap.data_mut();
    let (sr, sg, sb, sa) = (colour.r, colour.g, colour.b, colour.a);
    let (dr, dg, db, da) = (data[i], data[i + 1], data[i + 2], data[i + 3]);
    let alpha = sa as u32;
    let inv = 255 - alpha;
    data[i] = ((sr as u32 * alpha + dr as u32 * inv) / 255) as u8;
    data[i + 1] = ((sg as u32 * alpha + dg as u32 * inv) / 255) as u8;
    data[i + 2] = ((sb as u32 * alpha + db as u32 * inv) / 255) as u8;
    data[i + 3] = (alpha + da as u32 * inv / 255) as u8;
}

/// A box's content, in the order CSS 2.1's Appendix E paints it: the
/// children that stack below it by `z-index`, then — at the content's own
/// level — the in-flow blocks in tree order, the floats, the lines and the
/// inline-blocks on them, and the positioned boxes; then the levels above.
fn paint_content(
    painter: &mut Painter,
    b: &LayoutBox,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    port_scroll: f32,
) {
    let mut order: Vec<usize> = (0..b.children.len()).collect();
    // a stable sort keeps the children of one level in tree order
    order.sort_by_key(|&i| b.children[i].z_index);
    // `partition_point` counts the elements its predicate is true for, so it
    // must be true for the levels below the content: the negative ones
    let below = order.partition_point(|&i| b.children[i].z_index < 0);
    let own_end = order.partition_point(|&i| b.children[i].z_index <= 0);
    let own = &order[below..own_end];
    let is_float = |c: &LayoutBox| c.style.float != Float::None;
    let is_inline =
        |c: &LayoutBox| matches!(c.style.display, Display::InlineBlock | Display::InlineTable);
    let is_positioned = |c: &LayoutBox| {
        matches!(
            c.style.position,
            Position::Relative | Position::Absolute | Position::Fixed | Position::Sticky
        )
    };
    fn paint_kept(
        painter: &mut Painter,
        b: &LayoutBox,
        pixmap: &mut Pixmap,
        scroll_y: f32,
        port_scroll: f32,
        own: &[usize],
        keep: impl Fn(&LayoutBox) -> bool,
    ) {
        for &i in own.iter().filter(|&&i| keep(&b.children[i])) {
            paint_child(painter, &b.children[i], pixmap, scroll_y, port_scroll);
        }
    }
    for &i in &order[..below] {
        paint_child(painter, &b.children[i], pixmap, scroll_y, port_scroll);
    }
    paint_kept(painter, b, pixmap, scroll_y, port_scroll, own, |c| {
        !is_float(c) && !is_inline(c) && !is_positioned(c)
    });
    paint_kept(painter, b, pixmap, scroll_y, port_scroll, own, is_float);
    for line in &b.all_lines {
        paint_line(painter, line, pixmap, scroll_y);
    }
    paint_kept(painter, b, pixmap, scroll_y, port_scroll, own, |c| {
        is_inline(c) && !is_positioned(c)
    });
    paint_kept(
        painter,
        b,
        pixmap,
        scroll_y,
        port_scroll,
        own,
        is_positioned,
    );
    for &i in &order[own_end..] {
        paint_child(painter, &b.children[i], pixmap, scroll_y, port_scroll);
    }
}

// --------------------------------------------------------------- gradients

/// Paint a `linear-gradient()` over a box: the line runs through its centre,
/// as long as the box is wide along it, and the stops are placed on it.
pub fn paint_gradient(
    pixmap: &mut Pixmap,
    rect: Rect,
    radius: f32,
    gradient: &LinearGradient,
    font_px: f32,
    clip: Rect,
) {
    let Rect { x, y, w, h } = rect;
    if !(w > 0.0 && h > 0.0) {
        return;
    }
    let radians = gradient.direction.degrees(w, h).to_radians();
    // the unit vector the gradient runs along (y grows downwards)
    let (dx, dy) = (radians.sin(), -radians.cos());
    let length = len(w, h, dx, dy);
    if length <= 0.0 {
        return;
    }
    // the line's start: half its length back from the centre
    let (sx, sy) = (
        x + w / 2.0 - dx * length / 2.0,
        y + h / 2.0 - dy * length / 2.0,
    );
    let stops = resolve_stops(gradient, length, font_px);
    let Some((x0, y0, x1, y1)) = clipped_span(pixmap, rect, clip) else {
        return;
    };
    let r = radius.min(w / 2.0).min(h / 2.0);
    let pw = pixmap.width() as i32;
    let data = pixmap.data_mut();
    for py in y0..y1 {
        for px in x0..x1 {
            let (fx, fy) = (px as f32 + 0.5, py as f32 + 0.5);
            if r > 0.5 && !inside_rounded(fx - x, fy - y, w, h, r) {
                continue;
            }
            let t = ((fx - sx) * dx + (fy - sy) * dy) / length;
            let color = color_at(&stops, t.clamp(0.0, 1.0));
            blend_over(data, ((py * pw + px) * 4) as usize, color, color.a as u32);
        }
    }
}

/// How long the gradient line is through a `w × h` box, along `(dx, dy)`.
fn len(w: f32, h: f32, dx: f32, dy: f32) -> f32 {
    (w * dx).abs() + (h * dy).abs()
}

/// Whether a point of the box, `fx` in and `fy` down from its corner, is
/// inside its rounded outline.
fn inside_rounded(fx: f32, fy: f32, w: f32, h: f32, r: f32) -> bool {
    let corner = |cx: f32, cy: f32| (fx - cx).powi(2) + (fy - cy).powi(2) <= r * r;
    (fx >= r || fy >= r || corner(r, r))
        && (fx <= w - r || fy >= r || corner(w - r, r))
        && (fx >= r || fy <= h - r || corner(r, h - r))
        && (fx <= w - r || fy <= h - r || corner(w - r, h - r))
}

/// The stops with a position each, as a fraction of the gradient line of
/// `length`: a percentage is of it, a length is from its start, and a stop
/// left unpositioned sits evenly between its positioned neighbours.
fn resolve_stops(gradient: &LinearGradient, length: f32, font_px: f32) -> Vec<(f32, Color)> {
    let position = |l: &uf_css::Length| match l.1 {
        uf_css::LengthUnit::Percent => l.0 / 100.0,
        _ => l.resolve(font_px, 16.0, 0.0) / length,
    };
    let mut stops: Vec<(Option<f32>, Color)> = gradient
        .stops
        .iter()
        .map(|s| (s.position.as_ref().map(position), s.color))
        .collect();
    let Some(first) = stops.iter().position(|(p, _)| p.is_some()) else {
        // none is positioned: evenly spaced from end to end
        let step = 1.0 / (stops.len() - 1) as f32;
        return stops
            .iter()
            .enumerate()
            .map(|(i, (_, c))| (i as f32 * step, *c))
            .collect();
    };
    let last = stops
        .iter()
        .rposition(|(p, _)| p.is_some())
        .unwrap_or(first);
    let mut i = 0;
    while i < stops.len() {
        if stops[i].0.is_some() {
            i += 1;
            continue;
        }
        // a run of unpositioned stops ...
        let (start, mut end) = (i, i);
        while end < stops.len() && stops[end].0.is_none() {
            end += 1;
        }
        // ... up to the start, past the end, or between two positioned ones
        let (from, to) = match (start > first, end - 1 < last) {
            (false, _) => (0.0, 0.0),
            (_, true) => (1.0, 1.0),
            _ => (stops[start - 1].0.unwrap(), stops[end].0.unwrap()),
        };
        let gaps = (end - start + 1) as f32;
        for k in 0..end - start {
            stops[start + k].0 = Some(from + (to - from) * (k + 1) as f32 / gaps);
        }
        i = end;
    }
    // never decreasing, as a browser places them
    let mut previous = 0.0;
    stops
        .into_iter()
        .map(|(p, c)| {
            let p = p.unwrap_or(previous).max(previous);
            previous = p;
            (p, c)
        })
        .collect()
}

/// The colour of the gradient at `t` of its line, between the stops around it.
fn color_at(stops: &[(f32, Color)], t: f32) -> Color {
    let mut previous = stops[0];
    for &(position, color) in stops {
        if t <= position {
            let span = position - previous.0;
            // where `t` sits between the two stops; a hard edge if they coincide
            let k = if span > 0.0 {
                ((t - previous.0) / span).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * k).round() as u8;
            return Color::rgba(
                mix(previous.1.r, color.r),
                mix(previous.1.g, color.g),
                mix(previous.1.b, color.b),
                mix(previous.1.a, color.a),
            );
        }
        previous = (position, color);
    }
    stops[stops.len() - 1].1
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

/// What painting the properties this engine gained puts on the page.
#[cfg(test)]
mod css_paint_tests {
    use super::*;
    use uf_dom::{append_child, append_text, Node, NodeKind, NodeRef};
    use uf_layout::LayoutBox;

    const RED: Color = Color::rgb(255, 0, 0);
    const BLUE: Color = Color::rgb(0, 0, 255);
    const YELLOW: Color = Color::rgb(255, 255, 0);

    fn styled(tag: &str, style: &str) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            e.set_attr("style", style);
        }
        n
    }

    /// An element with attributes.
    fn with_attrs(tag: &str, attrs: &[(&str, &str)]) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            for (k, v) in attrs {
                e.set_attr(k, v);
            }
        }
        n
    }

    #[test]
    fn an_svg_paints_its_picture() {
        // a green triangle on a red circle, from a viewBox that has to be
        // fitted into the box the layout gives the element
        let svg = with_attrs(
            "svg",
            &[
                ("viewBox", "0 0 20 10"),
                (
                    "style",
                    "display: block; width: 40px; height: 20px; margin: 0",
                ),
                ("fill", "red"),
            ],
        );
        append_child(
            &svg,
            with_attrs(
                "circle",
                &[
                    ("cx", "5"),
                    ("cy", "5"),
                    ("r", "5"),
                    ("fill", "rgb(200, 0, 0)"),
                ],
            ),
        );
        append_child(
            &svg,
            with_attrs(
                "polygon",
                &[("points", "10,0 20,0 20,10"), ("fill", "rgb(0, 180, 0)")],
            ),
        );
        append_child(
            &svg,
            with_attrs(
                "line",
                &[
                    ("x1", "0"),
                    ("y1", "1"),
                    ("x2", "4"),
                    ("y2", "1"),
                    ("stroke", "blue"),
                    ("stroke-width", "2"),
                ],
            ),
        );
        let (r, pm) = render(&[&svg], "body{margin:0}", 60, 40);
        let box_ = &r.root.as_ref().unwrap().children[0].children[0];
        let at = box_.border_box();
        assert!(
            (at.w - 40.0).abs() < 0.1 && (at.h - 20.0).abs() < 0.1,
            "{at:?}"
        );
        let px = |x: i32, y: i32| pixel(&pm, x, y);
        // the circle, scaled ×2: centre at (10, 10), radius 10
        assert!(
            near(px(10, 10), Color::rgb(200, 0, 0), 12),
            "{:?}",
            px(10, 10)
        );
        // the triangle fills its corner
        assert!(
            near(px(38, 2), Color::rgb(0, 180, 0), 12),
            "{:?}",
            px(38, 2)
        );
        // outside the circle (its centre scales to (10, 10), radius 10) and
        // out of the triangle's corner: white
        assert_eq!(px(2, 18), rgba(Color::WHITE));
        // the stroked line: blue at its middle, two pixels tall
        assert!(near(px(4, 2), BLUE, 60), "{:?}", px(4, 2));
    }

    fn with_text(node: &NodeRef, text: &str) -> NodeRef {
        append_text(node, text);
        node.clone()
    }

    /// Lay `body`'s children out under `css` at 1x and paint them on white:
    /// (the layout, the page).
    fn render(body: &[&NodeRef], css: &str, width: u32, height: u32) -> (LayoutResult, Pixmap) {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body_box = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body_box.clone());
        for c in body {
            append_child(&body_box, (*c).clone());
        }
        let sheet = uf_css::Stylesheet::parse(css);
        let mut text = TextSystem::new();
        let result = uf_layout::layout(
            &doc,
            &[&sheet],
            width as f32,
            height as f32,
            1.0,
            &mut text,
            &HashMap::new(),
        );
        let mut pixmap = Pixmap::new(width, height).expect("pixmap");
        paint(
            &result,
            &mut pixmap,
            0.0,
            Color::WHITE,
            &ImageStore::new(),
            &mut text,
        );
        (result, pixmap)
    }

    fn pixel(pixmap: &Pixmap, x: i32, y: i32) -> [u8; 4] {
        let i = ((y * pixmap.width() as i32 + x) * 4) as usize;
        pixmap.data()[i..i + 4].try_into().unwrap()
    }

    /// A CSS colour as the opaque premultiplied RGBA8 the pixmap stores.
    fn rgba(c: Color) -> [u8; 4] {
        [c.r, c.g, c.b, c.a]
    }

    fn count(pixmap: &Pixmap, is: impl Fn([u8; 4]) -> bool) -> usize {
        pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| is(**px))
            .count()
    }

    /// The box laid out for `node`, searched in the scrolling tree.
    fn box_of<'a>(r: &'a LayoutResult, node: &NodeRef) -> Option<&'a LayoutBox> {
        let id = node.borrow().id;
        let mut found = None;
        r.root.as_ref()?.walk(&mut |b| {
            if b.node_id == id {
                found = Some(b);
            }
        });
        found
    }

    /// Dark pixels: text and its decorations.
    fn dark(px: [u8; 4]) -> bool {
        px[0] < 96 && px[1] < 96 && px[2] < 96
    }

    #[test]
    fn inline_background_paints_behind_the_words() {
        // <p>aa <span style="background: yellow">bb cc</span> dd</p>
        let span = with_text(&styled("span", "background: yellow"), "bb cc");
        let p = Node::element("p");
        append_text(&p, "aa ");
        append_child(&p, span);
        append_text(&p, " dd");
        let (r, pm) = render(&[&p], "", 400, 200);
        let para = box_of(&r, &p).unwrap();
        let line = &para.all_lines[0];
        let runs: Vec<(f32, f32)> = line.runs.iter().map(|r| (r.x, r.width)).collect();
        assert_eq!(runs.len(), 4);
        // yellow behind both words of the span ...
        assert!(
            count(&pm, |px| px == rgba(YELLOW)) > 100,
            "a yellow background"
        );
        let top = (line.y + 1.0).round() as i32; // above the glyphs, inside the line box
        for i in [1, 2] {
            let x = (runs[i].0 + runs[i].1 / 2.0).round() as i32;
            assert_eq!(pixel(&pm, x, top), rgba(YELLOW), "over word {i}");
        }
        // ... and over the span's own space, but not past its end
        let between = (runs[1].0 + runs[1].1 + 1.0).round() as i32;
        assert_eq!(
            pixel(&pm, between, top),
            rgba(YELLOW),
            "the span's inner space"
        );
        let after = (runs[2].0 + runs[2].1 + 3.0).round() as i32;
        assert_eq!(pixel(&pm, after, top), rgba(Color::WHITE), "after the span");
        // ... behind the glyphs themselves: the span's words are still black
        let (x0, x1) = (runs[1].0.floor() as i32, runs[1].1.ceil() as i32);
        let (y0, y1) = (line.y.ceil() as i32, (line.y + line.height).floor() as i32);
        let glyph = |pm: &Pixmap| {
            (y0..y1)
                .flat_map(|y| (x0..x0 + x1).map(move |x| (x, y)))
                .filter(|(x, y)| dark(pixel(pm, *x, *y)))
                .count()
        };
        assert!(glyph(&pm) > 10, "the word is painted over its background");
        // without the span there is no yellow
        let plain = with_text(&Node::element("p"), "aa bb cc dd");
        let (_, pm) = render(&[&plain], "", 400, 200);
        assert_eq!(count(&pm, |px| px == rgba(YELLOW)), 0);
    }

    #[test]
    fn inline_background_covers_every_line_of_a_wrapped_span() {
        // a span too long for the line: it wraps, and is highlighted on each line
        let span = with_text(
            &styled("span", "background: yellow"),
            "lorem ipsum dolor sit amet consectetur",
        );
        let p = styled("p", "width: 120px");
        append_child(&p, span);
        let (r, pm) = render(&[&p], "", 400, 200);
        let lines = &box_of(&r, &p).unwrap().all_lines;
        assert!(lines.len() > 1, "the span wraps");
        for (i, line) in lines.iter().enumerate() {
            let run = line.runs.first().unwrap();
            let x = (run.x + run.width / 2.0).round() as i32;
            let y = (line.y + 1.0).round() as i32;
            assert_eq!(pixel(&pm, x, y), rgba(YELLOW), "line {i}");
        }
    }

    #[test]
    fn mark_is_highlighted() {
        let p = Node::element("p");
        append_text(&p, "plain ");
        append_child(&p, with_text(&Node::element("mark"), "marked"));
        let (_, pm) = render(&[&p], "", 400, 200);
        assert!(count(&pm, |px| px == rgba(YELLOW)) > 20, "<mark> is yellow");
    }

    /// Whether `px` is `c` in every channel, give or take `tol`.
    fn near(px: [u8; 4], c: Color, tol: i32) -> bool {
        [(px[0], c.r), (px[1], c.g), (px[2], c.b), (px[3], c.a)]
            .iter()
            .all(|(a, b)| (*a as i32 - *b as i32).abs() <= tol)
    }

    /// The corners of a box's border box as pixel coordinates:
    /// (left, top, one past the right, one past the bottom).
    fn corners(bb: Rect) -> (i32, i32, i32, i32) {
        (
            bb.x as i32,
            bb.y as i32,
            (bb.x + bb.w) as i32,
            (bb.y + bb.h) as i32,
        )
    }

    #[test]
    fn linear_gradient_runs_across_the_box() {
        // left to right: red fades into blue over the width
        let div = styled(
            "div",
            "width: 200px; height: 50px; background: linear-gradient(to right, red, blue)",
        );
        let (r, pm) = render(&[&div], "", 400, 200);
        let (left, top, right, _) = corners(box_of(&r, &div).unwrap().border_box());
        let mid = top + 25;
        assert!(
            near(pixel(&pm, left, mid), RED, 4),
            "{:?}",
            pixel(&pm, left, mid)
        );
        assert!(near(pixel(&pm, right - 1, mid), BLUE, 4));
        // halfway is an even mix
        let half = pixel(&pm, left + 100, mid);
        assert!(near(half, Color::rgb(127, 0, 128), 2), "{half:?}");
        // an angle of 180deg points down the box
        let div = styled(
            "div",
            "width: 50px; height: 100px; background: linear-gradient(180deg, red, blue)",
        );
        let (r, pm) = render(&[&div], "", 400, 200);
        let bb = box_of(&r, &div).unwrap().border_box();
        let x = (bb.x + bb.w / 2.0) as i32;
        assert!(near(pixel(&pm, x, bb.y as i32), RED, 4));
        assert!(near(pixel(&pm, x, (bb.y + bb.h) as i32 - 1), BLUE, 4));
        // two stops at one position make a hard edge
        let div = styled(
            "div",
            "width: 200px; height: 50px; background: linear-gradient(to right, red 50%, blue 50%)",
        );
        let (r, pm) = render(&[&div], "", 400, 200);
        let bb = box_of(&r, &div).unwrap().border_box();
        let (left, _, _, _) = corners(bb);
        let mid = (bb.y + bb.h / 2.0) as i32;
        assert_eq!(pixel(&pm, left + 99, mid), rgba(RED));
        assert_eq!(pixel(&pm, left + 100, mid), rgba(BLUE));
        // a gradient is cut off by an `overflow` ancestor like any background
        let div = styled(
            "div",
            "width: 200px; height: 50px; background: linear-gradient(to right, red, blue)",
        );
        let win = styled("div", "overflow: hidden; width: 100px; height: 50px");
        append_child(&win, div.clone());
        let (r, pm) = render(&[&win], "", 400, 200);
        let clip = box_of(&r, &win).unwrap().clip.expect("a clip rect");
        let y = (clip.y + clip.h / 2.0) as i32;
        assert!(near(
            pixel(&pm, (clip.x + clip.w) as i32 - 1, y),
            Color::rgb(127, 0, 128),
            2
        ));
        assert_eq!(pixel(&pm, (clip.x + clip.w) as i32, y), rgba(Color::WHITE));
    }

    #[test]
    fn overflow_cuts_content_off_at_the_padding_box() {
        // a 100x40 window on a 200x200 red sheet
        let sheet = styled("div", "width: 200px; height: 200px; background: red");
        let win = styled("div", "overflow: hidden; width: 100px; height: 40px");
        append_child(&win, sheet.clone());
        let (r, pm) = render(&[&win], "", 400, 200);
        let clip = box_of(&r, &win).unwrap().clip.expect("a clip rect");
        assert_eq!((clip.w, clip.h), (100.0, 40.0));
        let (x, y, right, bottom) = corners(clip);
        assert_eq!(pixel(&pm, x, y), rgba(RED), "the window's corner");
        assert_eq!(
            pixel(&pm, right - 1, bottom - 1),
            rgba(RED),
            "its far corner"
        );
        // one step outside, on every side: the page
        for (ox, oy) in [
            (x - 1, y + 20),
            (right, y + 20),
            (x + 50, y - 1),
            (x + 50, bottom),
        ] {
            assert_eq!(pixel(&pm, ox, oy), rgba(Color::WHITE), "({ox}, {oy})");
        }
        assert_eq!(
            count(&pm, |px| px == rgba(RED)),
            100 * 40,
            "exactly the window"
        );
        // ... the same window, scrolled 30px up: the clip moves with the page
        let mut pm = Pixmap::new(400, 200).unwrap();
        paint(
            &r,
            &mut pm,
            30.0,
            Color::WHITE,
            &ImageStore::new(),
            &mut TextSystem::new(),
        );
        let shown = (bottom - 30 - (y - 30).max(0)) as usize;
        assert_eq!(
            count(&pm, |px| px == rgba(RED)),
            100 * shown,
            "the part still in view"
        );
        if shown > 0 {
            assert_eq!(pixel(&pm, x + 50, shown as i32 - 1), rgba(RED));
        }
        assert_eq!(pixel(&pm, x + 50, shown as i32), rgba(Color::WHITE));

        // the window's own border is outside the clip, so it is not cut off
        let win = styled(
            "div",
            "overflow: hidden; border: 5px solid blue; width: 90px; height: 30px",
        );
        append_child(&win, sheet);
        let (r, pm) = render(&[&win], "", 400, 200);
        let clip = box_of(&r, &win).unwrap().clip.expect("a clip rect");
        assert_eq!((clip.w, clip.h), (90.0, 30.0));
        let (x, y) = (clip.x as i32, clip.y as i32);
        assert_eq!(pixel(&pm, x + 45, y + 15), rgba(RED), "inside");
        for (ox, oy) in [
            (x - 3, y + 15),
            (x + 90 + 2, y + 15),
            (x + 45, y - 3),
            (x + 45, y + 30 + 2),
        ] {
            assert_eq!(pixel(&pm, ox, oy), rgba(BLUE), "the border at ({ox}, {oy})");
        }
        assert_eq!(
            pixel(&pm, x - 6, y + 15),
            rgba(Color::WHITE),
            "past the border"
        );

        // text beyond the window is cut off too
        let late = with_text(&styled("p", "margin-top: 60px"), "HHHHHHHH");
        let win = styled("div", "overflow: auto; width: 100px; height: 40px");
        append_child(&win, late.clone());
        let (_, pm) = render(&[&win], "", 400, 200);
        assert_eq!(count(&pm, dark), 0, "nothing of the text shows");
        let open = styled("div", "width: 100px; height: 40px");
        append_child(&open, late);
        let (_, pm) = render(&[&open], "", 400, 200);
        assert!(count(&pm, dark) > 10, "without `overflow` it does");
    }

    #[test]
    fn a_scroll_container_moves_its_content_and_keeps_it_clipped() {
        // a 100x40 window on a red half and a blue half, 100 tall each
        let red = styled("div", "width: 200px; height: 100px; background: red");
        let blue = styled("div", "width: 200px; height: 100px; background: blue");
        let win = styled("div", "overflow: auto; width: 100px; height: 40px");
        append_child(&win, red);
        append_child(&win, blue);
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body_box = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body_box.clone());
        append_child(&body_box, win.clone());
        let sheet = uf_css::Stylesheet::parse("");
        let mut text = TextSystem::new();
        let mut r = uf_layout::layout(
            &doc,
            &[&sheet],
            400.0,
            200.0,
            1.0,
            &mut text,
            &HashMap::new(),
        );
        let clip = box_of(&r, &win).unwrap().clip.expect("a clip rect");
        let (x, y, _, bottom) = corners(clip);
        let win_id = win.borrow().id;
        let paint_now = |r: &LayoutResult, pm: &mut Pixmap| {
            paint(
                r,
                pm,
                0.0,
                Color::WHITE,
                &ImageStore::new(),
                &mut TextSystem::new(),
            );
        };
        let top = (clip.y + 5.0) as i32;

        // unscrolled: the red half
        let mut pm = Pixmap::new(400, 200).unwrap();
        paint_now(&r, &mut pm);
        assert_eq!(
            pixel(&pm, x + 50, top),
            rgba(RED),
            "{:?}",
            pixel(&pm, x + 50, top)
        );
        assert_eq!(
            count(&pm, |px| px == rgba(RED)),
            100 * 40,
            "only what the window shows"
        );
        assert_eq!(
            count(&pm, |px| px == rgba(BLUE)),
            0,
            "the blue half is below the edge"
        );

        // scrolled 110: the blue half, moved up into the window
        r.scrolls.insert(win_id, 110.0);
        let mut pm = Pixmap::new(400, 200).unwrap();
        paint_now(&r, &mut pm);
        assert_eq!(
            pixel(&pm, x + 50, top),
            rgba(BLUE),
            "{:?}",
            pixel(&pm, x + 50, top)
        );
        assert_eq!(pixel(&pm, x + 50, bottom - 2), rgba(BLUE));
        assert_eq!(
            count(&pm, |px| px == rgba(BLUE)),
            100 * 40,
            "clipped to the window"
        );
        assert_eq!(count(&pm, |px| px == rgba(RED)), 0);
        // and nothing of it outside the window
        assert_eq!(pixel(&pm, x + 50, bottom + 3), rgba(Color::WHITE));
        assert_eq!(pixel(&pm, x + 50, y - 2), rgba(Color::WHITE));
    }

    #[test]
    fn children_stack_by_z_index_and_tree_order() {
        // a 60x60 sheet at `left` in the parent's top-left corner
        let sheet = |left: u32, color: &str, z: &str| {
            styled(
                "div",
                &format!(
                    "position: absolute; left: {left}px; top: 0; width: 60px; height: 60px; background: {color}; {z}"
                ),
            )
        };
        let with = |kids: &[&NodeRef]| {
            let p = styled("div", "position: relative; width: 100px; height: 100px");
            for k in kids {
                append_child(&p, (*k).clone());
            }
            p
        };
        // 30px down, in the middle of the sheets ...
        let over = |p: &NodeRef, dx: i32| -> (Pixmap, i32, i32, usize) {
            let (r, pm) = render(&[p], "", 400, 200);
            let bb = box_of(&r, p).unwrap().rect;
            // ... and the dark pixels of the parent's first 60 rows
            let darks = (bb.y as i32..bb.y as i32 + 60)
                .flat_map(|y| (bb.x as i32..bb.x as i32 + 60).map(move |x| (x, y)))
                .filter(|(x, y)| dark(pixel(&pm, *x, *y)))
                .count();
            (pm, bb.x as i32 + dx, bb.y as i32 + 30, darks)
        };
        // the later of two sheets at one level wins
        let p = with(&[&sheet(0, "red", ""), &sheet(20, "blue", "")]);
        let (pm, x, y, _) = over(&p, 40);
        assert_eq!(pixel(&pm, x, y), rgba(BLUE));
        // ... unless the earlier one is raised
        let p = with(&[
            &sheet(0, "red", "z-index: 2"),
            &sheet(20, "blue", "z-index: 1"),
        ]);
        let (pm, x, y, _) = over(&p, 40);
        assert_eq!(pixel(&pm, x, y), rgba(RED));
        // a negative level goes under a level of 0
        let p = with(&[&sheet(0, "red", ""), &sheet(20, "blue", "z-index: -1")]);
        let (pm, x, y, _) = over(&p, 40);
        assert_eq!(pixel(&pm, x, y), rgba(RED));
        let (pm, x, y, _) = over(&p, 70);
        assert_eq!(pixel(&pm, x, y), rgba(BLUE), "where only the low sheet is");
        // ... and under the parent's own text, which a level of 0 covers
        let texted = |z: &str| {
            let p = with(&[&sheet(0, "red", z)]);
            with_text(&p, "HHHH");
            p
        };
        let (_, _, _, darks) = over(&texted("z-index: -1"), 0);
        assert!(darks > 10, "the text shows over a negative level");
        let (pm, _, _, darks) = over(&texted(""), 0);
        assert_eq!(darks, 0, "a sheet at level 0 covers the text");
        assert_eq!(count(&pm, |px| px == rgba(RED)), 60 * 60);
    }

    #[test]
    fn a_sticky_box_is_painted_where_the_scroll_has_put_it() {
        // <div style="height: 300px"/><div style="position: sticky; top: 0; height: 30px; background: red"/>
        // <div style="height: 400px"/>
        let bar = styled(
            "div",
            "position: sticky; top: 0; height: 30px; width: 100px; background: red",
        );
        let parts = [
            styled("div", "height: 300px"),
            bar.clone(),
            styled("div", "height: 400px"),
        ];
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for p in &parts {
            append_child(&body, p.clone());
        }
        let mut text = TextSystem::new();
        let r = uf_layout::layout(&doc, &[], 200.0, 500.0, 1.0, &mut text, &HashMap::new());
        let paint_at = |scroll: f32| {
            let mut pm = Pixmap::new(200, 500).unwrap();
            paint(
                &r,
                &mut pm,
                scroll,
                Color::WHITE,
                &ImageStore::new(),
                &mut TextSystem::new(),
            );
            pm
        };
        let red_rows = |pm: &Pixmap| {
            (0..500)
                .filter(|&y| near(pixel(pm, 50, y), RED, 0))
                .collect::<Vec<i32>>()
        };
        // unscrolled: where it is laid out, below the body's margin and the spacer
        let rows = red_rows(&paint_at(0.0));
        assert_eq!((rows[0], rows.len()), (308, 30), "at {rows:?}");
        // scrolled past it: stuck to the top of the page area
        let rows = red_rows(&paint_at(400.0));
        assert_eq!((rows[0], rows.len()), (0, 30), "at {rows:?}");
        // just reaching the top: still where it was laid out
        let rows = red_rows(&paint_at(200.0));
        assert_eq!(rows[0], 108, "at {rows:?}");
    }

    #[test]
    fn hidden_boxes_keep_their_space_and_paint_nothing() {
        // <div style="visibility: hidden; width: 100px; height: 40px; background: red">text</div>
        let hidden = with_text(
            &styled(
                "div",
                "visibility: hidden; width: 100px; height: 40px; background: red",
            ),
            "text",
        );
        let after = styled("div", "width: 100px; height: 20px; background: blue");
        let (r, pm) = render(&[&hidden, &after], "", 400, 200);
        assert_eq!(count(&pm, |px| near(px, RED, 0)), 0);
        assert_eq!(count(&pm, dark), 0, "no text either");
        // ... and what follows it sits below the space it keeps
        let (h, a) = (box_of(&r, &hidden).unwrap(), box_of(&r, &after).unwrap());
        assert!((a.rect.y - h.border_box().y - 40.0).abs() < 0.01);
        assert_eq!(count(&pm, |px| near(px, BLUE, 0)), 100 * 20);
        // `visibility: collapse` hides the same way
        let collapsed = styled(
            "div",
            "visibility: collapse; width: 100px; height: 40px; background: red",
        );
        let (_, pm) = render(&[&collapsed], "", 400, 200);
        assert_eq!(count(&pm, |px| near(px, RED, 0)), 0);

        // what says `visible` inside a hidden box is painted after all
        let green = Color::rgb(0, 128, 0);
        let hidden = styled(
            "div",
            "visibility: hidden; width: 100px; height: 40px; background: red",
        );
        append_child(
            &hidden,
            styled(
                "div",
                "visibility: visible; width: 20px; height: 20px; background: green",
            ),
        );
        let (_, pm) = render(&[&hidden], "", 400, 200);
        assert_eq!(
            count(&pm, |px| near(px, RED, 0)),
            0,
            "the hidden box itself"
        );
        assert_eq!(
            count(&pm, |px| near(px, green, 0)),
            20 * 20,
            "the child that opted back in"
        );
        // a hidden inline element's word keeps its room and paints nothing:
        // the line reads exactly like one without it
        let with_hidden = Node::element("p");
        append_text(&with_hidden, "aa ");
        let span = styled("span", "visibility: hidden");
        append_text(&span, "HHHH");
        append_child(&with_hidden, span);
        let plain = with_text(&Node::element("p"), "aa");
        let (_, a) = render(&[&with_hidden], "", 400, 200);
        let (_, b) = render(&[&plain], "", 400, 200);
        assert_eq!(count(&a, dark), count(&b, dark));
    }

    /// How large a share of a run's width is dark on one row of the page.
    fn dark_share(pm: &Pixmap, run: (f32, f32), y: i32) -> f32 {
        let (x0, x1) = (run.0.ceil() as i32, (run.0 + run.1).floor() as i32);
        let columns = (x1 - x0).max(1);
        (x0..x1).filter(|x| dark(pixel(pm, *x, y))).count() as f32 / columns as f32
    }

    #[test]
    fn decorations_paint_underline_and_line_through() {
        let (plain, struck, underlined) = (
            with_text(&Node::element("p"), "HHHHHHHH"),
            with_text(&styled("p", "text-decoration: line-through"), "HHHHHHHH"),
            with_text(&styled("p", "text-decoration: underline"), "HHHHHHHH"),
        );
        let (r, flat) = render(&[&plain], "", 400, 200);
        let line = &box_of(&r, &plain).unwrap().all_lines[0];
        let run = (line.runs[0].x, line.runs[0].width);
        let baseline = (line.y + line.baseline).round() as i32;
        // a line-through crosses the middle of the letters: a row that is
        // mostly gaps in plain text is a solid stroke
        let strike_row = baseline - (0.3_f32 * 16.0 + 0.6).round() as i32;
        assert!(
            dark_share(&flat, run, strike_row) < 0.5,
            "plain text has gaps"
        );
        let (_, pm) = render(&[&struck], "", 400, 200);
        assert!(
            dark_share(&pm, run, strike_row) > 0.95,
            "the strike is a solid line: {}",
            dark_share(&pm, run, strike_row)
        );
        // ... and only on that row: the row above it is as plain as ever
        assert!(dark_share(&pm, run, strike_row - 4) < 0.5);
        // an underline lies below the baseline
        let under_row = baseline + 2;
        assert!(
            dark_share(&flat, run, under_row) < 0.5,
            "nothing under plain text"
        );
        let (_, pm) = render(&[&underlined], "", 400, 200);
        assert!(
            dark_share(&pm, run, under_row) > 0.95,
            "the underline is solid"
        );
        // `none` paints neither
        let off = with_text(
            &styled(
                "p",
                "text-decoration: line-through underline; text-decoration: none",
            ),
            "HHHHHHHH",
        );
        let (_, pm) = render(&[&off], "", 400, 200);
        assert!(dark_share(&pm, run, strike_row) < 0.5 && dark_share(&pm, run, under_row) < 0.5);
        // the UA sheet's <s> and <u>, in a paragraph so they sit on the rows measured above
        let (s, u) = (
            with_text(&Node::element("s"), "HHHHHHHH"),
            with_text(&Node::element("u"), "HHHHHHHH"),
        );
        let (sp, up) = (Node::element("p"), Node::element("p"));
        append_child(&sp, s);
        append_child(&up, u);
        let (_, pm) = render(&[&sp], "", 400, 200);
        assert!(
            dark_share(&pm, run, strike_row) > 0.95,
            "<s> is struck through"
        );
        let (_, pm) = render(&[&up], "", 400, 200);
        assert!(dark_share(&pm, run, under_row) > 0.95, "<u> is underlined");
        // a decoration follows a raised run
        let sup = with_text(&styled("sup", "text-decoration: underline"), "HHHHHHHH");
        let sup_p = Node::element("p");
        append_child(&sup_p, sup.clone());
        let (r, pm) = render(&[&sup_p], "", 400, 200);
        // `sup` is smaller: its run is narrower; measure what it covers
        let line = &box_of(&r, &sup_p).unwrap().all_lines[0];
        let sup_run = (line.runs[0].x, line.runs[0].width);
        let shift = line.runs[0].run.inline().shift.round() as i32;
        assert!(shift > 0, "sup is raised");
        let strut = (line.y + line.baseline).round() as i32;
        // the underline hangs below the run's own, raised baseline ...
        assert!(
            dark_share(&pm, sup_run, strut - shift + 2) > 0.9,
            "underlined where the run sits"
        );
        // ... and only there: not below the baseline the rest of the line sits on
        assert!(
            dark_share(&pm, sup_run, strut + 2) < 0.5,
            "not also on the unraised baseline"
        );
    }

    #[test]
    fn paint_keeps_up_with_a_full_page() {
        // a page of the kinds real pages are made of: a long text column,
        // a flex row of cards, a table, an svg and a positioned badge — laid
        // out once and painted 20 times. Paint is the frame budget: it has
        // to stay well under a 60 Hz frame per pass even unoptimized.
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        let style = |tag: &str, css: &str, text: &str| {
            let n = Node::element(tag);
            if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
                e.set_attr("style", css);
            }
            append_text(&n, text);
            append_child(&body, n.clone());
            n
        };
        for i in 0..12 {
            style(
                "p",
                "margin: 4px 12px",
                &format!(
                    "Paragraph {i} of a long column, with several words per line that wrap around."
                ),
            );
        }
        let row = Node::element("div");
        if let NodeKind::Element(e) = &mut row.borrow_mut().kind {
            e.set_attr("style", "display: flex; gap: 8px; margin: 8px 12px");
        }
        for i in 0..4 {
            let card = Node::element("div");
            if let NodeKind::Element(e) = &mut card.borrow_mut().kind {
                e.set_attr(
                    "style",
                    "flex: 1; padding: 8px; background: #eef; border: 1px solid #ccd",
                );
            }
            append_text(&card, &format!("card {i}"));
            append_child(&row, card);
        }
        append_child(&body, row);
        let table = Node::element("table");
        for _ in 0..6 {
            let tr = Node::element("tr");
            for c in 0..3 {
                let td = Node::element("td");
                if let NodeKind::Element(e) = &mut td.borrow_mut().kind {
                    e.set_attr("style", "border: 1px solid #ddd; padding: 2px 8px");
                }
                append_text(&td, &format!("cell {c}"));
                append_child(&tr, td);
            }
            append_child(&table, tr);
        }
        append_child(&body, table);
        let svg = Node::element("svg");
        if let NodeKind::Element(e) = &mut svg.borrow_mut().kind {
            e.set_attr("viewBox", "0 0 24 24");
            e.set_attr("width", "24");
            e.set_attr("height", "24");
            e.set_attr("fill", "#2a6fdb");
        }
        append_child(&svg, {
            let circle = Node::element("circle");
            if let NodeKind::Element(e) = &mut circle.borrow_mut().kind {
                e.set_attr("cx", "12");
                e.set_attr("cy", "12");
                e.set_attr("r", "9");
            }
            circle
        });
        append_child(&body, svg);
        style(
            "div",
            "position: absolute; top: 4px; right: 4px; background: red; padding: 2px",
            "badge",
        );

        let mut text = TextSystem::new();
        let result = uf_layout::layout(
            &doc,
            &[&uf_css::Stylesheet::parse("")],
            800.0,
            600.0,
            1.0,
            &mut text,
            &HashMap::new(),
        );
        let mut pixmap = Pixmap::new(800, 600).expect("pixmap");
        let images = ImageStore::new();
        // first pass, then the timed ones (the word cache warms up)
        paint(&result, &mut pixmap, 0.0, Color::WHITE, &images, &mut text);
        let passes = 20;
        let started = std::time::Instant::now();
        for scroll in 0..passes {
            paint(
                &result,
                &mut pixmap,
                scroll as f32,
                Color::WHITE,
                &images,
                &mut text,
            );
        }
        let per_pass = started.elapsed().as_millis() as f64 / passes as f64;
        eprintln!("paint: {per_pass:.2} ms/pass over {passes} passes");
        // a generous ratchet: paint must stay well under a 60 Hz frame
        assert!(
            per_pass < 16.0,
            "paint takes {per_pass:.2} ms/pass — over the frame budget"
        );
    }
}
