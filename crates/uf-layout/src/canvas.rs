//! `<canvas>`: the 2D drawing commands a page has issued for one element.
//!
//! The shell records the calls of a `CanvasRenderingContext2D` here (see
//! `shell/src/js.rs`); layout carries the list on the element's box, and the
//! renderer replays it into the box's padding area, scaled from the canvas's
//! own pixel coordinates to the box.
//!
//! A fresh canvas (nothing drawn yet, or `clearRect` over everything) paints
//! as transparent, per the spec.

use uf_css::Color;

/// One drawing call.
#[derive(Debug, Clone)]
pub enum CanvasOp {
    /// Set the fill colour for the fills that follow.
    FillColor(Color),
    /// Set the stroke colour for the strokes that follow.
    StrokeColor(Color),
    /// Set the stroke width (canvas px) for the strokes that follow.
    LineWidth(f32),
    ClearRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
    FillRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
    StrokeRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
    BeginPath,
    ClosePath,
    MoveTo {
        x: f32,
        y: f32,
    },
    LineTo {
        x: f32,
        y: f32,
    },
    /// A centre, radius, start and end angle (radians, y-down clockwise),
    /// and whether the arc takes the long way round.
    Arc {
        x: f32,
        y: f32,
        r: f32,
        start: f32,
        end: f32,
        anticlockwise: bool,
    },
    Fill,
    Stroke,
}

/// The commands of one canvas, as its 2D context recorded them.
#[derive(Debug, Clone, Default)]
pub struct CanvasCommands {
    pub ops: Vec<CanvasOp>,
}

impl CanvasCommands {
    pub fn push(&mut self, op: CanvasOp) {
        self.ops.push(op);
    }

    pub fn clear(&mut self) {
        self.ops.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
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
}

/// Approximate an arc as line pieces, as `uf-svg`'s arcs do.
pub fn arc_points(
    cx: f32,
    cy: f32,
    r: f32,
    start: f32,
    end: f32,
    anticlockwise: bool,
) -> Vec<(f32, f32)> {
    // normalize the sweep: clockwise (y-down) grows the angle; a zero sweep
    // is a full circle the requested way round
    let mut delta = end - start;
    if anticlockwise {
        while delta > 0.0 {
            delta -= std::f32::consts::TAU;
        }
        if delta >= 0.0 {
            delta = -std::f32::consts::TAU;
        }
    } else {
        while delta < 0.0 {
            delta += std::f32::consts::TAU;
        }
        if delta <= 0.0 {
            delta = std::f32::consts::TAU;
        }
    }
    let steps = ((delta.abs() / std::f32::consts::PI * 24.0).ceil() as usize).clamp(24, 96);
    (1..=steps)
        .map(|step| {
            let t = start + delta * step as f32 / steps as f32;
            (cx + r * t.cos(), cy + r * t.sin())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
