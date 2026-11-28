//! CSS parser: strip comments, split rules, parse selectors + declarations.
//! Rules nested under `@media` are kept with their condition attached; other
//! at-rules (and their nested-brace blocks, like `@supports`) are skipped.

use crate::values::{expand_sides, parse_color, Length, LengthUnit, Sides, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct Specificity {
    pub ids: u32,
    pub classes: u32,
    pub elements: u32,
}

impl Specificity {
    pub const ZERO: Specificity = Specificity {
        ids: 0,
        classes: 0,
        elements: 0,
    };
}

/// One compound selector: `div.class#id`.
#[derive(Debug, Clone, PartialEq)]
pub struct Compound {
    pub tag: Option<String>, // None = wildcard/absent
    pub classes: Vec<String>,
    pub id: Option<String>,
}

impl Compound {
    pub fn matches_tag(&self, tag: &str) -> bool {
        self.tag.as_ref().map(|t| t == tag).unwrap_or(true)
    }
    pub fn matches_id(&self, id: Option<&str>) -> bool {
        match (&self.id, id) {
            (Some(want), Some(have)) => want == have,
            (None, _) => true,
            (Some(_), None) => false,
        }
    }
    pub fn matches_classes(&self, classes: &[String]) -> bool {
        self.classes.iter().all(|c| classes.contains(c))
    }
    pub fn specificity(&self) -> Specificity {
        Specificity {
            ids: u32::from(self.id.is_some()),
            classes: self.classes.len() as u32,
            elements: u32::from(self.tag.is_some()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Combinator {
    Descendant,
    Child,
}

/// Full selector: rightmost compound is the subject, chained leftwards.
/// Stored left-to-right with combinators between compounds.
#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    pub compounds: Vec<Compound>,
    pub combinators: Vec<Combinator>, // len = compounds.len() - 1
    /// Selectors with pseudo-classes (`:hover`) never match; kept for parse fidelity.
    pub has_pseudo: bool,
}

impl Selector {
    pub fn specificity(&self) -> Specificity {
        let mut total = Specificity::ZERO;
        for c in &self.compounds {
            let s = c.specificity();
            total.ids += s.ids;
            total.classes += s.classes;
            total.elements += s.elements;
        }
        total
    }

    /// Match against `node`. `chain` is the ancestor chain (root first),
    /// `node` last; `chain_with(node)[i]` = node's ancestors + itself.
    pub fn matches(
        &self,
        node_tag: &str,
        node_id: Option<&str>,
        node_classes: &[String],
        chain_tags: &[&str],
        chain_ids: &[Option<&str>],
        chain_classes: &[Vec<String>],
    ) -> bool {
        if self.has_pseudo || self.compounds.is_empty() {
            return false;
        }
        let last = self.compounds.len() - 1;
        // subject must match the node itself
        let subject = &self.compounds[last];
        if !subject.matches_tag(node_tag)
            || !subject.matches_id(node_id)
            || !subject.matches_classes(node_classes)
        {
            return false;
        }
        // walk leftwards
        let mut chain_pos = chain_tags.len(); // exclusive index into chain (node itself excluded)
        for i in (0..last).rev() {
            let need_child = self.combinators[i] == Combinator::Child;
            let compound = &self.compounds[i];
            if need_child {
                // parent is chain[chain_pos - 1]
                if chain_pos == 0 {
                    return false;
                }
                chain_pos -= 1;
                if !compound_matches_at(compound, chain_tags, chain_ids, chain_classes, chain_pos) {
                    return false;
                }
            } else {
                // any ancestor (or parent) — walk up
                let mut found = false;
                while chain_pos > 0 {
                    chain_pos -= 1;
                    if compound_matches_at(
                        compound,
                        chain_tags,
                        chain_ids,
                        chain_classes,
                        chain_pos,
                    ) {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return false;
                }
            }
        }
        true
    }
}

fn compound_matches_at(
    compound: &Compound,
    tags: &[&str],
    ids: &[Option<&str>],
    classes: &[Vec<String>],
    idx: usize,
) -> bool {
    compound.matches_tag(tags[idx])
        && compound.matches_id(ids[idx])
        && compound.matches_classes(&classes[idx])
}

#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    pub name: String,
    pub value: Value,
    pub important: bool,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub selectors: Vec<Selector>,
    pub declarations: Vec<Declaration>,
    /// `@media` condition the rule was nested under (None = unconditional).
    pub media: Option<MediaQuery>,
}

/// Supported subset of media-query conditions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaQuery {
    pub min_width: Option<f32>,
    pub max_width: Option<f32>,
}

impl MediaQuery {
    /// Evaluate against a CSS-pixel viewport width. Unknown features are
    /// treated as satisfied (bias toward desktop stylesheets).
    pub fn matches(&self, viewport_width: f32) -> bool {
        if let Some(min) = self.min_width {
            if viewport_width < min {
                return false;
            }
        }
        if let Some(max) = self.max_width {
            if viewport_width > max {
                return false;
            }
        }
        true
    }

    /// This condition and `other` at once (a `@media` nested inside another):
    /// the wider minimum, the narrower maximum. None when the range is empty.
    fn intersect(self, other: MediaQuery) -> Option<MediaQuery> {
        let min_width = match (self.min_width, other.min_width) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let max_width = match (self.max_width, other.max_width) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let empty = matches!((min_width, max_width), (Some(lo), Some(hi)) if lo > hi);
        (!empty).then_some(MediaQuery {
            min_width,
            max_width,
        })
    }

    /// Either this condition or `other` (a comma-separated list). None when
    /// the two ranges are disjoint: that union is not one width range.
    fn union(self, other: MediaQuery) -> Option<MediaQuery> {
        let lo = |mq: MediaQuery| mq.min_width.unwrap_or(f32::NEG_INFINITY);
        let hi = |mq: MediaQuery| mq.max_width.unwrap_or(f32::INFINITY);
        if hi(self) < lo(other) || hi(other) < lo(self) {
            return None;
        }
        Some(MediaQuery {
            min_width: match (self.min_width, other.min_width) {
                (Some(a), Some(b)) => Some(a.min(b)),
                _ => None,
            },
            max_width: match (self.max_width, other.max_width) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            },
        })
    }
}

/// Where a rule sits relative to `@media` blocks while a sheet is split.
#[derive(Debug, Clone, Copy, PartialEq)]
enum MediaScope {
    /// An enclosing condition can never hold — nothing inside can apply.
    Never,
    /// Not inside a `@media` block.
    Unconditional,
    /// Inside a `@media` block that holds when the query matches (a query
    /// without width features, like `@media screen`, always matches).
    When(MediaQuery),
}

impl MediaScope {
    /// Narrow by a nested `@media` condition: both must hold.
    fn and(self, inner: MediaScope) -> MediaScope {
        match (self, inner) {
            (MediaScope::Never, _) | (_, MediaScope::Never) => MediaScope::Never,
            (MediaScope::Unconditional, s) | (s, MediaScope::Unconditional) => s,
            (MediaScope::When(a), MediaScope::When(b)) => match a.intersect(b) {
                Some(mq) => MediaScope::When(mq),
                None => MediaScope::Never,
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<Rule>,
}

impl Stylesheet {
    pub fn parse(css: &str) -> Stylesheet {
        let mut sheet = Stylesheet::default();
        for (selectors_text, body, media) in split_rules(css) {
            let selectors = selectors_text
                .split(',')
                .map(|s| parse_selector(s.trim()))
                .collect::<Vec<_>>();
            let selectors = selectors.into_iter().flatten().collect::<Vec<_>>();
            if selectors.is_empty() {
                continue;
            }
            let declarations = parse_declarations(&body);
            sheet.rules.push(Rule {
                selectors,
                declarations,
                media,
            });
        }
        sheet
    }
}

/// Parse a `@media` condition such as `screen and (max-width: 400px)`. The
/// condition is a comma-separated list of queries and holds when any of them
/// does; `Never` when none can.
fn parse_media_condition(cond: &str) -> MediaScope {
    // one query per alternative, with single spaces and in lower case, so
    // `screen\nand (max-width: 400px)` splits like it is written on one line
    let flat = cond
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let mut holds: Option<MediaQuery> = None;
    for query in flat.split(',') {
        let Some(mq) = parse_media_query(query.trim()) else {
            continue; // this alternative can never hold (e.g. `print`)
        };
        holds = Some(match holds {
            None => mq,
            Some(sofar) => match sofar.union(mq) {
                Some(union) => union,
                None => return MediaScope::Never, // disjoint alternatives
            },
        });
    }
    holds.map_or(MediaScope::Never, MediaScope::When)
}

/// Parse one query of a media condition: `[not | only]? [type] [and (feature)]*`.
/// None when the query can never hold on a screen: another media type, a
/// negated `screen`, or a feature this engine cannot evaluate.
fn parse_media_query(query: &str) -> Option<MediaQuery> {
    let mut mq = MediaQuery {
        min_width: None,
        max_width: None,
    };
    let mut type_ok = true;
    for term in query.split(" and ") {
        let term = term.trim();
        match term.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            Some(feat) => {
                let (name, val) = feat.split_once(':')?;
                let name = name.trim();
                let v = parse_length(val.trim())?;
                // `em`/`rem` in a feature use the initial font size
                let px = match v.1 {
                    LengthUnit::Em | LengthUnit::Rem => v.0 * 16.0,
                    _ => v.0,
                };
                match name {
                    "max-width" => {
                        mq.max_width = Some(mq.max_width.unwrap_or(f32::INFINITY).min(px))
                    }
                    "min-width" => mq.min_width = Some(mq.min_width.unwrap_or(0.0).max(px)),
                    _ => { /* unknown feature: satisfied */ }
                }
            }
            None => {
                // `not` / `only` qualify the media type, which is `all` when omitted
                let (negated, ty) = match term.strip_prefix("not") {
                    Some(rest) if rest.is_empty() || rest.starts_with(' ') => {
                        (true, rest.trim_start())
                    }
                    _ => (false, term.strip_prefix("only ").unwrap_or(term)),
                };
                // a screen-only browser: only `screen` and `all` apply
                let screen = ty.is_empty() || ty == "all" || ty == "screen";
                type_ok &= screen != negated;
            }
        }
    }
    type_ok.then_some(mq)
}

/// Split top-level `selector { body }` chunks; `@media` blocks recurse with
/// their condition attached; other at-rules are skipped.
fn split_rules(css: &str) -> Vec<(String, String, Option<MediaQuery>)> {
    split_rules_media(css, MediaScope::Unconditional)
}

/// For an `@media` prelude (`@media screen and (max-width: 400px)`), the text
/// after the `media` keyword. None for any other at-rule.
fn media_condition_text(head: &str) -> Option<&str> {
    let rest = head.strip_prefix('@')?.trim_start();
    let lower = rest.to_ascii_lowercase();
    let after = lower.strip_prefix("media")?;
    // `@media` only: a longer at-rule name (`@media-x`) is not a media block
    let is_name_char = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    if after.starts_with(is_name_char) {
        return None;
    }
    // `rest` and `lower` are byte-for-byte the same length
    Some(&rest[rest.len() - after.len()..])
}

fn split_rules_media(css: &str, scope: MediaScope) -> Vec<(String, String, Option<MediaQuery>)> {
    let mut out = Vec::new();
    if scope == MediaScope::Never {
        return out; // e.g. nested under `@media print`: nothing inside can apply
    }
    let text = strip_comments(css);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // read until '{' or ';'
        let mut j = i;
        while j < bytes.len() {
            match bytes[j] {
                b'{' => break,
                b';' => break, // statement at-rule like @import — skip
                _ => j += 1,
            }
        }
        if j >= bytes.len() {
            break;
        }
        let head = text[i..j].trim();
        if bytes[j] == b';' {
            i = j + 1;
            continue;
        }
        // it's a block: check if at-rule (skip) or normal rule
        if head.starts_with('@') {
            if let Some(cond) = media_condition_text(head) {
                // recurse into the media block: an inner `@media` must hold
                // together with the enclosing one
                let (body, end) = balanced_block(&text, j);
                let inner = scope.and(parse_media_condition(cond));
                out.extend(split_rules_media(body, inner));
                i = end;
                continue;
            }
            // other at-rules: skip balanced braces
            let (_, end) = balanced_block(&text, j);
            i = end;
            continue;
        }
        // find matching close brace
        let (body, end) = balanced_block(&text, j);
        let media = match scope {
            MediaScope::When(mq) => Some(mq),
            _ => None,
        };
        out.push((head.to_string(), body.to_string(), media));
        i = end;
    }
    out
}

/// The text between the `{` at `open` and its matching `}`, plus the index
/// just past that `}` (the end of the text when the block is never closed).
fn balanced_block(text: &str, open: usize) -> (&str, usize) {
    let bytes = text.as_bytes();
    let mut depth = 1;
    let mut k = open + 1;
    while k < bytes.len() && depth > 0 {
        match bytes[k] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        k += 1;
    }
    if depth == 0 {
        (&text[open + 1..k - 1], k)
    } else {
        (&text[open + 1..], k)
    }
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start..].find("*/") {
            Some(end) => rest = &rest[start + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Parse one selector like `div a > .btn#main`. Returns None on garbage.
pub fn parse_selector(text: &str) -> Option<Selector> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut compounds = Vec::new();
    let mut combinators = Vec::new();
    let mut pending_combinator: Option<Combinator> = None;
    let mut has_pseudo = false;

    // token walk
    let mut chars = text.char_indices().peekable();
    let mut current = String::new();
    let mut saw_ws = false;
    while let Some((_, c)) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                saw_ws = true;
            }
            '>' => {
                flush_compound(
                    &mut current,
                    &mut compounds,
                    &mut combinators,
                    &mut pending_combinator,
                    saw_ws,
                );
                saw_ws = false;
                pending_combinator = Some(Combinator::Child);
            }
            ':' => {
                has_pseudo = true;
                // consume pseudo name (and ignore)
                while let Some(&(_, n)) = chars.peek() {
                    if n.is_alphanumeric() || n == '-' || n == '(' || n == ')' {
                        chars.next();
                    } else {
                        break;
                    }
                }
                saw_ws = false;
            }
            '[' => {
                // attribute selector: consume till ']' — treated as always-false class-ish
                has_pseudo = true; // unsupported → never match
                while let Some(&(_, n)) = chars.peek() {
                    chars.next();
                    if n == ']' {
                        break;
                    }
                }
                saw_ws = false;
            }
            _ => {
                // flush on whitespace boundary before a new token
                if saw_ws && !current.is_empty() {
                    flush_compound(
                        &mut current,
                        &mut compounds,
                        &mut combinators,
                        &mut pending_combinator,
                        true,
                    );
                }
                saw_ws = false;
                current.push(c);
            }
        }
    }
    if !current.is_empty() || compounds.is_empty() {
        flush_compound(
            &mut current,
            &mut compounds,
            &mut combinators,
            &mut pending_combinator,
            saw_ws,
        );
    }
    if compounds.is_empty() {
        return None;
    }
    if combinators.len() != compounds.len() - 1 {
        return None;
    }
    Some(Selector {
        compounds,
        combinators,
        has_pseudo,
    })
}

#[allow(clippy::too_many_arguments)]
fn flush_compound(
    current: &mut String,
    compounds: &mut Vec<Compound>,
    combinators: &mut Vec<Combinator>,
    pending: &mut Option<Combinator>,
    had_ws: bool,
) {
    if current.is_empty() {
        *pending = if had_ws {
            Some(Combinator::Descendant)
        } else {
            *pending
        };
        return;
    }
    let compound = parse_compound(current);
    current.clear();
    if let Some(c) = pending.take() {
        combinators.push(c);
    } else if !compounds.is_empty() {
        combinators.push(Combinator::Descendant);
    }
    compounds.push(compound);
    let _ = had_ws;
}

fn parse_compound(text: &str) -> Compound {
    let mut compound = Compound {
        tag: None,
        classes: Vec::new(),
        id: None,
    };
    let mut first = true;
    let mut rest = text;
    while !rest.is_empty() {
        let c = rest.chars().next().unwrap();
        match c {
            '*' => {
                rest = &rest[1..];
                first = false;
            }
            '.' => {
                let end = rest[1..]
                    .find(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_')
                    .map(|p| p + 1)
                    .unwrap_or(rest.len());
                compound.classes.push(rest[1..end].to_string());
                rest = &rest[end..];
                first = false;
            }
            '#' => {
                let end = rest[1..]
                    .find(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_')
                    .map(|p| p + 1)
                    .unwrap_or(rest.len());
                compound.id = Some(rest[1..end].to_string());
                rest = &rest[end..];
                first = false;
            }
            _ => {
                if first {
                    let end = rest
                        .find(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_')
                        .unwrap_or(rest.len());
                    compound.tag = Some(rest[..end].to_ascii_lowercase());
                    rest = &rest[end..];
                    first = false;
                } else {
                    // junk char, skip
                    rest = &rest[c.len_utf8()..];
                }
            }
        }
    }
    compound
}

/// Parse `color: red; margin: 0 auto` into declarations.
pub fn parse_declarations(text: &str) -> Vec<Declaration> {
    let mut out = Vec::new();
    for chunk in text.split(';') {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        let Some((name, value)) = chunk.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let mut value = value.trim();
        let mut important = false;
        // `!important` is case-insensitive and allows whitespace after the `!`
        if let Some(bang) = value.rfind('!') {
            if value[bang + 1..].trim().eq_ignore_ascii_case("important") {
                important = true;
                value = value[..bang].trim_end();
            }
        }
        if let Some(v) = parse_value(value) {
            out.push(Declaration {
                name,
                value: v,
                important,
            });
        }
    }
    out
}

/// Parse one declaration value: lengths, colors, numbers, keywords, lists.
pub fn parse_value(text: &str) -> Option<Value> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if lower == "auto" {
        return Some(Value::Auto);
    }
    if lower == "none" {
        return Some(Value::None);
    }
    if let Some(c) = parse_color(text) {
        return Some(Value::Color(c));
    }
    // unitless numbers are Number (line-height multipliers etc.); CSS lengths
    // require units
    if let Some(n) = number(text) {
        return Some(Value::Number(n));
    }
    if let Some(v) = parse_length(text) {
        return Some(Value::Length(v));
    }
    // url(...)
    if lower.starts_with("url(") {
        let inner = text[text.find('(')? + 1..text.rfind(')')?].trim();
        let inner = inner.trim_matches(|c| c == '"' || c == '\'');
        return Some(Value::Url(inner.to_string()));
    }
    Some(Value::Keyword(lower))
}

/// Absolute units and how many CSS px one of them is.
const ABSOLUTE_PX: &[(&str, f32)] = &[
    ("cm", 96.0 / 2.54),
    ("mm", 96.0 / 25.4),
    ("in", 96.0),
    ("pc", 16.0),
    ("pt", 4.0 / 3.0),
    ("q", 96.0 / 101.6),
];

/// A finite number: Rust's float parser also accepts `inf` and `nan`, which
/// are not CSS numbers.
fn number(s: &str) -> Option<f32> {
    s.parse::<f32>().ok().filter(|v| v.is_finite())
}

pub fn parse_length(text: &str) -> Option<Length> {
    let t = text.trim();
    if let Some(pct) = t.strip_suffix('%') {
        return number(pct.trim()).map(|v| Length(v, LengthUnit::Percent));
    }
    // Units are case-insensitive and the longest is matched first: `rem` must
    // be tried before `em`, or `2rem` would fail on a `2r` prefix. Absolute
    // units become px here; `ex` and `ch` count as half an em.
    let lower = t.to_ascii_lowercase();
    let (num, unit): (Option<f32>, LengthUnit) = if let Some(x) = lower.strip_suffix("rem") {
        (number(x), LengthUnit::Rem)
    } else if let Some(x) = lower.strip_suffix("em") {
        (number(x), LengthUnit::Em)
    } else if let Some(x) = lower
        .strip_suffix("ex")
        .or_else(|| lower.strip_suffix("ch"))
    {
        (number(x).map(|v| v * 0.5), LengthUnit::Em)
    } else if let Some(x) = lower.strip_suffix("px") {
        (number(x), LengthUnit::Px)
    } else if let Some(x) = lower.strip_suffix("vh") {
        (number(x), LengthUnit::Vh)
    } else if let Some(x) = lower.strip_suffix("vw") {
        (number(x), LengthUnit::Vw)
    } else if let Some((x, px)) = ABSOLUTE_PX
        .iter()
        .find_map(|(unit, px)| lower.strip_suffix(*unit).map(|x| (x, *px)))
    {
        (number(x).map(|v| v * px), LengthUnit::Px)
    } else if t.ends_with(|c: char| c.is_ascii_digit() || c == '.') {
        (number(t), LengthUnit::Px) // unitless = px (non-zero lengths per spec)
    } else {
        (None, LengthUnit::Px)
    };
    num.map(|v| Length(v, unit))
}

/// Split a declaration value on whitespace that is outside parentheses, so
/// `10px calc(1px + 2px)` is two components and not four.
pub(crate) fn split_components(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if c.is_whitespace() && depth == 0 => {
                if start < i {
                    parts.push(&text[start..i]);
                }
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    if start < text.len() {
        parts.push(&text[start..]);
    }
    parts
}

/// The components of a parsed declaration value, for shorthands: the text of
/// a keyword value (`1px solid red`) is split into one value per component,
/// every other value is a single component. None when a component does not
/// parse (an unterminated `url(`): a shorthand with such a part is invalid
/// as a whole, not a shorter list.
pub(crate) fn components(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Keyword(k) => split_components(k).iter().map(|p| parse_value(p)).collect(),
        other => Some(vec![other.clone()]),
    }
}

/// Expand margin/padding style values into 4 sides. A component that is not
/// a length, `0`, `auto` or `none` makes the whole value invalid (None)
/// instead of being dropped and changing the arity.
pub fn parse_sides(text: &str) -> Option<Sides<Value>> {
    let mut values = Vec::new();
    for part in split_components(text) {
        let v = parse_value(part)?;
        if !matches!(
            v,
            Value::Length(_) | Value::Number(_) | Value::Auto | Value::None
        ) {
            return None;
        }
        values.push(v);
    }
    expand_sides(&values)
}
