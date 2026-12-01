//! The `<canvas>` element's 2D commands, replayed into pixels.
//!
//! Each draw ([`CanvasOp`]) carries the state it was made under. The job here
//! is to put its geometry where the canvas's box is, and paint it with its
//! style. Shapes are rasterized by tiny-skia — antialiased, by the right fill
//! rule, with the spec's caps, joins and dashes — into a coverage layer the
//! size of their device bounds, and the layer is composited once through the
//! clip. So a translucent stroke does not darken at its own joints, a
//! gradient can be evaluated per pixel, and nothing lands outside the canvas:
//! a canvas is its own bitmap, and everything it draws is cut off at its
//! edge.
//!
//! A `clearRect` puts back the pixels that were under the canvas before it
//! drew anything: what it clears to is the page behind it.

use std::rc::Rc;

use tiny_skia::{FillRule, Mask, Pixmap, Stroke, StrokeDash, Transform};
use uf_css::Color;
use uf_layout::{
    CanvasCommands, CanvasLineCap, CanvasLineJoin, CanvasOp, CanvasState, CanvasTextBaseline,
    ClipRegion, Matrix, PaintStyle, Path, Rect,
};
use uf_text::TextSystem;

use super::{blend_over, clipped_span};

/// Paint what `canvas`'s 2D context was told to draw, into its box's padding
/// area `into` (document coordinates) and under `clip` (what the ancestors'
/// overflow leaves open). `own` is the canvas's pixel size — its `width` and
/// `height` attributes — that canvas px are scaled to the box from.
pub(crate) fn paint_canvas(
    canvas: &CanvasCommands,
    own: Option<(f32, f32)>,
    into: &Rect,
    scroll_y: f32,
    clip: Rect,
    pixmap: &mut Pixmap,
    text: &mut TextSystem,
) {
    if canvas.is_empty() || into.w <= 0.0 || into.h <= 0.0 {
        return;
    }
    let Some((x0, y0, x1, y1)) = clipped_span(pixmap, *into, clip) else {
        return;
    };
    // canvas px -> device px: the box's content size over the canvas's own
    let (sx, sy) = own
        .map(|(w, h)| (into.w / w.max(1e-6), into.h / h.max(1e-6)))
        .unwrap_or((1.0, 1.0));
    let base = Matrix {
        a: sx,
        b: 0.0,
        c: 0.0,
        d: sy,
        e: into.x,
        f: into.y - scroll_y,
    };
    let area = Area {
        x: x0,
        y: y0,
        w: (x1 - x0) as u32,
        h: (y1 - y0) as u32,
    };
    let backdrop = snapshot(pixmap, &area);
    let mut painter = CanvasPainter {
        base,
        area,
        backdrop,
        pixmap,
    };
    for op in &canvas.ops {
        painter.op(op, text);
    }
}

/// A rectangle of device pixels: integer coordinates, (x, y) its corner.
struct Area {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

/// The pixels of `area` of `pixmap`, row by row (straight RGBA).
fn snapshot(pixmap: &Pixmap, area: &Area) -> Vec<u8> {
    let pw = pixmap.width() as usize;
    let (w, x) = (area.w as usize * 4, area.x as usize);
    let data = pixmap.data();
    let mut out = Vec::with_capacity(w * area.h as usize);
    for row in 0..area.h as usize {
        let from = ((area.y as usize + row) * pw) * 4 + x;
        out.extend_from_slice(&data[from..from + w]);
    }
    out
}

/// Everything one canvas's draws share while they are painted.
struct CanvasPainter<'a> {
    /// canvas px -> device px.
    base: Matrix,
    /// The device pixels the canvas covers and may paint: its box, less what
    /// the pixmap and the ancestors' clip leave of it.
    area: Area,
    /// Those pixels as they stood before the first draw.
    backdrop: Vec<u8>,
    pixmap: &'a mut Pixmap,
}

impl CanvasPainter<'_> {
    fn op(&mut self, op: &CanvasOp, text: &mut TextSystem) {
        match op {
            CanvasOp::ClearRect {
                x,
                y,
                w,
                h,
                transform,
            } => self.clear_rect(*x, *y, *w, *h, transform),
            CanvasOp::Fill {
                path,
                even_odd,
                state,
            } => self.fill(path, *even_odd, state),
            CanvasOp::Stroke { path, state } => self.stroke(path, state),
            CanvasOp::FillText {
                x,
                y,
                text: string,
                max_width,
                state,
            } => self.text((*x, *y), string, *max_width, state, false, text),
            CanvasOp::StrokeText {
                x,
                y,
                text: string,
                max_width,
                state,
            } => self.text((*x, *y), string, *max_width, state, true, text),
            CanvasOp::DrawImage {
                bitmap,
                source,
                dx,
                dy,
                dw,
                dh,
                state,
            } => self.draw_image(bitmap, *source, (*dx, *dy), (*dw, *dh), state),
        }
    }

    /// The transform of a draw in device terms: its own on top of the canvas's.
    fn device(&self, state: &CanvasState) -> Matrix {
        self.base.after(&state.transform)
    }

    /// A coverage layer for whatever `m` sends `bounds` to (a path's bounds
    /// in the context's own coordinates, if it has any), grown by `pad`: the
    /// device pixels it covers, within the area. `None` when that is nothing.
    fn layer(
        &self,
        bounds: Option<((f32, f32), (f32, f32))>,
        pad: (f32, f32),
        m: &Matrix,
    ) -> Option<Layer> {
        let ((x0, y0), (x1, y1)) = bounds?;
        let corners = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)].map(|p| m.apply(p.0, p.1));
        let of = |axis: usize| -> (f32, f32) {
            (
                corners
                    .iter()
                    .map(|c| if axis == 0 { c.0 } else { c.1 })
                    .fold(f32::MAX, f32::min),
                corners
                    .iter()
                    .map(|c| if axis == 0 { c.0 } else { c.1 })
                    .fold(f32::MIN, f32::max),
            )
        };
        let (left, right) = of(0);
        let (top, bottom) = of(1);
        let (pad_x, pad_y) = pad;
        let (area_right, area_bottom) = (
            self.area.x as f32 + self.area.w as f32,
            self.area.y as f32 + self.area.h as f32,
        );
        let x = (left - pad_x).floor().max(self.area.x as f32);
        let y = (top - pad_y).floor().max(self.area.y as f32);
        let right = (right + pad_x).ceil().min(area_right);
        let bottom = (bottom + pad_y).ceil().min(area_bottom);
        if !(x.is_finite() && y.is_finite()) || right <= x || bottom <= y {
            return None;
        }
        Some(Layer {
            x: (x as i32) - self.area.x,
            y: (y as i32) - self.area.y,
            w: (right as i32 - x as i32) as u32,
            h: (bottom as i32 - y as i32) as u32,
        })
    }

    /// `m` with a layer's corner as its origin: what the rasterizer is given,
    /// so that the layer's pixel (0, 0) is the transform's (0, 0).
    fn to_layer(&self, m: &Matrix, layer: &Layer) -> Transform {
        skia(&m.after(&Matrix::translate(
            -(self.area.x + layer.x) as f32,
            -(self.area.y + layer.y) as f32,
        )))
    }

    /// The clip a state carries, as coverage over the area; `None` while
    /// nothing is clipped. A clip path with nothing in it covers nothing.
    fn clip_mask(&self, clip: &Option<Rc<ClipRegion>>) -> Option<Mask> {
        let mut chain = Vec::new();
        let mut at = clip.as_ref();
        while let Some(region) = at {
            chain.push(region);
            at = region.previous.as_ref();
        }
        if chain.is_empty() {
            return None;
        }
        let mut mask = Mask::new(self.area.w, self.area.h)?;
        let origin = Layer {
            x: 0,
            y: 0,
            w: self.area.w,
            h: self.area.h,
        };
        // the outermost clip first: the ones inside it cut it down further
        for (first, region) in chain.iter().rev().enumerate() {
            let to_area = self.to_layer(&self.base, &origin);
            let Some(path) = skia_path(&region.path) else {
                // nothing in the path at all: from here on, nothing is left
                mask.clear();
                break;
            };
            if first == 0 {
                mask.fill_path(&path, rule(region.even_odd), true, to_area);
            } else {
                mask.intersect_path(&path, rule(region.even_odd), true, to_area);
            }
        }
        Some(mask)
    }

    /// Blend a coverage layer over the canvas: each covered pixel takes the
    /// colour `ink` gives its point, at `alpha`, cut by the clip.
    fn composite(
        &mut self,
        layer: &Layer,
        coverage: impl Fn(usize) -> u8,
        clip: Option<&Mask>,
        alpha: f32,
        ink: &Ink,
    ) {
        let solid = match ink {
            Ink::Solid(color) => Some(*color),
            Ink::Gradient { .. } => None,
        };
        if alpha <= 0.0 || solid == Some(Color::TRANSPARENT) {
            return;
        }
        for row in 0..layer.h as usize {
            let dy = self.area.y + layer.y + row as i32;
            for col in 0..layer.w as usize {
                let covered = coverage(row * layer.w as usize + col);
                if covered == 0 {
                    continue;
                }
                let dx = self.area.x + layer.x + col as i32;
                let cut = f32::from(self.cut(clip, dx, dy));
                if cut == 0.0 {
                    continue;
                }
                let color = solid.unwrap_or_else(|| ink.at(dx as f32 + 0.5, dy as f32 + 0.5));
                self.put(dx, dy, f32::from(covered) * cut, color, alpha);
            }
        }
    }

    /// `fill()`: the path in the fill style, by the nonzero rule unless
    /// even-odd, under the state's clip.
    fn fill(&mut self, path: &Path, even_odd: bool, state: &CanvasState) {
        let m = self.device(state);
        let Some(layer) = self.layer(path.bounds(), (0.0, 0.0), &m) else {
            return;
        };
        let Some(coverage) = self.fill_coverage(path, &m, &layer, even_odd) else {
            return;
        };
        let clip = self.clip_mask(&state.clip);
        let ink = ink(&state.fill, &self.base);
        self.composite(
            &layer,
            |i| coverage.data()[i],
            clip.as_ref(),
            state.global_alpha,
            &ink,
        );
    }

    /// The coverage of a path's fill over `layer`. Its points reach the
    /// rasterizer in device px already — taken there in f64, so that a point
    /// near the canvas stays exact even when the path runs far away from it —
    /// and a path that runs absurdly far (a line "to infinity") is cut down
    /// to what lies near the canvas first: the rasterizer could not hold it.
    fn fill_coverage(
        &self,
        path: &Path,
        m: &Matrix,
        layer: &Layer,
        even_odd: bool,
    ) -> Option<Mask> {
        let origin = layer_origin(self, layer);
        let mut builder = tiny_skia::PathBuilder::new();
        // the layer and a pixel of margin around it, in its own coordinates
        let (w, h) = (f64::from(layer.w), f64::from(layer.h));
        let view = [-1.0, -1.0, w + 1.0, h + 1.0];
        for subpath in &path.subpaths {
            if subpath.points.len() < 3 {
                continue;
            }
            let points: Vec<(f64, f64)> = subpath
                .points
                .iter()
                .map(|p| layer_point(*p, m, origin))
                .collect();
            let points = if points.iter().any(|p| far(*p)) {
                clip_polygon(&points, view)
            } else {
                points
            };
            if points.len() < 3 {
                continue;
            }
            // (cut down first, so that every point is near the canvas by now)
            builder.move_to(points[0].0 as f32, points[0].1 as f32);
            for p in &points[1..] {
                builder.line_to(p.0 as f32, p.1 as f32);
            }
            builder.close();
        }
        let outline = builder.finish()?;
        let mut mask = Mask::new(layer.w, layer.h)?;
        mask.fill_path(&outline, rule(even_odd), true, Transform::identity());
        Some(mask)
    }

    /// `stroke()`: the path stroked in the stroke style. The width is in the
    /// context's own units, and the stroker is told the transform, so that a
    /// non-uniform one stretches the stroke as it does the path.
    fn stroke(&mut self, path: &Path, state: &CanvasState) {
        let m = self.device(state);
        let dash = (!state.line_dash.is_empty())
            .then(|| StrokeDash::new(state.line_dash.to_vec(), state.line_dash_offset))
            .flatten();
        // a width of nothing, or a pattern with no length to it, draws nothing
        if state.line_width <= 0.0 || (!state.line_dash.is_empty() && dash.is_none()) {
            return;
        }
        // the stroke reaches past the path by half its width — and a miter
        // join by its limit
        let half = state.line_width / 2.0;
        let (reach_x, reach_y) = (
            (m.a.abs() + m.c.abs()) * half,
            (m.b.abs() + m.d.abs()) * half,
        );
        let miters = if state.line_join == CanvasLineJoin::Miter {
            state.miter_limit.max(1.0)
        } else {
            1.0
        };
        let Some(layer) = self.layer(path.bounds(), (reach_x * miters, reach_y * miters), &m)
        else {
            return;
        };
        let near = cut_down(path, &m, self, &layer, (reach_x, reach_y));
        let Some(outline) = skia_path(&near) else {
            return;
        };
        let Some(mut stroked) = Pixmap::new(layer.w, layer.h) else {
            return;
        };
        let stroke = Stroke {
            width: state.line_width,
            miter_limit: state.miter_limit,
            line_cap: cap(state.line_cap),
            line_join: join(state.line_join),
            dash,
        };
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(255, 255, 255, 255);
        paint.anti_alias = true;
        stroked.stroke_path(&outline, &paint, &stroke, self.to_layer(&m, &layer), None);
        let clip = self.clip_mask(&state.clip);
        let ink = ink(&state.stroke, &self.base);
        let data = stroked.data();
        self.composite(
            &layer,
            |i| data[i * 4 + 3],
            clip.as_ref(),
            state.global_alpha,
            &ink,
        );
    }

    /// `clearRect()`: back to the page behind the canvas, wherever the
    /// rectangle lies once the transform has had it. The clip and the styles
    /// do not apply to it.
    fn clear_rect(&mut self, x: f32, y: f32, w: f32, h: f32, transform: &Matrix) {
        let m = self.base.after(transform);
        let mut rect = Path::default();
        rect.rect(x, y, w, h);
        let Some(layer) = self.layer(rect.bounds(), (0.0, 0.0), &m) else {
            return;
        };
        let Some(coverage) = self.fill_coverage(&rect, &m, &layer, false) else {
            return;
        };
        let pw = self.pixmap.width() as usize;
        let aw = self.area.w as usize;
        let data = self.pixmap.data_mut();
        for row in 0..layer.h as usize {
            let dy = self.area.y + layer.y + row as i32;
            for col in 0..layer.w as usize {
                let covered = coverage.data()[row * layer.w as usize + col];
                if covered == 0 {
                    continue;
                }
                let dx = self.area.x + layer.x + col as i32;
                let from = ((dy - self.area.y) as usize * aw + (dx - self.area.x) as usize) * 4;
                let to = ((dy as usize) * pw + dx as usize) * 4;
                let back = &self.backdrop[from..from + 4];
                if covered == 255 {
                    data[to..to + 4].copy_from_slice(back);
                } else {
                    // a clear that ends mid-pixel leaves the two pixels mixed
                    mix_straight(&mut data[to..to + 4], back, f32::from(covered) / 255.0);
                }
            }
        }
    }

    /// `drawImage()`: an image painted at a rectangle of the context's space,
    /// through the transform, under the clip and the global alpha. Each
    /// device pixel is taken back to the image's own pixels (through the
    /// transform, then from the destination rectangle into the source one)
    /// and sampled; edges fade out rather than smearing the neighbouring
    /// transparent pixels in.
    #[allow(clippy::too_many_arguments)]
    fn draw_image(
        &mut self,
        bitmap: &Rc<uf_layout::CanvasBitmap>,
        source: Option<Rect>,
        (dx, dy): (f32, f32),
        (dw, dh): (Option<f32>, Option<f32>),
        state: &CanvasState,
    ) {
        let m = self.device(state);
        // the destination rectangle, its size the image's own by default
        let (sw, sh) = (
            source.map_or(bitmap.width as f32, |r| r.w),
            source.map_or(bitmap.height as f32, |r| r.h),
        );
        let (w, h) = (dw.unwrap_or(sw), dh.unwrap_or(sh));
        if !(w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 || sw <= 0.0 || sh <= 0.0 {
            return;
        }
        let bounds = ((dx, dy), (dx + w, dy + h));
        // a pixel of margin: the sampling reads a half-pixel past each edge
        let Some(layer) = self.layer(Some(bounds), (1.0, 1.0), &m) else {
            return;
        };
        let clip = self.clip_mask(&state.clip);
        let Some(back) = m.invert() else {
            return;
        };
        let to_image = |u: f32, v: f32| -> (f32, f32) {
            // from the destination rectangle's own units to image pixels
            let (x, y) = ((u - dx) / w, (v - dy) / h);
            let (sx0, sy0) = source.map_or((0.0, 0.0), |r| (r.x, r.y));
            (sx0 + x * sw, sy0 + y * sh)
        };
        for row in 0..layer.h as usize {
            let dy_dev = self.area.y + layer.y + row as i32;
            for col in 0..layer.w as usize {
                let dx_dev = self.area.x + layer.x + col as i32;
                let cut = f32::from(self.cut(clip.as_ref(), dx_dev, dy_dev));
                if cut == 0.0 {
                    continue;
                }
                // the device pixel's centre, back to the image
                let (px, py) = (dx_dev as f32 + 0.5, dy_dev as f32 + 0.5);
                let (u, v) = back.apply(px, py);
                let (ix, iy) = to_image(u, v);
                let color = bitmap.sample(ix, iy);
                if color.a == 0 {
                    continue;
                }
                // a pixel the image covers is covered in full; its own alpha
                // is the colour's (the put scale is coverage by clip, 0..255
                // each)
                self.put(dx_dev, dy_dev, 255.0 * cut, color, state.global_alpha);
                if dx_dev == 10 && dy_dev == 8 {
                    let i = ((8 * self.pixmap.width() as i32 + 10) * 4) as usize;
                    eprintln!("after put: pixel = {:?}", &self.pixmap.data()[i..i + 4]);
                }
            }
        }
    }

    /// `fillText()`/`strokeText()`: a line of text with its anchor at (`x`,
    /// `y`), placed by the text align across and the text baseline down.
    fn text(
        &mut self,
        at: (f32, f32),
        string: &str,
        max_width: Option<f32>,
        state: &CanvasState,
        stroke: bool,
        text: &mut TextSystem,
    ) {
        let m = self.device(state);
        // the glyphs are rasterized at the size they will be seen at
        let scale = m.scale_factor();
        // a transform that flattens the text to nothing leaves nothing to draw
        if !(scale.is_finite() && scale > 1e-4) {
            return;
        }
        let Some(shaped) = shape_text(text, &state.font, string, scale) else {
            return;
        };
        let width = shaped.width / scale;
        // squeezed into `max_width` when wider than it
        let squeeze = match max_width {
            Some(max) if width > 0.0 => (max.max(0.0) / width).min(1.0),
            _ => 1.0,
        };
        let (x, y) = at;
        let left = x - state.text_align.anchor() * width * squeeze;
        let baseline = y + baseline_drop(&shaped, state.text_baseline, state.font.spec.size_px);
        let top = baseline - shaped.baseline_y / scale;
        // an outline is half the line width out from the glyphs' edge
        let radius = if stroke {
            state.line_width * scale / 2.0
        } else {
            0.0
        };
        let Some(glyphs) = glyph_raster(&shaped.patches, radius) else {
            return;
        };
        // raster px -> device px: from the raster's corner on the line box,
        // by the squeeze across and the shaping scale to the context's units,
        // in from the line box's top left, and through the transform
        let mut place = m
            .after(&Matrix::translate(left, top))
            .after(&Matrix::scale(squeeze / scale, 1.0 / scale))
            .after(&Matrix::translate(glyphs.at.0 as f32, glyphs.at.1 as f32));
        // neither scaled nor turned, the glyphs go pixel for pixel: onto
        // whole pixels, as sharp as they were rasterized
        if place.is_axis_aligned() && place.a == 1.0 && place.d == 1.0 {
            place.e = place.e.round();
            place.f = place.f.round();
        }
        let Some(back) = place.invert() else {
            return;
        };
        let Some(layer) = self.layer(
            Some(((0.0, 0.0), (glyphs.w as f32, glyphs.h as f32))),
            (1.0, 1.0),
            &place,
        ) else {
            return;
        };
        let clip = self.clip_mask(&state.clip);
        let ink = ink(if stroke { &state.stroke } else { &state.fill }, &self.base);
        let solid = match &ink {
            Ink::Solid(color) => Some(*color),
            Ink::Gradient { .. } => None,
        };
        let (rw, rh) = (glyphs.w, glyphs.h);
        for row in 0..layer.h as usize {
            let dy = self.area.y + layer.y + row as i32;
            for col in 0..layer.w as usize {
                let dx = self.area.x + layer.x + col as i32;
                let (px, py) = (dx as f32 + 0.5, dy as f32 + 0.5);
                let (u, v) = back.apply(px, py);
                let mut covered = sample(&glyphs.coverage, rw, rh, 1, 0, u - 0.5, v - 0.5);
                if covered < 0.5 {
                    continue;
                }
                let cut = f32::from(self.cut(clip.as_ref(), dx, dy));
                if cut == 0.0 {
                    continue;
                }
                // a glyph with colours of its own keeps them (to a fill; an
                // outline takes the stroke style)
                let mut own = None;
                if !glyphs.own.is_empty() {
                    let at = |c: usize| sample(&glyphs.own, rw, rh, 4, c, u - 0.5, v - 0.5);
                    if at(3) > 0.5 {
                        covered = at(3);
                        let channel = |c: usize| (at(c) / at(3) * 255.0).round() as u8;
                        own = Some(Color::rgba(channel(0), channel(1), channel(2), 255));
                    }
                }
                let color = own.unwrap_or_else(|| match solid {
                    Some(color) => color,
                    None => ink.at(px, py),
                });
                self.put(dx, dy, covered * cut, color, state.global_alpha);
            }
        }
    }

    /// How much of the device pixel (`dx`, `dy`) the clip leaves open (a
    /// coverage, 0 to 255).
    fn cut(&self, clip: Option<&Mask>, dx: i32, dy: i32) -> u8 {
        match clip {
            Some(mask) => mask.data()
                [(dy - self.area.y) as usize * self.area.w as usize + (dx - self.area.x) as usize],
            None => 255,
        }
    }

    /// Blend `color` over the device pixel (`dx`, `dy`): at `covered`, which
    /// is a coverage by a clip's coverage (0 to 255 each), times `alpha`.
    fn put(&mut self, dx: i32, dy: i32, covered: f32, color: Color, alpha: f32) {
        let pw = self.pixmap.width() as i32;
        // back on the 0 to 255 scale a source alpha is blended on
        let source = covered * f32::from(color.a) * alpha / (255.0 * 255.0);
        blend_over(
            self.pixmap.data_mut(),
            ((dy * pw + dx) * 4) as usize,
            color,
            source.round() as u32,
        );
    }
}

/// Where a layer's corner is, in device px.
fn layer_origin(painter: &CanvasPainter<'_>, layer: &Layer) -> (f64, f64) {
    (
        f64::from(painter.area.x + layer.x),
        f64::from(painter.area.y + layer.y),
    )
}

/// Where `p` (in the context's own units) lands in a layer, in the layer's
/// own coordinates.
fn layer_point(p: (f32, f32), m: &Matrix, origin: (f64, f64)) -> (f64, f64) {
    let (x, y) = (f64::from(p.0), f64::from(p.1));
    (
        f64::from(m.a) * x + f64::from(m.c) * y + f64::from(m.e) - origin.0,
        f64::from(m.b) * x + f64::from(m.d) * y + f64::from(m.f) - origin.1,
    )
}

/// A coverage layer's device pixels: integer coordinates, (x, y) its corner
/// relative to the canvas's area.
struct Layer {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

/// A draw's style, ready to be asked for its colour at a device point. A
/// gradient is fixed in the space it was made in, so a device point is taken
/// back to that space through the canvas first.
enum Ink<'a> {
    Solid(Color),
    Gradient {
        gradient: std::cell::Ref<'a, uf_layout::Gradient>,
        to_space: Matrix,
    },
}

impl Ink<'_> {
    /// The colour at the device point (`x`, `y`).
    fn at(&self, x: f32, y: f32) -> Color {
        match self {
            Ink::Solid(color) => *color,
            Ink::Gradient { gradient, to_space } => {
                let (gx, gy) = to_space.apply(x, y);
                gradient.color_at(gx, gy)
            }
        }
    }
}

/// `style` as an ink, for a canvas whose own pixels `base` takes to the device.
fn ink<'a>(style: &'a PaintStyle, base: &Matrix) -> Ink<'a> {
    match style {
        PaintStyle::Color(color) => Ink::Solid(*color),
        PaintStyle::Gradient(gradient) => {
            let gradient = gradient.borrow();
            // a canvas that cannot be undone (it has no size) gives the
            // gradient no place to be
            let to_space = match (base.invert(), gradient.space.invert()) {
                (Some(to_canvas), Some(out_of_space)) => out_of_space.after(&to_canvas),
                _ => return Ink::Solid(Color::TRANSPARENT),
            };
            Ink::Gradient { gradient, to_space }
        }
    }
}

/// The rasterizer's fill rule: even-odd or nonzero.
fn rule(even_odd: bool) -> FillRule {
    if even_odd {
        FillRule::EvenOdd
    } else {
        FillRule::Winding
    }
}

/// `m` as the rasterizer takes a transform (the same arithmetic, its names).
fn skia(m: &Matrix) -> Transform {
    Transform::from_row(m.a, m.b, m.c, m.d, m.e, m.f)
}

/// A path as the rasterizer takes it.
fn skia_path(path: &Path) -> Option<tiny_skia::Path> {
    let mut builder = tiny_skia::PathBuilder::new();
    for subpath in &path.subpaths {
        let Some(&(x, y)) = subpath.points.first() else {
            continue;
        };
        builder.move_to(x, y);
        for &(x, y) in &subpath.points[1..] {
            builder.line_to(x, y);
        }
        if subpath.closed {
            builder.close();
        }
    }
    builder.finish()
}

fn cap(cap: CanvasLineCap) -> tiny_skia::LineCap {
    match cap {
        CanvasLineCap::Butt => tiny_skia::LineCap::Butt,
        CanvasLineCap::Round => tiny_skia::LineCap::Round,
        CanvasLineCap::Square => tiny_skia::LineCap::Square,
    }
}

fn join(join: CanvasLineJoin) -> tiny_skia::LineJoin {
    match join {
        CanvasLineJoin::Round => tiny_skia::LineJoin::Round,
        CanvasLineJoin::Bevel => tiny_skia::LineJoin::Bevel,
        CanvasLineJoin::Miter => tiny_skia::LineJoin::Miter,
    }
}

/// Put `back` over a pixel at the partial `cover`, both straight RGBA: what
/// a `clearRect` whose edge ends mid-pixel leaves there.
fn mix_straight(pixel: &mut [u8], back: &[u8], cover: f32) {
    let back_a = f32::from(back[3]);
    let pixel_a = f32::from(pixel[3]);
    let out_a = back_a * cover + pixel_a * (1.0 - cover);
    for c in 0..3 {
        let mixed =
            f32::from(back[c]) * back_a * cover + f32::from(pixel[c]) * pixel_a * (1.0 - cover);
        pixel[c] = if out_a <= 0.0 {
            0
        } else {
            (mixed / out_a).round().clamp(0.0, 255.0) as u8
        };
    }
    pixel[3] = out_a.round().clamp(0.0, 255.0) as u8;
}

/// A coordinate this far from the canvas (in layer px) cannot go to the
/// rasterizer as it is.
const FAR: f64 = 1e6;

fn far(p: (f64, f64)) -> bool {
    !p.0.is_finite() || !p.1.is_finite() || p.0.abs() > FAR || p.1.abs() > FAR
}

/// The path for the stroker: as it is, unless the transform sends part of it
/// absurdly far away. Then only the stretches of it that come near the canvas
/// are kept — in device px, with the stroke's `reach` around the layer — and
/// taken back to the context's own units, where the stroker needs them. (A
/// dashed line cut this way starts its pattern afresh where it was cut.)
fn cut_down(
    path: &Path,
    m: &Matrix,
    painter: &CanvasPainter<'_>,
    layer: &Layer,
    reach: (f32, f32),
) -> Path {
    let origin = layer_origin(painter, layer);
    let device: Vec<Vec<(f64, f64)>> = path
        .subpaths
        .iter()
        .map(|s| {
            s.points
                .iter()
                .map(|p| layer_point(*p, m, origin))
                .collect()
        })
        .collect();
    if !device.iter().flatten().any(|p| far(*p)) {
        return path.clone();
    }
    let mut near = Path::default();
    // a point of the layer is the context's own point the transform sent
    // there, less the layer's corner: undo that, corner first
    let Some(back) = m
        .invert()
        .map(|to_context| to_context.after(&Matrix::translate(origin.0 as f32, origin.1 as f32)))
    else {
        return near;
    };
    // the layer, grown by the stroke's reach and a pixel
    let (w, h) = (f64::from(layer.w), f64::from(layer.h));
    let (rx, ry) = (f64::from(reach.0) + 1.0, f64::from(reach.1) + 1.0);
    let view = [-rx, -ry, w + rx, h + ry];
    for (subpath, points) in path.subpaths.iter().zip(&device) {
        for run in clip_runs(points, view, subpath.closed) {
            near.subpaths.push(uf_layout::Subpath {
                points: run
                    .iter()
                    .map(|p| back.apply(p.0 as f32, p.1 as f32))
                    .collect(),
                closed: false,
            });
        }
    }
    near
}

/// The stretches of a polyline that lie within the rectangle (`left`, `top`,
/// `right`, `bottom`), cut where it crosses the rectangle's edges. A closed
/// polyline's last piece, back to its start, counts too.
fn clip_runs(points: &[(f64, f64)], view: [f64; 4], closed: bool) -> Vec<Vec<(f64, f64)>> {
    let [left, top, right, bottom] = view;
    let pairs = points.iter().copied().zip(
        points
            .iter()
            .skip(1)
            .copied()
            .chain((closed && points.len() > 2).then(|| points[0])),
    );
    let mut runs: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut run: Vec<(f64, f64)> = Vec::new();
    // whether the piece before ran into this one without a break
    let mut joined = false;
    for (a, b) in pairs {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        // the part of a..b inside the rectangle, as a stretch of the way
        // along it (Liang–Barsky)
        let (mut from, mut to) = (0.0f64, 1.0f64);
        let mut inside = true;
        for (p, q) in [
            (-dx, a.0 - left),
            (dx, right - a.0),
            (-dy, a.1 - top),
            (dy, bottom - a.1),
        ] {
            if p == 0.0 {
                if q < 0.0 {
                    inside = false;
                    break;
                }
            } else {
                let at = q / p;
                if p < 0.0 {
                    if at > to {
                        inside = false;
                        break;
                    }
                    from = from.max(at);
                } else {
                    if at < from {
                        inside = false;
                        break;
                    }
                    to = to.min(at);
                }
            }
        }
        if !inside {
            // a break in the line ends the stretch here
            if !run.is_empty() {
                runs.push(std::mem::take(&mut run));
            }
            joined = false;
            continue;
        }
        let point = |t: f64| (a.0 + dx * t, a.1 + dy * t);
        if !joined {
            if !run.is_empty() {
                runs.push(std::mem::take(&mut run));
            }
            run.push(point(from));
        }
        run.push(point(to));
        joined = to == 1.0;
    }
    if !run.is_empty() {
        runs.push(run);
    }
    runs
}

/// A polygon cut down to the rectangle (`left`, `top`, `right`, `bottom`):
/// the part of it inside, with new corners where its edges cross the
/// rectangle's (Sutherland–Hodgman).
fn clip_polygon(points: &[(f64, f64)], view: [f64; 4]) -> Vec<(f64, f64)> {
    /// `points` cut down to one side of an axis-aligned line: the coordinate
    /// `axis` (0: x, 1: y) kept on the side of `bound` that `low` names.
    fn to_edge(points: Vec<(f64, f64)>, axis: usize, bound: f64, low: bool) -> Vec<(f64, f64)> {
        if points.is_empty() {
            return points;
        }
        let at = |p: (f64, f64)| if axis == 0 { p.0 } else { p.1 };
        let inside = |p: (f64, f64)| {
            if low {
                at(p) >= bound
            } else {
                at(p) <= bound
            }
        };
        let mut out = Vec::with_capacity(points.len());
        let round = points.iter().cycle().skip(1).take(points.len()).copied();
        for (a, b) in points.iter().copied().zip(round) {
            let (a_in, b_in) = (inside(a), inside(b));
            if a_in != b_in {
                // where the edge from the point inside to the one outside
                // crosses the line
                let (in_p, out_p) = if a_in { (a, b) } else { (b, a) };
                let t = ((bound - at(in_p)) / (at(out_p) - at(in_p))).clamp(0.0, 1.0);
                out.push((
                    in_p.0 + (out_p.0 - in_p.0) * t,
                    in_p.1 + (out_p.1 - in_p.1) * t,
                ));
            }
            if b_in {
                out.push(b);
            }
        }
        out
    }
    let [left, top, right, bottom] = view;
    let points = points.to_vec();
    let points = to_edge(points, 0, left, true);
    let points = to_edge(points, 0, right, false);
    let points = to_edge(points, 1, top, true);
    to_edge(points, 1, bottom, false)
}

// ---------------------------------------------------------------- text

/// What `measureText()` reports for a line of canvas text, in the font's own
/// px: its advance, and the box its glyphs take — from the alignment point,
/// `anchor` of the way across the advance, and from the alphabetic baseline
/// (up is positive for `ascent`, down for `descent`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextMetrics {
    pub width: f32,
    pub left: f32,
    pub right: f32,
    pub ascent: f32,
    pub descent: f32,
    /// The font's own reach above and below the baseline.
    pub font_ascent: f32,
    pub font_descent: f32,
}

/// Shape a line of canvas text at `scale` times its font's size (1 for
/// canvas px). `None` only when nothing can be shaped at all.
fn shape_text(
    text: &mut TextSystem,
    font: &uf_layout::CanvasFont,
    string: &str,
    scale: f32,
) -> Option<Rc<uf_text::ShapedWord>> {
    // the canvas reads every kind of ASCII whitespace as a space
    let normalized: String;
    let string = if string.contains(['\t', '\n', '\x0C', '\r']) {
        normalized = string
            .chars()
            .map(|c| {
                if matches!(c, '\t' | '\n' | '\x0C' | '\r') {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        &normalized
    } else {
        string
    };
    Some(text.shape_word(string, &font.resolve(text, scale)))
}

/// Measure a line of canvas text as `measureText()` does.
pub fn measure_text(
    text: &mut TextSystem,
    font: &uf_layout::CanvasFont,
    string: &str,
    align: uf_layout::CanvasTextAlign,
) -> TextMetrics {
    let zero = TextMetrics {
        width: 0.0,
        left: 0.0,
        right: 0.0,
        ascent: 0.0,
        descent: 0.0,
        font_ascent: 0.0,
        font_descent: 0.0,
    };
    shape_text(text, font, string, 1.0).map_or(zero, |shaped| text_metrics(&shaped, align))
}

fn text_metrics(shaped: &uf_text::ShapedWord, align: uf_layout::CanvasTextAlign) -> TextMetrics {
    let width = shaped.width;
    let anchor = align.anchor() * width;
    // the glyphs' box, from the line's left edge and baseline; with no glyph
    // to show, a flat one on the baseline
    let (mut left, mut top, mut right, mut bottom) = (0.0, 0.0, 0.0, 0.0);
    if let Some(first) = shaped.patches.first() {
        left = first.x as f32;
        top = first.y as f32 - shaped.baseline_y;
        right = (first.x + first.w as i32) as f32;
        bottom = (first.y + first.h as i32) as f32 - shaped.baseline_y;
        for patch in &shaped.patches[1..] {
            left = left.min(patch.x as f32);
            top = top.min(patch.y as f32 - shaped.baseline_y);
            right = right.max((patch.x + patch.w as i32) as f32);
            bottom = bottom.max((patch.y + patch.h as i32) as f32 - shaped.baseline_y);
        }
    }
    TextMetrics {
        width,
        left: anchor - left,
        right: right - anchor,
        ascent: -top,
        descent: bottom,
        font_ascent: shaped.ascent,
        font_descent: shaped.descent,
    }
}

/// How far below its anchor a line's alphabetic baseline sits, for the
/// baseline the context asks for: `top` anchors at the top of the font (the
/// baseline an ascent below it), `middle` at its middle, `bottom` and
/// `ideographic` at its bottom (the baseline a descent above), `hanging` at
/// the hanging baseline (four fifths of the em above the alphabetic one).
fn baseline_drop(shaped: &uf_text::ShapedWord, baseline: CanvasTextBaseline, font_px: f32) -> f32 {
    match baseline {
        CanvasTextBaseline::Alphabetic => 0.0,
        CanvasTextBaseline::Top => shaped.ascent,
        CanvasTextBaseline::Hanging => 0.8 * font_px,
        CanvasTextBaseline::Middle => (shaped.ascent - shaped.descent) / 2.0,
        CanvasTextBaseline::Ideographic | CanvasTextBaseline::Bottom => -shaped.descent,
    }
}

/// A line's glyphs as one raster, as tight around them as it goes: their
/// coverage and — where a glyph brings colours of its own, an emoji's — those.
struct GlyphRaster {
    w: usize,
    h: usize,
    /// Where the raster's corner is on the line box, in the raster's px.
    at: (i32, i32),
    coverage: Vec<u8>,
    /// Premultiplied RGBA per pixel where the glyph has its own colour; empty
    /// when none does.
    own: Vec<u8>,
}

/// The glyphs of a shaped line as a raster. At `radius` 0 it is their fill;
/// above that it is their outline, `radius` out from the glyph's edge on
/// either side (half a stroke's width): the difference between the glyphs
/// grown by `radius` and the same shrunk by it.
fn glyph_raster(patches: &[uf_text::GlyphPatch], radius: f32) -> Option<GlyphRaster> {
    let reach = radius.ceil() as i32;
    let (left, top, right, bottom) = patches.iter().fold(
        (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
        |(l, t, r, b), p| {
            (
                l.min(p.x),
                t.min(p.y),
                r.max(p.x + p.w as i32),
                b.max(p.y + p.h as i32),
            )
        },
    );
    if right <= left || bottom <= top {
        return None;
    }
    let (w, h) = (
        (right - left + 2 * reach) as usize,
        (bottom - top + 2 * reach) as usize,
    );
    let mut raster = GlyphRaster {
        w,
        h,
        at: (left - reach, top - reach),
        coverage: vec![0; w * h],
        own: Vec::new(),
    };
    for patch in patches {
        if patch.color && raster.own.is_empty() {
            raster.own = vec![0; w * h * 4];
        }
        for row in 0..patch.h as usize {
            for col in 0..patch.w as usize {
                let i = row * patch.w as usize + col;
                let x = (patch.x - left + reach) as usize + col;
                let y = (patch.y - top + reach) as usize + row;
                let at = y * w + x;
                if patch.color {
                    let alpha = patch.data[i * 4 + 3];
                    raster.coverage[at] = raster.coverage[at].max(alpha);
                    for c in 0..3 {
                        raster.own[at * 4 + c] = patch.data[i * 4 + c] * alpha / 255;
                    }
                    raster.own[at * 4 + 3] = alpha;
                } else {
                    raster.coverage[at] = raster.coverage[at].max(patch.data[i]);
                }
            }
        }
    }
    if radius > 0.0 {
        let fill = std::mem::take(&mut raster.coverage);
        raster.coverage = outline(&fill, w, h, radius);
        // an outline has no colour of its own
        raster.own.clear();
    }
    Some(raster)
}

/// The band around a coverage map's edges, `radius` wide on either side:
/// at each pixel, how much the coverage varies within `radius` of it.
fn outline(fill: &[u8], w: usize, h: usize, radius: f32) -> Vec<u8> {
    const REACH: i64 = 32;
    let radius = radius.min(REACH as f32);
    let (thin, offsets) = neighbourhood(radius);
    let at = |x: i64, y: i64| -> u8 {
        if x < 0 || y < 0 || x >= w as i64 || y >= h as i64 {
            0
        } else {
            fill[y as usize * w + x as usize]
        }
    };
    let mut band = vec![0u8; w * h];
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let (mut high, mut low) = (0u8, u8::MAX);
            for (ox, oy) in &offsets {
                let near = at(x + ox, y + oy);
                high = high.max(near);
                low = low.min(near);
            }
            let varying = f32::from(high - low);
            band[y as usize * w + x as usize] = match thin {
                // narrower than a pixel: the same band, fainter in proportion
                Some(part) => (varying * part) as u8,
                None => varying as u8,
            };
        }
    }
    band
}

/// The pixels within `radius` of a point, as offsets; and, for a radius
/// narrower than a pixel, what part of one it is (then the pixels next to the
/// point stand in for the disc).
fn neighbourhood(radius: f32) -> (Option<f32>, Vec<(i64, i64)>) {
    let reach = radius.ceil() as i64;
    if radius < 0.75 {
        return (
            Some(radius.clamp(0.0, 0.5) * 2.0),
            vec![(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)],
        );
    }
    let mut offsets = Vec::new();
    for oy in -reach..=reach {
        for ox in -reach..=reach {
            if (ox * ox + oy * oy) as f32 <= radius * radius {
                offsets.push((ox, oy));
            }
        }
    }
    (None, offsets)
}

/// The value at the continuous point (`x`, `y`) of a raster `w` × `h` whose
/// pixels take `stride` bytes: channel `c` of the four pixels around the
/// point, blended by how close each is. Zero outside the raster.
fn sample(raster: &[u8], w: usize, h: usize, stride: usize, c: usize, x: f32, y: f32) -> f32 {
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let at = |x: i64, y: i64| -> f32 {
        if x < 0 || y < 0 || x >= w as i64 || y >= h as i64 {
            0.0
        } else {
            f32::from(raster[y as usize * w * stride + x as usize * stride + c])
        }
    };
    let (x0, y0) = (x0 as i64, y0 as i64);
    let (x1, y1) = (x0 + 1, y0 + 1);
    at(x0, y0) * (1.0 - fx) * (1.0 - fy)
        + at(x1, y0) * fx * (1.0 - fy)
        + at(x0, y1) * (1.0 - fx) * fy
        + at(x1, y1) * fx * fy
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use uf_layout::{CanvasCommands, CanvasTextAlign, Gradient, GradientKind};

    const RED: Color = Color::rgb(255, 0, 0);
    const GREEN: Color = Color::rgb(0, 255, 0);
    const BLUE: Color = Color::rgb(0, 0, 255);
    const WHITE: (u8, u8, u8, u8) = (255, 255, 255, 255);

    fn px(pixmap: &Pixmap, x: i32, y: i32) -> (u8, u8, u8, u8) {
        let i = ((y * pixmap.width() as i32 + x) * 4) as usize;
        let d = pixmap.data();
        (d[i], d[i + 1], d[i + 2], d[i + 3])
    }

    /// A white page, 60 × 40, with what `draw` tells a canvas to do painted
    /// into the rect (`x`, `y`, `w`, `h`); the canvas's own size is `own` px.
    fn page(
        own: (f32, f32),
        at: (f32, f32, f32, f32),
        text: &mut TextSystem,
        draw: impl FnOnce(&mut CanvasCommands),
    ) -> Pixmap {
        let mut pixmap = Pixmap::new(60, 40).expect("pixmap");
        pixmap.fill(tiny_skia::Color::from_rgba8(255, 255, 255, 255));
        let mut commands = CanvasCommands::new();
        draw(&mut commands);
        let (x, y, w, h) = at;
        paint_canvas(
            &commands,
            Some(own),
            &Rect { x, y, w, h },
            0.0,
            crate::UNCLIPPED,
            &mut pixmap,
            text,
        );
        pixmap
    }

    // A canvas 20 × 12 at (10, 8), its own size its box's.
    const AT: (f32, f32, f32, f32) = (10.0, 8.0, 20.0, 12.0);
    const OWN: (f32, f32) = (20.0, 12.0);

    #[test]
    fn canvas_draws_paint() {
        // the cases need the text system, and loading the fonts takes
        // seconds: they share one, and run one after another
        type Case = fn(&mut TextSystem);
        let cases: &[(&str, Case)] = &[
            (
                "a draw is cut off at the canvas's edge, and a clear reveals the page",
                draws_are_cut_off_and_a_clear_reveals_the_page,
            ),
            (
                "the transform moves a draw, and a clip cuts it down",
                the_transform_moves_a_draw_and_a_clip_cuts_it_down,
            ),
            ("the draws scale to a canvas's box", draws_scale_to_the_box),
            (
                "geometry running off to infinity still covers the canvas",
                far_off_geometry_still_covers_the_canvas,
            ),
            (
                "a translucent stroke is blended once, joints and all",
                a_translucent_stroke_is_blended_once_joints_and_all,
            ),
            ("dashes leave gaps", dashes_leave_gaps),
            (
                "a gradient stays where it was made",
                a_gradient_stays_where_it_was_made,
            ),
            (
                "text sits on its baseline and its alignment",
                text_sits_on_its_baseline_and_alignment,
            ),
            ("turned text is still drawn", turned_text_is_still_drawn),
            (
                "text is measured as it is drawn",
                text_is_measured_as_it_is_drawn,
            ),
            (
                "a drawn image lands where it is sent",
                a_drawn_image_lands_where_it_is_sent,
            ),
        ];
        let mut text = TextSystem::new();
        let mut failed = Vec::new();
        for (name, case) in cases {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&mut text))).is_err() {
                failed.push(*name);
            }
        }
        assert!(failed.is_empty(), "failing cases: {failed:?}");
    }

    fn draws_are_cut_off_and_a_clear_reveals_the_page(text: &mut TextSystem) {
        let pixmap = page(OWN, AT, text, |c| {
            // larger than the canvas on every side
            c.set_fill_style(PaintStyle::Color(RED));
            c.fill_rect(-5.0, -5.0, 40.0, 40.0);
            c.clear_rect(4.0, 3.0, 6.0, 5.0);
        });
        // inside: red
        assert_eq!(px(&pixmap, 10, 8), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 29, 19), (255, 0, 0, 255));
        // just outside, on every side: the page, untouched
        for outside in [(9, 8), (30, 8), (10, 7), (10, 20), (9, 7), (30, 20)] {
            assert_eq!(px(&pixmap, outside.0, outside.1), WHITE, "{outside:?}");
        }
        // the clear put the page back, and only there
        assert_eq!(px(&pixmap, 14, 11), WHITE);
        assert_eq!(px(&pixmap, 19, 15), WHITE);
        assert_eq!(px(&pixmap, 13, 11), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 20, 11), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 14, 10), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 14, 16), (255, 0, 0, 255));
    }

    fn the_transform_moves_a_draw_and_a_clip_cuts_it_down(text: &mut TextSystem) {
        let pixmap = page(OWN, AT, text, |c| {
            c.translate(10.0, 2.0);
            c.scale(2.0, 1.0);
            c.set_fill_style(PaintStyle::Color(GREEN));
            c.fill_rect(0.0, 0.0, 5.0, 6.0);
        });
        // canvas (0..5, 0..6) under the transform is canvas (10..20, 2..8),
        // on the page (20..30, 10..16)
        assert_eq!(px(&pixmap, 20, 10), (0, 255, 0, 255));
        assert_eq!(px(&pixmap, 29, 15), (0, 255, 0, 255));
        for outside in [(19, 10), (30, 10), (20, 9), (20, 16), (11, 9)] {
            assert_eq!(px(&pixmap, outside.0, outside.1), WHITE, "{outside:?}");
        }

        let pixmap = page(OWN, AT, text, |c| {
            // only the left half of the canvas may be drawn on from here on
            c.save();
            c.rect(0.0, 0.0, 10.0, 12.0);
            c.clip(false);
            c.set_fill_style(PaintStyle::Color(BLUE));
            c.fill_rect(0.0, 0.0, 20.0, 12.0);
            // a clip of nothing on top cuts out everything
            c.save();
            c.begin_path();
            c.clip(false);
            c.set_fill_style(PaintStyle::Color(RED));
            c.fill_rect(0.0, 0.0, 20.0, 12.0);
            c.restore();
            // back under the half's clip
            c.fill_rect(12.0, 2.0, 2.0, 2.0);
            // and with the state that was saved before any clip: all of it.
            // (that state had the default fill, black, so the style is set again)
            c.restore();
            c.set_fill_style(PaintStyle::Color(RED));
            c.fill_rect(12.0, 2.0, 2.0, 2.0);
        });
        assert_eq!(px(&pixmap, 10, 8), (0, 0, 255, 255));
        assert_eq!(px(&pixmap, 19, 19), (0, 0, 255, 255));
        assert_eq!(
            px(&pixmap, 20, 8),
            WHITE,
            "the clip keeps the right half out"
        );
        assert_eq!(px(&pixmap, 29, 19), WHITE);
        // the blue half stayed blue: the clip of nothing drew nothing over it
        assert_eq!(px(&pixmap, 12, 10), (0, 0, 255, 255));
        assert_eq!(
            px(&pixmap, 22, 10),
            (255, 0, 0, 255),
            "and the restore lifted the clip"
        );
    }

    fn draws_scale_to_the_box(text: &mut TextSystem) {
        // a 100 × 100 canvas shown a fifth of that size
        let pixmap = page((100.0, 100.0), (10.0, 8.0, 20.0, 12.0), text, |c| {
            c.set_fill_style(PaintStyle::Color(GREEN));
            c.fill_rect(50.0, 50.0, 50.0, 50.0);
        });
        // its bottom right quarter is the box's bottom right quarter
        assert_eq!(px(&pixmap, 10, 8), WHITE);
        assert_eq!(px(&pixmap, 19, 13), WHITE);
        assert_eq!(px(&pixmap, 20, 14), (0, 255, 0, 255));
        assert_eq!(px(&pixmap, 29, 19), (0, 255, 0, 255));
    }

    fn far_off_geometry_still_covers_the_canvas(text: &mut TextSystem) {
        let far = 1.0e9;
        let pixmap = page(OWN, AT, text, |c| {
            c.set_fill_style(PaintStyle::Color(RED));
            c.fill_rect(-far, -far, 2.0 * far, 2.0 * far);
        });
        for inside in [(10, 8), (15, 13), (29, 19)] {
            assert_eq!(
                px(&pixmap, inside.0, inside.1),
                (255, 0, 0, 255),
                "{inside:?}"
            );
        }
        assert_eq!(px(&pixmap, 9, 8), WHITE);

        // a line from far off one side to far off the other, 2 wide: on the
        // canvas it covers rows 5 and 6, on the page 13 and 14
        let pixmap = page(OWN, AT, text, |c| {
            c.set_stroke_style(PaintStyle::Color(BLUE));
            c.set_line_width(2.0);
            c.move_to(-far, 6.0);
            c.line_to(far, 6.0);
            c.stroke();
        });
        for x in 10..30 {
            assert_eq!(px(&pixmap, x, 13), (0, 0, 255, 255), "x {x}");
            assert_eq!(px(&pixmap, x, 14), (0, 0, 255, 255), "x {x}");
            assert_eq!(px(&pixmap, x, 12), WHITE, "x {x}");
            assert_eq!(px(&pixmap, x, 15), WHITE, "x {x}");
        }
    }

    // The pixels of the canvas at `AT` on the page.
    const IN_BOX: (i32, i32, i32, i32) = (10, 8, 30, 20);

    /// The pixels of `pixmap` inside (`x0`, `y0`, `x1`, `y1`) — the last two
    /// exclusive — that are no longer the page's white.
    fn inked_pixels(pixmap: &Pixmap, within: (i32, i32, i32, i32)) -> Vec<(i32, i32)> {
        let (x0, y0, x1, y1) = within;
        let mut found = Vec::new();
        for y in y0..y1 {
            for x in x0..x1 {
                if px(pixmap, x, y) != WHITE {
                    found.push((x, y));
                }
            }
        }
        found
    }

    /// A `T` in a 20px sans-serif at (`x`, `y`), by the baseline asked for.
    fn a_tee(baseline: CanvasTextBaseline, x: f32, y: f32) -> impl FnOnce(&mut CanvasCommands) {
        move |c| {
            c.set_font(uf_layout::parse_font("20px sans-serif").expect("a font"));
            c.set_text_baseline(baseline);
            c.fill_text(x, y, "T", None);
        }
    }

    #[test]
    fn an_outline_is_the_band_around_the_glyphs_edges() {
        // a 10 × 10 square of coverage in a 20 × 20 raster, at (5, 5)
        let (w, h) = (20, 20);
        let mut fill = vec![0u8; w * h];
        for y in 5..15 {
            for x in 5..15 {
                fill[y * w + x] = 255;
            }
        }
        let band = outline(&fill, w, h, 2.0);
        let at = |x: usize, y: usize| u32::from(band[y * w + x]);
        // 2 px wide on either side of the edge, and nothing deep inside or away from it
        for x in [3, 4, 5, 6] {
            assert_eq!(at(x, 10), 255, "x {x}");
        }
        for x in [2, 8] {
            assert_eq!(at(x, 10), 0, "x {x}");
        }
        assert_eq!(at(10, 10), 0);
        assert_eq!(at(10, 2), 0);
        assert_eq!(at(10, 4), 255);

        // narrower than a pixel: the same band at a fraction of its strength
        let thin = outline(&fill, w, h, 0.25);
        assert_eq!(u32::from(thin[10 * w + 5]), 127);
        assert_eq!(u32::from(thin[10 * w + 4]), 127);
        assert_eq!(u32::from(thin[10 * w + 7]), 0);
        assert_eq!(u32::from(thin[10 * w + 3]), 0);
    }

    fn a_translucent_stroke_is_blended_once_joints_and_all(text: &mut TextSystem) {
        // a horizontal run with sharp turns off both of its ends
        let pixmap = page(OWN, AT, text, |c| {
            c.set_stroke_style(PaintStyle::Color(Color::rgba(0, 0, 0, 128)));
            c.set_line_width(3.0);
            c.move_to(1.0, 1.0);
            c.line_to(19.0, 1.0);
            c.line_to(6.0, 11.0);
            c.stroke();
        });
        // half-transparent black over white is this grey — once. A pixel two
        // of the stroke's parts both covered would come out darker.
        let once = (127, 127, 127, 255);
        assert_eq!(px(&pixmap, 20, 9), once);
        let inked = inked_pixels(&pixmap, IN_BOX);
        assert!(inked.len() > 60, "{} pixels inked", inked.len());
        for (x, y) in inked {
            let found = px(&pixmap, x, y);
            assert!(
                found.0 >= once.0 && found.1 >= once.1 && found.2 >= once.2,
                "({x}, {y}) is darker than one blend: {found:?}"
            );
        }
    }

    fn dashes_leave_gaps(text: &mut TextSystem) {
        let dashed = |offset: f32| {
            move |c: &mut CanvasCommands| {
                c.set_stroke_style(PaintStyle::Color(BLUE));
                c.set_line_width(2.0);
                c.set_line_dash(vec![4.0, 4.0]);
                c.set_line_dash_offset(offset);
                c.move_to(0.0, 6.0);
                c.line_to(20.0, 6.0);
                c.stroke();
            }
        };
        let pixmap = page(OWN, AT, text, dashed(0.0));
        for (x, on) in [(2, true), (6, false), (10, true), (14, false), (18, true)] {
            let want = if on { (0, 0, 255, 255) } else { WHITE };
            assert_eq!(px(&pixmap, 10 + x, 13), want, "canvas x {x}");
        }
        // the offset slides the pattern along
        let pixmap = page(OWN, AT, text, dashed(2.0));
        for (x, on) in [
            (1, true),
            (4, false),
            (8, true),
            (12, false),
            (16, true),
            (19, false),
        ] {
            let want = if on { (0, 0, 255, 255) } else { WHITE };
            assert_eq!(px(&pixmap, 10 + x, 13), want, "canvas x {x}");
        }
    }

    fn a_gradient_stays_where_it_was_made(text: &mut TextSystem) {
        let red = Color::rgb(255, 0, 0);
        let blue = Color::rgb(0, 0, 255);
        let stops = || vec![(0.0, red), (1.0, blue)];
        let pixmap = page(OWN, AT, text, |c| {
            let linear = Rc::new(RefCell::new(Gradient {
                kind: GradientKind::Linear {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 20.0,
                    y1: 0.0,
                },
                stops: stops(),
                space: Matrix::IDENTITY,
            }));
            // drawn from a transform that has moved the canvas: the gradient
            // stays where it was made, on the canvas
            c.translate(5.0, 0.0);
            c.set_fill_style(PaintStyle::Gradient(linear));
            c.fill_rect(-5.0, 0.0, 25.0, 12.0);
        });
        let near_red = px(&pixmap, 11, 14);
        assert!(near_red.0 >= 235 && near_red.2 <= 20, "{near_red:?}");
        let near_blue = px(&pixmap, 28, 14);
        assert!(near_blue.0 <= 40 && near_blue.2 >= 215, "{near_blue:?}");

        // radial: from a 2px circle out to one 8px wide about the canvas's
        // centre — the first colour inside, the last beyond (pixel centres
        // sit half a pixel off the integers)
        let pixmap = page(OWN, AT, text, |c| {
            let radial = Rc::new(RefCell::new(Gradient {
                kind: GradientKind::Radial {
                    x0: 10.0,
                    y0: 6.0,
                    r0: 2.0,
                    x1: 10.0,
                    y1: 6.0,
                    r1: 8.0,
                },
                stops: stops(),
                space: Matrix::IDENTITY,
            }));
            c.set_fill_style(PaintStyle::Gradient(radial));
            c.fill_rect(0.0, 0.0, 20.0, 12.0);
        });
        assert_eq!(px(&pixmap, 20, 14), (255, 0, 0, 255));
        assert_eq!(
            px(&pixmap, 21, 14),
            (255, 0, 0, 255),
            "still inside the first circle"
        );
        let between = px(&pixmap, 25, 14);
        assert!(
            (between.0 as i32 - 105).abs() <= 4 && (between.2 as i32 - 150).abs() <= 4,
            "{between:?}"
        );
        assert_eq!(px(&pixmap, 28, 14), (0, 0, 255, 255));
    }

    // The text cases draw on a canvas the size of the whole page, so that a
    // line of 20px text fits on it with room to spare.
    const WHOLE_PAGE: (f32, f32, f32, f32) = (0.0, 0.0, 60.0, 40.0);
    const IN_PAGE: (i32, i32, i32, i32) = (0, 0, 60, 40);

    fn text_sits_on_its_baseline_and_alignment(text: &mut TextSystem) {
        // the alphabetic baseline: a letter with nothing below it stays above its anchor row
        let pixmap = page(
            (60.0, 40.0),
            WHOLE_PAGE,
            text,
            a_tee(CanvasTextBaseline::Alphabetic, 4.0, 10.0),
        );
        let inked = inked_pixels(&pixmap, IN_PAGE);
        assert!(inked.len() > 20, "{} pixels inked", inked.len());
        assert!(
            inked.iter().all(|p| p.1 < 10),
            "the tee hangs below its baseline"
        );
        assert!(
            inked.iter().any(|p| p.1 < 4),
            "the tee should be about 14px tall"
        );
        // the bottom of the font on the anchor: the letter ends a descent higher
        let pixmap = page(
            (60.0, 40.0),
            WHOLE_PAGE,
            text,
            a_tee(CanvasTextBaseline::Bottom, 4.0, 20.0),
        );
        let inked = inked_pixels(&pixmap, IN_PAGE);
        assert!(inked.len() > 20);
        assert!(
            inked.iter().all(|p| p.1 < 15),
            "the tee should end above the font's descent"
        );
        // the top of the font on the anchor: the letter starts an ascent below it
        let pixmap = page(
            (60.0, 40.0),
            WHOLE_PAGE,
            text,
            a_tee(CanvasTextBaseline::Top, 4.0, 2.0),
        );
        let inked = inked_pixels(&pixmap, IN_PAGE);
        assert!(inked.len() > 20);
        assert!(
            inked.iter().all(|p| p.1 >= 9),
            "the tee rises above the top of the font"
        );
        // the middle of the font on the anchor: the letter is centred on it, its top well below
        let pixmap = page(
            (60.0, 40.0),
            WHOLE_PAGE,
            text,
            a_tee(CanvasTextBaseline::Middle, 4.0, 20.0),
        );
        let inked = inked_pixels(&pixmap, IN_PAGE);
        assert!(inked.len() > 20);
        assert!(
            inked.iter().all(|p| p.1 >= 14),
            "the tee should start below the middle"
        );
        assert!(
            inked.iter().any(|p| p.1 > 20),
            "the tee should straddle the middle"
        );

        // right-aligned: the text ends at its anchor
        let pixmap = page((60.0, 40.0), WHOLE_PAGE, text, |c| {
            c.set_font(uf_layout::parse_font("20px sans-serif").expect("a font"));
            c.set_text_align(CanvasTextAlign::Right);
            c.fill_text(30.0, 20.0, "Hello", None);
        });
        let inked = inked_pixels(&pixmap, IN_PAGE);
        assert!(inked.len() > 40, "{} pixels inked", inked.len());
        assert!(
            inked.iter().all(|p| p.0 < 30),
            "the text runs past its anchor"
        );
        assert!(
            inked.iter().any(|p| p.0 < 20),
            "the text should reach back left"
        );
    }

    fn turned_text_is_still_drawn(text: &mut TextSystem) {
        // a quarter turn clockwise: text anchored at the canvas's top left
        // corner runs down the left edge, to the right of its baseline
        let pixmap = page(OWN, AT, text, |c| {
            c.set_font(uf_layout::parse_font("20px sans-serif").expect("a font"));
            c.rotate(std::f32::consts::FRAC_PI_2);
            c.fill_text(0.0, 0.0, "Hello", None);
        });
        let inked = inked_pixels(&pixmap, IN_BOX);
        assert!(inked.len() > 40, "{} pixels inked", inked.len());
        assert!(
            inked.iter().all(|p| p.0 >= 10),
            "nothing should sit left of the baseline"
        );
    }

    fn text_is_measured_as_it_is_drawn(text: &mut TextSystem) {
        let font = uf_layout::parse_font("20px sans-serif").expect("a font");
        let hello = measure_text(text, &font, "Hello", CanvasTextAlign::Left);
        let world = measure_text(text, &font, "Hello World", CanvasTextAlign::Left);
        assert!(
            hello.width > 30.0 && hello.width < 80.0,
            "width {}",
            hello.width
        );
        assert!(
            world.width > hello.width * 1.6,
            "{} {}",
            world.width,
            hello.width
        );
        // the ink starts at the line's left edge and ends about where the advance does
        assert!(hello.left >= 0.0 && hello.left < 3.0, "left {}", hello.left);
        assert!(
            (hello.right - hello.width).abs() < 3.0,
            "right {}",
            hello.right
        );
        assert!(
            hello.ascent > 10.0 && hello.ascent < 18.0,
            "ascent {}",
            hello.ascent
        );
        assert!(hello.descent.abs() <= 1.0, "descent {}", hello.descent);
        // a descender shows in the box, and not beyond the font's own descent
        let gym = measure_text(text, &font, "gym", CanvasTextAlign::Left);
        assert!(gym.descent > 3.0, "descent {}", gym.descent);
        assert!(gym.descent <= hello.font_descent + 0.5);
        assert!(hello.font_ascent >= hello.ascent);
        // centred, the box is measured from the middle of the advance
        let center = measure_text(text, &font, "Hello", CanvasTextAlign::Center);
        assert!((center.left - (hello.width / 2.0 + hello.left)).abs() < 0.01);
    }
    /// A 3 × 3 bitmap, every pixel red: any sample whose four neighbours are
    /// inside the bitmap is pure red.
    fn red_bitmap() -> Rc<uf_layout::CanvasBitmap> {
        Rc::new(uf_layout::CanvasBitmap {
            width: 3,
            height: 3,
            rgba: Rc::new([[255u8, 0, 0, 255]; 9].concat()),
        })
    }

    fn a_drawn_image_lands_where_it_is_sent(text: &mut TextSystem) {
        let bitmap = red_bitmap();
        // at its own size, at the canvas's corner: the image's interior
        // samples are pure red; its last pixel column fades (the sampler
        // blends into the transparency beyond the edge)
        let pixmap = page(OWN, AT, text, |c| {
            c.draw_image(&bitmap, 0.0, 0.0).expect("draws");
        });
        assert_eq!(px(&pixmap, 10, 8), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 11, 9), (255, 0, 0, 255));
        // the last row's samples straddle the image's edge: half transparent,
        // which over the page is this washed red
        assert_eq!(px(&pixmap, 11, 10), (191, 128, 128, 255));
        let faded = px(&pixmap, 12, 8);
        assert!(faded.0 > 180 && faded.1 > 100, "faded edge {faded:?}");
        assert_eq!(px(&pixmap, 14, 8), WHITE, "beyond the image");

        // scaled to twice the size: still red where the samples are interior
        let pixmap = page(OWN, AT, text, |c| {
            c.draw_image_scaled(&bitmap, 0.0, 0.0, Some(6.0), Some(6.0))
                .expect("draws");
        });
        assert_eq!(px(&pixmap, 10, 8), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 12, 10), (255, 0, 0, 255));
        // the last column fades into the page rather than cutting off
        let faded = px(&pixmap, 15, 8);
        assert!(faded.0 > faded.1, "a red fade, {faded:?}");
        assert_eq!(px(&pixmap, 16, 8), WHITE, "beyond the destination");
        assert_eq!(px(&pixmap, 10, 15), WHITE, "beyond the destination");

        // a source rectangle names the part of the image to paint: the same
        // red, in the rectangle the destination says
        let pixmap = page(OWN, AT, text, |c| {
            c.draw_image_part(
                &bitmap,
                Some(Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 3.0,
                    h: 1.0,
                }),
                0.0,
                4.0,
                Some(6.0),
                Some(2.0),
            )
            .expect("draws");
        });
        assert_eq!(px(&pixmap, 10, 12), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 11, 13), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 10, 8), WHITE, "above the destination");
        assert_eq!(px(&pixmap, 10, 15), WHITE, "below the destination");

        // the spec's errors: a source rectangle with no area, or a negative one
        let mut c = uf_layout::CanvasCommands::new();
        let zero = c.draw_image_part(
            &bitmap,
            Some(Rect {
                x: 0.0,
                y: 0.0,
                w: 2.0,
                h: 0.0,
            }),
            0.0,
            0.0,
            None,
            None,
        );
        assert!(
            zero.expect_err("a flat source rect")
                .starts_with("IndexSizeError"),
            "a source rectangle of no height throws"
        );
        let negative = c.draw_image_part(
            &bitmap,
            Some(Rect {
                x: 0.0,
                y: 0.0,
                w: -1.0,
                h: 1.0,
            }),
            0.0,
            0.0,
            None,
            None,
        );
        assert!(
            negative
                .expect_err("a negative source rect")
                .starts_with("IndexSizeError"),
            "a negative source width throws"
        );

        // an image with nothing to show draws nothing, as the spec returns:
        // no size, or size without pixels
        let mut c = uf_layout::CanvasCommands::new();
        for (w, h, rgba) in [
            (0u32, 0u32, Vec::new()),
            (1, 1, Vec::new()),
            (2, 3, Vec::new()),
        ] {
            let empty = Rc::new(uf_layout::CanvasBitmap {
                width: w,
                height: h,
                rgba: Rc::new(rgba),
            });
            c.draw_image(&empty, 0.0, 0.0).expect("nothing to show");
        }
        assert!(c.is_empty());

        // under a quarter turn about the canvas's origin (with the image
        // translated so the turn keeps it on the canvas), it turns
        let pixmap = page(OWN, AT, text, |c| {
            c.translate(3.0, 0.0);
            c.rotate(std::f32::consts::FRAC_PI_2);
            c.draw_image(&bitmap, 0.0, 0.0).expect("draws");
        });
        // the context's (1.5, 1.5) — the image's centre — lands at the
        // canvas's (1.5, 1.5), and samples the image's interior
        assert_eq!(px(&pixmap, 11, 9), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 12, 9), (255, 0, 0, 255));
        assert_eq!(px(&pixmap, 15, 9), WHITE, "beyond the turned image");
    }
}
