//! CSS parser: strip comments, split rules, parse selectors + declarations.
//! Rules nested under `@media` are kept with their condition attached; other
//! at-rules (and their nested-brace blocks, like `@supports`) are skipped.

use crate::values::{
    expand_sides, parse_calc, parse_color, split_top_level, Length, LengthUnit, Sides, Value,
};
use std::cell::OnceCell;
use std::rc::Rc;
use uf_dom::{ancestors, append_child, element_data, is_element, Node, NodeKind, NodeRef};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

/// How an attribute selector compares the attribute's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrOp {
    /// `[attr=v]`
    Equals,
    /// `[attr^=v]`
    Prefix,
    /// `[attr$=v]`
    Suffix,
    /// `[attr*=v]`
    Substring,
    /// `[attr~=v]`: `v` is one of the whitespace-separated words
    Include,
    /// `[attr|=v]`: `v`, or `v` followed by a hyphen
    DashMatch,
}

/// One attribute selector. Names are lower-cased; values keep their case
/// unless the ` i` flag is set.
#[derive(Debug, Clone, PartialEq)]
pub struct AttrSelector {
    pub name: String,
    /// `None` for `[attr]`: the attribute only has to be set.
    pub op: Option<AttrOp>,
    pub value: String,
    pub case_insensitive: bool,
}

impl AttrSelector {
    /// Whether an element with `attributes` (lower-case names) satisfies the selector.
    pub fn matches(&self, attributes: &[(String, String)]) -> bool {
        let Some((_, value)) = attributes.iter().find(|(name, _)| name == &self.name) else {
            return false; // the attribute is not set
        };
        match self.op {
            None => true,
            Some(op) => attr_match(op, value, &self.value, self.case_insensitive),
        }
    }
}

/// One `[attr=v]` comparison. Under `ci`, ASCII letters compare without case;
/// everything else compares exactly, byte for byte.
fn attr_match(op: AttrOp, value: &str, want: &str, ci: bool) -> bool {
    let same = |a: &[u8], b: &[u8]| {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(x, y)| x == y || (ci && x.eq_ignore_ascii_case(y)))
    };
    let (value, want) = (value.as_bytes(), want.as_bytes());
    match op {
        AttrOp::Equals => same(value, want),
        AttrOp::Prefix => value.len() >= want.len() && same(&value[..want.len()], want),
        AttrOp::Suffix => {
            value.len() >= want.len() && same(&value[value.len() - want.len()..], want)
        }
        AttrOp::Substring => {
            want.is_empty() || value.windows(want.len()).any(|part| same(part, want))
        }
        AttrOp::Include => {
            !want.is_empty()
                && value
                    .split(|b| b.is_ascii_whitespace())
                    .any(|word| same(word, want))
        }
        AttrOp::DashMatch => {
            same(value, want)
                || (value.len() > want.len()
                    && same(&value[..want.len()], want)
                    && value[want.len()] == b'-')
        }
    }
}

/// The pseudo-classes this engine evaluates. The others (`:hover`, `:focus`,
/// `:disabled`, …) are not modelled: a selector that uses one never matches.
#[derive(Debug, Clone, PartialEq)]
pub enum PseudoClass {
    Root,
    FirstChild,
    LastChild,
    OnlyChild,
    /// `:nth-child(An+B)`, as `(a, b)`.
    NthChild(i32, i32),
    NthLastChild(i32, i32),
    NthOfType(i32, i32),
    NthLastOfType(i32, i32),
    FirstOfType,
    LastOfType,
    OnlyOfType,
    /// No children apart from whitespace.
    Empty,
    /// `:not(…)`: matches when none of the selectors in the list do.
    Not(Vec<Selector>),
}

/// One compound selector: `div.class#id[href]:not(.x)`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Compound {
    pub tag: Option<String>, // None = wildcard/absent
    pub classes: Vec<String>,
    pub id: Option<String>,
    /// Every attribute selector has to match.
    pub attributes: Vec<AttrSelector>,
    /// Every pseudo-class has to match.
    pub pseudo_classes: Vec<PseudoClass>,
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
        let mut total = Specificity {
            ids: u32::from(self.id.is_some()),
            classes: (self.classes.len() + self.attributes.len()) as u32,
            elements: u32::from(self.tag.is_some()),
        };
        for pseudo in &self.pseudo_classes {
            // a pseudo-class counts like a class, `:not(…)` as its most specific argument
            if let PseudoClass::Not(list) = pseudo {
                if let Some(inner) = list.iter().map(Selector::specificity).max() {
                    total.ids += inner.ids;
                    total.classes += inner.classes;
                    total.elements += inner.elements;
                }
            } else {
                total.classes += 1;
            }
        }
        total
    }

    /// Whether `node` satisfies every simple selector of the compound.
    fn matches_node(&self, node: &NodeRef, target: &SelectorTarget<'_>) -> bool {
        let Some(e) = element_data(node) else {
            return false;
        };
        self.matches_tag(&e.name)
            && self.matches_id(e.attr("id"))
            && self.classes.iter().all(|c| e.has_class(c))
            && self.attributes.iter().all(|a| a.matches(&e.attributes))
            && self.pseudo_classes.iter().all(|p| p.matches(node, target))
    }
}

impl PseudoClass {
    /// Whether deciding the pseudo-class needs the element's siblings, which
    /// the array-based `Selector::matches` entry point does not have.
    fn needs_siblings(&self) -> bool {
        match self {
            PseudoClass::Root | PseudoClass::Empty => false,
            PseudoClass::Not(list) => list.iter().any(Selector::needs_siblings),
            _ => true,
        }
    }

    /// Whether `node` satisfies the pseudo-class.
    fn matches(&self, node: &NodeRef, t: &SelectorTarget<'_>) -> bool {
        match self {
            PseudoClass::Root => parent_node(node).is_none_or(|p| !is_element(&p)),
            PseudoClass::Empty => !has_content(node),
            PseudoClass::Not(list) => {
                let mut budget = MATCH_BUDGET;
                !list
                    .iter()
                    .any(|s| s.matches_at(t, Place::Other(node.clone()), &mut budget))
            }
            PseudoClass::FirstChild => t.position_of(node).index == 1,
            PseudoClass::LastChild => t.position_of(node).later == 0,
            PseudoClass::OnlyChild => {
                let p = t.position_of(node);
                p.index == 1 && p.later == 0
            }
            PseudoClass::NthChild(a, b) => nth_matches(*a, *b, t.position_of(node).index),
            PseudoClass::NthLastChild(a, b) => nth_matches(*a, *b, t.position_of(node).later + 1),
            PseudoClass::NthOfType(a, b) => nth_matches(*a, *b, t.position_of(node).index_of_type),
            PseudoClass::NthLastOfType(a, b) => {
                nth_matches(*a, *b, t.position_of(node).later_of_type + 1)
            }
            PseudoClass::FirstOfType => t.position_of(node).index_of_type == 1,
            PseudoClass::LastOfType => t.position_of(node).later_of_type == 0,
            PseudoClass::OnlyOfType => {
                let p = t.position_of(node);
                p.index_of_type == 1 && p.later_of_type == 0
            }
        }
    }
}

/// Whether `index` (from 1) is `a·n + b` for some integer `n ≥ 0`.
fn nth_matches(a: i32, b: i32, index: usize) -> bool {
    let (a, b, index) = (a as i64, b as i64, index as i64);
    if a == 0 {
        return index == b;
    }
    (index - b).rem_euclid(a) == 0 && (index - b).div_euclid(a) >= 0
}

/// `An + B` as `:nth-child()` takes it: `odd`, `even`, `3`, `n`, `2n+1`,
/// `-n+3`, `2n + 1`. None for anything else.
pub(crate) fn parse_nth(text: &str) -> Option<(i32, i32)> {
    let text = text.trim().to_ascii_lowercase();
    match text.as_str() {
        "odd" => return Some((2, 1)),
        "even" => return Some((2, 0)),
        _ => {}
    }
    // with an `n`, the part after it is signed (`2n+1`); without, it is just a number
    let (a, b, with_n) = match text.split_once('n') {
        Some((a, b)) => (a, b.trim().replace(' ', ""), true),
        None => ("0", text.clone(), false),
    };
    let a = match a.trim() {
        "" | "+" => 1,
        "-" => -1,
        a => a.parse().ok()?,
    };
    if with_n && !b.is_empty() && !b.starts_with(['+', '-']) {
        return None;
    }
    let b = if b.is_empty() { 0 } else { b.parse().ok()? };
    Some((a, b))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Combinator {
    Descendant,
    Child,
    /// `+`: the element right before it.
    NextSibling,
    /// `~`: any element before it under the same parent.
    LaterSibling,
}

/// Full selector: rightmost compound is the subject, chained leftwards.
/// Stored left-to-right with combinators between compounds.
#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    pub compounds: Vec<Compound>,
    pub combinators: Vec<Combinator>, // len = compounds.len() - 1
    /// The selector uses a pseudo-class or pseudo-element this engine cannot
    /// evaluate (`:hover`, `::before`): it never matches. Kept for parse fidelity.
    pub has_pseudo: bool,
}

/// Where an element sits among its siblings: what the structural
/// pseudo-classes test. Indices count from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ElementPosition {
    /// Among the element children of its parent.
    pub index: usize,
    /// Among the siblings that share its tag.
    pub index_of_type: usize,
    /// Element siblings after it.
    pub later: usize,
    /// Siblings of the same tag after it.
    pub later_of_type: usize,
}

impl ElementPosition {
    /// The position of `node` in its parent (a parentless element is an only child).
    pub fn of(node: &NodeRef) -> Self {
        let mut position = ElementPosition {
            index: 1,
            index_of_type: 1,
            later: 0,
            later_of_type: 0,
        };
        let Some(parent) = parent_node(node) else {
            return position;
        };
        let own = node.borrow();
        let own_tag = match &own.kind {
            NodeKind::Element(e) => e.name.as_str(),
            _ => "",
        };
        let siblings = &parent.borrow().children;
        let mut passed = false;
        for sibling in siblings {
            if !is_element(sibling) {
                continue;
            }
            let same_tag =
                matches!(&sibling.borrow().kind, NodeKind::Element(e) if e.name == own_tag);
            if Rc::ptr_eq(sibling, node) {
                passed = true;
            } else if passed {
                position.later += 1;
                position.later_of_type += usize::from(same_tag);
            } else {
                position.index += 1;
                position.index_of_type += usize::from(same_tag);
            }
        }
        position
    }
}

/// The element a selector is matched against, with what a selector may reach
/// from it: its ancestors and, through the tree, its previous siblings. It
/// refers to the DOM nodes themselves, so nothing is copied for a selector
/// that never asks.
pub struct SelectorTarget<'a> {
    /// The element.
    pub node: &'a NodeRef,
    /// Its element ancestors, root first: `uf_dom::ancestors(node)`, reversed.
    pub ancestors: &'a [NodeRef],
    /// The element's position among its siblings, found the first time a
    /// pseudo-class asks for it.
    position: OnceCell<ElementPosition>,
}

impl<'a> SelectorTarget<'a> {
    pub fn new(node: &'a NodeRef, ancestors: &'a [NodeRef]) -> Self {
        SelectorTarget {
            node,
            ancestors,
            position: OnceCell::new(),
        }
    }

    /// Where the element sits among its siblings.
    pub fn position(&self) -> ElementPosition {
        *self.position.get_or_init(|| ElementPosition::of(self.node))
    }

    fn node_at(&self, place: &Place) -> Option<NodeRef> {
        match place {
            Place::Subject => Some(self.node.clone()),
            Place::Other(node) => Some(node.clone()),
        }
    }

    /// The parent of the element at `place`: from the chain for the subject,
    /// from the tree for anything else.
    fn parent(&self, place: &Place) -> Option<Place> {
        if let Place::Subject = place {
            if let Some(parent) = self.ancestors.last() {
                return Some(Place::Other(parent.clone()));
            }
        }
        parent_node(&self.node_at(place)?).map(Place::Other)
    }

    fn position_of(&self, node: &NodeRef) -> ElementPosition {
        if Rc::ptr_eq(node, self.node) {
            self.position()
        } else {
            ElementPosition::of(node)
        }
    }
}

/// An element a compound is matched against: the subject, or one reached from
/// it through a combinator.
enum Place {
    Subject,
    Other(NodeRef),
}

/// Backtracking through a selector is bounded: a selector crafted to make a
/// deep tree expensive then stops early, and fails to match.
const MATCH_BUDGET: u32 = 4096;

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

    /// Match against `target`: the element, with its ancestors and the tree
    /// around it.
    pub fn matches_target(&self, target: &SelectorTarget<'_>) -> bool {
        let mut budget = MATCH_BUDGET;
        self.matches_at(target, Place::Subject, &mut budget)
    }

    /// `matches_target` for one element: its ancestor chain is walked here.
    pub fn matches_node(&self, node: &NodeRef) -> bool {
        let mut chain: Vec<NodeRef> = ancestors(node).collect();
        chain.reverse();
        self.matches_target(&SelectorTarget::new(node, &chain))
    }

    /// Whether deciding a match needs the element's siblings: `+`, `~`, or a
    /// structural pseudo-class.
    pub fn needs_siblings(&self) -> bool {
        self.combinators
            .iter()
            .any(|c| matches!(c, Combinator::NextSibling | Combinator::LaterSibling))
            || self
                .compounds
                .iter()
                .any(|c| c.pseudo_classes.iter().any(PseudoClass::needs_siblings))
    }

    /// Match an element given as plain data: its tag, id and classes, and its
    /// ancestors as parallel arrays (root first, the element excluded).
    ///
    /// The data carries no attributes and no siblings: an attribute selector
    /// never matches here, and neither does a selector that `needs_siblings`.
    pub fn matches(
        &self,
        node_tag: &str,
        node_id: Option<&str>,
        node_classes: &[String],
        chain_tags: &[&str],
        chain_ids: &[Option<&str>],
        chain_classes: &[Vec<String>],
    ) -> bool {
        if self.needs_siblings() {
            return false;
        }
        // a throw-away tree with the same tags, ids and classes stands in for the element
        let synthetic = |tag: &str, id: Option<&str>, classes: &[String]| {
            let node = Node::element(tag);
            if let NodeKind::Element(e) = &mut node.borrow_mut().kind {
                if let Some(id) = id {
                    e.set_attr("id", id);
                }
                if !classes.is_empty() {
                    e.set_attr("class", &classes.join(" "));
                }
            }
            node
        };
        let mut chain: Vec<NodeRef> = Vec::new();
        for ((tag, id), classes) in chain_tags.iter().zip(chain_ids).zip(chain_classes) {
            let element = synthetic(tag, *id, classes);
            if let Some(parent) = chain.last() {
                append_child(parent, element.clone());
            }
            chain.push(element);
        }
        let node = synthetic(node_tag, node_id, node_classes);
        if let Some(parent) = chain.last() {
            append_child(parent, node.clone());
        }
        self.matches_target(&SelectorTarget::new(&node, &chain))
    }

    /// Whether the element at `place` matches this whole selector.
    fn matches_at(&self, target: &SelectorTarget<'_>, place: Place, budget: &mut u32) -> bool {
        if self.has_pseudo || self.compounds.is_empty() {
            return false;
        }
        self.matches_from(self.compounds.len() - 1, target, place, budget)
    }

    /// Whether the element at `place` matches `compounds[i..]`, with the
    /// combinators between them leading on from it. Right to left, and when a
    /// further compound does not match, back to the next candidate.
    fn matches_from(
        &self,
        i: usize,
        t: &SelectorTarget<'_>,
        place: Place,
        budget: &mut u32,
    ) -> bool {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        let Some(node) = t.node_at(&place) else {
            return false;
        };
        if !self.compounds[i].matches_node(&node, t) {
            return false;
        }
        if i == 0 {
            return true;
        }
        let step = |budget: &mut u32, place: Place| self.matches_from(i - 1, t, place, budget);
        match self.combinators[i - 1] {
            Combinator::Child => t.parent(&place).is_some_and(|p| step(budget, p)),
            Combinator::Descendant => {
                let mut ancestor = t.parent(&place);
                while let Some(p) = ancestor {
                    // found before `p` is moved into the step
                    let above = t.parent(&p);
                    if step(budget, p) {
                        return true;
                    }
                    ancestor = above;
                }
                false
            }
            Combinator::NextSibling => previous_element_sibling(&node)
                .is_some_and(|sibling| step(budget, Place::Other(sibling))),
            Combinator::LaterSibling => previous_element_siblings(&node)
                .into_iter()
                .any(|sibling| step(budget, Place::Other(sibling))),
        }
    }
}

/// The parent of `node`, if it still has one.
fn parent_node(node: &NodeRef) -> Option<NodeRef> {
    node.borrow().parent.as_ref().and_then(|w| w.upgrade())
}

/// The element right before `node` under the same parent.
fn previous_element_sibling(node: &NodeRef) -> Option<NodeRef> {
    let parent = parent_node(node)?;
    let siblings = &parent.borrow().children;
    let index = siblings.iter().rposition(|c| Rc::ptr_eq(c, node))?;
    siblings[..index]
        .iter()
        .rev()
        .find(|c| is_element(c))
        .cloned()
}

/// The elements before `node` under the same parent, nearest first.
fn previous_element_siblings(node: &NodeRef) -> Vec<NodeRef> {
    let Some(parent) = parent_node(node) else {
        return Vec::new();
    };
    let siblings = &parent.borrow().children;
    let Some(index) = siblings.iter().rposition(|c| Rc::ptr_eq(c, node)) else {
        return Vec::new();
    };
    siblings[..index]
        .iter()
        .rev()
        .filter(|c| is_element(c))
        .cloned()
        .collect()
}

/// Whether an element has content: an element child, or text that is not all
/// whitespace (what `:empty` tests).
fn has_content(node: &NodeRef) -> bool {
    let children = &node.borrow().children;
    children.iter().any(|c| match &c.borrow().kind {
        NodeKind::Element(_) => true,
        NodeKind::Text(text) => !text.trim().is_empty(),
        _ => false,
    })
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

/// A web font a stylesheet declares: `@font-face { font-family: "X";
/// src: url(f.woff2) }`. The `font-weight` and `font-style` descriptors are
/// left to the font file itself.
#[derive(Debug, Clone, PartialEq)]
pub struct FontFace {
    /// The family name, as the page writes it in `font-family`.
    pub family: String,
    /// The `src` URL, as written (resolved against the sheet's URL).
    pub src: String,
}

impl FontFace {
    /// Read the two descriptors an inline font needs; anything without both
    /// is nothing.
    fn parse(body: &str) -> Option<FontFace> {
        let mut family = None;
        let mut src = None;
        for decl in parse_declarations(body) {
            match (&decl.name[..], &decl.value) {
                ("font-family", Value::Keyword(k)) => family = Some(unquote(k.trim())),
                ("src", Value::Url(u)) => src = Some(u.clone()),
                _ => {}
            }
        }
        let (family, src) = (family?, src?);
        (family.len() < 128 && src.len() < 4096).then_some(FontFace { family, src })
    }
}

/// Drop one layer of matching quotes.
pub(crate) fn unquote(s: &str) -> String {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(s)
        .to_string()
}

#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<Rule>,
    /// The web fonts the sheet declares, in order.
    pub font_faces: Vec<FontFace>,
}

impl Stylesheet {
    pub fn parse(css: &str) -> Stylesheet {
        let mut sheet = Stylesheet::default();
        for (selectors_text, body, media) in split_rules(css) {
            // `@font-face`: a web font a page may name in `font-family`
            if selectors_text
                .trim_start()
                .get(..10)
                .is_some_and(|head| head.eq_ignore_ascii_case("@font-face"))
            {
                if let Some(face) = FontFace::parse(&body) {
                    sheet.font_faces.push(face);
                }
                continue;
            }
            let selectors = split_top_level(&selectors_text, ',')
                .into_iter()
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
            if head
                .get(..10)
                .is_some_and(|h| h.eq_ignore_ascii_case("@font-face"))
            {
                // a web font: kept, under the enclosing `@media`'s scope (a
                // font behind a `@media` that does not hold is not loaded)
                let (body, end) = balanced_block(&text, j);
                let media = match scope {
                    MediaScope::When(mq) => Some(mq),
                    _ => None,
                };
                out.push((head.to_string(), body.to_string(), media));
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

/// Parse one selector like `div a > .btn#main + span:first-child`. None on garbage.
pub fn parse_selector(text: &str) -> Option<Selector> {
    parse_selector_at_depth(text, 0)
}

/// `:not(…)` nests selectors inside selectors; the bound keeps garbage from
/// recursing without end.
const MAX_SELECTOR_NESTING: u32 = 16;

fn parse_selector_at_depth(text: &str, depth: u32) -> Option<Selector> {
    if depth > MAX_SELECTOR_NESTING {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut parser = SelectorParser {
        chars: &chars,
        pos: 0,
        depth,
    };
    parser.complex()
}

/// The first character of an identifier (a tag, class, id or attribute name).
fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '-' || !c.is_ascii()
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii()
}

struct SelectorParser<'a> {
    chars: &'a [char],
    pos: usize,
    depth: u32,
}

impl SelectorParser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn ident(&mut self) -> Option<String> {
        if !matches!(self.peek(), Some(c) if is_ident_start(c)) {
            return None;
        }
        let start = self.pos;
        while matches!(self.peek(), Some(c) if is_ident_char(c)) {
            self.pos += 1;
        }
        Some(self.chars[start..self.pos].iter().collect())
    }

    /// A quoted string; a backslash escapes the character after it.
    fn quoted(&mut self) -> Option<String> {
        let quote = self.next()?;
        let mut out = String::new();
        loop {
            match self.next()? {
                c if c == quote => return Some(out),
                '\\' => out.push(self.next()?),
                c => out.push(c),
            }
        }
    }

    /// The text between a `(` and the `)` that closes it.
    fn paren_args(&mut self) -> Option<String> {
        if !self.eat('(') {
            return None;
        }
        let mut depth = 1usize;
        let mut out = String::new();
        loop {
            let c = self.next()?;
            match c {
                '(' => {
                    depth += 1;
                    out.push(c);
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(out);
                    }
                    out.push(c);
                }
                quote @ ('"' | '\'') => {
                    out.push(quote);
                    loop {
                        let c = self.next()?;
                        out.push(c);
                        if c == '\\' {
                            out.push(self.next()?);
                        } else if c == quote {
                            break;
                        }
                    }
                }
                c => out.push(c),
            }
        }
    }

    /// A complex selector: compounds joined by combinators, read left to right.
    fn complex(&mut self) -> Option<Selector> {
        let mut compounds: Vec<Compound> = Vec::new();
        let mut combinators: Vec<Combinator> = Vec::new();
        // the compound being read, and the combinator in front of it
        let mut cur: Option<Compound> = None;
        let mut pending: Option<Combinator> = None;
        // whitespace seen since the compound in progress began: a descendant combinator
        let mut spaced = false;
        let mut has_pseudo = false;
        while let Some(c) = self.peek() {
            match c {
                c if c.is_whitespace() => {
                    spaced = cur.is_some();
                    self.pos += 1;
                }
                '>' | '+' | '~' => {
                    cur.as_ref()?; // nothing to its left: a leading or doubled combinator
                    flush_compound(
                        &mut cur,
                        &mut compounds,
                        &mut combinators,
                        pending.take().unwrap_or(Combinator::Descendant),
                    );
                    pending = Some(match c {
                        '>' => Combinator::Child,
                        '+' => Combinator::NextSibling,
                        _ => Combinator::LaterSibling,
                    });
                    self.pos += 1;
                    spaced = false;
                }
                _ => {
                    // whitespace ends the compound in progress. After an
                    // explicit combinator nothing is in progress, so the
                    // combinator in front of the next one is left alone until
                    // that one is complete.
                    if cur.is_some() && spaced {
                        flush_compound(
                            &mut cur,
                            &mut compounds,
                            &mut combinators,
                            pending.take().unwrap_or(Combinator::Descendant),
                        );
                    }
                    spaced = false;
                    let compound = cur.get_or_insert_with(Compound::default);
                    match c {
                        '*' => self.pos += 1,
                        '.' => {
                            self.pos += 1;
                            compound.classes.push(self.ident()?);
                        }
                        '#' => {
                            self.pos += 1;
                            compound.id = Some(self.ident()?);
                        }
                        '[' => compound.attributes.push(self.attribute()?),
                        ':' => match self.pseudo_class()? {
                            Some(pseudo) => compound.pseudo_classes.push(pseudo),
                            None => has_pseudo = true,
                        },
                        _ => compound.tag = Some(self.ident()?.to_ascii_lowercase()),
                    }
                }
            }
        }
        // a combinator with nothing to its right left no compound in progress
        cur.as_ref()?;
        flush_compound(
            &mut cur,
            &mut compounds,
            &mut combinators,
            pending.take().unwrap_or(Combinator::Descendant),
        );
        Some(Selector {
            compounds,
            combinators,
            has_pseudo,
        })
    }

    /// The attribute selector at `self.pos` (its `[`).
    fn attribute(&mut self) -> Option<AttrSelector> {
        self.pos += 1; // '['
        self.skip_ws();
        let name = self.ident()?.to_ascii_lowercase();
        self.skip_ws();
        if self.eat(']') {
            return Some(AttrSelector {
                name,
                op: None,
                value: String::new(),
                case_insensitive: false,
            });
        }
        let op = match self.next()? {
            '=' => AttrOp::Equals,
            '~' if self.eat('=') => AttrOp::Include,
            '^' if self.eat('=') => AttrOp::Prefix,
            '$' if self.eat('=') => AttrOp::Suffix,
            '*' if self.eat('=') => AttrOp::Substring,
            '|' if self.eat('=') => AttrOp::DashMatch,
            _ => return None,
        };
        self.skip_ws();
        let value = match self.peek() {
            Some('"' | '\'') => self.quoted()?,
            _ => {
                let start = self.pos;
                while matches!(self.peek(), Some(c) if !c.is_whitespace() && c != ']') {
                    self.pos += 1;
                }
                if self.pos == start {
                    return None; // an empty value
                }
                self.chars[start..self.pos].iter().collect()
            }
        };
        self.skip_ws();
        // the ` i` flag compares the value without case, ` s` with it
        let case_insensitive = if self.flag() {
            let flag = self.next();
            self.skip_ws();
            matches!(flag, Some('i' | 'I'))
        } else {
            false
        };
        self.eat(']').then_some(AttrSelector {
            name,
            op: Some(op),
            value,
            case_insensitive,
        })
    }

    /// Whether a case flag (`i` or `s`, on its own) is next.
    fn flag(&self) -> bool {
        matches!(self.peek(), Some('i' | 'I' | 's' | 'S'))
            && !matches!(self.peek_at(1), Some(c) if is_ident_char(c))
    }

    /// The pseudo-class at `self.pos` (its `:`): None when this engine cannot
    /// evaluate it, and `None` altogether when the selector is invalid.
    fn pseudo_class(&mut self) -> Option<Option<PseudoClass>> {
        use PseudoClass::*;
        self.pos += 1; // ':'
        if self.eat(':') {
            // a pseudo-element (`::before`): skipped here, never matched
            self.ident()?;
            if self.peek() == Some('(') {
                self.paren_args()?;
            }
            return Some(None);
        }
        let name = self.ident()?.to_ascii_lowercase();
        let args = if self.peek() == Some('(') {
            Some(self.paren_args()?)
        } else {
            None
        };
        let pseudo = match (name.as_str(), args) {
            ("root", None) => Some(Root),
            ("first-child", None) => Some(FirstChild),
            ("last-child", None) => Some(LastChild),
            ("only-child", None) => Some(OnlyChild),
            ("first-of-type", None) => Some(FirstOfType),
            ("last-of-type", None) => Some(LastOfType),
            ("only-of-type", None) => Some(OnlyOfType),
            ("empty", None) => Some(Empty),
            ("nth-child", Some(a)) => {
                let nth = parse_nth(&a)?;
                Some(NthChild(nth.0, nth.1))
            }
            ("nth-last-child", Some(a)) => {
                let nth = parse_nth(&a)?;
                Some(NthLastChild(nth.0, nth.1))
            }
            ("nth-of-type", Some(a)) => {
                let nth = parse_nth(&a)?;
                Some(NthOfType(nth.0, nth.1))
            }
            ("nth-last-of-type", Some(a)) => {
                let nth = parse_nth(&a)?;
                Some(NthLastOfType(nth.0, nth.1))
            }
            ("not", Some(list)) => {
                let mut selectors = Vec::new();
                for part in split_top_level(&list, ',') {
                    let part = part.trim();
                    if part.is_empty() {
                        return None;
                    }
                    selectors.push(parse_selector_at_depth(part, self.depth + 1)?);
                }
                Some(Not(selectors))
            }
            // anything else (`:hover`, `:focus`, `:disabled`, …) is never matched
            _ => None,
        };
        Some(pseudo)
    }
}

/// End the compound in progress: it joins `compounds`, behind `combinator`
/// unless it is the first.
fn flush_compound(
    cur: &mut Option<Compound>,
    compounds: &mut Vec<Compound>,
    combinators: &mut Vec<Combinator>,
    combinator: Combinator,
) {
    if let Some(compound) = cur.take() {
        if !compounds.is_empty() {
            combinators.push(combinator);
        }
        compounds.push(compound);
    }
}

/// Parse `color: red; margin: 0 auto` into declarations.
pub fn parse_declarations(text: &str) -> Vec<Declaration> {
    let mut out = Vec::new();
    // (a `;` inside `url(data:…;base64,…)` does not separate)
    for chunk in split_top_level(text, ';') {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        let Some((name, value)) = chunk.split_once(':') else {
            continue;
        };
        let raw_name = name.trim();
        let mut value = value.trim();
        let mut important = false;
        // `!important` is case-insensitive and allows whitespace after the `!`
        if let Some(bang) = value.rfind('!') {
            if value[bang + 1..].trim().eq_ignore_ascii_case("important") {
                important = true;
                value = value[..bang].trim_end();
            }
        }
        // a custom property keeps its name's case and its value verbatim
        if raw_name.len() > 2 && raw_name.starts_with("--") {
            out.push(Declaration {
                name: raw_name.to_string(),
                value: Value::Raw(value.to_string()),
                important,
            });
            continue;
        }
        let name = raw_name.to_ascii_lowercase();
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
    // a value that calls `var()` waits for the element's custom properties
    if contains_var(text) {
        return Some(Value::Raw(text.to_string()));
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
    // `calc(…)` as a sum of terms; one that does not parse is no value at all
    if lower.starts_with("calc(") && text.ends_with(')') {
        if let Some(sum) = parse_calc(&text[5..text.len() - 1]) {
            return Some(Value::Calc(sum));
        }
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

/// Whether a value text calls `var()`: the characters `var(` where an
/// identifier could not continue, so not inside a longer name.
fn contains_var(text: &str) -> bool {
    let ident_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || !b.is_ascii();
    text.match_indices("var(")
        .any(|(i, _)| i == 0 || !ident_byte(text.as_bytes()[i - 1]))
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
pub(crate) fn number(s: &str) -> Option<f32> {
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
/// that `10px calc(1px + 2px)` is two components and not four.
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
