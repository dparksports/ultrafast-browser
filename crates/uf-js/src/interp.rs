//! JS interpreter: values, scope chain, statement/expression evaluation,
//! builtin methods (String/Array), with receivers captured at property-get
//! time. DOM bindings are injected by the host as native functions.
//!
//! Nothing here recurses in proportion to what a script builds: shared
//! cells free their contents through an iterative teardown (see
//! `teardown`), string conversion stops at a nesting limit, and strings
//! stop at a length limit.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::Deref;
use std::rc::Rc;

use crate::parser::{Expr, ForInit, FuncDef, Prop, Stmt, VarKind};
use uf_dom::NodeRef;

// ---------------------------------------------------------------- values

pub type NativeFn = Rc<dyn Fn(&mut Interp, Vec<Value>) -> Result<Value, String>>;

// (Value has manual Debug below; Clone derived on the enum)
#[derive(Clone)]
pub enum Value {
    Num(f64),
    Str(String),
    Bool(bool),
    Undefined,
    Null,
    Object(Object),
    Array(Array),
    Function(Function),
    Native(Rc<NativeVal>),
    Class(Class),
    DomNode(NodeRef),
    /// `.style` accessor over a DOM node's inline style attribute.
    StyleProxy(NodeRef),
}

pub struct NativeVal {
    pub name: String,
    pub f: NativeFn,
}

/// A newtype over `Rc<cell>`: `Deref` reaches the `Rc`, so `a.borrow()`
/// and `a.borrow_mut()` read as they did on the bare pointer, `Clone`
/// shares the cell, and `Drop` gives it to the iterative teardown instead
/// of letting the `Rc`'s recursive drop glue free what it holds.
macro_rules! shared_cell {
    ($(#[$meta:meta])* $name:ident($cell:ty)) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name(Option<Rc<$cell>>);

        impl $name {
            /// Whether two values share one cell.
            pub fn ptr_eq(&self, other: &$name) -> bool {
                Rc::ptr_eq(self.rc(), other.rc())
            }

            // `None` only once `drop` has handed the cell over
            fn rc(&self) -> &Rc<$cell> {
                self.0.as_ref().expect("cell handed to the teardown")
            }
        }

        impl Deref for $name {
            type Target = Rc<$cell>;

            fn deref(&self) -> &Rc<$cell> {
                self.rc()
            }
        }

        impl From<Rc<$cell>> for $name {
            fn from(rc: Rc<$cell>) -> Self {
                Self(Some(rc))
            }
        }

        impl Drop for $name {
            /// Left in place, the `Rc` would free its contents recursively:
            /// one Rust stack frame set per level nested inside it.
            fn drop(&mut self) {
                if let Some(rc) = self.0.take() {
                    teardown::submit(teardown::Job::$name(rc));
                }
            }
        }
    };
}

shared_cell! {
    /// A JS array: a shared, growable list of elements.
    Array(RefCell<Vec<Value>>)
}

shared_cell! {
    /// A JS object: a shared property map.
    Object(RefCell<Obj>)
}

shared_cell! {
    /// A JS function: a shared closure.
    Function(Closure)
}

shared_cell! {
    /// A class value: shared, and it keeps its defining scope alive.
    Class(ClassVal)
}

impl Array {
    pub fn new(items: Vec<Value>) -> Self {
        Rc::new(RefCell::new(items)).into()
    }
}

impl Default for Array {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl Object {
    pub fn new(obj: Obj) -> Self {
        Rc::new(RefCell::new(obj)).into()
    }
}

impl Default for Object {
    fn default() -> Self {
        Self::new(Obj::default())
    }
}

impl Function {
    pub fn new(closure: Closure) -> Self {
        Rc::new(closure).into()
    }
}

impl Class {
    pub fn new(class: ClassVal) -> Self {
        Rc::new(class).into()
    }
}

/// Iterative teardown of nested values. An `Rc`'s drop glue recurses once
/// per nesting level, so freeing an array of arrays, a chain of objects or
/// of closures built by a script overflowed any stack. Every shared
/// structure is therefore released through one worklist per thread: the
/// drop that finds no teardown running starts one and drains it, while
/// the drops that happen inside the draining only append to it. Each
/// entry then loses one level of contents, whose own drops append again.
mod teardown {
    use super::{ClassVal, Closure, Env, Obj, Value};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A shared structure whose last reference just gave it up.
    pub(super) enum Job {
        Array(Rc<RefCell<Vec<Value>>>),
        Object(Rc<RefCell<Obj>>),
        Function(Rc<Closure>),
        Class(Rc<ClassVal>),
        Env(Rc<Env>),
    }

    struct Teardown {
        /// True while `work` is being drained.
        running: bool,
        /// Structures waiting to be dismantled. It keeps its capacity
        /// from one teardown to the next.
        work: Vec<Job>,
    }

    thread_local! {
        static STATE: RefCell<Teardown> = const {
            RefCell::new(Teardown {
                running: false,
                work: Vec::new(),
            })
        };
    }

    /// Give `job` to this thread's teardown: to the one draining further
    /// up the stack if there is one, otherwise to one started here that
    /// returns only when nothing is left.
    pub(super) fn submit(job: Job) {
        let started = STATE.try_with(|state| {
            let mut state = state.borrow_mut();
            state.work.push(job);
            !std::mem::replace(&mut state.running, true)
        });
        if started == Ok(true) {
            // Ends the teardown on the way out, unwinding or not
            let _running = Running;
            while let Ok(Some(job)) = STATE.try_with(|state| state.borrow_mut().work.pop()) {
                dismantle(job);
            }
        }
    }

    /// Ends the teardown it was created in; work left behind by a panic
    /// is dropped with none running, i.e. through the ordinary glue.
    struct Running;

    impl Drop for Running {
        fn drop(&mut self) {
            let leftover = STATE.try_with(|state| {
                let mut state = state.borrow_mut();
                state.running = false;
                if state.work.is_empty() {
                    None
                } else {
                    Some(std::mem::take(&mut state.work))
                }
            });
            // dropped outside the borrow: each entry may start a teardown
            drop(leftover);
        }
    }

    /// Free one level of `job`: what that drops is appended to the
    /// worklist by the wrappers' own `drop`, never recursed into.
    fn dismantle(job: Job) {
        match job {
            // shared with something else: letting go is a plain decrement
            Job::Array(rc) => drop(Rc::try_unwrap(rc).ok().map(RefCell::into_inner)),
            Job::Object(rc) => drop(Rc::try_unwrap(rc).ok().map(RefCell::into_inner)),
            // a closure keeps its scope and its bound `this` alive
            Job::Function(rc) => {
                if let Ok(Closure { env, this, .. }) = Rc::try_unwrap(rc) {
                    submit(Job::Env(env));
                    drop(this);
                }
            }
            Job::Class(rc) => {
                if let Ok(ClassVal { env, .. }) = Rc::try_unwrap(rc) {
                    submit(Job::Env(env));
                }
            }
            // `Env::drop` hands over the parent scope the same way
            Job::Env(rc) => drop(Rc::try_unwrap(rc).ok()),
        }
    }
}

#[derive(Default)]
pub struct Obj {
    pub props: HashMap<String, Value>,
    /// Keys of `props` in insertion order (what JSON.stringify emits).
    order: Vec<String>,
    /// Function or class this object was constructed by (`instanceof`).
    ctor: Option<Value>,
}

impl Obj {
    pub fn get(&self, k: &str) -> Value {
        self.props.get(k).cloned().unwrap_or(Value::Undefined)
    }

    pub fn set(&mut self, k: &str, v: Value) {
        let name = k.to_string();
        if self.props.insert(name.clone(), v).is_none() {
            self.order.push(name);
        }
    }

    /// Remove a property; false when there was none.
    pub fn remove(&mut self, k: &str) -> bool {
        self.order.retain(|n| n != k);
        self.props.remove(k).is_some()
    }

    /// Property keys in insertion order.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.order.iter()
    }
}

pub struct Closure {
    pub def: Rc<FuncDef>,
    pub env: Rc<Env>,
    /// `this` binding for method-style calls (None = global).
    pub this: Option<Value>,
}

pub struct Env {
    vars: RefCell<HashMap<String, Value>>,
    parent: Option<Rc<Env>>,
    // true at function/global scope: `var` declarations hoist here
    pub fn_scope: bool,
}

impl Drop for Env {
    /// A parent scope that only this one still holds would be freed through
    /// recursive glue, one frame set per scope level: hand it to the
    /// teardown instead. The variables need no such care: every value in
    /// them releases what it holds through its wrapper's `drop`.
    fn drop(&mut self) {
        if let Some(parent) = self.parent.take() {
            if Rc::strong_count(&parent) == 1 {
                teardown::submit(teardown::Job::Env(parent));
            }
            // otherwise `parent` is merely let go of here
        }
    }
}

impl Env {
    pub fn new(parent: Option<Rc<Env>>) -> Rc<Env> {
        Rc::new(Env {
            vars: RefCell::new(HashMap::new()),
            parent,
            fn_scope: false,
        })
    }

    // function-scope environment (var hoisting target)
    pub fn new_function(parent: Option<Rc<Env>>) -> Rc<Env> {
        Rc::new(Env {
            vars: RefCell::new(HashMap::new()),
            parent,
            fn_scope: true,
        })
    }

    // declare in the nearest function-or-global scope (`var` hoisting)
    pub fn declare_var(&self, name: &str, v: Value) {
        if self.fn_scope {
            self.declare(name, v);
        } else if let Some(p) = &self.parent {
            p.declare_var(name, v);
        } else {
            self.declare(name, v);
        }
    }

    pub fn lookup(&self, name: &str) -> Option<Value> {
        if let Some(v) = self.vars.borrow().get(name) {
            return Some(v.clone());
        }
        self.parent.as_ref().and_then(|p| p.lookup(name))
    }

    pub fn declare(&self, name: &str, v: Value) {
        self.vars.borrow_mut().insert(name.to_string(), v);
    }

    fn assign(&self, name: &str, v: Value) -> bool {
        if self.vars.borrow().contains_key(name) {
            self.vars.borrow_mut().insert(name.to_string(), v);
            true
        } else if let Some(p) = &self.parent {
            p.assign(name, v)
        } else {
            false
        }
    }
}

/// How deep string conversion descends into nested arrays. Anything
/// deeper renders as the empty string. Without a limit, an array that
/// contains itself never ran out of levels.
const MAX_STRING_DEPTH: usize = 64;

/// What a string-producing operation returns instead of allocating a
/// string past the interpreter's limit (V8's message for the same case).
pub const INVALID_STRING_LENGTH: &str = "Invalid string length";

/// Append `piece` to `out`, unless the result would be longer than
/// `max_len` bytes: then nothing is written and the string is not built.
/// The buffer never grows past `max_len` either.
pub(crate) fn push_str_limited(
    out: &mut String,
    piece: &str,
    max_len: usize,
) -> Result<(), String> {
    let new_len = out.len().saturating_add(piece.len());
    if new_len > max_len {
        return Err(INVALID_STRING_LENGTH.into());
    }
    if new_len > out.capacity() {
        // grow geometrically, but no further than the limit allows
        let target = out.capacity().saturating_mul(2).max(new_len).min(max_len);
        out.reserve_exact(target - out.len());
    }
    out.push_str(piece);
    Ok(())
}

impl Value {
    pub fn truthy(&self) -> bool {
        match self {
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
            Value::Bool(b) => *b,
            Value::Undefined | Value::Null => false,
            _ => true,
        }
    }

    pub fn num(&self) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::Str(s) => s.trim().parse().unwrap_or(f64::NAN),
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            _ => f64::NAN,
        }
    }

    /// The string a script sees for this value: what `'' + v`, `String(v)`
    /// and a property key make of it. Arrays join their elements with
    /// commas; nested no deeper than `MAX_STRING_DEPTH`.
    pub fn str_value(&self) -> String {
        // Unbounded, so only the nesting limit can stop it
        self.str_value_limited(usize::MAX).unwrap_or_default()
    }

    /// `str_value` as the evaluator runs it: a result longer than `max_len`
    /// bytes is `Err("Invalid string length")` instead of an allocation.
    pub fn str_value_limited(&self, max_len: usize) -> Result<String, String> {
        let mut out = String::new();
        self.write_string(&mut out, 0, max_len)?;
        Ok(out)
    }

    /// Append this value's string form to `out`.
    fn write_string(&self, out: &mut String, depth: usize, max_len: usize) -> Result<(), String> {
        match self {
            Value::Str(s) => push_str_limited(out, s, max_len),
            Value::Array(a) => {
                // An array this deep renders as the empty string, which is
                // also where a cycle (an array nested in itself) ends
                if depth >= MAX_STRING_DEPTH {
                    return Ok(());
                }
                let items = a.borrow();
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        push_str_limited(out, ",", max_len)?;
                    }
                    match v {
                        Value::Undefined | Value::Null => {}
                        other => other.write_string(out, depth + 1, max_len)?,
                    }
                }
                Ok(())
            }
            // nothing else nests: a short, fixed piece of text
            Value::Num(n) => push_str_limited(out, &fmt_num(*n), max_len),
            Value::Bool(b) => push_str_limited(out, if *b { "true" } else { "false" }, max_len),
            Value::Undefined => push_str_limited(out, "undefined", max_len),
            Value::Null => push_str_limited(out, "null", max_len),
            Value::Object(_) => push_str_limited(out, "[object Object]", max_len),
            Value::Function(f) => push_str_limited(
                out,
                &format!(
                    "function {}() {{ [code] }}",
                    f.def.name.as_deref().unwrap_or("")
                ),
                max_len,
            ),
            Value::Native(n) => push_str_limited(
                out,
                &format!("function {}() {{ [native code] }}", n.name),
                max_len,
            ),
            Value::DomNode(_) => push_str_limited(out, "[object Node]", max_len),
            Value::StyleProxy(_) => push_str_limited(out, "[object CSSStyleDeclaration]", max_len),
            Value::Class(_) => push_str_limited(out, "[class]", max_len),
        }
    }
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Bool(_) => "boolean",
            Value::Undefined => "undefined",
            Value::Null
            | Value::Object(_)
            | Value::Array(_)
            | Value::DomNode(_)
            | Value::StyleProxy(_)
            | Value::Class(_) => "object",
            Value::Function(_) | Value::Native(_) => "function",
        }
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.str_value())
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        strict_eq(self, other)
    }
}

pub fn fmt_num(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        let mut s = String::new();
        let _ = write!(s, "{n}");
        s
    }
}

// ---------------------------------------------------------------- interp

#[derive(Debug, Clone, Copy, PartialEq)]
enum Flow {
    Normal,
    Return,
    Break,
    Continue,
}

/// Recursion budget shared by JS calls, nested statements and nested
/// expression evaluation, one unit each. It bounds the native stack the
/// evaluator can use for any program: counting calls alone let nested
/// blocks multiply the frames per call until the OS killed the process.
/// The worst case (3000 statement frames) takes a few MB in release
/// builds, inside the host's 16 MB main-thread stack; debug frames are
/// several times larger and can still overflow it.
const MAX_RECURSION: usize = 3000;

/// Most elements a single indexed write may add to a dense array.
/// `a[1e9] = x` must fail as a script error instead of allocating them.
const MAX_ARRAY_GAP: usize = 1_000_000;

/// Longest string a script may build, in bytes: the order of the major
/// engines' limit. Without one, `s += s` in a loop ends in an allocation
/// abort. See `Interp::set_max_string_len`.
pub const MAX_STRING_LEN: usize = 1 << 28;

pub struct Interp {
    pub global: Rc<Env>,
    pub output: Vec<String>, // console.log sink
    depth: usize,
    /// Remaining units of the execution budget (statements + loop
    /// iterations); None = unlimited.
    fuel: Option<u64>,
    /// Longest string a script may build, in bytes.
    max_string_len: usize,
    dom_member: DomMemberFn,
    dom_set_member: DomSetMemberFn,
}

impl Default for Interp {
    fn default() -> Self {
        Self::new()
    }
}

impl Interp {
    pub fn new() -> Self {
        let no_get: DomMemberFn =
            Rc::new(|_it, _obj, key| Err(format!("DOM access unavailable: {key}")));
        let no_set: DomSetMemberFn =
            Rc::new(|_it, _obj, key, _v| Err(format!("DOM write unavailable: {key}")));
        Interp {
            global: Env::new(None),
            output: Vec::new(),
            depth: 0,
            fuel: None,
            max_string_len: MAX_STRING_LEN,
            dom_member: no_get,
            dom_set_member: no_set,
        }
    }

    /// Cap how many statements and loop iterations scripts may execute.
    /// `None` lifts the limit; setting a new budget re-arms an exhausted one.
    pub fn set_fuel(&mut self, fuel: Option<u64>) {
        self.fuel = fuel;
    }

    /// Cap how long a string may be, in bytes (`MAX_STRING_LEN` until a
    /// host says otherwise). A string-producing operation that would pass
    /// it fails with "Invalid string length" instead of allocating.
    pub fn set_max_string_len(&mut self, max: usize) {
        self.max_string_len = max;
    }

    /// The current string length limit, in bytes.
    pub fn max_string_len(&self) -> usize {
        self.max_string_len
    }

    /// Charge one unit of the execution budget, if one is set.
    fn burn(&mut self) -> Result<(), String> {
        if let Some(f) = self.fuel.as_mut() {
            if *f == 0 {
                return Err("script execution budget exhausted".into());
            }
            *f -= 1;
        }
        Ok(())
    }

    /// A value's string form as a script sees it, within the length limit.
    fn to_string(&self, v: &Value) -> Result<String, String> {
        v.str_value_limited(self.max_string_len)
    }

    /// The string form of `v` inside an error message. A value too long to
    /// convert is named rather than let the message fail.
    fn describe(&self, v: &Value) -> String {
        self.to_string(v)
            .unwrap_or_else(|_| "[too long to convert]".into())
    }

    /// The string form of `v` for concatenation: the string itself when
    /// it is one, so that joining strings copies each of them only once.
    fn text_of<'a>(&self, v: &'a Value) -> Result<Cow<'a, str>, String> {
        match v {
            Value::Str(s) => Ok(Cow::Borrowed(s)),
            other => self.to_string(other).map(Cow::Owned),
        }
    }

    /// Append `piece` to `out` unless that passes the length limit.
    pub(crate) fn push_str(&self, out: &mut String, piece: &str) -> Result<(), String> {
        push_str_limited(out, piece, self.max_string_len)
    }

    /// `s` in upper (`upper`) or lower case, within the length limit: a
    /// mapping that grows the string past it is refused, not allocated.
    fn change_case(&self, s: &str, upper: bool) -> Result<String, String> {
        let max_len = self.max_string_len;
        // ASCII letters map one to one: the result is as long as the input
        if s.is_ascii() {
            if s.len() > max_len {
                return Err(INVALID_STRING_LENGTH.into());
            }
            let mut out = s.to_string();
            if upper {
                out.make_ascii_uppercase();
            } else {
                out.make_ascii_lowercase();
            }
            return Ok(out);
        }
        // some mappings expand (`ß` becomes `SS`): write under the limit
        let mut out = String::new();
        let mut buf = [0u8; 4];
        let mut put = |c: char| push_str_limited(&mut out, c.encode_utf8(&mut buf), max_len);
        if upper {
            for c in s.chars().flat_map(char::to_uppercase) {
                put(c)?;
            }
        } else {
            for c in s.chars().flat_map(char::to_lowercase) {
                put(c)?;
            }
        }
        Ok(out)
    }

    /// `a` followed by `b`, unless the result would pass the length limit.
    fn concat(&self, a: &str, b: &str) -> Result<String, String> {
        let len = a.len().saturating_add(b.len());
        if len > self.max_string_len {
            return Err(INVALID_STRING_LENGTH.into());
        }
        let mut out = String::with_capacity(len);
        out.push_str(a);
        out.push_str(b);
        Ok(out)
    }

    /// The string form of `args[i]` within the length limit, or the empty
    /// string when there is no such argument.
    pub(crate) fn arg_str(&self, args: &[Value], i: usize) -> Result<String, String> {
        match args.get(i) {
            Some(v) => self.to_string(v),
            None => Ok(String::new()),
        }
    }

    /// The string forms of `args` joined by `sep`: one `console.log` line.
    pub(crate) fn joined(&self, args: &[Value], sep: &str) -> Result<String, String> {
        let mut out = String::new();
        for (i, v) in args.iter().enumerate() {
            if i > 0 {
                self.push_str(&mut out, sep)?;
            }
            let s = self.text_of(v)?;
            self.push_str(&mut out, &s)?;
        }
        Ok(out)
    }

    /// Evaluate a parsed program.
    pub fn run(&mut self, stmts: &[Stmt]) -> Result<Value, String> {
        let g = self.global.clone();
        Ok(self.exec_block(stmts, &g)?.0)
    }

    /// Run a block. Function declarations are bound up front; their
    /// statements are then no-ops, so they never undo a reassignment.
    /// The completion value is that of the last value-producing statement.
    fn exec_block(&mut self, stmts: &[Stmt], env: &Rc<Env>) -> Result<(Value, Flow), String> {
        for s in stmts {
            if let Stmt::Func(def) = s {
                declare_func(def, env);
            }
        }
        let mut last = Value::Undefined;
        for s in stmts {
            if let Stmt::Func(_) = s {
                self.burn()?;
                continue;
            }
            let (mut v, f) = self.exec_stmt(s, env)?;
            if f != Flow::Normal {
                // break/continue have no value of their own: the block's
                // last value rides along (what `eval` would show)
                if f != Flow::Return && matches!(v, Value::Undefined) {
                    v = last;
                }
                return Ok((v, f));
            }
            if !matches!(v, Value::Undefined) {
                last = v;
            }
        }
        Ok((last, Flow::Normal))
    }

    fn exec_stmt(&mut self, stmt: &Stmt, env: &Rc<Env>) -> Result<(Value, Flow), String> {
        self.burn()?;
        self.enter()?;
        let r = self.exec_stmt_inner(stmt, env);
        self.depth -= 1;
        r
    }

    fn exec_stmt_inner(&mut self, stmt: &Stmt, env: &Rc<Env>) -> Result<(Value, Flow), String> {
        match stmt {
            Stmt::ClassDecl(def) => {
                // declare the class value (constructor + methods attached at construction)
                let v = self.eval(&Expr::Class(def.clone()), env)?;
                env.declare(&def.name, v);
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Empty => Ok((Value::Undefined, Flow::Normal)),
            Stmt::Expr(e) => {
                let v = self.eval(e, env)?;
                Ok((v, Flow::Normal))
            }
            Stmt::Var(decls, kind) => {
                for (binding, init) in decls {
                    let v = match init {
                        Some(e) => self.eval(e, env)?,
                        None => Value::Undefined,
                    };
                    // var hoists to function scope; let/const are block-scoped
                    self.bind(binding.clone(), v, *kind, env)?;
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Func(def) => {
                declare_func(def, env);
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::If { c, t, e } => {
                if self.eval(c, env)?.truthy() {
                    self.exec_stmt(t, env)
                } else if let Some(e) = e {
                    self.exec_stmt(e, env)
                } else {
                    Ok((Value::Undefined, Flow::Normal))
                }
            }
            Stmt::While { c, body } => {
                loop {
                    // every iteration is budgeted, whatever the body is
                    self.burn()?;
                    if !self.eval(c, env)?.truthy() {
                        break;
                    }
                    let (v, f) = self.exec_stmt(body, env)?;
                    match f {
                        Flow::Break => break,
                        Flow::Return => return Ok((v, Flow::Return)),
                        _ => {}
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::DoWhile { c, body } => {
                loop {
                    self.burn()?;
                    let (v, f) = self.exec_stmt(body, env)?;
                    match f {
                        Flow::Break => break,
                        Flow::Return => return Ok((v, Flow::Return)),
                        _ => {}
                    }
                    if !self.eval(c, env)?.truthy() {
                        break;
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Switch { disc, cases } => {
                let d = self.eval(disc, env)?;
                // one scope for the whole body; cases fall through
                let senv = Env::new(Some(env.clone()));
                let mut default_at = cases.len();
                let mut start = cases.len();
                for (i, case) in cases.iter().enumerate() {
                    match &case.test {
                        Some(t) => {
                            if strict_eq(&d, &self.eval(t, &senv)?) {
                                start = i;
                                break;
                            }
                        }
                        None => default_at = i,
                    }
                }
                if start == cases.len() {
                    start = default_at;
                }
                let mut last = Value::Undefined;
                for case in &cases[start..] {
                    let (v, f) = self.exec_block(&case.body, &senv)?;
                    if matches!(f, Flow::Return | Flow::Continue) {
                        return Ok((v, f));
                    }
                    if !matches!(v, Value::Undefined) {
                        last = v;
                    }
                    // `break` ends the switch itself
                    if f == Flow::Break {
                        break;
                    }
                }
                Ok((last, Flow::Normal))
            }
            Stmt::ForOf {
                decl,
                iterable,
                body,
            } => {
                let it_val = self.eval(iterable, env)?;
                let items: Vec<Value> = match &it_val {
                    Value::Array(a) => a.borrow().clone(),
                    Value::Str(s) => s.chars().map(|c| Value::Str(c.into())).collect(),
                    other => {
                        return Err(format!("{} is not iterable", self.describe(other)));
                    }
                };
                for item in items {
                    self.burn()?;
                    let loop_env = Env::new(Some(env.clone()));
                    if let Some((kind, name)) = decl {
                        match kind {
                            VarKind::Var => loop_env.declare_var(name, item.clone()),
                            _ => loop_env.declare(name, item.clone()),
                        }
                    }
                    let (v, f) = self.exec_stmt(body, &loop_env)?;
                    match f {
                        Flow::Break => break,
                        Flow::Return => return Ok((v, Flow::Return)),
                        _ => {}
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                let loop_env = Env::new(Some(env.clone()));
                match init {
                    Some(ForInit::Var(decls, kind)) => {
                        for (binding, e) in decls {
                            let v = match e {
                                Some(e) => self.eval(e, &loop_env)?,
                                None => Value::Undefined,
                            };
                            self.bind(binding.clone(), v, *kind, &loop_env)?;
                        }
                    }
                    Some(ForInit::Expr(e)) => {
                        self.eval(e, &loop_env)?;
                    }
                    None => {}
                }
                loop {
                    self.burn()?;
                    let go_on = match cond {
                        Some(c) => self.eval(c, &loop_env)?.truthy(),
                        None => true,
                    };
                    if !go_on {
                        break;
                    }
                    let (v, f) = self.exec_stmt(body, &loop_env)?;
                    match f {
                        Flow::Break => break,
                        Flow::Return => return Ok((v, Flow::Return)),
                        _ => {}
                    }
                    if let Some(u) = update {
                        self.eval(u, &loop_env)?;
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e, env)?,
                    None => Value::Undefined,
                };
                Ok((v, Flow::Return))
            }
            Stmt::Block(stmts) => {
                let block_env = Env::new(Some(env.clone()));
                self.exec_block(stmts, &block_env)
            }
            Stmt::Break => Ok((Value::Undefined, Flow::Break)),
            Stmt::Continue => Ok((Value::Undefined, Flow::Continue)),
            Stmt::Throw(e) => {
                let v = self.eval(e, env)?;
                Err(self.to_string(&v)?)
            }
            Stmt::Try {
                body,
                param,
                catch,
                final_,
            } => {
                let block_env = Env::new(Some(env.clone()));
                // an escaping error goes through catch whenever there is one
                let outcome = match self.exec_block(body, &block_env) {
                    Err(msg) => match catch {
                        Some(catch_stmts) => {
                            let cenv = Env::new(Some(env.clone()));
                            if let Some(cp) = param {
                                cenv.declare(cp, Value::Str(msg));
                            }
                            self.exec_block(catch_stmts, &cenv)
                        }
                        None => Err(msg),
                    },
                    ok => ok,
                };
                // finally always runs; its own abrupt completion wins
                if let Some(fin) = final_ {
                    let fenv = Env::new(Some(env.clone()));
                    match self.exec_block(fin, &fenv) {
                        Ok((_, Flow::Normal)) => {}
                        other => return other,
                    }
                }
                outcome
            }
        }
    }

    pub fn eval(&mut self, e: &Expr, env: &Rc<Env>) -> Result<Value, String> {
        self.enter()?;
        let r = self.eval_inner(e, env);
        self.depth -= 1;
        r
    }

    fn eval_inner(&mut self, e: &Expr, env: &Rc<Env>) -> Result<Value, String> {
        match e {
            Expr::Num(v) => Ok(Value::Num(*v)),
            Expr::Str(s) => {
                if s.len() > self.max_string_len {
                    return Err(INVALID_STRING_LENGTH.into());
                }
                Ok(Value::Str(s.clone()))
            }
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Null => Ok(Value::Null),
            Expr::Undefined => Ok(Value::Undefined),
            Expr::Ident(name) => Ok(env.lookup(name).unwrap_or(Value::Undefined)),
            Expr::Class(def) => Ok(Value::Class(Class::new(ClassVal {
                name: def.name.clone(),
                ctor: def.ctor.clone(),
                methods: def.methods.clone(),
                statics: def.statics.clone(),
                env: env.clone(),
            }))),
            Expr::Func(def) => Ok(Value::Function(Function::new(Closure {
                def: def.clone(),
                env: env.clone(),
                this: None,
            }))),
            Expr::Object(props) => {
                let obj = Object::default();
                for (k, v) in props {
                    let val = self.eval(v, env)?;
                    obj.borrow_mut().set(k, val);
                }
                Ok(Value::Object(obj))
            }
            Expr::Array(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(self.eval(item, env)?);
                }
                Ok(Value::Array(Array::new(vals)))
            }
            Expr::New { callee, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                let f = self.eval(callee, env)?;
                self.construct(&f, vals)
            }
            Expr::Cond { c, t, f } => {
                if self.eval(c, env)?.truthy() {
                    self.eval(t, env)
                } else {
                    self.eval(f, env)
                }
            }
            Expr::Logical { op, l, r } => {
                let lv = self.eval(l, env)?;
                match (*op, lv.truthy()) {
                    ("&&", true) => self.eval(r, env),
                    ("&&", false) => Ok(lv),
                    ("||", true) => Ok(lv),
                    ("||", false) => self.eval(r, env),
                    _ => unreachable!(),
                }
            }
            Expr::Unary { op, e } => {
                // delete needs its operand unevaluated
                if *op == "delete" {
                    return self.eval_delete(e, env);
                }
                let v = self.eval(e, env)?;
                match *op {
                    "!" => Ok(Value::Bool(!v.truthy())),
                    "-" => Ok(Value::Num(-v.num())),
                    "+" => Ok(Value::Num(v.num())),
                    "void" => Ok(Value::Undefined),
                    "typeof" => {
                        let is_undef_ident = if let Expr::Ident(n) = &**e {
                            env.lookup(n).is_none()
                        } else {
                            false
                        };
                        Ok(Value::Str(if is_undef_ident {
                            "undefined".to_string()
                        } else {
                            v.type_name().to_string()
                        }))
                    }
                    // single-threaded engine: every awaited value is already
                    // settled, so await just unwraps to the value
                    "await" => Ok(v),
                    _ => Err(format!("unknown operator {op}")),
                }
            }
            Expr::Update { op, post, target } => {
                let old = self.eval(target, env)?.num();
                let new = if *op == "++" { old + 1.0 } else { old - 1.0 };
                self.assign_to(target, Value::Num(new), env)?;
                Ok(if *post {
                    Value::Num(old)
                } else {
                    Value::Num(new)
                })
            }
            Expr::Binary { op, l, r } => {
                let lv = self.eval(l, env)?;
                let rv = self.eval(r, env)?;
                self.binary(op, lv, rv)
            }
            Expr::Assign { target, op, value } => {
                let rhs = self.eval(value, env)?;
                let final_v = if *op == "=" {
                    rhs
                } else {
                    let cur = self.eval(target, env)?;
                    self.binary(&op[0..1], cur, rhs)?
                };
                self.assign_to(target, final_v.clone(), env)?;
                Ok(final_v)
            }
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = match prop {
                    Prop::Ident(name) => name.clone(),
                    Prop::Computed(ix) => {
                        let v = self.eval(ix, env)?;
                        self.to_string(&v)?
                    }
                };
                self.get_member(&ov, &key)
            }
            Expr::Call { callee, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                // method call: evaluate the receiver once, bind `this`
                if let Expr::Member { obj, prop } = &**callee {
                    let ov = self.eval(obj, env)?;
                    let key = match prop {
                        Prop::Ident(name) => name.clone(),
                        Prop::Computed(ix) => {
                            let v = self.eval(ix, env)?;
                            self.to_string(&v)?
                        }
                    };
                    let f = self.get_member(&ov, &key)?;
                    return self.call_value(&f, vals, Some(ov));
                }
                let f = self.eval(callee, env)?;
                self.call_value(&f, vals, None)
            }
        }
    }

    fn binary(&mut self, op: &str, lv: Value, rv: Value) -> Result<Value, String> {
        let v = match op {
            "+" => {
                if matches!(lv, Value::Str(_)) || matches!(rv, Value::Str(_)) {
                    let (l, r) = (self.text_of(&lv)?, self.text_of(&rv)?);
                    Value::Str(self.concat(&l, &r)?)
                } else {
                    Value::Num(lv.num() + rv.num())
                }
            }
            "-" => Value::Num(lv.num() - rv.num()),
            "*" => Value::Num(lv.num() * rv.num()),
            "/" => Value::Num(lv.num() / rv.num()),
            "%" => Value::Num(lv.num() % rv.num()),
            "<" | ">" | "<=" | ">=" => {
                let cmp = match (&lv, &rv) {
                    // compared in place: no copy of either string
                    (Value::Str(a), Value::Str(b)) => match op {
                        "<" => a < b,
                        ">" => a > b,
                        "<=" => a <= b,
                        _ => a >= b,
                    },
                    _ => {
                        let (a, b) = (lv.num(), rv.num());
                        if a.is_nan() || b.is_nan() {
                            false
                        } else {
                            match op {
                                "<" => a < b,
                                ">" => a > b,
                                "<=" => a <= b,
                                _ => a >= b,
                            }
                        }
                    }
                };
                Value::Bool(cmp)
            }
            "==" => Value::Bool(loose_eq(&lv, &rv)),
            "!=" => Value::Bool(!loose_eq(&lv, &rv)),
            "===" => Value::Bool(strict_eq(&lv, &rv)),
            "!==" => Value::Bool(!strict_eq(&lv, &rv)),
            "in" => {
                let k = self.to_string(&lv)?;
                let found = match &rv {
                    Value::Object(o) => o.borrow().props.contains_key(&k),
                    Value::Array(a) => k.parse::<usize>().is_ok_and(|i| i < a.borrow().len()),
                    Value::Class(cv) => cv.statics.iter().any(|(n, _)| *n == k),
                    Value::Undefined
                    | Value::Null
                    | Value::Num(_)
                    | Value::Str(_)
                    | Value::Bool(_) => {
                        return Err(format!(
                            "Cannot use 'in' operator to search for '{k}' in {}",
                            self.describe(&rv)
                        ))
                    }
                    _ => false,
                };
                Value::Bool(found)
            }
            "instanceof" => {
                if !matches!(rv, Value::Function(_) | Value::Class(_) | Value::Native(_)) {
                    return Err("Right-hand side of 'instanceof' is not callable".into());
                }
                // only a direct `new C` link is known: there are no prototype
                // chains yet, so `extends` hierarchies are not tracked
                Value::Bool(match &lv {
                    Value::Object(o) => o.borrow().ctor.as_ref().is_some_and(|c| strict_eq(c, &rv)),
                    _ => false,
                })
            }
            _ => return Err(format!("unknown operator {op}")),
        };
        Ok(v)
    }

    /// `delete obj.prop` removes an own property; any other operand is
    /// just evaluated and yields true (sloppy-mode behaviour).
    fn eval_delete(&mut self, e: &Expr, env: &Rc<Env>) -> Result<Value, String> {
        if let Expr::Member { obj, prop } = e {
            let ov = self.eval(obj, env)?;
            let key = match prop {
                Prop::Ident(name) => name.clone(),
                Prop::Computed(ix) => {
                    let v = self.eval(ix, env)?;
                    self.to_string(&v)?
                }
            };
            match &ov {
                Value::Object(o) => {
                    o.borrow_mut().remove(&key);
                }
                Value::Array(a) => {
                    if let Ok(i) = key.parse::<usize>() {
                        if let Some(slot) = a.borrow_mut().get_mut(i) {
                            *slot = Value::Undefined;
                        }
                    }
                }
                _ => {}
            }
        } else {
            self.eval(e, env)?;
        }
        Ok(Value::Bool(true))
    }

    fn assign_to(&mut self, target: &Expr, value: Value, env: &Rc<Env>) -> Result<(), String> {
        match target {
            Expr::Ident(name) => {
                if !env.assign(name, value.clone()) {
                    // implicit global
                    self.global.declare(name, value);
                }
                Ok(())
            }
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = match prop {
                    Prop::Ident(name) => name.clone(),
                    Prop::Computed(ix) => {
                        let v = self.eval(ix, env)?;
                        self.to_string(&v)?
                    }
                };
                self.set_member(&ov, &key, value)
            }
            _ => Err("invalid assignment target".into()),
        }
    }

    /// Property get; array/string methods capture their receiver.
    pub fn get_member(&mut self, obj: &Value, key: &str) -> Result<Value, String> {
        match obj {
            Value::Array(a) => {
                let recv = a.clone();
                if let Ok(ix) = key.parse::<usize>() {
                    return Ok(a.borrow().get(ix).cloned().unwrap_or(Value::Undefined));
                }
                match key {
                    "length" => Ok(Value::Num(a.borrow().len() as f64)),
                    "push" => Ok(native("push", move |_it, mut args| {
                        recv.borrow_mut().extend(args.drain(..));
                        Ok(Value::Num(recv.borrow().len() as f64))
                    })),
                    "pop" => Ok(native("pop", move |_it, _args| {
                        Ok(recv.borrow_mut().pop().unwrap_or(Value::Undefined))
                    })),
                    "join" => Ok(native("join", move |it, args| {
                        let sep = match args.first() {
                            Some(v) => it.to_string(v)?,
                            None => ",".to_string(),
                        };
                        let max_len = it.max_string_len();
                        let mut out = String::new();
                        let items = recv.borrow();
                        for (i, v) in items.iter().enumerate() {
                            if i > 0 {
                                it.push_str(&mut out, &sep)?;
                            }
                            match v {
                                Value::Undefined | Value::Null => {}
                                // nested arrays join with commas, as `'' +` has them
                                other => other.write_string(&mut out, 1, max_len)?,
                            }
                        }
                        Ok(Value::Str(out))
                    })),
                    "indexOf" => Ok(native("indexOf", move |_it, args| {
                        let want = args.first().cloned().unwrap_or(Value::Undefined);
                        let idx = recv
                            .borrow()
                            .iter()
                            .position(|v| strict_eq(v, &want))
                            .map(|i| i as f64)
                            .unwrap_or(-1.0);
                        Ok(Value::Num(idx))
                    })),
                    "includes" => Ok(native("includes", move |_it, args| {
                        let want = args.first().cloned().unwrap_or(Value::Undefined);
                        Ok(Value::Bool(
                            recv.borrow().iter().any(|v| strict_eq(v, &want)),
                        ))
                    })),
                    // the iterating methods snapshot the receiver: a callback
                    // may mutate the array, and must not run under a borrow
                    "map" => Ok(native("map", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items = recv.borrow().clone();
                        let mut out = Vec::with_capacity(items.len());
                        for (i, v) in items.into_iter().enumerate() {
                            out.push(it.call_value(&cb, vec![v, Value::Num(i as f64)], None)?);
                        }
                        Ok(Value::Array(Array::new(out)))
                    })),
                    "filter" => Ok(native("filter", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items = recv.borrow().clone();
                        let mut out = Vec::new();
                        for (i, v) in items.into_iter().enumerate() {
                            let keep = it
                                .call_value(&cb, vec![v.clone(), Value::Num(i as f64)], None)?
                                .truthy();
                            if keep {
                                out.push(v);
                            }
                        }
                        Ok(Value::Array(Array::new(out)))
                    })),
                    "forEach" => Ok(native("forEach", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items = recv.borrow().clone();
                        for (i, v) in items.into_iter().enumerate() {
                            it.call_value(&cb, vec![v, Value::Num(i as f64)], None)?;
                        }
                        Ok(Value::Undefined)
                    })),
                    "reduce" => Ok(native("reduce", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let init = args.get(1).cloned();
                        let items = recv.borrow().clone();
                        let had_init = init.is_some();
                        let mut acc = match init {
                            Some(v) => v,
                            None => match items.first() {
                                Some(v) => v.clone(),
                                None => {
                                    return Err("reduce of empty array with no initial value".into())
                                }
                            },
                        };
                        let start = if had_init { 0 } else { 1 };
                        for (i, v) in items.iter().enumerate().skip(start) {
                            acc = it.call_value(
                                &cb,
                                vec![acc.clone(), v.clone(), Value::Num(i as f64)],
                                None,
                            )?;
                        }
                        Ok(acc)
                    })),
                    "find" => Ok(native("find", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items = recv.borrow().clone();
                        for (i, v) in items.into_iter().enumerate() {
                            let hit = it
                                .call_value(&cb, vec![v.clone(), Value::Num(i as f64)], None)?
                                .truthy();
                            if hit {
                                return Ok(v);
                            }
                        }
                        Ok(Value::Undefined)
                    })),
                    "some" => Ok(native("some", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items = recv.borrow().clone();
                        for (i, v) in items.into_iter().enumerate() {
                            let hit = it.call_value(&cb, vec![v, Value::Num(i as f64)], None)?;
                            if hit.truthy() {
                                return Ok(Value::Bool(true));
                            }
                        }
                        Ok(Value::Bool(false))
                    })),
                    "every" => Ok(native("every", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items = recv.borrow().clone();
                        for (i, v) in items.into_iter().enumerate() {
                            let ok = it.call_value(&cb, vec![v, Value::Num(i as f64)], None)?;
                            if !ok.truthy() {
                                return Ok(Value::Bool(false));
                            }
                        }
                        Ok(Value::Bool(true))
                    })),
                    "slice" => Ok(native("slice", move |_it, args| {
                        let len = recv.borrow().len() as f64;
                        let start = norm_index(args.first().map(|v| v.num()).unwrap_or(0.0), len);
                        let end = norm_index(args.get(1).map(|v| v.num()).unwrap_or(len), len);
                        let out: Vec<Value> =
                            recv.borrow()[start as usize..end.max(start) as usize].to_vec();
                        Ok(Value::Array(Array::new(out)))
                    })),
                    _ => Ok(Value::Undefined),
                }
            }
            Value::Str(s) => {
                let recv = s.clone();
                match key {
                    "length" => Ok(Value::Num(s.chars().count() as f64)),
                    "toUpperCase" => Ok(native("toUpperCase", move |it, _a| {
                        it.change_case(&recv, true).map(Value::Str)
                    })),
                    "toLowerCase" => Ok(native("toLowerCase", move |it, _a| {
                        it.change_case(&recv, false).map(Value::Str)
                    })),
                    "trim" => Ok(native("trim", move |_it, _a| {
                        Ok(Value::Str(recv.trim().into()))
                    })),
                    "slice" => Ok(native("slice", move |_it, args| {
                        let chars: Vec<char> = recv.chars().collect();
                        let len = chars.len() as f64;
                        let start = norm_index(args.first().map(|v| v.num()).unwrap_or(0.0), len);
                        let end = norm_index(args.get(1).map(|v| v.num()).unwrap_or(len), len);
                        let e = (end.max(start) as usize).min(chars.len());
                        Ok(Value::Str(chars[start as usize..e].iter().collect()))
                    })),
                    "indexOf" => Ok(native("indexOf", move |it, args| {
                        let needle = it.arg_str(&args, 0)?;
                        Ok(Value::Num(
                            recv.find(&needle)
                                .map(|b| recv[..b].chars().count() as f64)
                                .unwrap_or(-1.0),
                        ))
                    })),
                    "includes" => Ok(native("includes", move |it, args| {
                        let needle = it.arg_str(&args, 0)?;
                        Ok(Value::Bool(recv.contains(&needle)))
                    })),
                    "charAt" => Ok(native("charAt", move |_it, args| {
                        let i = args.first().map(|v| v.num()).unwrap_or(0.0) as usize;
                        Ok(Value::Str(
                            recv.chars().nth(i).map(String::from).unwrap_or_default(),
                        ))
                    })),
                    "split" => Ok(native("split", move |it, args| {
                        let parts: Vec<Value> = match args.first() {
                            None => vec![Value::Str(recv.clone())],
                            Some(v) => match it.to_string(v)? {
                                sep if sep.is_empty() => {
                                    recv.chars().map(|c| Value::Str(c.into())).collect()
                                }
                                sep => recv
                                    .split(&sep)
                                    .map(|p| Value::Str(p.to_string()))
                                    .collect(),
                            },
                        };
                        Ok(Value::Array(Array::new(parts)))
                    })),
                    "replace" => Ok(native("replace", move |it, args| {
                        let from = it.arg_str(&args, 0)?;
                        let to = it.arg_str(&args, 1)?;
                        // One occurrence of `from` becomes `to`, so that is
                        // all the result can grow by (`s.replace('x', s)`
                        // doubles `s`: in a loop that used to abort).
                        let replaced = if recv.contains(&from) { from.len() } else { 0 };
                        let growth = to.len().saturating_sub(replaced);
                        if recv.len().saturating_add(growth) > it.max_string_len() {
                            return Err(INVALID_STRING_LENGTH.into());
                        }
                        Ok(Value::Str(recv.replacen(&from, &to, 1)))
                    })),
                    "concat" => Ok(native("concat", move |it, args| {
                        let mut out = String::new();
                        it.push_str(&mut out, &recv)?;
                        for a in &args {
                            let s = it.text_of(a)?;
                            it.push_str(&mut out, &s)?;
                        }
                        Ok(Value::Str(out))
                    })),
                    _ => Ok(Value::Undefined),
                }
            }
            Value::Undefined | Value::Null => Err(format!(
                "Cannot read properties of undefined (reading '{key}')"
            )),
            Value::Class(cv) => {
                // static members live on the class itself
                for (sname, sdef) in &cv.statics {
                    if sname == key {
                        return Ok(Value::Function(Function::new(Closure {
                            def: Rc::new(sdef.clone()),
                            env: cv.env.clone(),
                            this: None,
                        })));
                    }
                }
                Ok(Value::Undefined)
            }
            Value::Object(o) => Ok(o.borrow().get(key)),
            // DOM property access is host-provided via `dom_get_member` hook
            Value::DomNode(_) | Value::StyleProxy(_) => Rc::clone(&self.dom_member)(self, obj, key),
            _ => Ok(Value::Undefined),
        }
    }

    pub fn set_member(&mut self, obj: &Value, key: &str, value: Value) -> Result<(), String> {
        match obj {
            Value::Object(o) => {
                o.borrow_mut().set(key, value);
                Ok(())
            }
            Value::Array(a) => {
                if key == "length" {
                    let n = value.num() as usize;
                    a.borrow_mut().truncate(n);
                    return Ok(());
                }
                if let Ok(i) = key.parse::<usize>() {
                    let mut arr = a.borrow_mut();
                    if i.saturating_add(1).saturating_sub(arr.len()) > MAX_ARRAY_GAP {
                        return Err("array index too far past the end".into());
                    }
                    if i >= arr.len() {
                        arr.resize(i + 1, Value::Undefined);
                    }
                    arr[i] = value;
                    return Ok(());
                }
                Err(format!("cannot set {key:?} on array"))
            }
            Value::StyleProxy(_) | Value::DomNode(_) => {
                let hook = Rc::clone(&self.dom_set_member);
                hook(self, obj, key, value)
            }
            _ => Ok(()), // silent no-op like JS on primitives
        }
    }

    /// Call any callable value. `this` = method receiver if any.
    pub fn call_value(
        &mut self,
        f: &Value,
        args: Vec<Value>,
        this: Option<Value>,
    ) -> Result<Value, String> {
        match f {
            Value::Native(n) => (n.f)(self, args),
            Value::Function(cl) => {
                self.enter()?;
                let r = self.call_closure(cl, args, this);
                self.depth -= 1;
                r
            }
            Value::DomNode(_) => Err("cannot call a DOM node".into()),
            other => Err(format!("{} is not a function", self.describe(other))),
        }
    }

    /// Charge one level of evaluator recursion; the caller releases it.
    fn enter(&mut self) -> Result<(), String> {
        if self.depth >= MAX_RECURSION {
            return Err("maximum call depth exceeded".into());
        }
        self.depth += 1;
        Ok(())
    }

    /// Bind arguments and default values to a closure's parameters.
    fn bind_params(&mut self, cl: &Closure, args: &[Value], env: &Rc<Env>) -> Result<(), String> {
        for (i, p) in cl.def.params.iter().enumerate() {
            let v = match args.get(i) {
                Some(v) => v.clone(),
                None => match &p.default {
                    Some(d) => self.eval(d, env)?,
                    None => Value::Undefined,
                },
            };
            env.declare(&p.name, v);
        }
        Ok(())
    }

    /// Function body of a call. The caller owns the depth counter, so an
    /// early return here (a throwing default parameter) cannot leak it.
    fn call_closure(
        &mut self,
        cl: &Closure,
        args: Vec<Value>,
        this: Option<Value>,
    ) -> Result<Value, String> {
        let env = Env::new_function(Some(cl.env.clone()));
        self.bind_params(cl, &args, &env)?;
        // call-site receiver wins over creation-time binding
        if let Some(t) = &this {
            env.declare("this", t.clone());
        }
        match self.exec_block(&cl.def.body, &env)? {
            (v, Flow::Return) => Ok(v),
            _ => Ok(Value::Undefined),
        }
    }
}

/// Bind a function declaration in `env` (hoisting and in-place declaration).
fn declare_func(def: &Rc<FuncDef>, env: &Rc<Env>) {
    env.declare(
        def.name.as_deref().unwrap_or(""),
        Value::Function(Function::new(Closure {
            def: def.clone(),
            env: env.clone(),
            this: None,
        })),
    );
}

/// Host hooks for DOM values (set by the shell before running page scripts).
pub type DomMemberFn = Rc<dyn Fn(&mut Interp, &Value, &str) -> Result<Value, String>>;
pub type DomSetMemberFn = Rc<dyn Fn(&mut Interp, &Value, &str, Value) -> Result<(), String>>;

impl Interp {
    /// Install DOM property accessors (UF shell provides the implementation).
    pub fn set_dom_hooks(&mut self, get: DomMemberFn, set: DomSetMemberFn) {
        self.dom_member = get;
        self.dom_set_member = set;
    }
}

fn norm_index(i: f64, len: f64) -> f64 {
    let i = if i < 0.0 { i + len } else { i };
    i.clamp(0.0, len)
}

pub fn strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Num(x), Value::Num(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Undefined, Value::Undefined) => true,
        (Value::Null, Value::Null) => true,
        (Value::DomNode(x), Value::DomNode(y)) => x.borrow().id == y.borrow().id,
        (Value::Object(x), Value::Object(y)) => x.ptr_eq(y),
        (Value::Array(x), Value::Array(y)) => x.ptr_eq(y),
        (Value::Function(x), Value::Function(y)) => x.ptr_eq(y),
        (Value::Native(x), Value::Native(y)) => Rc::ptr_eq(&x.f, &y.f),
        (Value::Class(x), Value::Class(y)) => x.ptr_eq(y),
        _ => false,
    }
}

pub fn loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
        (Value::Num(_), Value::Num(_))
        | (Value::Str(_), Value::Str(_))
        | (Value::Bool(_), Value::Bool(_)) => strict_eq(a, b),
        (Value::Num(_), Value::Str(_)) | (Value::Str(_), Value::Num(_)) => a.num() == b.num(),
        (Value::Bool(_), _) => loose_eq(&Value::Num(a.num()), b),
        (_, Value::Bool(_)) => loose_eq(a, &Value::Num(b.num())),
        _ => strict_eq(a, b),
    }
}

fn native<F>(name: &str, f: F) -> Value
where
    F: Fn(&mut Interp, Vec<Value>) -> Result<Value, String> + 'static,
{
    Value::Native(Rc::new(NativeVal {
        name: name.to_string(),
        f: Rc::new(f),
    }))
}

impl Interp {
    /// `new F(args)`: fresh object as `this`; constructor returning an object
    /// wins, otherwise the fresh object comes back.
    pub fn construct(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
        match f {
            Value::Class(cv) => {
                // fresh object + attach instance methods
                let obj = Object::default();
                for (mname, mdef) in &cv.methods {
                    let clos = Value::Function(Function::new(Closure {
                        def: Rc::new(mdef.clone()),
                        env: cv.env.clone(),
                        this: None,
                    }));
                    obj.borrow_mut().set(mname, clos);
                }
                obj.borrow_mut().ctor = Some(f.clone());
                // run the constructor with this = fresh
                if let Some(ctor) = &cv.ctor {
                    let clos = Value::Function(Function::new(Closure {
                        def: Rc::new(ctor.clone()),
                        env: cv.env.clone(),
                        this: None,
                    }));
                    self.call_value(&clos, args, Some(Value::Object(obj.clone())))?;
                }
                Ok(Value::Object(obj))
            }
            Value::Function(cl) => {
                self.enter()?;
                let r = self.construct_closure(cl, args);
                self.depth -= 1;
                r
            }
            // native constructors see only the real arguments
            Value::Native(n) => (n.f)(self, args),
            _ => Err(format!("{} is not a constructor", self.describe(f))),
        }
    }

    /// Plain-function constructor body; the caller owns the depth counter.
    fn construct_closure(&mut self, cl: &Rc<Closure>, args: Vec<Value>) -> Result<Value, String> {
        let obj = Object::default();
        obj.borrow_mut().ctor = Some(Value::Function(Rc::clone(cl).into()));
        let fresh = Value::Object(obj);
        let env = Env::new_function(Some(cl.env.clone()));
        self.bind_params(cl, &args, &env)?;
        env.declare("this", fresh.clone());
        let result = self.exec_block(&cl.def.body, &env)?;
        Ok(match result {
            (v @ (Value::Object(_) | Value::DomNode(_)), Flow::Return) => v,
            _ => fresh,
        })
    }
}

impl Interp {
    /// Bind a (possibly destructuring) pattern to a value.
    pub fn bind(
        &mut self,
        binding: crate::parser::Binding,
        v: Value,
        kind: crate::parser::VarKind,
        env: &Rc<Env>,
    ) -> Result<(), String> {
        use crate::parser::Binding as B;
        let declare = |name: &str, val: Value, env: &Rc<Env>, kind: VarKind| match kind {
            VarKind::Var => env.declare_var(name, val),
            _ => env.declare(name, val),
        };
        match binding {
            B::Ident(name) => {
                declare(&name, v, env, kind);
                Ok(())
            }
            B::Object(pairs) => {
                for (prop, local) in pairs {
                    let item = self.get_member(&v, &prop)?;
                    declare(&local, item, env, kind);
                }
                Ok(())
            }
            B::Array(names) => {
                let arr = match &v {
                    Value::Array(a) => a.borrow().clone(),
                    _ => return Err("array destructuring requires an array".into()),
                };
                for (i, n) in names.into_iter().enumerate() {
                    let item = arr.get(i).cloned().unwrap_or(Value::Undefined);
                    declare(&n, item, env, kind);
                }
                Ok(())
            }
        }
    }
}

pub struct ClassVal {
    pub name: String,
    pub ctor: Option<FuncDef>,
    pub methods: Vec<(String, FuncDef)>,
    pub statics: Vec<(String, FuncDef)>,
    pub env: Rc<Env>,
}
