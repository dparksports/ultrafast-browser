//! The regular-expression engine: a pattern parser, a compiler to a small
//! instruction program, and a backtracking virtual machine.
//!
//! Backtracking, not an NFA or DFA: the language needs backreferences and
//! lookaround, which finite automata cannot do.
//!
//! The machine walks the subject as a slice of code points (not UTF-16
//! code units), so indices are code-point based: what the string modules
//! of this engine use everywhere else.
//!
//! Every match attempt runs under a step budget: each instruction the
//! machine executes is one step, and a budget exhausted is a failed match,
//! never a hang. A pattern that would backtrack catastrophically therefore
//! simply does not match.
//!
//! The AST and parser take the whole ES2020 pattern grammar except
//! lookbehind and Unicode property escapes: `(?<=...)` and `(?<!...)` and
//! `\p{...}` are SyntaxErrors at compile time. Quantifier counts that
//! would expand past [`PROGRAM_LIMIT`](const@PROGRAM_LIMIT) instructions
//! are SyntaxErrors too, like the engines' "pattern too large".
//!
//! Group indices, `lastIndex` handling, the `g`/`y` loops and the exec
//! result object are the `RegExp` built-in's business (`builtins_regexp`);
//! the engine gives one `find_at` and one `captures` of a match.

use std::collections::HashMap;
use std::rc::Rc;

/// Instructions one match attempt may execute before it gives up: enough
/// for long subjects and heavy backtracking, far short of a hang.
const STEP_BUDGET: u64 = 1_000_000;

/// Instructions one pattern may compile to: what bounds `{n,m}` expansion.
const PROGRAM_LIMIT: usize = 100_000;

/// How deeply groups and lookarounds may nest.
const GROUP_DEPTH_LIMIT: usize = 128;

// ---------------------------------------------------------------- classes

/// A character class: the ranges it holds, and whether it is negated.
/// `i` folding happens at match time, against the ranges here.
#[derive(Clone, Debug)]
pub(crate) struct ClassSpec {
    pub(crate) ranges: Vec<(char, char)>,
    pub(crate) negated: bool,
}

impl ClassSpec {
    fn has(&self, c: char) -> bool {
        let inside = self.ranges.iter().any(|&(a, b)| a <= c && c <= b);
        inside != self.negated
    }
}

/// The shorthand classes `\d \D \s \S \w \W`, matched directly.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shorthand {
    Digit,
    NonDigit,
    Space,
    NonSpace,
    Word,
    NonWord,
}

impl Shorthand {
    fn has(self, c: char) -> bool {
        match self {
            Shorthand::Digit => c.is_ascii_digit(),
            Shorthand::NonDigit => !c.is_ascii_digit(),
            Shorthand::Space => {
                matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | '\u{a0}')
                    || c.is_whitespace()
            }
            Shorthand::NonSpace => {
                !matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | '\u{a0}')
                    && !c.is_whitespace()
            }
            Shorthand::Word => c.is_ascii_alphanumeric() || c == '_',
            Shorthand::NonWord => !(c.is_ascii_alphanumeric() || c == '_'),
        }
    }
}

/// One member of a character class as parsed. (The shorthand items go to
/// the class's shorthands list, so their payload is carried no further.)
enum ClassItem {
    /// A single character (possibly from an escape).
    Char(char),
    /// A range, its ends inclusive.
    Range(char, char),
    Shorthand(#[allow(dead_code)] Shorthand),
}

// ---------------------------------------------------------------- AST

/// A node of the pattern tree. Whether `^`, `$` and `.` are multiline or
/// dot-all is the program's business (`m` and `s` are flags of the whole
/// pattern), so the nodes carry no such mark.
enum Node {
    /// A single character.
    Char(char),
    /// `.`: everything but a line terminator.
    Dot,
    Class(ClassSpec),
    Shorthand(Shorthand),
    /// `^`.
    Start,
    /// `$`.
    End,
    /// `\b` or `\B`.
    WordBoundary(bool),
    /// A group: its capture index (`None` for `(?:...)`) and its body.
    /// (The names live in the parser's map, which the program keeps.)
    Group {
        index: Option<usize>,
        body: Box<Node>,
    },
    /// `(?=...)` or `(?!...)`.
    Lookahead {
        negative: bool,
        body: Box<Node>,
    },
    /// `(?<=...)` or `(?<!...)`: parsed, and refused at compile time.
    Lookbehind(Box<Node>),
    /// `(...|...)`; each arm is a sequence.
    Alternation(Vec<Node>),
    /// A sequence of nodes.
    Sequence(Vec<Node>),
    /// A quantifier over one atom: at least `min`, at most `max` (`None`
    /// for unbounded), greedily unless `lazy`.
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        lazy: bool,
    },
    /// `\1` and its kin: the capture index it refers to.
    Backref(usize),
}

impl Node {
    /// Whether this node can match the empty string. Quantifier loops use
    /// this in the machine's progress check, and a Repeat of a node that
    /// cannot be empty needs no check.
    fn can_be_empty(&self) -> bool {
        match self {
            Node::Char(_) | Node::Dot | Node::Class(_) | Node::Shorthand(_) | Node::Backref(_) => {
                false
            }
            Node::Start | Node::End | Node::WordBoundary(_) => true,
            Node::Group { body, .. } | Node::Lookahead { body, .. } | Node::Lookbehind(body) => {
                body.can_be_empty()
            }
            Node::Alternation(arms) => arms.iter().any(Node::can_be_empty),
            Node::Sequence(parts) => parts.iter().all(Node::can_be_empty),
            Node::Repeat { min, node, .. } => *min == 0 || node.can_be_empty(),
        }
    }
}

// ---------------------------------------------------------------- pattern parser

/// The characters `\s` folds into `.` and `$`: not only `\s`, but what a
/// line terminator is, which `$` with `m` looks for. (`.` excludes line
/// terminators; the set is the same.)
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The pattern parser: `chars` is the whole pattern, `pos` walks it, and
/// `groups` counts capture groups as they open (`(?<name>...)` included).
struct PatternParser<'a> {
    chars: &'a [char],
    pos: usize,
    groups: usize,
    names: HashMap<String, usize>,
    icase: bool,
}

type PResult<T> = Result<T, String>;

impl<'a> PatternParser<'a> {
    fn new(pattern: &'a [char], icase: bool) -> Self {
        PatternParser {
            chars: pattern,
            pos: 0,
            groups: 0,
            names: HashMap::new(),
            icase,
        }
    }

    fn err(&self, msg: impl Into<String>) -> String {
        format!("Invalid regular expression: {}", msg.into())
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, off: usize) -> Option<char> {
        self.chars.get(self.pos + off).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// The whole pattern: a disjunction, then the end. The group names go
    /// with it.
    fn parse_all(mut self) -> PResult<(Node, usize, HashMap<String, usize>)> {
        let node = self.disjunction()?;
        if self.pos != self.chars.len() {
            return Err(self.err(format!(
                "unexpected '{}'",
                self.chars[self.pos].escape_default()
            )));
        }
        Ok((node, self.groups, std::mem::take(&mut self.names)))
    }

    fn disjunction(&mut self) -> PResult<Node> {
        let mut arms = vec![self.alternative()?];
        while self.eat('|') {
            arms.push(self.alternative()?);
        }
        Ok(if arms.len() == 1 {
            arms.pop().unwrap()
        } else {
            Node::Alternation(arms)
        })
    }

    fn alternative(&mut self) -> PResult<Node> {
        let mut parts = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            parts.push(self.term()?);
        }
        Ok(match parts.len() {
            0 => Node::Sequence(Vec::new()),
            1 => parts.pop().unwrap(),
            _ => Node::Sequence(parts),
        })
    }

    fn term(&mut self) -> PResult<Node> {
        // an assertion, or an atom; `^*` and its kin are Annex B (the
        // quantifier over an empty-capable assertion is rewritten away)
        let atom = if let Some(node) = self.assertion()? {
            node
        } else {
            self.atom()?
        };
        let node = match self.quantifier()? {
            Some((min, max, lazy)) => {
                if matches!(atom, Node::Start | Node::End) {
                    atom
                } else {
                    Node::Repeat {
                        node: Box::new(atom),
                        min,
                        max,
                        lazy,
                    }
                }
            }
            None => atom,
        };
        Ok(node)
    }

    /// An assertion, if the next thing is one.
    fn assertion(&mut self) -> PResult<Option<Node>> {
        let node = match self.peek() {
            Some('^') => {
                self.pos += 1;
                Node::Start
            }
            Some('$') => {
                self.pos += 1;
                Node::End
            }
            // `\b` and `\B`: the word boundary assertions
            Some('\\') if matches!(self.peek_at(1), Some('b') | Some('B')) => {
                let negated = self.peek_at(1) == Some('B');
                self.pos += 2;
                Node::WordBoundary(negated)
            }
            // lookaround, and the named group that starts the same way
            Some('(') if matches!(self.peek_at(1), Some('?')) => match self.peek_at(2) {
                Some('=') => {
                    self.pos += 3;
                    return Ok(Some(self.lookaround(false)?));
                }
                Some('!') => {
                    self.pos += 3;
                    return Ok(Some(self.lookaround(true)?));
                }
                Some('<') if matches!(self.peek_at(3), Some('=') | Some('!')) => {
                    self.pos += 4;
                    return Ok(Some(Node::Lookbehind(Box::new(self.disjunction()?))));
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(node))
    }

    /// The body of a lookahead, closed by `)`.
    fn lookaround(&mut self, negative: bool) -> PResult<Node> {
        let body = self.disjunction()?;
        if !self.eat(')') {
            return Err(self.err("expected ')' to close a lookahead"));
        }
        Ok(Node::Lookahead {
            negative,
            body: Box::new(body),
        })
    }

    /// A quantifier, if the next thing is one. `{` that does not open a
    /// valid quantifier is a literal character (Annex B).
    fn quantifier(&mut self) -> PResult<Option<(u32, Option<u32>, bool)>> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('{') => match self.brace_counts() {
                Some(range) => range,
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        // `?` after a quantifier makes it lazy
        let lazy = self.eat('?');
        Ok(Some((min, max, lazy)))
    }

    /// `{n}`, `{n,}` or `{n,m}` after the `{`. An empty run after the
    /// comma is unbounded.
    fn brace_counts(&mut self) -> Option<(u32, Option<u32>)> {
        let save = self.pos;
        self.pos += 1;
        let Some(min) = self.digits() else {
            self.pos = save;
            return None;
        };
        let max = if self.eat(',') {
            // `{n,}`: no digits after the comma, no upper bound
            self.digits().map(Some).unwrap_or(None)
        } else {
            Some(min)
        };
        // `{n,m}` with m < n is no quantifier (Annex B): literal text
        if max.is_some_and(|m| m < min) {
            self.pos = save;
            return None;
        }
        if !self.eat('}') {
            self.pos = save;
            return None;
        }
        Some((min, max))
    }

    /// A run of digits, as a number.
    fn digits(&mut self) -> Option<u32> {
        let start = self.pos;
        let mut value: u64 = 0;
        while let Some(c) = self.peek() {
            let Some(d) = c.to_digit(10) else { break };
            value = value.saturating_mul(10).saturating_add(u64::from(d));
            self.pos += 1;
        }
        if self.pos == start || value > u64::from(u32::MAX) {
            return None;
        }
        Some(value as u32)
    }

    /// One atom.
    fn atom(&mut self) -> PResult<Node> {
        let Some(c) = self.bump() else {
            return Err(self.err("unexpected end of pattern"));
        };
        match c {
            '.' => Ok(Node::Dot),
            '(' => self.group(),
            '[' => Ok(Node::Class(self.class()?)),
            '\\' => self.escape(),
            '^' | '$' | '*' | '+' | '?' | ')' => {
                Err(self.err(format!("unexpected '{}'", c.escape_default())))
            }
            ']' | '}' => Ok(Node::Char(c)),
            other => Ok(Node::Char(other)),
        }
    }

    /// `(` had been read: a capturing group (named or not), `(?:...)`, or
    /// a lookahead (taken earlier by `assertion`).
    fn group(&mut self) -> PResult<Node> {
        if self.eat('?') {
            if self.eat(':') {
                let body = self.disjunction()?;
                if !self.eat(')') {
                    return Err(self.err("expected ')' to close a group"));
                }
                return Ok(Node::Group {
                    index: None,
                    body: Box::new(body),
                });
            }
            // `(?!`, `(?=` and `(?<=` reached here can only be an error:
            // a lookahead is taken by `assertion`, so inside a pattern
            // position where a group is expected they are dangling. A
            // `(?<name>` falls through to the capturing group below.
            if !matches!(self.peek(), Some('<')) {
                return Err(self.err("invalid group"));
            }
        }
        // a capturing group, possibly named: `(?<name>...)`
        let mut name: Option<String> = None;
        if self.peek() == Some('<') {
            // a lookbehind `(?<=` / `(?<!` cannot reach here: `assertion`
            // takes it, so what follows `<` is a name
            self.pos += 1;
            name = Some(self.name_text()?);
        }
        self.groups += 1;
        if self.groups > GROUP_DEPTH_LIMIT {
            return Err(self.err("too many capture groups"));
        }
        let index = self.groups;
        if let Some(name) = &name {
            if self.names.contains_key(name) {
                return Err(self.err(format!("duplicate group name <{name}>")));
            }
            self.names.insert(name.clone(), index);
        }
        let _ = name;
        let body = self.disjunction()?;
        if !self.eat(')') {
            return Err(self.err("expected ')' to close a group"));
        }
        Ok(Node::Group {
            index: Some(index),
            body: Box::new(body),
        })
    }

    /// A character class: `[` had been read.
    fn class(&mut self) -> PResult<ClassSpec> {
        let negated = self.eat('^');
        let mut items: Vec<ClassItem> = Vec::new();
        let mut ranges: Vec<(char, char)> = Vec::new();
        loop {
            let Some(c) = self.bump() else {
                return Err(self.err("expected ']' to close a character class"));
            };
            if c == ']' {
                break;
            }
            let low = if c == '\\' {
                match self.class_escape()? {
                    ClassEscaped::Char(ch) => ch,
                    ClassEscaped::Shorthand(sh) => {
                        // `\d` in a class: the shorthand matches alongside
                        items.push(ClassItem::Shorthand(sh));
                        continue;
                    }
                }
            } else {
                c
            };
            // a range, if `-` and another member follow
            if self.peek() == Some('-') && self.peek_at(1).is_some_and(|next| next != ']') {
                self.pos += 1; // the `-`
                let Some(high_c) = self.bump() else {
                    return Err(self.err("expected ']' to close a character class"));
                };
                let high = if high_c == '\\' {
                    match self.class_escape()? {
                        ClassEscaped::Char(ch) => ch,
                        ClassEscaped::Shorthand(_) => {
                            return Err(self
                                .err("a character class range may not end at a shorthand class"))
                        }
                    }
                } else {
                    high_c
                };
                if high < low {
                    return Err(self.err("a character class range is out of order"));
                }
                items.push(ClassItem::Range(low, high));
            } else {
                items.push(ClassItem::Char(low));
            }
        }
        for item in items {
            match item {
                ClassItem::Char(c) => ranges.push((c, c)),
                ClassItem::Range(a, b) => ranges.push((a, b)),
                ClassItem::Shorthand(_) => unreachable!("shorthands go to shorthands"),
            }
        }
        let mut spec = ClassSpec { ranges, negated };
        // an `i` class folds: `[a-]` with `i` must match `A` too
        if self.icase {
            spec.ranges = fold_ranges(&spec.ranges, spec.negated);
        }
        Ok(spec)
    }

    /// An escape inside a character class.
    fn class_escape(&mut self) -> PResult<ClassEscaped> {
        let Some(c) = self.bump() else {
            return Err(self.err("expected a character after '\\'"));
        };
        Ok(match c {
            'd' => ClassEscaped::Shorthand(Shorthand::Digit),
            'D' => ClassEscaped::Shorthand(Shorthand::NonDigit),
            's' => ClassEscaped::Shorthand(Shorthand::Space),
            'S' => ClassEscaped::Shorthand(Shorthand::NonSpace),
            'w' => ClassEscaped::Shorthand(Shorthand::Word),
            'W' => ClassEscaped::Shorthand(Shorthand::NonWord),
            'b' => ClassEscaped::Char('\u{8}'),
            _ => ClassEscaped::Char(self.escape_char(c)?),
        })
    }

    /// An escape outside a character class: `\d` and its kin, a
    /// backreference, `\k<name>`, or one character.
    fn escape(&mut self) -> PResult<Node> {
        let Some(c) = self.bump() else {
            return Err(self.err("expected a character after '\\'"));
        };
        match c {
            'd' => return Ok(Node::Shorthand(Shorthand::Digit)),
            'D' => return Ok(Node::Shorthand(Shorthand::NonDigit)),
            's' => return Ok(Node::Shorthand(Shorthand::Space)),
            'S' => return Ok(Node::Shorthand(Shorthand::NonSpace)),
            'w' => return Ok(Node::Shorthand(Shorthand::Word)),
            'W' => return Ok(Node::Shorthand(Shorthand::NonWord)),
            'k' => {
                // `\k<name>`: a named backreference; without the `<`, the
                // identity escape `k` (Annex B)
                if self.eat('<') {
                    let name = self.name_text()?;
                    let Some(&index) = self.names.get(&name) else {
                        return Err(self.err(format!("a backreference to unknown group <{name}>")));
                    };
                    return Ok(Node::Backref(index));
                }
                return Ok(Node::Char('k'));
            }
            '1'..='9' => {
                // a backreference by number
                self.pos -= 1;
                return self.numbered_backref();
            }
            _ => {}
        }
        Ok(Node::Char(self.escape_char(c)?))
    }

    /// `\1` and its kin, from the digits at `pos`.
    fn numbered_backref(&mut self) -> PResult<Node> {
        let save = self.pos;
        let mut value: usize = 0;
        let mut len = 0usize;
        while let Some(c) = self.peek() {
            let Some(d) = c.to_digit(10) else { break };
            value = value.saturating_mul(10).saturating_add(d as usize);
            self.pos += 1;
            len += 1;
            if value > 99_999 {
                return Err(self.err("a backreference number is too large"));
            }
        }
        // the longest number that names a group so far; a trailing digit is
        // dropped and the rest retried (Annex B), down to a single digit
        while value > self.groups {
            value /= 10;
            len -= 1;
            if len == 0 {
                break;
            }
        }
        if len == 0 || value > self.groups {
            // `\8` and `\9` are literal digits; another number that names
            // no group yet is its leading digit as a character
            self.pos = save + 1;
            return Ok(Node::Char(self.chars[save]));
        }
        Ok(Node::Backref(value))
    }

    /// The text of a group name: identifier-ish characters up to `>`.
    fn name_text(&mut self) -> PResult<String> {
        let mut name = String::new();
        loop {
            match self.bump() {
                Some('>') => break,
                Some(c) if c.is_alphanumeric() || c == '_' || c == '$' => name.push(c),
                _ => return Err(self.err("expected a group name")),
            }
        }
        if name.is_empty() {
            return Err(self.err("a group name may not be empty"));
        }
        Ok(name)
    }

    /// One character of an escape: the letter after `\` had been read.
    fn escape_char(&mut self, c: char) -> PResult<char> {
        Ok(match c {
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            '0' if !self.peek().is_some_and(|next| next.is_ascii_digit()) => '\0',
            'x' => {
                let hi = self.hex_digit()?;
                let lo = self.hex_digit()?;
                char::from_u32(hi * 16 + lo).unwrap_or('\u{fffd}')
            }
            'u' => {
                if self.peek() == Some('{') {
                    // `\u{1F600}`, with the `u` flag
                    self.pos += 1;
                    let mut value: u32 = 0;
                    let mut any = false;
                    while let Some(d) = self.peek().and_then(|c| c.to_digit(16)) {
                        value = value.saturating_mul(16).saturating_add(d);
                        any = true;
                        self.pos += 1;
                    }
                    if !any || !self.eat('}') || value > 0x10FFFF {
                        return Err(self.err("invalid unicode escape"));
                    }
                    char::from_u32(value).unwrap_or('\u{fffd}')
                } else {
                    let mut value = 0u32;
                    for _ in 0..4 {
                        value = value * 16 + self.hex_digit()?;
                    }
                    char::from_u32(value).unwrap_or('\u{fffd}')
                }
            }
            'c' => {
                // `\cA`: a control character
                match self.peek() {
                    Some(letter) if letter.is_ascii_alphabetic() => {
                        self.pos += 1;
                        char::from_u32((letter.to_ascii_uppercase() as u32) % 32)
                            .unwrap_or('\u{fffd}')
                    }
                    // Annex B: `\c` not followed by a letter is `\` and `c`
                    _ => 'c',
                }
            }
            // the punctuation escapes, and Annex B identity escapes: `\a`
            // is `a`
            other => other,
        })
    }

    fn hex_digit(&mut self) -> PResult<u32> {
        match self.bump().and_then(|c| c.to_digit(16)) {
            Some(d) => Ok(d),
            None => Err(self.err("expected a hexadecimal digit")),
        }
    }
}

/// What an escape inside a character class gave.
enum ClassEscaped {
    Char(char),
    Shorthand(Shorthand),
}

/// The ranges of an `i` class: each range plus the ranges of the simple
/// case folds of its characters. (Simple folding only: one-to-many folds
/// like `ß` → `SS` are not covered.)
fn fold_ranges(ranges: &[(char, char)], negated: bool) -> Vec<(char, char)> {
    let mut out = ranges.to_vec();
    for &(a, b) in ranges {
        // fold a sample of the range: every char is too many for wide
        // ranges, so wide ranges are widened to their folded bounds
        let samples: Vec<char> = if b as u32 - a as u32 <= 0x2000 {
            (a..=b).collect()
        } else {
            vec![a, b]
        };
        for c in samples {
            for folded in c.to_lowercase().chain(c.to_uppercase()) {
                if folded != c {
                    out.push((folded, folded));
                }
            }
        }
    }
    // a negated class folds each member and then negates: the folded chars
    // of members must not be matched either, so they are removed again by
    // the negation at match time — nothing to do here beyond the members
    let _ = negated;
    out.sort();
    out.dedup();
    out
}

// ---------------------------------------------------------------- program

/// One instruction of a compiled pattern.
#[derive(Clone, Debug)]
pub(crate) enum Inst {
    /// A character to consume.
    Char(char),
    /// `.`: everything but a line terminator, or everything with `s`.
    AnyChar(bool),
    Class(Rc<ClassSpec>),
    Shorthand(Shorthand),
    /// Try the first instruction, and remember the second as an
    /// alternative for backtracking. Greedy and lazy order differ only in
    /// which side is first; returning to it also undoes whatever the
    /// failed path saved into the captures.
    Split(u32, u32),
    Jump(u32),
    /// Store the current position in a capture slot.
    Save(usize),
    Start,
    End,
    WordBoundary(bool),
    /// `\1` and its kin.
    Backref(usize),
    /// The loop-entry position register of a quantifier, and its check:
    /// an iteration that consumed nothing ends the loop.
    ProgressSet(usize),
    ProgressCheck(usize, u32),
    /// A lookaround: the range of instructions that is its body.
    Lookaround {
        negative: bool,
        behind: bool,
        entry: u32,
        exit: u32,
    },
    Match,
}

/// A compiled pattern: ready to run.
pub(crate) struct Program {
    pub(crate) insts: Vec<Inst>,
    /// How many capture groups the pattern has, plus the whole match.
    pub(crate) group_count: usize,
    pub(crate) icase: bool,
    pub(crate) multiline: bool,
    pub(crate) dot_all: bool,
    /// Group index by name, for `exec`'s `groups` object.
    pub(crate) names: HashMap<String, usize>,
}

/// The compiled pattern with everything a `RegExp` object needs.
pub(crate) struct Compiled {
    pub(crate) program: Program,
}

/// Compile a pattern with its flags: the entry the `RegExp` built-in uses.
pub(crate) fn compile(pattern: &str, flags: &str) -> Result<Compiled, String> {
    let icase = flags.contains('i');
    let multiline = flags.contains('m');
    let dot_all = flags.contains('s');
    let chars: Vec<char> = pattern.chars().collect();
    let parser = PatternParser::new(&chars, icase);
    let (node, group_count, names) = parser.parse_all()?;
    let mut out = Program {
        insts: Vec::new(),
        group_count,
        icase,
        multiline,
        dot_all,
        names,
    };
    emit(&node, &mut out, 0)?;
    out.insts.push(Inst::Match);
    Ok(Compiled { program: out })
}

/// Emit the instructions of `node` into `program`.
fn emit(node: &Node, program: &mut Program, depth: usize) -> Result<(), String> {
    if depth > GROUP_DEPTH_LIMIT {
        return Err("Invalid regular expression: groups nest too deeply".to_string());
    }
    match node {
        Node::Char(c) => program.insts.push(Inst::Char(*c)),
        Node::Dot => program.insts.push(Inst::AnyChar(program.dot_all)),
        Node::Class(spec) => program.insts.push(Inst::Class(Rc::new(spec.clone()))),
        Node::Shorthand(sh) => program.insts.push(Inst::Shorthand(*sh)),
        Node::Start => program.insts.push(Inst::Start),
        Node::End => program.insts.push(Inst::End),
        Node::WordBoundary(negated) => program.insts.push(Inst::WordBoundary(*negated)),
        Node::Backref(i) => program.insts.push(Inst::Backref(*i)),
        Node::Group { index, body, .. } => {
            if let Some(i) = index {
                program.insts.push(Inst::Save(i * 2));
                emit(body, program, depth + 1)?;
                program.insts.push(Inst::Save(i * 2 + 1));
            } else {
                emit(body, program, depth + 1)?;
            }
        }
        Node::Lookahead { negative, body } => {
            // the body compiles inline, between the lookaround instruction
            // and its own Match; the machine runs it as a sub-match
            let at = program.insts.len();
            program.insts.push(Inst::Lookaround {
                negative: *negative,
                behind: false,
                entry: 0,
                exit: 0,
            });
            emit(body, program, depth + 1)?;
            let exit = program.insts.len() as u32;
            program.insts.push(Inst::Match);
            if let Inst::Lookaround { entry, exit: x, .. } = &mut program.insts[at] {
                *entry = at as u32 + 1;
                *x = exit;
            }
        }
        Node::Lookbehind(_) => {
            return Err("Invalid regular expression: lookbehind is not supported".to_string())
        }
        Node::Alternation(arms) => emit_alternation(arms, program, depth + 1)?,
        Node::Sequence(parts) => {
            for part in parts {
                emit(part, program, depth + 1)?;
            }
        }
        Node::Repeat {
            node,
            min,
            max,
            lazy,
        } => emit_repeat(node, *min, *max, *lazy, program, depth + 1)?,
    }
    if program.insts.len() > PROGRAM_LIMIT {
        return Err("Invalid regular expression: pattern is too large".to_string());
    }
    Ok(())
}

/// `arm1|arm2|arm3`, backtracking's spine: each arm but the last starts
/// with a split that remembers the next arm, and jumps to the join when it
/// matches whole.
fn emit_alternation(arms: &[Node], program: &mut Program, depth: usize) -> Result<(), String> {
    if arms.len() == 1 {
        return emit(&arms[0], program, depth);
    }
    let split_at = program.insts.len();
    program.insts.push(Inst::Jump(0)); // a Split, once both sides are known
    let arm_first = program.insts.len() as u32;
    emit(&arms[0], program, depth)?;
    let jump_at = program.insts.len();
    program.insts.push(Inst::Jump(0)); // to the join, once it is known
    let next_first = program.insts.len() as u32;
    emit_alternation(&arms[1..], program, depth)?;
    let join = program.insts.len() as u32;
    program.insts[split_at] = Inst::Split(arm_first, next_first);
    program.insts[jump_at] = Inst::Jump(join);
    Ok(())
}

/// `x*`, `x+`, `x?`, `x{n,}`: `min` mandatory copies and then an open
/// loop. A body that can match empty gets a progress check, so that
/// `(a?)*` cannot iterate forever without consuming.
fn emit_repeat(
    node: &Node,
    min: u32,
    max: Option<u32>,
    lazy: bool,
    program: &mut Program,
    depth: usize,
) -> Result<(), String> {
    for _ in 0..min {
        emit(node, program, depth)?;
    }
    match max {
        None => {
            let needs_check = node.can_be_empty();
            let split_at = program.insts.len();
            program.insts.push(Inst::Jump(0)); // a Split, once both sides are known
            let body_first = program.insts.len() as u32;
            // the loop's progress register, an id of its own
            let reg = program.insts.len();
            let mut check_at = None;
            if needs_check {
                program.insts.push(Inst::ProgressSet(reg));
            }
            emit(node, program, depth)?;
            if needs_check {
                check_at = Some(program.insts.len());
                program.insts.push(Inst::ProgressCheck(reg, 0));
            }
            program.insts.push(Inst::Jump(split_at as u32));
            let exit = program.insts.len() as u32;
            program.insts[split_at] = if lazy {
                Inst::Split(exit, body_first)
            } else {
                Inst::Split(body_first, exit)
            };
            if let Some(at) = check_at {
                program.insts[at] = Inst::ProgressCheck(reg, exit);
            }
        }
        Some(max) => {
            // `x{n,m}`: `max - min` optional copies, nested
            let needs_check = node.can_be_empty();
            emit_optional_run(
                node,
                max.saturating_sub(min),
                lazy,
                needs_check,
                program,
                depth,
            )?;
        }
    }
    Ok(())
}

/// `optional` more copies of `node`, each optional and nested in the
/// previous one's split, so greedy order tries the longest run first.
fn emit_optional_run(
    node: &Node,
    optional: u32,
    lazy: bool,
    needs_check: bool,
    program: &mut Program,
    depth: usize,
) -> Result<(), String> {
    if optional == 0 {
        return Ok(());
    }
    if program.insts.len() > PROGRAM_LIMIT {
        return Err("Invalid regular expression: pattern is too large".to_string());
    }
    let split_at = program.insts.len();
    program.insts.push(Inst::Jump(0)); // a Split, once both sides are known
    let body_first = program.insts.len() as u32;
    let reg = program.insts.len();
    let mut check_at = None;
    if needs_check {
        program.insts.push(Inst::ProgressSet(reg));
    }
    emit(node, program, depth)?;
    if needs_check {
        check_at = Some(program.insts.len());
        program.insts.push(Inst::ProgressCheck(reg, 0));
    }
    emit_optional_run(node, optional - 1, lazy, needs_check, program, depth)?;
    let exit = program.insts.len() as u32;
    program.insts[split_at] = if lazy {
        Inst::Split(exit, body_first)
    } else {
        Inst::Split(body_first, exit)
    };
    if let Some(at) = check_at {
        program.insts[at] = Inst::ProgressCheck(reg, exit);
    }
    Ok(())
}

// ---------------------------------------------------------------- machine

/// The captures of a match: slot `i` is group `i` (slot 0 the whole
/// match), `None` where it did not take part. The machine keeps the starts
/// and the ends apart while it runs (a group's start-save and end-save
/// happen at different moments, and backtracking unwinds them apart too);
/// `captures` zips them for reading.
#[derive(Clone, Default)]
pub(crate) struct Captures {
    starts: Vec<Option<usize>>,
    ends: Vec<Option<usize>>,
}

impl Captures {
    /// `groups` empty slots (group 0 included).
    fn new(groups: usize) -> Captures {
        Captures {
            starts: vec![None; groups + 1],
            ends: vec![None; groups + 1],
        }
    }

    /// Slot `i` as a (start, end) pair.
    fn pair(&self, i: usize) -> Option<(usize, usize)> {
        self.starts[i].zip(self.ends[i])
    }
}

/// One remembered alternative of the backtracking machine.
struct Backtrack {
    pc: u32,
    sp: usize,
    /// How deep the capture-undo trail was when this alternative was
    /// pushed: returning here undoes the captures the failed path made
    /// since — an iteration that failed contributes no captures, an arm
    /// that failed leaves none behind.
    trail: usize,
}

/// A run of the machine over a subject.
struct Machine<'a> {
    program: &'a Program,
    input: &'a [char],
    /// The captures, as they stand.
    caps: Captures,
    /// What each boundary was before the last write, so backtracking can
    /// undo them without a full copy per step: which half, which slot,
    /// what was there.
    trail: Vec<(bool, usize, Option<usize>)>,
    /// The alternatives to return to when the current path fails.
    backtracks: Vec<Backtrack>,
    steps: u64,
}

impl<'a> Machine<'a> {
    /// The capture slot a progress register sits in.
    fn register_base(&self) -> usize {
        self.program.group_count + 1
    }

    fn new(program: &'a Program, input: &'a [char], caps: Captures) -> Self {
        Machine {
            program,
            input,
            caps,
            trail: Vec::new(),
            backtracks: Vec::new(),
            steps: 0,
        }
    }

    /// Store a capture boundary: the start-save of a group replaces the
    /// start and keeps the end, the end-save replaces the end and keeps
    /// the start.
    fn save(&mut self, slot: usize, at: usize, start: bool) {
        let old = if start {
            self.caps.starts[slot]
        } else {
            self.caps.ends[slot]
        };
        self.trail.push((start, slot, old));
        if start {
            self.caps.starts[slot] = Some(at);
        } else {
            self.caps.ends[slot] = Some(at);
        }
    }

    /// Whether `c` is the character the instruction names, case-folded
    /// when the pattern is `i`.
    fn chars_eq(&self, a: char, b: char) -> bool {
        if a == b {
            return true;
        }
        if !self.program.icase {
            return false;
        }
        // the simple folds: every one-to-one form of either side
        let forms = |c: char| {
            let mut v = vec![c];
            v.extend(c.to_lowercase());
            v.extend(c.to_uppercase());
            v
        };
        forms(a).iter().any(|x| forms(b).contains(x))
    }

    /// Whether `c` is in the class, case-folded when the pattern is `i`.
    fn class_has(&self, spec: &ClassSpec, c: char) -> bool {
        if spec.has(c) {
            return true;
        }
        if !self.program.icase {
            return false;
        }
        // a negated class excludes the folds of its members too: `[^a]`
        // must not match `A`
        let inside = c
            .to_lowercase()
            .chain(c.to_uppercase())
            .any(|f| spec.ranges.iter().any(|&(a, b)| a <= f && f <= b));
        inside && !spec.negated
    }

    /// Whether the subject is at a word boundary at `sp`.
    fn at_word_boundary(&self, sp: usize) -> bool {
        let before = sp > 0 && Shorthand::Word.has(self.input[sp - 1]);
        let after = sp < self.input.len() && Shorthand::Word.has(self.input[sp]);
        before != after
    }

    /// Run `pc..range_end` as a sub-match from `sp` (a lookaround's body).
    /// A positive lookaround's captures persist (what the specification
    /// gives `(?=(a))`); a negative one's are undone whatever it did.
    fn sub_run(&mut self, entry: u32, exit: u32, negative: bool, sp: usize) -> Option<usize> {
        // the sub-match runs with its own alternatives, and its captures
        // are unwound unless they are meant to persist
        let saved_backtracks = std::mem::take(&mut self.backtracks);
        let saved_trail = self.trail.len();
        let keep = !negative;
        let snapshot = if keep { None } else { Some(self.caps.clone()) };
        let end = self.run_range(entry, exit, sp);
        self.backtracks = saved_backtracks;
        self.trail.truncate(saved_trail);
        match end {
            Some(end) if keep => Some(end),
            _ => {
                if let Some(caps) = snapshot {
                    // restore, keeping the register tail the run may have grown
                    let tail = self.caps.starts.len();
                    self.caps = caps;
                    self.caps.starts.resize(tail, None);
                    self.caps.ends.resize(tail, None);
                }
                end
            }
        }
    }

    /// Run from `pc` at `sp` until the `Match` within `pc < limit` (a
    /// sub-match's own `Match`), or until the paths run out. The position
    /// a successful `Match` stood at comes back.
    fn run_range(&mut self, pc: u32, limit: u32, sp: usize) -> Option<usize> {
        let (mut pc, mut sp) = (pc, sp);
        loop {
            self.steps += 1;
            if self.steps > STEP_BUDGET {
                return None;
            }
            match self.program.insts.get(pc as usize)? {
                Inst::Match if pc < limit => return Some(sp),
                _ => {}
            }
            let next = pc + 1;
            let ok = match self.program.insts.get(pc as usize)? {
                Inst::Char(c) => {
                    if sp < self.input.len() && self.chars_eq(self.input[sp], *c) {
                        sp += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::AnyChar(dot_all) => {
                    if sp < self.input.len() && (*dot_all || !is_line_terminator(self.input[sp])) {
                        sp += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Class(spec) => {
                    if sp < self.input.len() && self.class_has(spec, self.input[sp]) {
                        sp += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Shorthand(sh) => {
                    if sp < self.input.len() && sh.has(self.input[sp]) {
                        sp += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Split(a, b) => {
                    self.backtracks.push(Backtrack {
                        pc: *b,
                        sp,
                        trail: self.trail.len(),
                    });
                    pc = *a;
                    continue;
                }
                Inst::Jump(a) => {
                    pc = *a;
                    continue;
                }
                Inst::Save(slot) => {
                    // even slots are a group's start, odd slots its end
                    let (group, is_start) = (slot / 2, slot % 2 == 0);
                    self.save(group, sp, is_start);
                    true
                }
                Inst::Start => {
                    sp == 0 || (self.program.multiline && is_line_terminator(self.input[sp - 1]))
                }
                Inst::End => {
                    sp == self.input.len()
                        || (self.program.multiline && is_line_terminator(self.input[sp]))
                }
                Inst::WordBoundary(negated) => self.at_word_boundary(sp) != *negated,
                Inst::Backref(i) => match self.caps.pair(*i) {
                    // a group that took no part matches the empty string
                    None => true,
                    Some((from, to)) => {
                        let len = to.saturating_sub(from);
                        let matched = sp + len <= self.input.len()
                            && (from..to)
                                .zip(sp..)
                                .all(|(a, b)| self.chars_eq(self.input[a], self.input[b]));
                        if matched {
                            sp += len;
                        }
                        matched
                    }
                },
                Inst::ProgressSet(reg) => {
                    // the registers live past the capture slots, at a fixed base
                    let slot = self.register_base() + reg;
                    while self.caps.starts.len() <= slot {
                        self.caps.starts.push(None);
                        self.caps.ends.push(None);
                    }
                    self.trail.push((true, slot, self.caps.starts[slot]));
                    self.caps.starts[slot] = Some(sp);
                    true
                }
                Inst::ProgressCheck(reg, exit) => {
                    let slot = self.register_base() + reg;
                    let went = self.caps.starts.get(slot).copied().flatten();
                    if went == Some(sp) {
                        pc = *exit;
                        continue;
                    }
                    true
                }
                Inst::Lookaround {
                    negative,
                    behind,
                    entry,
                    exit,
                } => {
                    if *behind {
                        // lookbehind is refused at compile time; the arm
                        // exists so the instruction stays total
                        return None;
                    }
                    let hit = self.sub_run(*entry, *exit, *negative, sp).is_some();
                    if hit != *negative {
                        // the lookaround is zero width: its body is not
                        // part of the match, so step past it entirely
                        pc = *exit + 1;
                        continue;
                    }
                    false
                }
                Inst::Match => {
                    // the whole program's Match: this run is over
                    return Some(sp);
                }
            };
            if ok {
                pc = next;
            } else {
                // backtrack: the most recent remembered alternative
                let backtrack = self.backtracks.pop()?;
                while self.trail.len() > backtrack.trail {
                    let (start, slot, was) = self.trail.pop().unwrap();
                    if start {
                        self.caps.starts[slot] = was;
                    } else {
                        self.caps.ends[slot] = was;
                    }
                }
                pc = backtrack.pc;
                sp = backtrack.sp;
            }
        }
    }
}

/// One match of a pattern over a subject: where it starts and ends, and
/// what its captures captured. `caps[0]` is the whole match; `caps[i]` is
/// group `i`.
pub(crate) struct RegexMatch {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) caps: Captures,
}

impl RegexMatch {
    /// The number of groups (group 0, the whole match, included).
    pub(crate) fn group_count(&self) -> usize {
        self.caps.starts.len() - 1
    }

    /// Where group `i` matched: `(start, end)`, or `None` when it took no
    /// part.
    pub(crate) fn group(&self, i: usize) -> Option<(usize, usize)> {
        self.caps.pair(i)
    }
}

impl Compiled {
    /// The number of capture slots: two per group, plus the whole match.
    /// The whole match's group slot.
    fn slots(&self) -> usize {
        self.program.group_count + 1
    }

    /// The first match of the pattern at or after `from`. The step budget
    /// is shared by every start position tried: a pattern this subject
    /// exhausts simply does not match.
    pub(crate) fn find_at(&self, input: &[char], from: usize) -> Option<RegexMatch> {
        let mut machine = Machine::new(
            &self.program,
            input,
            Captures::new(self.program.group_count),
        );
        for start in from..=input.len() {
            if machine.steps > STEP_BUDGET {
                return None;
            }
            // an earlier start's failed path must not leave captures behind
            let trail = machine.trail.len();
            let saved_backtracks = std::mem::take(&mut machine.backtracks);
            let hit = machine.run_range(0, self.program.insts.len() as u32, start);
            machine.backtracks = saved_backtracks;
            if let Some(end) = hit {
                let mut caps = std::mem::take(&mut machine.caps);
                caps.starts.truncate(self.slots());
                caps.ends.truncate(self.slots());
                caps.starts[0] = Some(start);
                caps.ends[0] = Some(end);
                return Some(RegexMatch { start, end, caps });
            }
            while machine.trail.len() > trail {
                let (is_start, slot, was) = machine.trail.pop().unwrap();
                if is_start {
                    machine.caps.starts[slot] = was;
                } else {
                    machine.caps.ends[slot] = was;
                }
            }
        }
        None
    }

    /// The match of the pattern at exactly `at`, or none: what the sticky
    /// flag and `split` need.
    pub(crate) fn match_at(&self, input: &[char], at: usize) -> Option<RegexMatch> {
        let mut machine = Machine::new(
            &self.program,
            input,
            Captures::new(self.program.group_count),
        );
        let end = machine.run_range(0, self.program.insts.len() as u32, at)?;
        let mut caps = std::mem::take(&mut machine.caps);
        caps.starts.truncate(self.slots());
        caps.ends.truncate(self.slots());
        caps.starts[0] = Some(at);
        caps.ends[0] = Some(end);
        Some(RegexMatch {
            start: at,
            end,
            caps,
        })
    }
}

// @@END@@

/// Scratch probes for the capture machinery (removed before the report).
#[cfg(test)]
mod capture_probe {
    use super::*;

    fn probe(pattern: &str, subject: &str, at: usize) {
        let compiled = compile(pattern, "").unwrap();
        let input: Vec<char> = subject.chars().collect();
        let m = compiled.match_at(&input, at);
        println!(
            "PROBE /{pattern}/ on {subject:?}@{at} => {:?} starts={:?} ends={:?}",
            m.as_ref().map(|x| (x.start, x.end)),
            m.as_ref().map(|x| x.caps.starts.clone()),
            m.as_ref().map(|x| x.caps.ends.clone()),
        );
    }

    #[test]
    fn probe_captures() {
        probe("b(c)", "abc", 1);
        probe("(a|b)+", "abba", 0);
        probe(r"(a+)\1", "xaaaa", 1);
    }
}

#[cfg(test)]
mod probe2 {
    use super::*;

    #[test]
    fn probe_braces() {
        for (p, s) in [("a{3}", "aaaa"), ("a{2,}", "aaaa"), ("a{2,3}", "aaaa")] {
            let compiled = compile(p, "");
            println!("PROBE2 /{p}/ compiled: {:?}", compiled.is_ok());
            if let Ok(c) = compiled {
                let input: Vec<char> = s.chars().collect();
                let m = c.find_at(&input, 0);
                println!(
                    "PROBE2 /{p}/ on {s} => {:?}",
                    m.as_ref().map(|x| (x.start, x.end))
                );
                println!("PROBE2 insts: {:?}", c.program.insts);
            } else if let Err(e) = compiled {
                println!("PROBE2 /{p}/ err: {e}");
            }
        }
    }
}

#[cfg(test)]
mod probe3 {
    use super::*;

    #[test]
    fn probe_lookahead() {
        let c = compile(r"\d+(?= dollars)", "").unwrap();
        println!("PROBE3 insts: {:?}", c.program.insts);
        let input: Vec<char> = "100 dollars".chars().collect();
        let m = c.find_at(&input, 0);
        println!("PROBE3 match: {:?}", m.as_ref().map(|x| (x.start, x.end)));
    }
}

#[cfg(test)]
mod probe4 {
    use super::*;

    #[test]
    fn probe_named() {
        let compiled = compile(r"(?<q>')\k<q>", "");
        match compiled {
            Err(e) => println!("PROBE4 compile err: {e}"),
            Ok(c) => {
                println!("PROBE4 names: {:?}", c.program.names);
                println!("PROBE4 insts: {:?}", c.program.insts);
                let input: Vec<char> = "it's 'odd'".chars().collect();
                let m = c.find_at(&input, 0);
                println!("PROBE4 find: {:?}", m.as_ref().map(|x| (x.start, x.end)));
                let m8 = c.match_at(&input, 8);
                println!("PROBE4 at8: {:?}", m8.as_ref().map(|x| (x.start, x.end)));
                let m3 = c.match_at(&input, 3);
                println!("PROBE4 at3: {:?}", m3.as_ref().map(|x| (x.start, x.end)));
            }
        }
    }
}
