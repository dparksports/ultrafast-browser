//! JS lexer: tokens for the ES5-ish subset.

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Num(f64),
    Str(String),
    /// template literal: alternating literal text and raw `${}` expressions
    Template(Vec<TplPart>),
    Ident(String),
    Keyword(Kw),
    Punct(&'static str),
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TplPart {
    Str(String),
    ExprSrc(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kw {
    Var,
    Let,
    Const,
    Function,
    Return,
    If,
    Else,
    While,
    For,
    True,
    False,
    Null,
    Undefined,
    Typeof,
    Break,
    Continue,
    New,
    Try,
    Catch,
    Finally,
    Throw,
    Class,
    Async,
    Await,
    // reserved words
    In,
    Instanceof,
    Delete,
    Void,
    Do,
    Switch,
    Case,
    Default,
    With,
    Debugger,
    Enum,
    Export,
    Import,
    Super,
}

impl Kw {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kw::Var => "var",
            Kw::Let => "let",
            Kw::Const => "const",
            Kw::Function => "function",
            Kw::Return => "return",
            Kw::If => "if",
            Kw::Else => "else",
            Kw::While => "while",
            Kw::For => "for",
            Kw::True => "true",
            Kw::False => "false",
            Kw::Null => "null",
            Kw::Undefined => "undefined",
            Kw::Typeof => "typeof",
            Kw::Break => "break",
            Kw::Continue => "continue",
            Kw::New => "new",
            Kw::Try => "try",
            Kw::Catch => "catch",
            Kw::Finally => "finally",
            Kw::Throw => "throw",
            Kw::Class => "class",
            Kw::Async => "async",
            Kw::Await => "await",
            Kw::In => "in",
            Kw::Instanceof => "instanceof",
            Kw::Delete => "delete",
            Kw::Void => "void",
            Kw::Do => "do",
            Kw::Switch => "switch",
            Kw::Case => "case",
            Kw::Default => "default",
            Kw::With => "with",
            Kw::Debugger => "debugger",
            Kw::Enum => "enum",
            Kw::Export => "export",
            Kw::Import => "import",
            Kw::Super => "super",
        }
    }

    fn from_name(name: &str) -> Option<Kw> {
        Some(match name {
            "var" => Kw::Var,
            "let" => Kw::Let,
            "const" => Kw::Const,
            "function" => Kw::Function,
            "return" => Kw::Return,
            "if" => Kw::If,
            "else" => Kw::Else,
            "while" => Kw::While,
            "for" => Kw::For,
            "true" => Kw::True,
            "false" => Kw::False,
            "null" => Kw::Null,
            "undefined" => Kw::Undefined,
            "typeof" => Kw::Typeof,
            "break" => Kw::Break,
            "continue" => Kw::Continue,
            "new" => Kw::New,
            "try" => Kw::Try,
            "catch" => Kw::Catch,
            "finally" => Kw::Finally,
            "throw" => Kw::Throw,
            "class" => Kw::Class,
            "async" => Kw::Async,
            "await" => Kw::Await,
            "in" => Kw::In,
            "instanceof" => Kw::Instanceof,
            "delete" => Kw::Delete,
            "void" => Kw::Void,
            "do" => Kw::Do,
            "switch" => Kw::Switch,
            "case" => Kw::Case,
            "default" => Kw::Default,
            "with" => Kw::With,
            "debugger" => Kw::Debugger,
            "enum" => Kw::Enum,
            "export" => Kw::Export,
            "import" => Kw::Import,
            "super" => Kw::Super,
            _ => return None,
        })
    }
}

pub fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0usize;
    let n = chars.len();

    macro_rules! peek {
        ($o:expr) => {
            chars.get(i + $o).copied()
        };
    }

    while i < n {
        let c = chars[i];
        // whitespace
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // comments
        if c == '/' && peek!(1) == Some('/') {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && peek!(1) == Some('*') {
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }
        // template literals
        if c == '`' {
            i += 1;
            let mut parts: Vec<TplPart> = Vec::new();
            let mut text = String::new();
            loop {
                if i >= n {
                    return Err("unterminated template literal".into());
                }
                let ch = chars[i];
                if ch == '`' {
                    i += 1;
                    break;
                }
                if ch == '\\' && i + 1 < n {
                    let esc = chars[i + 1];
                    text.push(match esc {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '\\' => '\\',
                        '`' => '`',
                        '$' => '$',
                        other => other,
                    });
                    i += 2;
                    continue;
                }
                if ch == '$' && peek!(1) == Some('{') {
                    // interpolation: scan to matching brace (depth-aware)
                    if !text.is_empty() {
                        parts.push(TplPart::Str(std::mem::take(&mut text)));
                    }
                    i += 2; // ${
                    let mut depth = 1usize;
                    let start = i;
                    while i < n {
                        match chars[i] {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    if i >= n {
                        return Err("unterminated ${} in template".into());
                    }
                    parts.push(TplPart::ExprSrc(chars[start..i].iter().collect()));
                    i += 1; // }
                    continue;
                }
                text.push(ch);
                i += 1;
            }
            if !text.is_empty() || parts.is_empty() {
                parts.push(TplPart::Str(text));
            }
            toks.push(Tok::Template(parts));
            continue;
        }
        // strings
        if c == '"' || c == '\'' {
            i += 1;
            let mut s = String::new();
            while i < n && chars[i] != c {
                if chars[i] == '\\' && i + 1 < n {
                    let esc = chars[i + 1];
                    s.push(match esc {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '\\' => '\\',
                        '\'' => '\'',
                        '"' => '"',
                        '0' => '\0',
                        other => other,
                    });
                    i += 2;
                } else {
                    s.push(chars[i]);
                    i += 1;
                }
            }
            if i >= n {
                return Err("unterminated string".into());
            }
            i += 1; // closing quote
            toks.push(Tok::Str(s));
            continue;
        }
        // numbers
        if c.is_ascii_digit() || (c == '.' && peek!(1).map(|d| d.is_ascii_digit()).unwrap_or(false))
        {
            let mut s = String::new();
            while i < n && (chars[i].is_ascii_digit() || chars[i] == '.') {
                s.push(chars[i]);
                i += 1;
            }
            if i < n && (chars[i] == 'e' || chars[i] == 'E') {
                s.push(chars[i]);
                i += 1;
                if i < n && (chars[i] == '+' || chars[i] == '-') {
                    s.push(chars[i]);
                    i += 1;
                }
                while i < n && chars[i].is_ascii_digit() {
                    s.push(chars[i]);
                    i += 1;
                }
            }
            let v: f64 = s.parse().map_err(|_| format!("bad number {s:?}"))?;
            toks.push(Tok::Num(v));
            continue;
        }
        // identifiers / keywords
        if c.is_alphabetic() || c == '_' || c == '$' {
            let mut s = String::new();
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                s.push(chars[i]);
                i += 1;
            }
            toks.push(if let Some(k) = Kw::from_name(&s) {
                Tok::Keyword(k)
            } else {
                Tok::Ident(s)
            });
            continue;
        }
        // punctuation, longest-match first
        const PUNCTS: &[&str] = &[
            "===", "!==", "==", "!=", "<=", ">=", "&&", "||", "++", "--", "+=", "-=", "*=", "/=",
            "%=", "=>", "(", ")", "{", "}", "[", "]", ";", ",", ".", "+", "-", "*", "/", "%", "=",
            "<", ">", "!", "?", ":",
        ];
        let rest: String = chars[i..].iter().take(3).collect();
        let mut matched = None;
        for p in PUNCTS {
            if rest.starts_with(p) {
                matched = Some(*p);
                break;
            }
        }
        match matched {
            Some(p) => {
                toks.push(Tok::Punct(p));
                i += p.len();
            }
            None => return Err(format!("unexpected character {c:?} at {i}")),
        }
    }
    toks.push(Tok::Eof);
    Ok(toks)
}
