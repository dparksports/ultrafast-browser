//! JS parser: recursive descent over the token stream -> AST.

use crate::lexer::{Kw, Tok};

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
pub struct FuncDef {
    pub name: Option<String>,
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Expr(Expr),
    Var(Vec<(String, Option<Expr>)>),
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
    For {
        init: Option<ForInit>,
        cond: Option<Expr>,
        update: Option<Expr>,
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
pub enum ForInit {
    Var(Vec<(String, Option<Expr>)>),
    Expr(Expr),
}

pub fn parse(src: &str) -> Result<Vec<Stmt>, String> {
    let toks = crate::lexer::tokenize(src)?;
    let mut p = Parser { toks, pos: 0 };
    let mut out = Vec::new();
    while !p.at_eof() {
        out.push(p.statement()?);
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Tok {
        self.toks.get(self.pos).unwrap_or(&Tok::Eof)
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
            other => Err(format!("expected identifier, found {other:?}")),
        }
    }

    fn statement(&mut self) -> Result<Stmt, String> {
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
                let decl = self.var_decl()?;
                self.eat_punct(";");
                Ok(Stmt::Var(decl))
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
            Tok::Keyword(Kw::For) => {
                self.pos += 1;
                self.expect_punct("(")?;
                let init = if self.eat_punct(";") {
                    None
                } else if matches!(self.peek(), Tok::Keyword(Kw::Var | Kw::Let | Kw::Const)) {
                    Some(ForInit::Var(self.var_decl()?))
                } else {
                    Some(ForInit::Expr(self.expression()?))
                };
                if init.is_some() {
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

    fn var_decl(&mut self) -> Result<Vec<(String, Option<Expr>)>, String> {
        self.pos += 1; // var/let/const
        let mut out = Vec::new();
        loop {
            let name = self.expect_ident()?;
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
        let name = if matches!(self.peek(), Tok::Ident(_)) {
            Some(self.expect_ident()?)
        } else {
            None
        };
        self.expect_punct("(")?;
        let mut params = Vec::new();
        while !matches!(self.peek(), Tok::Punct(")")) {
            params.push(self.expect_ident()?);
            if !self.eat_punct(",") {
                break;
            }
        }
        self.expect_punct(")")?;
        self.expect_punct("{")?;
        let body = self.block_body()?;
        self.expect_punct("}")?;
        Ok(FuncDef { name, params, body })
    }

    // ---- expressions (precedence climbing) ----

    fn expression(&mut self) -> Result<Expr, String> {
        // comma operator: only in for-update; keep simple: assignment
        self.assignment()
    }

    fn assignment(&mut self) -> Result<Expr, String> {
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
        match self.peek() {
            Tok::Punct("!") => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: "!",
                    e: Box::new(self.unary()?),
                })
            }
            Tok::Punct("-") => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: "-",
                    e: Box::new(self.unary()?),
                })
            }
            Tok::Punct("+") => {
                self.pos += 1;
                self.unary()
            }
            Tok::Keyword(Kw::Typeof) => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: "typeof",
                    e: Box::new(self.unary()?),
                })
            }
            Tok::Punct("++") | Tok::Punct("--") => {
                let op = match self.next() {
                    Tok::Punct("++") => "++",
                    _ => "--",
                };
                let target = self.unary()?;
                Ok(Expr::Update {
                    op,
                    post: false,
                    target: Box::new(target),
                })
            }
            _ => {
                let e = self.postfix()?;
                Ok(e)
            }
        }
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
        match self.next() {
            Tok::Num(v) => Ok(Expr::Num(v)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Keyword(Kw::True) => Ok(Expr::Bool(true)),
            Tok::Keyword(Kw::False) => Ok(Expr::Bool(false)),
            Tok::Keyword(Kw::Null) => Ok(Expr::Null),
            Tok::Keyword(Kw::Undefined) => Ok(Expr::Undefined),
            Tok::Keyword(Kw::Function) => {
                // function expression (keyword already consumed)
                let def = self.func_def()?;
                Ok(Expr::Func(Rc::new(def)))
            }
            Tok::Keyword(Kw::New) => {
                // `new X(args)` treated as plain call
                let callee = self.primary()?;
                if matches!(self.peek(), Tok::Punct("(")) {
                    self.pos += 1;
                    let mut args = Vec::new();
                    while !matches!(self.peek(), Tok::Punct(")")) {
                        args.push(self.assignment()?);
                        if !self.eat_punct(",") {
                            break;
                        }
                    }
                    self.expect_punct(")")?;
                    Ok(Expr::Call {
                        callee: Box::new(callee),
                        args,
                    })
                } else {
                    Ok(callee)
                }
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
