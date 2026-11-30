//! Grid layout: `display: grid`, as far as pages meet it.
//!
//! The template names tracks along each axis (`grid-template-columns` and
//! `-rows`). The items are placed on them — by `grid-column` and `grid-row`
//! where those say, otherwise by the flow, row after row within the
//! explicit columns — and every track is sized before anything is laid out:
//! by the length it declares, else from what its items need (the least they
//! cannot do without, the most they want), with an item covering several
//! tracks asking its room of them together. Room left over goes to the
//! tracks up to what their items want, and then to the `fr` tracks, each a
//! share of what remains in proportion to its factor. The items are laid
//! out at the width of the tracks they cover, a row is as tall as its
//! tallest item, and each item sits in its area by `align-self` and
//! `justify-self` (stretching to fill it by default).
//!
//! Left out on purpose: `grid-auto-flow: column` lays out like `row`, as
//! does `dense`; `auto-fit` repeats like `auto-fill`, keeping its empty
//! tracks; named lines and areas, the `grid-template` shorthand and
//! subgrids.

use super::*;
use uf_css::{GridLine, TemplatePart, Track, TrackSize};

/// An item's place on the grid: its first column and row, and how many of
/// each it covers.
#[derive(Debug, Clone, Copy)]
struct Place {
    column: usize,
    row: usize,
    columns: usize,
    rows: usize,
}

/// The tracks a template names, with `repeat(n, …)` already laid out flat
/// and `repeat(auto-fill, …)` repeated as often as `room` allows.
fn tracks(template: &[TemplatePart], room: f32, gap: f32, font: f32, ctx: &Ctx) -> Vec<Track> {
    let mut out = Vec::new();
    for part in template {
        match part.count {
            Some(1) => out.push(part.track),
            Some(n) => out.extend(std::iter::repeat_n(part.track, n as usize)),
            // as many as fit: by the least the track can be, when that is a length
            None => {
                let least = match part.track.min {
                    TrackSize::Length(l) => ctx.resolve_len(&l, font, room),
                    _ => 0.0,
                };
                let fit = if least + gap > 0.0 {
                    ((room + gap) / (least + gap)).floor().max(1.0) as usize
                } else {
                    1
                };
                out.extend(std::iter::repeat_n(part.track, fit));
            }
        }
    }
    out
}

/// Where a start and an end line put an item along an axis with `template`
/// tracks: the first track (`None` when the flow decides), and how many it
/// covers.
fn resolve(start: GridLine, end: GridLine, template: usize) -> (Option<usize>, usize) {
    let line = |l: GridLine| -> Option<i64> {
        match l {
            // numbered from 1 (a template of 3 tracks has 4 lines); from the
            // end when negative, where -1 is the last line
            GridLine::Line(n) => Some(if n < 0 {
                template as i64 + 1 + n as i64
            } else {
                n as i64 - 1
            }),
            _ => None,
        }
    };
    let span = |n: u32| (n.max(1) as usize).min(uf_css::MAX_TRACKS as usize);
    let at = |i: i64| Some(i.max(0) as usize);
    let (first, last) = (line(start), line(end));
    match (start, end) {
        (GridLine::Auto, GridLine::Auto) => (None, 1),
        (GridLine::Auto, GridLine::Span(n))
        | (GridLine::Span(n), GridLine::Auto)
        | (GridLine::Span(n), GridLine::Span(_)) => (None, span(n)),
        // the end line is where the item stops: a span ends there
        (GridLine::Span(n), GridLine::Line(_)) => {
            (last.and_then(|l| at(l - span(n) as i64)), span(n))
        }
        (GridLine::Auto, GridLine::Line(_)) => (last.and_then(|l| at(l - 1)), 1),
        (GridLine::Line(_), GridLine::Auto) => (first.and_then(at), 1),
        (GridLine::Line(_), GridLine::Span(n)) => (first.and_then(at), span(n)),
        (GridLine::Line(_), GridLine::Line(_)) => match (first, last) {
            (Some(a), Some(b)) => {
                let (a, b) = (a.min(b), a.max(b));
                (at(a), (b - a).max(1) as usize)
            }
            _ => (None, 1),
        },
    }
}

/// Put every item on the grid: by its lines where it has them, else by the
/// flow. Returns each item's place, and how many columns the grid needs.
fn place(
    template_columns: usize,
    template_rows: usize,
    children: &[LayoutBox],
) -> (Vec<Place>, usize) {
    let mut places = Vec::with_capacity(children.len());
    let mut taken: Vec<Vec<bool>> = Vec::new();
    let mut needed = template_columns.max(1);
    let free = |taken: &[Vec<bool>], row: usize, col: usize, rows: usize, cols: usize| {
        (row..row + rows).all(|r| {
            (col..col + cols).all(|c| {
                !taken
                    .get(r)
                    .and_then(|line| line.get(c))
                    .copied()
                    .unwrap_or(false)
            })
        })
    };
    let (mut cur_row, mut cur_col) = (0usize, 0usize);
    for child in children {
        let st = &child.style;
        let (col_start, cols) = resolve(st.grid_column.0, st.grid_column.1, template_columns);
        let (row_start, rows) = resolve(st.grid_row.0, st.grid_row.1, template_rows);
        let (row, col) = match (row_start, col_start) {
            (Some(r), Some(c)) => (r, c),
            // a column of its own, the first row where it fits
            (None, Some(c)) => {
                let mut r = cur_row;
                while !free(&taken, r, c, rows, cols) {
                    r += 1;
                }
                (r, c)
            }
            (Some(r), None) => {
                let mut c = 0;
                while !free(&taken, r, c, rows, cols) {
                    c += 1;
                }
                (r, c)
            }
            // the flow: row after row, within the explicit columns
            (None, None) => {
                let limit = template_columns.max(cols);
                let (mut r, mut c) = (cur_row, cur_col);
                loop {
                    if c + cols > limit {
                        r += 1;
                        c = 0;
                    }
                    if free(&taken, r, c, rows, cols) {
                        break;
                    }
                    c += 1;
                }
                (cur_row, cur_col) = (r, c + cols);
                (r, c)
            }
        };
        while taken.len() < row + rows {
            taken.push(Vec::new());
        }
        for line in &mut taken[row..row + rows] {
            line.resize(line.len().max(col + cols), false);
            line[col..col + cols].fill(true);
        }
        needed = needed.max(col + cols);
        places.push(Place {
            column: col,
            row,
            columns: cols,
            rows,
        });
    }
    (places, needed)
}

/// The least and the most an item may be wide as its margin box (what its
/// content cannot do without, and what it wants on one line), and at least
/// the `width` it declares.
fn outer_widths(item: &LayoutBox, containing_w: f32, ctx: &mut Ctx) -> (f32, f32) {
    let st = &item.style;
    let margin = st.used_margin();
    let outer: f32 = [&margin.left, &margin.right]
        .into_iter()
        .flatten()
        .map(|m| ctx.resolve_used(m, st.font_size, containing_w))
        .sum();
    let frame = ctx.frame_width(st, containing_w);
    let mut least = flex::min_content_width(item, containing_w, true, ctx);
    let mut most = max_content_width(item, containing_w, ctx);
    if let Some(w) = st.used_width() {
        let declared = ctx.resolve_used(&w, st.font_size, containing_w);
        let declared = if st.box_sizing == BoxSizing::BorderBox {
            declared
        } else {
            declared + frame
        };
        least = least.max(declared);
        most = most.max(declared);
    }
    (least + outer, most + outer)
}

/// A track once sized: how wide (tall) it is, and what it may still take.
#[derive(Debug, Clone, Copy)]
struct Sized {
    /// What it is sized at before any room is shared out.
    base: f32,
    /// The most its items want it to be.
    limit: f32,
    /// Its `fr` factor, when the track is flexible.
    flex: f32,
}

fn by_content(size: TrackSize) -> bool {
    matches!(
        size,
        TrackSize::Auto | TrackSize::MinContent | TrackSize::MaxContent
    )
}

/// Size `count` tracks along an axis from what their items need. `track`
/// says which track applies at an index (the template's, else the implicit
/// one), `room` is what a percentage of the container resolves against,
/// and `measure` gives an item's least and most along the axis. An item
/// covering one track says so for it; once those are heard, an item covering
/// several asks for what the tracks together still lack, of those that go
/// by their content (of all of them, if none does).
fn measure(
    count: usize,
    items: &[(&LayoutBox, usize, usize)],
    track: impl Fn(usize) -> Track,
    room: f32,
    font: f32,
    ctx: &mut Ctx,
    measure: impl Fn(&LayoutBox, &mut Ctx) -> (f32, f32),
) -> Vec<Sized> {
    let length = |l: uf_css::Length| ctx.resolve_len(&l, font, room);
    let mut sized: Vec<Sized> = (0..count)
        .map(|i| {
            let t = track(i);
            let base = match t.min {
                TrackSize::Length(l) => length(l),
                _ => 0.0,
            };
            match t.max {
                TrackSize::Fr(f) => Sized {
                    base,
                    limit: base,
                    flex: f,
                },
                _ => Sized {
                    base,
                    limit: match t.max {
                        TrackSize::Length(l) => length(l),
                        _ => 0.0,
                    },
                    flex: 0.0,
                },
            }
        })
        .collect();
    let mut spanning: Vec<(usize, usize, f32, f32)> = Vec::new();
    for &(item, start, span) in items {
        let (least, most) = measure(item, ctx);
        if span == 1 {
            let t = track(start);
            if by_content(t.min) {
                sized[start].base = sized[start].base.max(least);
            }
            // a length is a length (the item wraps inside it); by content,
            // the track is as wide as the item wants
            if by_content(t.max) {
                sized[start].limit = sized[start].limit.max(most);
            }
        } else {
            spanning.push((start, span, least, most));
        }
    }
    for (start, span, least, most) in spanning {
        let range = start..(start + span).min(count);
        let open: Vec<usize> = range
            .clone()
            .filter(|&i| by_content(track(i).max))
            .collect();
        let onto: Vec<usize> = if open.is_empty() {
            range.clone().collect()
        } else {
            open
        };
        let (mut lack_least, mut lack_most) = (least, most);
        for i in range {
            if by_content(track(i).min) {
                lack_least -= sized[i].base;
            }
            if by_content(track(i).max) {
                lack_most -= sized[i].limit;
            }
        }
        let share = onto.len() as f32;
        for i in onto {
            if by_content(track(i).min) {
                sized[i].base += (lack_least / share).max(0.0);
            }
            if by_content(track(i).max) {
                sized[i].limit += (lack_most / share).max(0.0);
            }
        }
    }
    for s in &mut sized {
        s.limit = s.limit.max(s.base);
    }
    sized
}

/// Give the tracks the room there is (`room` is the container less its
/// gaps): first up to what their items want, shared out equally among those
/// that still can take it, then what is left to the `fr` tracks, each in
/// proportion to its factor and never below what it already has.
fn share_out(sized: &mut [Sized], room: f32) {
    // up to what the items want
    loop {
        let used: f32 = sized.iter().map(|s| s.base).sum();
        let free = room - used;
        if free <= 0.0 {
            break;
        }
        let open: Vec<usize> = sized
            .iter()
            .enumerate()
            .filter(|(_, s)| s.flex == 0.0 && s.limit > s.base + 0.01)
            .map(|(i, _)| i)
            .collect();
        if open.is_empty() {
            break;
        }
        let part = free / open.len() as f32;
        for i in open {
            let grow = part.min(sized[i].limit - sized[i].base);
            sized[i].base += grow.max(0.0);
        }
    }
    // the rest to the flexible tracks
    let mut open: Vec<usize> = (0..sized.len()).filter(|&i| sized[i].flex > 0.0).collect();
    while !open.is_empty() {
        let inflexible: f32 = (0..sized.len())
            .filter(|&i| !open.contains(&i))
            .map(|i| sized[i].base)
            .sum();
        let factors: f32 = open.iter().map(|&i| sized[i].flex).sum();
        let one = (room - inflexible).max(0.0) / factors;
        // a track that already has more than its share keeps it
        let held = open
            .iter()
            .copied()
            .find(|&i| sized[i].base > one * sized[i].flex + 0.01);
        match held {
            None => {
                for i in open {
                    sized[i].base = one * sized[i].flex;
                }
                break;
            }
            Some(i) => open.retain(|&j| j != i),
        }
    }
}

/// The border-box width a grid's content needs on one line: every column as
/// wide as its items want, the gaps and the grid's own frame around them.
/// Known before layout, from the boxes the items were built as.
pub(super) fn intrinsic_width(b: &LayoutBox, containing_w: f32, ctx: &mut Ctx) -> f32 {
    let style = &b.style;
    let gap = style
        .gap
        .map(|g| ctx.resolve_len(&g, style.font_size, containing_w))
        .unwrap_or(0.0);
    let columns = tracks(
        &style.grid_template_columns,
        containing_w,
        gap,
        style.font_size,
        ctx,
    );
    let rows = tracks(&style.grid_template_rows, 0.0, gap, style.font_size, ctx);
    let (places, count) = place(columns.len(), rows.len(), &b.children);
    let auto = style.grid_auto_columns;
    let items: Vec<(&LayoutBox, usize, usize)> = b
        .children
        .iter()
        .zip(&places)
        .map(|(c, p)| (c, p.column, p.columns))
        .collect();
    let sized = measure(
        count,
        &items,
        |i| columns.get(i).copied().unwrap_or(auto),
        containing_w,
        style.font_size,
        ctx,
        |item, ctx| outer_widths(item, containing_w, ctx),
    );
    let pad = style.used_padding();
    let frame = (style.border_width.left + style.border_width.right) * ctx.scale
        + ctx.resolve_used(&pad.left, style.font_size, containing_w)
        + ctx.resolve_used(&pad.right, style.font_size, containing_w);
    let columns: f32 = sized.iter().map(|s| s.limit.max(s.base)).sum();
    frame + columns + gap * count.saturating_sub(1) as f32
}

/// Lay the grid `b` out in its content box, which starts at (`bx`, `by`)
/// and is `width` wide and — when its height is definite — `inner_h` tall.
/// Returns the grid's content height.
pub(super) fn layout_grid(
    b: &mut LayoutBox,
    width: f32,
    inner_h: Option<f32>,
    bx: f32,
    by: f32,
    ctx: &mut Ctx,
) -> f32 {
    let style = b.style.clone();
    let font = style.font_size;
    let gap = style
        .gap
        .map(|g| ctx.resolve_len(&g, font, width))
        .unwrap_or(0.0);
    let mut children = std::mem::take(&mut b.children);
    if children.is_empty() {
        b.children = children;
        return inner_h.unwrap_or(0.0);
    }
    let columns = tracks(&style.grid_template_columns, width, gap, font, ctx);
    let rows = tracks(
        &style.grid_template_rows,
        inner_h.unwrap_or(0.0),
        gap,
        font,
        ctx,
    );
    let (places, n) = place(columns.len(), rows.len(), &children);
    let auto_column = style.grid_auto_columns;
    let auto_row = style.grid_auto_rows;

    // the columns, from what their items need, and the room there is
    let column_items: Vec<(&LayoutBox, usize, usize)> = children
        .iter()
        .zip(&places)
        .map(|(c, p)| (c, p.column, p.columns))
        .collect();
    let mut sized = measure(
        n,
        &column_items,
        |i| columns.get(i).copied().unwrap_or(auto_column),
        width,
        font,
        ctx,
        |item, ctx| outer_widths(item, width, ctx),
    );
    share_out(
        &mut sized,
        (width - gap * n.saturating_sub(1) as f32).max(0.0),
    );
    let column_sizes: Vec<f32> = sized.iter().map(|s| s.base).collect();

    // every item at the width of the columns it covers
    for (child, p) in children.iter_mut().zip(&places) {
        let area_w = spanned(&column_sizes, p.column, p.columns, gap);
        let st = &child.style;
        let margin = st.used_margin();
        let frame = ctx.frame_width(st, width)
            + [&margin.left, &margin.right]
                .into_iter()
                .flatten()
                .map(|m| ctx.resolve_used(m, st.font_size, width))
                .sum::<f32>();
        // along its column: stretching fills the area, else the item keeps
        // the width it has or fits its content into the area
        let stretch = matches!(
            st.justify_self.unwrap_or(style.justify_items),
            AlignItems::Stretch
        ) && st.used_width().is_none();
        let used_w = if stretch {
            Some((area_w - frame).max(0.0))
        } else if st.used_width().is_some() {
            None
        } else {
            fitted_width(child, width, ctx).map(|w| w.min((area_w - frame).max(0.0)))
        };
        let mut scratch = 0.0;
        layout_box(child, width, inner_h, used_w, 0.0, &mut scratch, ctx);
    }

    // the rows, from how tall the items came out
    let row_count = places
        .iter()
        .map(|p| p.row + p.rows)
        .max()
        .unwrap_or(0)
        .max(rows.len());
    let row_items: Vec<(&LayoutBox, usize, usize)> = children
        .iter()
        .zip(&places)
        .map(|(c, p)| (c, p.row, p.rows))
        .collect();
    let mut sized_rows = measure(
        row_count,
        &row_items,
        |i| rows.get(i).copied().unwrap_or(auto_row),
        inner_h.unwrap_or(0.0),
        font,
        ctx,
        |item, _| {
            let outer = item.border_box().h + item.margin.top + item.margin.bottom;
            (outer, outer)
        },
    );
    if let Some(h) = inner_h {
        share_out(
            &mut sized_rows,
            (h - gap * row_count.saturating_sub(1) as f32).max(0.0),
        );
    }
    let row_sizes: Vec<f32> = sized_rows.iter().map(|s| s.base).collect();

    // into place
    let edges = |sizes: &[f32], from: f32| {
        let mut at = from;
        sizes
            .iter()
            .map(|s| {
                let x = at;
                at += s + gap;
                x
            })
            .collect::<Vec<f32>>()
    };
    let (col_x, row_y) = (edges(&column_sizes, bx), edges(&row_sizes, by));
    for (child, p) in children.iter_mut().zip(&places) {
        let area = Rect {
            x: col_x[p.column],
            y: row_y[p.row],
            w: spanned(&column_sizes, p.column, p.columns, gap),
            h: spanned(&row_sizes, p.row, p.rows, gap),
        };
        let align = child.style.align_self.unwrap_or(style.align_items);
        // down its row: stretching fills the area (an item with a height keeps it)
        if matches!(align, AlignItems::Stretch) && child.style.used_height().is_none() {
            let frame_h =
                child.padding.top + child.padding.bottom + child.border.top + child.border.bottom;
            let fill = (area.h - frame_h - child.margin.top - child.margin.bottom).max(0.0);
            child.rect.h = ctx.clamp_height(child, fill, None, width, inner_h);
        }
        let bb = child.border_box();
        let along = |how: AlignItems, free: f32| match how {
            AlignItems::Center => free / 2.0,
            AlignItems::FlexEnd => free,
            _ => 0.0,
        };
        let justify = child.style.justify_self.unwrap_or(style.justify_items);
        let free_x = (area.w - bb.w - child.margin.left - child.margin.right).max(0.0);
        let free_y = (area.h - bb.h - child.margin.top - child.margin.bottom).max(0.0);
        let (tx, ty) = (
            area.x + child.margin.left + along(justify, free_x),
            area.y + child.margin.top + along(align, free_y),
        );
        let (dx, dy) = (tx - bb.x, ty - bb.y);
        if dx != 0.0 || dy != 0.0 {
            shift_box(child, dx, dy);
        }
        // a grid item stacks by its `z-index`, positioned or not
        child.z_index = z_level(&child.style, true);
    }
    b.children = children;
    let content_h: f32 =
        row_sizes.iter().sum::<f32>() + gap * row_sizes.len().saturating_sub(1) as f32;
    content_h.max(inner_h.unwrap_or(0.0))
}

/// How much of an axis a run of `count` tracks covers from `start`, the
/// gaps between them included.
fn spanned(sizes: &[f32], start: usize, count: usize, gap: f32) -> f32 {
    sizes[start..(start + count).min(sizes.len())]
        .iter()
        .sum::<f32>()
        + gap * count.saturating_sub(1) as f32
}
