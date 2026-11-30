//! The grid properties as computed values: the tracks a template names, and
//! where an item is placed on them. Sizing the tracks is layout's part
//! (`uf-layout::grid`).

use crate::computed::AlignItems;
use crate::parser::{components, split_components};
use crate::values::{Length, Value};

/// The least or the most a grid track may be.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrackSize {
    /// What its items cannot do without (their `min-content`), at most the
    /// `max-content` — a track that goes by its content alone.
    Auto,
    MinContent,
    MaxContent,
    Length(Length),
    /// A share of the room the other tracks leave: `1fr` takes what a
    /// flexible track's factor says, of the whole.
    Fr(f32),
}

/// One track of a template: its `min` and its `max` (a plain `100px` is both).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Track {
    pub min: TrackSize,
    pub max: TrackSize,
}

/// One piece of a template: a track, and how many times it is repeated. A
/// plain track is there once; `repeat(3, …)` three times (laid out flat here,
/// so `count` is 1 for each of them); `repeat(auto-fill, …)` and `auto-fit`
/// repeat as many times as the room allows, which is only known at layout
/// (`count` `None`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemplatePart {
    pub track: Track,
    pub count: Option<u32>,
}

/// One end of an item's placement on an axis: `grid-column: 2 / span 3`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GridLine {
    /// Where the flow puts it.
    Auto,
    /// A numbered line of the template, from 1 (a negative number counts
    /// from the end).
    Line(i32),
    /// That many tracks, from wherever it starts.
    Span(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum GridAutoFlow {
    #[default]
    Row,
    Column,
    /// As `row`, filling gaps earlier items left behind.
    RowDense,
    /// As `column`, filling gaps.
    ColumnDense,
}

/// The most tracks a template is laid out with, however far a `repeat` or a
/// span reaches.
pub const MAX_TRACKS: u32 = 1000;

fn track_size(v: &Value) -> Option<TrackSize> {
    Some(match v {
        Value::Auto => TrackSize::Auto,
        Value::Length(l) => TrackSize::Length(*l),
        Value::Number(n) if *n == 0.0 => {
            TrackSize::Length(Length(0.0, crate::values::LengthUnit::Px))
        }
        Value::Calc(c) => TrackSize::Length(c.single_term()?),
        Value::Keyword(k) => match k.as_str() {
            "min-content" => TrackSize::MinContent,
            "max-content" => TrackSize::MaxContent,
            _ => {
                let fr = k.strip_suffix("fr")?;
                TrackSize::Fr(fr.trim().parse::<f32>().ok()?.max(0.0))
            }
        },
        _ => return None,
    })
}

/// A track as one value: a size, or `minmax(least, most)`. A plain size is
/// both its least and its most — except a share of the room, `1fr`, which
/// is `minmax(auto, 1fr)`: never narrower than what its items need.
pub fn parse_track(v: &Value) -> Option<Track> {
    let single = |size: TrackSize| {
        Some(Track {
            min: match size {
                TrackSize::Fr(_) => TrackSize::Auto,
                other => other,
            },
            max: size,
        })
    };
    let Value::Keyword(k) = v else {
        return track_size(v).and_then(single);
    };
    let Some(inner) = k
        .strip_prefix("minmax(")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return track_size(v).and_then(single);
    };
    let (least, most) = inner.split_once(',')?;
    let (least, most) = (
        crate::parser::parse_value(least.trim())?,
        crate::parser::parse_value(most.trim())?,
    );
    let max = track_size(&most)?;
    // a minimum is never a share of the room: `minmax(1fr, …)` is no minimum
    let min = match track_size(&least)? {
        TrackSize::Fr(_) => return None,
        other => other,
    };
    Some(Track { min, max })
}

/// `grid-template-columns` and `grid-template-rows`: a list of tracks, with
/// `repeat()` among them. `None` for anything that is not such a list.
pub fn parse_template(v: &Value) -> Option<Vec<TemplatePart>> {
    let parts = components(v)?;
    let mut out: Vec<TemplatePart> = Vec::new();
    let mut at = 0;
    if matches!(parts.first(), Some(Value::None)) {
        return Some(Vec::new());
    }
    while at < parts.len() {
        let part = &parts[at];
        at += 1;
        let Value::Keyword(k) = part else {
            out.push(TemplatePart {
                track: parse_track(part)?,
                count: Some(1),
            });
            continue;
        };
        let Some(inner) = k
            .strip_prefix("repeat(")
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            out.push(TemplatePart {
                track: parse_track(part)?,
                count: Some(1),
            });
            continue;
        };
        let (count, list) = inner.split_once(',')?;
        let count = count.trim();
        // what is repeated: a list of tracks, laid out flat
        let mut tracks = Vec::new();
        for piece in split_components(list.trim()) {
            tracks.push(parse_track(&crate::parser::parse_value(piece)?)?);
        }
        if tracks.is_empty() {
            return None;
        }
        if matches!(count, "auto-fill" | "auto-fit") {
            // repeated as many times as fit: one track of its own to size, per piece
            if tracks.len() != 1 {
                return None;
            }
            out.push(TemplatePart {
                track: tracks[0],
                count: None,
            });
        } else {
            let times: u32 = count.parse().ok()?;
            let times = times.min(MAX_TRACKS / tracks.len() as u32);
            for _ in 0..times {
                for t in &tracks {
                    out.push(TemplatePart {
                        track: *t,
                        count: Some(1),
                    });
                }
            }
        }
        if out.len() > MAX_TRACKS as usize {
            return None;
        }
    }
    Some(out)
}

/// `grid-column` and `grid-row`: a start line, or a start and an end (after
/// a `/`); a line is a number, a negative one, `span N` or `auto`.
pub fn parse_placement(v: &Value) -> Option<(GridLine, GridLine)> {
    let parts = components(v)?;
    let line = |tokens: &[Value]| -> Option<GridLine> {
        Some(match tokens {
            [Value::Auto] => GridLine::Auto,
            [Value::Number(n)] => GridLine::Line(n.round() as i32),
            [Value::Keyword(k), Value::Number(n)] if k == "span" => {
                GridLine::Span(n.round().clamp(1.0, MAX_TRACKS as f32) as u32)
            }
            _ => return None,
        })
    };
    // the two lines are separated by a `/`; what comes before one `span N`
    // is that span on its own
    let slash = parts
        .iter()
        .position(|p| matches!(p, Value::Keyword(k) if k == "/"));
    let (left, right): (&[Value], &[Value]) = match slash {
        Some(i) => (&parts[..i], &parts[i + 1..]),
        None => (&parts[..], &[]),
    };
    let start = line(left)?;
    // `grid-column: 2` is one track from line 2; `span 2` is a span from
    // wherever the flow starts it
    let end = if right.is_empty() {
        GridLine::Auto
    } else {
        line(right)?
    };
    Some((start, end))
}

/// A template as text, for `getComputedStyle`: what was declared, track by
/// track (`repeat(n, …)` spread out, `auto-fill` as it was written).
pub fn template_css(parts: &[TemplatePart]) -> String {
    if parts.is_empty() {
        return "none".to_string();
    }
    parts
        .iter()
        .map(|p| match p.count {
            None => format!("repeat(auto-fill, {})", track_css(p.track)),
            Some(1) => track_css(p.track),
            Some(n) => format!("repeat({n}, {})", track_css(p.track)),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A number as CSS writes it: `1`, not `1.0`.
fn number(n: f32) -> String {
    if (n - n.round()).abs() < 1e-4 {
        format!("{}", n.round() as i64)
    } else {
        let s = format!("{n:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// A length as CSS writes it, in the unit it was given in.
pub fn length_css(l: &Length) -> String {
    let unit = match l.1 {
        crate::values::LengthUnit::Px => "px",
        crate::values::LengthUnit::Em => "em",
        crate::values::LengthUnit::Rem => "rem",
        crate::values::LengthUnit::Percent => "%",
        crate::values::LengthUnit::Vh => "vh",
        crate::values::LengthUnit::Vw => "vw",
    };
    format!("{}{unit}", number(l.0))
}

/// A track as text.
pub fn track_css(t: Track) -> String {
    let size = |s: TrackSize| match s {
        TrackSize::Auto => "auto".to_string(),
        TrackSize::MinContent => "min-content".to_string(),
        TrackSize::MaxContent => "max-content".to_string(),
        TrackSize::Length(l) => length_css(&l),
        TrackSize::Fr(f) => format!("{}fr", number(f)),
    };
    if t.min == t.max {
        size(t.min)
    } else {
        format!("minmax({}, {})", size(t.min), size(t.max))
    }
}

/// A placement as text.
pub fn placement_css(start: GridLine, end: GridLine) -> String {
    let one = |l: GridLine| match l {
        GridLine::Auto => "auto".to_string(),
        GridLine::Line(n) => n.to_string(),
        GridLine::Span(n) => format!("span {n}"),
    };
    if end == GridLine::Auto {
        one(start)
    } else {
        format!("{} / {}", one(start), one(end))
    }
}

/// `justify-items` and `justify-self`, `place-self`'s second keyword.
pub fn parse_align(v: &Value) -> Option<AlignItems> {
    if let Value::Keyword(k) = v {
        match k.as_str() {
            "start" | "self-start" => return Some(AlignItems::FlexStart),
            "end" | "self-end" => return Some(AlignItems::FlexEnd),
            _ => {}
        }
    }
    crate::computed::align_from(v)
}
