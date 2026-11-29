//! JS lexer: the tokens of the ES2020 grammar.
//!
//! The whole source is lexed before the parser runs. Two decisions the
//! grammar leaves to its context are therefore made from what precedes:
//!
//! * `/` starts a regex unless the previous significant token can end an
//!   operand (an identifier, a literal, `)`, `]`, `++`, `--`). After `}` it
//!   starts a regex.
//! * a `}` closing a template's `${` is recognised through the stack of open
//!   brackets, and the template's text is lexed on from there.

use std::fmt::Display;

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Num(f64),
    /// An integer with the `n` suffix: its digits, without the suffix.
    BigInt(String),
    Str(String),
    /// An identifier. Only reserved words are keywords: the contextual ones
    /// (`async`, `await`, `yield`, `let`, `static`, `of`, ...) are
    /// identifiers, which the parser reads in context.
    Ident(String),
    Keyword(Kw),
    Punct(&'static str),
    /// `/pattern/flags`
    Regex(Box<RegexLit>),
    /// One stretch of template text: up to a `${`, or up to the closing
    /// backtick.
    Template(Box<TplChunk>),
    /// `#name`
    PrivateName(String),
    Eof,
}

/// A token, with where it starts and what precedes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: Tok,
    /// 1-based line of the token's first character.
    pub line: u32,
    /// 1-based column of the token's first character, in characters.
    pub col: u32,
    /// A line terminator (or a comment holding one) precedes this token:
    /// what automatic semicolon insertion looks at.
    pub nl_before: bool,
    /// The token uses legacy octal syntax (an octal number or escape): a
    /// SyntaxError in strict mode, which the parser decides.
    pub legacy: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegexLit {
    pub pattern: String,
    pub flags: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TplKind {
    /// `` `text` ``: a template without substitutions
    NoSub,
    /// `` `text${ ``: the text before the first substitution
    Head,
    /// `` }text${ ``: the text between two substitutions
    Middle,
    /// `` }text` ``: the text after the last substitution
    Tail,
}

impl TplKind {
    /// Whether a substitution follows the text.
    pub fn has_expr(&self) -> bool {
        matches!(self, TplKind::Head | TplKind::Middle)
    }

    /// Whether the token starts a template (with a backtick), rather than
    /// continuing one after the `}` of a substitution.
    pub fn starts_template(&self) -> bool {
        matches!(self, TplKind::NoSub | TplKind::Head)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TplChunk {
    pub kind: TplKind,
    /// The text with its escapes resolved.
    pub cooked: String,
    /// The text as written, line terminators normalized to `\n`.
    pub raw: String,
    /// False when the text has an invalid escape: legal only in a tagged
    /// template, where the cooked strings may be undefined.
    pub valid: bool,
}

/// The reserved words. `await`, `yield`, `let`, `static` and the other
/// contextual keywords are not among them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kw {
    Break,
    Case,
    Catch,
    Class,
    Const,
    Continue,
    Debugger,
    Default,
    Delete,
    Do,
    Else,
    Enum,
    Export,
    Extends,
    False,
    Finally,
    For,
    Function,
    If,
    Import,
    In,
    Instanceof,
    New,
    Null,
    Return,
    Super,
    Switch,
    This,
    Throw,
    True,
    Try,
    Typeof,
    Var,
    Void,
    While,
    With,
}

impl Kw {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kw::Break => "break",
            Kw::Case => "case",
            Kw::Catch => "catch",
            Kw::Class => "class",
            Kw::Const => "const",
            Kw::Continue => "continue",
            Kw::Debugger => "debugger",
            Kw::Default => "default",
            Kw::Delete => "delete",
            Kw::Do => "do",
            Kw::Else => "else",
            Kw::Enum => "enum",
            Kw::Export => "export",
            Kw::Extends => "extends",
            Kw::False => "false",
            Kw::Finally => "finally",
            Kw::For => "for",
            Kw::Function => "function",
            Kw::If => "if",
            Kw::Import => "import",
            Kw::In => "in",
            Kw::Instanceof => "instanceof",
            Kw::New => "new",
            Kw::Null => "null",
            Kw::Return => "return",
            Kw::Super => "super",
            Kw::Switch => "switch",
            Kw::This => "this",
            Kw::Throw => "throw",
            Kw::True => "true",
            Kw::Try => "try",
            Kw::Typeof => "typeof",
            Kw::Var => "var",
            Kw::Void => "void",
            Kw::While => "while",
            Kw::With => "with",
        }
    }

    fn from_name(name: &str) -> Option<Kw> {
        Some(match name {
            "break" => Kw::Break,
            "case" => Kw::Case,
            "catch" => Kw::Catch,
            "class" => Kw::Class,
            "const" => Kw::Const,
            "continue" => Kw::Continue,
            "debugger" => Kw::Debugger,
            "default" => Kw::Default,
            "delete" => Kw::Delete,
            "do" => Kw::Do,
            "else" => Kw::Else,
            "enum" => Kw::Enum,
            "export" => Kw::Export,
            "extends" => Kw::Extends,
            "false" => Kw::False,
            "finally" => Kw::Finally,
            "for" => Kw::For,
            "function" => Kw::Function,
            "if" => Kw::If,
            "import" => Kw::Import,
            "in" => Kw::In,
            "instanceof" => Kw::Instanceof,
            "new" => Kw::New,
            "null" => Kw::Null,
            "return" => Kw::Return,
            "super" => Kw::Super,
            "switch" => Kw::Switch,
            "this" => Kw::This,
            "throw" => Kw::Throw,
            "true" => Kw::True,
            "try" => Kw::Try,
            "typeof" => Kw::Typeof,
            "var" => Kw::Var,
            "void" => Kw::Void,
            "while" => Kw::While,
            "with" => Kw::With,
            _ => return None,
        })
    }
}

/// Lex `src` into tokens with their positions. The last token is `Eof`.
pub fn lex(src: &str) -> Result<Vec<Token>, String> {
    let mut lx = Lexer {
        s: src,
        b: src.as_bytes(),
        i: 0,
        line: 1,
        col: 1,
        nl: false,
        legacy: false,
        line_clean: true,
        prev: Prev::Start,
        brackets: Vec::new(),
    };
    // `#!` on the first line
    if lx.b.starts_with(b"#!") {
        lx.advance(2);
        lx.line_comment();
    }
    let mut toks = Vec::new();
    loop {
        lx.skip_trivia()?;
        let mut token = Token {
            kind: Tok::Eof,
            line: lx.line,
            col: lx.col,
            nl_before: std::mem::take(&mut lx.nl),
            legacy: std::mem::take(&mut lx.legacy),
        };
        if lx.i >= lx.b.len() {
            toks.push(token);
            return Ok(toks);
        }
        let closes_template =
            lx.b[lx.i] == b'}' && matches!(lx.brackets.last(), Some(Bracket::Template));
        token.kind = if closes_template {
            lx.brackets.pop();
            lx.template(true)?
        } else {
            lx.token()?
        };
        token.legacy |= std::mem::take(&mut lx.legacy);
        lx.track(&token.kind);
        lx.line_clean = false;
        toks.push(token);
    }
}

/// The kinds of the tokens of `src`, without their positions.
pub fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    lex(src).map(|ts| ts.into_iter().map(|t| t.kind).collect())
}

/// What the previous significant token was, as far as it decides whether a
/// following `/` divides or starts a regex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prev {
    Start,
    Ident,
    /// `await` or `yield`: where they are operators, what follows is not divided
    Keywordish,
    /// A literal, `this` or a template: an operand.
    Value,
    /// `if`, `while`, `for`, `with`, `catch`, `switch`: a regex may follow
    /// the `)` of their head.
    Head,
    Keyword,
    /// `(`, `[`, `{`, `}`
    Open,
    /// `)`; the flag says whether it closes the head of a statement.
    Paren(bool),
    /// `]`
    Bracket,
    /// `++` or `--`
    Update,
    Punct,
}

enum Bracket {
    Brace,
    /// A `(`; `head` when it belongs to `if`, `while`, `for` ...
    Paren {
        head: bool,
    },
    Square,
    /// The `${` of a template.
    Template,
}

struct Lexer<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    line: u32,
    col: u32,
    /// A line terminator was passed since the previous token.
    nl: bool,
    /// Legacy octal syntax was passed since the previous token.
    legacy: bool,
    /// Nothing but whitespace on the current line so far.
    line_clean: bool,
    prev: Prev,
    brackets: Vec<Bracket>,
}

fn is_id_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b'$'
}

fn is_id_continue(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

/// The characters that may continue an identifier, beyond ASCII: what may
/// start one, digits, and the code points ID_Continue adds (the joiners and
/// Other_ID_Continue). Combining marks are not recognized.
fn is_id_continue_char(ch: char) -> bool {
    is_id_start_char(ch)
        || ch.is_numeric()
        || matches!(
            ch,
            '\u{200C}' | '\u{200D}' | '\u{00B7}' | '\u{0387}' | '\u{1369}'
                ..='\u{1371}' | '\u{19DA}' | '\u{30FB}' | '\u{FF65}'
        )
}

fn digit_value(c: u8, radix: u32) -> Option<u32> {
    let d = match c {
        b'0'..=b'9' => u32::from(c - b'0'),
        b'a'..=b'f' => u32::from(c - b'a') + 10,
        b'A'..=b'F' => u32::from(c - b'A') + 10,
        _ => return None,
    };
    (d < radix).then_some(d)
}

/// The value of `digits` (separators removed) written in `radix`.
fn radix_value(digits: &str, radix: u32) -> f64 {
    let mut acc: u128 = 0;
    let mut dropped = 0u32;
    for c in digits.bytes() {
        let d = u128::from(digit_value(c, radix).unwrap_or(0));
        if acc >> 120 == 0 {
            // exact while 128 bits hold the number
            acc = acc * u128::from(radix) + d;
        } else {
            // past 128 bits: count the remaining digits and scale at the end
            dropped += 1;
        }
    }
    (acc as f64) * f64::from(radix).powi(dropped as i32)
}

/// The characters that may start an identifier, beyond ASCII: letters, and
/// the code points ID_Start adds to them (Other_ID_Start). The vertical
/// tilde is a letter, but reserved for pattern syntax.
fn is_id_start_char(ch: char) -> bool {
    ch != '\u{2E2F}'
        && (ch.is_alphabetic()
            || ch == '_'
            || ch == '$'
            || matches!(
                ch,
                '\u{1885}' | '\u{1886}' | '\u{2118}' | '\u{212E}' | '\u{309B}' | '\u{309C}'
            ))
}

/// The keyword `word` names, or `word` as an identifier.
fn keyword_or_ident(word: &str) -> Tok {
    match Kw::from_name(word) {
        Some(k) => Tok::Keyword(k),
        None => Tok::Ident(word.to_string()),
    }
}

impl Lexer<'_> {
    fn at(&self, off: usize) -> u8 {
        self.b.get(self.i + off).copied().unwrap_or(0)
    }

    fn advance(&mut self, n: usize) {
        self.i += n;
        self.col += n as u32;
    }

    /// The character at `i` (the source is valid UTF-8).
    fn char(&self) -> char {
        self.s[self.i..].chars().next().unwrap_or('\0')
    }

    fn advance_char(&mut self) {
        let len = self.char().len_utf8();
        self.i += len;
        self.col += 1;
    }

    /// Whether a line terminator (LF, CR, U+2028, U+2029) is at `i`.
    fn at_line_term(&self) -> bool {
        match self.b.get(self.i) {
            Some(b'\n' | b'\r') => true,
            Some(0xE2) => self.at(1) == 0x80 && matches!(self.at(2), 0xA8 | 0xA9),
            _ => false,
        }
    }

    /// Pass a line terminator (LF, CR, CRLF, LS or PS).
    fn line_term(&mut self) {
        if self.at(0) == b'\r' && self.at(1) == b'\n' {
            self.advance(2);
        } else {
            self.advance_char();
        }
        self.line += 1;
        self.col = 1;
        self.nl = true;
        self.line_clean = true;
    }

    fn err(&self, msg: impl Display) -> String {
        self.err_at((self.line, self.col), msg)
    }

    fn err_at(&self, pos: (u32, u32), msg: impl Display) -> String {
        format!("line {}, col {}: {msg}", pos.0, pos.1)
    }

    /// Whitespace and comments, counting lines.
    fn skip_trivia(&mut self) -> Result<(), String> {
        loop {
            if self.i >= self.b.len() {
                return Ok(());
            }
            let c = self.b[self.i];
            if c < 0x80 {
                match c {
                    b' ' | b'\t' | 0x0b | 0x0c => self.advance(1),
                    b'\n' | b'\r' => self.line_term(),
                    b'/' if self.at(1) == b'/' => self.line_comment(),
                    // `<!--`: an HTML open comment, like a line comment
                    b'<' if self.b[self.i..].starts_with(b"<!--") => self.line_comment(),
                    // `-->` at the start of a line: an HTML close comment
                    b'-' if self.line_clean && self.b[self.i..].starts_with(b"-->") => {
                        self.line_comment()
                    }
                    // `/*`: a block comment
                    b'/' if self.at(1) == b'*' => self.block_comment()?,
                    _ => return Ok(()),
                }
                continue;
            }
            // the byte order mark is whitespace to JS
            if self.b[self.i..].starts_with(&[0xEF, 0xBB, 0xBF]) {
                self.advance(3);
                continue;
            }
            // U+2028 and U+2029 end a line
            if self.at_line_term() {
                self.line_term();
                continue;
            }
            let ch = self.char();
            // JS whitespace is the Zs category: NEL is not part of it
            if ch == '\u{85}' || !ch.is_whitespace() {
                return Ok(());
            }
            self.advance_char();
        }
    }

    fn line_comment(&mut self) {
        while self.i < self.b.len() && !self.at_line_term() {
            if self.b[self.i] < 0x80 {
                self.advance(1);
            } else {
                self.advance_char();
            }
        }
    }

    fn block_comment(&mut self) -> Result<(), String> {
        let open = (self.line, self.col);
        self.advance(2);
        loop {
            if self.i >= self.b.len() {
                return Err(self.err_at(open, "unterminated comment"));
            }
            if self.b[self.i] == b'*' && self.at(1) == b'/' {
                self.advance(2);
                return Ok(());
            }
            if self.at_line_term() {
                self.line_term();
            } else if self.b[self.i] < 0x80 {
                self.advance(1);
            } else {
                self.advance_char();
            }
        }
    }

    /// Remember `kind` as the previous token, and keep the bracket stack.
    fn track(&mut self, kind: &Tok) {
        self.prev = match kind {
            Tok::Punct("(") => {
                let head = matches!(self.prev, Prev::Head);
                self.brackets.push(Bracket::Paren { head });
                Prev::Open
            }
            Tok::Punct(")") => {
                let head = matches!(self.brackets.pop(), Some(Bracket::Paren { head: true }));
                Prev::Paren(head)
            }
            Tok::Punct("[") => {
                self.brackets.push(Bracket::Square);
                Prev::Open
            }
            Tok::Punct("]") => {
                self.brackets.pop();
                Prev::Bracket
            }
            Tok::Punct("{") => {
                self.brackets.push(Bracket::Brace);
                Prev::Open
            }
            Tok::Punct("}") => {
                self.brackets.pop();
                Prev::Open
            }
            Tok::Punct("++" | "--") => Prev::Update,
            Tok::Punct(_) => Prev::Punct,
            Tok::Ident(name) => {
                // `await` and `yield` are operators wherever they are most used
                if name == "await" || name == "yield" {
                    Prev::Keywordish
                } else {
                    Prev::Ident
                }
            }
            Tok::Keyword(Kw::This | Kw::True | Kw::False | Kw::Null) => Prev::Value,
            Tok::Keyword(Kw::If | Kw::While | Kw::For | Kw::With | Kw::Catch | Kw::Switch) => {
                Prev::Head
            }
            Tok::Keyword(_) => Prev::Keyword,
            // the `${` of a template opens an expression; a finished template
            // is an operand
            Tok::Template(t) if t.kind.has_expr() => Prev::Open,
            // numbers, strings, regexes and templates are operands
            _ => Prev::Value,
        };
    }

    /// Whether a `/` here divides: what precedes can end an operand.
    fn div_ok(&self) -> bool {
        matches!(
            self.prev,
            Prev::Ident | Prev::Value | Prev::Paren(false) | Prev::Bracket | Prev::Update
        )
    }

    fn token(&mut self) -> Result<Tok, String> {
        let c = self.b[self.i];
        match c {
            b'\'' | b'"' => self.string(c),
            b'`' => self.template(false),
            b'/' => {
                // `await /re/` and `yield /re/` start a regex; only `/=` still divides
                let divides =
                    self.div_ok() || (self.prev == Prev::Keywordish && self.at(1) == b'=');
                if divides {
                    self.punct()
                } else {
                    self.regex()
                }
            }
            b'0'..=b'9' => self.number(false),
            b'.' if self.at(1).is_ascii_digit() => self.number(true),
            b'#' => self.private_name(),
            c if is_id_start(c) || c >= 0x80 || c == b'\\' => self.identifier(),
            _ => self.punct(),
        }
    }

    fn punct(&mut self) -> Result<Tok, String> {
        let (a, b, c, d) = (self.at(0), self.at(1), self.at(2), self.at(3));
        // `?.3` is a conditional operator followed by `.3`
        if a == b'?' && b == b'.' && !c.is_ascii_digit() {
            self.advance(2);
            return Ok(Tok::Punct("?."));
        }
        if a == b'?' && b == b'?' {
            self.advance(if c == b'=' { 3 } else { 2 });
            return Ok(Tok::Punct(if c == b'=' { "??=" } else { "??" }));
        }
        if a == b'.' && b == b'.' && c == b'.' {
            self.advance(3);
            return Ok(Tok::Punct("..."));
        }
        let p: &'static str = match a {
            b'{' => "{",
            b'}' => "}",
            b'(' => "(",
            b')' => ")",
            b'[' => "[",
            b']' => "]",
            b';' => ";",
            b',' => ",",
            b':' => ":",
            b'?' => "?",
            b'~' => "~",
            b'.' => ".",
            b'<' => {
                if b == b'<' {
                    if c == b'=' {
                        "<<="
                    } else {
                        "<<"
                    }
                } else if b == b'=' {
                    "<="
                } else {
                    "<"
                }
            }
            b'>' => {
                if b == b'>' {
                    if c == b'>' {
                        if d == b'=' {
                            ">>>="
                        } else {
                            ">>>"
                        }
                    } else if c == b'=' {
                        ">>="
                    } else {
                        ">>"
                    }
                } else if b == b'=' {
                    ">="
                } else {
                    ">"
                }
            }
            b'=' => {
                if b == b'=' {
                    if c == b'=' {
                        "==="
                    } else {
                        "=="
                    }
                } else if b == b'>' {
                    "=>"
                } else {
                    "="
                }
            }
            b'!' => {
                if b == b'=' {
                    if c == b'=' {
                        "!=="
                    } else {
                        "!="
                    }
                } else {
                    "!"
                }
            }
            b'&' => {
                if b == b'&' {
                    if c == b'=' {
                        "&&="
                    } else {
                        "&&"
                    }
                } else if b == b'=' {
                    "&="
                } else {
                    "&"
                }
            }
            b'|' => {
                if b == b'|' {
                    if c == b'=' {
                        "||="
                    } else {
                        "||"
                    }
                } else if b == b'=' {
                    "|="
                } else {
                    "|"
                }
            }
            b'*' => {
                if b == b'*' {
                    if c == b'=' {
                        "**="
                    } else {
                        "**"
                    }
                } else if b == b'=' {
                    "*="
                } else {
                    "*"
                }
            }
            b'+' => {
                if b == b'+' {
                    "++"
                } else if b == b'=' {
                    "+="
                } else {
                    "+"
                }
            }
            b'-' => {
                if b == b'-' {
                    "--"
                } else if b == b'=' {
                    "-="
                } else {
                    "-"
                }
            }
            b'/' => {
                if b == b'=' {
                    "/="
                } else {
                    "/"
                }
            }
            b'%' => {
                if b == b'=' {
                    "%="
                } else {
                    "%"
                }
            }
            b'^' => {
                if b == b'=' {
                    "^="
                } else {
                    "^"
                }
            }
            _ => {
                let ch = if a < 0x80 { a as char } else { self.char() };
                return Err(self.err(format!("unexpected character {ch:?}")));
            }
        };
        self.advance(p.len());
        Ok(Tok::Punct(p))
    }

    /// `#name`
    fn private_name(&mut self) -> Result<Tok, String> {
        let open = (self.line, self.col);
        self.advance(1);
        let n = self.at(0);
        // the name is an identifier (it may start with a `\u` escape)
        if n < 0x80 && n != b'\\' && !is_id_start(n) {
            return Err(self.err_at(open, "unexpected character '#'"));
        }
        let name = self.identifier()?;
        match name {
            Tok::Ident(name) => Ok(Tok::PrivateName(name)),
            Tok::Keyword(k) => Ok(Tok::PrivateName(k.as_str().to_string())),
            _ => unreachable!("an identifier is either an identifier or a keyword"),
        }
    }

    /// A number starting at `i`; `dot_first` for `.5`.
    fn number(&mut self, dot_first: bool) -> Result<Tok, String> {
        let mut text = String::new();
        if !dot_first {
            let first = self.at(0);
            let second = self.at(1);
            // radix prefixes
            if first == b'0' && matches!(second, b'x' | b'X' | b'o' | b'O' | b'b' | b'B') {
                let radix = match second {
                    b'x' | b'X' => 16,
                    b'o' | b'O' => 8,
                    _ => 2,
                };
                self.advance(2);
                let digits = self.digit_run(radix)?;
                if self.at(0) == b'n' {
                    self.advance(1);
                    self.end_of_number()?;
                    return Ok(Tok::BigInt(digits));
                }
                self.end_of_number()?;
                return Ok(Tok::Num(radix_value(&digits, radix)));
            }
            if first == b'0' && second.is_ascii_digit() {
                // `0` then digits: a legacy octal (`0777`) or non-octal
                // decimal (`089`) literal
                let start = self.i;
                while self.at(0).is_ascii_digit() {
                    self.advance(1);
                }
                let digits = self.s[start..self.i].to_string();
                let octal = !digits.contains(['8', '9']);
                // neither legacy form takes a fraction, an exponent or the BigInt suffix
                if self.at(0) == b'_'
                    || self.at(0) == b'n'
                    || (octal && matches!(self.at(0), b'.' | b'e' | b'E'))
                {
                    return Err(self.err("invalid number"));
                }
                self.legacy = true;
                if octal {
                    self.end_of_number()?;
                    return Ok(Tok::Num(radix_value(&digits, 8)));
                }
                // the non-octal decimal may go on with a fraction or an exponent
                text.push_str(digits.trim_start_matches('0'));
                if text.is_empty() {
                    text.push('0');
                }
            } else {
                let start = self.i;
                text.push_str(&self.digit_run(10)?);
                // a separator may not follow the leading `0` of `0_1`
                if self.s[start..].starts_with("0_") {
                    return Err(self.err("numeric separator may not follow the leading 0"));
                }
            }
        } else {
            text.push('0');
        }
        // fraction
        if self.at(0) == b'.' {
            self.advance(1);
            if self.at(0).is_ascii_digit() {
                text.push('.');
                text.push_str(&self.digit_run(10)?);
            } else {
                // `5.` is 5
                text.push_str(".0");
            }
        }
        // exponent, when digits follow it
        let exp_sign = matches!(self.at(1), b'+' | b'-');
        if matches!(self.at(0), b'e' | b'E') && self.at(usize::from(exp_sign) + 1).is_ascii_digit()
        {
            self.advance(1);
            text.push('e');
            if exp_sign {
                text.push(self.at(0) as char);
                self.advance(1);
            }
            text.push_str(&self.digit_run(10)?);
        }
        if self.at(0) == b'n' {
            if text.contains(['.', 'e']) {
                return Err(self.err("a BigInt literal must be an integer"));
            }
            self.advance(1);
            self.end_of_number()?;
            return Ok(Tok::BigInt(text));
        }
        self.end_of_number()?;
        let v: f64 = text
            .parse()
            .map_err(|_| self.err(format!("invalid number {text:?}")))?;
        Ok(Tok::Num(v))
    }

    /// Digits of the current radix, with separators; at least one digit.
    fn digit_run(&mut self, radix: u32) -> Result<String, String> {
        let mut digits = String::new();
        loop {
            let c = self.at(0);
            if digit_value(c, radix).is_some() {
                digits.push(c as char);
                self.advance(1);
            } else if c == b'_' {
                // a separator stands between two digits
                if digits.is_empty() || digit_value(self.at(1), radix).is_none() {
                    return Err(self.err("numeric separator is not allowed here"));
                }
                self.advance(1);
            } else {
                break;
            }
        }
        if digits.is_empty() {
            return Err(self.err("a number needs a digit"));
        }
        Ok(digits)
    }

    /// An identifier may not start right after a number (`3in`).
    fn end_of_number(&self) -> Result<(), String> {
        let c = self.at(0);
        let ident = c == b'_'
            || c == b'$'
            || c == b'\\'
            || c.is_ascii_alphanumeric()
            || (c >= 0x80 && is_id_continue_char(self.char()));
        if ident {
            return Err(self.err("identifier directly after number"));
        }
        Ok(())
    }

    fn string(&mut self, quote: u8) -> Result<Tok, String> {
        let open = (self.line, self.col);
        self.advance(1);
        let mut out = String::new();
        loop {
            match self.b.get(self.i) {
                None => return Err(self.err_at(open, "unterminated string literal")),
                Some(c) if *c == quote => {
                    self.advance(1);
                    return Ok(Tok::Str(out));
                }
                // U+2028 and U+2029 are allowed since ES2019, LF and CR are not
                Some(b'\n' | b'\r') => {
                    return Err(self.err_at(open, "unterminated string literal"));
                }
                Some(b'\\') => {
                    self.escape(&mut out, false)?;
                }
                Some(&c) if c < 0x80 => {
                    out.push(c as char);
                    self.advance(1);
                }
                Some(_) => {
                    let ch = self.char();
                    out.push(ch);
                    self.advance_char();
                }
            }
        }
    }

    /// The escape sequence at `i` (a backslash), appended to `out`.
    /// With `template`, an octal escape is invalid rather than legacy, and
    /// the result is then false: the cooked text of a tagged template is
    /// allowed to be undefined.
    fn escape(&mut self, out: &mut String, template: bool) -> Result<bool, String> {
        let open = (self.line, self.col);
        self.advance(1);
        let Some(c) = self.b.get(self.i).copied() else {
            return Err(self.err_at(open, "unterminated string literal"));
        };
        let simple = match c {
            b'n' => Some('\n'),
            b't' => Some('\t'),
            b'r' => Some('\r'),
            b'b' => Some('\u{08}'),
            b'f' => Some('\u{0c}'),
            b'v' => Some('\u{0b}'),
            _ => None,
        };
        if let Some(ch) = simple {
            out.push(ch);
            self.advance(1);
            return Ok(true);
        }
        match c {
            b'x' => {
                self.advance(1);
                match self.hex(2) {
                    Some(v) => {
                        out.push(char::from_u32(v).unwrap_or('\u{FFFD}'));
                        Ok(true)
                    }
                    None => self.bad_escape(out, template, open),
                }
            }
            b'u' => match self.unicode_escape() {
                Some(ch) => {
                    out.push(ch);
                    Ok(true)
                }
                None => self.bad_escape(out, template, open),
            },
            // `\0` not followed by a digit is the null character
            b'0' if !self.at(1).is_ascii_digit() => {
                out.push('\0');
                self.advance(1);
                Ok(true)
            }
            b'0'..=b'7' => {
                // a legacy octal escape
                let mut v = u32::from(c - b'0');
                let max = if c <= b'3' { 2 } else { 1 };
                self.advance(1);
                for _ in 0..max {
                    let d = self.at(0);
                    if (b'0'..=b'7').contains(&d) {
                        v = v * 8 + u32::from(d - b'0');
                        self.advance(1);
                    } else {
                        break;
                    }
                }
                if template {
                    return Ok(false);
                }
                self.legacy = true;
                out.push(char::from_u32(v).unwrap_or('\0'));
                Ok(true)
            }
            b'8' | b'9' => {
                self.advance(1);
                if template {
                    return Ok(false);
                }
                self.legacy = true;
                out.push(c as char);
                Ok(true)
            }
            // a line continuation
            b'\n' | b'\r' => {
                self.line_term();
                Ok(true)
            }
            0xE2 if self.at(1) == 0x80 && matches!(self.at(2), 0xA8 | 0xA9) => {
                self.line_term();
                Ok(true)
            }
            _ => {
                if c < 0x80 {
                    out.push(c as char);
                    self.advance(1);
                } else {
                    let ch = self.char();
                    out.push(ch);
                    self.advance_char();
                }
                Ok(true)
            }
        }
    }

    /// An invalid `\x` or `\u` escape: an error, or (in a template) undefined.
    fn bad_escape(
        &self,
        out: &mut String,
        template: bool,
        open: (u32, u32),
    ) -> Result<bool, String> {
        if !template {
            return Err(self.err_at(open, "invalid escape sequence"));
        }
        out.push('\u{FFFD}');
        Ok(false)
    }

    /// `n` hex digits.
    fn hex(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = v * 16 + digit_value(self.at(0), 16)?;
            self.advance(1);
        }
        Some(v)
    }

    /// The code point of the `\u` escape at `i` (its `u`), or None when it is
    /// malformed. A lone surrogate has no character: U+FFFD stands in for it.
    fn unicode_escape(&mut self) -> Option<char> {
        self.advance(1);
        let v = if self.at(0) == b'{' {
            self.advance(1);
            let mut v = 0u64;
            let mut n = 0;
            while let Some(d) = digit_value(self.at(0), 16) {
                v = v * 16 + u64::from(d);
                n += 1;
                self.advance(1);
            }
            if n == 0 || v > 0x10FFFF || self.at(0) != b'}' {
                return None;
            }
            self.advance(1);
            v as u32
        } else {
            self.hex(4)?
        };
        let ch = char::from_u32(v);
        if (0xDC00..0xE000).contains(&v) {
            // a low surrogate on its own
            return Some('\u{FFFD}');
        }
        if !(0xD800..0xDC00).contains(&v) {
            return Some(ch.unwrap_or('\u{FFFD}'));
        }
        // a high surrogate: part of a pair when a low one follows
        let low_at = self.i;
        let low_col = self.col;
        if self.at(0) == b'\\' && self.at(1) == b'u' {
            self.advance(2);
            if let Some(low) = self.hex(4) {
                if (0xDC00..0xE000).contains(&low) {
                    let cp = 0x10000 + ((v - 0xD800) << 10) + (low - 0xDC00);
                    return Some(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                }
            }
        }
        self.i = low_at;
        self.col = low_col;
        Some('\u{FFFD}')
    }

    /// One stretch of template text. `cont` when a `}` closing a `${` has
    /// just been passed: the text then belongs to the template it closes.
    fn template(&mut self, cont: bool) -> Result<Tok, String> {
        let open = (self.line, self.col);
        // the backtick, or the `}` closing a substitution
        self.advance(1);
        let start = self.i;
        let mut cooked = String::new();
        let mut valid = true;
        let kind = loop {
            match self.b.get(self.i) {
                None => return Err(self.err_at(open, "unterminated template literal")),
                Some(b'`') => {
                    self.advance(1);
                    break if cont { TplKind::Tail } else { TplKind::NoSub };
                }
                Some(b'$') if self.at(1) == b'{' => {
                    self.advance(2);
                    self.brackets.push(Bracket::Template);
                    break if cont { TplKind::Middle } else { TplKind::Head };
                }
                Some(b'\\') => valid &= self.escape(&mut cooked, true)?,
                // a raw line terminator is normalized to `\n`
                Some(b'\n' | b'\r') => {
                    self.line_term();
                    cooked.push('\n');
                }
                Some(0xE2) if self.at(1) == 0x80 && matches!(self.at(2), 0xA8 | 0xA9) => {
                    let ch = self.char();
                    self.line_term();
                    cooked.push(ch);
                }
                Some(&c) if c < 0x80 => {
                    cooked.push(c as char);
                    self.advance(1);
                }
                Some(_) => {
                    let ch = self.char();
                    cooked.push(ch);
                    self.advance_char();
                }
            }
        };
        let mut raw = self.s[start..self.i].to_string();
        if raw.contains('\r') {
            raw = raw.replace("\r\n", "\n").replace('\r', "\n");
        }
        Ok(Tok::Template(Box::new(TplChunk {
            kind,
            cooked,
            raw,
            valid,
        })))
    }

    /// `/pattern/flags`
    fn regex(&mut self) -> Result<Tok, String> {
        let open = (self.line, self.col);
        let start = self.i;
        self.advance(1);
        let mut in_class = false;
        let mut groups = 0usize;
        loop {
            match self.b.get(self.i) {
                None => return Err(self.err_at(open, "unterminated regular expression")),
                // an escape: the next character is part of the pattern, a line terminator ends the literal
                Some(b'\\') => {
                    if self.at(1) == 0 || self.at_line_term_at(self.i + 1) {
                        return Err(self.err_at(open, "unterminated regular expression"));
                    }
                    self.advance(1);
                    if self.at(0) >= 0x80 {
                        self.advance_char();
                    } else {
                        self.advance(1);
                    }
                }
                Some(b'[') => {
                    in_class = true;
                    self.advance(1);
                }
                Some(b']') => {
                    in_class = false;
                    self.advance(1);
                }
                Some(b'/') if !in_class => {
                    self.advance(1);
                    break;
                }
                Some(b'(') if !in_class => {
                    groups += 1;
                    self.advance(1);
                }
                Some(b')') if !in_class => {
                    if groups == 0 {
                        return Err(self.err("unmatched ')' in regular expression literal"));
                    }
                    groups -= 1;
                    self.advance(1);
                }
                Some(_) if self.at_line_term() => {
                    return Err(self.err_at(open, "unterminated regular expression"));
                }
                Some(&c) if c < 0x80 => self.advance(1),
                Some(_) => self.advance_char(),
            }
        }
        if groups != 0 {
            return Err(self.err_at(open, "unterminated group in regular expression literal"));
        }
        let pattern = self.s[start + 1..self.i - 1].to_string();
        // flags: ASCII letters only
        let fstart = self.i;
        while self.at(0).is_ascii_alphabetic() {
            self.advance(1);
        }
        let flags = self.s[fstart..self.i].to_string();
        let mut seen = String::new();
        for f in flags.chars() {
            // the flags of ES2020 and the two added since
            if !"dgimsuvy".contains(f) {
                return Err(self.err_at(open, format!("invalid regular expression flag '{f}'")));
            }
            if seen.contains(f) {
                return Err(self.err_at(open, format!("duplicate regular expression flag '{f}'")));
            }
            seen.push(f);
        }
        Ok(Tok::Regex(Box::new(RegexLit { pattern, flags })))
    }

    /// Whether a line terminator is at byte `pos`.
    fn at_line_term_at(&self, pos: usize) -> bool {
        match self.b.get(pos) {
            Some(b'\n' | b'\r') => true,
            Some(0xE2) => {
                self.b.get(pos + 1) == Some(&0x80)
                    && matches!(self.b.get(pos + 2), Some(0xA8 | 0xA9))
            }
            _ => false,
        }
    }

    /// An identifier, at its first character.
    fn identifier(&mut self) -> Result<Tok, String> {
        let mut name = String::new();
        let first = self.at(0);
        if first < 0x80 && first != b'\\' {
            // the common case is plain ASCII: scan it without allocating
            let start = self.i;
            while is_id_continue(self.at(0)) {
                self.advance(1);
            }
            let next = self.at(0);
            if next < 0x80 && next != b'\\' {
                return Ok(keyword_or_ident(&self.s[start..self.i]));
            }
            name.push_str(&self.s[start..self.i]);
        } else if first == b'\\' {
            self.advance(1);
            name.push(self.id_char(true)?);
        } else {
            let ch = self.char();
            if !is_id_start_char(ch) {
                return Err(self.err(format!("unexpected character {ch:?}")));
            }
            name.push(ch);
            self.advance_char();
        }
        // what follows: ASCII, other characters or `\u` escapes
        loop {
            let c = self.at(0);
            if c < 0x80 && c != b'\\' {
                if !is_id_continue(c) {
                    break;
                }
                name.push(c as char);
                self.advance(1);
            } else if c == b'\\' {
                self.advance(1);
                name.push(self.id_char(false)?);
            } else if c >= 0x80 {
                let ch = self.char();
                if !is_id_continue_char(ch) {
                    break;
                }
                name.push(ch);
                self.advance_char();
            } else {
                break;
            }
        }
        Ok(keyword_or_ident(&name))
    }

    /// The character of the `\u` escape at `i` (its `u`): it must be able to
    /// start an identifier, or to continue one.
    fn id_char(&mut self, start: bool) -> Result<char, String> {
        let open = (self.line, self.col);
        let ch = self
            .unicode_escape()
            .ok_or_else(|| self.err_at(open, "invalid Unicode escape in identifier"))?;
        let ok = if start {
            is_id_start_char(ch)
        } else {
            is_id_continue_char(ch)
        };
        if !ok {
            return Err(self.err_at(open, "invalid character in identifier"));
        }
        Ok(ch)
    }
}
