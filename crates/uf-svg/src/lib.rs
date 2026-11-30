//! SVG for the engine: an inline `<svg>` element turned into a *picture* —
//! its shapes as paths in the user coordinates of the drawing, with how each
//! is painted — which layout can size a box for and the renderer can paint.
//!
//! Read from the markup: the shapes (`path`, `rect`, `circle`, `ellipse`,
//! `line`, `polyline`, `polygon`), the groups (`g`) and what they inherit
//! (`fill`, `stroke`, `stroke-width`, the opacities, the caps and joins,
//! `fill-rule`), the `transform` attribute and `transform` style, `viewBox`
//! (fitted into the box as `preserveAspectRatio`'s `meet`, centred), a
//! nested `<svg>`, and `<use href="#id">` of something in `<defs>` or a
//! `<symbol>` (which are not drawn by themselves). `currentColor` is the
//! colour of the text around the picture. A `style` attribute overrides the
//! presentation attributes of its element.
//!
//! Left out on purpose: text, images and `foreignObject`, gradients and
//! paints by `url()`, clipping, masking and filters, markers, patterns,
//! stylesheets reaching into the picture, and `preserveAspectRatio` other
//! than the default.

use std::collections::HashMap;

use tiny_skia::{FillRule, LineCap, LineJoin, Path, PathBuilder, Transform};

/// The two optional control points a smooth curve looks back at.
type Point = Option<(f32, f32)>;
use uf_css::Color;
use uf_dom::{attr, tag_name, NodeRef};

/// How one shape is painted.
#[derive(Debug, Clone, PartialEq)]
pub struct Paint {
    /// `None` is `fill: none`.
    pub fill: Option<Color>,
    pub stroke: Option<Color>,
    pub stroke_width: f32,
    pub line_cap: LineCap,
    pub line_join: LineJoin,
    pub fill_rule: FillRule,
    /// The `opacity` of the shape and of every group around it, multiplied.
    pub opacity: f32,
}

/// One shape: its outline (in the user coordinates of the drawing) and paint.
#[derive(Debug, Clone)]
pub struct Shape {
    pub path: Path,
    pub paint: Paint,
}

/// An `<svg>` element's drawing.
#[derive(Debug, Clone)]
pub struct Picture {
    pub shapes: Vec<Shape>,
    /// The size the element takes by itself, in CSS px: its `width` and
    /// `height` attributes, else from the `viewBox`, else 300 × 150.
    pub intrinsic: (f32, f32),
    /// The user coordinates the drawing was made in, from (0, 0): how wide,
    /// how tall — what the box it is painted into is fitted to.
    pub view: (f32, f32),
}

impl Paint {
    /// What SVG starts every element off with: filled black, no stroke.
    fn initial() -> Paint {
        Paint {
            fill: Some(Color::rgb(0, 0, 0)),
            stroke: None,
            stroke_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            fill_rule: FillRule::Winding,
            opacity: 1.0,
        }
    }
}

/// The `viewBox` of an element: least x, least y, width, height.
fn view_box(node: &NodeRef) -> Option<(f32, f32, f32, f32)> {
    let n = numbers(&attr(node, "viewBox")?)?;
    (n.len() >= 4 && n[2] > 0.0 && n[3] > 0.0).then_some((n[0], n[1], n[2], n[3]))
}

/// The size an `<svg>` element takes when nothing else says: its `width` and
/// `height` attributes (in px; a percentage or nothing is not a size), and
/// where only one of them is given, the other from the `viewBox`'s ratio.
/// With neither: 300 × 150, as in a browser.
pub fn intrinsic_size(svg: &NodeRef) -> (f32, f32) {
    let length = |name: &str| attr(svg, name).and_then(|v| number(v.trim()));
    let view = view_box(svg);
    let (mut w, mut h) = (length("width"), length("height"));
    match (w, h, view) {
        (Some(w), None, Some((_, _, vw, vh))) => h = Some(w * vh / vw),
        (None, Some(h), Some((_, _, vw, vh))) => w = Some(h * vw / vh),
        _ => {}
    }
    (w.unwrap_or(300.0), h.unwrap_or(150.0))
}

/// Turn the `<svg>` element `svg` of the document `doc` into a picture.
/// `text_color` is what `currentColor` means inside it.
pub fn build(svg: &NodeRef, doc: &NodeRef, text_color: Color) -> Picture {
    let view = view_box(svg).map_or_else(|| intrinsic_size(svg), |(_, _, w, h)| (w, h));
    let mut out = Vec::new();
    // everything with an id, for `<use>`
    let mut ids = HashMap::new();
    for n in uf_dom::walk(doc) {
        if let Some(id) = attr(&n, "id") {
            ids.insert(id, n);
        }
    }
    // the drawing is made in the viewBox's coordinates, from its corner
    let origin = view_box(svg).map_or(Transform::identity(), |(x, y, _, _)| {
        Transform::from_translate(-x, -y)
    });
    // the root's own presentation attributes are what its children inherit
    let paint = paint_at(svg, Paint::initial(), text_color, view);
    walk(svg, &paint, origin, &mut out, &ids, text_color, view, 0);
    Picture {
        shapes: out,
        view,
        intrinsic: intrinsic_size(svg),
    }
}

/// How deep a picture may nest its groups.
const MAX_DEPTH: u32 = 64;

/// Draw the elements inside `node`.
#[allow(clippy::too_many_arguments)]
fn walk(
    node: &NodeRef,
    paint: &Paint,
    transform: Transform,
    out: &mut Vec<Shape>,
    ids: &HashMap<String, NodeRef>,
    text_color: Color,
    view: (f32, f32),
    depth: u32,
) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in uf_dom::child_elements(node) {
        draw(&child, paint, transform, out, ids, text_color, view, depth);
    }
}

/// Draw one element at `transform`, inheriting `paint`.
#[allow(clippy::too_many_arguments)]
fn draw(
    node: &NodeRef,
    paint: &Paint,
    transform: Transform,
    out: &mut Vec<Shape>,
    ids: &HashMap<String, NodeRef>,
    text_color: Color,
    view: (f32, f32),
    depth: u32,
) {
    let tag = tag_name(node);
    // not drawn by itself (`<use>` draws it), or not at all
    if matches!(
        tag.as_str(),
        "defs"
            | "symbol"
            | "clipPath"
            | "mask"
            | "marker"
            | "pattern"
            | "style"
            | "title"
            | "desc"
            | "metadata"
            | "linearGradient"
            | "radialGradient"
            | "filter"
            | "script"
            | "text"
            | "image"
            | "foreignObject"
    ) || hidden(node)
    {
        return;
    }
    let paint = paint_at(node, paint.clone(), text_color, view);
    // the element's own transform comes first, then those around it
    let own = transform_of(node);
    let inherited = transform;
    let transform = inherited.pre_concat(own);
    match tag.as_str() {
        // an element with a viewBox of its own: a picture fitted into `w × h`
        "svg" | "symbol" => {
            let (w, h) = intrinsic_size(node);
            let at = transform.pre_concat(fitted(node, w, h));
            walk(node, &paint, at, out, ids, text_color, (w, h), depth + 1);
        }
        "use" => {
            let Some(target) = attr(node, "href")
                .or_else(|| attr(node, "xlink:href"))
                .and_then(|h| h.strip_prefix('#').map(str::to_string))
                .and_then(|id| ids.get(&id))
            else {
                return;
            };
            let (x, y) = (
                attr(node, "x")
                    .and_then(|v| number(v.trim()))
                    .unwrap_or(0.0),
                attr(node, "y")
                    .and_then(|v| number(v.trim()))
                    .unwrap_or(0.0),
            );
            // (its transform first, then the move to x and y)
            let at = inherited.pre_concat(Transform::from_translate(x, y).pre_concat(own));
            // a symbol (or an svg) is drawn at the size the <use> names
            let name = tag_name(target);
            let fitted_view = if matches!(name.as_str(), "symbol" | "svg") {
                let (w, h) = (
                    attr(node, "width")
                        .and_then(|v| number(v.trim()))
                        .unwrap_or_else(|| intrinsic_size(target).0),
                    attr(node, "height")
                        .and_then(|v| number(v.trim()))
                        .unwrap_or_else(|| intrinsic_size(target).1),
                );
                Some((w, h))
            } else {
                None
            };
            if let Some((w, h)) = fitted_view {
                let paint = paint_at(target, paint, text_color, (w, h));
                let at = at
                    .pre_concat(fitted(target, w, h))
                    .pre_concat(transform_of(target));
                walk(target, &paint, at, out, ids, text_color, (w, h), depth + 1);
            } else {
                draw(target, &paint, at, out, ids, text_color, view, depth + 1);
            }
        }
        _ => match shape(node, &tag, view) {
            Some(path) => push(out, path, &paint, transform),
            // not a shape: an unknown wrapper; what is inside draws
            None => walk(
                node,
                &paint,
                transform,
                out,
                ids,
                text_color,
                view,
                depth + 1,
            ),
        },
    }
}

/// Whether the element's own style hides it.
fn hidden(node: &NodeRef) -> bool {
    attr(node, "style").is_some_and(|style| {
        uf_css::parse_declarations(&style).iter().any(|d| {
            (d.name == "display" && matches!(d.value, uf_css::Value::None))
                || (d.name == "visibility"
                    && matches!(&d.value, uf_css::Value::Keyword(k) if k == "hidden"))
        })
    })
}

/// The transform that takes an element with a `viewBox` into a box `w × h`:
/// from the viewBox's corner, then fitted (and centred).
fn fitted(node: &NodeRef, w: f32, h: f32) -> Transform {
    view_box(node).map_or(Transform::identity(), |(x, y, vw, vh)| {
        fit((vw, vh), w, h).pre_concat(Transform::from_translate(-x, -y))
    })
}

/// Record a shape, transformed into the drawing's coordinates; it is left
/// out when there is nothing to paint it with.
fn push(out: &mut Vec<Shape>, path: Path, paint: &Paint, transform: Transform) {
    if paint.fill.is_none() && paint.stroke.is_none() {
        return;
    }
    let path = if transform.is_identity() {
        path
    } else {
        let Some(path) = path.transform(transform) else {
            return;
        };
        path
    };
    out.push(Shape {
        path,
        paint: paint.clone(),
    });
}

/// The paint of an element: what it inherits, with its presentation
/// attributes and then its `style` declarations over it.
fn paint_at(node: &NodeRef, mut paint: Paint, text_color: Color, view: (f32, f32)) -> Paint {
    const PROPERTIES: [&str; 9] = [
        "fill",
        "stroke",
        "fill-opacity",
        "stroke-opacity",
        "opacity",
        "stroke-width",
        "stroke-linecap",
        "stroke-linejoin",
        "fill-rule",
    ];
    for name in PROPERTIES {
        if let Some(value) = attr(node, name) {
            set_paint(&mut paint, name, &value, text_color, view);
        }
    }
    for decl in uf_css::parse_declarations(&attr(node, "style").unwrap_or_default()) {
        if !PROPERTIES.contains(&decl.name.as_str()) {
            continue;
        }
        let value = match decl.value {
            uf_css::Value::Color(c) => {
                if decl.name == "fill" {
                    paint.fill = Some(c);
                } else {
                    paint.stroke = Some(c);
                }
                continue;
            }
            uf_css::Value::Keyword(k) => k,
            uf_css::Value::Number(n) => n.to_string(),
            uf_css::Value::Length(l) => l.0.to_string(),
            uf_css::Value::None => "none".to_string(),
            _ => continue,
        };
        set_paint(&mut paint, &decl.name, &value, text_color, view);
    }
    paint
}

/// One paint property's value, applied.
fn set_paint(paint: &mut Paint, name: &str, value: &str, text_color: Color, view: (f32, f32)) {
    let value = value.trim();
    match name {
        "fill" | "stroke" => {
            let colour = paint_colour(value, text_color);
            if name == "fill" {
                paint.fill = colour;
            } else {
                paint.stroke = colour;
            }
        }
        "fill-opacity" | "stroke-opacity" => {
            let a = number(value).unwrap_or(1.0).clamp(0.0, 1.0);
            let slot = if name == "fill-opacity" {
                &mut paint.fill
            } else {
                &mut paint.stroke
            };
            *slot = slot.map(|c| Color::rgba(c.r, c.g, c.b, (c.a as f32 * a).round() as u8));
        }
        "opacity" => paint.opacity *= number(value).unwrap_or(1.0).clamp(0.0, 1.0),
        "stroke-width" => paint.stroke_width = length(value, view.0).unwrap_or(1.0).max(0.0),
        "stroke-linecap" => {
            paint.line_cap = match value {
                "round" => LineCap::Round,
                "square" => LineCap::Square,
                _ => LineCap::Butt,
            }
        }
        "stroke-linejoin" => {
            paint.line_join = match value {
                "round" => LineJoin::Round,
                "bevel" => LineJoin::Bevel,
                _ => LineJoin::Miter,
            }
        }
        "fill-rule" => {
            paint.fill_rule = if value == "evenodd" {
                FillRule::EvenOdd
            } else {
                FillRule::Winding
            }
        }
        _ => {}
    }
}

/// A paint colour: `none`, `currentColor`, or a colour; a paint by `url()`
/// (a gradient) has no stand-in here and paints nothing.
fn paint_colour(value: &str, text_color: Color) -> Option<Color> {
    if value.starts_with("url(") {
        None
    } else {
        match value {
            "" | "none" => None,
            "currentColor" => Some(text_color),
            other => uf_css::parse_color(other),
        }
    }
}

/// The `transform` of an element: its attribute, else the property in its
/// `style`.
fn transform_of(node: &NodeRef) -> Transform {
    let from_style = || {
        attr(node, "style").and_then(|style| {
            uf_css::parse_declarations(&style)
                .into_iter()
                .find_map(|d| {
                    (d.name == "transform").then_some(match d.value {
                        uf_css::Value::Keyword(k) => k,
                        _ => String::new(),
                    })
                })
        })
    };
    parse_transform(
        &attr(node, "transform")
            .or_else(from_style)
            .unwrap_or_default(),
    )
}

/// `translate(..) scale(..) rotate(..) skewX(..) skewY(..) matrix(..)`, one
/// after the other; what does not parse is nothing.
pub fn parse_transform(text: &str) -> Transform {
    let mut t = Transform::identity();
    let mut rest = text;
    while let Some(open) = rest.find('(') {
        let Some(close) = rest[open..].find(')').map(|c| open + c) else {
            break;
        };
        let (name, args) = (rest[..open].trim(), &rest[open + 1..close]);
        let n = numbers(args).unwrap_or_default();
        let first = || n.first().copied().unwrap_or(0.0);
        let step = match name {
            "translate" => Transform::from_translate(first(), n.get(1).copied().unwrap_or(0.0)),
            "scale" => Transform::from_scale(
                n.first().copied().unwrap_or(1.0),
                n.get(1)
                    .copied()
                    .unwrap_or_else(|| n.first().copied().unwrap_or(1.0)),
            ),
            "rotate" => Transform::from_rotate_at(
                first(),
                n.get(1).copied().unwrap_or(0.0),
                n.get(2).copied().unwrap_or(0.0),
            ),
            "skewX" => Transform::from_skew(first().to_radians().tan(), 0.0),
            "skewY" => Transform::from_skew(0.0, first().to_radians().tan()),
            "matrix" if n.len() == 6 => Transform::from_row(n[0], n[1], n[2], n[3], n[4], n[5]),
            _ => Transform::identity(),
        };
        t = t.pre_concat(step);
        rest = &rest[close + 1..];
    }
    t
}

/// The transform that fits a drawing of `view` size into a box `w × h`:
/// scaled by the smaller ratio (`meet`), centred both ways.
pub fn fit(view: (f32, f32), w: f32, h: f32) -> Transform {
    let (sx, sy) = (w / view.0.max(1e-6), h / view.1.max(1e-6));
    let s = sx.min(sy);
    Transform::from_scale(s, s).post_translate((w - view.0 * s) / 2.0, (h - view.1 * s) / 2.0)
}

/// The outline of a shape element, in its own user coordinates; `None` for
/// anything that is not one (or has no size).
fn shape(node: &NodeRef, tag: &str, view: (f32, f32)) -> Option<Path> {
    let len = |name: &str| attr(node, name).and_then(|v| length(v.trim(), view.0));
    let len_or = |name: &str, or: f32| len(name).unwrap_or(or);
    Some(match tag {
        "rect" => {
            let (x, y) = (len_or("x", 0.0), len_or("y", 0.0));
            let (w, h) = (len_or("width", 0.0), len_or("height", 0.0));
            if w <= 0.0 || h <= 0.0 {
                return None;
            }
            let rx = len_or("rx", 0.0).min(w / 2.0);
            let ry = len("ry").unwrap_or(rx).min(h / 2.0);
            if rx > 0.0 && ry > 0.0 {
                let mut b = PathBuilder::new();
                rounded_rect(&mut b, x, y, w, h, rx, ry);
                return b.finish();
            }
            PathBuilder::from_rect(tiny_skia::Rect::from_ltrb(x, y, x + w, y + h)?)
        }
        "circle" => {
            let r = len_or("r", 0.0);
            if r <= 0.0 {
                return None;
            }
            PathBuilder::from_circle(len_or("cx", 0.0), len_or("cy", 0.0), r)?
        }
        "ellipse" => {
            let (rx, ry) = (len_or("rx", 0.0), len_or("ry", 0.0));
            if rx <= 0.0 || ry <= 0.0 {
                return None;
            }
            let (cx, cy) = (len_or("cx", 0.0), len_or("cy", 0.0));
            PathBuilder::from_oval(tiny_skia::Rect::from_ltrb(
                cx - rx,
                cy - ry,
                cx + rx,
                cy + ry,
            )?)?
        }
        "line" => {
            let mut b = PathBuilder::new();
            b.move_to(len_or("x1", 0.0), len_or("y1", 0.0));
            b.line_to(len_or("x2", 0.0), len_or("y2", 0.0));
            b.finish()?
        }
        "polyline" | "polygon" => {
            let points = numbers(&attr(node, "points").unwrap_or_default())?;
            if points.len() < 4 {
                return None;
            }
            let mut b = PathBuilder::new();
            b.move_to(points[0], points[1]);
            for pair in points.as_chunks::<2>().0.iter().skip(1) {
                b.line_to(pair[0], pair[1]);
            }
            if tag == "polygon" {
                b.close();
            }
            b.finish()?
        }
        "path" => parse_path(&attr(node, "d").unwrap_or_default())?,
        _ => return None,
    })
}

/// A rectangle with rounded corners: each corner an arc of the ellipse
/// `rx × ry`, as one cubic.
fn rounded_rect(b: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32) {
    // where a cubic Bezier leaves a quarter circle to meet its endpoint
    const K: f32 = 0.5523;
    b.move_to(x + rx, y);
    b.line_to(x + w - rx, y);
    b.cubic_to(
        x + w - rx + K * rx,
        y,
        x + w,
        y + ry - K * ry,
        x + w,
        y + ry,
    );
    b.line_to(x + w, y + h - ry);
    b.cubic_to(
        x + w,
        y + h - ry + K * ry,
        x + w - rx + K * rx,
        y + h,
        x + w - rx,
        y + h,
    );
    b.line_to(x + rx, y + h);
    b.cubic_to(
        x + rx - K * rx,
        y + h,
        x,
        y + h - ry + K * ry,
        x,
        y + h - ry,
    );
    b.line_to(x, y + ry);
    b.cubic_to(x, y + ry - K * ry, x + rx - K * rx, y, x + rx, y);
    b.close();
}

/// A path's `d`: every command, absolute and relative, with implicit
/// repeats; arcs are approximated by straight pieces. `None` where it does
/// not parse.
pub fn parse_path(d: &str) -> Option<Path> {
    let mut b = PathBuilder::new();
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let mut start: Option<(f32, f32)> = None;
    // the last control points, for the smooth curves that follow
    let (mut last_cubic, mut last_quad): (Point, Point) = (None, None);
    // the command in force, and whether it was written in lower case
    let (mut command, mut relative) = (b' ', false);
    let mut rest = d;
    while !rest.is_empty() {
        let c = rest.as_bytes()[0];
        if c.is_ascii_whitespace() || c == b',' {
            rest = &rest[1..];
            continue;
        }
        if c.is_ascii_alphabetic() {
            command = c.to_ascii_lowercase();
            relative = c.is_ascii_lowercase();
            rest = &rest[1..];
            if command == b'z' {
                if start.is_some() {
                    b.close();
                    (cx, cy) = start.unwrap_or((cx, cy));
                }
                (last_cubic, last_quad) = (None, None);
                continue;
            }
            if !matches!(
                command,
                b'm' | b'l' | b'h' | b'v' | b'c' | b's' | b'q' | b't' | b'a'
            ) {
                return None;
            }
        } else if command == b' ' {
            return None;
        }
        let count = match command {
            b'm' | b'l' | b't' => 2,
            b'h' | b'v' => 1,
            b'c' => 6,
            b's' | b'q' => 4,
            _ => 7,
        };
        let mut a = [0.0f32; 7];
        for slot in a.iter_mut().take(count) {
            // separators between numbers
            rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
            let (n, used) = number_at(rest)?;
            *slot = n;
            rest = &rest[used..];
        }
        let (ox, oy) = if relative { (cx, cy) } else { (0.0, 0.0) };
        let reflect = |last: Option<(f32, f32)>| {
            last.map_or((cx, cy), |(lx, ly)| (2.0 * cx - lx, 2.0 * cy - ly))
        };
        match command {
            b'm' => {
                (cx, cy) = (ox + a[0], oy + a[1]);
                b.move_to(cx, cy);
                start = Some((cx, cy));
                // more pairs after a moveto are linetos
                command = b'l';
                (last_cubic, last_quad) = (None, None);
            }
            b'l' => {
                (cx, cy) = (ox + a[0], oy + a[1]);
                b.line_to(cx, cy);
                (last_cubic, last_quad) = (None, None);
            }
            b'h' => {
                cx = ox + a[0];
                b.line_to(cx, cy);
                (last_cubic, last_quad) = (None, None);
            }
            b'v' => {
                cy = oy + a[0];
                b.line_to(cx, cy);
                (last_cubic, last_quad) = (None, None);
            }
            b'c' => {
                b.cubic_to(
                    ox + a[0],
                    oy + a[1],
                    ox + a[2],
                    oy + a[3],
                    ox + a[4],
                    oy + a[5],
                );
                (cx, cy) = (ox + a[4], oy + a[5]);
                (last_cubic, last_quad) = (Some((ox + a[2], oy + a[3])), None);
            }
            b's' => {
                let (x1, y1) = reflect(last_cubic);
                b.cubic_to(x1, y1, ox + a[0], oy + a[1], ox + a[2], oy + a[3]);
                (cx, cy) = (ox + a[2], oy + a[3]);
                (last_cubic, last_quad) = (Some((ox + a[0], oy + a[1])), None);
            }
            b'q' => {
                b.quad_to(ox + a[0], oy + a[1], ox + a[2], oy + a[3]);
                (cx, cy) = (ox + a[2], oy + a[3]);
                (last_cubic, last_quad) = (None, Some((ox + a[0], oy + a[1])));
            }
            b't' => {
                let (x1, y1) = reflect(last_quad);
                b.quad_to(x1, y1, ox + a[0], oy + a[1]);
                (cx, cy) = (ox + a[0], oy + a[1]);
                (last_cubic, last_quad) = (None, Some((x1, y1)));
            }
            _ => {
                // `a`: an elliptical arc, by its endpoints
                arc(
                    &mut b,
                    cx,
                    cy,
                    a[0],
                    a[1],
                    a[2],
                    a[3] != 0.0,
                    a[4] != 0.0,
                    ox + a[5],
                    oy + a[6],
                );
                (cx, cy) = (ox + a[5], oy + a[6]);
                (last_cubic, last_quad) = (None, None);
            }
        }
    }
    b.finish()
}

/// An elliptical arc from (`x1`, `y1`) to (`x2`, `y2`), by the endpoints
/// (radii, rotation in degrees, the large-arc and sweep flags), as straight
/// pieces along it.
#[allow(clippy::too_many_arguments)]
fn arc(
    b: &mut PathBuilder,
    x1: f32,
    y1: f32,
    rx: f32,
    ry: f32,
    rotation: f32,
    large: bool,
    sweep: bool,
    x2: f32,
    y2: f32,
) {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if rx < 1e-6 || ry < 1e-6 || ((x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6) {
        b.line_to(x2, y2);
        return;
    }
    // the centre of the ellipse (SVG's implementation notes, F.6.5)
    let phi = rotation.to_radians();
    let (cos, sin) = (phi.cos(), phi.sin());
    let (dx, dy) = ((x1 - x2) / 2.0, (y1 - y2) / 2.0);
    let (x1p, y1p) = (cos * dx + sin * dy, -sin * dx + cos * dy);
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        (rx, ry) = (rx * s, ry * s);
    }
    let numerator = (rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p).max(0.0);
    let denominator = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let coef = (numerator / denominator).sqrt() * if large == sweep { -1.0 } else { 1.0 };
    let (cxp, cyp) = (coef * rx * y1p / ry, -coef * ry * x1p / rx);
    let (cx, cy) = (
        cos * cxp - sin * cyp + (x1 + x2) / 2.0,
        sin * cxp + cos * cyp + (y1 + y2) / 2.0,
    );
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    let (ux, uy) = ((x1p - cxp) / rx, (y1p - cyp) / ry);
    let (vx, vy) = ((-x1p - cxp) / rx, (-y1p - cyp) / ry);
    let theta = angle(1.0, 0.0, ux, uy);
    let mut delta = angle(ux, uy, vx, vy);
    if !sweep && delta > 0.0 {
        delta -= std::f32::consts::TAU;
    } else if sweep && delta < 0.0 {
        delta += std::f32::consts::TAU;
    }
    let steps = ((delta.abs() / std::f32::consts::PI * 24.0).ceil() as usize).clamp(4, 96);
    for step in 1..=steps {
        let t = theta + delta * step as f32 / steps as f32;
        let (ex, ey) = (rx * t.cos(), ry * t.sin());
        b.line_to(cx + cos * ex - sin * ey, cy + sin * ex + cos * ey);
    }
}

/// The numbers in a list (`10 20,30`, units allowed and skipped), or `None`
/// where there is something else in it.
pub fn numbers(text: &str) -> Option<Vec<f32>> {
    let mut rest = text;
    let mut out = Vec::new();
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            return (!out.is_empty()).then_some(out);
        }
        let (n, used) = number_at(rest)?;
        out.push(n);
        rest = rest[used..].trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
    }
}

/// A number at the start of `text` with the rest after it, in the grammar of
/// SVG (a sign, digits, a fraction, an exponent): a second dot starts a new
/// number, as in `1.5.5`.
fn number_at(text: &str) -> Option<(f32, usize)> {
    let bytes = text.as_bytes();
    let mut i = usize::from(bytes.first().is_some_and(|b| *b == b'+' || *b == b'-'));
    let digits = i;
    i += bytes[i..].iter().take_while(|b| b.is_ascii_digit()).count();
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        i += bytes[i..].iter().take_while(|b| b.is_ascii_digit()).count();
    }
    if i == digits {
        return None;
    }
    let mut end = i;
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        j += usize::from(matches!(bytes.get(j), Some(b'+' | b'-')));
        let exp = bytes[j..].iter().take_while(|b| b.is_ascii_digit()).count();
        if exp > 0 {
            end = j + exp;
        }
    }
    text[..end].parse::<f32>().ok().map(|n| (n, end))
}

/// A number on its own (`12`, `-1.5e2`).
pub fn number(text: &str) -> Option<f32> {
    let (n, used) = number_at(text.trim())?;
    (used == text.trim().len()).then_some(n)
}

/// A length: a number, bare or in a unit (px, pt, …, all taken at their CSS
/// size); a percentage of `base`.
pub fn length(text: &str, base: f32) -> Option<f32> {
    if let Some(percent) = text.strip_suffix('%') {
        return number(percent).map(|p| p / 100.0 * base);
    }
    let (n, used) = number_at(text)?;
    let scale = match text[used..].trim() {
        "" | "px" => 1.0,
        "pt" => 4.0 / 3.0,
        "pc" => 16.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        _ => return None,
    };
    Some(n * scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uf_dom::{append_child, Node, NodeKind};

    /// An element with attributes.
    fn el(tag: &str, attrs: &[(&str, &str)]) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            for (k, v) in attrs {
                e.set_attr(k, v);
            }
        }
        n
    }

    /// The element, with a child.
    fn with(node: NodeRef, child: NodeRef) -> NodeRef {
        append_child(&node, child);
        node
    }

    /// `<svg …>` holding `children`, in a document, as a picture.
    fn picture(attrs: &[(&str, &str)], children: &[NodeRef]) -> Picture {
        let svg = el("svg", attrs);
        for c in children {
            append_child(&svg, c.clone());
        }
        let doc = Node::new(NodeKind::Document);
        append_child(&doc, svg.clone());
        build(&svg, &doc, Color::rgb(7, 8, 9))
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.05
    }

    /// A shape's bounds as (left, top, right, bottom).
    /// A shape's bounds: (left, top, right, bottom), whole pixels out.
    #[derive(Debug)]
    struct B(f32, f32, f32, f32);

    impl B {
        fn left(&self) -> f32 {
            self.0
        }
        fn top(&self) -> f32 {
            self.1
        }
        fn right(&self) -> f32 {
            self.2
        }
        fn bottom(&self) -> f32 {
            self.3
        }
    }

    fn bounds(shape: &Shape) -> B {
        let b = shape.path.bounds();
        B(b.left(), b.top(), b.right(), b.bottom())
    }

    #[test]
    fn numbers_and_lengths_parse_like_svg() {
        assert_eq!(numbers("10 20,30"), Some(vec![10.0, 20.0, 30.0]));
        // a second dot starts a new number, and so does a sign
        assert_eq!(numbers("1.5.5"), Some(vec![1.5, 0.5]));
        assert_eq!(numbers("1e2-.5"), Some(vec![100.0, -0.5]));
        // units are skipped
        assert_eq!(numbers("10px 2em"), Some(vec![10.0, 2.0]));
        assert_eq!(numbers(""), None);
        assert_eq!(numbers("10 x"), None);
        assert_eq!(number("-1.5e2"), Some(-150.0));
        assert_eq!(number("12px"), None, "a number is bare");
        assert_eq!(length("50%", 200.0), Some(100.0));
        assert_eq!(length("12pt", 0.0), Some(16.0));
        assert_eq!(length("2in", 0.0), Some(192.0));
        assert_eq!(length("abc", 0.0), None);
    }

    #[test]
    fn path_data_becomes_an_outline() {
        let b = parse_path("M0 0 L20 0 L0 20 Z").unwrap().bounds();
        assert!(
            near(b.left(), 0.0)
                && near(b.top(), 0.0)
                && near(b.right(), 20.0)
                && near(b.bottom(), 20.0)
        );
        // relative commands; the pairs after a `moveto` go on as `lineto`s
        let b = parse_path("m5 5 10 0 0 10 z").unwrap().bounds();
        assert!(
            near(b.left(), 5.0)
                && near(b.top(), 5.0)
                && near(b.right(), 15.0)
                && near(b.bottom(), 15.0)
        );
        // horizontal and vertical, with every kind of separator
        let b = parse_path("M0,0 h20v20 h-20 z").unwrap().bounds();
        assert!(near(b.right(), 20.0) && near(b.bottom(), 20.0));
        // a path's bounds take its control points in: the hull of a curve, so
        // (this one peaks at y = 7.5 inside it)
        let b = parse_path("M0 0C0 10 10 10 10 0").unwrap().bounds();
        assert!(near(b.right(), 10.0) && near(b.bottom(), 10.0), "{b:?}");
        // a smooth cubic reflects the control point before it
        let s = parse_path("M0 0 C0 10 10 10 10 0 S20 -10 20 0").unwrap();
        assert!(s.bounds().top() < -2.0, "{:?}", s.bounds());
        // a smooth quadratic the one before it
        let t = parse_path("M0 0 Q5 10 10 0 T20 0").unwrap();
        assert!(
            t.bounds().top() < 6.0 && t.bounds().bottom() > 3.0,
            "{:?}",
            t.bounds()
        );
        // an arc runs round to its endpoint: a half circle of radius 10, above
        let b = parse_path("M0 0 A10 10 0 0 1 20 0").unwrap().bounds();
        assert!(
            near(b.left(), 0.0)
                && near(b.right(), 20.0)
                && near(b.top(), -10.0)
                && b.bottom() > -1.0
                && b.bottom() < 0.01,
            "{b:?}"
        );
        // ... and below with the sweep flag the other way
        let b = parse_path("M0 0 A10 10 0 0 0 20 0").unwrap().bounds();
        assert!(near(b.top(), 0.0) && near(b.bottom(), 10.0), "{b:?}");
        // what is not path data is nothing
        assert!(parse_path("").is_none());
        assert!(parse_path("M0 0 X5").is_none());
    }

    #[test]
    fn shapes_carry_their_paint_and_inherit_it() {
        let pic = picture(
            &[("viewBox", "0 0 40 40")],
            &[
                el(
                    "rect",
                    &[
                        ("width", "10"),
                        ("height", "5"),
                        ("fill", "red"),
                        ("stroke", "blue"),
                        ("stroke-width", "2"),
                    ],
                ),
                el(
                    "circle",
                    &[
                        ("cx", "20"),
                        ("cy", "20"),
                        ("r", "5"),
                        ("fill", "none"),
                        ("stroke", "currentColor"),
                    ],
                ),
                with(
                    el("g", &[("fill", "green"), ("opacity", "0.5")]),
                    el(
                        "rect",
                        &[("x", "1"), ("y", "1"), ("width", "2"), ("height", "2")],
                    ),
                ),
                // the style wins over the attribute
                el(
                    "path",
                    &[
                        ("d", "M0 0h1v1z"),
                        ("fill", "red"),
                        ("style", "fill: rgb(1, 2, 3); fill-opacity: 0.5"),
                    ],
                ),
                // a line with a stroke and no fill is a shape
                el(
                    "line",
                    &[
                        ("x1", "0"),
                        ("y1", "0"),
                        ("x2", "10"),
                        ("y2", "0"),
                        ("stroke", "black"),
                    ],
                ),
                // nothing to paint with: left out
                el("rect", &[("width", "3"), ("height", "3"), ("fill", "none")]),
                // no size: no shape
                el(
                    "rect",
                    &[("width", "0"), ("height", "3"), ("fill", "black")],
                ),
                // hidden by its style
                el(
                    "rect",
                    &[("width", "3"), ("height", "3"), ("style", "display: none")],
                ),
            ],
        );
        assert_eq!(pic.view, (40.0, 40.0));
        assert_eq!(pic.shapes.len(), 5, "{}", pic.shapes.len());
        let (r, c, g, p, l) = (
            &pic.shapes[0],
            &pic.shapes[1],
            &pic.shapes[2],
            &pic.shapes[3],
            &pic.shapes[4],
        );
        assert_eq!(r.paint.fill, Some(Color::rgb(255, 0, 0)));
        assert_eq!(
            (r.paint.stroke, r.paint.stroke_width),
            (Some(Color::rgb(0, 0, 255)), 2.0)
        );
        assert_eq!(c.paint.fill, None, "fill: none");
        assert_eq!(
            c.paint.stroke,
            Some(Color::rgb(7, 8, 9)),
            "currentColor is the text's colour"
        );
        assert!(near(bounds(c).left(), 15.0) && near(bounds(c).bottom(), 25.0));
        assert_eq!(
            g.paint.fill,
            Some(Color::rgb(0, 128, 0)),
            "inherited from the group"
        );
        assert!(near(g.paint.opacity, 0.5));
        assert!(near(bounds(g).left(), 1.0) && near(bounds(g).right(), 3.0));
        // the style's colour, at the style's fill-opacity
        assert_eq!(p.paint.fill, Some(Color::rgba(1, 2, 3, 128)));
        assert!(near(bounds(p).right(), 1.0));
        assert_eq!(l.paint.fill, Some(Color::rgb(0, 0, 0)), "the default fill");
        assert!(near(bounds(l).top(), 0.0) && near(bounds(l).right(), 10.0));
    }

    #[test]
    fn groups_transform_what_is_inside() {
        let pic = picture(
            &[],
            &[
                with(
                    el("g", &[("transform", "translate(10,20) scale(2)")]),
                    el("rect", &[("width", "5"), ("height", "5")]),
                ),
                // a quarter turn about the origin takes (10, 0) to (0, 10)
                el(
                    "rect",
                    &[
                        ("x", "10"),
                        ("y", "0"),
                        ("width", "4"),
                        ("height", "2"),
                        ("transform", "rotate(90)"),
                    ],
                ),
                // the transform property, in a style
                el(
                    "rect",
                    &[
                        ("width", "1"),
                        ("height", "1"),
                        ("style", "transform: translate(100px, 50px)"),
                    ],
                ),
                el(
                    "ellipse",
                    &[("cx", "3"), ("cy", "3"), ("rx", "3"), ("ry", "1")],
                ),
                el("polygon", &[("points", "0,0 4,0 0,4")]),
                el(
                    "rect",
                    &[
                        ("x", "1"),
                        ("y", "1"),
                        ("width", "8"),
                        ("height", "4"),
                        ("rx", "2"),
                    ],
                ),
            ],
        );
        assert_eq!(pic.shapes.len(), 6);
        let (g, r, s, e, p, rr) = (
            &pic.shapes[0],
            &pic.shapes[1],
            &pic.shapes[2],
            &pic.shapes[3],
            &pic.shapes[4],
            &pic.shapes[5],
        );
        let b = bounds(g);
        assert!(
            near(b.left(), 10.0)
                && near(b.right(), 20.0)
                && near(b.top(), 20.0)
                && near(b.bottom(), 30.0),
            "{b:?}"
        );
        let b = bounds(r);
        assert!(
            near(b.left(), -2.0)
                && near(b.right(), 0.0)
                && near(b.top(), 10.0)
                && near(b.bottom(), 14.0),
            "{b:?}"
        );
        assert!(near(bounds(s).left(), 100.0) && near(bounds(s).top(), 50.0));
        assert!(near(bounds(e).left(), 0.0) && near(bounds(e).bottom(), 4.0));
        assert!(near(bounds(p).right(), 4.0));
        let b = bounds(rr);
        assert!(
            near(b.left(), 1.0) && near(b.right(), 9.0) && near(b.bottom(), 5.0),
            "{b:?}"
        );
    }

    #[test]
    fn use_draws_a_symbol_fitted_to_its_size() {
        let symbol = with(
            el("symbol", &[("id", "i"), ("viewBox", "0 0 10 10")]),
            el("rect", &[("width", "10"), ("height", "10")]),
        );
        // on its own a symbol is not drawn
        assert!(picture(&[], std::slice::from_ref(&symbol))
            .shapes
            .is_empty());
        let use_el = el(
            "use",
            &[
                ("href", "#i"),
                ("x", "5"),
                ("y", "5"),
                ("width", "20"),
                ("height", "10"),
                ("fill", "red"),
            ],
        );
        let pic = picture(
            &[("viewBox", "0 0 40 40")],
            &[with(el("defs", &[]), symbol), use_el],
        );
        assert_eq!(pic.shapes.len(), 1);
        // scaled by the smaller ratio (1), centred across the 20 it was given
        let b = bounds(&pic.shapes[0]);
        assert!(
            near(b.left(), 10.0)
                && near(b.right(), 20.0)
                && near(b.top(), 5.0)
                && near(b.bottom(), 15.0),
            "{b:?}"
        );
        assert_eq!(
            pic.shapes[0].paint.fill,
            Some(Color::rgb(255, 0, 0)),
            "the paint comes from the <use>"
        );
        // a plain shape in <defs>: drawn as it is, moved by x and y
        let dot = el(
            "circle",
            &[("id", "d"), ("cx", "1"), ("cy", "1"), ("r", "1")],
        );
        let pic = picture(
            &[],
            &[
                with(el("defs", &[]), dot),
                el("use", &[("xlink:href", "#d"), ("x", "10"), ("y", "20")]),
            ],
        );
        let b = bounds(&pic.shapes[0]);
        assert!(near(b.left(), 10.0) && near(b.top(), 20.0) && near(b.right(), 12.0));
        // a <use> of what is not there draws nothing
        assert!(picture(&[], &[el("use", &[("href", "#nope")])])
            .shapes
            .is_empty());
    }

    #[test]
    fn sizes_and_the_view_box() {
        assert_eq!(
            intrinsic_size(&el("svg", &[("width", "24"), ("height", "1e2")])),
            (24.0, 100.0)
        );
        // one of them from the viewBox's ratio
        assert_eq!(
            intrinsic_size(&el("svg", &[("width", "20"), ("viewBox", "0 0 10 5")])),
            (20.0, 10.0)
        );
        assert_eq!(
            intrinsic_size(&el("svg", &[("height", "9"), ("viewBox", "0 0 3 1")])),
            (27.0, 9.0)
        );
        // nothing says: the browser's default
        assert_eq!(intrinsic_size(&el("svg", &[])), (300.0, 150.0));
        assert_eq!(
            intrinsic_size(&el("svg", &[("width", "50%")])),
            (300.0, 150.0),
            "a percentage is no size"
        );
        // the viewBox's corner is the picture's origin, its size its view
        let pic = picture(
            &[("viewBox", "10 10 20 20")],
            &[el(
                "rect",
                &[("x", "10"), ("y", "10"), ("width", "5"), ("height", "5")],
            )],
        );
        assert_eq!(pic.view, (20.0, 20.0));
        assert!(
            near(bounds(&pic.shapes[0]).left(), 0.0) && near(bounds(&pic.shapes[0]).top(), 0.0)
        );
        // fitted into a box: the smaller ratio, centred
        let t = fit((10.0, 5.0), 20.0, 20.0);
        let (mut a, mut b) = (
            tiny_skia::Point::from_xy(0.0, 0.0),
            tiny_skia::Point::from_xy(10.0, 5.0),
        );
        t.map_point(&mut a);
        t.map_point(&mut b);
        assert!(
            near(a.x, 0.0) && near(a.y, 5.0) && near(b.x, 20.0) && near(b.y, 15.0),
            "{a:?} {b:?}"
        );
    }
}
