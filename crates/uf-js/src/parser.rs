//! JS parser: recursive descent over the token stream -> AST.
//!
//! The grammar is ES2020. `parse` reads a Script and `parse_module` a Module
//! (strict mode, `import`/`export`, top-level `await`). In the Script goal,
//! `import` and `export` declarations are accepted at the top level as well,
//! so that a whole module file parses and the evaluator can report the
//! limitation instead of the parser.
//!
//! Two things a function body alone may hold are also accepted at the top
//! level of a script, where they are harmless: `return` (an inline event
//! handler is parsed with `parse`) and an unlabelled `break`/`continue`.
//!
//! Every recursive descent function passes `nested`, so that no input can
//! overflow the stack. Long flat constructs (operator chains, argument
//! lists, member accesses, `else if` chains) are parsed iteratively.

use crate::fmt_num;
use crate::lexer::{Kw, Tok, Token};
use std::cell::Cell;
use std::fmt::Display;
use std::rc::Rc;

// ---------------------------------------------------------------- AST

#[derive(Debug, Clone)]
pub enum Expr {
    Num(f64),
    /// An integer literal with the `n` suffix.
    BigInt(String),
    Str(String),
    Bool(bool),
    Null,
    This,
    Ident(String),
    /// A parenthesised object or array literal. It is kept apart from the
    /// literal itself because a destructuring pattern may not be parenthesised.
    Paren(Box<Expr>),
    /// An array literal; a hole is `None`.
    Array(Vec<Option<ArrayElem>>),
    Object(Vec<PropDef>),
    Func(Rc<FuncDef>),
    Class(Rc<ClassDef>),
    New {
        callee: Box<Expr>,
        args: Vec<Arg>,
    },
    NewTarget,
    /// `import(specifier)`, or `import(specifier, options)`
    Import(Vec<Arg>),
    ImportMeta,
    Super,
    Call {
        callee: Box<Expr>,
        args: Vec<Arg>,
    },
    Member {
        obj: Box<Expr>,
        prop: Prop,
    },
    /// `a?.b(c).d`: `base`, then the accesses and calls of the chain, which
    /// all yield undefined when `base` or an earlier step is nullish.
    OptChain(Box<OptChain>),
    Template(Box<TemplateLit>),
    TaggedTemplate(Box<TaggedTemplate>),
    Regex(Box<RegexLit>),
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
    Cond {
        c: Box<Expr>,
        t: Box<Expr>,
        f: Box<Expr>,
    },
    Assign {
        target: Box<Expr>,
        op: AssignOp,
        value: Box<Expr>,
    },
    /// `[a, b] = xs`, `({a, b} = o)`: an object or array literal as the target.
    Destructure {
        pattern: Box<Pattern>,
        value: Box<Expr>,
    },
    /// The comma operator.
    Seq(Vec<Expr>),
    Yield {
        arg: Option<Box<Expr>>,
        star: bool,
    },
    Await(Box<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    /// `=`
    Set,
    /// `+=`, `**=`, `>>>=`, ...
    Binary(&'static str),
    /// `&&=`, `||=`, `??=`
    Logical(&'static str),
}

#[derive(Debug, Clone)]
pub enum Arg {
    Expr(Expr),
    Spread(Expr),
}

#[derive(Debug, Clone)]
pub enum ArrayElem {
    Expr(Expr),
    Spread(Expr),
}

#[derive(Debug, Clone)]
pub enum Prop {
    Ident(String),
    Computed(Box<Expr>),
    /// `.#name`
    Private(String),
}

/// A property name as written: a name, a string or number literal, `[expr]`,
/// or a private name.
#[derive(Debug, Clone)]
pub enum PropKey {
    Name(String),
    Computed(Box<Expr>),
    Private(String),
}

#[derive(Debug, Clone)]
pub enum PropDef {
    KeyValue {
        key: PropKey,
        value: Expr,
    },
    /// `{a}`; `default` only in a destructuring pattern (`{a = 1}`).
    Shorthand {
        name: String,
        default: Option<Expr>,
    },
    Method {
        key: PropKey,
        def: Rc<FuncDef>,
    },
    Get {
        key: PropKey,
        def: Rc<FuncDef>,
    },
    Set {
        key: PropKey,
        def: Rc<FuncDef>,
    },
    Spread(Expr),
}

#[derive(Debug, Clone)]
pub struct OptChain {
    pub base: Box<Expr>,
    pub steps: Vec<ChainStep>,
}

#[derive(Debug, Clone)]
pub enum ChainStep {
    Member(Prop),
    Call(Vec<Arg>),
    Template(Rc<TemplateLit>),
}

#[derive(Debug, Clone)]
pub struct TemplateLit {
    /// The strings between the substitutions; one more than `exprs`.
    pub quasis: Vec<TplString>,
    pub exprs: Vec<Expr>,
}

/// One stretch of template text: cooked (escapes resolved) and raw.
#[derive(Debug, Clone)]
pub struct TplString {
    pub cooked: String,
    pub raw: String,
    /// False when an escape is invalid: then only the raw text is meaningful.
    pub valid: bool,
}

#[derive(Debug, Clone)]
pub struct TaggedTemplate {
    pub tag: Box<Expr>,
    pub lit: Rc<TemplateLit>,
}

pub use crate::lexer::RegexLit;

/// A destructuring pattern. Its leaves are identifiers or, in an assignment,
/// member expressions.
#[derive(Debug, Clone)]
pub enum Pattern {
    Ident(String),
    Member {
        obj: Box<Expr>,
        prop: Prop,
    },
    Object {
        props: Vec<(PropKey, PatElem)>,
        rest: Option<Box<PatElem>>,
    },
    Array {
        /// A hole is `None`.
        elems: Vec<Option<PatElem>>,
        rest: Option<Box<PatElem>>,
    },
}

/// A pattern element with its default value, used when the value is undefined.
#[derive(Debug, Clone)]
pub struct PatElem {
    pub target: Pattern,
    pub default: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub pattern: Pattern,
    pub default: Option<Expr>,
    /// `...rest`: the last parameter, bound to the remaining arguments
    pub rest: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FnKind {
    /// A function declaration or expression: constructible, with its own `this`.
    Function,
    /// An arrow: `this` and `new.target` come from the enclosing function.
    Arrow,
    /// A method: not constructible.
    Method,
    /// A class constructor.
    Constructor,
}

#[derive(Debug, Clone)]
pub struct FuncDef {
    pub name: Option<String>,
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
    /// An `async` function.
    pub is_async: bool,
    pub is_generator: bool,
    pub kind: FnKind,
    /// The function's code is strict mode code: its body says so, or the
    /// code around it does.
    pub strict: bool,
    /// Whether the code reads `arguments`: 0 until the evaluator looked.
    pub uses_args: Cell<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarKind {
    Var,
    Let,
    Const,
}

#[derive(Debug, Clone)]
pub struct Declarator {
    pub pattern: Pattern,
    pub init: Option<Expr>,
}

#[derive(Debug, Clone)]
pub enum ClassMember {
    Method {
        key: PropKey,
        def: Rc<FuncDef>,
        is_static: bool,
    },
    Get {
        key: PropKey,
        def: Rc<FuncDef>,
        is_static: bool,
    },
    Set {
        key: PropKey,
        def: Rc<FuncDef>,
        is_static: bool,
    },
    Field {
        key: PropKey,
        init: Option<Expr>,
        is_static: bool,
    },
    StaticBlock(Vec<Stmt>),
}

#[derive(Debug, Clone)]
pub struct ClassDef {
    /// None for an anonymous class expression.
    pub name: Option<String>,
    /// The `extends` expression.
    pub heritage: Option<Expr>,
    pub members: Vec<ClassMember>,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Expr(Expr),
    Var(Vec<Declarator>, VarKind),
    ClassDecl(Rc<ClassDef>),
    Func(Rc<FuncDef>),
    If {
        c: Expr,
        t: Box<Stmt>,
        e: Option<Box<Stmt>>,
    },
    /// `labels` are the labels on the loop itself (`outer: for (...)`).
    While {
        c: Expr,
        body: Box<Stmt>,
        labels: Vec<String>,
    },
    DoWhile {
        c: Expr,
        body: Box<Stmt>,
        labels: Vec<String>,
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
        labels: Vec<String>,
    },
    ForIn {
        target: ForTarget,
        obj: Expr,
        body: Box<Stmt>,
        labels: Vec<String>,
    },
    ForOf {
        target: ForTarget,
        iter: Expr,
        body: Box<Stmt>,
        /// `for await (... of ...)`
        is_await: bool,
        labels: Vec<String>,
    },
    Return(Option<Expr>),
    Block(Vec<Stmt>),
    Break(Option<String>),
    Continue(Option<String>),
    Throw(Expr),
    Try {
        body: Vec<Stmt>,
        param: Option<Pattern>,
        catch: Option<Vec<Stmt>>,
        final_: Option<Vec<Stmt>>,
    },
    Labeled {
        label: String,
        body: Box<Stmt>,
    },
    With {
        obj: Expr,
        body: Box<Stmt>,
    },
    /// `using x = v;`, or `await using x = v;` in async code (the explicit
    /// resource management proposal, which bundlers already emit)
    Using {
        is_await: bool,
        decls: Vec<Declarator>,
    },
    Debugger,
    Empty,
    Import(Box<ImportDecl>),
    Export(Box<ExportDecl>),
}

#[derive(Debug, Clone)]
pub struct SwitchCase {
    /// None = `default:`
    pub test: Option<Expr>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub enum ForInit {
    Var(Vec<Declarator>, VarKind),
    Expr(Expr),
}

/// What a `for-in`/`for-of` loop assigns each item to.
#[derive(Debug, Clone)]
pub enum ForTarget {
    /// `for (var|let|const pattern of ...)`
    Decl(Pattern, VarKind),
    /// `for ([a, b] of ...)`: a destructuring assignment.
    Pattern(Box<Pattern>),
    /// `for (x of ...)`, `for (a.b of ...)`
    Expr(Box<Expr>),
}

#[derive(Debug, Clone)]
pub struct ImportDecl {
    pub default: Option<String>,
    /// `* as name`
    pub namespace: Option<String>,
    /// `(imported name, local binding)`.
    pub named: Vec<(String, String)>,
    /// None for `import "module"`.
    pub source: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ExportDecl {
    /// `export {a, b as c}`, or the same re-exported from `source`.
    Named {
        /// `(local name, exported name)`
        specs: Vec<(String, String)>,
        source: Option<String>,
    },
    /// `export * from "module"`, or `export * as name from "module"`.
    Star {
        alias: Option<String>,
        source: String,
    },
    /// `export var|let|const|function|class ...`
    Decl(Box<Stmt>),
    /// `export default ...`
    Default(DefaultExport),
}

#[derive(Debug, Clone)]
pub enum DefaultExport {
    Func(Rc<FuncDef>),
    Class(Rc<ClassDef>),
    Expr(Expr),
}

// ---------------------------------------------------------------- parser

/// Nesting limit for statements and expressions. Every level of
/// `statement` / `assignment` / `unary` / `lhs` recursion costs one, which
/// also covers array/object elements, call arguments and patterns.
const MAX_NESTING: usize = 200;

/// Marks for the logical operators seen in the expression so far, see `binary`.
const MARK_LOGIC: u8 = 1;
const MARK_NULLISH: u8 = 2;

/// What the parser needs to know about where it is.
#[derive(Debug, Clone, Copy)]
struct Ctx {
    /// Strict mode code.
    strict: bool,
    /// The Module goal.
    module: bool,
    /// Inside a function body: `return` and `new.target` are allowed.
    in_function: bool,
    /// Inside a generator: `yield` is an operator.
    in_generator: bool,
    /// Inside an async function, or at the top level of a module: `await` is an operator.
    in_async: bool,
    /// The `in` operator is allowed (it is not in the head of a `for` statement).
    allow_in: bool,
    /// `super.x` is allowed: in a method.
    allow_super: bool,
    /// `super(...)` is allowed: in a class constructor.
    allow_super_call: bool,
    /// Directly in the statement list of the program: where `import` and `export` go.
    top_level: bool,
    /// Depth of single-statement bodies being parsed (of `if`, a loop, ...):
    /// strict mode allows no function declaration there.
    single_statement: usize,
    /// Class field initializers and static blocks have no `arguments`.
    no_arguments: bool,
}

/// The kind of function being parsed.
#[derive(Debug, Clone, Copy)]
struct FnHead {
    kind: FnKind,
    is_async: bool,
    is_generator: bool,
}

struct FnState {
    ctx: Ctx,
    labels: Vec<(String, bool)>,
    breakable: usize,
    in_loops: usize,
}

/// The names declared in one statement list: the program, a function body,
/// a block, a `switch` body or a `for` head. Redeclaring a lexically
/// declared name in the same list is a SyntaxError.
#[derive(Debug)]
struct Scope {
    /// A function body or the program: `var` declarations reach it.
    is_function: bool,
    /// Lexically declared (let, const, a class, a function in a block), with
    /// whether the declaration is a function.
    lexical: Vec<(String, usize, bool)>,
    /// `var` declarations written in this list (in a function body or the
    /// program: those written anywhere inside it).
    vars: Vec<(String, usize)>,
    /// The parameter names of a function body.
    params: Vec<String>,
    /// The bindings of the `for` head a loop body belongs to: the body's own
    /// declarations may not reuse them.
    bound: Vec<String>,
}

impl Scope {
    fn new(is_function: bool) -> Scope {
        Scope {
            is_function,
            lexical: Vec::new(),
            vars: Vec::new(),
            params: Vec::new(),
            bound: Vec::new(),
        }
    }
}

/// The error of declaring `name` twice in one statement list.
fn redeclared(name: &str) -> String {
    format!("Identifier '{name}' has already been declared")
}

/// The identifiers a pattern binds.
fn bound_names(pattern: &Pattern, out: &mut Vec<String>) {
    match pattern {
        Pattern::Ident(name) => out.push(name.clone()),
        Pattern::Member { .. } => {}
        Pattern::Object { props, rest } => {
            for (_, elem) in props {
                bound_names(&elem.target, out);
            }
            if let Some(rest) = rest {
                bound_names(&rest.target, out);
            }
        }
        Pattern::Array { elems, rest } => {
            for elem in elems.iter().flatten() {
                bound_names(&elem.target, out);
            }
            if let Some(rest) = rest {
                bound_names(&rest.target, out);
            }
        }
    }
}

/// The identifiers the statements of one list declare directly: its lexical
/// declarations, and (with `vars_too`) its `var` declarations and functions.
fn declared_names(stmts: &[Stmt], vars_too: bool) -> Vec<String> {
    let mut out = Vec::new();
    for s in stmts {
        match s {
            Stmt::Var(decls, kind) => {
                if vars_too || *kind != VarKind::Var {
                    for d in decls {
                        bound_names(&d.pattern, &mut out);
                    }
                }
            }
            Stmt::Func(def) => {
                if vars_too {
                    out.extend(def.name.clone());
                }
            }
            Stmt::ClassDecl(def) => out.extend(def.name.clone()),
            _ => {}
        }
    }
    out
}

struct Parser {
    toks: Vec<Token>,
    /// For a `(` token, the index just past its `)`; 0 elsewhere.
    close: Vec<usize>,
    pos: usize,
    /// Recursion depth, see `nested`.
    depth: usize,
    ctx: Ctx,
    /// The statement lists being parsed, innermost last.
    scopes: Vec<Scope>,
    /// The bindings of the `for` head just parsed: the next block, the loop's
    /// body, may not redeclare them.
    loop_bound: Vec<String>,
    /// The labels of the statements being parsed, innermost last, with
    /// whether each is on an iteration statement.
    labels: Vec<(String, bool)>,
    /// Loose ends of statements that an unlabelled `break` can leave: loops and `switch`.
    breakable: usize,
    /// The iteration statements being parsed: where `continue` is allowed.
    in_loops: usize,
    /// The logical operators the current expression used, `MARK_LOGIC` or `MARK_NULLISH`.
    logic_mark: u8,
    /// The expression just parsed is a unary expression or an update, which
    /// cannot be the left operand of `**`.
    unary_mark: bool,
    eof: Token,
}

/// Parse a Script.
pub fn parse(src: &str) -> Result<Vec<Stmt>, String> {
    parse_goal(src, false)
}

/// Parse a Module: strict mode, with `import`/`export` and top-level `await`.
pub fn parse_module(src: &str) -> Result<Vec<Stmt>, String> {
    parse_goal(src, true)
}

fn parse_goal(src: &str, module: bool) -> Result<Vec<Stmt>, String> {
    let toks = crate::lexer::lex(src)?;
    let mut p = Parser::new(toks, module);
    let stmts = p.statement_list(true)?;
    if !p.at_eof() {
        return Err(p.unexpected());
    }
    Ok(stmts)
}

/// `let`, `static`, `yield`, ... : identifiers that strict mode reserves.
fn is_strict_reserved(word: &str) -> bool {
    matches!(
        word,
        "implements"
            | "interface"
            | "let"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "static"
            | "yield"
    )
}

/// How a token reads in an error message.
fn describe(t: &Tok) -> String {
    match t {
        Tok::Num(n) => format!("number {}", fmt_num(*n)),
        Tok::BigInt(n) => format!("BigInt literal '{n}n'"),
        Tok::Str(_) => "string literal".to_string(),
        Tok::Ident(name) => format!("identifier '{name}'"),
        Tok::Keyword(k) => format!("'{}'", k.as_str()),
        Tok::Punct(p) => format!("'{p}'"),
        Tok::Regex(_) => "regular expression literal".to_string(),
        Tok::Template(_) => "template literal".to_string(),
        Tok::PrivateName(name) => format!("private name '#{name}'"),
        Tok::Eof => "end of input".to_string(),
    }
}

/// The name of a non-computed key, for the function it names.
fn key_name(key: &PropKey) -> Option<String> {
    match key {
        PropKey::Name(name) | PropKey::Private(name) => Some(name.clone()),
        PropKey::Computed(_) => None,
    }
}

/// A loop inherits the labels that are directly on it: they are its `continue` targets.
fn attach_label(stmt: &mut Stmt, label: &str) {
    match stmt {
        Stmt::While { labels, .. }
        | Stmt::DoWhile { labels, .. }
        | Stmt::For { labels, .. }
        | Stmt::ForIn { labels, .. }
        | Stmt::ForOf { labels, .. } => {
            if !labels.iter().any(|l| l == label) {
                labels.push(label.to_string());
            }
        }
        Stmt::Labeled { body, .. } => attach_label(body, label),
        _ => {}
    }
}

/// The first part of a `for (...)` head.
enum ForHead {
    /// Up to the first `;` of a classic `for`.
    Classic(Option<ForInit>),
    /// The target and the object of a `for-in`.
    In(ForTarget, Expr),
    /// The target and the iterable of a `for-of`.
    Of(ForTarget, Expr),
}

impl Parser {
    fn new(toks: Vec<Token>, module: bool) -> Parser {
        // the `)` that closes each `(`
        let mut close = vec![0usize; toks.len()];
        let mut open = Vec::new();
        for (i, t) in toks.iter().enumerate() {
            match &t.kind {
                Tok::Punct("(") => open.push(i),
                Tok::Punct(")") => {
                    if let Some(o) = open.pop() {
                        close[o] = i + 1;
                    }
                }
                _ => {}
            }
        }
        Parser {
            toks,
            close,
            pos: 0,
            depth: 0,
            ctx: Ctx {
                strict: module,
                module,
                in_function: false,
                in_generator: false,
                in_async: module,
                allow_in: true,
                allow_super: false,
                allow_super_call: false,
                top_level: true,
                single_statement: 0,
                no_arguments: false,
            },
            labels: Vec::new(),
            breakable: 0,
            in_loops: 0,
            scopes: vec![Scope::new(true)],
            loop_bound: Vec::new(),
            logic_mark: 0,
            unary_mark: false,
            eof: Token {
                kind: Tok::Eof,
                line: 0,
                col: 0,
                nl_before: false,
                legacy: false,
            },
        }
    }

    // ---- tokens

    fn tok(&self, pos: usize) -> &Token {
        self.toks.get(pos).unwrap_or(&self.eof)
    }

    fn peek(&self) -> &Tok {
        &self.tok(self.pos).kind
    }

    fn peek_at(&self, off: usize) -> &Tok {
        &self.tok(self.pos + off).kind
    }

    fn at(&self, p: &str) -> bool {
        matches!(self.peek(), Tok::Punct(x) if *x == p)
    }

    fn at_kw(&self, k: Kw) -> bool {
        matches!(self.peek(), Tok::Keyword(x) if *x == k)
    }

    fn at_ident(&self, name: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == name)
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek(), Tok::Eof)
    }

    fn eat(&mut self, p: &str) -> bool {
        if self.at(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_kw(&mut self, k: Kw) -> bool {
        if self.at_kw(k) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// A contextual keyword such as `of`, `from` or `as`.
    fn eat_ident(&mut self, name: &str) -> bool {
        if self.at_ident(name) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, p: &str) -> Result<(), String> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(self.expected(&format!("'{p}'")))
        }
    }

    fn expect_ident(&mut self, name: &str) -> Result<(), String> {
        if self.eat_ident(name) {
            Ok(())
        } else {
            Err(self.expected(name))
        }
    }

    /// The current token, its payload taken over.
    fn next_kind(&mut self) -> Tok {
        let kind = match self.toks.get_mut(self.pos) {
            Some(t) => std::mem::replace(&mut t.kind, Tok::Eof),
            None => Tok::Eof,
        };
        self.pos += 1;
        kind
    }

    /// A line terminator precedes the current token.
    fn nl_before(&self) -> bool {
        self.tok(self.pos).nl_before
    }

    fn nl_before_at(&self, pos: usize) -> bool {
        self.tok(pos).nl_before
    }

    // ---- errors

    fn error(&self, msg: impl Display) -> String {
        let t = self.tok(self.pos);
        format!("line {}, col {}: {msg}", t.line, t.col)
    }

    fn error_at(&self, pos: usize, msg: impl Display) -> String {
        let t = self.tok(pos);
        format!("line {}, col {}: {msg}", t.line, t.col)
    }

    fn unexpected(&self) -> String {
        let t = self.tok(self.pos);
        let what = describe(&t.kind);
        format!("line {}, col {}: unexpected {what}", t.line, t.col)
    }

    fn expected(&self, what: &str) -> String {
        let t = self.tok(self.pos);
        let found = describe(&t.kind);
        format!(
            "line {}, col {}: expected {what}, found {found}",
            t.line, t.col
        )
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

    /// Run `f` where the `in` operator is allowed again. The head of a `for`
    /// statement forbids it, but not in the contexts the grammar marks
    /// [+In]: a parenthesized expression, an array element, an argument, a
    /// property value, a branch of a conditional, a template substitution.
    fn with_in<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        let outer = self.ctx;
        self.ctx.allow_in = true;
        let r = f(self);
        self.ctx = outer;
        r
    }

    /// Consume `;`, or nothing where a semicolon is inserted automatically:
    /// before `}`, at the end of the input, or after a line terminator.
    fn expect_semi(&mut self) -> Result<(), String> {
        if self.eat(";") || self.at("}") || self.at_eof() || self.nl_before() {
            return Ok(());
        }
        Err(self.expected("';'"))
    }

    /// Legacy octal syntax is an error in strict mode.
    fn check_legacy(&self) -> Result<(), String> {
        if self.ctx.strict && self.tok(self.pos).legacy {
            return Err(self.error("octal literals and escapes are not allowed in strict mode"));
        }
        Ok(())
    }

    /// Whether `let` at the start of a statement declares when an identifier, `[` or
    /// `{` follows it on the same line.
    fn let_declares(&self) -> bool {
        matches!(
            self.peek_at(1),
            Tok::Ident(_) | Tok::Punct("[") | Tok::Punct("{")
        ) && !self.nl_before_at(self.pos + 1)
    }

    fn at_ident_at(&self, pos: usize, name: &str) -> bool {
        matches!(&self.tok(pos).kind, Tok::Ident(s) if s == name)
    }

    /// Whether a `using` binding follows `off` tokens ahead: an identifier on
    /// the same line (so that `using = 1` or `using(x)` stay an identifier).
    fn using_declares(&self, off: usize) -> bool {
        matches!(self.peek_at(off), Tok::Ident(_)) && !self.nl_before_at(self.pos + off)
    }

    /// `using` (after `await`, with `is_await`) is the current token.
    fn using_statement(&mut self, is_await: bool) -> Result<Stmt, String> {
        self.pos += 1 + usize::from(is_await);
        let mut decls = Vec::new();
        let mut names = Vec::new();
        loop {
            // a `using` binding is an identifier with an initializer
            let pattern = Pattern::Ident(self.binding_ident(&mut names)?);
            let init = if self.eat("=") {
                self.with_in(Self::assignment)?
            } else {
                return Err(self.expected("'='"));
            };
            decls.push(Declarator {
                pattern,
                init: Some(init),
            });
            if !self.eat(",") {
                break;
            }
        }
        self.expect_semi()?;
        Ok(Stmt::Using { is_await, decls })
    }

    // ---- statements

    /// Statements up to `}` or the end of the input. With `directives`, a
    /// leading `"use strict"` switches to strict mode.
    fn statement_list(&mut self, mut directives: bool) -> Result<Vec<Stmt>, String> {
        let mut out = Vec::new();
        while !self.at("}") && !self.at_eof() {
            let s = self.statement()?;
            if directives {
                match &s {
                    Stmt::Expr(Expr::Str(text)) => {
                        if text == "use strict" {
                            self.ctx.strict = true;
                        }
                    }
                    _ => directives = false,
                }
            }
            out.push(s);
        }
        Ok(out)
    }

    /// A block, with its own statement list.
    fn block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect("{")?;
        let outer = self.ctx;
        self.ctx.top_level = false;
        // a block is a statement list of its own, wherever it sits
        self.ctx.single_statement = 0;
        self.push_block();
        let body = self.statement_list(false);
        self.scopes.pop();
        self.ctx = outer;
        let body = body?;
        self.expect("}")?;
        Ok(body)
    }

    /// Open the scope of a block or a loop body: a loop body inherits the
    /// bindings of the `for` head it belongs to.
    fn push_block(&mut self) {
        let mut scope = Scope::new(false);
        scope.bound = std::mem::take(&mut self.loop_bound);
        self.scopes.push(scope);
    }

    /// Declare the names a declaration binds, as `var` or lexically.
    fn declare(&mut self, names: &[String], kind: VarKind, pos: usize) -> Result<(), String> {
        for name in names {
            if kind == VarKind::Var {
                self.declare_var(name, pos)?;
            } else {
                self.declare_lexical(name, pos, false)?;
            }
        }
        Ok(())
    }

    /// A lexical declaration: `let`, `const`, a class, a function in a block.
    fn declare_lexical(&mut self, name: &str, pos: usize, is_function: bool) -> Result<(), String> {
        let sloppy = !self.ctx.strict;
        let scope = self.scopes.last().expect("a scope is always open");
        let again = scope
            .lexical
            .iter()
            .find(|(n, _, _)| n == name)
            // outside strict mode, a function in a block may be declared twice
            .is_some_and(|(_, _, was_function)| !(is_function && *was_function && sloppy));
        let clashes = again
            || (scope.vars.iter().any(|(n, _)| n == name) && !(is_function && sloppy))
            || scope.params.iter().any(|p| p == name);
        if clashes {
            return Err(self.error_at(pos, redeclared(name)));
        }
        self.scopes
            .last_mut()
            .expect("a scope is always open")
            .lexical
            .push((name.to_string(), pos, is_function));
        Ok(())
    }

    /// A `var` declaration, or a function declaration at the top level of a
    /// function body or program: it reaches the whole function.
    fn declare_var(&mut self, name: &str, pos: usize) -> Result<(), String> {
        let scope = self.scopes.last().expect("a scope is always open");
        // outside strict mode, a function in a block may be redeclared with `var`
        let lexical = scope
            .lexical
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, _, is_function)| self.ctx.strict || !*is_function)
            .unwrap_or(false);
        if lexical || scope.bound.iter().any(|b| b == name) {
            return Err(self.error_at(pos, redeclared(name)));
        }
        let scope = self.scopes.last_mut().expect("a scope is always open");
        if !scope.is_function {
            scope.vars.push((name.to_string(), pos));
        }
        self.declare_var_unchecked(name, pos);
        Ok(())
    }

    /// Record a `var` name for the function or program it belongs to.
    fn declare_var_unchecked(&mut self, name: &str, pos: usize) {
        let function = self
            .scopes
            .iter_mut()
            .rev()
            .find(|s| s.is_function)
            .expect("a function or the program encloses everything");
        if !function.vars.iter().any(|(n, _)| n == name) {
            function.vars.push((name.to_string(), pos));
        }
    }

    fn statement(&mut self) -> Result<Stmt, String> {
        self.nested(Self::statement_dispatch)
    }

    fn statement_dispatch(&mut self) -> Result<Stmt, String> {
        match self.peek() {
            Tok::Punct(";") => {
                self.pos += 1;
                Ok(Stmt::Empty)
            }
            Tok::Punct("{") => Ok(Stmt::Block(self.block()?)),
            Tok::Keyword(Kw::Var) => self.var_statement(VarKind::Var),
            Tok::Keyword(Kw::Const) => self.var_statement(VarKind::Const),
            Tok::Ident(_) if self.at_ident("let") && self.let_declares() => {
                self.var_statement(VarKind::Let)
            }
            Tok::Keyword(Kw::Function) => self.function_declaration(false),
            Tok::Ident(_)
                if self.at_ident("async")
                    && matches!(self.peek_at(1), Tok::Keyword(Kw::Function))
                    && !self.nl_before_at(self.pos + 1) =>
            {
                self.function_declaration(true)
            }
            Tok::Keyword(Kw::Class) => {
                let at = self.pos;
                let def = self.class(true)?;
                // the class name is a lexical declaration
                self.declare_lexical(def.name.as_deref().unwrap_or_default(), at, false)?;
                Ok(Stmt::ClassDecl(def))
            }
            Tok::Keyword(Kw::If) => self.if_statement(),
            Tok::Keyword(Kw::While) => self.while_statement(),
            Tok::Keyword(Kw::Do) => self.do_while_statement(),
            Tok::Keyword(Kw::For) => self.for_statement(),
            Tok::Keyword(Kw::Return) => self.return_statement(),
            Tok::Keyword(Kw::Break) => self.jump_statement(false),
            Tok::Keyword(Kw::Continue) => self.jump_statement(true),
            Tok::Keyword(Kw::Throw) => self.throw_statement(),
            Tok::Keyword(Kw::Try) => self.try_statement(),
            Tok::Keyword(Kw::Switch) => self.switch_statement(),
            Tok::Keyword(Kw::Debugger) => {
                self.pos += 1;
                self.expect_semi()?;
                Ok(Stmt::Debugger)
            }
            Tok::Keyword(Kw::With) => self.with_statement(),
            // `using x = ...`, `await using x = ...`: the three tokens sit on one line
            Tok::Ident(_)
                if self.at_ident("using") && self.using_declares(1)
                    || self.at_ident("await")
                        && !self.nl_before_at(self.pos + 1)
                        && matches!(self.peek_at(1), Tok::Ident(_))
                        && self.at_ident_at(self.pos + 1, "using")
                        && self.using_declares(2) =>
            {
                let is_await = self.at_ident("await");
                self.using_statement(is_await)
            }
            // `import(` and `import.meta` are expressions
            Tok::Keyword(Kw::Import)
                if !matches!(self.peek_at(1), Tok::Punct("(") | Tok::Punct(".")) =>
            {
                self.import_declaration()
            }
            Tok::Keyword(Kw::Export) => self.export_declaration(),
            Tok::Ident(_)
                if matches!(self.peek_at(1), Tok::Punct(":")) && !self.is_operator_name() =>
            {
                self.labeled_statement()
            }
            _ => self.expression_statement(),
        }
    }

    /// Whether the current identifier is an operator here: `yield` in a
    /// generator, `await` in an async context.
    fn is_operator_name(&self) -> bool {
        matches!(self.peek(), Tok::Ident(name)
            if (name == "yield" && self.ctx.in_generator)
                || (name == "await" && self.ctx.in_async))
    }

    fn expression_statement(&mut self) -> Result<Stmt, String> {
        let e = self.expression()?;
        self.expect_semi()?;
        Ok(Stmt::Expr(e))
    }

    fn var_statement(&mut self, kind: VarKind) -> Result<Stmt, String> {
        let decls = self.declarators(kind)?;
        self.expect_semi()?;
        Ok(Stmt::Var(decls, kind))
    }

    /// A declaration list; the current token is `var`, `let` or `const`.
    fn declarators(&mut self, kind: VarKind) -> Result<Vec<Declarator>, String> {
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let mut names = Vec::new();
            let pattern = self.binding_pattern(&mut names)?;
            let init = if self.eat("=") {
                Some(self.assignment()?)
            } else {
                None
            };
            if init.is_none() && kind == VarKind::Const {
                return Err(self.error_at(self.pos, "Missing initializer in const declaration"));
            }
            let mut names = Vec::new();
            bound_names(&pattern, &mut names);
            let at = self.pos;
            self.declare(&names, kind, at)?;
            out.push(Declarator { pattern, init });
            if !self.eat(",") {
                return Ok(out);
            }
        }
    }

    fn if_statement(&mut self) -> Result<Stmt, String> {
        self.pos += 1;
        self.expect("(")?;
        let c = self.expression()?;
        self.expect(")")?;
        let t = Box::new(self.sub_statement()?);
        let mut e: Option<Box<Stmt>> = None;
        if self.eat_kw(Kw::Else) {
            // an `else if` chain is read in this frame: its length is not nesting
            let mut chain: Vec<(Expr, Stmt)> = Vec::new();
            loop {
                if self.eat_kw(Kw::If) {
                    self.expect("(")?;
                    let c = self.expression()?;
                    self.expect(")")?;
                    let t = self.sub_statement()?;
                    chain.push((c, t));
                    if self.eat_kw(Kw::Else) {
                        continue;
                    }
                } else {
                    e = Some(Box::new(self.sub_statement()?));
                }
                break;
            }
            for (c, t) in chain.into_iter().rev() {
                e = Some(Box::new(Stmt::If {
                    c,
                    t: Box::new(t),
                    e,
                }));
            }
        }
        Ok(Stmt::If { c, t, e })
    }

    /// The labels directly above a statement being parsed belong to it: on an
    /// iteration statement they are its `continue` targets.
    fn loop_labels(&mut self) -> Vec<String> {
        let mut own = Vec::new();
        for label in self.labels.iter_mut().rev() {
            if label.1 {
                break;
            }
            label.1 = true;
            own.push(label.0.clone());
        }
        own
    }

    /// The body of a loop: an unlabelled `break` can leave it, and a
    /// `continue` in it starts its next iteration.
    fn loop_body(&mut self) -> Result<Stmt, String> {
        self.breakable += 1;
        self.in_loops += 1;
        let body = self.sub_statement();
        self.in_loops -= 1;
        self.breakable -= 1;
        // the head's bindings were for this body only
        self.loop_bound.clear();
        body
    }

    /// A statement that is the single statement of another (`if`, a loop,
    /// `with`, a label): strict mode allows no function declaration there.
    fn sub_statement(&mut self) -> Result<Stmt, String> {
        self.ctx.single_statement += 1;
        let s = self.statement();
        self.ctx.single_statement -= 1;
        s
    }

    fn while_statement(&mut self) -> Result<Stmt, String> {
        self.pos += 1;
        self.expect("(")?;
        let c = self.expression()?;
        self.expect(")")?;
        let labels = self.loop_labels();
        let body = Box::new(self.loop_body()?);
        Ok(Stmt::While { c, body, labels })
    }

    fn do_while_statement(&mut self) -> Result<Stmt, String> {
        self.pos += 1;
        let labels = self.loop_labels();
        let body = Box::new(self.loop_body()?);
        if !self.eat_kw(Kw::While) {
            return Err(self.expected("'while'"));
        }
        self.expect("(")?;
        let c = self.expression()?;
        self.expect(")")?;
        // the semicolon after a do-while is inserted even without a line break
        self.eat(";");
        Ok(Stmt::DoWhile { c, body, labels })
    }

    fn for_statement(&mut self) -> Result<Stmt, String> {
        self.pos += 1;
        let is_await = self.at_ident("await") && !self.nl_before_at(self.pos + 1);
        if is_await {
            self.pos += 1;
        }
        self.expect("(")?;
        let labels = self.loop_labels();
        // no `in` operator in the head's first part
        let outer = self.ctx;
        self.ctx.allow_in = false;
        let head = self.for_head(is_await);
        self.ctx = outer;
        let head = head?;
        // the body of a `let`/`const` head may not redeclare its bindings with `var`
        let mut bound = Vec::new();
        let declared = match &head {
            ForHead::Classic(Some(ForInit::Var(decls, kind))) => {
                if *kind != VarKind::Var {
                    for d in decls {
                        bound_names(&d.pattern, &mut bound);
                    }
                }
                true
            }
            ForHead::Classic(_) => false,
            ForHead::In(ForTarget::Decl(p, kind), _) | ForHead::Of(ForTarget::Decl(p, kind), _) => {
                if *kind != VarKind::Var {
                    bound_names(p, &mut bound);
                }
                true
            }
            ForHead::In(..) | ForHead::Of(..) => false,
        };
        self.loop_bound = bound;
        let stmt = match head {
            ForHead::Classic(init) => {
                let cond = if self.at(";") {
                    None
                } else {
                    Some(self.expression()?)
                };
                self.expect(";")?;
                let update = if self.at(")") {
                    None
                } else {
                    Some(self.expression()?)
                };
                self.expect(")")?;
                Stmt::For {
                    init,
                    cond,
                    update,
                    body: Box::new(self.loop_body()?),
                    labels,
                }
            }
            ForHead::In(target, obj) => Stmt::ForIn {
                target,
                obj,
                body: Box::new(self.loop_body()?),
                labels,
            },
            ForHead::Of(target, iter) => Stmt::ForOf {
                target,
                iter,
                body: Box::new(self.loop_body()?),
                is_await,
                labels,
            },
        };
        // the scope of a declaration head closes with the body
        if declared {
            self.scopes.pop();
        }
        Ok(stmt)
    }

    /// The first part of a `for (...)` head: up to the first `;`, or through
    /// `in`/`of` and the iterable up to `)`.
    fn for_head(&mut self, is_await: bool) -> Result<ForHead, String> {
        if self.eat(";") {
            return Ok(ForHead::Classic(None));
        }
        // a declaration: a single binding before `in`/`of`, a list otherwise
        let kind = match self.peek() {
            Tok::Keyword(Kw::Var) => Some(VarKind::Var),
            Tok::Keyword(Kw::Const) => Some(VarKind::Const),
            Tok::Ident(_) if self.at_ident("let") && self.let_declares() => Some(VarKind::Let),
            _ => None,
        };
        if let Some(kind) = kind {
            self.pos += 1;
            // a declaration head has a scope of its own, which closes with
            // the loop body
            self.push_block();
            let mut names = Vec::new();
            let at = self.pos;
            let pattern = self.binding_pattern(&mut names)?;
            // `let` is no lexical binding name; neither is `async` in a for-of head
            let named = |n: &str| matches!(&pattern, Pattern::Ident(p) if p == n);
            if named("let") && kind != VarKind::Var
                || named("async") && kind != VarKind::Var && self.at_ident("of")
            {
                return Err(self.error_at(at, "this name is not allowed as a lexical binding here"));
            }
            let mut bound = Vec::new();
            bound_names(&pattern, &mut bound);
            self.declare(&bound, kind, at)?;
            if self.at_kw(Kw::In) || self.at_ident("of") {
                // a binding of a for-in/of head has no initializer
                let is_in = self.at_kw(Kw::In);
                let iter = self.for_iterable(is_await)?;
                let target = ForTarget::Decl(pattern, kind);
                return Ok(if is_in {
                    ForHead::In(target, iter)
                } else {
                    ForHead::Of(target, iter)
                });
            }
            let mut decls = Vec::new();
            let mut pattern = pattern;
            loop {
                let init = if self.eat("=") {
                    Some(self.assignment()?)
                } else {
                    None
                };
                if init.is_none() && kind == VarKind::Const {
                    return Err(self.error_at(self.pos, "Missing initializer in const declaration"));
                }
                let more = self.eat(",");
                decls.push(Declarator { pattern, init });
                if !more {
                    break;
                }
                pattern = self.binding_pattern(&mut names)?;
                let mut bound = Vec::new();
                bound_names(&pattern, &mut bound);
                let at = self.pos;
                self.declare(&bound, kind, at)?;
            }
            self.expect(";")?;
            return Ok(ForHead::Classic(Some(ForInit::Var(decls, kind))));
        }
        // an expression: the target of a for-in/of, or the initializer of a classic for
        let at = self.pos;
        let e = self.expression()?;
        if self.at_kw(Kw::In) || self.at_ident("of") {
            let is_in = self.at_kw(Kw::In);
            let target = match e {
                Expr::Object(_) | Expr::Array(_) => {
                    ForTarget::Pattern(Box::new(self.refine_target(e)?))
                }
                e => {
                    self.check_target(&e, at, "invalid left-hand side in for-in/for-of")?;
                    ForTarget::Expr(Box::new(e))
                }
            };
            let iter = self.for_iterable(is_await)?;
            return Ok(if is_in {
                ForHead::In(target, iter)
            } else {
                ForHead::Of(target, iter)
            });
        }
        if is_await {
            return Err(self.error("'for await' iterates with 'of'"));
        }
        self.expect(";")?;
        Ok(ForHead::Classic(Some(ForInit::Expr(e))))
    }

    /// After the target of a for-in/of: `in`/`of`, the iterable and `)`.
    fn for_iterable(&mut self, is_await: bool) -> Result<Expr, String> {
        let is_in = self.at_kw(Kw::In);
        if is_in && is_await {
            return Err(self.error("'for await' iterates with 'of'"));
        }
        self.pos += 1;
        let outer = self.ctx;
        self.ctx.allow_in = true;
        let iter = self.expression();
        self.ctx = outer;
        let iter = iter?;
        self.expect(")")?;
        Ok(iter)
    }

    fn return_statement(&mut self) -> Result<Stmt, String> {
        let at = self.pos;
        self.pos += 1;
        // in a module only a function body may return (at the top level of a
        // script it is accepted, see the module notes)
        if self.ctx.module && !self.ctx.in_function {
            return Err(self.error_at(at, "Illegal return statement"));
        }
        // no line break between `return` and its value
        let e = if self.at(";") || self.at("}") || self.at_eof() || self.nl_before() {
            None
        } else {
            Some(self.expression()?)
        };
        self.expect_semi()?;
        Ok(Stmt::Return(e))
    }

    /// `break` or `continue`.
    fn jump_statement(&mut self, is_continue: bool) -> Result<Stmt, String> {
        let at = self.pos;
        self.pos += 1;
        // no line break between the statement and its label
        let label = if self.nl_before() {
            None
        } else {
            match self.peek() {
                Tok::Ident(name) => Some(name.clone()),
                _ => None,
            }
        };
        if let Some(name) = &label {
            self.pos += 1;
            let known = self
                .labels
                .iter()
                .any(|(l, on_loop)| l == name && (!is_continue || *on_loop));
            if !known {
                return Err(self.error_at(at, format!("Undefined label '{name}'")));
            }
        } else if self.ctx.in_function || self.ctx.module {
            // (an unlabelled one is accepted at the top level of a script)
            let ok = if is_continue {
                self.in_loops > 0
            } else {
                self.breakable > 0
            };
            if !ok {
                return Err(self.error_at(
                    at,
                    if is_continue {
                        "Illegal continue statement: no surrounding iteration statement"
                    } else {
                        "Illegal break statement"
                    },
                ));
            }
        }
        self.expect_semi()?;
        Ok(if is_continue {
            Stmt::Continue(label)
        } else {
            Stmt::Break(label)
        })
    }

    fn throw_statement(&mut self) -> Result<Stmt, String> {
        let at = self.pos;
        self.pos += 1;
        // no line break after `throw`
        if self.nl_before() {
            return Err(self.error_at(at, "Illegal newline after throw"));
        }
        let e = self.expression()?;
        self.expect_semi()?;
        Ok(Stmt::Throw(e))
    }

    fn try_statement(&mut self) -> Result<Stmt, String> {
        self.pos += 1;
        let body = self.block()?;
        let mut param = None;
        let mut catch = None;
        if self.eat_kw(Kw::Catch) {
            if self.eat("(") {
                let mut names = Vec::new();
                param = Some(self.binding_pattern(&mut names)?);
                self.expect(")")?;
            }
            let stmts = self.block()?;
            // the catch clause's parameter is a lexical declaration of its block
            if let Some(cp) = &param {
                let mut bound = Vec::new();
                bound_names(cp, &mut bound);
                // (outside strict mode, `var` may redeclare it)
                let again = declared_names(&stmts, self.ctx.strict)
                    .into_iter()
                    .find(|n| bound.contains(n));
                if let Some(name) = again {
                    return Err(self.error(redeclared(&name)));
                }
            }
            catch = Some(stmts);
        }
        let mut final_ = None;
        if self.eat_kw(Kw::Finally) {
            final_ = Some(self.block()?);
        }
        if catch.is_none() && final_.is_none() {
            return Err(self.error("Missing catch or finally after try"));
        }
        Ok(Stmt::Try {
            body,
            param,
            catch,
            final_,
        })
    }

    fn switch_statement(&mut self) -> Result<Stmt, String> {
        self.pos += 1;
        self.expect("(")?;
        let disc = self.expression()?;
        self.expect(")")?;
        self.expect("{")?;
        let outer = self.ctx;
        self.ctx.top_level = false;
        // one scope for the whole body, which is a statement list of its own;
        // an unlabelled `break` leaves it
        self.ctx.single_statement = 0;
        self.breakable += 1;
        self.push_block();
        let cases = self.switch_body();
        self.scopes.pop();
        self.breakable -= 1;
        self.ctx = outer;
        let cases = cases?;
        self.expect("}")?;
        Ok(Stmt::Switch { disc, cases })
    }

    fn switch_body(&mut self) -> Result<Vec<SwitchCase>, String> {
        let mut cases = Vec::new();
        let mut default_seen = false;
        while self.at_kw(Kw::Case) || self.at_kw(Kw::Default) {
            let at = self.pos;
            let test = if self.eat_kw(Kw::Case) {
                Some(self.expression()?)
            } else {
                self.pos += 1;
                if default_seen {
                    return Err(
                        self.error_at(at, "More than one default clause in switch statement")
                    );
                }
                default_seen = true;
                None
            };
            self.expect(":")?;
            let mut body = Vec::new();
            while !self.at("}")
                && !self.at_eof()
                && !self.at_kw(Kw::Case)
                && !self.at_kw(Kw::Default)
            {
                body.push(self.statement()?);
            }
            cases.push(SwitchCase { test, body });
        }
        Ok(cases)
    }

    fn with_statement(&mut self) -> Result<Stmt, String> {
        let at = self.pos;
        self.pos += 1;
        if self.ctx.strict {
            return Err(self.error_at(at, "'with' statements are not allowed in strict mode"));
        }
        self.expect("(")?;
        let obj = self.expression()?;
        self.expect(")")?;
        let outer = self.ctx;
        self.ctx.top_level = false;
        let body = self.sub_statement();
        self.ctx = outer;
        Ok(Stmt::With {
            obj,
            body: Box::new(body?),
        })
    }

    fn labeled_statement(&mut self) -> Result<Stmt, String> {
        let at = self.pos;
        let Tok::Ident(label) = self.next_kind() else {
            unreachable!("a label is an identifier")
        };
        self.check_identifier_ref(&label, at)?;
        self.pos += 1; // ':'
        if self.labels.iter().any(|(l, _)| *l == label) {
            return Err(self.error_at(at, format!("Label '{label}' has already been declared")));
        }
        self.labels.push((label.clone(), false));
        let body = self.statement();
        self.labels.pop();
        let mut body = body?;
        if self.ctx.strict && matches!(body, Stmt::Func(_)) {
            return Err(self.error_at(
                at,
                "in strict mode code, functions can only be declared at top level or inside a block",
            ));
        }
        attach_label(&mut body, &label);
        Ok(Stmt::Labeled {
            label,
            body: Box::new(body),
        })
    }

    // ---- declarations

    /// A binding pattern: identifiers, object patterns, array patterns. The
    /// identifiers bound are appended to `names` with their positions.
    fn binding_pattern(&mut self, names: &mut Vec<(String, usize)>) -> Result<Pattern, String> {
        match self.peek() {
            Tok::Punct("{") => self.object_pattern(names),
            Tok::Punct("[") => self.array_pattern(names),
            Tok::Ident(_) => Ok(Pattern::Ident(self.binding_ident(names)?)),
            other => Err(self.error(format!("expected an identifier, found {}", describe(other)))),
        }
    }

    /// A binding identifier (the current token).
    fn binding_ident(&mut self, names: &mut Vec<(String, usize)>) -> Result<String, String> {
        let pos = self.pos;
        let name = match self.peek() {
            Tok::Ident(name) => name.clone(),
            other => {
                return Err(self.error(format!("expected an identifier, found {}", describe(other))))
            }
        };
        self.check_binding_name(&name, pos, self.ctx.strict)?;
        self.pos += 1;
        names.push((name.clone(), pos));
        Ok(name)
    }

    /// Whether `name` can be bound in code that is strict when `strict`.
    fn check_binding_name(&self, name: &str, pos: usize, strict: bool) -> Result<(), String> {
        if strict && is_strict_reserved(name) {
            return Err(self.error_at(pos, format!("'{name}' is a reserved word in strict mode")));
        }
        if strict && matches!(name, "eval" | "arguments") {
            return Err(self.error_at(pos, format!("'{name}' cannot be bound in strict mode")));
        }
        if name == "yield" && self.ctx.in_generator {
            return Err(self.error_at(
                pos,
                "'yield' cannot be used as a binding identifier in a generator",
            ));
        }
        if name == "await" && self.ctx.in_async {
            return Err(self.error_at(
                pos,
                "'await' cannot be used as a binding identifier in an async context",
            ));
        }
        Ok(())
    }

    /// Whether `name` may be read here.
    fn check_identifier_ref(&self, name: &str, pos: usize) -> Result<(), String> {
        if self.ctx.strict && is_strict_reserved(name) {
            return Err(self.error_at(pos, format!("'{name}' is a reserved word in strict mode")));
        }
        Ok(())
    }

    fn object_pattern(&mut self, names: &mut Vec<(String, usize)>) -> Result<Pattern, String> {
        self.expect("{")?;
        let mut props = Vec::new();
        let mut rest = None;
        if !self.at("}") {
            loop {
                if self.eat("...") {
                    // `{...rest}`: an identifier, and the last property
                    rest = Some(Box::new(PatElem {
                        target: Pattern::Ident(self.binding_ident(names)?),
                        default: None,
                    }));
                    break;
                }
                let (key, target) = if matches!(self.peek(), Tok::Ident(_))
                    && !matches!(self.peek_at(1), Tok::Punct(":"))
                {
                    // `{a}`: the key is the binding
                    let name = self.binding_ident(names)?;
                    (PropKey::Name(name.clone()), Pattern::Ident(name))
                } else {
                    let key = self.property_name()?;
                    self.expect(":")?;
                    let target = self.binding_pattern(names)?;
                    (key, target)
                };
                let default = if self.eat("=") {
                    Some(self.assignment()?)
                } else {
                    None
                };
                props.push((key, PatElem { target, default }));
                if !self.eat(",") || self.at("}") {
                    break;
                }
            }
        }
        self.expect("}")?;
        Ok(Pattern::Object { props, rest })
    }

    fn array_pattern(&mut self, names: &mut Vec<(String, usize)>) -> Result<Pattern, String> {
        self.expect("[")?;
        let mut elems = Vec::new();
        let mut rest = None;
        while !self.at("]") {
            if self.at(",") {
                // a hole: `[a, , b]`
                self.pos += 1;
                elems.push(None);
                continue;
            }
            if self.eat("...") {
                // `[a, ...rest]`: the last element
                rest = Some(Box::new(PatElem {
                    target: self.binding_pattern(names)?,
                    default: None,
                }));
                break;
            }
            let target = self.binding_pattern(names)?;
            let default = if self.eat("=") {
                Some(self.assignment()?)
            } else {
                None
            };
            elems.push(Some(PatElem { target, default }));
            if !self.eat(",") {
                break;
            }
        }
        self.expect("]")?;
        Ok(Pattern::Array { elems, rest })
    }

    /// A property name: an identifier, a keyword, a string or number
    /// literal, or `[expr]`.
    fn property_name(&mut self) -> Result<PropKey, String> {
        self.check_legacy()?;
        let key = match self.peek() {
            Tok::Punct("[") => return Ok(PropKey::Computed(Box::new(self.computed_key()?))),
            Tok::Ident(name) => PropKey::Name(name.clone()),
            Tok::Keyword(k) => PropKey::Name(k.as_str().to_string()),
            Tok::Str(s) => PropKey::Name(s.clone()),
            Tok::Num(v) => PropKey::Name(fmt_num(*v)),
            Tok::BigInt(digits) => PropKey::Name(digits.clone()),
            other => {
                return Err(self.error(format!(
                    "expected a property name, found {}",
                    describe(other)
                )))
            }
        };
        self.pos += 1;
        Ok(key)
    }

    // ---- functions and classes

    /// A function declaration; the current token is `function`, or `async`
    /// when `is_async`.
    fn function_declaration(&mut self, is_async: bool) -> Result<Stmt, String> {
        let at = self.pos;
        if self.ctx.strict && self.ctx.single_statement > 0 {
            return Err(self.error_at(
                at,
                "in strict mode code, functions can only be declared at top level or inside a block",
            ));
        }
        self.pos += 1 + usize::from(is_async);
        let is_generator = self.eat("*");
        let mut names = Vec::new();
        let name = self.binding_ident(&mut names)?;
        // in a block a function is a lexical declaration; at the top level of
        // a function body or program it is a `var`
        if !self.ctx.strict && self.ctx.single_statement > 0 {
            // (Annex B: outside strict mode, a function in statement position
            // is a `var` that may share its name with a lexical binding)
            self.declare_var_unchecked(&name, at);
        } else if self.scopes.last().is_some_and(|s| !s.is_function) {
            self.declare_lexical(&name, at, true)?;
        } else {
            self.declare_var(&name, at)?;
        }
        let head = FnHead {
            kind: FnKind::Function,
            is_async,
            is_generator,
        };
        Ok(Stmt::Func(self.function_rest(head, Some(name))?))
    }

    /// A function expression; the current token is `function`.
    fn function_expression(&mut self, is_async: bool) -> Result<Expr, String> {
        self.pos += 1;
        let is_generator = self.eat("*");
        // the name is bound in its own scope, whatever `yield` and `await`
        // mean around it: `function* g() { (function yield() {}); }`
        let mut names = Vec::new();
        let outer = self.ctx;
        self.ctx.in_generator = false;
        self.ctx.in_async = false;
        let name = if matches!(self.peek(), Tok::Ident(_)) {
            Some(self.binding_ident(&mut names)?)
        } else {
            None
        };
        self.ctx.in_generator = outer.in_generator;
        self.ctx.in_async = outer.in_async;
        let head = FnHead {
            kind: FnKind::Function,
            is_async,
            is_generator,
        };
        Ok(Expr::Func(self.function_rest(head, name)?))
    }

    /// Parameters and body of a function whose name is read; the current
    /// token is `(`.
    fn function_rest(&mut self, head: FnHead, name: Option<String>) -> Result<Rc<FuncDef>, String> {
        let saved = self.enter_function(head);
        let mut names = Vec::new();
        let def = self
            .expect("(")
            .and_then(|()| self.formal_params(&mut names))
            .and_then(|params| self.expect(")").map(|()| params))
            .and_then(|params| self.finish_function(head, name, params, names));
        self.leave_function(saved);
        def
    }

    /// An arrow function whose parameters are read; the current token is `=>`.
    fn arrow_rest(
        &mut self,
        is_async: bool,
        params: Vec<Param>,
        names: Vec<(String, usize)>,
    ) -> Result<Rc<FuncDef>, String> {
        let head = FnHead {
            kind: FnKind::Arrow,
            is_async,
            is_generator: false,
        };
        let saved = self.enter_function(head);
        let def = self.finish_function(head, None, params, names);
        self.leave_function(saved);
        def
    }

    /// Code in a function body starts with a clean slate: its own strictness
    /// rules, no labels or loops from what encloses it.
    fn enter_function(&mut self, head: FnHead) -> FnState {
        let saved = FnState {
            ctx: self.ctx,
            labels: std::mem::take(&mut self.labels),
            breakable: self.breakable,
            in_loops: self.in_loops,
        };
        self.ctx.top_level = false;
        self.ctx.in_function = true;
        self.ctx.in_generator = head.is_generator;
        // the `in` operator of a `for` head does not reach into a function body
        self.ctx.allow_in = true;
        // a function has its own `arguments`, and its statements are its own
        self.ctx.no_arguments = false;
        self.ctx.single_statement = 0;
        // an arrow is async, or inherits `await` from what encloses it
        self.ctx.in_async = head.is_async || (head.kind == FnKind::Arrow && saved.ctx.in_async);
        self.ctx.allow_super_call = head.kind == FnKind::Constructor
            || (head.kind == FnKind::Arrow && saved.ctx.allow_super_call);
        self.breakable = 0;
        self.in_loops = 0;
        saved
    }

    fn leave_function(&mut self, saved: FnState) {
        self.ctx = saved.ctx;
        self.labels = saved.labels;
        self.breakable = saved.breakable;
        self.in_loops = saved.in_loops;
    }

    /// Parameters up to `)`.
    fn formal_params(&mut self, names: &mut Vec<(String, usize)>) -> Result<Vec<Param>, String> {
        let mut params = Vec::new();
        while !self.at(")") {
            if self.eat("...") {
                params.push(Param {
                    pattern: self.binding_pattern(names)?,
                    default: None,
                    rest: true,
                });
                // the rest parameter is last; a trailing comma may follow it
                self.eat(",");
                break;
            }
            let pattern = self.binding_pattern(names)?;
            let default = if self.eat("=") {
                Some(self.assignment()?)
            } else {
                None
            };
            params.push(Param {
                pattern,
                default,
                rest: false,
            });
            if !self.eat(",") {
                break;
            }
        }
        Ok(params)
    }

    /// The body of a function, with the checks that need its parameters and
    /// its strictness together.
    fn finish_function(
        &mut self,
        head: FnHead,
        name: Option<String>,
        params: Vec<Param>,
        names: Vec<(String, usize)>,
    ) -> Result<Rc<FuncDef>, String> {
        if head.kind == FnKind::Arrow {
            // no line break before `=>`
            if self.nl_before() {
                return Err(self.unexpected());
            }
            self.expect("=>")?;
        }
        let strict_before = self.ctx.strict;
        let body = if head.kind == FnKind::Arrow && !self.at("{") {
            // a concise body: one expression, which it returns
            vec![Stmt::Return(Some(self.with_in(|p| p.assignment())?))]
        } else {
            self.expect("{")?;
            let mut scope = Scope::new(true);
            scope.params = names.iter().map(|(n, _)| n.clone()).collect();
            self.scopes.push(scope);
            let body = self.statement_list(true);
            self.scopes.pop();
            let body = body?;
            self.expect("}")?;
            body
        };
        let strict = self.ctx.strict;
        let simple = params
            .iter()
            .all(|p| !p.rest && p.default.is_none() && matches!(p.pattern, Pattern::Ident(_)));
        if strict && !strict_before && !simple {
            return Err(self.error(
                "Illegal 'use strict' directive in function with non-simple parameter list",
            ));
        }
        // the parameters were read before the body could switch strict mode
        // on: check them against the strictness the function ended up with.
        // Only a plain function with a simple parameter list may name a
        // parameter twice, and only outside strict mode.
        let no_duplicates = strict || !simple || head.kind != FnKind::Function;
        let mut seen: Vec<&str> = Vec::new();
        for (n, pos) in &names {
            self.check_binding_name(n, *pos, strict)?;
            if no_duplicates && seen.contains(&n.as_str()) {
                return Err(self.error_at(
                    *pos,
                    format!("Duplicate parameter name not allowed in this context: '{n}'"),
                ));
            }
            seen.push(n);
        }
        Ok(Rc::new(FuncDef {
            name,
            params,
            body,
            is_async: head.is_async,
            is_generator: head.is_generator,
            kind: head.kind,
            strict,
            uses_args: Cell::new(0),
        }))
    }

    /// A method: `super.x` is allowed in its body. The current token is `(`.
    fn method(&mut self, head: FnHead, name: Option<String>) -> Result<Rc<FuncDef>, String> {
        let outer_super = self.ctx.allow_super;
        self.ctx.allow_super = true;
        let def = self.function_rest(head, name);
        self.ctx.allow_super = outer_super;
        def
    }

    /// `class` is the current token. A declaration needs a name.
    fn class(&mut self, declaration: bool) -> Result<Rc<ClassDef>, String> {
        self.pos += 1;
        // a class is strict mode code, its name and its `extends` included
        let outer_strict = self.ctx.strict;
        self.ctx.strict = true;
        let mut names = Vec::new();
        let name = if matches!(self.peek(), Tok::Ident(_)) {
            Some(self.binding_ident(&mut names)?)
        } else if declaration {
            return Err(self.expected("a class name"));
        } else {
            None
        };
        let heritage = if self.eat_kw(Kw::Extends) {
            Some(self.lhs()?)
        } else {
            None
        };
        self.ctx.strict = outer_strict;
        self.expect("{")?;
        let saved = FnState {
            ctx: self.ctx,
            labels: std::mem::take(&mut self.labels),
            breakable: self.breakable,
            in_loops: self.in_loops,
        };
        // a class body is strict mode code. Its computed names and its
        // `extends` are evaluated where the class is defined: `await` and
        // `yield` keep the meaning they have there
        self.ctx.strict = true;
        self.ctx.top_level = false;
        self.ctx.in_function = false;
        self.ctx.allow_super = true;
        self.ctx.allow_super_call = false;
        self.breakable = 0;
        self.in_loops = 0;
        let members = self.class_body();
        self.leave_function(saved);
        Ok(Rc::new(ClassDef {
            name,
            heritage,
            members: members?,
        }))
    }

    fn class_body(&mut self) -> Result<Vec<ClassMember>, String> {
        let mut members = Vec::new();
        let mut ctors = 0;
        // the private names seen, with what each names: 1 a field or method,
        // 2 a getter, 4 a setter
        let mut privates: Vec<(String, u8)> = Vec::new();
        while !self.at("}") {
            if self.eat(";") {
                continue;
            }
            // `static` is a modifier, unless it is itself the member's name
            let is_static = self.at_ident("static")
                && !matches!(
                    self.peek_at(1),
                    Tok::Punct("(") | Tok::Punct("=") | Tok::Punct(";") | Tok::Punct("}")
                );
            if is_static {
                self.pos += 1;
            }
            if is_static && self.at("{") {
                // a static block is code of its own, like a function body
                let outer = self.ctx;
                self.ctx.in_generator = false;
                self.ctx.in_async = false;
                self.ctx.in_function = true;
                self.ctx.no_arguments = true;
                let block = self.with_in(|p| p.block());
                self.ctx = outer;
                members.push(ClassMember::StaticBlock(block?));
                continue;
            }
            let member = self.class_member(is_static)?;
            self.check_class_member(&member, &mut ctors, &mut privates)?;
            members.push(member);
        }
        self.expect("}")?;
        Ok(members)
    }

    fn class_member(&mut self, is_static: bool) -> Result<ClassMember, String> {
        // `get` and `set` introduce an accessor when a member name follows on
        // the same line; after a line break they name a field
        let accessor = |name: &str| {
            self.at_ident(name) && !self.nl_before_at(self.pos + 1) && self.starts_property_name(1)
        };
        let get = accessor("get");
        let set = accessor("set");
        let sync = FnHead {
            kind: FnKind::Method,
            is_async: false,
            is_generator: false,
        };
        if get || set {
            self.pos += 1;
            let key = self.member_name()?;
            let def = self.method(sync, key_name(&key))?;
            if get {
                if !def.params.is_empty() {
                    return Err(self.error("a getter must have no arguments"));
                }
                return Ok(ClassMember::Get {
                    key,
                    def,
                    is_static,
                });
            }
            if def.params.len() != 1 || def.params[0].rest {
                return Err(self.error("a setter must have exactly one argument"));
            }
            return Ok(ClassMember::Set {
                key,
                def,
                is_static,
            });
        }
        // `async` introduces an async method when a member name or `*` follows
        if self.at_ident("async")
            && !self.nl_before_at(self.pos + 1)
            && (matches!(self.peek_at(1), Tok::Punct("*")) || self.starts_property_name(1))
        {
            self.pos += 1;
            let head = FnHead {
                kind: FnKind::Method,
                is_async: true,
                is_generator: self.eat("*"),
            };
            let key = self.member_name()?;
            let def = self.method(head, key_name(&key))?;
            return Ok(ClassMember::Method {
                key,
                def,
                is_static,
            });
        }
        let head = if self.eat("*") {
            FnHead {
                kind: FnKind::Method,
                is_async: false,
                is_generator: true,
            }
        } else {
            sync
        };
        let key = self.member_name()?;
        if !self.at("(") {
            // a field: its initializer is code of its own, where `await`
            // and `yield` are not operators
            let init = if self.eat("=") {
                let outer = self.ctx;
                self.ctx.in_generator = false;
                self.ctx.in_async = false;
                self.ctx.no_arguments = true;
                let init = self.with_in(|p| p.assignment());
                self.ctx = outer;
                Some(init?)
            } else {
                None
            };
            self.expect_semi()?;
            return Ok(ClassMember::Field {
                key,
                init,
                is_static,
            });
        }
        // `constructor` is the constructor of a non-static method
        let head = if !is_static && matches!(&key, PropKey::Name(n) if n == "constructor") {
            FnHead {
                kind: FnKind::Constructor,
                ..head
            }
        } else {
            head
        };
        let def = self.method(head, key_name(&key))?;
        Ok(ClassMember::Method {
            key,
            def,
            is_static,
        })
    }

    /// What a class body may hold only once.
    fn check_class_member(
        &self,
        member: &ClassMember,
        ctors: &mut usize,
        privates: &mut Vec<(String, u8)>,
    ) -> Result<(), String> {
        use ClassMember as M;
        let (key, is_static, names) = match member {
            M::Method { key, is_static, .. } | M::Field { key, is_static, .. } => {
                (key, *is_static, 1)
            }
            M::Get { key, is_static, .. } => (key, *is_static, 2),
            M::Set { key, is_static, .. } => (key, *is_static, 4),
            M::StaticBlock(_) => return Ok(()),
        };
        let is = |name: &str| matches!(key, PropKey::Name(k) if k == name);
        if !is_static && is("constructor") {
            match member {
                // the constructor is a plain, non-static method: neither a
                // generator nor async
                M::Method { def, .. } => {
                    if def.is_generator || def.is_async {
                        return Err(
                            self.error("a class constructor may be neither a generator nor async")
                        );
                    }
                    *ctors += 1;
                    if *ctors > 1 {
                        return Err(self.error("a class may only have one constructor"));
                    }
                }
                M::Field { .. } => {
                    return Err(self.error("class may not have a field named 'constructor'"));
                }
                _ => {
                    return Err(self.error("class may not have a getter/setter named 'constructor'"))
                }
            }
        }
        if is_static && is("prototype") {
            return Err(self.error("class may not have a static member named 'prototype'"));
        }
        if let PropKey::Private(name) = key {
            // a getter and a setter may share a name; nothing else may
            if privates
                .iter()
                .any(|(seen, what)| seen == name && what & names != 0)
            {
                return Err(self.error(format!("Identifier '#{name}' has already been declared")));
            }
            match privates.iter_mut().find(|(seen, _)| seen == name) {
                Some(entry) => entry.1 |= names,
                None => privates.push((name.clone(), names)),
            }
        }
        Ok(())
    }

    /// A class member's name: a property name, or a private name.
    fn member_name(&mut self) -> Result<PropKey, String> {
        if let Tok::PrivateName(name) = self.peek() {
            let name = name.clone();
            self.pos += 1;
            return Ok(PropKey::Private(name));
        }
        self.property_name()
    }

    /// Whether a property name starts `off` tokens ahead.
    fn starts_property_name(&self, off: usize) -> bool {
        matches!(
            self.peek_at(off),
            Tok::Ident(_)
                | Tok::Keyword(_)
                | Tok::Str(_)
                | Tok::Num(_)
                | Tok::BigInt(_)
                | Tok::Punct("[")
                | Tok::PrivateName(_)
        )
    }

    // ---- object literals

    fn object_literal(&mut self) -> Result<Expr, String> {
        self.pos += 1;
        let mut props = Vec::new();
        while !self.at("}") {
            if self.eat("...") {
                props.push(PropDef::Spread(self.with_in(Self::assignment)?));
            } else if self.eat("*") {
                let key = self.property_name()?;
                let head = FnHead {
                    kind: FnKind::Method,
                    is_async: false,
                    is_generator: true,
                };
                let def = self.method(head, key_name(&key))?;
                props.push(PropDef::Method { key, def });
            } else {
                // `get`, `set` and `async` are modifiers when a property name follows
                let get = self.at_ident("get") && self.starts_property_name(1);
                let set = self.at_ident("set") && self.starts_property_name(1);
                if get || set {
                    self.pos += 1;
                    let key = self.property_name()?;
                    let head = FnHead {
                        kind: FnKind::Method,
                        is_async: false,
                        is_generator: false,
                    };
                    let def = self.method(head, key_name(&key))?;
                    props.push(if get {
                        PropDef::Get { key, def }
                    } else {
                        PropDef::Set { key, def }
                    });
                } else if self.at_ident("async")
                    && !self.nl_before_at(self.pos + 1)
                    && (matches!(self.peek_at(1), Tok::Punct("*")) || self.starts_property_name(1))
                {
                    self.pos += 1;
                    let head = FnHead {
                        kind: FnKind::Method,
                        is_async: true,
                        is_generator: self.eat("*"),
                    };
                    let key = self.property_name()?;
                    let def = self.method(head, key_name(&key))?;
                    props.push(PropDef::Method { key, def });
                } else {
                    props.push(self.property()?);
                }
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect("}")?;
        Ok(Expr::Object(props))
    }

    /// `key: value`, a method, or shorthand.
    fn property(&mut self) -> Result<PropDef, String> {
        let at = self.pos;
        let is_ident = matches!(self.peek(), Tok::Ident(_));
        let key = self.property_name()?;
        if self.at("(") {
            let head = FnHead {
                kind: FnKind::Method,
                is_async: false,
                is_generator: false,
            };
            let def = self.method(head, key_name(&key))?;
            return Ok(PropDef::Method { key, def });
        }
        if self.eat(":") {
            let value = self.with_in(Self::assignment)?;
            return Ok(PropDef::KeyValue { key, value });
        }
        // shorthand: `{a}`, or `{a = 1}` in a destructuring pattern
        let PropKey::Name(name) = key else {
            return Err(self.expected("':'"));
        };
        if !is_ident {
            return Err(self.expected("':'"));
        }
        self.check_identifier_ref(&name, at)?;
        let default = if self.eat("=") {
            Some(self.with_in(Self::assignment)?)
        } else {
            None
        };
        Ok(PropDef::Shorthand { name, default })
    }

    // ---- modules

    /// `import` is the current token, and not `import(` or `import.meta`.
    fn import_declaration(&mut self) -> Result<Stmt, String> {
        let at = self.pos;
        self.pos += 1;
        if !self.ctx.top_level {
            return Err(self.error_at(at, "import declarations may only appear at the top level"));
        }
        let mut names = Vec::new();
        let mut decl = ImportDecl {
            default: None,
            namespace: None,
            named: Vec::new(),
            source: None,
        };
        if let Tok::Str(source) = self.peek() {
            // `import "module"`
            decl.source = Some(source.clone());
            self.pos += 1;
            self.expect_semi()?;
            return Ok(Stmt::Import(Box::new(decl)));
        }
        if matches!(self.peek(), Tok::Ident(_)) {
            // `import name, ...`
            decl.default = Some(self.binding_ident(&mut names)?);
            self.eat(",");
        }
        if self.eat("*") {
            // `* as name`
            self.expect_ident("as")?;
            decl.namespace = Some(self.binding_ident(&mut names)?);
        } else if self.eat("{") {
            while !self.at("}") {
                decl.named.push(self.import_specifier(&mut names)?);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect("}")?;
        } else if decl.default.is_none() {
            return Err(self.expected("a binding"));
        }
        self.expect_ident("from")?;
        decl.source = Some(self.module_string()?);
        self.import_attributes()?;
        self.expect_semi()?;
        Ok(Stmt::Import(Box::new(decl)))
    }

    /// `name`, `name as binding`, or `"string" as binding`.
    fn import_specifier(
        &mut self,
        names: &mut Vec<(String, usize)>,
    ) -> Result<(String, String), String> {
        let is_ident = matches!(self.peek(), Tok::Ident(_));
        let imported = self.export_name()?;
        if self.eat_ident("as") {
            let local = self.binding_ident(names)?;
            return Ok((imported, local));
        }
        // the imported name is the binding: it must be a binding identifier
        if !is_ident {
            return Err(self.expected("'as'"));
        }
        let at = self.pos - 1;
        self.check_binding_name(&imported, at, self.ctx.strict)?;
        names.push((imported.clone(), at));
        Ok((imported.clone(), imported))
    }

    /// `export` is the current token.
    fn export_declaration(&mut self) -> Result<Stmt, String> {
        let at = self.pos;
        self.pos += 1;
        if !self.ctx.top_level {
            return Err(self.error_at(at, "export declarations may only appear at the top level"));
        }
        let decl = match self.peek() {
            Tok::Punct("*") => {
                self.pos += 1;
                let alias = if self.eat_ident("as") {
                    Some(self.export_name()?)
                } else {
                    None
                };
                self.expect_ident("from")?;
                let source = self.module_string()?;
                self.import_attributes()?;
                self.expect_semi()?;
                ExportDecl::Star { alias, source }
            }
            Tok::Punct("{") => {
                self.pos += 1;
                let mut specs = Vec::new();
                while !self.at("}") {
                    let local = self.export_name()?;
                    let exported = if self.eat_ident("as") {
                        self.export_name()?
                    } else {
                        local.clone()
                    };
                    specs.push((local, exported));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect("}")?;
                let source = if self.eat_ident("from") {
                    let source = self.module_string()?;
                    self.import_attributes()?;
                    Some(source)
                } else {
                    None
                };
                self.expect_semi()?;
                ExportDecl::Named { specs, source }
            }
            Tok::Keyword(Kw::Default) => {
                self.pos += 1;
                ExportDecl::Default(self.default_export()?)
            }
            Tok::Keyword(Kw::Var) => ExportDecl::Decl(Box::new(self.var_statement(VarKind::Var)?)),
            Tok::Keyword(Kw::Const) => {
                ExportDecl::Decl(Box::new(self.var_statement(VarKind::Const)?))
            }
            Tok::Ident(_) if self.at_ident("let") && self.let_declares() => {
                ExportDecl::Decl(Box::new(self.var_statement(VarKind::Let)?))
            }
            Tok::Keyword(Kw::Function) => {
                ExportDecl::Decl(Box::new(self.function_declaration(false)?))
            }
            Tok::Ident(_)
                if self.at_ident("async")
                    && matches!(self.peek_at(1), Tok::Keyword(Kw::Function))
                    && !self.nl_before_at(self.pos + 1) =>
            {
                ExportDecl::Decl(Box::new(self.function_declaration(true)?))
            }
            Tok::Keyword(Kw::Class) => {
                ExportDecl::Decl(Box::new(Stmt::ClassDecl(self.class(true)?)))
            }
            other => {
                return Err(self.error(format!("unexpected {} after 'export'", describe(other))))
            }
        };
        Ok(Stmt::Export(Box::new(decl)))
    }

    /// What `export default` names: a function or class (named or not), or
    /// an expression.
    fn default_export(&mut self) -> Result<DefaultExport, String> {
        let is_async_fn = self.at_ident("async")
            && matches!(self.peek_at(1), Tok::Keyword(Kw::Function))
            && !self.nl_before_at(self.pos + 1);
        if self.at_kw(Kw::Function) || is_async_fn {
            self.pos += 1 + usize::from(is_async_fn);
            let is_generator = self.eat("*");
            let mut names = Vec::new();
            let name = if matches!(self.peek(), Tok::Ident(_)) {
                Some(self.binding_ident(&mut names)?)
            } else {
                None
            };
            let head = FnHead {
                kind: FnKind::Function,
                is_async: is_async_fn,
                is_generator,
            };
            return Ok(DefaultExport::Func(self.function_rest(head, name)?));
        }
        if self.at_kw(Kw::Class) {
            return Ok(DefaultExport::Class(self.class(false)?));
        }
        let e = self.assignment()?;
        self.expect_semi()?;
        Ok(DefaultExport::Expr(e))
    }

    /// A module's export name: an identifier, a keyword, or a string.
    fn export_name(&mut self) -> Result<String, String> {
        match self.next_kind() {
            Tok::Ident(n) => Ok(n),
            Tok::Keyword(k) => Ok(k.as_str().to_string()),
            Tok::Str(s) => Ok(s),
            other => Err(self.error(format!(
                "expected an exported name, found {}",
                describe(&other)
            ))),
        }
    }

    /// The string a module is imported from or re-exported from.
    fn module_string(&mut self) -> Result<String, String> {
        match self.next_kind() {
            Tok::Str(s) => Ok(s),
            other => Err(self.error(format!(
                "expected a module specifier, found {}",
                describe(&other)
            ))),
        }
    }

    // ---- expressions

    /// Expression: assignments joined by commas.
    fn expression(&mut self) -> Result<Expr, String> {
        let first = self.assignment()?;
        if !self.at(",") {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat(",") {
            items.push(self.assignment()?);
        }
        Ok(Expr::Seq(items))
    }

    /// AssignmentExpression: an assignment, or an expression below it.
    fn assignment(&mut self) -> Result<Expr, String> {
        self.nested(|p| {
            // the logical operators of this expression are not those of what encloses it
            let outer = p.logic_mark;
            p.logic_mark = 0;
            let r = p.assignment_inner();
            p.logic_mark = outer;
            r
        })
    }

    fn assignment_inner(&mut self) -> Result<Expr, String> {
        let at = self.pos;
        let lhs = self.conditional()?;
        let op = match self.peek() {
            Tok::Punct("=") => AssignOp::Set,
            Tok::Punct(
                op @ ("+=" | "-=" | "*=" | "/=" | "%=" | "**=" | "<<=" | ">>=" | ">>>=" | "&="
                | "|=" | "^="),
            ) => AssignOp::Binary(&op[..op.len() - 1]),
            Tok::Punct(op @ ("&&=" | "||=" | "??=")) => AssignOp::Logical(&op[..2]),
            _ => return Ok(lhs),
        };
        self.pos += 1;
        let value = self.assignment()?;
        if op == AssignOp::Set {
            if let Expr::Object(_) | Expr::Array(_) = &lhs {
                // a destructuring assignment: `[a, b] = xs`, `({a, b} = o)`
                let pattern = self.refine_target(lhs)?;
                return Ok(Expr::Destructure {
                    pattern: Box::new(pattern),
                    value: Box::new(value),
                });
            }
        }
        self.check_target(&lhs, at, "invalid assignment target")?;
        Ok(Expr::Assign {
            target: Box::new(lhs),
            op,
            value: Box::new(value),
        })
    }

    /// `e`, which starts at token `at`, must be a simple assignment target:
    /// an identifier or a member access.
    fn check_target(&self, e: &Expr, at: usize, msg: &str) -> Result<(), String> {
        match e {
            Expr::Ident(name) => {
                if self.ctx.strict && matches!(name.as_str(), "eval" | "arguments") {
                    return Err(
                        self.error_at(at, format!("'{name}' cannot be assigned to in strict mode"))
                    );
                }
                Ok(())
            }
            Expr::Member { .. } => Ok(()),
            // `(a)` and `(a.b)` are targets
            Expr::Paren(inner) => match &**inner {
                Expr::Ident(_) | Expr::Member { .. } => self.check_target(inner, at, msg),
                _ => Err(self.error_at(at, msg)),
            },
            _ => Err(self.error_at(at, msg)),
        }
    }

    /// ConditionalExpression: `a ? b : c`, right-associative.
    fn conditional(&mut self) -> Result<Expr, String> {
        let c = self.binary(0)?;
        if !self.at("?") {
            return Ok(c);
        }
        self.pos += 1;
        let t = self.with_in(Self::assignment)?;
        self.expect(":")?;
        let f = self.with_in(Self::assignment)?;
        Ok(Expr::Cond {
            c: Box::new(c),
            t: Box::new(t),
            f: Box::new(f),
        })
    }

    /// Binary operators from `min_prec` up: left-associative, lowest first.
    fn binary(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut lhs = self.exponent()?;
        loop {
            let (op, prec): (&'static str, u8) = match self.peek() {
                Tok::Punct("??") => ("??", 1),
                Tok::Punct("||") => ("||", 2),
                Tok::Punct("&&") => ("&&", 3),
                Tok::Punct("|") => ("|", 4),
                Tok::Punct("^") => ("^", 5),
                Tok::Punct("&") => ("&", 6),
                Tok::Punct(op @ ("==" | "!=" | "===" | "!==")) => (*op, 7),
                Tok::Punct(op @ ("<" | ">" | "<=" | ">=")) => (*op, 8),
                Tok::Keyword(Kw::In) if self.ctx.allow_in => ("in", 8),
                Tok::Keyword(Kw::Instanceof) => ("instanceof", 8),
                Tok::Punct(op @ ("<<" | ">>" | ">>>")) => (*op, 9),
                Tok::Punct(op @ ("+" | "-")) => (*op, 10),
                Tok::Punct(op @ ("*" | "/" | "%")) => (*op, 11),
                _ => break,
            };
            if prec < min_prec {
                break;
            }
            // `??` may not be combined with `&&` or `||` without parentheses
            if (op == "??" && self.logic_mark & MARK_LOGIC != 0)
                || (matches!(op, "&&" | "||") && self.logic_mark & MARK_NULLISH != 0)
            {
                return Err(self.error(
                    "Nullish coalescing operator(??) requires parens when mixing with logical operators",
                ));
            }
            self.pos += 1;
            // the mark is set before the right side is parsed: an operator
            // there is combined with this one
            if matches!(op, "&&" | "||" | "??") {
                self.logic_mark |= if op == "??" { MARK_NULLISH } else { MARK_LOGIC };
            }
            let rhs = self.binary(prec + 1)?;
            lhs = if matches!(op, "&&" | "||" | "??") {
                Expr::Logical {
                    op,
                    l: Box::new(lhs),
                    r: Box::new(rhs),
                }
            } else {
                Expr::Binary {
                    op,
                    l: Box::new(lhs),
                    r: Box::new(rhs),
                }
            };
        }
        Ok(lhs)
    }

    /// ExponentiationExpression: a unary expression, optionally `**` an
    /// exponent (right-associative).
    fn exponent(&mut self) -> Result<Expr, String> {
        let outer = self.unary_mark;
        self.unary_mark = false;
        let mut base = self.unary()?;
        if self.at("**") {
            // `-a ** b` and `a++ ** b` need parentheses
            if self.unary_mark {
                return Err(self.error(
                    "unary operator used immediately before exponentiation expression; \
                     parenthesis must be used to disambiguate operator precedence",
                ));
            }
            self.pos += 1;
            let exp = self.exponent()?;
            base = Expr::Binary {
                op: "**",
                l: Box::new(base),
                r: Box::new(exp),
            };
        }
        self.unary_mark = outer;
        Ok(base)
    }

    /// UnaryExpression: a prefix operator, `yield`, or what is below it.
    fn unary(&mut self) -> Result<Expr, String> {
        self.nested(Self::unary_inner)
    }

    fn unary_inner(&mut self) -> Result<Expr, String> {
        let at = self.pos;
        let op: &'static str = match self.peek() {
            Tok::Punct("!") => "!",
            Tok::Punct("+") => "+",
            Tok::Punct("-") => "-",
            Tok::Punct("~") => "~",
            Tok::Keyword(Kw::Typeof) => "typeof",
            Tok::Keyword(Kw::Void) => "void",
            Tok::Keyword(Kw::Delete) => "delete",
            Tok::Ident(_) if self.ctx.in_generator && self.at_ident("yield") => {
                return self.yield_expression();
            }
            Tok::Ident(_) if self.at_ident("await") && self.await_is_operator() => {
                self.pos += 1;
                let e = self.unary()?;
                self.unary_mark = true;
                return Ok(Expr::Await(Box::new(e)));
            }
            Tok::Punct(op @ ("++" | "--")) => {
                // a prefix update
                let op = *op;
                self.pos += 1;
                let start = self.pos;
                let target = self.unary()?;
                self.check_target(&target, start, "invalid increment/decrement operand")?;
                self.unary_mark = true;
                return Ok(Expr::Update {
                    op,
                    post: false,
                    target: Box::new(target),
                });
            }
            _ => return self.lhs(),
        };
        self.pos += 1;
        let start = self.pos;
        let e = self.unary()?;
        // `delete x` of an unqualified identifier is an error in strict mode
        // (`delete (x)` is not: the operand is then no plain identifier)
        if op == "delete"
            && self.ctx.strict
            && matches!(e, Expr::Ident(_))
            && !matches!(self.tok(start).kind, Tok::Punct("("))
        {
            return Err(self.error_at(at, "delete of an unqualified identifier in strict mode"));
        }
        // a private field cannot be deleted
        if op == "delete"
            && matches!(
                e,
                Expr::Member {
                    prop: Prop::Private(_),
                    ..
                }
            )
        {
            return Err(self.error_at(at, "private fields cannot be deleted"));
        }
        self.unary_mark = true;
        Ok(Expr::Unary { op, e: Box::new(e) })
    }

    /// Whether `await` here is the operator: in an async context, or (a
    /// leniency for scripts) at the top level of a script when an operand
    /// follows that cannot follow an identifier.
    fn await_is_operator(&self) -> bool {
        if self.ctx.in_async {
            return true;
        }
        if self.ctx.in_function || self.ctx.module {
            return false;
        }
        match self.peek_at(1) {
            // `await + 1`, `await (x)` and `await [0]` keep their meaning
            // with `await` as an identifier
            Tok::Ident(_)
            | Tok::Num(_)
            | Tok::BigInt(_)
            | Tok::Str(_)
            | Tok::Regex(_)
            | Tok::Template(_)
            | Tok::Keyword(
                Kw::This
                | Kw::True
                | Kw::False
                | Kw::Null
                | Kw::Function
                | Kw::Class
                | Kw::New
                | Kw::Super
                | Kw::Typeof
                | Kw::Delete
                | Kw::Void,
            )
            | Tok::Punct("!")
            | Tok::Punct("~") => true,
            _ => false,
        }
    }

    /// `yield` in a generator; the current token is `yield`.
    fn yield_expression(&mut self) -> Result<Expr, String> {
        self.pos += 1;
        let star = self.eat("*");
        // no operand on the next line, or where one cannot start
        if !star && (self.nl_before() || !self.starts_expression()) {
            return Ok(Expr::Yield { arg: None, star });
        }
        let arg = self.assignment()?;
        self.unary_mark = true;
        Ok(Expr::Yield {
            arg: Some(Box::new(arg)),
            star,
        })
    }

    /// Whether an expression can start at the current token.
    fn starts_expression(&self) -> bool {
        matches!(
            self.peek(),
            Tok::Ident(_)
                | Tok::Num(_)
                | Tok::BigInt(_)
                | Tok::Str(_)
                | Tok::Regex(_)
                | Tok::Template(_)
                | Tok::Punct("(" | "[" | "{" | "+" | "-" | "!" | "~" | "++" | "--")
                | Tok::Keyword(
                    Kw::This
                        | Kw::True
                        | Kw::False
                        | Kw::Null
                        | Kw::Function
                        | Kw::Class
                        | Kw::New
                        | Kw::Super
                        | Kw::Typeof
                        | Kw::Delete
                        | Kw::Void
                        | Kw::Import
                )
        )
    }

    /// LeftHandSideExpression: a primary expression, `new`, or `super`,
    /// with its accesses, calls and optional chains.
    fn lhs(&mut self) -> Result<Expr, String> {
        self.nested(|p| {
            let start = p.pos;
            let base = if p.at_kw(Kw::New) {
                p.new_expression()?
            } else {
                p.primary()?
            };
            p.suffixes(start, base, true)
        })
    }

    /// MemberExpression: as `lhs`, but without calls (the callee of `new`).
    fn member_expression(&mut self) -> Result<Expr, String> {
        self.nested(|p| {
            let start = p.pos;
            let base = if p.at_kw(Kw::New) {
                p.new_expression()?
            } else {
                p.primary()?
            };
            p.suffixes(start, base, false)
        })
    }

    /// The accesses and calls after a primary expression (or a `new`
    /// expression) that started at token `start`.
    fn suffixes(&mut self, start: usize, mut e: Expr, allow_call: bool) -> Result<Expr, String> {
        // the accesses of an optional chain are steps of the chain
        let mut chained = matches!(e, Expr::OptChain(_));
        loop {
            match self.peek() {
                Tok::Punct(".") => {
                    self.pos += 1;
                    let prop = self.property_after_dot()?;
                    e = step(e, ChainStep::Member(prop), &mut chained);
                }
                Tok::Punct("[") => {
                    let key = self.computed_key()?;
                    e = step(
                        e,
                        ChainStep::Member(Prop::Computed(Box::new(key))),
                        &mut chained,
                    );
                }
                Tok::Punct("(") if allow_call => {
                    if matches!(e, Expr::Super) && !self.ctx.allow_super_call {
                        return Err(self.error("'super' call unexpected here"));
                    }
                    let args = self.arguments()?;
                    e = step(e, ChainStep::Call(args), &mut chained);
                }
                Tok::Punct("?.") => {
                    if !allow_call {
                        return Err(self.error("the callee of 'new' may not be an optional chain"));
                    }
                    self.pos += 1;
                    let st = match self.peek() {
                        Tok::Punct("[") => {
                            ChainStep::Member(Prop::Computed(Box::new(self.computed_key()?)))
                        }
                        Tok::Punct("(") => ChainStep::Call(self.arguments()?),
                        Tok::Template(t) if t.kind.starts_template() => {
                            ChainStep::Template(Rc::new(self.template_literal()?))
                        }
                        _ => ChainStep::Member(self.property_after_dot()?),
                    };
                    chained = true;
                    e = step(e, st, &mut chained);
                }
                // a tagged template (the `}` closing a substitution is not one)
                Tok::Template(t) if t.kind.starts_template() => {
                    let lit = Rc::new(self.template_literal()?);
                    e = step(e, ChainStep::Template(lit), &mut chained);
                }
                // a postfix update: no line break before it
                Tok::Punct(op @ ("++" | "--")) if !self.nl_before() => {
                    let op = *op;
                    self.pos += 1;
                    self.check_target(&e, start, "invalid increment/decrement operand")?;
                    self.unary_mark = true;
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

    /// `new` is the current token.
    fn new_expression(&mut self) -> Result<Expr, String> {
        self.pos += 1;
        if self.eat(".") {
            // `new.target`
            let at = self.pos;
            if !self.eat_ident("target") {
                return Err(self.expected("'target'"));
            }
            if !self.ctx.in_function {
                return Err(self.error_at(at, "'new.target' is only allowed in functions"));
            }
            return Ok(Expr::NewTarget);
        }
        // `new (expr)(...)`; otherwise the callee is a member expression
        let callee = if self.at("(") {
            self.primary()?
        } else {
            self.member_expression()?
        };
        let args = if self.at("(") {
            self.arguments()?
        } else {
            Vec::new()
        };
        Ok(Expr::New {
            callee: Box::new(callee),
            args,
        })
    }

    /// Arguments up to `)`; the current token is `(`.
    fn arguments(&mut self) -> Result<Vec<Arg>, String> {
        self.expect("(")?;
        let mut args = Vec::new();
        while !self.at(")") {
            if self.eat("...") {
                args.push(Arg::Spread(self.with_in(Self::assignment)?));
            } else {
                args.push(Arg::Expr(self.with_in(Self::assignment)?));
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(args)
    }

    /// PrimaryExpression.
    fn primary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Tok::Num(v) => {
                let v = *v;
                self.check_legacy()?;
                self.pos += 1;
                Ok(Expr::Num(v))
            }
            Tok::BigInt(digits) => {
                let digits = digits.clone();
                self.pos += 1;
                Ok(Expr::BigInt(digits))
            }
            Tok::Str(s) => {
                let s = s.clone();
                self.check_legacy()?;
                self.pos += 1;
                Ok(Expr::Str(s))
            }
            Tok::Regex(_) => {
                let Tok::Regex(r) = self.next_kind() else {
                    unreachable!("a regex token")
                };
                Ok(Expr::Regex(r))
            }
            Tok::Template(t) if t.kind.starts_template() => {
                let lit = self.template_literal()?;
                // an invalid escape leaves a template only fit for a tag
                if !lit.quasis.iter().all(|q| q.valid) {
                    return Err(self.error("Invalid escape sequence in template literal"));
                }
                Ok(Expr::Template(Box::new(lit)))
            }
            Tok::Ident(_) => self.identifier_or_async(),
            Tok::Keyword(Kw::This) => {
                self.pos += 1;
                Ok(Expr::This)
            }
            Tok::Keyword(Kw::True) => {
                self.pos += 1;
                Ok(Expr::Bool(true))
            }
            Tok::Keyword(Kw::False) => {
                self.pos += 1;
                Ok(Expr::Bool(false))
            }
            Tok::Keyword(Kw::Null) => {
                self.pos += 1;
                Ok(Expr::Null)
            }
            Tok::Keyword(Kw::Function) => self.function_expression(false),
            Tok::Keyword(Kw::Class) => self.class(false).map(Expr::Class),
            Tok::Keyword(Kw::Super) => {
                let at = self.pos;
                self.pos += 1;
                if !self.ctx.allow_super && !self.ctx.allow_super_call {
                    return Err(self.error_at(
                        at,
                        "unexpected 'super': it is only valid in a method of a class or object literal",
                    ));
                }
                Ok(Expr::Super)
            }
            Tok::Keyword(Kw::Import) => self.import_expression(),
            Tok::Punct("(") => self.parenthesized(),
            Tok::Punct("[") => self.array_literal(),
            Tok::Punct("{") => self.object_literal(),
            other => Err(self.error(format!("unexpected {}", describe(other)))),
        }
    }

    /// An identifier, or the `async` of `async function`, `async x => ...`
    /// and `async (...) => ...`.
    fn identifier_or_async(&mut self) -> Result<Expr, String> {
        let at = self.pos;
        let sync_arrow = FnHead {
            kind: FnKind::Arrow,
            is_async: false,
            is_generator: false,
        };
        let async_arrow = FnHead {
            is_async: true,
            ..sync_arrow
        };
        // `async => ...` has a parameter named `async`: it is not the keyword
        let plain = !self.at_ident("async") || matches!(self.peek_at(1), Tok::Punct("=>"));
        if plain {
            // `x => ...`: one parameter, an identifier
            if matches!(self.peek_at(1), Tok::Punct("=>")) && !self.nl_before_at(at + 1) {
                let mut names = Vec::new();
                let pattern = Pattern::Ident(self.binding_ident(&mut names)?);
                let params = vec![Param {
                    pattern,
                    default: None,
                    rest: false,
                }];
                return Ok(Expr::Func(self.arrow_rest(false, params, names)?));
            }
            let Tok::Ident(name) = self.next_kind() else {
                unreachable!("an identifier")
            };
            self.check_identifier_ref(&name, at)?;
            // a class field initializer or static block has no `arguments`
            if name == "arguments" && self.ctx.no_arguments {
                return Err(self.error_at(
                    at,
                    "'arguments' is not allowed in a class field initializer or static block",
                ));
            }
            return Ok(Expr::Ident(name));
        }
        // no line break between `async` and what it introduces
        if matches!(self.peek_at(1), Tok::Keyword(Kw::Function)) && !self.nl_before_at(at + 1) {
            self.pos += 1;
            return self.function_expression(true);
        }
        if matches!(self.peek_at(1), Tok::Ident(_))
            && !self.nl_before_at(at + 1)
            && matches!(self.peek_at(2), Tok::Punct("=>"))
            && !self.nl_before_at(at + 2)
        {
            // `async x => ...`: one parameter
            self.pos += 1;
            let mut names = Vec::new();
            let pattern = Pattern::Ident(self.binding_ident(&mut names)?);
            let params = vec![Param {
                pattern,
                default: None,
                rest: false,
            }];
            return Ok(Expr::Func(self.arrow_rest(true, params, names)?));
        }
        if matches!(self.peek_at(1), Tok::Punct("("))
            && !self.nl_before_at(at + 1)
            && self.arrow_ahead_at(at + 1)
        {
            self.pos += 1;
            return Ok(Expr::Func(self.function_rest(async_arrow, None)?));
        }
        self.pos += 1;
        Ok(Expr::Ident("async".to_string()))
    }

    /// `import(expr)` or `import.meta`; the current token is `import`.
    fn import_expression(&mut self) -> Result<Expr, String> {
        let at = self.pos;
        self.pos += 1;
        if self.eat(".") {
            let at = self.pos;
            if !self.eat_ident("meta") {
                return Err(self.expected("'meta'"));
            }
            if !self.ctx.module {
                return Err(self.error_at(at, "'import.meta' is only allowed in modules"));
            }
            return Ok(Expr::ImportMeta);
        }
        if !self.at("(") {
            // an import declaration cannot be where an expression is
            return Err(self.error_at(at, "unexpected 'import'"));
        }
        self.expect("(")?;
        let mut args = vec![Arg::Expr(self.with_in(Self::assignment)?)];
        if self.eat(",") {
            if self.at_kw(Kw::With) && matches!(self.peek_at(1), Tok::Punct("{")) {
                // `import(specifier, with { ... })`: import attributes, which
                // are read here and ignored
                self.import_attributes()?;
            } else if !self.at(")") {
                // `import(specifier, options)`
                args.push(Arg::Expr(self.with_in(Self::assignment)?));
            }
            // a trailing comma is allowed
            self.eat(",");
        }
        self.expect(")")?;
        Ok(Expr::Import(args))
    }

    /// The `with { key: value, ... }` clause of an import or a re-export
    /// (import attributes): read, and ignored. `with` is a reserved word
    /// everywhere else, so it is the keyword token here too.
    fn import_attributes(&mut self) -> Result<(), String> {
        if !(self.at_kw(Kw::With) && matches!(self.peek_at(1), Tok::Punct("{"))) {
            return Ok(());
        }
        self.pos += 1;
        self.expect("{")?;
        while !self.at("}") {
            self.property_name()?;
            self.expect(":")?;
            self.with_in(Self::assignment)?;
            if !self.eat(",") {
                break;
            }
        }
        self.expect("}")
    }

    /// A parenthesized expression, or an arrow function's parameter list.
    fn parenthesized(&mut self) -> Result<Expr, String> {
        if self.arrow_ahead() {
            let head = FnHead {
                kind: FnKind::Arrow,
                is_async: false,
                is_generator: false,
            };
            return Ok(Expr::Func(self.function_rest(head, None)?));
        }
        self.pos += 1;
        let e = self.with_in(|p| p.expression())?;
        self.expect(")")?;
        Ok(match e {
            // a parenthesized literal, or optional chain, is kept apart from
            // what follows it: a pattern may not be parenthesized, and a
            // chain ends at its `)`
            e @ (Expr::Object(_) | Expr::Array(_) | Expr::OptChain(_)) => Expr::Paren(Box::new(e)),
            e => e,
        })
    }

    /// The current token is `(`, and the `)` matching it is followed by `=>`
    /// on the same line: an arrow function's parameter list.
    fn arrow_ahead(&self) -> bool {
        self.arrow_ahead_at(self.pos)
    }

    /// Whether the `(` at token `open` is an arrow function's parameter list.
    fn arrow_ahead_at(&self, open: usize) -> bool {
        let close = self.close[open];
        close != 0 && matches!(self.tok(close).kind, Tok::Punct("=>")) && !self.tok(close).nl_before
    }

    fn array_literal(&mut self) -> Result<Expr, String> {
        self.pos += 1;
        let mut elems = Vec::new();
        while !self.at("]") {
            if self.at(",") {
                // a hole: `[a, , b]`
                self.pos += 1;
                elems.push(None);
                continue;
            }
            if self.eat("...") {
                elems.push(Some(ArrayElem::Spread(self.with_in(Self::assignment)?)));
            } else {
                elems.push(Some(ArrayElem::Expr(self.with_in(Self::assignment)?)));
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect("]")?;
        Ok(Expr::Array(elems))
    }

    /// A template literal; the current token is the text before its first
    /// substitution.
    fn template_literal(&mut self) -> Result<TemplateLit, String> {
        let mut quasis = Vec::new();
        let mut exprs = Vec::new();
        loop {
            let Tok::Template(chunk) = self.next_kind() else {
                unreachable!("a template token")
            };
            let more = chunk.kind.has_expr();
            quasis.push(TplString {
                cooked: chunk.cooked,
                raw: chunk.raw,
                valid: chunk.valid,
            });
            if !more {
                break;
            }
            exprs.push(self.with_in(|p| p.expression())?);
            // the `}` closing the substitution starts the next stretch of text
            match self.peek() {
                Tok::Template(t) if !t.kind.starts_template() => {}
                _ => return Err(self.expected("'}'")),
            }
        }
        Ok(TemplateLit { quasis, exprs })
    }

    /// The property after `.` or `?.`: any identifier name, or a private name.
    fn property_after_dot(&mut self) -> Result<Prop, String> {
        let prop = match self.peek() {
            Tok::Ident(name) => Prop::Ident(name.clone()),
            Tok::Keyword(k) => Prop::Ident(k.as_str().to_string()),
            Tok::PrivateName(name) => Prop::Private(name.clone()),
            other => {
                return Err(self.error(format!(
                    "expected a property name, found {}",
                    describe(other)
                )))
            }
        };
        self.pos += 1;
        Ok(prop)
    }

    /// The expression of a computed key; the current token is `[`.
    fn computed_key(&mut self) -> Result<Expr, String> {
        self.pos += 1;
        let outer = self.ctx;
        self.ctx.allow_in = true;
        let e = self.expression();
        self.ctx = outer;
        let e = e?;
        self.expect("]")?;
        Ok(e)
    }

    // ---- patterns read from expressions

    /// An expression that is the target of an assignment, read as a
    /// destructuring pattern: `[a, b] = xs`, `({a: x, ...r} = o)`.
    fn refine_target(&mut self, e: Expr) -> Result<Pattern, String> {
        let msg = "invalid destructuring assignment target";
        match e {
            Expr::Ident(name) => {
                self.check_target(&Expr::Ident(name.clone()), self.pos, msg)?;
                Ok(Pattern::Ident(name))
            }
            Expr::Member { obj, prop } => Ok(Pattern::Member { obj, prop }),
            // `(a)` and `(a.b)` are targets; a parenthesized pattern is not
            Expr::Paren(inner) => match *inner {
                Expr::Ident(_) | Expr::Member { .. } => self.refine_target(*inner),
                _ => Err(self.error(msg)),
            },
            Expr::Object(props) => {
                let mut out = Vec::new();
                let mut rest = None;
                let last = props.len().saturating_sub(1);
                for (i, prop) in props.into_iter().enumerate() {
                    match prop {
                        PropDef::KeyValue { key, value } => {
                            let (target, default) = self.target_or_default(value)?;
                            out.push((key, PatElem { target, default }));
                        }
                        PropDef::Shorthand { name, default } => out.push((
                            PropKey::Name(name.clone()),
                            PatElem {
                                target: Pattern::Ident(name),
                                default,
                            },
                        )),
                        PropDef::Spread(e) => {
                            if i != last {
                                return Err(self.error("the rest element must be last"));
                            }
                            rest = Some(Box::new(PatElem {
                                target: self.refine_target(e)?,
                                default: None,
                            }));
                        }
                        PropDef::Method { .. } | PropDef::Get { .. } | PropDef::Set { .. } => {
                            return Err(self.error(msg))
                        }
                    }
                }
                Ok(Pattern::Object { props: out, rest })
            }
            Expr::Array(elems) => {
                let mut out = Vec::new();
                let mut rest = None;
                let last = elems.len().saturating_sub(1);
                for (i, elem) in elems.into_iter().enumerate() {
                    let Some(elem) = elem else {
                        out.push(None);
                        continue;
                    };
                    match elem {
                        ArrayElem::Spread(e) => {
                            if i != last {
                                return Err(self.error("the rest element must be last"));
                            }
                            // a rest element has no default: `[...a = 1]` is
                            // an assignment, which is not a target
                            rest = Some(Box::new(PatElem {
                                target: self.refine_target(e)?,
                                default: None,
                            }));
                        }
                        ArrayElem::Expr(v) => {
                            let (target, default) = self.target_or_default(v)?;
                            out.push(Some(PatElem { target, default }));
                        }
                    }
                }
                Ok(Pattern::Array { elems: out, rest })
            }
            _ => Err(self.error(msg)),
        }
    }

    /// The value of a pattern element: a target, or `target = default`.
    fn target_or_default(&mut self, e: Expr) -> Result<(Pattern, Option<Expr>), String> {
        match e {
            Expr::Assign {
                target,
                op: AssignOp::Set,
                value,
            } => {
                let target = self.refine_target(*target)?;
                Ok((target, Some(*value)))
            }
            // a nested pattern with a default: `[{} = d] = xs`
            Expr::Destructure { pattern, value } => Ok((*pattern, Some(*value))),
            e => {
                let target = self.refine_target(e)?;
                Ok((target, None))
            }
        }
    }
}

/// One access or call after `e`. In an optional chain (`chained`) it is a
/// step of the chain, which starts with it; otherwise it wraps `e`.
fn step(e: Expr, st: ChainStep, chained: &mut bool) -> Expr {
    if *chained {
        if let Expr::OptChain(mut oc) = e {
            oc.steps.push(st);
            return Expr::OptChain(oc);
        }
        // the `?.` that opens the chain: what precedes is its base
        return Expr::OptChain(Box::new(OptChain {
            base: Box::new(e),
            steps: vec![st],
        }));
    }
    match st {
        ChainStep::Member(prop) => Expr::Member {
            obj: Box::new(e),
            prop,
        },
        ChainStep::Call(args) => Expr::Call {
            callee: Box::new(e),
            args,
        },
        ChainStep::Template(lit) => Expr::TaggedTemplate(Box::new(TaggedTemplate {
            tag: Box::new(e),
            lit,
        })),
    }
}
