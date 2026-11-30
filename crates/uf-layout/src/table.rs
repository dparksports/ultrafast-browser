//! Table layout: the automatic kind, as far as pages meet it.
//!
//! A table (`display: table`) lays its rows out on a grid of columns. How
//! wide the columns are is decided first, from the cells: the least each
//! column can be (what its cells cannot do without) and the most they want
//! (their content on one line), a cell that spans columns asking its room
//! of those columns together. The table is as wide as it says, else as wide
//! as the columns want within the room there is. What is left over, or
//! missing, is shared out between the columns in proportion to how much
//! each can give or take. Then every cell is laid out at its column's width,
//! each row is as tall as its tallest cell, and the cells sit in their row
//! by `vertical-align`.
//!
//! Left out on purpose: `rowspan`, `table-layout: fixed`, and collapsed
//! borders — they lay out as separate ones with no spacing, so neighbours'
//! borders stand side by side instead of merging.

use super::*;

/// A row on its way through the layout.
struct Row {
    r#box: LayoutBox,
    /// Per cell, in order: the column it starts at, and how many it spans.
    cells: Vec<(usize, usize)>,
    /// The group it belongs to, for putting it back; `None` for a row of
    /// the table itself.
    group: Option<usize>,
    height: f32,
}

/// What the table is made of, in document order: captions, row groups and
/// the rows of the table itself (a group's rows go back into it).
enum Part {
    Caption(usize),
    Group(usize),
    Row(usize),
}

fn is_out_of_flow(b: &LayoutBox) -> bool {
    matches!(
        b.style.position,
        uf_css::Position::Absolute | uf_css::Position::Fixed
    )
}

/// The room between a table's cells, across and down: `border-spacing`, or
/// nothing once the borders are collapsed.
fn spacing(st: &ComputedStyle, width: f32, ctx: &Ctx) -> (f32, f32) {
    if st.border_collapse == BorderCollapse::Collapse {
        return (0.0, 0.0);
    }
    let (across, down) = st.border_spacing;
    (
        ctx.resolve_len(&across, st.font_size, width),
        ctx.resolve_len(&down, st.font_size, width),
    )
}

/// The least and the most a cell may be wide, as its margin box: what its
/// content cannot do without and what it wants on one line, and at least
/// the `width` it declares.
fn cell_widths(cell: &LayoutBox, containing_w: f32, ctx: &mut Ctx) -> (f32, f32) {
    let st = &cell.style;
    let margin = st.used_margin();
    let outer: f32 = [&margin.left, &margin.right]
        .into_iter()
        .flatten()
        .map(|m| ctx.resolve_used(m, st.font_size, containing_w))
        .sum();
    let frame = ctx.frame_width(st, containing_w);
    let mut least = flex::min_content_width(cell, containing_w, true, ctx);
    let mut most = max_content_width(cell, containing_w, ctx);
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

/// The columns of the `rows` before they are sized: per column, the least
/// and the most it can be wide (device px). A cell of one column says so
/// for itself; once those are heard, a cell that spans columns asks for
/// what it is still short of them together, shared out among them.
pub(super) fn column_sizes(
    rows: &[&LayoutBox],
    containing_w: f32,
    ctx: &mut Ctx,
) -> (Vec<f32>, Vec<f32>) {
    let (mut least, mut most): (Vec<f32>, Vec<f32>) = (Vec::new(), Vec::new());
    let mut spanning: Vec<(usize, usize, f32, f32)> = Vec::new();
    for row in rows {
        let mut col = 0;
        for cell in &row.children {
            if is_out_of_flow(cell) {
                continue;
            }
            let (w_least, w_most) = cell_widths(cell, containing_w, ctx);
            let span = cell.colspan as usize;
            if least.len() < col + span {
                least.resize(col + span, 0.0);
                most.resize(col + span, 0.0);
            }
            if span == 1 {
                least[col] = least[col].max(w_least);
                most[col] = most[col].max(w_most);
            } else {
                spanning.push((col, span, w_least, w_most));
            }
            col += span;
        }
    }
    for (start, span, w_least, w_most) in spanning {
        let have: f32 = least[start..start + span].iter().sum();
        let want: f32 = most[start..start + span].iter().sum();
        let short_least = ((w_least - have) / span as f32).max(0.0);
        let short_most = ((w_most - want) / span as f32).max(0.0);
        for i in start..start + span {
            least[i] += short_least;
            most[i] += short_most;
        }
    }
    for (most, least) in most.iter_mut().zip(&least) {
        *most = most.max(*least);
    }
    (least, most)
}

/// The widths of the columns once the `room` there is for them together is
/// known. Room to spare goes to the columns in proportion to how wide they
/// want to be; a shortage comes off in proportion to how much each can give
/// up; and never does a column go below the least it can be.
fn size_columns(least: &[f32], most: &[f32], room: f32) -> Vec<f32> {
    let (sum_least, sum_most): (f32, f32) = (least.iter().sum(), most.iter().sum());
    let give: f32 = most.iter().zip(least).map(|(m, l)| m - l).sum();
    if room >= sum_most {
        let extra = room - sum_most;
        most.iter()
            .map(|m| {
                m + if sum_most > 0.0 {
                    extra * m / sum_most
                } else {
                    extra / most.len().max(1) as f32
                }
            })
            .collect()
    } else if room > sum_least && give > 0.0 {
        let share = (room - sum_least) / give;
        least
            .iter()
            .zip(most)
            .map(|(l, m)| l + (m - l) * share)
            .collect()
    } else {
        least.to_vec()
    }
}

/// The border-box width a table's content needs: every column as little
/// (`widest` false) or as much (true) as it can be, the spacing and the
/// table's own padding and border around them. Known before layout, from
/// the boxes the cells were built as.
pub(super) fn intrinsic_width(
    b: &LayoutBox,
    containing_w: f32,
    widest: bool,
    ctx: &mut Ctx,
) -> f32 {
    let style = &b.style;
    let (least, most) = column_sizes(&rows_of(b), containing_w, ctx);
    let across = spacing(style, containing_w, ctx).0;
    let pad = style.used_padding();
    let frame = (style.border_width.left + style.border_width.right) * ctx.scale
        + ctx.resolve_used(&pad.left, style.font_size, containing_w)
        + ctx.resolve_used(&pad.right, style.font_size, containing_w);
    let columns: f32 = if widest {
        most.iter().sum()
    } else {
        least.iter().sum()
    };
    frame + across * 2.0 + columns + across * most.len().saturating_sub(1) as f32
}

/// The rows of a table box, in document order: its own, and those of each
/// of its row groups.
fn rows_of(b: &LayoutBox) -> Vec<&LayoutBox> {
    b.children
        .iter()
        .flat_map(|child| match child.style.display {
            Display::TableRowGroup => child.children.iter().collect(),
            _ => vec![child],
        })
        .collect()
}

/// Lay the table `b` out in its content box, which starts at (`bx`, `by`)
/// and is `width` wide inside the room `layout_box` gave it — which is
/// what it declares, or all there is when it declares nothing, in which
/// case the table ends up as wide as its columns need and `b.rect.w` says
/// so. Returns the table's content height.
pub(super) fn layout_table(
    b: &mut LayoutBox,
    width: f32,
    inner_h: Option<f32>,
    bx: f32,
    by: f32,
    ctx: &mut Ctx,
) -> f32 {
    let style = b.style.clone();
    let declared = style.used_width().is_some();
    let (across, down) = spacing(&style, width, ctx);

    // what the table is made of, in document order
    let mut parts: Vec<Part> = Vec::new();
    let mut captions: Vec<LayoutBox> = Vec::new();
    let mut groups: Vec<LayoutBox> = Vec::new();
    let mut rows: Vec<Row> = Vec::new();
    for child in std::mem::take(&mut b.children) {
        match child.style.display {
            Display::TableCaption => {
                parts.push(Part::Caption(captions.len()));
                captions.push(child);
            }
            Display::TableRowGroup => {
                let mut group = child;
                let inside = std::mem::take(&mut group.children);
                parts.push(Part::Group(groups.len()));
                let group_at = groups.len();
                for row in inside {
                    // what is out of the flow goes up to its containing block
                    if is_out_of_flow(&row) {
                        ctx.absolute.push(row);
                        continue;
                    }
                    parts.push(Part::Row(rows.len()));
                    rows.push(Row {
                        r#box: row,
                        cells: Vec::new(),
                        group: Some(group_at),
                        height: 0.0,
                    });
                }
                groups.push(group);
            }
            _ => {
                // a row of the table itself; anything else in its place is
                // taken for a row holding the one thing
                let mut row = child;
                if is_out_of_flow(&row) {
                    ctx.absolute.push(row);
                    continue;
                }
                if row.style.display != Display::TableRow {
                    let mut wrap = LayoutBox::empty_box();
                    wrap.children.push(row);
                    row = wrap;
                }
                parts.push(Part::Row(rows.len()));
                rows.push(Row {
                    r#box: row,
                    cells: Vec::new(),
                    group: None,
                    height: 0.0,
                });
            }
        }
    }
    for row in &mut rows {
        let children = std::mem::take(&mut row.r#box.children);
        let (in_flow, out): (Vec<LayoutBox>, Vec<LayoutBox>) =
            children.into_iter().partition(|c| !is_out_of_flow(c));
        ctx.absolute.extend(out);
        let mut col = 0;
        for cell in &in_flow {
            let span = cell.colspan as usize;
            row.cells.push((col, span));
            col += span;
        }
        row.r#box.children = in_flow;
    }

    // the columns
    let row_boxes: Vec<&LayoutBox> = rows.iter().map(|r| &r.r#box).collect();
    let (least, most) = column_sizes(&row_boxes, width, ctx);
    let n = least.len();
    let inner_room = (width - 2.0 * across).max(0.0);
    let gaps = across * n.saturating_sub(1) as f32;
    let columns = if declared {
        size_columns(&least, &most, (inner_room - gaps).max(0.0))
    } else {
        let wanted: f32 = most.iter().sum::<f32>() + gaps;
        let needed: f32 = least.iter().sum::<f32>() + gaps;
        let grid = wanted.min(inner_room).max(needed);
        size_columns(&least, &most, (grid - gaps).max(0.0))
    };
    let grid_w: f32 = columns.iter().sum::<f32>() + gaps;
    if !declared {
        b.rect.w = grid_w + 2.0 * across;
    }
    let table_w = b.rect.w;
    let mut col_x = Vec::with_capacity(n);
    let mut at = bx + across;
    for w in &columns {
        col_x.push(at);
        at += w + across;
    }

    // the captions, as blocks as wide as the table
    let mut y = by;
    for caption in &mut captions {
        layout_box(caption, table_w, inner_h, None, bx, &mut y, ctx);
    }
    let grid_top = y + down;

    // every cell at its column's width
    for row in &mut rows {
        let mut cells = std::mem::take(&mut row.r#box.children);
        let mut tallest = 0.0f32;
        for (ci, cell) in cells.iter_mut().enumerate() {
            let (start, span) = row.cells[ci];
            let spanned: f32 =
                columns[start..start + span].iter().sum::<f32>() + across * (span - 1) as f32;
            let st = &cell.style;
            let margin = st.used_margin();
            let frame = ctx.frame_width(st, table_w)
                + [&margin.left, &margin.right]
                    .into_iter()
                    .flatten()
                    .map(|m| ctx.resolve_used(m, st.font_size, table_w))
                    .sum::<f32>();
            let mut scratch = 0.0;
            layout_box(
                cell,
                table_w,
                None,
                Some((spanned - frame).max(0.0)),
                0.0,
                &mut scratch,
                ctx,
            );
            let bb = cell.border_box();
            tallest = tallest.max(bb.h + cell.margin.top + cell.margin.bottom);
        }
        let row_style = &row.r#box.style;
        let asked = row_style
            .used_height()
            .and_then(|h| ctx.resolve_used_v(&h, row_style.font_size, table_w, inner_h))
            .unwrap_or(0.0);
        row.height = tallest.max(asked);
        row.r#box.children = cells;
    }

    // into place: each row below the last, the cells in it by vertical-align
    let row_width = grid_w + 2.0 * across;
    let mut y = grid_top;
    for row in &mut rows {
        // where the cells that line up by their text put the row's baseline
        let baseline = row
            .r#box
            .children
            .iter()
            .filter(|c| matches!(c.style.vertical_align, VerticalAlign::Baseline))
            .map(|c| c.margin.top + flex::first_baseline(c))
            .fold(None::<f32>, |lowest, b| {
                Some(lowest.map_or(b, |l| l.max(b)))
            })
            .unwrap_or(0.0);
        for (ci, cell) in row.r#box.children.iter_mut().enumerate() {
            let bb = cell.border_box();
            let free = (row.height - bb.h - cell.margin.top - cell.margin.bottom).max(0.0);
            let offset = match cell.style.vertical_align {
                VerticalAlign::Middle => free / 2.0,
                VerticalAlign::Bottom | VerticalAlign::TextBottom => free,
                VerticalAlign::Baseline => {
                    (baseline - (cell.margin.top + flex::first_baseline(cell))).max(0.0)
                }
                _ => 0.0,
            };
            let (tx, ty) = (
                col_x[row.cells[ci].0] + cell.margin.left,
                y + cell.margin.top + offset,
            );
            shift_box(cell, tx - bb.x, ty - bb.y);
        }
        row.r#box.rect = Rect {
            x: bx,
            y,
            w: row_width,
            h: row.height,
        };
        y += row.height + down;
    }

    // the rows back into their groups, and everything back into the table
    let mut in_group: Vec<Vec<usize>> = vec![Vec::new(); groups.len()];
    for (ri, row) in rows.iter().enumerate() {
        if let Some(g) = row.group {
            in_group[g].push(ri);
        }
    }
    let mut boxes: Vec<Option<LayoutBox>> = rows.into_iter().map(|r| Some(r.r#box)).collect();
    for (gi, group) in groups.iter_mut().enumerate() {
        let own = in_group[gi].clone();
        group.children = own.into_iter().filter_map(|ri| boxes[ri].take()).collect();
        let (first, last) = match (group.children.first(), group.children.last()) {
            (Some(f), Some(l)) => (f.rect.y, l.rect.y + l.rect.h),
            _ => (grid_top, grid_top),
        };
        group.rect = Rect {
            x: bx,
            y: first,
            w: row_width,
            h: last - first,
        };
    }
    b.children = Vec::new();
    let mut captions = captions;
    let mut groups = groups;
    for part in &parts {
        match part {
            Part::Caption(i) => b
                .children
                .push(std::mem::replace(&mut captions[*i], LayoutBox::empty_box())),
            Part::Group(gi) => b
                .children
                .push(std::mem::replace(&mut groups[*gi], LayoutBox::empty_box())),
            Part::Row(ri) => {
                if let Some(row) = boxes[*ri].take() {
                    b.children.push(row);
                }
            }
        }
    }
    // the content height: the captions, then the grid with its spacing
    (y - by).max(inner_h.unwrap_or(0.0))
}
#[cfg(test)]
mod tests {
    use super::*;
    use uf_dom::{append_child, append_text, Node, NodeKind};

    fn el(tag: &str, style: &str, text: &str) -> NodeRef {
        let n = Node::element(tag);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            e.set_attr("style", style);
        }
        if !text.is_empty() {
            append_text(&n, text);
        }
        n
    }

    fn spanning(columns: &str, text: &str) -> NodeRef {
        let n = el("td", "", text);
        if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
            e.set_attr("colspan", columns);
        }
        n
    }

    fn page(children: &[NodeRef]) -> LayoutResult {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        for c in children {
            append_child(&body, c.clone());
        }
        let mut text = TextSystem::new();
        layout(&doc, &[], 400.0, 600.0, 1.0, &mut text, &HashMap::new())
    }

    /// `<table style="...">` with a `tr` per row of cells, laid out at 400px.
    fn lay(table_style: &str, rows: &[Vec<NodeRef>]) -> LayoutResult {
        let table = el("table", table_style, "");
        for cells in rows {
            let tr = Node::element("tr");
            for c in cells {
                append_child(&tr, c.clone());
            }
            append_child(&table, tr);
        }
        page(&[table])
    }

    /// The table of a page laid out by `lay`: the body's first box.
    fn table(r: &LayoutResult) -> &LayoutBox {
        &r.root.as_ref().unwrap().children[0].children[0]
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.1
    }

    #[test]
    fn columns_are_as_wide_as_their_content_wants() {
        let r = lay(
            "",
            &[vec![
                el("td", "", "a"),
                el("td", "", "mmmmmm"),
                el("td", "", "bb"),
            ]],
        );
        let (t, row) = (table(&r), &table(&r).children[0]);
        let c: Vec<Rect> = row.children.iter().map(LayoutBox::border_box).collect();
        assert_eq!(c.len(), 3);
        assert!(
            c[1].w > c[0].w + 20.0 && c[2].w > c[0].w,
            "a wider word, a wider column: {c:?}"
        );
        // side by side, 2px apart (the UA border-spacing), with 2px around
        assert!(near(c[1].x, c[0].x + c[0].w + 2.0));
        assert!(near(c[2].x, c[1].x + c[1].w + 2.0));
        assert!(near(t.border_box().x, c[0].x - 2.0));
        assert!(near(t.border_box().w, c[2].x + c[2].w - c[0].x + 4.0));
        // the table hugs its columns instead of filling the row
        assert!(t.border_box().w < 384.0, "{}", t.border_box().w);
        // and in a table narrower than its content, the text wraps
        let r = lay(
            "width: 100px",
            &[vec![el(
                "td",
                "",
                "one two three four five six seven eight",
            )]],
        );
        let (t, cell) = (table(&r), &table(&r).children[0].children[0]);
        assert!(near(t.border_box().w, 100.0), "{}", t.border_box().w);
        assert!(cell.all_lines.len() > 1, "wrapped onto several lines");
    }

    #[test]
    fn a_width_is_shared_out_and_a_long_word_is_never_cut() {
        // two columns in a 300px table: the room they leave, 294px, goes to
        // them in proportion to what each wants (as Blink shares it out)
        let r = lay(
            "width: 300px",
            &[vec![el("td", "", "aa"), el("td", "", "bbbb")]],
        );
        let row = &table(&r).children[0];
        assert!(near(table(&r).border_box().w, 300.0));
        let (a, b) = (&row.children[0].border_box(), &row.children[1].border_box());
        assert!(near(a.w + b.w, 294.0), "{a:?} {b:?}");
        assert!(
            b.w > a.w + 10.0,
            "the column that wants more gets more: {a:?} {b:?}"
        );
        // a word that does not fit keeps its column as wide as itself
        let r = lay(
            "width: 60px",
            &[vec![el("td", "", "Supercalifragilisticexpialidocious")]],
        );
        let cell = &table(&r).children[0].children[0];
        assert!(cell.border_box().w > 200.0, "{}", cell.border_box().w);
        assert_eq!(cell.all_lines[0].runs.len(), 1, "on the one line, whole");
        // ... and a `width` on a cell is what its column is, at the least
        let r = lay(
            "",
            &[vec![el("td", "width: 120px", "x"), el("td", "", "y")]],
        );
        let row = &table(&r).children[0];
        assert!(
            near(row.children[0].border_box().w, 122.0),
            "{}",
            row.children[0].border_box().w
        );
    }

    #[test]
    fn a_cell_may_span_columns() {
        // a heading over two columns, each holding a word of its own
        let r = lay(
            "",
            &[
                vec![spanning("2", "A wide heading for the table")],
                vec![el("td", "", "left"), el("td", "", "right")],
            ],
        );
        let (t, head, row) = (table(&r), &table(&r).children[0], &table(&r).children[1]);
        assert_eq!(head.children.len(), 1);
        let (h, l, rr) = (
            head.children[0].border_box(),
            row.children[0].border_box(),
            row.children[1].border_box(),
        );
        assert_eq!(
            head.children[0].all_lines.len(),
            1,
            "the heading keeps its line"
        );
        // as wide as the two columns and the space between them ...
        assert!(near(h.w, rr.x + rr.w - l.x), "{h:?} {l:?} {rr:?}");
        assert!(near(h.x, l.x));
        // ... which grew to carry it
        assert!(l.w > 60.0, "{}", l.w);
        assert!(near(t.border_box().w, rr.x + rr.w - t.border_box().x + 2.0));
    }

    #[test]
    fn rows_are_as_tall_as_their_tallest_cell_and_cells_sit_by_vertical_align() {
        let r = lay(
            "",
            &[vec![
                el("td", "height: 40px", "tall"),
                el("td", "vertical-align: top", "top"),
                el("td", "vertical-align: bottom", "bottom"),
                el("td", "", "middle, the UA default"),
            ]],
        );
        let row = &table(&r).children[0];
        let bb: Vec<Rect> = row.children.iter().map(LayoutBox::border_box).collect();
        // the tall cell: its 40px and the UA padding around them
        let (top, tall) = (bb[0].y, bb[0].h);
        assert!(
            near(tall, 42.0) && near(row.rect.h, tall),
            "{tall} {}",
            row.rect.h
        );
        assert!(near(bb[1].y, top), "top: {}", bb[1].y - top);
        assert!(near(bb[2].y + bb[2].h, top + tall), "bottom");
        assert!(
            near(bb[3].y, top + (tall - bb[3].h) / 2.0),
            "middle: {}",
            bb[3].y - top
        );
        // two rows: the second below the first, 2px down; the table is as
        // tall as both, with the spacing
        let r = lay(
            "",
            &[
                vec![el("td", "height: 30px", "")],
                vec![el("td", "height: 20px", "")],
            ],
        );
        let (t, first, second) = (table(&r), &table(&r).children[0], &table(&r).children[1]);
        let (h1, h2) = (
            first.children[0].border_box().h,
            second.children[0].border_box().h,
        );
        assert!(near(second.rect.y, first.rect.y + h1 + 2.0));
        assert!(near(t.rect.h, h1 + h2 + 3.0 * 2.0), "{}", t.rect.h);
    }

    #[test]
    fn row_groups_keep_their_rows_and_spacing_can_go() {
        // the rows of a group are laid out like the table's own
        let table_el = el("table", "", "");
        let group = Node::element("tbody");
        for h in ["30px", "20px"] {
            let tr = Node::element("tr");
            append_child(&tr, el("td", &format!("height: {h}"), ""));
            append_child(&group, tr);
        }
        append_child(&table_el, group);
        let r = page(&[table_el]);
        let g = &table(&r).children[0];
        assert_eq!(g.children.len(), 2, "the group keeps its rows");
        let (first, last) = (&g.children[0], &g.children[1]);
        assert!(near(
            last.rect.y,
            first.rect.y + first.children[0].border_box().h + 2.0
        ));
        assert!(
            near(g.rect.h, last.rect.y + last.rect.h - first.rect.y),
            "{}",
            g.rect.h
        );

        // `border-spacing: 0`, and collapsed borders, put the cells together
        for style in ["border-spacing: 0", "border-collapse: collapse"] {
            let r = lay(style, &[vec![el("td", "", "aa"), el("td", "", "bb")]]);
            let row = &table(&r).children[0];
            let (a, b) = (&row.children[0].border_box(), &row.children[1].border_box());
            assert!(near(b.x, a.x + a.w), "{style}: {} {}", b.x, a.x + a.w);
            assert!(near(table(&r).border_box().w, a.w + b.w), "{style}");
        }
    }
}
