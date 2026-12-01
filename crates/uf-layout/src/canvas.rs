//! `<canvas>`: what a page has told its 2D contexts to draw.
//!
//! The shell records each call of a `CanvasRenderingContext2D` here (see
//! `shell/src/canvas.rs`); layout carries the list on the element's box, and
//! the renderer replays it into the box's padding area, scaled from the
//! canvas's own pixel coordinates to the box.
//!
//! The list holds draws only — fill, stroke, text, clear — and each carries a
//! snapshot of the drawing state it was made under ([`CanvasState`]).
//! `save()`/`restore()` and the style writes live in the state alone, so they
//! cost nothing in the list, and the renderer is a plain loop over draws that
//! mean the same thing wherever they sit.
//!
//! A fresh canvas (nothing drawn, or `clearRect` over everything) paints as
//! transparent, per the spec: the page behind it shows through.

use std::cell::RefCell;
use std::rc::Rc;

use crate::Rect;
use uf_css::Color;
use uf_text::FontSpec;

// ---------------------------------------------------------------- transforms

/// An affine transform as the canvas spells it:
/// `x' = a·x + c·y + e`, `y' = b·x + d·y + f`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matrix {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
    pub e: f32,
    pub f: f32,
}

impl Matrix {
    pub const IDENTITY: Matrix = Matrix {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    /// What `translate(x, y)` stands for.
    pub fn translate(x: f32, y: f32) -> Matrix {
        Matrix {
            e: x,
            f: y,
            ..Matrix::IDENTITY
        }
    }

    /// What `scale(x, y)` stands for.
    pub fn scale(x: f32, y: f32) -> Matrix {
        Matrix {
            a: x,
            d: y,
            ..Matrix::IDENTITY
        }
    }

    /// A rotation by `radians`: clockwise on screen, where y grows downwards.
    pub fn rotate(radians: f32) -> Matrix {
        let (sin, cos) = radians.sin_cos();
        Matrix {
            a: cos,
            b: sin,
            c: -sin,
            d: cos,
            e: 0.0,
            f: 0.0,
        }
    }

    /// `self` applied once `other` has been: a point goes through `other`
    /// first. (A `translate` call followed by a `scale` call is
    /// `translate.after(scale)`.)
    pub fn after(&self, other: &Matrix) -> Matrix {
        Matrix {
            a: self.a * other.a + self.c * other.b,
            b: self.b * other.a + self.d * other.b,
            c: self.a * other.c + self.c * other.d,
            d: self.b * other.c + self.d * other.d,
            e: self.a * other.e + self.c * other.f + self.e,
            f: self.b * other.e + self.d * other.f + self.f,
        }
    }

    /// Where `self` sends the point (`x`, `y`).
    pub fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// The transform that undoes `self`; `None` when it flattens space (a
    /// zero scale), which cannot be undone.
    pub fn invert(&self) -> Option<Matrix> {
        let det = self.a * self.d - self.b * self.c;
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let inv = 1.0 / det;
        let (a, b, c, d) = (self.d * inv, -self.b * inv, -self.c * inv, self.a * inv);
        Some(Matrix {
            a,
            b,
            c,
            d,
            e: -(a * self.e + c * self.f),
            f: -(b * self.e + d * self.f),
        })
    }

    /// By how much a length grows under `self` (the geometric mean of the
    /// two axis scales): what a stroke width or a font goes by.
    pub fn scale_factor(&self) -> f32 {
        (self.a * self.d - self.b * self.c).abs().sqrt()
    }

    /// No rotation or shear: the axes point where they did.
    pub fn is_axis_aligned(&self) -> bool {
        self.b == 0.0 && self.c == 0.0
    }

    pub fn is_finite(&self) -> bool {
        self.a.is_finite()
            && self.b.is_finite()
            && self.c.is_finite()
            && self.d.is_finite()
            && self.e.is_finite()
            && self.f.is_finite()
    }
}

// ---------------------------------------------------------------- styles

/// A keyword of one of the canvas's enumerated attributes. The keywords are
/// case-sensitive, as the spec's are.
macro_rules! keyword_enum {
    ($($ty:ident { $($name:literal => $variant:ident),* $(,)? })*) => {$(
        impl $ty {
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some($ty::$variant),)*
                    _ => None,
                }
            }

            pub fn name(&self) -> &'static str {
                match self {
                    $($ty::$variant => $name,)*
                }
            }
        }
    )*};
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasLineCap {
    Butt,
    Round,
    Square,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasLineJoin {
    Round,
    Bevel,
    Miter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasTextAlign {
    Start,
    End,
    Left,
    Right,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasTextBaseline {
    Top,
    Hanging,
    Middle,
    Alphabetic,
    Ideographic,
    Bottom,
}

keyword_enum! {
    CanvasLineCap { "butt" => Butt, "round" => Round, "square" => Square }
    CanvasLineJoin { "round" => Round, "bevel" => Bevel, "miter" => Miter }
    CanvasTextAlign {
        "start" => Start, "end" => End, "left" => Left, "right" => Right, "center" => Center
    }
    CanvasTextBaseline {
        "top" => Top, "hanging" => Hanging, "middle" => Middle,
        "alphabetic" => Alphabetic, "ideographic" => Ideographic, "bottom" => Bottom
    }
}

impl CanvasTextAlign {
    /// Where the anchor sits across the text's advance: 0 at its left edge,
    /// 1 at its right. `Start` and `End` go by the page's direction, which
    /// is taken to be left to right.
    pub fn anchor(&self) -> f32 {
        match self {
            CanvasTextAlign::Start | CanvasTextAlign::Left => 0.0,
            CanvasTextAlign::Center => 0.5,
            CanvasTextAlign::End | CanvasTextAlign::Right => 1.0,
        }
    }
}

/// What a fill or a stroke is painted with.
#[derive(Debug, Clone, PartialEq)]
pub enum PaintStyle {
    Color(Color),
    Gradient(Rc<RefCell<Gradient>>),
}

impl PaintStyle {
    /// The colour, for a gradient the one at the point (`x`, `y`) of its
    /// own space.
    pub fn color_at(&self, x: f32, y: f32) -> Color {
        match self {
            PaintStyle::Color(c) => *c,
            PaintStyle::Gradient(g) => g.borrow().color_at(x, y),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientKind {
    Linear {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Radial {
        x0: f32,
        y0: f32,
        r0: f32,
        x1: f32,
        y1: f32,
        r1: f32,
    },
}

/// A gradient, as `createLinearGradient`/`createRadialGradient` make one.
/// Its coordinates are in the space the context had when it was made
/// (`space` takes them to canvas px), and its stops are live: a stop added
/// later counts for every draw made after it.
#[derive(Debug, Clone, PartialEq)]
pub struct Gradient {
    pub kind: GradientKind,
    /// By offset, from 0 to 1.
    pub stops: Vec<(f32, Color)>,
    pub space: Matrix,
}

impl Gradient {
    /// Add a stop, keeping the list ordered by offset. (The caller has made
    /// sure `offset` is within 0..=1.)
    pub fn add_color_stop(&mut self, offset: f32, color: Color) {
        let at = self
            .stops
            .partition_point(|(o, _)| *o <= offset)
            .min(self.stops.len());
        self.stops.insert(at, (offset, color));
    }

    /// The colour at the point (`x`, `y`) of the gradient's own space.
    pub fn color_at(&self, x: f32, y: f32) -> Color {
        let t = match self.kind {
            GradientKind::Linear { x0, y0, x1, y1 } => {
                let (dx, dy) = (x1 - x0, y1 - y0);
                let len2 = dx * dx + dy * dy;
                // a gradient between one point and itself paints nothing
                if len2 <= 1e-12 {
                    return Color::TRANSPARENT;
                }
                ((x - x0) * dx + (y - y0) * dy) / len2
            }
            GradientKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } => match radial_position(x, y, x0, y0, r0, x1, y1, r1) {
                Some(t) => t,
                None => return Color::TRANSPARENT,
            },
        };
        stops_color(&self.stops, t)
    }
}

/// Where (`x`, `y`) sits among a radial gradient's circles: 0 on the first
/// circle, 1 on the second, and past either end where the family still
/// reaches — so that the first colour carries on inside the first circle and
/// the last beyond the second. `None` where no circle of the family passes.
///
/// The family interpolates centre and radius together: circle `t` has its
/// centre at `c0 + t·(c1 − c0)` and radius `r0 + t·(r1 − r0)`. The spec paints
/// them from the largest `t` down, each only where nothing was painted yet,
/// so a point takes the largest `t` whose circle it lies on.
// a radial gradient's two circles, and the point
#[allow(clippy::too_many_arguments)]
fn radial_position(
    x: f32,
    y: f32,
    x0: f32,
    y0: f32,
    r0: f32,
    x1: f32,
    y1: f32,
    r1: f32,
) -> Option<f32> {
    // every circle of the family is one and the same circle: nothing to shade
    if x0 == x1 && y0 == y1 && r0 == r1 {
        return None;
    }
    let (dr, dx, dy) = (r1 - r0, x1 - x0, y1 - y0);
    // the point lies on circle t when a·t² + b·t + c = 0
    let a = dx * dx + dy * dy - dr * dr;
    let b = -2.0 * (dx * (x - x0) + dy * (y - y0) + r0 * dr);
    let c = (x - x0) * (x - x0) + (y - y0) * (y - y0) - r0 * r0;
    // what counts as nothing next to these: a discriminant or a radius that
    // only misses zero by rounding (at the family's centre, or where it
    // closes to a point) is zero
    let slack = 1e-4 * (b * b + r0 * r0 + r1 * r1 + 1.0);
    let roots = if a.abs() < 1e-9 {
        // one circle inside the other, touching: the family is found from a
        // line, and not at all where that line is flat
        if b.abs() < 1e-9 {
            return None;
        }
        [-c / b, f32::NEG_INFINITY]
    } else {
        let disc = b * b - 4.0 * a * c;
        // off the cone the circles sweep: nothing passes here
        if disc < -slack {
            return None;
        }
        let root = disc.max(0.0).sqrt();
        [(-b - root) / (2.0 * a), (-b + root) / (2.0 * a)]
    };
    roots
        .into_iter()
        .filter(|&t| r0 + t * dr > -slack)
        .reduce(f32::max)
}

/// The colour of `stops` (ordered by offset) at `t`: the first stop's before
/// it, the last's after, interpolated in between — as the spec has it, in
/// straight RGBA.
fn stops_color(stops: &[(f32, Color)], t: f32) -> Color {
    let Some(&(first_at, first)) = stops.first() else {
        return Color::TRANSPARENT;
    };
    if t <= first_at {
        return first;
    }
    for (&(a_at, a), &(b_at, b)) in stops.iter().zip(stops.iter().skip(1)) {
        if t <= b_at {
            return lerp_color(a, b, (t - a_at) / (b_at - a_at).max(1e-9));
        }
    }
    stops.last().map_or(Color::TRANSPARENT, |stop| stop.1)
}

/// The colour `t` of the way from `a` to `b` (0 to 1).
fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let mix = |ca: u8, cb: u8| (f32::from(ca) + (f32::from(cb) - f32::from(ca)) * t).round() as u8;
    Color::rgba(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b), mix(a.a, b.a))
}

// ---------------------------------------------------------------- fonts

/// The size a context's font starts at (px).
pub const INITIAL_FONT_SIZE: f32 = 10.0;

/// The canvas's `font`, from its shorthand.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasFont {
    /// Size, weight, style and the family to shape with, in canvas px. The
    /// family is the first the page lists that can be used ([`Self::resolve`]
    /// goes down the list for the rest).
    pub spec: FontSpec,
    /// The families as written, in order of preference.
    pub families: Vec<String>,
    /// What `ctx.font` reads back as.
    pub css: String,
}

impl CanvasFont {
    /// The font a context starts with: `10px sans-serif`.
    pub fn initial() -> CanvasFont {
        CanvasFont {
            spec: FontSpec {
                size_px: INITIAL_FONT_SIZE,
                weight: 400,
                italic: false,
                family: uf_text::FamilyKind::Sans,
                web: None,
            },
            families: vec!["sans-serif".to_string()],
            css: "10px sans-serif".to_string(),
        }
    }

    /// The spec to shape with: the first family that can be used as the text
    /// system has it — a `@font-face` the page loaded, else the first generic
    /// family, else the sans-serif default — at `scale` times the size (1 for
    /// canvas px).
    pub fn resolve(&self, text: &uf_text::TextSystem, scale: f32) -> FontSpec {
        let mut spec = self.spec.clone();
        spec.size_px *= scale;
        for family in &self.families {
            if let Some(kind) = generic_family(family) {
                spec.family = kind;
                spec.web = None;
                return spec;
            }
            if let Some(real) = text.web_family_name(family) {
                spec.web = Some(real);
                return spec;
            }
        }
        spec.family = uf_text::FamilyKind::Sans;
        spec.web = None;
        spec
    }
}

/// The `font` shorthand as the 2D context takes it:
/// `[italic | oblique] [small-caps] [bold | 100–900] <size>px[/<line-height>]
/// <family>[, <family>...]`. `None` for anything else — the context then
/// keeps the font it had.
pub fn parse_font(value: &str) -> Option<CanvasFont> {
    let mut italic = false;
    let mut weight = 400u16;
    let mut rest = value.trim();
    // style, variant and weight come first, in any order
    loop {
        let (word, tail) = split_word(rest);
        match word.to_ascii_lowercase().as_str() {
            "italic" | "oblique" => italic = true,
            "bold" => weight = 700,
            "normal" | "small-caps" => {}
            other => match other.parse::<u16>() {
                Ok(n) if (100..=900).contains(&n) => weight = n,
                _ => break,
            },
        }
        rest = tail;
    }
    // the size (`<n>px`), with an optional line-height after a slash
    let (size, tail) = leading_number(rest)?;
    let after_size = tail.strip_prefix("px")?.trim_start();
    let after_size = match after_size.strip_prefix('/') {
        Some(line_height) => skip_word(line_height),
        None => after_size,
    };
    let rest = after_size.trim_start();
    if !(size.is_finite() && size > 0.0) || rest.is_empty() {
        return None;
    }
    let families: Vec<String> = rest
        .split(',')
        .map(|family| unquote(family.trim()).to_string())
        .collect();
    if families.iter().all(String::is_empty) {
        return None;
    }
    let family = families
        .iter()
        .find_map(|f| generic_family(f))
        .unwrap_or(uf_text::FamilyKind::Sans);
    // `ctx.font` as the browser writes it back: style, weight (left out when
    // normal, `bold` at 700), size, and the families as given
    let mut css = String::new();
    if italic {
        css.push_str("italic ");
    }
    match weight {
        400 => {}
        700 => css.push_str("bold "),
        // (the parser admits no weight outside 100–900)
        other => css.push_str(&format!("{other} ")),
    }
    css.push_str(&format!("{size}px {}", families.join(", ")));
    Some(CanvasFont {
        spec: FontSpec {
            size_px: size,
            weight,
            italic,
            family,
            web: None,
        },
        families,
        css,
    })
}

/// The generic family `name` names, if it is one.
fn generic_family(name: &str) -> Option<uf_text::FamilyKind> {
    match name {
        "sans-serif" | "ui-sans-serif" | "system-ui" => Some(uf_text::FamilyKind::Sans),
        "serif" | "ui-serif" => Some(uf_text::FamilyKind::Serif),
        "monospace" | "ui-monospace" => Some(uf_text::FamilyKind::Mono),
        _ => None,
    }
}

/// The first whitespace-delimited word of `value`, and what follows it.
fn split_word(value: &str) -> (&str, &str) {
    match value.find(char::is_whitespace) {
        Some(at) => (&value[..at], value[at..].trim_start()),
        None => (value, ""),
    }
}

/// `value` without its first word.
fn skip_word(value: &str) -> &str {
    split_word(value).1
}

/// A family name without the quotes a page may have put around it.
fn unquote(name: &str) -> &str {
    name.strip_prefix('"')
        .and_then(|n| n.strip_suffix('"'))
        .or_else(|| name.strip_prefix('\'').and_then(|n| n.strip_suffix('\'')))
        .unwrap_or(name)
}

/// The number `value` starts with, and the rest of it.
fn leading_number(value: &str) -> Option<(f32, &str)> {
    let end = value
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(value.len());
    let (n, rest) = value.split_at(end);
    Some((n.parse().ok()?, rest))
}

// ---------------------------------------------------------------- paths

/// One run of a path's outline: straight pieces, closed back on itself or
/// left open.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Subpath {
    pub points: Vec<(f32, f32)>,
    pub closed: bool,
}

/// A path as the 2D context builds one, in the context's own coordinates at
/// the time (curves and arcs are flattened as they come in).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Path {
    pub subpaths: Vec<Subpath>,
}

/// Curves are flattened until no piece leaves the true curve by more than
/// this, in the path's own units.
const FLATNESS: f32 = 0.25;
const MAX_DEPTH: u8 = 16;

impl Path {
    /// Whether there is nothing to draw: no subpath has two points.
    pub fn is_empty(&self) -> bool {
        self.subpaths.iter().all(|s| s.points.len() < 2)
    }

    /// The point the next piece starts from, if there is one: the start of
    /// the last subpath once it is closed, its end otherwise.
    pub fn current_point(&self) -> Option<(f32, f32)> {
        let last = self.subpaths.last().filter(|s| !s.points.is_empty())?;
        Some(if last.closed {
            last.points[0]
        } else {
            *last.points.last().expect("checked non-empty")
        })
    }

    /// Start a new subpath at (`x`, `y`).
    pub fn move_to(&mut self, x: f32, y: f32) {
        self.subpaths.push(Subpath {
            points: vec![(x, y)],
            closed: false,
        });
    }

    /// A straight piece to (`x`, `y`). With no path yet it starts one there;
    /// after a closed subpath, the new one begins where that one began.
    pub fn line_to(&mut self, x: f32, y: f32) {
        if self
            .subpaths
            .last()
            .is_none_or(|s| s.closed || s.points.is_empty())
        {
            let start = self.subpaths.last().and_then(|s| s.points.first().copied());
            match start {
                Some((sx, sy)) => self.move_to(sx, sy),
                None => self.move_to(x, y),
            }
        }
        self.subpaths
            .last_mut()
            .expect("a subpath was just made sure of")
            .points
            .push((x, y));
    }

    /// Close the current subpath. With none, nothing happens.
    pub fn close(&mut self) {
        if let Some(last) = self.subpaths.last_mut() {
            if !last.points.is_empty() {
                last.closed = true;
            }
        }
    }

    /// `rect()`: a closed subpath of its own, after which the path's current
    /// point is the rectangle's top left corner.
    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.subpaths.push(Subpath {
            points: vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)],
            closed: true,
        });
    }

    /// `arc()`: the arc's pieces, joined to the current point by a straight
    /// piece when there is an open subpath (a new subpath at the arc's start
    /// otherwise).
    pub fn arc(&mut self, x: f32, y: f32, r: f32, start: f32, end: f32, anticlockwise: bool) {
        let first = (x + r * start.cos(), y + r * start.sin());
        self.join(first);
        self.extend(arc_points(x, y, r, start, end, anticlockwise));
    }

    /// `ellipse()`: the arc with two radii and a rotation of its own.
    // the canvas API's own argument list
    #[allow(clippy::too_many_arguments)]
    pub fn ellipse(
        &mut self,
        x: f32,
        y: f32,
        rx: f32,
        ry: f32,
        rotation: f32,
        start: f32,
        end: f32,
        anticlockwise: bool,
    ) {
        let first = ellipse_point(x, y, rx, ry, rotation, start);
        self.join(first);
        self.extend(ellipse_points(
            x,
            y,
            rx,
            ry,
            rotation,
            start,
            end,
            anticlockwise,
        ));
    }

    /// `arcTo()`: a straight piece to where an arc of radius `r` leaves the
    /// line on to (`x1`, `y1`), that arc, and where it meets the line on from
    /// there to (`x2`, `y2`).
    pub fn arc_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, r: f32) {
        let Some((px, py)) = self.current_point() else {
            return;
        };
        // nothing to round: a zero radius, or a corner that is not one
        if r == 0.0 || (px, py) == (x1, y1) || (x1, y1) == (x2, y2) {
            self.line_to(x1, y1);
            return;
        }
        // unit vectors from the corner back along each arm, and the arms' lengths
        let back = |tx: f32, ty: f32| {
            let (dx, dy) = (tx - x1, ty - y1);
            let len = (dx * dx + dy * dy).sqrt();
            (dx / len, dy / len, len)
        };
        let ((ux, uy, len_a), (vx, vy, len_b)) = (back(px, py), back(x2, y2));
        // the angle between the arms, at the corner
        let theta = (ux * vx + uy * vy).clamp(-1.0, 1.0).acos();
        if theta <= 1e-6 || theta >= std::f32::consts::PI - 1e-6 {
            // arms in a line: nothing to round
            self.line_to(x1, y1);
            return;
        }
        let (sin_half, cos_half) = (theta / 2.0).sin_cos();
        // how far from the corner the arc touches each arm; the radius
        // shrinks to fit when an arm is too short for it
        let mut radius = r;
        let mut tangent = radius * cos_half / sin_half;
        if tangent > len_a || tangent > len_b {
            tangent = len_a.min(len_b);
            radius = tangent * sin_half / cos_half;
        }
        let t1 = (x1 + ux * tangent, y1 + uy * tangent);
        let t2 = (x1 + vx * tangent, y1 + vy * tangent);
        // the centre lies along the bisector, `radius / sin(θ/2)` in from the corner
        let (bx, by) = (ux + vx, uy + vy);
        let bisector = (bx * bx + by * by).sqrt();
        let to_centre = radius / sin_half;
        let (cx, cy) = (
            x1 + bx / bisector * to_centre,
            y1 + by / bisector * to_centre,
        );
        // a left turn on screen (y down) is the anticlockwise way round
        let anticlockwise = ux * vy - uy * vx > 0.0;
        self.line_to(t1.0, t1.1);
        let start = (t1.1 - cy).atan2(t1.0 - cx);
        let end = (t2.1 - cy).atan2(t2.0 - cx);
        self.extend(arc_points(cx, cy, radius, start, end, anticlockwise));
    }

    /// `quadraticCurveTo()`: a curve by way of the control point (`cx`, `cy`)
    /// to (`x`, `y`). With no path yet, a subpath starting at the end.
    pub fn quadratic_curve_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let Some(p0) = self.continue_at() else {
            self.move_to(x, y);
            return;
        };
        let mut out = Vec::new();
        flatten_quadratic(p0, (cx, cy), (x, y), &mut out, 0);
        self.extend(out);
    }

    /// `bezierCurveTo()`: a curve by way of two control points to (`x`, `y`).
    pub fn bezier_curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        let Some(p0) = self.continue_at() else {
            self.move_to(x, y);
            return;
        };
        let mut out = Vec::new();
        flatten_cubic(p0, (c1x, c1y), (c2x, c2y), (x, y), &mut out, 0);
        self.extend(out);
    }

    /// The path with every point sent through `m`.
    pub fn transformed(&self, m: &Matrix) -> Path {
        Path {
            subpaths: self
                .subpaths
                .iter()
                .map(|s| Subpath {
                    points: s.points.iter().map(|p| m.apply(p.0, p.1)).collect(),
                    closed: s.closed,
                })
                .collect(),
        }
    }

    /// Where the path reaches: its least (x, y) and its greatest.
    pub fn bounds(&self) -> Option<((f32, f32), (f32, f32))> {
        let mut bounds: Option<((f32, f32), (f32, f32))> = None;
        for &(x, y) in self.subpaths.iter().flat_map(|s| s.points.iter()) {
            bounds = Some(match bounds {
                None => ((x, y), (x, y)),
                Some(((min_x, min_y), (max_x, max_y))) => {
                    ((min_x.min(x), min_y.min(y)), (max_x.max(x), max_y.max(y)))
                }
            });
        }
        bounds
    }

    /// Make sure a piece can start at `first`: a new subpath there when the
    /// path has no open subpath, a straight piece to it when it has.
    fn join(&mut self, first: (f32, f32)) {
        match self.subpaths.last_mut() {
            Some(last) if !last.closed && !last.points.is_empty() => {
                let current = *last.points.last().expect("checked non-empty");
                if current != first {
                    last.points.push(first);
                }
            }
            _ => self.move_to(first.0, first.1),
        }
    }

    /// The point a curve starts from, starting a subpath where a closed one
    /// began when that is what the path ends with.
    fn continue_at(&mut self) -> Option<(f32, f32)> {
        self.current_point().inspect(|start| {
            if self.subpaths.last().is_some_and(|s| s.closed) {
                self.move_to(start.0, start.1);
            }
        })
    }

    /// Append pieces to the current subpath.
    fn extend(&mut self, points: Vec<(f32, f32)>) {
        if let Some(last) = self.subpaths.last_mut() {
            last.points.extend(points);
        }
    }
}

/// The point at `angle` of an ellipse: centre (`cx`, `cy`), radii `rx` and
/// `ry` across and down before a `rotation` of its own (radians).
pub fn ellipse_point(cx: f32, cy: f32, rx: f32, ry: f32, rotation: f32, angle: f32) -> (f32, f32) {
    let (sin_a, cos_a) = angle.sin_cos();
    let (sin_r, cos_r) = rotation.sin_cos();
    let (x, y) = (rx * cos_a, ry * sin_a);
    (cx + x * cos_r - y * sin_r, cy + x * sin_r + y * cos_r)
}

/// The sweep from `start` to `end` (radians): negative when it runs
/// anticlockwise. On a canvas with y downwards, clockwise is the growing
/// direction; a sweep of nothing is the whole circle, the way asked for.
fn sweep(start: f32, end: f32, anticlockwise: bool) -> f32 {
    const TAU: f32 = std::f32::consts::TAU;
    let mut delta = end - start;
    if anticlockwise {
        while delta > 0.0 {
            delta -= TAU;
        }
        if delta >= 0.0 {
            delta = -TAU;
        }
    } else {
        while delta < 0.0 {
            delta += TAU;
        }
        if delta <= 0.0 {
            delta = TAU;
        }
    }
    delta
}

/// The pieces of a circular arc, not counting its start.
pub fn arc_points(
    cx: f32,
    cy: f32,
    r: f32,
    start: f32,
    end: f32,
    anticlockwise: bool,
) -> Vec<(f32, f32)> {
    let steps = steps_for(start, end, anticlockwise);
    (1..=steps)
        .map(|step| {
            let t = start + sweep(start, end, anticlockwise) * step as f32 / steps as f32;
            (cx + r * t.cos(), cy + r * t.sin())
        })
        .collect()
}

/// The pieces of an elliptical arc, not counting its start.
// the canvas API's own argument list
#[allow(clippy::too_many_arguments)]
pub fn ellipse_points(
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    rotation: f32,
    start: f32,
    end: f32,
    anticlockwise: bool,
) -> Vec<(f32, f32)> {
    let steps = steps_for(start, end, anticlockwise);
    (1..=steps)
        .map(|step| {
            let t = start + sweep(start, end, anticlockwise) * step as f32 / steps as f32;
            ellipse_point(cx, cy, rx, ry, rotation, t)
        })
        .collect()
}

/// How many pieces an arc is cut into: enough to keep each under a fifteenth
/// of a radian, and never fewer than six.
fn steps_for(start: f32, end: f32, anticlockwise: bool) -> usize {
    ((sweep(start, end, anticlockwise).abs() / std::f32::consts::PI * 24.0).ceil() as usize)
        .clamp(6, 400)
}

/// Flatten the quadratic Bézier from `p0` by way of `c` to `p1` into `out`
/// (its start is left out, its end is not).
fn flatten_quadratic(
    p0: (f32, f32),
    c: (f32, f32),
    p1: (f32, f32),
    out: &mut Vec<(f32, f32)>,
    depth: u8,
) {
    if depth >= MAX_DEPTH || line_distance(c, p0, p1) <= FLATNESS {
        out.push(p1);
        return;
    }
    let mid = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let (m0, m1) = (mid(p0, c), mid(c, p1));
    let m = mid(m0, m1);
    flatten_quadratic(p0, m0, m, out, depth + 1);
    flatten_quadratic(m, m1, p1, out, depth + 1);
}

/// Flatten the cubic Bézier from `p0` by way of `c1` and `c2` to `p1`.
fn flatten_cubic(
    p0: (f32, f32),
    c1: (f32, f32),
    c2: (f32, f32),
    p1: (f32, f32),
    out: &mut Vec<(f32, f32)>,
    depth: u8,
) {
    let flat = line_distance(c1, p0, p1).max(line_distance(c2, p0, p1)) <= FLATNESS;
    if depth >= MAX_DEPTH || flat {
        out.push(p1);
        return;
    }
    let mid = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let (m02, m12, m23) = (mid(p0, c1), mid(c1, c2), mid(c2, p1));
    let (m012, m123) = (mid(m02, m12), mid(m12, m23));
    let m = mid(m012, m123);
    flatten_cubic(p0, m02, m012, m, out, depth + 1);
    flatten_cubic(m, m123, m23, p1, out, depth + 1);
}

/// How far `p` is from the line through `a` and `b`.
fn line_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-12 {
        return ((p.0 - a.0).powi(2) + (p.1 - a.1).powi(2)).sqrt();
    }
    ((p.0 - a.0) * dy - (p.1 - a.1) * dx).abs() / len2.sqrt()
}

// ---------------------------------------------------------------- state

/// What a `clip()` cut the canvas down to: a path in canvas px, and the clip
/// that was in force before it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipRegion {
    pub path: Path,
    pub even_odd: bool,
    pub previous: Option<Rc<ClipRegion>>,
}

/// Everything a draw depends on, at the moment it is made: what `save()`
/// keeps a copy of and `restore()` brings back.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasState {
    pub fill: PaintStyle,
    pub stroke: PaintStyle,
    pub line_width: f32,
    pub line_cap: CanvasLineCap,
    pub line_join: CanvasLineJoin,
    pub miter_limit: f32,
    /// The dash pattern, as `setLineDash` left it: even in length, empty
    /// for a solid line.
    pub line_dash: Rc<[f32]>,
    pub line_dash_offset: f32,
    pub font: CanvasFont,
    pub text_align: CanvasTextAlign,
    pub text_baseline: CanvasTextBaseline,
    pub global_alpha: f32,
    /// Where the context's own coordinates land in the canvas's pixels.
    pub transform: Matrix,
    /// What `clip()` has cut the drawing down to so far, in canvas px;
    /// `None` while nothing is clipped.
    pub clip: Option<Rc<ClipRegion>>,
}

impl CanvasState {
    /// The state a context starts with.
    pub fn new() -> CanvasState {
        CanvasState {
            fill: PaintStyle::Color(Color::rgb(0, 0, 0)),
            stroke: PaintStyle::Color(Color::rgb(0, 0, 0)),
            line_width: 1.0,
            line_cap: CanvasLineCap::Butt,
            line_join: CanvasLineJoin::Miter,
            miter_limit: 10.0,
            line_dash: Rc::from(Vec::new()),
            line_dash_offset: 0.0,
            font: CanvasFont::initial(),
            text_align: CanvasTextAlign::Start,
            text_baseline: CanvasTextBaseline::Alphabetic,
            global_alpha: 1.0,
            transform: Matrix::IDENTITY,
            clip: None,
        }
    }
}

impl Default for CanvasState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------- commands

/// One draw.
#[derive(Debug, Clone)]
pub enum CanvasOp {
    /// `clearRect`: the rectangle as it was given, and the transform then in
    /// force (the clip does not apply to it).
    ClearRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        transform: Matrix,
    },
    Fill {
        path: Rc<Path>,
        even_odd: bool,
        state: Rc<CanvasState>,
    },
    Stroke {
        path: Rc<Path>,
        state: Rc<CanvasState>,
    },
    FillText {
        x: f32,
        y: f32,
        text: Rc<str>,
        /// The width the text is squeezed into when it is wider (`fillText`'s
        /// fourth argument).
        max_width: Option<f32>,
        state: Rc<CanvasState>,
    },
    StrokeText {
        x: f32,
        y: f32,
        text: Rc<str>,
        max_width: Option<f32>,
        state: Rc<CanvasState>,
    },
    /// `drawImage()`: an image painted at (`dx`, `dy`) in the context's own
    /// units, scaled to (`dw`, `dh`) — its whole width and height when no
    /// source rectangle is named (`source`), that part of it otherwise.
    /// An image with nothing to show (not loaded, or 0 by 0) never gets here:
    /// the context draws nothing for it, as the spec has it.
    DrawImage {
        bitmap: Rc<CanvasBitmap>,
        source: Option<Rect>,
        dx: f32,
        dy: f32,
        dw: Option<f32>,
        dh: Option<f32>,
        state: Rc<CanvasState>,
    },
}

/// A decoded image, as a draw paints it: straight-alpha RGBA.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasBitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Rc<Vec<u8>>,
}

impl CanvasBitmap {
    /// Whether any of it would show: it has pixels and a size to speak of.
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.rgba.is_empty()
    }

    /// The straight-alpha colour at the image's own pixel (`x`, `y`),
    /// blending the four pixels around a fractional point by how close each
    /// is; transparent outside.
    pub fn sample(&self, x: f32, y: f32) -> Color {
        if self.is_empty() || !x.is_finite() || !y.is_finite() {
            return Color::TRANSPARENT;
        }
        let (x0, y0) = (x.floor() as i64, y.floor() as i64);
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        // the buffer may hold fewer pixels than the size claims (it cannot in
        // the images the decoder makes, but the type allows it): anything past
        // its end reads as transparent rather than panicking
        let pixels = self.rgba.len() / 4;
        let at = |px: i64, py: i64| -> Color {
            if px < 0 || py < 0 || px >= self.width as i64 || py >= self.height as i64 {
                return Color::TRANSPARENT;
            }
            let n = py as usize * self.width as usize + px as usize;
            if n >= pixels {
                return Color::TRANSPARENT;
            }
            let i = n * 4;
            Color::rgba(
                self.rgba[i],
                self.rgba[i + 1],
                self.rgba[i + 2],
                self.rgba[i + 3],
            )
        };
        let mix = |a: u8, b: u8, t: f32| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
        // the rows around the point, each blended across, then blended down
        let row = |py: i64| -> Color {
            let a = at(x0, py);
            let b = at(x0 + 1, py);
            Color::rgba(
                mix(a.r, b.r, fx),
                mix(a.g, b.g, fx),
                mix(a.b, b.b, fx),
                mix(a.a, b.a, fx),
            )
        };
        let (top, bottom) = (row(y0), row(y0 + 1));
        Color::rgba(
            mix(top.r, bottom.r, fy),
            mix(top.g, bottom.g, fy),
            mix(top.b, bottom.b, fy),
            mix(top.a, bottom.a, fy),
        )
    }
}

/// What a canvas's 2D context has been told to draw, and the state it is in.
#[derive(Debug, Clone)]
pub struct CanvasCommands {
    pub ops: Vec<CanvasOp>,
    /// The drawing state now: what the next draw is made under.
    state: Rc<CanvasState>,
    /// The states `save()` put aside, the innermost last.
    saved: Vec<Rc<CanvasState>>,
    /// The path being built.
    path: Path,
}

impl CanvasCommands {
    pub fn new() -> CanvasCommands {
        CanvasCommands {
            ops: Vec::new(),
            state: Rc::new(CanvasState::new()),
            saved: Vec::new(),
            path: Path::default(),
        }
    }

    /// Start over, as a canvas made a different size does: no draws, the
    /// state a context starts with, no path.
    pub fn clear(&mut self) {
        *self = CanvasCommands::new();
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// The state a draw made now would carry.
    pub fn state(&self) -> &CanvasState {
        &self.state
    }

    /// The path being built.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The canvas's pixel size from its `width`/`height` attributes
    /// (300 × 150 when neither is given, per the spec).
    pub fn pixel_size(node_attrs: &dyn Fn(&str) -> Option<String>) -> (f32, f32) {
        let dim = |name: &str, default: f32| {
            node_attrs(name)
                .and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|v| *v > 0.0)
                .unwrap_or(default)
        };
        (dim("width", 300.0), dim("height", 150.0))
    }

    /// The state, to change: a copy of its own as soon as a draw holds the
    /// one it had.
    fn edit(&mut self) -> &mut CanvasState {
        Rc::make_mut(&mut self.state)
    }

    // ---- the state `save()` keeps

    /// `save()`: keep the state aside for `restore()`. The path is not part
    /// of it and is not kept.
    pub fn save(&mut self) {
        self.saved.push(Rc::clone(&self.state));
    }

    /// `restore()`: back to the last state saved. With none, nothing happens.
    pub fn restore(&mut self) {
        if let Some(state) = self.saved.pop() {
            self.state = state;
        }
    }

    pub fn set_fill_style(&mut self, style: PaintStyle) {
        self.edit().fill = style;
    }

    pub fn set_stroke_style(&mut self, style: PaintStyle) {
        self.edit().stroke = style;
    }

    /// `lineWidth`: ignored unless finite and positive.
    pub fn set_line_width(&mut self, width: f32) {
        if width.is_finite() && width > 0.0 {
            self.edit().line_width = width;
        }
    }

    pub fn set_line_cap(&mut self, cap: CanvasLineCap) {
        self.edit().line_cap = cap;
    }

    pub fn set_line_join(&mut self, join: CanvasLineJoin) {
        self.edit().line_join = join;
    }

    /// `miterLimit`: ignored unless finite and positive.
    pub fn set_miter_limit(&mut self, limit: f32) {
        if limit.is_finite() && limit > 0.0 {
            self.edit().miter_limit = limit;
        }
    }

    /// `setLineDash()`: ignored altogether when a length is negative or not
    /// a number; a pattern of odd length is read twice over, as the spec
    /// says, so that it comes out even.
    pub fn set_line_dash(&mut self, dash: Vec<f32>) {
        if dash.iter().any(|d| !d.is_finite() || *d < 0.0) {
            return;
        }
        let dash = if dash.len() % 2 == 1 {
            dash.iter().chain(dash.iter()).copied().collect()
        } else {
            dash
        };
        self.edit().line_dash = Rc::from(dash);
    }

    /// `lineDashOffset`: ignored unless finite.
    pub fn set_line_dash_offset(&mut self, offset: f32) {
        if offset.is_finite() {
            self.edit().line_dash_offset = offset;
        }
    }

    pub fn set_font(&mut self, font: CanvasFont) {
        self.edit().font = font;
    }

    pub fn set_text_align(&mut self, align: CanvasTextAlign) {
        self.edit().text_align = align;
    }

    pub fn set_text_baseline(&mut self, baseline: CanvasTextBaseline) {
        self.edit().text_baseline = baseline;
    }

    /// `globalAlpha`: ignored unless finite and within 0..=1.
    pub fn set_global_alpha(&mut self, alpha: f32) {
        if alpha.is_finite() && (0.0..=1.0).contains(&alpha) {
            self.edit().global_alpha = alpha;
        }
    }

    // ---- the transform

    /// `setTransform()`: ignored unless every part is a number.
    pub fn set_transform(&mut self, m: Matrix) {
        if m.is_finite() {
            self.edit().transform = m;
        }
    }

    /// `transform()`: `m` applies to what is drawn from now on, before the
    /// transform already in force. Ignored unless every part is a number.
    pub fn transform(&mut self, m: Matrix) {
        if m.is_finite() {
            self.edit().transform = self.state.transform.after(&m);
        }
    }

    pub fn translate(&mut self, x: f32, y: f32) {
        self.transform(Matrix::translate(x, y));
    }

    pub fn scale(&mut self, x: f32, y: f32) {
        self.transform(Matrix::scale(x, y));
    }

    pub fn rotate(&mut self, radians: f32) {
        self.transform(Matrix::rotate(radians));
    }

    pub fn reset_transform(&mut self) {
        self.edit().transform = Matrix::IDENTITY;
    }

    // ---- the path

    pub fn begin_path(&mut self) {
        self.path = Path::default();
    }

    /// `moveTo()`. Ignored unless both arguments are numbers.
    pub fn move_to(&mut self, x: f32, y: f32) {
        if x.is_finite() && y.is_finite() {
            self.path.move_to(x, y);
        }
    }

    /// `lineTo()`. Ignored unless both arguments are numbers.
    pub fn line_to(&mut self, x: f32, y: f32) {
        if x.is_finite() && y.is_finite() {
            self.path.line_to(x, y);
        }
    }

    pub fn close_path(&mut self) {
        self.path.close();
    }

    /// `rect()`. Ignored unless every argument is a number.
    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        if [x, y, w, h].iter().all(|v| v.is_finite()) {
            self.path.rect(x, y, w, h);
        }
    }

    /// `arc()`: `Err` for a negative radius, as the spec throws. Ignored
    /// unless every argument is a number.
    pub fn arc(
        &mut self,
        x: f32,
        y: f32,
        r: f32,
        start: f32,
        end: f32,
        anticlockwise: bool,
    ) -> Result<(), String> {
        if ![x, y, r, start, end].iter().all(|v| v.is_finite()) {
            return Ok(());
        }
        if r < 0.0 {
            return Err(format!(
                "IndexSizeError: The radius provided ({r}) is negative."
            ));
        }
        self.path.arc(x, y, r, start, end, anticlockwise);
        Ok(())
    }

    /// `ellipse()`: `Err` for a negative radius. Ignored unless every
    /// argument is a number.
    // the canvas API's own argument list
    #[allow(clippy::too_many_arguments)]
    pub fn ellipse(
        &mut self,
        x: f32,
        y: f32,
        rx: f32,
        ry: f32,
        rotation: f32,
        start: f32,
        end: f32,
        anticlockwise: bool,
    ) -> Result<(), String> {
        if ![x, y, rx, ry, rotation, start, end]
            .iter()
            .all(|v| v.is_finite())
        {
            return Ok(());
        }
        if rx < 0.0 || ry < 0.0 {
            let smallest = rx.min(ry);
            return Err(format!(
                "IndexSizeError: The radius provided ({smallest}) is negative."
            ));
        }
        self.path
            .ellipse(x, y, rx, ry, rotation, start, end, anticlockwise);
        Ok(())
    }

    /// `arcTo()`: `Err` for a negative radius. Ignored unless every argument
    /// is a number.
    pub fn arc_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, r: f32) -> Result<(), String> {
        if ![x1, y1, x2, y2, r].iter().all(|v| v.is_finite()) {
            return Ok(());
        }
        if r < 0.0 {
            return Err(format!(
                "IndexSizeError: The radius provided ({r}) is negative."
            ));
        }
        self.path.arc_to(x1, y1, x2, y2, r);
        Ok(())
    }

    /// `quadraticCurveTo()`. Ignored unless every argument is a number.
    pub fn quadratic_curve_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        if [cx, cy, x, y].iter().all(|v| v.is_finite()) {
            self.path.quadratic_curve_to(cx, cy, x, y);
        }
    }

    /// `bezierCurveTo()`. Ignored unless every argument is a number.
    pub fn bezier_curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        if [c1x, c1y, c2x, c2y, x, y].iter().all(|v| v.is_finite()) {
            self.path.bezier_curve_to(c1x, c1y, c2x, c2y, x, y);
        }
    }

    // ---- draws

    /// `fill()`: the path, by the nonzero rule unless `even_odd`.
    pub fn fill(&mut self, even_odd: bool) {
        let path = self.path.clone();
        self.fill_path(path, even_odd);
    }

    /// `stroke()`: the path, stroked.
    pub fn stroke(&mut self) {
        let path = self.path.clone();
        if path.is_empty() {
            return;
        }
        self.ops.push(CanvasOp::Stroke {
            path: Rc::new(path),
            state: Rc::clone(&self.state),
        });
    }

    /// `clip()`: from here on (until the matching `restore()`), nothing is
    /// drawn outside the path. An empty path cuts everything out.
    pub fn clip(&mut self, even_odd: bool) {
        let path = self.path.transformed(&self.state.transform);
        let previous = self.state.clip.clone();
        self.edit().clip = Some(Rc::new(ClipRegion {
            path,
            even_odd,
            previous,
        }));
    }

    /// `fillRect()`: a rectangle filled, without touching the path.
    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) {
            return;
        }
        let mut path = Path::default();
        path.rect(x, y, w, h);
        self.fill_path(path, false);
    }

    /// `strokeRect()`: a rectangle outlined, without touching the path.
    pub fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) {
            return;
        }
        let mut path = Path::default();
        path.rect(x, y, w, h);
        self.ops.push(CanvasOp::Stroke {
            path: Rc::new(path),
            state: Rc::clone(&self.state),
        });
    }

    /// `clearRect()`: back to the page behind the canvas. The clip does not
    /// cut it; the transform does apply to it.
    pub fn clear_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) {
            return;
        }
        self.ops.push(CanvasOp::ClearRect {
            x,
            y,
            w,
            h,
            transform: self.state.transform,
        });
    }

    /// `fillText()`: a line of text filled, its anchor at (`x`, `y`) by the
    /// text align and baseline. `max_width` squeezes it into that width.
    pub fn fill_text(&mut self, x: f32, y: f32, text: &str, max_width: Option<f32>) {
        self.text(false, x, y, text, max_width);
    }

    /// `strokeText()`: the same, outlined.
    pub fn stroke_text(&mut self, x: f32, y: f32, text: &str, max_width: Option<f32>) {
        self.text(true, x, y, text, max_width);
    }

    /// `drawImage(image, dx, dy)`: the whole image, its own size in the
    /// context's units.
    pub fn draw_image(
        &mut self,
        bitmap: &Rc<CanvasBitmap>,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        self.draw_image_scaled(bitmap, dx, dy, None, None)
    }

    /// `drawImage(image, dx, dy, dw, dh)`: the whole image, scaled.
    pub fn draw_image_scaled(
        &mut self,
        bitmap: &Rc<CanvasBitmap>,
        dx: f32,
        dy: f32,
        dw: Option<f32>,
        dh: Option<f32>,
    ) -> Result<(), String> {
        self.draw_image_part(bitmap, None, dx, dy, dw, dh)
    }

    /// `drawImage(image, sx, sy, sw, sh, dx, dy, dw, dh)`: the part of the
    /// image in the source rectangle, painted into the destination rectangle.
    /// A `sw` or `sh` of nothing (or a negative one) is the spec's
    /// IndexSizeError; an empty image draws nothing, as the spec returns.
    pub fn draw_image_part(
        &mut self,
        bitmap: &Rc<CanvasBitmap>,
        source: Option<Rect>,
        dx: f32,
        dy: f32,
        dw: Option<f32>,
        dh: Option<f32>,
    ) -> Result<(), String> {
        if bitmap.is_empty() {
            return Ok(());
        }
        let numbers = [dx, dy]
            .into_iter()
            .chain(dw)
            .chain(dh)
            .chain(source.iter().flat_map(|r| [r.x, r.y, r.w, r.h]));
        if numbers.clone().any(|n| !n.is_finite()) {
            return Ok(());
        }
        if let Some(rect) = &source {
            if rect.w < 0.0 || rect.h < 0.0 {
                let smallest = rect.w.min(rect.h);
                return Err(format!(
                    "IndexSizeError: The source rectangle width or height provided ({smallest}) is negative."
                ));
            }
            if rect.w == 0.0 || rect.h == 0.0 {
                return Err(
                    "IndexSizeError: The source rectangle cannot have a width or height of 0."
                        .into(),
                );
            }
        }
        if dw.is_some_and(|w| w <= 0.0) || dh.is_some_and(|h| h <= 0.0) {
            // a destination of no size draws nothing (a negative one is read
            // by the spec as a flip, which is not carried out here: it draws
            // nothing too)
            return Ok(());
        }
        let state = Rc::clone(&self.state);
        self.ops.push(CanvasOp::DrawImage {
            bitmap: Rc::clone(bitmap),
            source,
            dx,
            dy,
            dw,
            dh,
            state,
        });
        Ok(())
    }

    /// `fill()` of a path that is not the current one (`fillRect`).
    fn fill_path(&mut self, path: Path, even_odd: bool) {
        if path.is_empty() {
            return;
        }
        self.ops.push(CanvasOp::Fill {
            path: Rc::new(path),
            even_odd,
            state: Rc::clone(&self.state),
        });
    }

    fn text(&mut self, stroke: bool, x: f32, y: f32, text: &str, max_width: Option<f32>) {
        // an argument that is missing or not a number draws nothing
        if !(x.is_finite() && y.is_finite() && max_width.is_none_or(|w| w.is_finite())) {
            return;
        }
        let text = Rc::from(text);
        let state = Rc::clone(&self.state);
        self.ops.push(if stroke {
            CanvasOp::StrokeText {
                x,
                y,
                text,
                max_width,
                state,
            }
        } else {
            CanvasOp::FillText {
                x,
                y,
                text,
                max_width,
                state,
            }
        });
    }
}

impl Default for CanvasCommands {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    fn near_point(p: (f32, f32), x: f32, y: f32) -> bool {
        near(p.0, x) && near(p.1, y)
    }

    fn black() -> PaintStyle {
        PaintStyle::Color(Color::rgb(0, 0, 0))
    }

    #[test]
    fn pixel_size_reads_the_attributes() {
        let attr = |name: &str| match name {
            "width" => Some("320".to_string()),
            "height" => Some("240".to_string()),
            _ => None,
        };
        assert_eq!(CanvasCommands::pixel_size(&attr), (320.0, 240.0));
        let none = |_: &str| None;
        assert_eq!(CanvasCommands::pixel_size(&none), (300.0, 150.0));
        let zero = |name: &str| match name {
            "width" => Some("0".to_string()),
            _ => None,
        };
        assert_eq!(CanvasCommands::pixel_size(&zero), (300.0, 150.0));
    }

    #[test]
    fn arcs_take_the_requested_way_round() {
        // a quarter clockwise from the top: right then down
        let pts = arc_points(0.0, 0.0, 10.0, -std::f32::consts::FRAC_PI_2, 0.0, false);
        let (x, y) = pts[pts.len() - 1];
        assert!((x - 10.0).abs() < 0.2 && y.abs() < 0.2, "{x} {y}");
        // the anticlockwise quarter from the top travels the other way: its
        // midpoint passes the left side, the clockwise one the right side
        let cw = arc_points(0.0, 0.0, 10.0, -std::f32::consts::FRAC_PI_2, 0.0, false);
        let mid = cw[cw.len() / 2];
        assert!(mid.0 > 6.0 && mid.1 < -6.0, "{mid:?}");
        let acw = arc_points(0.0, 0.0, 10.0, -std::f32::consts::FRAC_PI_2, 0.0, true);
        let mid = acw[acw.len() / 2];
        assert!(mid.0 < -6.0 && mid.1 > 6.0, "{mid:?}");
        // a full circle (start == end, clockwise) goes all the way round
        let pts = arc_points(0.0, 0.0, 10.0, 0.0, 0.0, false);
        let (x, y) = pts[pts.len() - 1];
        assert!((x - 10.0).abs() < 0.2 && y.abs() < 0.3);
        assert!(pts.len() >= 24);
    }

    #[test]
    fn the_font_shorthand_reads_and_writes_back() {
        let font = parse_font("10px sans-serif").expect("the initial font parses");
        assert_eq!(font, CanvasFont::initial());
        assert_eq!(font.css, "10px sans-serif");

        let font = parse_font("  Bold  12px  Helvetica , 'Times New Roman', serif ").unwrap();
        assert_eq!(font.spec.weight, 700);
        assert_eq!(font.spec.size_px, 12.0);
        assert!(!font.spec.italic);
        // the first generic family is the one to shape with; the names keep
        // their order, and their case
        assert_eq!(font.spec.family, uf_text::FamilyKind::Serif);
        assert_eq!(font.families, ["Helvetica", "Times New Roman", "serif"]);
        assert_eq!(font.css, "bold 12px Helvetica, Times New Roman, serif");

        // style, variant and weight before the size, in any order; a
        // line-height after a slash is read and dropped
        let font = parse_font("italic small-caps 500 14.5px/1.4 monospace").unwrap();
        assert!(font.spec.italic);
        assert_eq!(font.spec.weight, 500);
        assert_eq!(font.spec.family, uf_text::FamilyKind::Mono);
        assert_eq!(font.css, "italic 500 14.5px monospace");

        // a named family alone: the sans-serif default stands in for it
        let font = parse_font("16px Arial").unwrap();
        assert_eq!(font.spec.family, uf_text::FamilyKind::Sans);
        assert_eq!(font.families, ["Arial"]);

        // nothing the context can read: it keeps the font it had
        for bad in [
            "",
            "bold",
            "12px",
            "12 serif",
            "12em serif",
            "px serif",
            "0px serif",
            "-2px serif",
            "italic 12px",
            "oblique 700 12px , ,",
        ] {
            assert!(parse_font(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn transforms_compose_in_the_order_the_context_applies_them() {
        // translate, then scale: a point is scaled first, then moved — the
        // origin sits at the translation, and the units are the scale's
        let mut c = CanvasCommands::new();
        c.translate(10.0, 20.0);
        c.scale(2.0, 3.0);
        assert!(near_point(c.state().transform.apply(1.0, 1.0), 12.0, 23.0));
        // a quarter turn clockwise on screen (y down): +x goes to +y
        c.reset_transform();
        c.rotate(std::f32::consts::FRAC_PI_2);
        assert!(near_point(c.state().transform.apply(10.0, 0.0), 0.0, 10.0));
        // the transform that undoes one
        let m = Matrix::translate(10.0, 20.0).after(&Matrix::scale(2.0, 3.0));
        assert!(near_point(m.invert().unwrap().apply(12.0, 23.0), 1.0, 1.0));
        // a zero scale flattens space, and cannot be undone
        assert!(Matrix::scale(0.0, 1.0).invert().is_none());
        // a length grows by the geometric mean of the two axis scales
        assert!(near(Matrix::scale(4.0, 9.0).scale_factor(), 6.0));
        assert!(!Matrix::rotate(0.3).is_axis_aligned());
        // a part that is not a number changes nothing
        c.reset_transform();
        c.translate(f32::NAN, 1.0);
        c.transform(Matrix::scale(f32::INFINITY, 1.0));
        assert_eq!(c.state().transform, Matrix::IDENTITY);
        c.set_transform(Matrix {
            a: 2.0,
            ..Matrix::IDENTITY
        });
        assert_eq!(c.state().transform, Matrix::scale(2.0, 1.0));
    }

    #[test]
    fn gradients_shade_between_their_stops_and_carry_on_past_them() {
        let red = Color::rgb(255, 0, 0);
        let blue = Color::rgb(0, 0, 255);
        let mut linear = Gradient {
            kind: GradientKind::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 0.0,
            },
            stops: Vec::new(),
            space: Matrix::IDENTITY,
        };
        // no stops: transparent black
        assert_eq!(linear.color_at(50.0, 0.0), Color::TRANSPARENT);
        // stops land by offset, whichever way round they come
        linear.add_color_stop(1.0, blue);
        linear.add_color_stop(0.0, red);
        assert_eq!(
            linear.stops.iter().map(|s| s.0).collect::<Vec<_>>(),
            [0.0, 1.0]
        );
        // before the first stop and after the last, the end colours carry on
        assert_eq!(linear.color_at(-20.0, 7.0), red);
        assert_eq!(linear.color_at(140.0, 7.0), blue);
        // in between, straight RGBA; only x counts, the line being horizontal
        assert_eq!(linear.color_at(25.0, 99.0), Color::rgb(191, 0, 64));
        // a line from one point to itself paints nothing
        let dot = Gradient {
            kind: GradientKind::Linear {
                x0: 5.0,
                y0: 5.0,
                x1: 5.0,
                y1: 5.0,
            },
            ..linear.clone()
        };
        assert_eq!(dot.color_at(5.0, 5.0), Color::TRANSPARENT);

        // radial: two circles about one centre
        let radial = Gradient {
            kind: GradientKind::Radial {
                x0: 50.0,
                y0: 50.0,
                r0: 20.0,
                x1: 50.0,
                y1: 50.0,
                r1: 50.0,
            },
            stops: linear.stops.clone(),
            space: Matrix::IDENTITY,
        };
        let color_at = |y: f32| radial.color_at(50.0, y);
        // inside the first circle: the first colour, all the way in
        assert_eq!(color_at(50.0), red);
        assert_eq!(color_at(35.0), red);
        // between the circles: by the radius, a third of the way
        assert_eq!(color_at(20.0), Color::rgb(170, 0, 85));
        assert_eq!(color_at(0.0), blue);
        // beyond the second circle: the last colour carries on
        assert_eq!(color_at(-30.0), blue);
        // the same circle twice: nothing anywhere
        let same = Gradient {
            kind: GradientKind::Radial {
                x0: 50.0,
                y0: 50.0,
                r0: 20.0,
                x1: 50.0,
                y1: 50.0,
                r1: 20.0,
            },
            ..radial.clone()
        };
        assert_eq!(same.color_at(50.0, 50.0), Color::TRANSPARENT);
        assert_eq!(same.color_at(50.0, 35.0), Color::TRANSPARENT);
        // two circles side by side sweep a cone: off it, nothing
        let side = Gradient {
            kind: GradientKind::Radial {
                x0: 0.0,
                y0: 0.0,
                r0: 50.0,
                x1: 100.0,
                y1: 0.0,
                r1: 50.0,
            },
            ..radial.clone()
        };
        assert_eq!(side.color_at(50.0, 80.0), Color::TRANSPARENT);
        // a point on both circles (the midpoint of the two centres' line)
        // takes the larger of the two positions, as the larger circle paints first
        assert_eq!(side.color_at(50.0, 0.0), blue);
        // and alpha interpolates straight, like the channels
        assert_eq!(
            lerp_color(Color::rgba(255, 0, 0, 0), Color::rgb(0, 0, 255), 0.5),
            Color::rgba(128, 0, 128, 128)
        );
    }

    #[test]
    fn paths_connect_as_the_context_does() {
        // a line with no path starts one where it ends
        let mut p = Path::default();
        p.line_to(5.0, 5.0);
        assert_eq!(p.subpaths.len(), 1);
        p.line_to(15.0, 5.0);
        p.close();
        assert!(p.subpaths[0].closed);
        // after a close the current point is back at the subpath's start,
        // and the next piece begins a new subpath there
        assert!(near_point(p.current_point().unwrap(), 5.0, 5.0));
        p.line_to(25.0, 5.0);
        assert_eq!(p.subpaths.len(), 2);
        assert_eq!(p.subpaths[1].points, [(5.0, 5.0), (25.0, 5.0)]);
        assert!(!p.subpaths[1].closed);

        // an arc joins the current point to where it starts, by a straight piece
        let mut p = Path::default();
        p.move_to(0.0, 0.0);
        p.arc(50.0, 50.0, 40.0, -std::f32::consts::FRAC_PI_2, 0.0, false);
        assert_eq!(p.subpaths.len(), 1);
        assert_eq!(p.subpaths[0].points[0], (0.0, 0.0));
        assert!(near_point(p.subpaths[0].points[1], 50.0, 10.0));
        let last = *p.subpaths[0].points.last().unwrap();
        assert!(near_point(last, 90.0, 50.0));
        // the arc's own pieces stay on the circle
        for (x, y) in &p.subpaths[0].points[2..] {
            assert!(
                near(((x - 50.0).powi(2) + (y - 50.0).powi(2)).sqrt(), 40.0),
                "{x} {y}"
            );
        }
        // with no path, the arc starts a subpath at its own start
        let mut p = Path::default();
        p.arc(0.0, 0.0, 10.0, 0.0, std::f32::consts::PI, false);
        assert_eq!(p.subpaths.len(), 1);
        assert!(near_point(p.subpaths[0].points[0], 10.0, 0.0));
        assert!(near_point(
            *p.subpaths[0].points.last().unwrap(),
            -10.0,
            0.0
        ));

        // a rect is a closed subpath of its own, and leaves the path at its corner
        let mut p = Path::default();
        p.rect(1.0, 2.0, 10.0, 5.0);
        assert!(p.subpaths[0].closed);
        assert_eq!(p.subpaths[0].points.len(), 4);
        assert!(near_point(p.current_point().unwrap(), 1.0, 2.0));
        assert_eq!(p.bounds(), Some(((1.0, 2.0), (11.0, 7.0))));
        assert!(Path::default().bounds().is_none());
    }

    #[test]
    fn curves_flatten_to_their_end_points() {
        let mut p = Path::default();
        p.move_to(0.0, 0.0);
        p.bezier_curve_to(0.0, 100.0, 100.0, 100.0, 100.0, 0.0);
        let points = &p.subpaths[0].points;
        assert!(near_point(*points.last().unwrap(), 100.0, 0.0));
        assert!(points.len() > 8, "{} pieces", points.len());
        // the curve bows as far as the middle of its control polygon
        let deepest = points.iter().map(|q| q.1).fold(f32::MIN, f32::max);
        assert!(near(deepest, 75.0), "deepest {deepest}");

        let mut q = Path::default();
        q.move_to(0.0, 0.0);
        q.quadratic_curve_to(50.0, 100.0, 100.0, 0.0);
        let points = &q.subpaths[0].points;
        assert!(near_point(*points.last().unwrap(), 100.0, 0.0));
        let deepest = points.iter().map(|p| p.1).fold(f32::MIN, f32::max);
        assert!(near(deepest, 50.0), "deepest {deepest}");

        // with no path, a curve starts a subpath at its end
        let mut e = Path::default();
        e.bezier_curve_to(0.0, 0.0, 0.0, 0.0, 3.0, 4.0);
        assert_eq!(e.subpaths[0].points, [(3.0, 4.0)]);
        let mut e = Path::default();
        e.quadratic_curve_to(0.0, 0.0, 5.0, 6.0);
        assert_eq!(e.subpaths[0].points, [(5.0, 6.0)]);
    }

    #[test]
    fn arc_to_rounds_a_corner() {
        let from_corner = |points: &[(f32, f32)], cx: f32, cy: f32, r: f32| {
            for (x, y) in points {
                assert!(
                    near(((x - cx).powi(2) + (y - cy).powi(2)).sqrt(), r),
                    "{x} {y}"
                );
            }
        };
        // a corner at (100, 0), come at from the left and turning down: a
        // quarter circle of radius 10 joins (90, 0) to (100, 10)
        let mut p = Path::default();
        p.move_to(0.0, 0.0);
        p.arc_to(100.0, 0.0, 100.0, 100.0, 10.0);
        let points = &p.subpaths[0].points;
        assert_eq!(points[0], (0.0, 0.0));
        assert!(near_point(points[1], 90.0, 0.0));
        assert!(near_point(*points.last().unwrap(), 100.0, 10.0));
        from_corner(&points[1..], 90.0, 10.0, 10.0);

        // the corner the other way round, turning up: its centre is below the arms
        let mut p = Path::default();
        p.move_to(0.0, 20.0);
        p.arc_to(100.0, 20.0, 100.0, -80.0, 10.0);
        let points = &p.subpaths[0].points;
        assert!(near_point(points[1], 90.0, 20.0));
        assert!(near_point(*points.last().unwrap(), 100.0, 10.0));
        from_corner(&points[1..], 90.0, 10.0, 10.0);

        // an arm too short for the radius: the radius shrinks to fit it
        let mut p = Path::default();
        p.move_to(95.0, 0.0);
        p.arc_to(100.0, 0.0, 100.0, 100.0, 10.0);
        assert!(near_point(p.subpaths[0].points[1], 95.0, 0.0));
        from_corner(&p.subpaths[0].points[1..], 95.0, 5.0, 5.0);

        // arms in a line, or a radius of nothing: straight on
        for radius in [10.0, 0.0] {
            let mut p = Path::default();
            p.move_to(0.0, 0.0);
            p.arc_to(50.0, 0.0, 100.0, 0.0, radius);
            assert_eq!(p.subpaths[0].points, [(0.0, 0.0), (50.0, 0.0)]);
        }
        // with no path, nothing happens
        let mut p = Path::default();
        p.arc_to(1.0, 1.0, 2.0, 2.0, 5.0);
        assert!(p.is_empty());
    }

    #[test]
    fn saves_and_restores_the_drawing_state() {
        let red = PaintStyle::Color(Color::rgb(255, 0, 0));
        let mut c = CanvasCommands::new();
        c.set_fill_style(red.clone());
        c.translate(5.0, 0.0);
        c.set_line_dash(vec![4.0, 2.0]);
        c.save();
        c.set_fill_style(black());
        c.set_line_width(3.0);
        c.reset_transform();
        c.clip(false);
        assert_eq!(c.state().fill, black());
        assert_eq!(c.state().line_width, 3.0);
        assert_eq!(c.state().transform, Matrix::IDENTITY);
        assert!(c.state().clip.is_some());
        // back to what was saved: the clip of the inner level is gone again
        c.restore();
        assert_eq!(c.state().fill, red);
        assert_eq!(c.state().line_width, 1.0);
        assert_eq!(c.state().line_dash.as_ref(), [4.0, 2.0]);
        assert_eq!(c.state().transform, Matrix::translate(5.0, 0.0));
        assert!(c.state().clip.is_none());
        // nothing left to restore: nothing happens
        c.restore();
        assert_eq!(c.state().line_width, 1.0);
        // the path is not part of the state
        c.save();
        c.begin_path();
        c.rect(0.0, 0.0, 1.0, 1.0);
        c.restore();
        assert!(!c.path().is_empty());
    }

    #[test]
    fn draws_carry_the_state_they_were_made_under() {
        let green = PaintStyle::Color(Color::rgb(0, 255, 0));
        let mut c = CanvasCommands::new();
        c.set_global_alpha(0.5);
        c.fill_rect(0.0, 0.0, 10.0, 10.0);
        c.set_global_alpha(1.0);
        c.stroke_rect(2.0, 2.0, 4.0, 4.0);
        c.set_fill_style(green.clone());
        c.begin_path();
        c.rect(1.0, 1.0, 2.0, 2.0);
        c.rect(5.0, 5.0, 2.0, 2.0);
        c.fill(true);
        c.fill_text(3.0, 4.0, "hi", Some(20.0));
        c.stroke_text(3.0, 4.0, "ho", None);
        c.clear_rect(0.0, 0.0, 5.0, 5.0);
        // fillRect touches nothing but the list of draws: the path is still
        // the two rectangles
        assert_eq!(c.path().subpaths.len(), 2);
        let CanvasOp::Fill {
            path: first_path, ..
        } = &c.ops[0]
        else {
            panic!("fillRect is a fill");
        };
        assert_eq!(first_path.subpaths.len(), 1);
        let CanvasOp::Fill {
            path,
            even_odd,
            state,
        } = &c.ops[2]
        else {
            panic!("fill() is a fill");
        };
        assert_eq!(path.subpaths.len(), 2);
        assert!(path.subpaths[0].closed);
        assert!(*even_odd);
        assert_eq!(state.fill, green);
        // a draw made under a style keeps it, whatever comes after
        let alpha = |i: usize| match &c.ops[i] {
            CanvasOp::Fill { state, .. } | CanvasOp::Stroke { state, .. } => state.global_alpha,
            other => panic!("not a fill or a stroke: {other:?}"),
        };
        assert_eq!(alpha(0), 0.5);
        assert_eq!(alpha(1), 1.0);
        let CanvasOp::ClearRect { x, y, w, h, .. } = &c.ops[5] else {
            panic!("clearRect");
        };
        assert_eq!((*x, *y, *w, *h), (0.0, 0.0, 5.0, 5.0));
    }

    #[test]
    fn values_the_spec_ignores_change_nothing() {
        let mut c = CanvasCommands::new();
        let before = c.state().clone();
        for width in [0.0, -1.0, f32::INFINITY, f32::NAN] {
            c.set_line_width(width);
        }
        for alpha in [1.5, -0.1, f32::NAN] {
            c.set_global_alpha(alpha);
        }
        c.set_miter_limit(0.0);
        c.set_line_dash(vec![4.0, -2.0]);
        c.set_line_dash(vec![4.0, f32::NAN]);
        c.set_line_dash_offset(f32::INFINITY);
        assert_eq!(*c.state(), before);
        // a dash pattern of odd length is read twice over
        c.set_line_dash(vec![1.0, 2.0, 3.0]);
        assert_eq!(c.state().line_dash.as_ref(), [1.0, 2.0, 3.0, 1.0, 2.0, 3.0]);
        // the keywords are case-sensitive
        assert!(CanvasLineCap::from_name("Round").is_none());
        assert_eq!(
            CanvasLineJoin::from_name("bevel"),
            Some(CanvasLineJoin::Bevel)
        );
        assert_eq!(CanvasTextAlign::from_name("center").unwrap().anchor(), 0.5);
        assert_eq!(
            CanvasTextBaseline::from_name("middle").unwrap().name(),
            "middle"
        );

        // a draw with an argument that is missing or not a number draws nothing
        c.fill_rect(0.0, 0.0, f32::NAN, 4.0);
        c.stroke_rect(0.0, 0.0, 4.0, f32::INFINITY);
        c.clear_rect(f32::INFINITY, 0.0, 1.0, 1.0);
        c.fill_text(0.0, f32::NAN, "x", None);
        c.fill_text(0.0, 0.0, "x", Some(f32::NAN));
        c.line_to(1.0, f32::NAN);
        c.quadratic_curve_to(0.0, 0.0, 0.0, f32::NAN);
        c.begin_path();
        c.move_to(0.0, 0.0);
        c.fill(false);
        c.stroke();
        assert!(c.is_empty());
        c.line_to(10.0, 0.0);
        c.fill(false);
        assert_eq!(c.ops.len(), 1);
        // a negative radius is the one thing the spec throws for
        assert!(c
            .arc(0.0, 0.0, -1.0, 0.0, 1.0, false)
            .unwrap_err()
            .starts_with("IndexSizeError"));
        assert!(c
            .ellipse(0.0, 0.0, 1.0, -1.0, 0.0, 0.0, 1.0, false)
            .is_err());
        assert!(c.arc_to(1.0, 1.0, 2.0, 2.0, -1.0).is_err());
        // an argument that is not a number comes first: then nothing is thrown
        assert!(c.arc(0.0, 0.0, -1.0, f32::NAN, 1.0, false).is_ok());
    }

    #[test]
    fn clips_nest_and_unwind_with_restore() {
        let mut c = CanvasCommands::new();
        c.translate(100.0, 0.0);
        c.begin_path();
        c.rect(0.0, 0.0, 10.0, 10.0);
        c.clip(false);
        // the clip is kept in canvas px: the rectangle went through the transform
        let outer = c.state().clip.clone().unwrap();
        assert_eq!(outer.path.bounds(), Some(((100.0, 0.0), (110.0, 10.0))));
        assert!(outer.previous.is_none());
        c.save();
        c.reset_transform();
        c.begin_path();
        c.rect(105.0, 0.0, 10.0, 10.0);
        c.clip(true);
        let inner = c.state().clip.clone().unwrap();
        assert!(inner.even_odd);
        assert!(Rc::ptr_eq(inner.previous.as_ref().unwrap(), &outer));
        // restoring after the inner clip brings the outer one back
        c.restore();
        assert!(Rc::ptr_eq(c.state().clip.as_ref().unwrap(), &outer));
        // an empty path cuts everything out, as the spec has it
        c.begin_path();
        c.clip(false);
        assert!(c.state().clip.as_ref().unwrap().path.is_empty());
    }
}
