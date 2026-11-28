//! HTML5 tokenizer + tree builder. Simplified but faithful: spec state machine
//! for tokenization, stack-based tree construction with implied end tags and
//! the `html`, `head` and `body` elements every document has. Nesting is
//! limited to `MAX_DEPTH` elements.
//! Not implemented (deliberately): adoption agency, foreign content, table
//! foster parenting, template/shadow DOM.

use std::rc::Rc;

use uf_dom::{append_child, append_text, ElementData, Node, NodeKind, NodeRef};

// ---------------------------------------------------------------- entities

const NAMED_ENTITIES: &[(&str, &str)] = &[
    ("amp", "&"),
    ("lt", "<"),
    ("gt", ">"),
    ("quot", "\""),
    ("apos", "'"),
    ("nbsp", "\u{00a0}"),
    ("copy", "\u{00a9}"),
    ("reg", "\u{00ae}"),
    ("trade", "\u{2122}"),
    ("mdash", "\u{2014}"),
    ("ndash", "\u{2013}"),
    ("hellip", "\u{2026}"),
    ("laquo", "\u{00ab}"),
    ("raquo", "\u{00bb}"),
    ("ldquo", "\u{201c}"),
    ("rdquo", "\u{201d}"),
    ("lsquo", "\u{2018}"),
    ("rsquo", "\u{2019}"),
    ("bull", "\u{2022}"),
    ("middot", "\u{00b7}"),
    ("deg", "\u{00b0}"),
    ("plusmn", "\u{00b1}"),
    ("times", "\u{00d7}"),
    ("divide", "\u{00f7}"),
    ("frac12", "\u{00bd}"),
    ("frac14", "\u{00bc}"),
    ("frac34", "\u{00be}"),
    ("sup2", "\u{00b2}"),
    ("sup3", "\u{00b3}"),
    ("euro", "\u{20ac}"),
    ("pound", "\u{00a3}"),
    ("yen", "\u{00a5}"),
    ("cent", "\u{00a2}"),
    ("sect", "\u{00a7}"),
    ("para", "\u{00b6}"),
    ("dagger", "\u{2020}"),
    ("Dagger", "\u{2021}"),
    ("permil", "\u{2030}"),
    ("larr", "\u{2190}"),
    ("rarr", "\u{2192}"),
    ("uarr", "\u{2191}"),
    ("darr", "\u{2193}"),
    ("harr", "\u{2194}"),
    ("spades", "\u{2660}"),
    ("clubs", "\u{2663}"),
    ("hearts", "\u{2665}"),
    ("diams", "\u{2666}"),
    ("alpha", "\u{03b1}"),
    ("beta", "\u{03b2}"),
    ("pi", "\u{03c0}"),
    ("Omega", "\u{03a9}"),
    ("infin", "\u{221e}"),
    ("ne", "\u{2260}"),
    ("le", "\u{2264}"),
    ("ge", "\u{2265}"),
];

/// Legacy named references that HTML5 decodes even without a trailing `;`.
const LEGACY_ENTITIES: &[(&str, &str)] = &[
    ("AMP", "&"),
    ("amp", "&"),
    ("COPY", "\u{00a9}"),
    ("copy", "\u{00a9}"),
    ("GT", ">"),
    ("gt", ">"),
    ("LT", "<"),
    ("lt", "<"),
    ("QUOT", "\""),
    ("quot", "\""),
    ("REG", "\u{00ae}"),
    ("reg", "\u{00ae}"),
    ("nbsp", "\u{00a0}"),
];

/// What a numeric character reference in the C1 range 0x80–0x9F denotes: the
/// Windows-1252 character browsers have always shown there, or the control
/// itself where Windows-1252 has none.
const C1_REPLACEMENTS: [u32; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, //
    0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D, 0x017D, 0x008F, //
    0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, //
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

/// The character a numeric character reference denotes: zero, surrogates and
/// values beyond U+10FFFF are not characters and denote U+FFFD.
fn numeric_reference_char(value: u32) -> char {
    let value = match value {
        0 => return '\u{FFFD}',
        0x80..=0x9F => C1_REPLACEMENTS[(value - 0x80) as usize],
        _ => value,
    };
    char::from_u32(value).unwrap_or('\u{FFFD}')
}

/// A numeric character reference at the start of `s` (the text after `&`):
/// `#`, a run of decimal or `x`-prefixed hex digits, and an optional `;`.
/// Returns the character and the bytes of `s` consumed, or None when there
/// are no digits — `&#` is then literal text, as the spec says.
fn decode_numeric_reference(s: &str) -> Option<(char, usize)> {
    let digits = s.strip_prefix('#')?;
    let (radix, digits) = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => (16, hex),
        None => (10, digits),
    };
    let mut value: u32 = 0;
    let mut overflow = false;
    let mut len = 0;
    for c in digits.chars() {
        // the first non-digit ends the reference: no `;` is required
        let Some(d) = c.to_digit(radix) else {
            break;
        };
        len += c.len_utf8();
        match value.checked_mul(radix).and_then(|v| v.checked_add(d)) {
            Some(v) => value = v,
            None => overflow = true,
        }
    }
    if len == 0 {
        return None;
    }
    if digits[len..].starts_with(';') {
        len += 1;
    }
    let c = if overflow {
        '\u{FFFD}'
    } else {
        numeric_reference_char(value)
    };
    // `s` is `#`, an optional `x`, then `digits`
    Some((c, s.len() - digits.len() + len))
}

/// Decode character references in text content. `in_text` allows the HTML5
/// legacy no-semicolon references; attribute values only allow them when not
/// followed by an alphanumeric or `=` (spec rule).
pub fn decode_entities_in(input: &str, in_text: bool) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let after = &input[i + 1..];
            if let Some((c, used)) = decode_numeric_reference(after) {
                out.push(c);
                i += 1 + used;
                continue;
            }
            // named reference `&name;`
            if let Some(semi) = after.find(';') {
                if let Some((_, rep)) = NAMED_ENTITIES
                    .iter()
                    .find(|(name, _)| *name == &after[..semi])
                {
                    out.push_str(rep);
                    i += semi + 2;
                    continue;
                }
            }
            // legacy no-semicolon references
            let matched = LEGACY_ENTITIES
                .iter()
                .filter(|(name, _)| after.starts_with(name))
                .max_by_key(|(name, _)| name.len());
            if let Some((name, rep)) = matched {
                let next_ok = in_text
                    || !after[name.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '=');
                if next_ok {
                    out.push_str(rep);
                    i += 1 + name.len();
                    continue;
                }
            }
            out.push('&');
            i += 1;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Decode entities in text content.
pub fn decode_entities(input: &str) -> String {
    decode_entities_in(input, true)
}

// ---------------------------------------------------------------- tokenizer

/// Tokens produced by the tokenizer; consumed by the tree builder.
#[derive(Debug, Clone, PartialEq)]
enum Token {
    Doctype,
    Text(String),
    Comment(String),
    StartTag {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    EndTag(String),
}

const RAW_TEXT_TAGS: &[&str] = &["script", "style", "xmp", "plaintext"];

/// RCDATA elements: no markup inside, but character references are decoded.
const RCDATA_TAGS: &[&str] = &["title", "textarea"];

/// How the content of a raw text / RCDATA element is read.
#[derive(Clone, Copy, PartialEq)]
enum RawText {
    Raw,
    RcData,
}

/// The `<![CDATA[` marker: its content runs from its end to the next `]]>`.
const CDATA_MARKER: &str = "[CDATA[";

const VOID_TAGS: &[&str] = &[
    "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img", "input",
    "keygen", "link", "meta", "param", "source", "track", "wbr",
];

/// Block-level start tags that imply closing an open `p`.
const P_CLOSERS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "center",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "listing",
    "main",
    "menu",
    "nav",
    "ol",
    "p",
    "plaintext",
    "pre",
    "search",
    "section",
    "summary",
    "table",
    "ul",
    "xmp",
];

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

struct Tokenizer<'a> {
    input: &'a str,
    pos: usize,
    /// When set, consume raw text until `</tag` (script/style/title/...).
    rawtext_until: Option<(String, RawText)>,
    tokens: Vec<Token>,
}

impl<'a> Tokenizer<'a> {
    fn new(input: &'a str) -> Self {
        Tokenizer {
            input,
            pos: 0,
            rawtext_until: None,
            tokens: Vec::new(),
        }
    }

    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn run(mut self) -> Vec<Token> {
        while self.pos < self.input.len() {
            if let Some((tag, mode)) = self.rawtext_until.clone() {
                self.consume_rawtext(&tag, mode);
                continue;
            }
            match self.rest().find('<') {
                Some(offset) if self.input[self.pos + offset..].starts_with("<!--") => {
                    self.emit_text_before(offset);
                    self.pos += offset;
                    self.consume_comment();
                }
                Some(offset) => {
                    self.emit_text_before(offset);
                    self.pos += offset;
                    self.consume_tag_like();
                }
                None => {
                    let text = self.rest();
                    self.pos = self.input.len();
                    self.tokens.push(Token::Text(decode_entities(text)));
                }
            }
        }
        self.tokens
    }

    fn emit_text_before(&mut self, offset: usize) {
        if offset > 0 {
            let text = &self.input[self.pos..self.pos + offset];
            self.tokens.push(Token::Text(decode_entities(text)));
        }
    }

    fn consume_comment(&mut self) {
        let rest = &self.input[self.pos + 4..];
        match rest.find("-->") {
            Some(end) => {
                self.tokens.push(Token::Comment(rest[..end].to_string()));
                self.pos += 4 + end + 3;
            }
            None => {
                self.tokens.push(Token::Comment(rest.to_string()));
                self.pos = self.input.len();
            }
        }
    }

    fn consume_rawtext(&mut self, tag: &str, mode: RawText) {
        self.rawtext_until = None;
        // find `</tag` followed by whitespace, `/` or `>` (case-insensitive)
        let mut search_from = 0;
        let lower_rest = self.rest().to_ascii_lowercase();
        let needle = format!("</{}", tag);
        while let Some(found) = lower_rest[search_from..].find(&needle) {
            let abs = search_from + found;
            let after = &lower_rest[abs + needle.len()..];
            if after.starts_with('>')
                || after.starts_with('/')
                || after.starts_with(|c: char| c.is_ascii_whitespace())
            {
                let raw = &self.rest()[..abs];
                if !raw.is_empty() {
                    self.tokens.push(Token::Text(raw_text_content(raw, mode)));
                }
                self.pos += abs;
                self.consume_tag_like(); // parses the end tag
                return;
            }
            search_from = abs + 1;
        }
        // unterminated raw text: everything to EOF is raw content
        let raw = self.rest();
        self.pos = self.input.len();
        if !raw.is_empty() {
            self.tokens.push(Token::Text(raw_text_content(raw, mode)));
        }
        self.tokens.push(Token::EndTag(tag.to_string()));
    }

    /// At a `<` (not comment). Tokenize doctype / start / end tag; `<` not
    /// followed by a letter, `/` or `!` is literal text.
    fn consume_tag_like(&mut self) {
        let rest = &self.input[self.pos..];
        let mut chars = rest.char_indices();
        chars.next().unwrap(); // '<'
        let Some((idx, c)) = chars.next() else {
            self.tokens.push(Token::Text("<".into()));
            self.pos += 1;
            return;
        };
        if c != '!' && c != '/' && !c.is_ascii_alphabetic() {
            // `<` followed by anything else is literal text
            self.tokens.push(Token::Text("<".into()));
            self.pos += 1;
            return;
        }
        if c == '!' {
            let head = rest[2..].to_ascii_lowercase();
            if head.starts_with("doctype") {
                match rest[idx + 1..].find('>') {
                    Some(end) => {
                        self.tokens.push(Token::Doctype);
                        self.pos += idx + 1 + end + 1;
                    }
                    None => {
                        self.tokens.push(Token::Doctype);
                        self.pos = self.input.len();
                    }
                }
                return;
            }
            if head
                .get(..CDATA_MARKER.len())
                .is_some_and(|m| m.eq_ignore_ascii_case(CDATA_MARKER))
            {
                // `<![CDATA[` ... `]]>`: what is between the markers is text.
                match rest.find("]]>") {
                    Some(end) => {
                        let start = "<!".len() + CDATA_MARKER.len();
                        self.tokens.push(Token::Text(rest[start..end].to_string()));
                        self.pos += end + "]]>".len();
                    }
                    None => {
                        self.pos = self.input.len();
                    }
                }
                return;
            }
            // `<!other>` — bogus comment until '>'
            match rest[idx + 1..].find('>') {
                Some(end) => {
                    self.tokens
                        .push(Token::Comment(rest[idx + 1..idx + 1 + end].to_string()));
                    self.pos += idx + 1 + end + 1;
                }
                None => self.pos = self.input.len(),
            }
            return;
        }
        let is_end = c == '/';
        if is_end && !rest[idx + 1..].starts_with(|ch: char| ch.is_ascii_alphabetic()) {
            // `</>` or `</ ` — bogus
            self.tokens.push(Token::Text("<".into()));
            self.pos += idx + 1;
            return;
        }
        let name_start = if is_end { idx + 1 } else { idx };
        // tag name: until whitespace, '/', '>'
        let name_end = rest[name_start..]
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '/' || ch == '>')
            .map(|p| name_start + p)
            .unwrap_or(rest.len());
        let name = rest[name_start..name_end].to_ascii_lowercase();
        let (attrs, self_closing, consumed) = parse_attrs(&rest[name_end..]);
        self.pos += name_end + consumed;
        if is_end {
            self.tokens.push(Token::EndTag(name));
        } else {
            if !self_closing {
                if RAW_TEXT_TAGS.contains(&name.as_str()) {
                    self.rawtext_until = Some((name.clone(), RawText::Raw));
                } else if RCDATA_TAGS.contains(&name.as_str()) {
                    self.rawtext_until = Some((name.clone(), RawText::RcData));
                }
            }
            self.tokens.push(Token::StartTag {
                name,
                attrs,
                self_closing,
            });
        }
    }
}

/// Content of a raw text / RCDATA element. Raw text keeps entities literal;
/// RCDATA (`title`, `textarea`) has no tags but decodes character references.
fn raw_text_content(raw: &str, mode: RawText) -> String {
    match mode {
        RawText::Raw => raw.to_string(),
        RawText::RcData => decode_entities(raw),
    }
}

/// Parse attribute list + terminator from `s` (text after tag name).
/// Returns (attrs, self_closing, bytes_consumed).
fn parse_attrs(s: &str) -> (Vec<(String, String)>, bool, usize) {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut attrs: Vec<(String, String)> = Vec::new();
    loop {
        // skip whitespace
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return (attrs, false, i);
        }
        match bytes[i] {
            b'>' => return (attrs, false, i + 1),
            b'/' => {
                // `/>` = self closing; lone `/` before something else is ignored
                if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    return (attrs, true, i + 2);
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        // attribute name: until whitespace, '=', '>', '/'
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == name_start {
            i += 1; // safety: skip junk byte
            continue;
        }
        let name = s[name_start..i].to_ascii_lowercase();
        // skip whitespace before '='
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let value = if j < bytes.len() && bytes[j] == b'=' {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let quote = bytes[j];
                j += 1;
                let vstart = j;
                while j < bytes.len() && bytes[j] != quote {
                    j += 1;
                }
                let v = decode_entities_in(&s[vstart..j], false);
                if j < bytes.len() {
                    j += 1; // closing quote
                }
                v
            } else {
                let vstart = j;
                while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                    j += 1;
                }
                decode_entities_in(&s[vstart..j], false)
            }
        } else {
            String::new()
        };
        i = j;
        // duplicate attribute: first wins (spec behavior)
        if !attrs.iter().any(|(k, _)| *k == name) {
            attrs.push((name, value));
        }
    }
}

// ---------------------------------------------------------------- tree builder

/// Tag names that auto-close an open element of the same/related name.
fn implied_end_on_open(open: &str, incoming: &str) -> bool {
    match incoming {
        "li" => open == "li",
        "dt" | "dd" => open == "dt" || open == "dd",
        // a new row ends the open cell and the open row
        "tr" => matches!(open, "tr" | "td" | "th"),
        "td" | "th" => open == "td" || open == "th",
        // a table section ends an open row or cell
        "tbody" | "tfoot" | "thead" => matches!(open, "td" | "th" | "tr"),
        // an anchor does not nest directly in an anchor
        "a" => open == "a",
        // a heading does not nest in a heading (and still closes a `p`)
        s if is_heading(s) => open == "p" || is_heading(open),
        "option" => open == "option",
        // an option group ends the open option
        "optgroup" => open == "option",
        s if P_CLOSERS.contains(&s) => open == "p",
        _ => false,
    }
}

/// Build a DOM from an HTML string.
pub fn parse_document(html: &str) -> NodeRef {
    let doc = Node::new(NodeKind::Document);
    build_into(&doc, html);
    doc
}

/// Build nodes for innerHTML-style fragment insertion; returns top-level nodes.
pub fn parse_fragment(html: &str) -> Vec<NodeRef> {
    let container = Node::element("__fragment");
    build_into(&container, html);
    let children = std::mem::take(&mut container.borrow_mut().children);
    children
}

/// Spec input preprocessing: `\r\n` and a lone `\r` are newlines too. Borrows
/// the input untouched when it has no `\r`.
fn normalize_newlines(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.contains('\r') {
        return std::borrow::Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

fn build_into(root: &NodeRef, html: &str) {
    // Input preprocessing (spec): every newline is `\n` before tokenizing.
    let html = normalize_newlines(html);
    let tokens = Tokenizer::new(&html).run();
    Builder::new(root).run(tokens)
}

/// Start tags that belong in the `head`. Before any body content they go into
/// the `head`, creating it if the document has none yet.
const HEAD_TAGS: &[&str] = &[
    "title", "base", "basefont", "bgsound", "link", "meta", "style", "script", "noscript",
    "template",
];

/// Maximum number of nested elements. Consumers recurse over the tree, so the
/// builder refuses to nest deeper: a start tag past the limit is dropped along
/// with its end tag, and the rest of the document is unaffected.
const MAX_DEPTH: usize = 512;

/// Stack-based tree construction. `stack[0]` is the root and is never popped.
///
/// Every Document, even an empty one, ends up as `html` with a `head` and a
/// `body` under it, both possibly empty, so `html` is its single element child
/// and nothing else is ever a direct child of the Document but the doctype,
/// comments and whitespace outside `html`. The elements are created where the
/// source puts them — on the first content that belongs in them, or at the end
/// of the input at the latest — so a comment between `</head>` and `<body>`
/// stays between them. Which phase a document is in is not stored: it follows
/// from whether `html`/`head`/`body` exist and are still on the stack. A
/// fragment (root `__fragment`) implies nothing; its nodes are the fragment's
/// top level.
struct Builder {
    stack: Vec<NodeRef>,
    document: bool,
    html: Option<NodeRef>,
    head: Option<NodeRef>,
    body: Option<NodeRef>,
    /// `</html>` was seen: whitespace and comments now go to the Document.
    after_html: bool,
    /// Start tags dropped for nesting past `MAX_DEPTH`, innermost last.
    dropped: Vec<String>,
}

impl Builder {
    fn new(root: &NodeRef) -> Self {
        Builder {
            stack: vec![root.clone()],
            document: matches!(root.borrow().kind, NodeKind::Document),
            html: None,
            head: None,
            body: None,
            after_html: false,
            dropped: Vec::new(),
        }
    }

    fn run(mut self, tokens: Vec<Token>) {
        for token in tokens {
            match token {
                Token::Text(text) => self.insert_text(&text),
                Token::Comment(text) => self.insert_comment(text),
                Token::Doctype => {
                    let doctype = Node::new(NodeKind::Doctype("html".into()));
                    append_child(&self.stack[0], doctype);
                }
                Token::StartTag {
                    name,
                    attrs,
                    self_closing,
                } => self.start_tag(name, attrs, self_closing),
                Token::EndTag(name) => self.end_tag(name),
            }
        }
        // Every document ends as `html` with a `head` and a `body` under it,
        // empty or not — as in every browser. A fragment implies nothing.
        if self.document {
            self.ensure_body();
        }
    }

    fn top(&self) -> NodeRef {
        self.stack.last().unwrap().clone()
    }

    /// `el` is the insertion point, or an ancestor of it.
    fn is_open(&self, el: &NodeRef) -> bool {
        self.stack.iter().any(|n| Rc::ptr_eq(n, el))
    }

    /// The insertion point is the Document, or the implied `html` or `head`
    /// element itself — not an element open inside them: content arriving here
    /// is body content. (`body` does not count: everything goes into it.)
    fn at_implied_element(&self) -> bool {
        if self.stack.len() == 1 {
            return true;
        }
        let top = self.top();
        [&self.html, &self.head]
            .iter()
            .any(|el| el.as_ref().is_some_and(|el| Rc::ptr_eq(el, &top)))
    }

    /// Make `el` the insertion point. `el` is the `html` element or a child
    /// of it, so this closes whatever is open: the stack is the root, `html`,
    /// `el`.
    fn open(&mut self, el: NodeRef) {
        let html = self.html.clone().expect("html element");
        self.stack.truncate(1);
        self.stack.push(html);
        self.stack.push(el);
        self.dropped.clear();
    }

    fn ensure_html(&mut self) -> NodeRef {
        if let Some(html) = &self.html {
            return html.clone();
        }
        let html = Node::element("html");
        append_child(&self.stack[0], html.clone());
        self.html = Some(html.clone());
        self.stack.push(html.clone());
        html
    }

    /// The `body` element. A document always has one, right after its `head`,
    /// so the `head` is created first if the document has none yet.
    fn body_element(&mut self) -> NodeRef {
        if self.body.is_none() {
            let html = self.ensure_html();
            self.ensure_head();
            let body = Node::element("body");
            append_child(&html, body.clone());
            self.body = Some(body.clone());
        }
        self.body.clone().expect("body element")
    }

    /// Make the `body` the insertion point, creating it (after the `head`) if
    /// there is none yet.
    fn ensure_body(&mut self) {
        if self.body.as_ref().is_some_and(|b| self.is_open(b)) {
            return;
        }
        self.after_html = false;
        let body = self.body_element();
        self.open(body);
    }

    /// Create the `head` right under the `html` and make it the insertion
    /// point. An existing `head` is left alone: once `</head>` closed it, a
    /// late head-only element goes to the current node instead, as in the spec.
    fn ensure_head(&mut self) -> NodeRef {
        if let Some(head) = &self.head {
            return head.clone();
        }
        let html = self.ensure_html();
        let head = Node::element("head");
        append_child(&html, head.clone());
        self.head = Some(head.clone());
        self.open(head.clone());
        head
    }

    fn insert_text(&mut self, text: &str) {
        if self.document {
            if text.bytes().all(|b| b.is_ascii_whitespace()) {
                // Whitespace before the head/body exists is dropped rather
                // than left as a child of the Document; after `</html>` it
                // becomes one, as in the spec.
                if self.after_html {
                    append_text(&self.stack[0], text);
                } else if self.html.is_some() && (self.head.is_some() || self.body.is_some()) {
                    append_text(&self.top(), text);
                }
                return;
            }
            // text inside an open element (a `title`, a `script`, ...) is its
            // content even above the `body`
            if self.at_implied_element() {
                self.ensure_body();
            }
        }
        let top = self.top();
        append_text(&top, text);
    }

    fn insert_comment(&mut self, text: String) {
        // Before `html` and after `</html>` a comment belongs to the Document.
        let target = if self.document && (self.html.is_none() || self.after_html) {
            self.stack[0].clone()
        } else {
            self.top()
        };
        append_child(&target, Node::new(NodeKind::Comment(text)));
    }

    fn start_tag(&mut self, name: String, attrs: Vec<(String, String)>, self_closing: bool) {
        if self.document {
            match name.as_str() {
                // an explicit tag is the element the builder would have implied
                "html" => {
                    let html = self.ensure_html();
                    merge_attributes(&html, attrs);
                    return;
                }
                "head" if self.body.is_none() => {
                    let head = self.ensure_head();
                    merge_attributes(&head, attrs);
                    return;
                }
                "body" => {
                    self.ensure_body();
                    merge_attributes(self.body.as_ref().expect("body element"), attrs);
                    return;
                }
                _ => {}
            }
            self.ensure_html();
            if self.body.is_none() && HEAD_TAGS.contains(&name.as_str()) {
                self.ensure_head();
            } else {
                self.ensure_body();
            }
        }
        self.insert_element(name, attrs, self_closing);
    }

    fn end_tag(&mut self, name: String) {
        if self.document {
            match name.as_str() {
                "html" => {
                    self.ensure_html();
                    if self.body.is_some() {
                        self.open(self.html.clone().expect("html element"));
                    }
                    self.after_html = true;
                    return;
                }
                "head" if self.body.is_none() => {
                    self.ensure_head();
                    self.open(self.html.clone().expect("html element"));
                    return;
                }
                "body" => {
                    self.ensure_body();
                    self.open(self.html.clone().expect("html element"));
                    return;
                }
                _ => {}
            }
            if self.at_implied_element() {
                self.ensure_body();
            }
        }
        // pop-to-match; ignore unmatched end tags
        let open = self
            .stack
            .iter()
            .rposition(|n| uf_dom::tag_name(n) == name)
            .filter(|depth| *depth > 0);
        if open.is_some() {
            // anything dropped for nesting sits inside the element closing now
            self.dropped.clear();
        } else if let Some(i) = self.dropped.iter().rposition(|d| *d == name) {
            // the end tag of a dropped element closes nothing real
            self.dropped.truncate(i);
            return;
        }
        match (name.as_str(), open) {
            // `</br>` is a `<br>`
            ("br", _) => {
                self.insert_element("br".into(), Vec::new(), false);
            }
            // `</p>` with no open `p` inserts an empty one
            ("p", None) => self.insert_empty("p"),
            (_, Some(depth)) => self.stack.truncate(depth),
            _ => {}
        }
    }

    /// Insert an element and close it again at once.
    fn insert_empty(&mut self, name: &str) {
        if let Some(el) = self.insert_element(name.to_string(), Vec::new(), false) {
            if self.stack.last().is_some_and(|top| Rc::ptr_eq(top, &el)) {
                self.stack.pop();
            }
        }
    }

    /// Insert an element at the insertion point, closing what its start tag
    /// implies, and push it unless it cannot have content. Returns the element,
    /// or None if it was dropped for nesting past `MAX_DEPTH`.
    fn insert_element(
        &mut self,
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    ) -> Option<NodeRef> {
        // implied end tags
        while let Some(top) = self.stack.last() {
            let open = uf_dom::tag_name(top);
            if !implied_end_on_open(&open, &name) {
                break;
            }
            self.stack.pop();
            // anything dropped for nesting was inside the element just closed
            self.dropped.clear();
        }
        // a row straight inside a table goes into an implied <tbody>
        let row = name == "tr" && uf_dom::tag_name(&self.top()) == "table";
        let needed = if row { 2 } else { 1 };
        if self.stack.len() - 1 + needed > MAX_DEPTH {
            // only an element with an end tag has to be remembered, so that
            // the end tag pops nothing
            if !(self_closing || VOID_TAGS.contains(&name.as_str())) {
                self.dropped.push(name);
            }
            return None;
        }
        if row {
            let tbody = Node::element("tbody");
            append_child(&self.top(), tbody.clone());
            self.stack.push(tbody);
        }
        let el = Node::new(NodeKind::Element(ElementData {
            name: name.clone(),
            attributes: attrs,
        }));
        let top = self.top();
        append_child(&top, el.clone());
        if self_closing || VOID_TAGS.contains(&name.as_str()) {
            // do not push
        } else {
            self.stack.push(el.clone());
        }
        Some(el)
    }
}

/// Attributes of an explicit `<html>`/`<head>`/`<body>` tag land on the
/// element the builder already implied; an attribute already set is kept.
fn merge_attributes(el: &NodeRef, attrs: Vec<(String, String)>) {
    let mut node = el.borrow_mut();
    let NodeKind::Element(e) = &mut node.kind else {
        return;
    };
    for (name, value) in attrs {
        if e.attr(&name).is_none() {
            e.attributes.push((name, value));
        }
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use uf_dom::{find_by_tag, tag_name, walk};

    fn doc_tree(html: &str) -> NodeRef {
        parse_document(html)
    }

    fn element_names(root: &NodeRef) -> Vec<String> {
        walk(root)
            .iter()
            .filter(|n| uf_dom::is_element(n))
            .map(tag_name)
            .collect()
    }

    /// `tag_name` of a node's direct children: elements by name, the rest as
    /// `#text` / `#comment` / `#doctype`.
    fn child_tags(node: &NodeRef) -> Vec<String> {
        node.borrow().children.iter().map(tag_name).collect()
    }

    /// Elements on the longest chain below `root`, which is not counted.
    /// Iterative on purpose: the point of the limit is that deep trees must
    /// not need recursion.
    fn max_depth(root: &NodeRef) -> usize {
        let mut max = 0;
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((node, depth)) = stack.pop() {
            let children = node.borrow().children.clone();
            for child in children.iter().filter(|c| uf_dom::is_element(c)) {
                max = max.max(depth + 1);
                stack.push((child.clone(), depth + 1));
            }
        }
        max
    }

    #[test]
    fn basic_structure() {
        let doc = doc_tree("<html><body><h1>Title</h1><p>Hello</p></body></html>");
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "h1", "p"]);
    }

    #[test]
    fn attributes_quoted_unquoted_empty() {
        let doc = doc_tree(r#"<div id=a class="box big" disabled data-x='1 &amp; 2'>x</div>"#);
        let div = find_by_tag(&doc, "div").unwrap();
        let e = uf_dom::element_data(&div).unwrap();
        assert_eq!(e.attr("id"), Some("a"));
        assert_eq!(e.attr("class"), Some("box big"));
        assert_eq!(e.attr("disabled"), Some(""));
        assert_eq!(e.attr("data-x"), Some("1 & 2"));
    }

    #[test]
    fn duplicate_attribute_first_wins() {
        let doc = doc_tree(r#"<p class="one" class="two">t</p>"#);
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(uf_dom::element_data(&p).unwrap().attr("class"), Some("one"));
    }

    #[test]
    fn void_elements_do_not_nest() {
        let doc = doc_tree("<p>a<br>b<img src=x>c</p>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "p", "br", "img"]
        );
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(p.borrow().children.len(), 5); // text, br, text, img, text
    }

    #[test]
    fn paragraph_auto_close_on_block() {
        let doc = doc_tree("<p>one<p>two<div>three</div>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "p", "p", "div"]
        );
    }

    #[test]
    fn list_items_close_each_other() {
        let doc = doc_tree("<ul><li>a<li>b<li>c</ul>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "ul", "li", "li", "li"]
        );
        let ul = find_by_tag(&doc, "ul").unwrap();
        assert_eq!(ul.borrow().children.len(), 3);
    }

    #[test]
    fn pop_to_match_on_close() {
        let doc = doc_tree("<div><b>bold</div>after");
        // </div> pops both b and div; "after" lands at top level
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "b"]
        );
    }

    #[test]
    fn unmatched_end_tag_ignored() {
        let doc = doc_tree("<p>text</span> more");
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "p"]);
    }

    #[test]
    fn entities_named_numeric_hex() {
        let doc = doc_tree("<p>a &amp; b &#65; &#x42; &copy; &unknown; &lt</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        let kind = p.borrow().children[0].borrow().kind.clone();
        assert_eq!(
            kind,
            NodeKind::Text("a & b A B \u{00a9} &unknown; <".into())
        );
    }

    #[test]
    fn numeric_references_use_windows1252_table() {
        // one entry per value 0x80..=0x9F; a value Windows-1252 has no
        // character for stays the control it is
        let expected = "\u{20AC}\u{0081}\u{201A}\u{0192}\u{201E}\u{2026}\u{2020}\u{2021}\
            \u{02C6}\u{2030}\u{0160}\u{2039}\u{0152}\u{008D}\u{017D}\u{008F}\
            \u{0090}\u{2018}\u{2019}\u{201C}\u{201D}\u{2022}\u{2013}\u{2014}\
            \u{02DC}\u{2122}\u{0161}\u{203A}\u{0153}\u{009D}\u{017E}\u{0178}";
        let input: String = (0x80..=0x9Fu32).map(|n| format!("&#{n};")).collect();
        assert_eq!(decode_entities(&input), expected);
        // the ones that show up in real-world content
        assert_eq!(decode_entities("&#150; &#146;"), "\u{2013} \u{2019}");
        assert_eq!(decode_entities("&#x96; &#x85;"), "\u{2013} \u{2026}");
    }

    #[test]
    fn numeric_references_invalid_become_replacement_char() {
        let fffd = "\u{FFFD}";
        let many = format!("{fffd} {fffd} {fffd} {fffd} {fffd}");
        assert_eq!(
            decode_entities("&#0; &#xD800; &#xDFFF; &#x110000; &#1114112;"),
            many
        );
        // a number too large for a u32 is still one replacement character
        assert_eq!(decode_entities("&#99999999999999999999;"), fffd);
        // valid edge values are kept (a reference to CR is not an input newline)
        assert_eq!(
            decode_entities("&#x10FFFF; &#13; &#1;"),
            "\u{10FFFF} \r \u{1}"
        );
        // no digits at all: literal text
        assert_eq!(decode_entities("&#; &#x; &#"), "&#; &#x; &#");
    }

    #[test]
    fn numeric_references_without_semicolon() {
        assert_eq!(decode_entities("&#65"), "A");
        assert_eq!(decode_entities("&#65bc &#x41z"), "Abc Az");
        assert_eq!(decode_entities_in("&#65=", false), "A=");
        // the digits decide where the reference ends
        assert_eq!(decode_entities("&#1234"), "\u{4D2}");
        // in a document, in text and in an attribute value
        let doc = doc_tree("<p title=\"a&#65b\">&#150;x</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(uf_dom::attr(&p, "title"), Some("aAb".into()));
        let kind = p.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("\u{2013}x".into()));
    }

    #[test]
    fn comments_preserved() {
        let doc = doc_tree("<!-- hello --><p>x</p>");
        let has_comment = walk(&doc)
            .iter()
            .any(|n| matches!(&n.borrow().kind, NodeKind::Comment(c) if c == " hello "));
        assert!(has_comment);
    }

    #[test]
    fn comment_after_text() {
        // text before a comment stays text, the comment is only the comment,
        // and nothing after it is skipped (multi-byte text used to panic here)
        for (before, comment, after) in [
            ("abc", " c ", "d"),
            ("ab\u{4e2d}", " e ", "f"),
            (" \n", "", "!"),
        ] {
            let html = format!("<p>{before}<!--{comment}-->{after}</p>");
            let doc = doc_tree(&html);
            let p = find_by_tag(&doc, "p").unwrap();
            assert_eq!(
                child_tags(&p),
                vec!["#text", "#comment", "#text"],
                "{html:?}"
            );
            let children = p.borrow().children.clone();
            assert_eq!(children[0].borrow().kind, NodeKind::Text(before.into()));
            assert_eq!(children[1].borrow().kind, NodeKind::Comment(comment.into()));
            assert_eq!(children[2].borrow().kind, NodeKind::Text(after.into()));
        }
    }

    #[test]
    fn script_raw_text_keeps_angle_brackets() {
        let doc = doc_tree("<script>if (a < b && c > d) { x(); }</script><p>after</p>");
        let script = find_by_tag(&doc, "script").unwrap();
        let kind = script.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("if (a < b && c > d) { x(); }".into()));
        // <script> before any body content belongs to the implied <head>
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "script", "body", "p"]
        );
    }

    #[test]
    fn style_raw_text() {
        let doc = doc_tree("<style>p > a { color: red; }</style>");
        let style = find_by_tag(&doc, "style").unwrap();
        let kind = style.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("p > a { color: red; }".into()));
    }

    #[test]
    fn rcdata_decodes_entities_but_has_no_tags() {
        let doc = doc_tree(
            "<textarea>a &amp; &lt;b&gt; &#65;<i>x</i></textarea><title>T &copy; U</title>",
        );
        let textarea = find_by_tag(&doc, "textarea").unwrap();
        let kind = textarea.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("a & <b> A<i>x</i>".into()));
        let title = find_by_tag(&doc, "title").unwrap();
        let kind = title.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("T \u{00a9} U".into()));
        // `<i>` was text, never an element
        assert!(find_by_tag(&doc, "i").is_none());
    }

    #[test]
    fn raw_text_stays_raw() {
        let doc = doc_tree("<script>if (a &lt; b) x();</script><xmp>&amp;</xmp>");
        let script = find_by_tag(&doc, "script").unwrap();
        let kind = script.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("if (a &lt; b) x();".into()));
        let xmp = find_by_tag(&doc, "xmp").unwrap();
        let kind = xmp.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("&amp;".into()));
    }

    #[test]
    fn cdata_content_is_text() {
        let doc = doc_tree("<div><![CDATA[x < y & z]]>tail</div>");
        let div = find_by_tag(&doc, "div").unwrap();
        assert_eq!(div.borrow().children.len(), 1);
        let kind = div.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("x < y & ztail".into()));
    }

    #[test]
    fn newlines_normalized_before_tokenizing() {
        // CRLF and a lone CR are newlines: a tag split by either still parses
        let doc = doc_tree("<pre>a\r\nb\rc\nd</pre><div\r\nid=x>text</div>");
        let pre = find_by_tag(&doc, "pre").unwrap();
        let kind = pre.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("a\nb\nc\nd".into()));
        let div = find_by_tag(&doc, "div").unwrap();
        assert_eq!(uf_dom::element_data(&div).unwrap().attr("id"), Some("x"));
        // a character reference to CR is not an input newline and is kept
        assert_eq!(decode_entities("&#13;&#xD;"), "\r\r");
        // fragments take the same path
        let nodes = parse_fragment("<p>a\r\nb</p>");
        let p = &nodes[0];
        let kind = p.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("a\nb".into()));
    }

    #[test]
    fn doctype_captured() {
        let doc = doc_tree("<!DOCTYPE html><html></html>");
        assert!(walk(&doc)
            .iter()
            .any(|n| matches!(n.borrow().kind, NodeKind::Doctype(_))));
    }

    #[test]
    fn implied_html_head_and_body() {
        // Without <html>/<head>/<body> the document still gets them, so a
        // consumer of the Document's single element child sees every element,
        // not only the first — and bare text is not lost either.
        let doc = doc_tree("<div>a</div><div>b</div><p>c</p>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "div", "p"]
        );
        assert_eq!(child_tags(&doc), vec!["html"]);
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let head = find_by_tag(&doc, "head").unwrap();
        assert!(head.borrow().children.is_empty());
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div", "div", "p"]);

        let doc = doc_tree("Hello");
        assert_eq!(element_names(&doc), vec!["html", "head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        let kind = body.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("Hello".into()));
    }

    #[test]
    fn head_and_body_always_present() {
        // both may be empty, and `head` always comes before `body`
        for html in [
            "<html>",
            "<html></html>",
            "<head></head>",
            "<body></body>",
            "</body>",
        ] {
            let doc = doc_tree(html);
            assert_eq!(child_tags(&doc), vec!["html"], "{html:?}");
            let root = find_by_tag(&doc, "html").unwrap();
            assert_eq!(child_tags(&root), vec!["head", "body"], "{html:?}");
            let head = find_by_tag(&doc, "head").unwrap();
            assert!(head.borrow().children.is_empty(), "{html:?}");
            let body = find_by_tag(&doc, "body").unwrap();
            assert!(body.borrow().children.is_empty(), "{html:?}");
        }
        // head-only content still leaves an (empty) body
        let doc = doc_tree("<title>T</title>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        // created where the source puts them rather than up front, so
        // comments around them stay where they are
        let doc = doc_tree("<html><!--a--><head></head><!--b--><p>x</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(
            child_tags(&html),
            vec!["#comment", "head", "#comment", "body"]
        );
        // a fragment never gets them
        let nodes = parse_fragment("<div>");
        assert_eq!(nodes.len(), 1);
        assert_eq!(tag_name(&nodes[0]), "div");
    }

    #[test]
    fn empty_documents_still_have_html_head_body() {
        // `html` is not created by content alone: a document without a single
        // content token still ends as html > (head, body)
        for html in ["", "  ", "\n", "<!DOCTYPE html>", "<!--c-->"] {
            let doc = doc_tree(html);
            let elements = uf_dom::child_elements(&doc);
            assert_eq!(elements.len(), 1, "{html:?}");
            assert_eq!(tag_name(&elements[0]), "html", "{html:?}");
            assert_eq!(child_tags(&elements[0]), vec!["head", "body"], "{html:?}");
            let head = find_by_tag(&doc, "head").unwrap();
            assert!(head.borrow().children.is_empty(), "{html:?}");
            let body = find_by_tag(&doc, "body").unwrap();
            assert!(body.borrow().children.is_empty(), "{html:?}");
        }
        // whatever came before `html` stays on the Document, in order
        let doc = doc_tree("\n<!DOCTYPE html>\n<!--c-->\n");
        assert_eq!(child_tags(&doc), vec!["#doctype", "#comment", "html"]);
        // a fragment implies nothing, ever
        for html in ["", "  ", "<!DOCTYPE html>", "<!--c-->"] {
            let nodes = parse_fragment(html);
            assert!(
                nodes
                    .iter()
                    .all(|n| walk(n).iter().all(|m| !uf_dom::is_element(m))),
                "{html:?}"
            );
        }
    }

    #[test]
    fn implied_head() {
        let doc = doc_tree("<title>T</title><p>p</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let head = find_by_tag(&doc, "head").unwrap();
        assert_eq!(child_tags(&head), vec!["title"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p"]);
    }

    #[test]
    fn head_element_content_stays_inside_it() {
        let doc = doc_tree(
            "<title>T &amp; U</title><style>p { }</style><meta charset=\"utf-8\"><p>body</p>",
        );
        let head = find_by_tag(&doc, "head").unwrap();
        assert_eq!(child_tags(&head), vec!["title", "style", "meta"]);
        let title = find_by_tag(&doc, "title").unwrap();
        let kind = title.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("T & U".into()));
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p"]);
    }

    #[test]
    fn explicit_document_and_merged_attributes() {
        let doc = doc_tree(
            "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>T</title>\
             </head><body class=\"x\"><p>Hi</p></body></html>",
        );
        assert_eq!(child_tags(&doc), vec!["#doctype", "html"]);
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "meta", "title", "body", "p"]
        );
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(uf_dom::attr(&html, "lang"), Some("en".into()));
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(uf_dom::attr(&body, "class"), Some("x".into()));
        assert_eq!(child_tags(&body), vec!["p"]);

        // explicit tags arriving after the elements were implied are merged
        let doc = doc_tree("<p>a</p><html lang=\"en\" id=\"root\"><body class=\"x\">");
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "p"]);
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(uf_dom::attr(&html, "lang"), Some("en".into()));
        assert_eq!(uf_dom::attr(&html, "id"), Some("root".into()));
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(uf_dom::attr(&body, "class"), Some("x".into()));
    }

    #[test]
    fn content_after_body_end_tag_goes_into_body() {
        let doc = doc_tree("<html><body><p>a</p></body><p>b</p></html>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "p"]);
    }

    #[test]
    fn head_and_body_end_tags_pop_back_to_html() {
        let doc = doc_tree("<html><head><title>T</title></head><!--c--><p>a</p></body><p>b</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "#comment", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "p"]);
    }

    #[test]
    fn whitespace_before_head_and_body_is_dropped() {
        let doc = doc_tree("\n  <!DOCTYPE html>\n  <!-- top -->\n  <div>x</div>\n  ");
        // the Document only ever gets the doctype, leading comments and `html`
        assert_eq!(child_tags(&doc), vec!["#doctype", "#comment", "html"]);
        let html = find_by_tag(&doc, "html").unwrap();
        // the whitespace before them is dropped, the (empty) head is not
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        // whitespace inside the body is kept
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div", "#text"]);
    }

    #[test]
    fn whitespace_in_and_after_head_is_kept() {
        let doc = doc_tree("<title>T</title>\n<meta charset=\"x\">\n</head>\n<p>p</p>");
        let head = find_by_tag(&doc, "head").unwrap();
        assert_eq!(child_tags(&head), vec!["title", "#text", "meta", "#text"]);
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "#text", "body"]);
    }

    #[test]
    fn after_html_end_tag() {
        // content after </html> is still body content
        let doc = doc_tree("<html><body><p>a</p></body></html><p>b</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "p"]);
        // but trailing whitespace and comments go to the Document
        let doc = doc_tree("<html><body>x</body></html>\n<!-- after -->");
        assert_eq!(child_tags(&doc), vec!["html", "#text", "#comment"]);
    }

    #[test]
    fn fragments_have_no_implied_elements() {
        let names = |nodes: &[NodeRef]| -> Vec<String> { nodes.iter().map(tag_name).collect() };
        assert_eq!(
            names(&parse_fragment("<div>a</div><div>b</div><p>c</p>")),
            vec!["div", "div", "p"]
        );
        let nodes = parse_fragment("Hello");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].borrow().kind, NodeKind::Text("Hello".into()));
        assert_eq!(
            names(&parse_fragment(
                "<title>T</title><meta charset=\"x\"><p>p</p>"
            )),
            vec!["title", "meta", "p"]
        );
        // <html>/<head>/<body> are ordinary elements in a fragment
        assert_eq!(
            names(&parse_fragment("<html><body><p>x</p></body></html>")),
            vec!["html"]
        );
    }

    #[test]
    fn uppercase_tags_lowered() {
        let doc = doc_tree("<DIV CLASS=\"X\"><P>Hi</P></DIV>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "p"]
        );
    }

    #[test]
    fn self_closing_non_void() {
        let doc = doc_tree("<div><span/>tail</div>");
        let div = find_by_tag(&doc, "div").unwrap();
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "span"]
        );
        assert_eq!(div.borrow().children.len(), 2);
    }

    #[test]
    fn text_coalesced_across_tokens() {
        let doc = doc_tree("<p>hello <b>x</b> world</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        // children: text("hello "), b, text(" world")
        assert_eq!(p.borrow().children.len(), 3);
        let kind = p.borrow().children[2].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text(" world".into()));
    }

    #[test]
    fn fragment_parse() {
        let nodes = parse_fragment("a<b>b</b><i>c</i>");
        assert_eq!(nodes.len(), 3);
    }

    #[test]
    fn lone_lt_is_text() {
        let doc = doc_tree("<p>3 < 5 and a< b</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        let all_text: String = p
            .borrow()
            .children
            .iter()
            .filter_map(|c| match &c.borrow().kind {
                NodeKind::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(all_text, "3 < 5 and a< b");
    }

    #[test]
    fn unterminated_raw_text_takes_rest() {
        let doc = doc_tree("<script>var x = 1;");
        let script = find_by_tag(&doc, "script").unwrap();
        let kids = script.borrow().children.len();
        assert_eq!(kids, 1);
    }

    #[test]
    fn table_rows() {
        let doc = doc_tree("<table><tr><td>a<td>b<tr><td>c</table>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "tbody", "tr", "td", "td", "tr", "td"]
        );
    }

    #[test]
    fn table_row_closes_open_cell() {
        // the second row is a sibling of the first, not nested in its cell
        let doc = doc_tree("<table><tr><td>a<tr><td>b</table>");
        let tbody = find_by_tag(&doc, "tbody").unwrap();
        let rows = uf_dom::child_elements(&tbody);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(child_tags(row), vec!["td"]);
        }
    }

    #[test]
    fn implied_tbody_wraps_rows_directly_in_table() {
        let doc = doc_tree("<table><tr><td>a</td></tr><tr><td>b</td></tr></table>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "tbody", "tr", "td", "tr", "td"]
        );
        // a row inside a table section is not wrapped again
        let doc = doc_tree("<table><thead><tr><td>h</table>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "thead", "tr", "td"]
        );
        // a table section ends the open row and cell
        let doc = doc_tree("<table><thead><tr><td>a<tbody><tr><td>b");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "thead", "tr", "td", "tbody", "tr", "td"]
        );
        // fragments get it too
        let nodes = parse_fragment("<table><tr><td>x");
        assert_eq!(element_names(&nodes[0]), vec!["table", "tbody", "tr", "td"]);
    }

    #[test]
    fn headings_close_open_heading() {
        let doc = doc_tree("<h1>a<h2>b<h3>c");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "h1", "h2", "h3"]
        );
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["h1", "h2", "h3"]);
        // a heading still closes an open paragraph
        let doc = doc_tree("<p>a<h1>b</h1>");
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "h1"]);
    }

    #[test]
    fn anchor_closes_open_anchor() {
        let doc = doc_tree("<a href=\"1\">x<a href=\"2\">y");
        let body = find_by_tag(&doc, "body").unwrap();
        let links = uf_dom::child_elements(&body);
        assert_eq!(links.len(), 2);
        assert_eq!(uf_dom::attr(&links[0], "href"), Some("1".into()));
        assert_eq!(uf_dom::attr(&links[1], "href"), Some("2".into()));
    }

    #[test]
    fn more_tags_close_open_paragraph() {
        for tag in ["center", "summary", "search", "listing", "plaintext", "xmp"] {
            let doc = doc_tree(&format!("<p>a<{tag}>b"));
            let body = find_by_tag(&doc, "body").unwrap();
            assert_eq!(
                child_tags(&body),
                vec!["p", tag],
                "<{tag}> must close the <p>"
            );
        }
    }

    #[test]
    fn option_group_closes_open_option() {
        let doc = doc_tree("<select><option>a<optgroup label=\"g\"><option>b</select>");
        let select = find_by_tag(&doc, "select").unwrap();
        assert_eq!(child_tags(&select), vec!["option", "optgroup"]);
        let optgroup = find_by_tag(&doc, "optgroup").unwrap();
        assert_eq!(child_tags(&optgroup), vec!["option"]);
    }

    #[test]
    fn end_br_is_a_br() {
        let doc = doc_tree("<p>a</br>b</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(child_tags(&p), vec!["#text", "br", "#text"]);
        assert_eq!(
            p.borrow().children[1].borrow().kind.clone(),
            NodeKind::Element(ElementData::new("br"))
        );
        // `</br>` never closes anything
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "p", "br"]);
    }

    #[test]
    fn end_p_without_open_p_inserts_empty_p() {
        let doc = doc_tree("<div></p>x</div>");
        let div = find_by_tag(&doc, "div").unwrap();
        // the paragraph is empty: what follows is not inside it
        assert_eq!(child_tags(&div), vec!["p", "#text"]);
        let p = find_by_tag(&doc, "p").unwrap();
        assert!(p.borrow().children.is_empty());
        // before the body, it starts the body
        let doc = doc_tree("</p><p>a</p>");
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "p"]);
        // an open `p` is closed as usual
        let doc = doc_tree("<p>a</p>b");
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "#text"]);
    }

    #[test]
    fn nesting_depth_is_limited() {
        let doc = doc_tree(&"<div>".repeat(50_000));
        assert_eq!(max_depth(&doc), MAX_DEPTH);

        // what follows the over-deep part is unaffected: the end tags of the
        // dropped elements pop nothing
        let html = format!(
            "{}{}<p>after</p>",
            "<div>".repeat(600),
            "</div>".repeat(600)
        );
        let doc = doc_tree(&html);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div", "p"]);

        // content of a dropped element goes to its deepest real ancestor
        let html = format!("{}tail{}", "<div>".repeat(520), "</div>".repeat(520));
        let doc = doc_tree(&html);
        let mut node = find_by_tag(&doc, "body").unwrap();
        while let Some(child) = uf_dom::child_elements(&node).into_iter().next() {
            node = child;
        }
        assert_eq!(child_tags(&node), vec!["#text"]);
        assert_eq!(max_depth(&doc), MAX_DEPTH);

        // end tags inside the dropped part match their own element
        let html = format!(
            "{}<span></span><b></b>{}",
            "<div>".repeat(520),
            "</div>".repeat(520)
        );
        let doc = doc_tree(&html);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div"]);
        assert!(find_by_tag(&doc, "span").is_none());

        // fragments are limited the same way
        let nodes = parse_fragment(&"<i>".repeat(5_000));
        assert_eq!(nodes.len(), 1);
        assert_eq!(max_depth(&nodes[0]) + 1, MAX_DEPTH);
    }

    /// xorshift64* with a fixed seed, so a failure reproduces.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn fuzz_smoke_never_panics() {
        // HTML-ish pieces: balanced and unbalanced tags, attributes, raw text
        // and RCDATA elements, entities, stray `<`, comments, CDATA, unicode
        const PIECES: &[&str] = &[
            "<div>",
            "</div>",
            "<p>",
            "</p>",
            "<a href=\"x\">",
            "</a>",
            "<br>",
            "</br>",
            "<img src=x>",
            "<table>",
            "<tr>",
            "<td>",
            "</table>",
            "<tbody>",
            "<ul>",
            "<li>",
            "</li>",
            "<b>",
            "</b>",
            "<script>",
            "</script>",
            "<style>",
            "</style>",
            "<title>",
            "</title>",
            "<textarea>",
            "</textarea>",
            "<pre>",
            "</pre>",
            "<html>",
            "</html>",
            "<head>",
            "</head>",
            "<body>",
            "</body>",
            "<!DOCTYPE html>",
            "<!--",
            "-->",
            "<!--c-->",
            "<![CDATA[",
            "]]>",
            "</>",
            "</ ",
            "<",
            ">",
            "<",
            "&amp;",
            "&lt",
            "&#65;",
            "&#x41",
            "&#xZZ;",
            "&#99999999999999999999;",
            "&",
            "&#",
            "&copy",
            "\u{00e9}\u{4e2d}\u{1F600}",
            "text",
            " ",
            "\n",
            "\r\n",
            "\r",
            "\0",
            "<span class='a b' data-x=1&amp;y=2>",
            "<option>",
            "<optgroup>",
            "<h1>",
            "</h1>",
            "<noscript>",
            "</noscript>",
            "<svg>",
            "<math>",
            "<template>",
            "</template>",
            "\"",
            "'",
            "=",
            "/",
            "<xmp>",
            "</xmp>",
            "<plaintext>",
            "<li",
            "<p ",
            "</p ",
            "<div ",
            "<div/",
            "<div /",
            "<a=",
            "<b=\"",
        ];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let start = std::time::Instant::now();
        let mut inputs: Vec<String> = Vec::with_capacity(20_000);
        for _ in 0..20_000 {
            let mut html = String::new();
            for _ in 0..1 + rng.below(24) {
                html.push_str(PIECES[rng.below(PIECES.len())]);
            }
            inputs.push(html);
        }
        // random pieces rarely produce deep or very unbalanced input; these do
        inputs.extend([
            format!("{}{}", "<div>".repeat(2_000), "</div>".repeat(2_000)),
            format!("{}x", "<p>".repeat(2_000)),
            format!("<table>{}", "<tr>".repeat(2_000)),
            "<title>".repeat(1_000),
            format!("{}{}", "&".repeat(5_000), "#x".repeat(500)),
            format!("<!{}", "[".repeat(20)),
            format!("<!--{}", "-".repeat(1_000)),
            format!("<div {}>", "a=".repeat(1_000)),
            format!("<script>{}", "</scr".repeat(500)),
        ]);
        for html in &inputs {
            let doc = parse_document(html);
            assert!(!walk(&doc).is_empty());
            // each tree is walked and dropped here, inside the loop
            for node in parse_fragment(html) {
                assert!(!walk(&node).is_empty());
            }
        }
        // informational: this is a smoke test, so it has to stay quick
        println!("fuzz: {} inputs in {:?}", inputs.len(), start.elapsed());
    }
}
