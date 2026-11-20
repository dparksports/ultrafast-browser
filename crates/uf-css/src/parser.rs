//! CSS parser: strip comments, split rules, parse selectors + declarations,
//! skip at-rules (including nested-brace blocks like @media).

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

/// Outcome of parsing an  condition: Never = block is skipped,
/// Conditional(mq) = rules apply when mq matches the viewport.
enum MediaParse {
    Never,
    Conditional(Option<MediaQuery>),
}

/// Parse `screen and (max-width: 400px)` style conditions.
fn parse_media_condition(head: &str) -> MediaParse {
    let cond = head
        .trim_start_matches("@media")
        .trim()
        .to_ascii_lowercase();
    let mut mq = MediaQuery {
        min_width: None,
        max_width: None,
    };
    let mut saw_print = false;
    for term in cond.split(" and ") {
        let term = term.trim();
        let inner = term
            .strip_prefix('(')
            .and_then(|t| t.strip_suffix(')'))
            .map(|t| t.trim());
        match inner {
            Some(feat) => {
                let Some((name, val)) = feat.split_once(':') else {
                    return MediaParse::Never;
                };
                let name = name.trim().to_ascii_lowercase();
                let Some(v) = crate::parser::parse_length(val.trim()) else {
                    return MediaParse::Never;
                };
                let px = v.0;
                match name.as_str() {
                    "max-width" => {
                        mq.max_width = Some(mq.max_width.unwrap_or(f32::INFINITY).min(px))
                    }
                    "min-width" => mq.min_width = Some(mq.min_width.unwrap_or(0.0).max(px)),
                    _ => { /* unknown feature: satisfied */ }
                }
            }
            None => {
                if term == "print" {
                    saw_print = true;
                } else if term == "screen" || term == "all" {
                }
            }
        }
    }
    if saw_print {
        MediaParse::Never
    } else {
        MediaParse::Conditional(Some(mq))
    }
}

/// Split top-level `selector { body }` chunks; `@media` blocks recurse with
/// their condition attached; other at-rules are skipped.
fn split_rules(css: &str) -> Vec<(String, String, Option<MediaQuery>)> {
    split_rules_media(css, None)
}

fn split_rules_media(
    css: &str,
    media: Option<MediaQuery>,
) -> Vec<(String, String, Option<MediaQuery>)> {
    let text = strip_comments(css);
    let mut out = Vec::new();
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
            if head
                .trim_start_matches('@')
                .trim()
                .to_ascii_lowercase()
                .starts_with("media")
            {
                // recurse into the media block with its condition attached
                let mut depth = 1;
                let mut k = j + 1;
                while k < bytes.len() && depth > 0 {
                    match bytes[k] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    k += 1;
                }
                let body_end = if depth == 0 { k - 1 } else { k };
                let cond_head = if head.len() > 6 { &head[6..] } else { "" };
                match parse_media_condition(&format!("@media{cond_head}")) {
                    MediaParse::Never => {
                        // e.g. @media print — skip the block entirely
                        i = k;
                        continue;
                    }
                    MediaParse::Conditional(mq) => {
                        for (sel, body, inner_media) in
                            split_rules_media(&text[j + 1..body_end], mq)
                        {
                            // inner media (nested @media) wins if present
                            out.push((sel, body, inner_media.or(mq)));
                        }
                    }
                }
                i = k;
                continue;
            }
            // other at-rules: skip balanced braces
            let mut depth = 1;
            let mut k = j + 1;
            while k < bytes.len() && depth > 0 {
                match bytes[k] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                k += 1;
            }
            i = k;
            continue;
        }
        // find matching close brace
        let mut depth = 1;
        let mut k = j + 1;
        while k < bytes.len() && depth > 0 {
            match bytes[k] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            k += 1;
        }
        let body_end = if depth == 0 { k - 1 } else { k };
        out.push((head.to_string(), text[j + 1..body_end].to_string(), media));
        i = k;
    }
    out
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
        if let Some(stripped) = value.strip_suffix("!important") {
            important = true;
            value = stripped.trim_end();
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
    // unitless numbers are Number (line-height multipliers etc.);
    // CSS lengths require units
    if let Ok(n) = text.parse::<f32>() {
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

pub fn parse_length(text: &str) -> Option<Length> {
    let t = text.trim();
    if let Some(pct) = t.strip_suffix('%') {
        return pct
            .trim()
            .parse::<f32>()
            .ok()
            .map(|v| Length(v, LengthUnit::Percent));
    }
    let (num, unit): (Option<f32>, LengthUnit) = if let Some(x) = t.strip_suffix("px") {
        (x.parse().ok(), LengthUnit::Px)
    } else if let Some(x) = t.strip_suffix("em") {
        (x.parse().ok(), LengthUnit::Em)
    } else if let Some(x) = t.strip_suffix("rem") {
        (x.parse().ok(), LengthUnit::Rem)
    } else if let Some(x) = t.strip_suffix("vh") {
        (x.parse().ok(), LengthUnit::Vh)
    } else if let Some(x) = t.strip_suffix("vw") {
        (x.parse().ok(), LengthUnit::Vw)
    } else if let Some(x) = t.strip_suffix("pt") {
        (x.parse::<f32>().ok().map(|v| v * 4.0 / 3.0), LengthUnit::Px)
    } else if t.ends_with(|c: char| c.is_ascii_digit() || c == '.') {
        (t.parse().ok(), LengthUnit::Px) // unitless = px (non-zero lengths per spec)
    } else {
        (None, LengthUnit::Px)
    };
    num.map(|v| Length(v, unit))
}

/// Expand margin/padding style values into 4 sides.
pub fn parse_sides(text: &str) -> Option<Sides<Value>> {
    let values: Vec<Value> = text.split_whitespace().filter_map(parse_value).collect();
    expand_sides(&values)
}
