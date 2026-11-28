//! JS parser: recursive descent over the token stream -> AST.

use crate::lexer::{Kw, Tok, TplPart};

#[derive(Debug, Clone)]
pub enum Expr {
    Num(f64),
    Str(String),
    Bool(bool),
    Null,
    Undefined,
    Ident(String),
    Assign {
        target: Box<Expr>,
        op: &'static str,
        value: Box<Expr>,
    },
    Binary {
        op: &'static str,
        l: Box<Expr>,
        r: Box<Expr>,
    },
    Logical {
        op: &'static str,
        l: Box<Expr>,
        r: Box<Expr>,
    },
    Unary {
        op: &'static str,
        e: Box<Expr>,
    },
    /// ++/-- (post = false for prefix)
    Update {
        op: &'static str,
        post: bool,
        target: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    Member {
        obj: Box<Expr>,
        prop: Prop,
    },
    Object(Vec<(String, Expr)>),
    Array(Vec<Expr>),
    Func(Rc<FuncDef>),
    Class(Rc<ClassDef>),
    New {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    Cond {
        c: Box<Expr>,
        t: Box<Expr>,
        f: Box<Expr>,
    },
}

use std::rc::Rc;

#[derive(Debug, Clone)]
pub enum Prop {
    Ident(String),
    Computed(Box<Expr>),
}

#[derive(Debug, Clone)]
pub enum Binding {
    Ident(String),
    Object(Vec<(String, String)>),
    Array(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct ClassDef {
    pub name: String,
    pub ctor: Option<FuncDef>,
    pub methods: Vec<(String, FuncDef)>,
    pub statics: Vec<(String, FuncDef)>,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub default: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct FuncDef {
    pub name: Option<String>,
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
    // async functions return a resolved Promise wrapping the result
    pub is_async: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarKind {
    Var,
    Let,
    Const,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Expr(Expr),
    Var(Vec<(Binding, Option<Expr>)>, VarKind),
    ClassDecl(Rc<ClassDef>),
    Func(Rc<FuncDef>),
    If {
        c: Expr,
        t: Box<Stmt>,
        e: Option<Box<Stmt>>,
    },
    While {
        c: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        c: Expr,
        body: Box<Stmt>,
    },
    /// `switch`: cases run in order, falling through, from the first match
    /// (or the `default`, whose position is preserved).
    Switch {
        disc: Expr,
        cases: Vec<SwitchCase>,
    },
    For {
        init: Option<ForInit>,
        cond: Option<Expr>,
        update: Option<Expr>,
        body: Box<Stmt>,
    },
    ForOf {
        decl: Option<(VarKind, String)>,
        iterable: Expr,
        body: Box<Stmt>,
    },
    Return(Option<Expr>),
    Block(Vec<Stmt>),
    Break,
    Continue,
    Throw(Expr),
    Try {
        body: Vec<Stmt>,
        param: Option<String>,
        catch: Option<Vec<Stmt>>,
        final_: Option<Vec<Stmt>>,
    },
    Empty,
}

#[derive(Debug, Clone)]
pub struct SwitchCase {
    /// None = `default:`
    pub test: Option<Expr>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub enum ForInit {
    Var(Vec<(Binding, Option<Expr>)>, VarKind),
    Expr(Expr),
}

/// Nesting limit for statements and expressions. Every level of
/// `statement` / `assignment` / `unary` / `primary` recursion costs one,
/// which also covers array/object elements and call arguments.
const MAX_NESTING: usize = 200;

pub fn parse(src: &str) -> Result<Vec<Stmt>, String> {
    let toks = crate::lexer::tokenize(src)?;
    let mut p = Parser {
        toks,
        pos: 0,
        async_pending: false,
        depth: 0,
    };
    let mut out = Vec::new();
    while !p.at_eof() {
        out.push(p.statement()?);
    }
    Ok(out)
}

/// Parse a lone expression (the content of a template `${}`), starting at
/// an already-occupied nesting depth so templates share the budget.
fn parse_expression(src: &str, depth: usize) -> Result<Expr, String> {
    let toks = crate::lexer::tokenize(src)?;
    let mut p = Parser {
        toks,
        pos: 0,
        async_pending: false,
        depth,
    };
    let e = p.expression()?;
    if !p.at_eof() {
        return Err(format!("bad template expr: {src:?}"));
    }
    Ok(e)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    /// True from `async function` until the next `func_def` consumes it.
    async_pending: bool,
    /// Recursion depth, see `nested`.
    depth: usize,
}

impl Parser {
    fn peek(&self) -> &Tok {
        self.toks.get(self.pos).unwrap_or(&Tok::Eof)
    }

    fn peek_at(&self, off: usize) -> &Tok {
        self.toks.get(self.pos + off).unwrap_or(&Tok::Eof)
    }

    fn next(&mut self) -> Tok {
        let t = self.peek().clone();
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek(), Tok::Eof)
    }

    fn eat_punct(&mut self, s: &str) -> bool {
        if matches!(self.peek(), Tok::Punct(p) if *p == s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_kw(&mut self, k: Kw) -> bool {
        if matches!(self.peek(), Tok::Keyword(kk) if *kk == k) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, s: &str) -> Result<(), String> {
        if self.eat_punct(s) {
            Ok(())
        } else {
            Err(format!("expected {s:?}, found {:?}", self.peek()))
        }
    }

    fn expect_ident(&mut self) -> Result<String, String> {
        match self.next() {
            Tok::Ident(s) => Ok(s),
            // contextual keywords are valid as property names (.async etc.)
            Tok::Keyword(k) => Ok(k.as_str().to_string()),
            other => Err(format!("expected identifier, found {other:?}")),
        }
    }

    /// Run `f` one nesting level deeper.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        self.depth += 1;
        let r = if self.depth > MAX_NESTING {
            Err("nesting too deep".into())
        } else {
            f(self)
        };
        self.depth -= 1;
        r
    }

    fn statement(&mut self) -> Result<Stmt, String> {
        self.nested(Self::statement_inner)
    }

    fn statement_inner(&mut self) -> Result<Stmt, String> {
        match self.peek().clone() {
            Tok::Punct(";") => {
                self.pos += 1;
                Ok(Stmt::Empty)
            }
            Tok::Punct("{") => {
                self.pos += 1;
                let body = self.block_body()?;
                self.expect_punct("}")?;
                Ok(Stmt::Block(body))
            }
            Tok::Keyword(Kw::Var) | Tok::Keyword(Kw::Let) | Tok::Keyword(Kw::Const) => {
                let kind = var_kind_of(self.peek());
                let decl = self.var_decl()?;
                self.eat_punct(";");
                Ok(Stmt::Var(decl, kind))
            }
            Tok::Keyword(Kw::Class) => {
                let def = self.class_decl()?;
                Ok(Stmt::ClassDecl(Rc::new(def)))
            }
            Tok::Keyword(Kw::Async) if matches!(self.peek_at(1), Tok::Keyword(Kw::Function)) => {
                self.pos += 2; // `async function`
                self.async_pending = true;
                let def = self.func_def()?;
                Ok(Stmt::Func(Rc::new(def)))
            }
            Tok::Keyword(Kw::Function) => {
                self.pos += 1;
                let def = self.func_def()?;
                Ok(Stmt::Func(Rc::new(def)))
            }
            Tok::Keyword(Kw::Return) => {
                self.pos += 1;
                if self.eat_punct(";") {
                    return Ok(Stmt::Return(None));
                }
                let e = if matches!(self.peek(), Tok::Punct(";") | Tok::Punct("}")) | self.at_eof()
                {
                    None
                } else {
                    Some(self.expression()?)
                };
                self.eat_punct(";");
                Ok(Stmt::Return(e))
            }
            Tok::Keyword(Kw::If) => {
                self.pos += 1;
                self.expect_punct("(")?;
                let c = self.expression()?;
                self.expect_punct(")")?;
                let t = Box::new(self.statement()?);
                let e = if self.eat_kw(Kw::Else) {
                    Some(Box::new(self.statement()?))
                } else {
                    None
                };
                Ok(Stmt::If { c, t, e })
            }
            Tok::Keyword(Kw::While) => {
                self.pos += 1;
                self.expect_punct("(")?;
                let c = self.expression()?;
                self.expect_punct(")")?;
                let body = Box::new(self.statement()?);
                Ok(Stmt::While { c, body })
            }
            Tok::Keyword(Kw::Do) => {
                self.pos += 1;
                let body = Box::new(self.statement()?);
                if !self.eat_kw(Kw::While) {
                    return Err("expected 'while' after do block".into());
                }
                self.expect_punct("(")?;
                let c = self.expression()?;
                self.expect_punct(")")?;
                self.eat_punct(";");
                Ok(Stmt::DoWhile { c, body })
            }
            Tok::Keyword(Kw::Switch) => {
                self.pos += 1;
                self.expect_punct("(")?;
                let disc = self.expression()?;
                self.expect_punct(")")?;
                self.expect_punct("{")?;
                let mut cases = Vec::new();
                while matches!(self.peek(), Tok::Keyword(Kw::Case | Kw::Default)) {
                    let test = if self.eat_kw(Kw::Case) {
                        Some(self.expression()?)
                    } else {
                        self.pos += 1; // default
                        None
                    };
                    self.expect_punct(":")?;
                    let mut body = Vec::new();
                    while !matches!(
                        self.peek(),
                        Tok::Punct("}") | Tok::Keyword(Kw::Case | Kw::Default) | Tok::Eof
                    ) {
                        body.push(self.statement()?);
                    }
                    cases.push(SwitchCase { test, body });
                }
                self.expect_punct("}")?;
                Ok(Stmt::Switch { disc, cases })
            }
            Tok::Keyword(Kw::For) => {
                self.pos += 1;
                self.expect_punct("(")?;
                // for-of: `for (var x of it)` / `for (x of it)`
                if let Some(forof) = self.try_for_of()? {
                    return Ok(forof);
                }
                // for-in is not supported: say so instead of failing on the `;`
                if matches!(self.peek(), Tok::Ident(_))
                    && matches!(self.peek_at(1), Tok::Keyword(Kw::In))
                {
                    return Err("for…in is not supported".into());
                }
                let init = if self.eat_punct(";") {
                    None
                } else if matches!(self.peek(), Tok::Keyword(Kw::Var | Kw::Let | Kw::Const)) {
                    let kind = var_kind_of(self.peek());
                    Some(ForInit::Var(self.var_decl()?, kind))
                } else {
                    Some(ForInit::Expr(self.expression()?))
                };
                if init.is_some() {
                    if matches!(self.peek(), Tok::Keyword(Kw::In)) {
                        return Err("for…in is not supported".into());
                    }
                    self.expect_punct(";")?;
                }
                let cond = if matches!(self.peek(), Tok::Punct(";")) {
                    None
                } else {
                    Some(self.expression()?)
                };
                self.expect_punct(";")?;
                let update = if matches!(self.peek(), Tok::Punct(")")) {
                    None
                } else {
                    Some(self.expression()?)
                };
                self.expect_punct(")")?;
                let body = Box::new(self.statement()?);
                Ok(Stmt::For {
                    init,
                    cond,
                    update,
                    body,
                })
            }
            Tok::Keyword(Kw::Break) => {
                self.pos += 1;
                self.eat_punct(";");
                Ok(Stmt::Break)
            }
            Tok::Keyword(Kw::Continue) => {
                self.pos += 1;
                self.eat_punct(";");
                Ok(Stmt::Continue)
            }
            Tok::Keyword(Kw::Throw) => {
                self.pos += 1;
                let e = self.expression()?;
                self.eat_punct(";");
                Ok(Stmt::Throw(e))
            }
            Tok::Keyword(Kw::Try) => {
                self.pos += 1;
                self.expect_punct("{")?;
                let body = self.block_body()?;
                self.expect_punct("}")?;
                let mut param = None;
                let mut catch = None;
                if self.eat_kw(Kw::Catch) {
                    if self.eat_punct("(") {
                        param = Some(self.expect_ident()?);
                        self.expect_punct(")")?;
                    }
                    self.expect_punct("{")?;
                    catch = Some(self.block_body()?);
                    self.expect_punct("}")?;
                }
                let mut final_ = None;
                if self.eat_kw(Kw::Finally) {
                    self.expect_punct("{")?;
                    final_ = Some(self.block_body()?);
                    self.expect_punct("}")?;
                }
                Ok(Stmt::Try {
                    body,
                    param,
                    catch,
                    final_,
                })
            }
            Tok::Keyword(k) if is_unsupported(&k) => Err(unsupported(&k)),
            _ => {
                let e = self.expression()?;
                self.eat_punct(";");
                Ok(Stmt::Expr(e))
            }
        }
    }

    fn block_body(&mut self) -> Result<Vec<Stmt>, String> {
        let mut out = Vec::new();
        while !matches!(self.peek(), Tok::Punct("}") | Tok::Eof) {
            out.push(self.statement()?);
        }
        Ok(out)
    }

    fn var_decl(&mut self) -> Result<Vec<(Binding, Option<Expr>)>, String> {
        self.pos += 1; // var/let/const
        let mut out = Vec::new();
        loop {
            let name = self.binding()?;
            let init = if self.eat_punct("=") {
                Some(self.assignment()?)
            } else {
                None
            };
            out.push((name, init));
            if !self.eat_punct(",") {
                break;
            }
        }
        Ok(out)
    }

    fn func_def(&mut self) -> Result<FuncDef, String> {
        // consume the `async` marker before the body: a nested function
        // declared inside the body must not inherit (and steal) it
        let is_async = std::mem::take(&mut self.async_pending);
        let name = if matches!(self.peek(), Tok::Ident(_)) {
            Some(self.expect_ident()?)
        } else {
            None
        };
        self.expect_punct("(")?;
        let mut params = Vec::new();
        while !matches!(self.peek(), Tok::Punct(")")) {
            let pname = self.expect_ident()?;
            let default = if self.eat_punct("=") {
                Some(self.assignment()?)
            } else {
                None
            };
            params.push(Param {
                name: pname,
                default,
            });
            if !self.eat_punct(",") {
                break;
            }
        }
        self.expect_punct(")")?;
        self.expect_punct("{")?;
        let body = self.block_body()?;
        self.expect_punct("}")?;
        Ok(FuncDef {
            name,
            params,
            body,
            is_async,
        })
    }

    // ---- expressions (precedence climbing) ----

    fn expression(&mut self) -> Result<Expr, String> {
        // comma operator: only in for-update; keep simple: assignment
        self.assignment()
    }

    fn assignment(&mut self) -> Result<Expr, String> {
        self.nested(Self::assignment_inner)
    }

    fn assignment_inner(&mut self) -> Result<Expr, String> {
        // arrow functions: `x => body` or `(a, b) => body`
        if let Some(arrow) = self.try_arrow()? {
            return Ok(arrow);
        }
        let lhs = self.conditional()?;
        let op = match self.peek() {
            Tok::Punct("=") => Some("="),
            Tok::Punct("+=") => Some("+="),
            Tok::Punct("-=") => Some("-="),
            Tok::Punct("*=") => Some("*="),
            Tok::Punct("/=") => Some("/="),
            Tok::Punct("%=") => Some("%="),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            let rhs = self.assignment()?;
            return Ok(Expr::Assign {
                target: Box::new(lhs),
                op,
                value: Box::new(rhs),
            });
        }
        Ok(lhs)
    }

    // Detect arrow functions at the current position without committing.
    fn try_arrow(&mut self) -> Result<Option<Expr>, String> {
        let mut params: Vec<Param> = Vec::new();
        match self.peek() {
            Tok::Ident(name) if matches!(self.peek_at(1), Tok::Punct("=>")) => {
                // single-param arrow: consume ident + =>
                params.push(Param {
                    name: name.clone(),
                    default: None,
                });
                self.pos += 2;
                let def = if self.eat_punct("{") {
                    let body = self.block_body()?;
                    self.expect_punct("}")?;
                    FuncDef {
                        name: None,
                        params,
                        body,
                        is_async: false,
                    }
                } else {
                    let e = self.assignment()?;
                    FuncDef {
                        name: None,
                        params,
                        body: vec![Stmt::Return(Some(e))],
                        is_async: false,
                    }
                };
                Ok(Some(Expr::Func(Rc::new(def))))
            }
            Tok::Punct("(") => {
                // lookahead scan: matching ")" followed by "=>"
                let mut j = self.pos + 1;
                let mut depth = 0usize;
                let mut is_arrow = false;
                while let Some(t) = self.toks.get(j) {
                    match t {
                        Tok::Punct("(") | Tok::Punct("[") | Tok::Punct("{") => depth += 1,
                        Tok::Punct(")") => {
                            if depth == 0 {
                                is_arrow = matches!(self.toks.get(j + 1), Some(Tok::Punct("=>")));
                                break;
                            }
                            depth -= 1;
                        }
                        Tok::Punct(",") if depth == 0 => {}
                        Tok::Ident(_) | Tok::Punct("=") | Tok::Num(_) if depth == 0 => {}
                        _ if depth > 0 => {}
                        _ => return Ok(None),
                    }
                    j += 1;
                }
                if !is_arrow {
                    return Ok(None);
                }
                self.pos += 1; // (
                while !matches!(self.peek(), Tok::Punct(")")) {
                    let pname = self.expect_ident()?;
                    let default = if self.eat_punct("=") {
                        Some(self.assignment()?)
                    } else {
                        None
                    };
                    params.push(Param {
                        name: pname,
                        default,
                    });
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct(")")?;
                self.expect_punct("=>")?;
                let def = if self.eat_punct("{") {
                    let body = self.block_body()?;
                    self.expect_punct("}")?;
                    FuncDef {
                        name: None,
                        params,
                        body,
                        is_async: false,
                    }
                } else {
                    let e = self.assignment()?;
                    FuncDef {
                        name: None,
                        params,
                        body: vec![Stmt::Return(Some(e))],
                        is_async: false,
                    }
                };
                Ok(Some(Expr::Func(Rc::new(def))))
            }
            _ => Ok(None),
        }
    }

    fn conditional(&mut self) -> Result<Expr, String> {
        let c = self.binary_or(0)?;
        if self.eat_punct("?") {
            let t = self.assignment()?;
            self.expect_punct(":")?;
            let f = self.assignment()?;
            return Ok(Expr::Cond {
                c: Box::new(c),
                t: Box::new(t),
                f: Box::new(f),
            });
        }
        Ok(c)
    }

    fn binary_or(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut lhs = self.unary()?;
        loop {
            let (name, prec) = match self.peek() {
                Tok::Punct("||") => ("||", 1u8),
                Tok::Punct("&&") => ("&&", 2),
                Tok::Punct("===") => ("===", 3),
                Tok::Punct("==") => ("==", 3),
                Tok::Punct("!=") => ("!=", 3),
                Tok::Punct("!==") => ("!==", 3),
                Tok::Punct("<") => ("<", 4),
                Tok::Punct(">") => (">", 4),
                Tok::Punct("<=") => ("<=", 4),
                Tok::Punct(">=") => (">=", 4),
                // same precedence tier as the relational operators
                Tok::Keyword(Kw::In) => ("in", 4),
                Tok::Keyword(Kw::Instanceof) => ("instanceof", 4),
                Tok::Keyword(k) if is_unsupported(k) => return Err(unsupported(k)),
                Tok::Punct("+") => ("+", 5),
                Tok::Punct("-") => ("-", 5),
                Tok::Punct("*") => ("*", 6),
                Tok::Punct("/") => ("/", 6),
                Tok::Punct("%") => ("%", 6),
                _ => break,
            };
            if prec < min_prec {
                break;
            }
            self.pos += 1;
            let rhs = self.binary_or(prec + 1)?;
            lhs = if name == "&&" || name == "||" {
                Expr::Logical {
                    op: name,
                    l: Box::new(lhs),
                    r: Box::new(rhs),
                }
            } else {
                Expr::Binary {
                    op: name,
                    l: Box::new(lhs),
                    r: Box::new(rhs),
                }
            };
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        self.nested(|p| match p.peek() {
            Tok::Punct("!") | Tok::Punct("-") | Tok::Punct("+") => {
                let op = match p.next() {
                    Tok::Punct("!") => "!",
                    Tok::Punct("-") => "-",
                    _ => "+",
                };
                Ok(Expr::Unary {
                    op,
                    e: Box::new(p.unary()?),
                })
            }
            Tok::Keyword(Kw::Typeof) | Tok::Keyword(Kw::Void) | Tok::Keyword(Kw::Delete) => {
                let op = match p.next() {
                    Tok::Keyword(Kw::Void) => "void",
                    Tok::Keyword(Kw::Delete) => "delete",
                    _ => "typeof",
                };
                Ok(Expr::Unary {
                    op,
                    e: Box::new(p.unary()?),
                })
            }
            Tok::Keyword(Kw::Await) => {
                p.pos += 1;
                Ok(Expr::Unary {
                    op: "await",
                    e: Box::new(p.unary()?),
                })
            }
            Tok::Punct("++") | Tok::Punct("--") => {
                let op = match p.next() {
                    Tok::Punct("++") => "++",
                    _ => "--",
                };
                let target = p.unary()?;
                Ok(Expr::Update {
                    op,
                    post: false,
                    target: Box::new(target),
                })
            }
            _ => p.postfix(),
        })
    }

    fn postfix(&mut self) -> Result<Expr, String> {
        let mut e = self.primary()?;
        loop {
            match self.peek() {
                Tok::Punct(".") => {
                    self.pos += 1;
                    let name = self.expect_ident()?;
                    e = Expr::Member {
                        obj: Box::new(e),
                        prop: Prop::Ident(name),
                    };
                }
                Tok::Punct("[") => {
                    self.pos += 1;
                    let idx = self.expression()?;
                    self.expect_punct("]")?;
                    e = Expr::Member {
                        obj: Box::new(e),
                        prop: Prop::Computed(Box::new(idx)),
                    };
                }
                Tok::Punct("(") => {
                    self.pos += 1;
                    let mut args = Vec::new();
                    while !matches!(self.peek(), Tok::Punct(")")) {
                        args.push(self.assignment()?);
                        if !self.eat_punct(",") {
                            break;
                        }
                    }
                    self.expect_punct(")")?;
                    e = Expr::Call {
                        callee: Box::new(e),
                        args,
                    };
                }
                Tok::Punct("++") | Tok::Punct("--") => {
                    let op = match self.next() {
                        Tok::Punct("++") => "++",
                        _ => "--",
                    };
                    e = Expr::Update {
                        op,
                        post: true,
                        target: Box::new(e),
                    };
                }
                _ => break,
            }
        }
        Ok(e)
    }

    fn primary(&mut self) -> Result<Expr, String> {
        self.nested(Self::primary_inner)
    }

    fn primary_inner(&mut self) -> Result<Expr, String> {
        match self.next() {
            Tok::Num(v) => Ok(Expr::Num(v)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Template(parts) => {
                // fold template parts into a + chain
                let mut out: Option<Expr> = None;
                // a leading interpolation must still stringify: `${5}` is "5"
                if matches!(parts.first(), Some(TplPart::ExprSrc(_))) {
                    out = Some(Expr::Str(String::new()));
                }
                for part in parts {
                    let piece = match part {
                        TplPart::Str(s) => Expr::Str(s),
                        TplPart::ExprSrc(src) => {
                            // the sub-parse shares this parser's depth budget
                            self.depth += 1;
                            let e = parse_expression(&src, self.depth);
                            self.depth -= 1;
                            e?
                        }
                    };
                    out = Some(match out {
                        None => piece,
                        Some(prev) => Expr::Binary {
                            op: "+",
                            l: Box::new(prev),
                            r: Box::new(piece),
                        },
                    });
                }
                Ok(out.unwrap_or(Expr::Str(String::new())))
            }
            Tok::Keyword(k) if is_unsupported(&k) => Err(unsupported(&k)),
            Tok::Keyword(Kw::True) => Ok(Expr::Bool(true)),
            Tok::Keyword(Kw::False) => Ok(Expr::Bool(false)),
            Tok::Keyword(Kw::Null) => Ok(Expr::Null),
            Tok::Keyword(Kw::Undefined) => Ok(Expr::Undefined),
            Tok::Keyword(Kw::Async) => {
                if matches!(self.peek(), Tok::Keyword(Kw::Function)) {
                    // async function expression
                    self.pos += 1;
                    self.async_pending = true;
                    let def = self.func_def()?;
                    Ok(Expr::Func(Rc::new(def)))
                } else {
                    // contextual: `async` used as a plain identifier
                    Ok(Expr::Ident("async".into()))
                }
            }
            Tok::Keyword(Kw::Function) => {
                // function expression (keyword already consumed)
                let def = self.func_def()?;
                Ok(Expr::Func(Rc::new(def)))
            }
            Tok::Keyword(Kw::New) => {
                // `new X(args)` -> Expr::New; `new X` (no args) -> New with none
                let callee = self.primary()?;
                let mut args = Vec::new();
                if matches!(self.peek(), Tok::Punct("(")) {
                    self.pos += 1;
                    while !matches!(self.peek(), Tok::Punct(")")) {
                        args.push(self.assignment()?);
                        if !self.eat_punct(",") {
                            break;
                        }
                    }
                    self.expect_punct(")")?;
                }
                Ok(Expr::New {
                    callee: Box::new(callee),
                    args,
                })
            }
            Tok::Ident(name) => Ok(Expr::Ident(name)),
            Tok::Punct("(") => {
                let e = self.expression()?;
                self.expect_punct(")")?;
                Ok(e)
            }
            Tok::Punct("[") => {
                let mut items = Vec::new();
                while !matches!(self.peek(), Tok::Punct("]")) {
                    items.push(self.assignment()?);
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct("]")?;
                Ok(Expr::Array(items))
            }
            Tok::Punct("{") => {
                let mut props = Vec::new();
                while !matches!(self.peek(), Tok::Punct("}")) {
                    let key = match self.next() {
                        Tok::Ident(s) => s,
                        Tok::Str(s) => s,
                        Tok::Num(v) => v.to_string(),
                        Tok::Keyword(k) => k.as_str().to_string(),
                        other => return Err(format!("bad object key {other:?}")),
                    };
                    self.expect_punct(":")?;
                    let val = self.assignment()?;
                    props.push((key, val));
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct("}")?;
                Ok(Expr::Object(props))
            }
            other => Err(format!("unexpected token {other:?}")),
        }
    }
}

/// Map a var/let/const token to its kind.
fn var_kind_of(t: &Tok) -> VarKind {
    match t {
        Tok::Keyword(Kw::Let) => VarKind::Let,
        Tok::Keyword(Kw::Const) => VarKind::Const,
        _ => VarKind::Var,
    }
}

/// Reserved words with no implementation. They are rejected wherever they
/// appear instead of being evaluated as plain identifiers.
fn is_unsupported(k: &Kw) -> bool {
    matches!(
        k,
        Kw::With | Kw::Debugger | Kw::Enum | Kw::Export | Kw::Import | Kw::Super
    )
}

fn unsupported(k: &Kw) -> String {
    format!("{} is not supported", k.as_str())
}

impl Parser {
    /// Detect and parse `for (… of …)` headers. Returns None for classic for.
    fn try_for_of(&mut self) -> Result<Option<Stmt>, String> {
        // patterns: [var|let|const] Ident `of`  |  Ident `of`
        let decl = match self.peek() {
            Tok::Keyword(k @ (Kw::Var | Kw::Let | Kw::Const)) => {
                let kind = match k {
                    Kw::Let => VarKind::Let,
                    Kw::Const => VarKind::Const,
                    _ => VarKind::Var,
                };
                let name = match self.peek_at(1) {
                    Tok::Ident(s) => s.clone(),
                    _ => return Ok(None),
                };
                if matches!(self.peek_at(2), Tok::Ident(s) if s == "of") {
                    self.pos += 3;
                    Some((kind, name))
                } else {
                    return Ok(None);
                }
            }
            Tok::Ident(name) if matches!(self.peek_at(1), Tok::Ident(s) if s == "of") => {
                let name = name.clone();
                self.pos += 2;
                Some((VarKind::Let, name))
            }
            _ => return Ok(None),
        };
        let iterable = self.expression()?;
        self.expect_punct(")")?;
        let body = Box::new(self.statement()?);
        Ok(Some(Stmt::ForOf {
            decl,
            iterable,
            body,
        }))
    }
}

impl Parser {
    /// binding target: ident, `{a, b}` object pattern, or `[x, y]` array pattern
    fn binding(&mut self) -> Result<Binding, String> {
        match self.next() {
            Tok::Ident(s) => Ok(Binding::Ident(s)),
            // the two contextual keywords stay usable as binding names
            Tok::Keyword(k @ (Kw::Async | Kw::Await)) => Ok(Binding::Ident(k.as_str().to_string())),
            Tok::Punct("{") => {
                let mut pairs = Vec::new();
                while !matches!(self.peek(), Tok::Punct("}")) {
                    let prop = match self.next() {
                        Tok::Ident(s) => s,
                        Tok::Str(s) => s,
                        Tok::Keyword(k) => k.as_str().to_string(),
                        other => return Err(format!("bad object pattern key {other:?}")),
                    };
                    // {name: alias} rename syntax
                    let local = if self.eat_punct(":") {
                        self.expect_ident()?
                    } else {
                        prop.clone()
                    };
                    pairs.push((prop, local));
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct("}")?;
                Ok(Binding::Object(pairs))
            }
            Tok::Punct("[") => {
                let mut names = Vec::new();
                while !matches!(self.peek(), Tok::Punct("]")) {
                    names.push(self.expect_ident()?);
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct("]")?;
                Ok(Binding::Array(names))
            }
            other => Err(format!("bad binding target {other:?}")),
        }
    }

    /// class declaration: class Name { ctor, methods, statics }
    fn class_decl(&mut self) -> Result<ClassDef, String> {
        self.pos += 1; // class
        let name = self.expect_ident()?;
        self.expect_punct("{")?;
        let mut ctor = None;
        let mut methods = Vec::new();
        let mut statics = Vec::new();
        while !matches!(self.peek(), Tok::Punct("}")) {
            let is_static = matches!(self.peek(), Tok::Ident(s) if s == "static") && {
                self.pos += 1;
                true
            };
            let mname = self.expect_ident()?;
            self.expect_punct("(")?;
            let mut params = Vec::new();
            while !matches!(self.peek(), Tok::Punct(")")) {
                let pname = self.expect_ident()?;
                let default = if self.eat_punct("=") {
                    Some(self.assignment()?)
                } else {
                    None
                };
                params.push(Param {
                    name: pname,
                    default,
                });
                if !self.eat_punct(",") {
                    break;
                }
            }
            self.expect_punct(")")?;
            self.expect_punct("{")?;
            let body = self.block_body()?;
            self.expect_punct("}")?;
            let def = FuncDef {
                name: Some(mname.clone()),
                params,
                body,
                is_async: false,
            };
            if mname == "constructor" && !is_static {
                ctor = Some(def);
            } else if is_static {
                statics.push((mname, def));
            } else {
                methods.push((mname, def));
            }
        }
        self.expect_punct("}")?;
        Ok(ClassDef {
            name,
            ctor,
            methods,
            statics,
        })
    }
}
