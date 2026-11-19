//! HTML5 tokenizer + tree builder. Simplified but faithful: spec state machine
//! for tokenization, stack-based tree construction with implied end tags.
//! Not implemented (deliberately): adoption agency, foreign content, table
//! foster parenting, template/shadow DOM.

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
            // find terminator ';'
            if let Some(semi) = input[i..].find(';') {
                let entity = &input[i + 1..i + semi];
                if let Some(rest) = entity.strip_prefix('#') {
                    let cp = if let Some(hex) =
                        rest.strip_prefix('x').or_else(|| rest.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        rest.parse::<u32>().ok()
                    };
                    if let Some(c) = cp.and_then(char::from_u32).filter(|c| *c != '\0') {
                        out.push(c);
                        i += semi + 1;
                        continue;
                    }
                } else if let Some((_, rep)) =
                    NAMED_ENTITIES.iter().find(|(name, _)| *name == entity)
                {
                    out.push_str(rep);
                    i += semi + 1;
                    continue;
                }
            }
            // legacy no-semicolon references
            let after = &input[i + 1..];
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

const RAW_TEXT_TAGS: &[&str] = &["script", "style", "textarea", "title", "xmp", "plaintext"];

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
    "main",
    "menu",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "ul",
];

struct Tokenizer<'a> {
    input: &'a str,
    pos: usize,
    /// When set, consume raw text until `</tag` (script/style/title/...).
    rawtext_until: Option<String>,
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
            if let Some(tag) = self.rawtext_until.clone() {
                self.consume_rawtext(&tag);
                continue;
            }
            match self.rest().find('<') {
                Some(offset) if self.input[self.pos + offset..].starts_with("<!--") => {
                    self.emit_text_before(offset);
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

    fn consume_rawtext(&mut self, tag: &str) {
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
                    self.tokens.push(Token::Text(raw.to_string())); // no entity decode in raw text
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
            self.tokens.push(Token::Text(raw.to_string()));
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
            if head.starts_with("[CDATA[") {
                match rest.find("]]>") {
                    Some(end) => {
                        let inner = rest[idx + 1..idx + 1 + end - 1].to_string(); // strip [ ]... handled below
                        let start = rest[idx + 1..].find("CDATA[").map(|p| idx + 1 + p + 6);
                        if let Some(s) = start {
                            self.tokens
                                .push(Token::Text(rest[s..idx + 1 + end - 2].to_string()));
                        } else {
                            self.tokens.push(Token::Text(inner));
                        }
                        self.pos += end + 3;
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
            if !self_closing && RAW_TEXT_TAGS.contains(&name.as_str()) {
                self.rawtext_until = Some(name.clone());
            }
            self.tokens.push(Token::StartTag {
                name,
                attrs,
                self_closing,
            });
        }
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
        "tr" => open == "tr",
        "td" | "th" => open == "td" || open == "th",
        "option" => open == "option",
        "tbody" | "tfoot" | "thead" => matches!(open, "td" | "th" | "tr"),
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

fn build_into(root: &NodeRef, html: &str) {
    let tokens = Tokenizer::new(html).run();
    // stack of open elements; [0] is `root`
    let mut stack: Vec<NodeRef> = vec![root.clone()];

    for token in tokens {
        match token {
            Token::Text(text) => {
                let top = stack.last().unwrap().clone();
                // Whitespace-only text directly in <html>-ish containers is fine
                // to keep; layout ignores it.
                append_text(&top, &text);
            }
            Token::Comment(c) => {
                let top = stack.last().unwrap().clone();
                append_child(&top, Node::new(NodeKind::Comment(c)));
            }
            Token::Doctype => {
                append_child(
                    &stack[0].clone(),
                    Node::new(NodeKind::Doctype("html".into())),
                );
            }
            Token::StartTag {
                name,
                attrs,
                self_closing,
            } => {
                // implied end tags
                while let Some(top) = stack.last() {
                    let open = uf_dom::tag_name(top);
                    if !implied_end_on_open(&open, &name) {
                        break;
                    }
                    stack.pop();
                }
                let el = Node::new(NodeKind::Element(ElementData {
                    name: name.clone(),
                    attributes: attrs,
                }));
                let top = stack.last().unwrap().clone();
                append_child(&top, el.clone());
                if self_closing || VOID_TAGS.contains(&name.as_str()) {
                    // do not push
                } else {
                    stack.push(el);
                }
            }
            Token::EndTag(name) => {
                // pop-to-match; ignore unmatched end tags
                if let Some(depth) = stack.iter().rposition(|n| uf_dom::tag_name(n) == name) {
                    if depth > 0 {
                        stack.truncate(depth);
                    }
                }
            }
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

    #[test]
    fn basic_structure() {
        let doc = doc_tree("<html><body><h1>Title</h1><p>Hello</p></body></html>");
        assert_eq!(element_names(&doc), vec!["html", "body", "h1", "p"]);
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
        assert_eq!(element_names(&doc), vec!["p", "br", "img"]);
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(p.borrow().children.len(), 5); // text, br, text, img, text
    }

    #[test]
    fn paragraph_auto_close_on_block() {
        let doc = doc_tree("<p>one<p>two<div>three</div>");
        assert_eq!(element_names(&doc), vec!["p", "p", "div"]);
    }

    #[test]
    fn list_items_close_each_other() {
        let doc = doc_tree("<ul><li>a<li>b<li>c</ul>");
        assert_eq!(element_names(&doc), vec!["ul", "li", "li", "li"]);
        let ul = find_by_tag(&doc, "ul").unwrap();
        assert_eq!(ul.borrow().children.len(), 3);
    }

    #[test]
    fn pop_to_match_on_close() {
        let doc = doc_tree("<div><b>bold</div>after");
        // </div> pops both b and div; "after" lands at top level
        assert_eq!(element_names(&doc), vec!["div", "b"]);
    }

    #[test]
    fn unmatched_end_tag_ignored() {
        let doc = doc_tree("<p>text</span> more");
        assert_eq!(element_names(&doc), vec!["p"]);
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
    fn comments_preserved() {
        let doc = doc_tree("<!-- hello --><p>x</p>");
        let has_comment = walk(&doc)
            .iter()
            .any(|n| matches!(&n.borrow().kind, NodeKind::Comment(c) if c == " hello "));
        assert!(has_comment);
    }

    #[test]
    fn script_raw_text_keeps_angle_brackets() {
        let doc = doc_tree("<script>if (a < b && c > d) { x(); }</script><p>after</p>");
        let script = find_by_tag(&doc, "script").unwrap();
        let kind = script.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("if (a < b && c > d) { x(); }".into()));
        assert_eq!(element_names(&doc), vec!["script", "p"]);
    }

    #[test]
    fn style_raw_text() {
        let doc = doc_tree("<style>p > a { color: red; }</style>");
        let style = find_by_tag(&doc, "style").unwrap();
        let kind = style.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("p > a { color: red; }".into()));
    }

    #[test]
    fn doctype_captured() {
        let doc = doc_tree("<!DOCTYPE html><html></html>");
        assert!(walk(&doc)
            .iter()
            .any(|n| matches!(n.borrow().kind, NodeKind::Doctype(_))));
    }

    #[test]
    fn uppercase_tags_lowered() {
        let doc = doc_tree("<DIV CLASS=\"X\"><P>Hi</P></DIV>");
        assert_eq!(element_names(&doc), vec!["div", "p"]);
    }

    #[test]
    fn self_closing_non_void() {
        let doc = doc_tree("<div><span/>tail</div>");
        let div = find_by_tag(&doc, "div").unwrap();
        assert_eq!(element_names(&doc), vec!["div", "span"]);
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
            vec!["table", "tr", "td", "td", "tr", "td"]
        );
    }
}
