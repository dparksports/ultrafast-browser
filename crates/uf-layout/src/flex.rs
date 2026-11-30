//! Flexbox layout: the items of a `display: flex` container.
//!
//! CSS Flexible Box Layout, as far as pages meet it. Every element child of
//! the container is an item (loose inline content is wrapped in an anonymous
//! block beforehand). The items are dealt with in `order`; each starts from
//! its flex basis, else its `width`/`height`, else what its content needs,
//! and takes or gives up its line's free space by `flex-grow`/`flex-shrink`,
//! within its min/max sizes. A container that wraps breaks its lines by the
//! sizes the items have at that point. `justify-content` then places the
//! items along the main axis, `align-items`/`align-self` across the line
//! (stretching what has no cross size of its own) and `align-content` the
//! lines themselves.
//!
//! Left out on purpose: `aspect-ratio`, and an item's baseline across a
//! column. What a row item's content needs is an estimate (`max_content_width`,
//! `min_content_width`) until it is laid out, as an inline-block's is.

use super::*;

/// Differences smaller than this are rounding, not layout.
const EPSILON: f32 = 0.01;

/// What the layout works out about one item along the way. Sizes are of the
/// content box; margins and frames are as laid out; all device px.
struct Item {
    /// Flex base size: the main size the item starts from.
    base: f32,
    /// The content-box main size: hypothetical at first, then the used one.
    main: f32,
    min: f32,
    max: f32,
    /// The item declares no minimum on the main axis, so the automatic one
    /// applies: what its content needs, unless it is a scroll container.
    auto_min: bool,
    /// Down a column, an item with neither a basis nor a height is sized by
    /// its content: the height layout gives it is its base.
    content_basis: bool,
    grow: f32,
    shrink: f32,
    /// The cross size as layout gave it, before any stretch.
    cross: f32,
    /// The item has a cross size of its own, and so is never stretched.
    fixed_cross: bool,
    /// Padding + border around the content, per axis.
    frame_main: f32,
    frame_cross: f32,
    /// Margins that are lengths, per axis: before and after on that axis.
    main_margins: (f32, f32),
    cross_margins: (f32, f32),
    /// `auto` margins: main before, main after, cross before, cross after.
    auto_margins: (bool, bool, bool, bool),
    /// Laid out at this main size, when it was.
    laid_main: Option<f32>,
    /// Where the border box goes, from the container's content corner:
    /// along the main axis, then along the cross one.
    pos: (f32, f32),
    line: usize,
}

impl Item {
    /// The item's base, minimum and maximum main sizes from its style.
    fn new(c: &LayoutBox, row: bool, width: f32, inner_h: Option<f32>, ctx: &mut Ctx) -> Item {
        let st = &c.style;
        let font = st.font_size;
        // percentages resolve against the container's main size: the width
        // of a row, the height of a column when it is definite
        let main_size = if row { Some(width) } else { inner_h };
        let main_of = |l: &CalcLength| ctx.resolve_used_v(l, font, width, main_size);
        let (frame_main, main_margins) = if row {
            (ctx.frame_width(st, width), margins_of(st, true, width, ctx))
        } else {
            (
                frame_height(st, width, ctx),
                margins_of(st, false, width, ctx),
            )
        };
        let (frame_cross, cross_margins) = if row {
            (
                frame_height(st, width, ctx),
                margins_of(st, false, width, ctx),
            )
        } else {
            (ctx.frame_width(st, width), margins_of(st, true, width, ctx))
        };
        let content_of = |declared: f32| {
            if st.box_sizing == BoxSizing::BorderBox {
                (declared - frame_main).max(0.0)
            } else {
                declared
            }
        };
        let (min_main, max_main) = if row {
            (st.used_min_width(), st.used_max_width())
        } else {
            (st.used_min_height(), st.used_max_height())
        };
        let max = max_main.and_then(|m| main_of(&m)).map(content_of);
        let auto_min = min_main.is_none();
        let declared_min = min_main.and_then(|m| main_of(&m)).map(content_of);
        // the main size the item is said to have: its basis, else its
        // `width` (a row) or `height` (a column)
        let specified = st
            .flex_basis
            .map(CalcLength::from)
            .and_then(|basis| main_of(&basis))
            .or_else(|| {
                if row {
                    st.used_width().and_then(|w| main_of(&w))
                } else {
                    st.used_height().and_then(|h| main_of(&h))
                }
            });
        let content_basis = !row && specified.is_none();
        let base = match specified {
            Some(d) => content_of(d),
            // a row item with nothing declared is as wide as its content
            // wants to be, within the room the row leaves it
            None if row => (max_content_width(c, width, ctx) - frame_main)
                .max(0.0)
                .min((width - frame_main - main_margins.0 - main_margins.1).max(0.0)),
            None => 0.0,
        };
        // `min-width: auto` (a flex item's default) holds the item at what
        // its content cannot do without: its widest unbreakable piece
        let min = declared_min.unwrap_or_else(|| {
            if !row {
                return 0.0;
            }
            let content = (min_content_width(c, width, true, ctx) - frame_main).max(0.0);
            match specified {
                // and never wider than it is said to be
                Some(d) => content.min(content_of(d)),
                None => content,
            }
        });
        let max = max.unwrap_or(f32::MAX);
        Item {
            base,
            main: base.clamp(min, max),
            min,
            max,
            auto_min,
            content_basis,
            grow: st.flex_grow,
            shrink: st.flex_shrink,
            cross: 0.0,
            fixed_cross: if row {
                st.used_height().is_some()
            } else {
                st.used_width().is_some()
            },
            frame_main,
            frame_cross,
            main_margins,
            cross_margins,
            auto_margins: auto_margins_of(st, row),
            laid_main: None,
            pos: (0.0, 0.0),
            line: 0,
        }
    }

    /// Take what a layout pass at `laid_main` gave the item. An `auto`
    /// margin counts as 0 here: the free space it takes is decided later.
    fn measured(&mut self, c: &LayoutBox, row: bool, laid_main: f32) {
        let (frame_main, before, after) = along(c, row);
        let (frame_cross, cross_before, cross_after) = along(c, !row);
        let (auto_before, auto_after, auto_cross_before, auto_cross_after) = self.auto_margins;
        self.frame_main = frame_main;
        self.frame_cross = frame_cross;
        self.main_margins = (
            if auto_before { 0.0 } else { before },
            if auto_after { 0.0 } else { after },
        );
        self.cross_margins = (
            if auto_cross_before { 0.0 } else { cross_before },
            if auto_cross_after { 0.0 } else { cross_after },
        );
        if !row && self.content_basis && self.laid_main.is_none() {
            self.base = c.rect.h;
            if self.auto_min && !c.style.overflow_y.clips() {
                self.min = self.base;
            }
            self.main = self.base.clamp(self.min, self.max);
        }
        self.cross = if row { c.rect.h } else { c.rect.w };
        self.laid_main = Some(laid_main);
    }

    /// The item's margin box along each axis.
    fn outer_main(&self) -> f32 {
        self.main + self.frame_main + self.main_margins.0 + self.main_margins.1
    }

    fn outer_cross(&self) -> f32 {
        self.cross + self.frame_cross + self.cross_margins.0 + self.cross_margins.1
    }
}

/// Padding + border from top to bottom of a style not laid out yet.
fn frame_height(st: &ComputedStyle, width: f32, ctx: &Ctx) -> f32 {
    let pad = st.used_padding();
    (st.border_width.top + st.border_width.bottom) * ctx.scale
        + ctx.resolve_used(&pad.top, st.font_size, width)
        + ctx.resolve_used(&pad.bottom, st.font_size, width)
}

/// The margins of a style that are lengths (an `auto` one is 0 here), across
/// a horizontal axis or a vertical one: before it, after it.
fn margins_of(st: &ComputedStyle, horizontal: bool, width: f32, ctx: &Ctx) -> (f32, f32) {
    let m = st.used_margin();
    let (before, after) = if horizontal {
        (&m.left, &m.right)
    } else {
        (&m.top, &m.bottom)
    };
    let resolve = |l: &Option<CalcLength>| {
        l.as_ref()
            .map_or(0.0, |c| ctx.resolve_used(c, st.font_size, width))
    };
    (resolve(before), resolve(after))
}

/// Which of an item's margins are `auto`: main before, main after, cross
/// before, cross after.
fn auto_margins_of(st: &ComputedStyle, row: bool) -> (bool, bool, bool, bool) {
    let m = &st.margin;
    if row {
        (
            m.left.is_none(),
            m.right.is_none(),
            m.top.is_none(),
            m.bottom.is_none(),
        )
    } else {
        (
            m.top.is_none(),
            m.bottom.is_none(),
            m.left.is_none(),
            m.right.is_none(),
        )
    }
}

/// The frame (padding + border) and the margins of a laid-out box along an
/// axis: the frame, the margin before it, the one after it.
fn along(c: &LayoutBox, horizontal: bool) -> (f32, f32, f32) {
    if horizontal {
        (
            c.padding.left + c.padding.right + c.border.left + c.border.right,
            c.margin.left,
            c.margin.right,
        )
    } else {
        (
            c.padding.top + c.padding.bottom + c.border.top + c.border.bottom,
            c.margin.top,
            c.margin.bottom,
        )
    }
}

/// The `min-content` width of a box's border box, estimated before layout:
/// the widest piece of its content that cannot wrap — its longest word, an
/// image, a preserved run of spaces, a child — plus its frame. A child's
/// declared `width` is what it contributes; the box's own is skipped when it
/// is a flex item (`own`): what an item's content needs does not depend on
/// how wide it is said to be. Inline elements' own padding and borders are
/// not counted, and neither is an inline-block (its size is only known once
/// it is laid out).
pub(super) fn min_content_width(b: &LayoutBox, containing_w: f32, own: bool, ctx: &mut Ctx) -> f32 {
    let style = &b.style;
    if style.display.is_table() {
        return table::intrinsic_width(b, containing_w, false, ctx);
    }
    if style.display == Display::Grid {
        return grid::intrinsic_width(b, containing_w, ctx);
    }
    let font = style.font_size;
    let pad = style.used_padding();
    let frame = (style.border_width.left + style.border_width.right) * ctx.scale
        + ctx.resolve_used(&pad.left, font, containing_w)
        + ctx.resolve_used(&pad.right, font, containing_w);
    // a picture is as wide as its own size says
    if let Some(pic) = &b.svg {
        return frame + pic.intrinsic.0 * ctx.scale;
    }
    // a canvas too, by its attributes
    if let Some((own_w, _)) = b.intrinsic {
        return frame + own_w * ctx.scale;
    }
    if let Some(width) = style.used_width().filter(|_| !own) {
        let declared = ctx.resolve_used(&width, font, containing_w);
        return if style.box_sizing == BoxSizing::BorderBox {
            declared
        } else {
            declared + frame
        };
    }
    let mut widest = 0.0f32;
    for segment in &b.inline_segments {
        for atom in segment {
            match atom {
                Atom::Word(word) => widest = widest.max(word.shaped.width),
                Atom::Image { w, .. } => widest = widest.max(*w),
                // a preserved run of spaces (`pre`) cannot wrap either
                Atom::Space {
                    spec,
                    count,
                    preserved: true,
                    ..
                } => widest = widest.max(ctx.text.space_width(spec) * *count as f32),
                _ => {}
            }
        }
    }
    // a flex row cannot be narrower than its items together
    let row = style.display == Display::Flex && style.flex_direction.is_row();
    let (mut items, mut count): (f32, usize) = (0.0, 0);
    for child in &b.children {
        if matches!(
            child.style.position,
            uf_css::Position::Absolute | uf_css::Position::Fixed
        ) {
            continue;
        }
        let child_style = &child.style;
        let child_margin = child_style.used_margin();
        let mut outer = min_content_width(child, containing_w, false, ctx);
        for length in [&child_margin.left, &child_margin.right]
            .into_iter()
            .flatten()
        {
            outer += ctx.resolve_used(length, child_style.font_size, containing_w);
        }
        count += 1;
        if row {
            items += outer;
        } else {
            widest = widest.max(outer);
        }
    }
    if row {
        if let Some(gap) = style.gap {
            items += ctx.resolve_len(&gap, font, containing_w) * count.saturating_sub(1) as f32;
        }
        widest = widest.max(items);
    }
    frame + widest
}

/// Share a line's free space out among its items, as CSS Flexbox 9.7 says:
/// in proportion to `flex-grow` when there is room, to `flex-shrink` times
/// the base size when there is not, an item stopping at its min/max size and
/// the rest going around again.
fn resolve_flexible(items: &mut [Item], line: &[usize], room: f32) {
    let used: f32 = line.iter().map(|&i| items[i].outer_main()).sum();
    let initial_free = room - used;
    let growing = initial_free > 0.0;
    let ratio = |it: &Item| {
        if growing {
            it.grow
        } else {
            it.shrink * it.base
        }
    };
    let factor_sum: f32 = line.iter().map(|&i| ratio(&items[i])).sum();
    // factors adding up to less than one share only that part of the room:
    // `flex-grow: 0.5` takes half of it, however many items there are
    if factor_sum < 1.0 {
        for &i in line {
            let it = &mut items[i];
            it.main = (it.main + initial_free * ratio(it)).clamp(it.min, it.max);
        }
        return;
    }
    // an item already outside its bounds stays where it is clamped to
    let mut frozen: Vec<bool> = line
        .iter()
        .map(|&i| {
            let it = &items[i];
            (it.main.clamp(it.min, it.max) - it.main).abs() > EPSILON
        })
        .collect();
    for _ in 0..=line.len() {
        let used: f32 = line.iter().map(|&i| items[i].outer_main()).sum();
        let free = room - used;
        if free.abs() < EPSILON {
            return;
        }
        let growing = free > 0.0;
        let ratio = |it: &Item| {
            if growing {
                it.grow
            } else {
                it.shrink * it.base
            }
        };
        let open: Vec<usize> = (0..line.len())
            .filter(|&k| !frozen[k] && ratio(&items[line[k]]) > 0.0)
            .collect();
        if open.is_empty() {
            return;
        }
        let total: f32 = open.iter().map(|k| ratio(&items[line[*k]])).sum();
        let targets: Vec<(usize, f32)> = open
            .iter()
            .map(|&k| {
                let it = &items[line[k]];
                (k, it.main + free * ratio(it) / total)
            })
            .collect();
        // the first item that would cross its bounds is held at them, and
        // what is left is shared out again
        let over = targets
            .iter()
            .copied()
            .find(|&(k, t)| (t.clamp(items[line[k]].min, items[line[k]].max) - t).abs() > EPSILON);
        match over {
            None => {
                for &(k, t) in &targets {
                    items[line[k]].main = t;
                }
                return;
            }
            Some((k, _)) => {
                let i = line[k];
                items[i].main = items[i].main.clamp(items[i].min, items[i].max);
                frozen[k] = true;
            }
        }
    }
}

/// Where the first baseline of a laid-out box is, from the top of its border
/// box: the first line in it, else its bottom edge (as a browser synthesizes
/// one for a box without text).
pub(super) fn first_baseline(b: &LayoutBox) -> f32 {
    fn first_line(b: &LayoutBox) -> Option<&LineBox> {
        b.all_lines
            .first()
            .or_else(|| b.children.iter().find_map(first_line))
    }
    let top = b.border_box().y;
    match first_line(b) {
        Some(line) => line.y + line.baseline - top,
        None => b.border_box().h,
    }
}

/// The width a column item is laid out at: nothing when it declares one; for
/// a stretched one, the line's cross size — except in the pass before the
/// lines of a wrapping container are known, where it is measured by its
/// content like any other; else what its content fits in.
#[allow(clippy::too_many_arguments)]
fn item_width(
    items: &[Item],
    children: &[LayoutBox],
    stretch: &[bool],
    i: usize,
    line_cross: f32,
    measure_wrapping: bool,
    width: f32,
    ctx: &mut Ctx,
) -> Option<f32> {
    if items[i].fixed_cross {
        return None;
    }
    if stretch[i] && !measure_wrapping {
        let it = &items[i];
        return Some(
            (line_cross - it.frame_cross - it.cross_margins.0 - it.cross_margins.1).max(0.0),
        );
    }
    fitted_width(&children[i], width, ctx)
}

/// Lay item `i` out at the content width (`row`) or height (a column) `main`
/// — and, for a column, `cross_width` — wherever it happens to land, and
/// take down what that gave it. `marks` is where `ctx`'s out-of-flow boxes
/// stood before this container's items were tried: a trial pass's are
/// dropped, the pass that counts collects them again.
#[allow(clippy::too_many_arguments)]
fn lay_item(
    children: &mut [LayoutBox],
    items: &mut [Item],
    i: usize,
    row: bool,
    width: f32,
    inner_h: Option<f32>,
    main: f32,
    cross_width: Option<f32>,
    marks: (usize, usize),
    ctx: &mut Ctx,
) {
    let (used_w, used_h) = if row {
        (Some(main), None)
    } else {
        (cross_width, Some(main))
    };
    children[i].used_h = used_h;
    let mut scratch = 0.0;
    layout_box(
        &mut children[i],
        width,
        inner_h,
        used_w,
        0.0,
        &mut scratch,
        ctx,
    );
    ctx.absolute.truncate(marks.0);
    ctx.fixed_boxes.truncate(marks.1);
    items[i].measured(&children[i], row, main);
}

/// Lay the items of the flex container `b` out in its content box, which
/// starts at (`bx`, `by`), is `width` wide and — when its height is definite
/// — `inner_h` tall (device px). Returns the container's content height.
pub(super) fn layout_flex(
    b: &mut LayoutBox,
    width: f32,
    inner_h: Option<f32>,
    bx: f32,
    by: f32,
    ctx: &mut Ctx,
) -> f32 {
    let style = b.style.clone();
    let row = style.flex_direction.is_row();
    let font = style.font_size;
    let gap = style
        .gap
        .map(|g| ctx.resolve_len(&g, font, width))
        .unwrap_or(0.0);
    // the container's content box along each axis; `None` when it is auto
    let (main_room, cross_room) = if row {
        (Some(width), inner_h)
    } else {
        (inner_h, Some(width))
    };
    let mut children = std::mem::take(&mut b.children);
    if children.is_empty() {
        b.children = children;
        return inner_h.unwrap_or(0.0);
    }
    let n = children.len();
    let mut items: Vec<Item> = children
        .iter()
        .map(|c| Item::new(c, row, width, inner_h, ctx))
        .collect();
    // `order`: lower first, ties in document order (the sort is stable)
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| children[i].style.order);
    // `align-self` on the item, else the container's `align-items`; only an
    // item without a cross size of its own is stretched to the line
    let stretch: Vec<bool> = (0..n)
        .map(|i| {
            let align = children[i].style.align_self.unwrap_or(style.align_items);
            matches!(align, AlignItems::Stretch) && !items[i].fixed_cross
        })
        .collect();
    let wrapping = style.flex_wrap != FlexWrap::NoWrap;
    // A trial pass leaves its out-of-flow boxes behind in `ctx`; the pass
    // that counts collects them again.
    let marks = (ctx.absolute.len(), ctx.fixed_boxes.len());

    // 1. Every item at its hypothetical main size, wherever it happens to
    //    land: what its margins are, and how tall (wide) it is there.
    for &i in &order {
        let cross_width = if row {
            None
        } else {
            item_width(&items, &children, &stretch, i, width, wrapping, width, ctx)
        };
        let main = items[i].main;
        lay_item(
            &mut children,
            &mut items,
            i,
            row,
            width,
            inner_h,
            main,
            cross_width,
            marks,
            ctx,
        );
    }

    // 2. Lines: once the container wraps, an item that does not fit the
    //    main axis starts a new one.
    let mut lines: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used_on_line = 0.0f32;
    for &i in &order {
        let outer = items[i].outer_main();
        if wrapping
            && used_on_line > 0.0
            && used_on_line + gap + outer > main_room.unwrap_or(f32::MAX) + EPSILON
        {
            lines.push(Vec::new());
            used_on_line = 0.0;
        }
        if used_on_line > 0.0 {
            used_on_line += gap;
        }
        used_on_line += outer;
        items[i].line = lines.len() - 1;
        lines.last_mut().unwrap().push(i);
    }

    // 3. The free space of each line goes to the items that can take it.
    if let Some(room) = main_room {
        for line in &lines {
            resolve_flexible(&mut items, line, room);
        }
    }

    // 4. The lines' cross sizes: the tallest (widest) item on each. A single
    //    line in a container with a definite cross size is that size.
    let n_lines = lines.len();
    let mut line_cross: Vec<f32> = lines
        .iter()
        .map(|line| {
            line.iter()
                .map(|&i| items[i].outer_cross())
                .fold(0.0, f32::max)
        })
        .collect();
    if n_lines == 1 {
        if let Some(room) = cross_room {
            line_cross[0] = line_cross[0].max(room);
        }
    }

    // 5. The final pass, at the used sizes. (A column item stretched in a
    //    wrapping container only now learns how wide its line is.)
    for &i in &order {
        if items[i].laid_main == Some(items[i].main) && (row || n_lines == 1) {
            continue;
        }
        let cross_width = if row {
            None
        } else {
            item_width(
                &items,
                &children,
                &stretch,
                i,
                line_cross[items[i].line],
                false,
                width,
                ctx,
            )
        };
        let main = items[i].main;
        lay_item(
            &mut children,
            &mut items,
            i,
            row,
            width,
            inner_h,
            main,
            cross_width,
            marks,
            ctx,
        );
    }

    // Down a row, the lines' cross sizes follow from the heights the items
    // ended up with; the stretch comes after them.
    if row {
        for (li, line) in lines.iter().enumerate() {
            line_cross[li] = line
                .iter()
                .map(|&i| items[i].outer_cross())
                .fold(0.0, f32::max);
            if n_lines == 1 {
                if let Some(room) = cross_room {
                    line_cross[li] = line_cross[li].max(room);
                }
            }
        }
    }

    // 6. The lines across the container's cross size.
    let lines_total: f32 = line_cross.iter().sum::<f32>() + gap * (n_lines - 1) as f32;
    let (lead, between): (f32, f32) = match cross_room.map(|room| room - lines_total) {
        Some(free) => match style.align_content {
            AlignContent::Stretch => {
                if free > 0.0 {
                    for lc in &mut line_cross {
                        *lc += free / n_lines as f32;
                    }
                }
                (0.0, 0.0)
            }
            AlignContent::Center => (free / 2.0, 0.0),
            AlignContent::FlexEnd => (free, 0.0),
            AlignContent::SpaceBetween => (0.0, free / (n_lines - 1).max(1) as f32),
            AlignContent::SpaceAround => (free / n_lines as f32 / 2.0, free / n_lines as f32),
            AlignContent::SpaceEvenly => (free / (n_lines + 1) as f32, free / (n_lines + 1) as f32),
            AlignContent::FlexStart => (0.0, 0.0),
        },
        None => (0.0, 0.0),
    };
    // `wrap-reverse` stacks the lines from the cross end
    let mut line_starts: Vec<f32> = Vec::with_capacity(n_lines);
    let mut at = lead;
    for &lc in &line_cross {
        line_starts.push(at);
        at += lc + gap + between;
    }
    if style.flex_wrap == FlexWrap::WrapReverse {
        line_starts.reverse();
    }

    // 7. Into place: along the main axis by `justify-content`, across the
    //    line by `align-self` (or a stretched size).
    for (li, line) in lines.iter().enumerate() {
        let count = line.len();
        let used: f32 = line.iter().map(|&i| items[i].outer_main()).sum();
        let line_main = main_room.unwrap_or(used + gap * (count - 1) as f32);
        let free = (line_main - used - gap * (count - 1) as f32).max(0.0);
        // `auto` margins on the main axis take the free space first
        let autos = line
            .iter()
            .filter(|&&i| items[i].auto_margins.0 || items[i].auto_margins.1)
            .count();
        let share = if autos > 0 { free / autos as f32 } else { 0.0 };
        let leftover = if autos > 0 { 0.0 } else { free };
        let (lead, between): (f32, f32) = match style.justify_content {
            JustifyContent::FlexStart => (0.0, 0.0),
            JustifyContent::Center => (leftover / 2.0, 0.0),
            JustifyContent::FlexEnd => (leftover, 0.0),
            JustifyContent::SpaceBetween => (
                0.0,
                if count > 1 {
                    leftover / (count - 1) as f32
                } else {
                    0.0
                },
            ),
            JustifyContent::SpaceAround => (leftover / count as f32 / 2.0, leftover / count as f32),
            JustifyContent::SpaceEvenly => {
                (leftover / (count + 1) as f32, leftover / (count + 1) as f32)
            }
        };
        // where the items that line up by their baseline put it
        let baselines = line
            .iter()
            .filter(|&&i| {
                row && matches!(
                    children[i].style.align_self.unwrap_or(style.align_items),
                    AlignItems::Baseline
                )
            })
            .map(|&i| first_baseline(&children[i]) + items[i].cross_margins.0)
            .fold(None::<f32>, |furthest, b| {
                Some(furthest.map_or(b, |f| f.max(b)))
            })
            .unwrap_or(0.0);
        let mut cursor = lead;
        for &i in line {
            let it = &mut items[i];
            let (mut before, mut after) = it.main_margins;
            if it.auto_margins.0 {
                before = share;
            }
            if it.auto_margins.1 {
                after = share;
            }
            it.main_margins = (before, after);
            let outer = it.main + it.frame_main + before + after;
            // from the main start, or from the main end when the axis is reversed
            it.pos.0 = if style.flex_direction.is_reversed() {
                line_main - cursor - after - (it.main + it.frame_main)
            } else {
                cursor + before
            };
            cursor += outer + gap + between;

            let free = (line_cross[li] - it.outer_cross()).max(0.0);
            let (mut cross_before, mut cross_after) = it.cross_margins;
            let cross_autos = it.auto_margins.2 as usize + it.auto_margins.3 as usize;
            let across = if cross_autos > 0 {
                // `auto` margins across the line share what is left of it
                let part = free / cross_autos as f32;
                if it.auto_margins.2 {
                    cross_before = part;
                }
                if it.auto_margins.3 {
                    cross_after = part;
                }
                0.0
            } else {
                let align = children[i].style.align_self.unwrap_or(style.align_items);
                let at = match align {
                    AlignItems::FlexStart | AlignItems::Stretch => 0.0,
                    AlignItems::Center => free / 2.0,
                    AlignItems::FlexEnd => free,
                    AlignItems::Baseline => {
                        (baselines - (first_baseline(&children[i]) + cross_before)).max(0.0)
                    }
                };
                if style.flex_wrap == FlexWrap::WrapReverse {
                    free - at
                } else {
                    at
                }
            };
            it.cross_margins = (cross_before, cross_after);
            it.pos.1 = line_starts[li] + cross_before + across;
        }
    }

    // 8. Stretch, move and record.
    for (i, c) in children.iter_mut().enumerate() {
        let it = &items[i];
        if row && stretch[i] {
            let fill =
                (line_cross[it.line] - it.frame_cross - it.cross_margins.0 - it.cross_margins.1)
                    .max(0.0);
            c.rect.h = ctx.clamp_height(c, fill, None, width, inner_h);
        }
        let bb = c.border_box();
        let (target_x, target_y) = if row {
            (bx + it.pos.0, by + it.pos.1)
        } else {
            (bx + it.pos.1, by + it.pos.0)
        };
        let (dx, dy) = (target_x - bb.x, target_y - bb.y);
        if dx != 0.0 || dy != 0.0 {
            shift_box(c, dx, dy);
        }
        let (m, c_m) = (it.main_margins, it.cross_margins);
        c.margin = if row {
            SidesF {
                left: m.0,
                right: m.1,
                top: c_m.0,
                bottom: c_m.1,
            }
        } else {
            SidesF {
                left: c_m.0,
                right: c_m.1,
                top: m.0,
                bottom: m.1,
            }
        };
        // a flex item stacks by its `z-index`, positioned or not
        c.z_index = z_level(&c.style, true);
    }
    b.children = children;

    // the container's own content height: what it was said to be, else what
    // the lines add up to down a row, the tallest of them down a column
    if let Some(h) = inner_h {
        return h;
    }
    if row {
        line_cross.iter().sum::<f32>() + gap * (n_lines - 1) as f32
    } else {
        lines
            .iter()
            .map(|line| {
                line.iter().map(|&i| items[i].outer_main()).sum::<f32>()
                    + gap * (line.len() - 1) as f32
            })
            .fold(0.0, f32::max)
    }
}
