//! JS interpreter: values, scope chain, statement/expression evaluation,
//! builtin methods (String/Array), with receivers captured at property-get
//! time. DOM bindings are injected by the host as native functions.
//!
//! What parses but does not run yet. Each of these is a runtime error naming
//! the feature, raised when the code is reached, never a parse error:
//! regular expression literals (no RegExp engine); tagged templates (the
//! template object would need an array with a `raw` property); getters and
//! setters, in object literals and in classes; classes with `extends`,
//! `super`, fields, private names or static blocks; generators and async
//! generators; `for await`; `with` statements; ES modules (`import`,
//! `export`, `import()`, `import.meta`); BigInt literals; awaiting a Promise.
//! An `async` function without an awaited Promise runs synchronously, as do
//! `await` of, and `??`-style defaults for, values that are already settled.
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

use crate::parser::{
    Arg, ArrayElem, AssignOp, ChainStep, ClassDef, ClassMember, Expr, FnKind, ForInit, ForTarget,
    FuncDef, OptChain, PatElem, Pattern, Prop, PropDef, PropKey, Stmt, VarKind,
};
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

/// How a statement ended: normally, or with an abrupt completion that
/// propagates to the enclosing function (`return`), loop or labelled
/// statement (`break`, `continue`: of the statement its label names).
#[derive(Debug, Clone, PartialEq)]
enum Flow {
    Normal,
    Return,
    Break(Option<String>),
    Continue(Option<String>),
}

/// What a loop does with the way its body ended.
enum Step {
    /// Run the next iteration.
    Next,
    /// End the loop.
    End,
    /// The completion is not the loop's own: it propagates.
    Out(Value, Flow),
}

/// Whether a `break`/`continue` is for the loop itself: unlabelled, or
/// labelled with one of the labels on the loop.
fn own_label(label: &Option<String>, labels: &[String]) -> bool {
    match label {
        None => true,
        Some(l) => labels.contains(l),
    }
}

fn step_of((v, f): (Value, Flow), labels: &[String]) -> Step {
    match &f {
        Flow::Normal => Step::Next,
        Flow::Break(l) if own_label(l, labels) => Step::End,
        Flow::Continue(l) if own_label(l, labels) => Step::Next,
        _ => Step::Out(v, f),
    }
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
                let v = self.make_class(def, env)?;
                if let Some(name) = &def.name {
                    env.declare(name, v);
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Empty => Ok((Value::Undefined, Flow::Normal)),
            Stmt::Expr(e) => {
                let v = self.eval(e, env)?;
                Ok((v, Flow::Normal))
            }
            Stmt::Var(decls, kind) => {
                for d in decls {
                    let v = match &d.init {
                        Some(e) => self.eval(e, env)?,
                        None => Value::Undefined,
                    };
                    // var hoists to function scope; let/const are block-scoped
                    self.bind(&d.pattern, v, *kind, env)?;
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
            Stmt::While { c, body, labels } => {
                loop {
                    // every iteration is budgeted, whatever the body is
                    self.burn()?;
                    if !self.eval(c, env)?.truthy() {
                        break;
                    }
                    match step_of(self.exec_stmt(body, env)?, labels) {
                        Step::Next => {}
                        Step::End => break,
                        Step::Out(v, f) => return Ok((v, f)),
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::DoWhile { c, body, labels } => {
                loop {
                    self.burn()?;
                    match step_of(self.exec_stmt(body, env)?, labels) {
                        Step::Next => {}
                        Step::End => break,
                        Step::Out(v, f) => return Ok((v, f)),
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
                    // only an unlabelled `break` ends the switch itself
                    if f != Flow::Normal && f != Flow::Break(None) {
                        return Ok((v, f));
                    }
                    if !matches!(v, Value::Undefined) {
                        last = v;
                    }
                    if f == Flow::Break(None) {
                        break;
                    }
                }
                Ok((last, Flow::Normal))
            }
            Stmt::ForIn {
                target,
                obj,
                body,
                labels,
            } => {
                let o = self.eval(obj, env)?;
                for key in for_in_keys(&o) {
                    self.burn()?;
                    let loop_env = Env::new(Some(env.clone()));
                    self.bind_for_target(target, Value::Str(key), env, &loop_env)?;
                    match step_of(self.exec_stmt(body, &loop_env)?, labels) {
                        Step::Next => {}
                        Step::End => break,
                        Step::Out(v, f) => return Ok((v, f)),
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::ForOf {
                target,
                iter,
                body,
                is_await,
                labels,
            } => {
                if *is_await {
                    return Err("`for await` is not supported yet".into());
                }
                let it_val = self.eval(iter, env)?;
                let mut items = self.make_iter(&it_val)?;
                loop {
                    self.burn()?;
                    // an exhausted iterable ends the loop
                    let Some(item) = items.next(self)? else {
                        break;
                    };
                    let loop_env = Env::new(Some(env.clone()));
                    self.bind_for_target(target, item, env, &loop_env)?;
                    match step_of(self.exec_stmt(body, &loop_env)?, labels) {
                        Step::Next => {}
                        Step::End => break,
                        Step::Out(v, f) => return Ok((v, f)),
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
                labels,
            } => {
                let loop_env = Env::new(Some(env.clone()));
                match init {
                    Some(ForInit::Var(decls, kind)) => {
                        for d in decls {
                            let v = match &d.init {
                                Some(e) => self.eval(e, &loop_env)?,
                                None => Value::Undefined,
                            };
                            self.bind(&d.pattern, v, *kind, &loop_env)?;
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
                    match step_of(self.exec_stmt(body, &loop_env)?, labels) {
                        Step::Next => {}
                        Step::End => break,
                        Step::Out(v, f) => return Ok((v, f)),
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
            Stmt::Break(label) => Ok((Value::Undefined, Flow::Break(label.clone()))),
            Stmt::Continue(label) => Ok((Value::Undefined, Flow::Continue(label.clone()))),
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
                            // the thrown value is bound to the catch clause's pattern
                            if let Some(cp) = param {
                                self.bind(cp, Value::Str(msg), VarKind::Let, &cenv)?;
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
            Stmt::Labeled { label, body } => {
                let (v, f) = self.exec_stmt(body, env)?;
                // `break label` ends here; anything else goes on outward
                Ok(match f {
                    Flow::Break(Some(l)) if *l == *label => (v, Flow::Normal),
                    other => (v, other),
                })
            }
            // parses, and is reported when it runs: see the module notes
            Stmt::With { .. } => Err("`with` statements are not supported yet".into()),
            Stmt::Using { .. } => Err("`using` declarations are not supported yet".into()),
            Stmt::Import(_) | Stmt::Export(_) => Err("ES modules are not supported yet".into()),
            // nothing to debug with
            Stmt::Debugger => Ok((Value::Undefined, Flow::Normal)),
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
            Expr::BigInt(_) => Err("BigInt literals are not supported yet".into()),
            Expr::Str(s) => {
                if s.len() > self.max_string_len {
                    return Err(INVALID_STRING_LENGTH.into());
                }
                Ok(Value::Str(s.clone()))
            }
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Null => Ok(Value::Null),
            // functions declare `this` where they are called; an arrow's
            // lookup finds the one of the function it is in
            Expr::This => Ok(env.lookup("this").unwrap_or(Value::Undefined)),
            Expr::NewTarget => Ok(env.lookup("new.target").unwrap_or(Value::Undefined)),
            Expr::Ident(name) => Ok(env.lookup(name).unwrap_or(Value::Undefined)),
            Expr::Paren(e) => self.eval(e, env),
            Expr::Class(def) => self.make_class(def, env),
            Expr::Func(def) => Ok(Value::Function(Function::new(Closure {
                def: def.clone(),
                env: env.clone(),
                this: None,
            }))),
            Expr::Object(props) => self.object_literal(props, env),
            Expr::Array(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        // a hole
                        None => vals.push(Value::Undefined),
                        Some(ArrayElem::Expr(e)) => vals.push(self.eval(e, env)?),
                        Some(ArrayElem::Spread(e)) => {
                            let v = self.eval(e, env)?;
                            self.spread_into(&v, &mut vals)?;
                        }
                    }
                }
                Ok(Value::Array(Array::new(vals)))
            }
            Expr::New { callee, args } => {
                let f = self.eval(callee, env)?;
                let vals = self.eval_args(args, env)?;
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
                    // `??`: the right side only for null and undefined
                    ("??", _) if matches!(lv, Value::Undefined | Value::Null) => self.eval(r, env),
                    ("??", _) => Ok(lv),
                    _ => Err(format!("unknown operator {op}")),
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
                    "~" => Ok(Value::Num(f64::from(!to_int32(v.num())))),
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
                    _ => Err(format!("unknown operator {op}")),
                }
            }
            // awaited values must already be settled: the engine has no
            // event loop, so it cannot wait for a Promise
            Expr::Await(e) => {
                let v = self.eval(e, env)?;
                if matches!(&v, Value::Object(o) if matches!(o.borrow().get("then"), Value::Function(_) | Value::Native(_)))
                {
                    return Err("awaiting a Promise is not supported yet".into());
                }
                Ok(v)
            }
            Expr::Yield { .. } => Err("generators are not supported yet".into()),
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
            Expr::Assign { target, op, value } => self.eval_assign(target, *op, value, env),
            // a destructuring assignment evaluates to the value assigned
            Expr::Destructure { pattern, value } => {
                let v = self.eval(value, env)?;
                self.destructure(pattern, v.clone(), env, &mut |it, name, v| {
                    assign_name(it, name, v, env)
                })?;
                Ok(v)
            }
            // the comma operator: each operand, the value of the last
            Expr::Seq(items) => {
                let mut last = Value::Undefined;
                for item in items {
                    last = self.eval(item, env)?;
                }
                Ok(last)
            }
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = self.prop_key(prop, env)?;
                self.get_member(&ov, &key)
            }
            Expr::OptChain(oc) => self.eval_chain(oc, env),
            Expr::Template(t) => {
                let mut out = String::new();
                for (i, q) in t.quasis.iter().enumerate() {
                    self.push_str(&mut out, &q.cooked)?;
                    if let Some(e) = t.exprs.get(i) {
                        let v = self.eval(e, env)?;
                        let s = self.text_of(&v)?;
                        self.push_str(&mut out, &s)?;
                    }
                }
                Ok(Value::Str(out))
            }
            Expr::Call { callee, args } => self.eval_call(callee, args, env),
            // these parse, and are reported when they run: see the module notes
            Expr::Super => Err("`super` is not supported yet".into()),
            Expr::Import(_) | Expr::ImportMeta => Err("ES modules are not supported yet".into()),
            Expr::TaggedTemplate(_) => Err("tagged templates are not supported yet".into()),
            Expr::Regex(_) => Err("regular expressions are not supported yet".into()),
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
            "**" => Value::Num(js_pow(lv.num(), rv.num())),
            // the bitwise and shift operators work on 32-bit integers
            "&" | "|" | "^" | "<<" | ">>" | ">>>" => {
                let (a, b) = (to_int32(lv.num()), to_uint32(rv.num()));
                let n: f64 = match op {
                    "&" => f64::from(a & b as i32),
                    "|" => f64::from(a | b as i32),
                    "^" => f64::from(a ^ b as i32),
                    "<<" => f64::from(a.wrapping_shl(b)),
                    ">>" => f64::from(a.wrapping_shr(b)),
                    // the result is unsigned
                    _ => f64::from((a as u32).wrapping_shr(b)),
                };
                Value::Num(n)
            }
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
            let key = self.prop_key(prop, env)?;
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
                let key = self.prop_key(prop, env)?;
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
                // an index reads the character at that position
                if let Ok(i) = key.parse::<usize>() {
                    let ch = s.chars().nth(i).map(|c| Value::Str(c.to_string()));
                    return Ok(ch.unwrap_or(Value::Undefined));
                }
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
                // a generator's body runs only as it is iterated
                if cl.def.is_generator {
                    return Err(if cl.def.is_async {
                        "async generators are not supported yet"
                    } else {
                        "generators are not supported yet"
                    }
                    .into());
                }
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
            if p.rest {
                // the remaining arguments, as an array
                let rest: Vec<Value> = args.iter().skip(i).cloned().collect();
                self.bind(
                    &p.pattern,
                    Value::Array(Array::new(rest)),
                    VarKind::Var,
                    env,
                )?;
                break;
            }
            // a missing argument, or an undefined one, takes the default value
            let given = match args.get(i) {
                Some(v) if !matches!(v, Value::Undefined) => Some(v.clone()),
                _ => None,
            };
            let v = match (given, &p.default) {
                (Some(v), _) => v,
                (None, Some(d)) => self.eval(d, env)?,
                (None, None) => Value::Undefined,
            };
            self.bind(&p.pattern, v, VarKind::Var, env)?;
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
        if cl.def.kind != FnKind::Arrow {
            // call-site receiver, or none; an arrow looks `this` up in the
            // function it is in instead
            env.declare("this", this.unwrap_or(Value::Undefined));
            env.declare("new.target", Value::Undefined);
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
    /// `new F(args)`: fresh object as `this`; a constructor returning an
    /// object wins, otherwise the fresh object comes back.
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
                let fresh = Value::Object(obj);
                // run the constructor with this = fresh, new.target = the class
                if let Some(ctor) = &cv.ctor {
                    if ctor.is_generator {
                        return Err("generators are not supported yet".into());
                    }
                    let cl = Rc::new(Closure {
                        def: Rc::new(ctor.clone()),
                        env: cv.env.clone(),
                        this: None,
                    });
                    self.enter()?;
                    let r = self.construct_closure(&cl, args, fresh.clone(), f.clone());
                    self.depth -= 1;
                    r?;
                }
                Ok(fresh)
            }
            Value::Function(cl) => {
                // methods and arrows cannot be constructed
                if cl.def.kind != FnKind::Function {
                    return Err(format!("{} is not a constructor", self.describe(f)));
                }
                if cl.def.is_generator {
                    return Err("generators are not supported yet".into());
                }
                self.enter()?;
                let obj = Object::default();
                obj.borrow_mut().ctor = Some(f.clone());
                let fresh = Value::Object(obj);
                let r = self.construct_closure(cl, args, fresh.clone(), f.clone());
                self.depth -= 1;
                r
            }
            // native constructors see only the real arguments
            Value::Native(n) => (n.f)(self, args),
            _ => Err(format!("{} is not a constructor", self.describe(f))),
        }
    }

    /// A function's body run as a constructor's: `this` is `fresh`, and
    /// `new.target` is `new_target`. The caller owns the depth counter.
    fn construct_closure(
        &mut self,
        cl: &Rc<Closure>,
        args: Vec<Value>,
        fresh: Value,
        new_target: Value,
    ) -> Result<Value, String> {
        let env = Env::new_function(Some(cl.env.clone()));
        self.bind_params(cl, &args, &env)?;
        env.declare("this", fresh.clone());
        env.declare("new.target", new_target);
        let result = self.exec_block(&cl.def.body, &env)?;
        Ok(match result {
            // a constructor returning an object (of any kind) yields that object
            (
                v @ (Value::Object(_)
                | Value::Array(_)
                | Value::Function(_)
                | Value::Class(_)
                | Value::DomNode(_)),
                Flow::Return,
            ) => v,
            _ => fresh,
        })
    }
}

/// What becomes of an identifier's part of a destructured value: declaring
/// the identifier, or assigning to it.
type Bind<'a> = &'a mut dyn FnMut(&mut Interp, &str, Value) -> Result<(), String>;

impl Interp {
    /// Bind a (possibly destructuring) pattern to a value, declaring its
    /// identifiers as `kind` declares them.
    pub fn bind(
        &mut self,
        pattern: &Pattern,
        v: Value,
        kind: VarKind,
        env: &Rc<Env>,
    ) -> Result<(), String> {
        self.destructure(pattern, v, env, &mut |_, name, v| match kind {
            VarKind::Var => {
                env.declare_var(name, v);
                Ok(())
            }
            _ => {
                env.declare(name, v);
                Ok(())
            }
        })
    }

    /// Give each leaf of `pattern` its part of `value`.
    fn destructure(
        &mut self,
        pattern: &Pattern,
        value: Value,
        env: &Rc<Env>,
        bind: Bind<'_>,
    ) -> Result<(), String> {
        self.enter()?;
        let r = self.destructure_inner(pattern, value, env, bind);
        self.depth -= 1;
        r
    }

    fn destructure_inner(
        &mut self,
        pattern: &Pattern,
        value: Value,
        env: &Rc<Env>,
        bind: Bind<'_>,
    ) -> Result<(), String> {
        match pattern {
            Pattern::Ident(name) => bind(self, name, value),
            // an assignment to a member expression
            Pattern::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = self.prop_key(prop, env)?;
                self.set_member(&ov, &key, value)
            }
            Pattern::Object { props, rest } => {
                let mut used: Vec<String> = Vec::new();
                for (key, elem) in props {
                    let k = self.key_string(key, env)?;
                    used.push(k.clone());
                    let part = self.get_member(&value, &k)?;
                    let v = self.with_default(elem, part, env)?;
                    self.destructure(&elem.target, v, env, &mut *bind)?;
                }
                if let Some(rest) = rest {
                    // what was not destructured
                    let left = Object::default();
                    for (k, v) in own_props(&value) {
                        if !used.contains(&k) {
                            left.borrow_mut().set(&k, v);
                        }
                    }
                    self.destructure(&rest.target, Value::Object(left), env, &mut *bind)?;
                }
                Ok(())
            }
            Pattern::Array { elems, rest } => {
                let mut items = self.make_iter(&value)?;
                let mut exhausted = false;
                for elem in elems {
                    // once the iterable runs out, the elements still due are undefined
                    let item = if exhausted {
                        None
                    } else {
                        match items.next(self)? {
                            Some(v) => Some(v),
                            None => {
                                exhausted = true;
                                None
                            }
                        }
                    };
                    if let Some(elem) = elem {
                        let v = self.with_default(elem, item.unwrap_or(Value::Undefined), env)?;
                        self.destructure(&elem.target, v, env, &mut *bind)?;
                    }
                }
                if let Some(rest) = rest {
                    // the items not destructured
                    let mut left = Vec::new();
                    if !exhausted {
                        while let Some(v) = items.next(self)? {
                            self.burn()?;
                            left.push(v);
                        }
                    }
                    self.destructure(
                        &rest.target,
                        Value::Array(Array::new(left)),
                        env,
                        &mut *bind,
                    )?;
                }
                Ok(())
            }
        }
    }

    /// A pattern element's value: the default value when the value is undefined.
    fn with_default(&mut self, elem: &PatElem, v: Value, env: &Rc<Env>) -> Result<Value, String> {
        match (&elem.default, v) {
            (Some(d), Value::Undefined) => self.eval(d, env),
            (_, v) => Ok(v),
        }
    }

    /// Give the loop variable of a `for-in`/`for-of` its value.
    fn bind_for_target(
        &mut self,
        target: &ForTarget,
        value: Value,
        env: &Rc<Env>,
        loop_env: &Rc<Env>,
    ) -> Result<(), String> {
        match target {
            ForTarget::Decl(pattern, kind) => {
                self.destructure(pattern, value, loop_env, &mut |_, name, v| {
                    match kind {
                        VarKind::Var => loop_env.declare_var(name, v),
                        _ => loop_env.declare(name, v),
                    }
                    Ok(())
                })
            }
            ForTarget::Pattern(pattern) => {
                self.destructure(pattern, value, env, &mut |it, name, v| {
                    assign_name(it, name, v, env)
                })
            }
            ForTarget::Expr(e) => self.assign_to(e, value, env),
        }
    }

    /// An assignment. The target's reference is evaluated once, before the
    /// value.
    fn eval_assign(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
        env: &Rc<Env>,
    ) -> Result<Value, String> {
        // where a member target is written
        let member = match target {
            Expr::Member { .. } => Some(self.member_ref(target, env)?),
            _ => None,
        };
        let assign = |it: &mut Interp, v: Value| match &member {
            Some((obj, key)) => it.set_member(obj, key, v),
            None => it.assign_to(target, v, env),
        };
        match op {
            AssignOp::Set => {
                let rhs = self.eval(value, env)?;
                assign(self, rhs.clone())?;
                Ok(rhs)
            }
            AssignOp::Binary(bin) => {
                // the old value is read once the right side is evaluated
                let rhs = self.eval(value, env)?;
                let cur = self.read_target(&member, target, env)?;
                let v = self.binary(bin, cur, rhs)?;
                assign(self, v.clone())?;
                Ok(v)
            }
            AssignOp::Logical(logic) => {
                // the right side is evaluated, and assigned, only when the
                // operator does not short-circuit
                let cur = self.read_target(&member, target, env)?;
                let short = match logic {
                    "&&" => !cur.truthy(),
                    "||" => cur.truthy(),
                    // `??=`
                    _ => !matches!(cur, Value::Undefined | Value::Null),
                };
                if short {
                    return Ok(cur);
                }
                let rhs = self.eval(value, env)?;
                assign(self, rhs.clone())?;
                Ok(rhs)
            }
        }
    }

    /// The value at an assignment target; `member` is where its reference resolved to.
    fn read_target(
        &mut self,
        member: &Option<(Value, String)>,
        target: &Expr,
        env: &Rc<Env>,
    ) -> Result<Value, String> {
        match member {
            Some((obj, key)) => self.get_member(obj, key),
            None => self.eval(target, env),
        }
    }

    /// Where a member assignment writes: its object and key.
    fn member_ref(&mut self, target: &Expr, env: &Rc<Env>) -> Result<(Value, String), String> {
        let Expr::Member { obj, prop } = target else {
            unreachable!("a member target")
        };
        let obj = self.eval(obj, env)?;
        let key = self.prop_key(prop, env)?;
        Ok((obj, key))
    }

    /// A call. The receiver of a method call becomes `this`.
    fn eval_call(&mut self, callee: &Expr, args: &[Arg], env: &Rc<Env>) -> Result<Value, String> {
        if let Expr::Member { obj, prop } = callee {
            let ov = self.eval(obj, env)?;
            let key = self.prop_key(prop, env)?;
            let vals = self.eval_args(args, env)?;
            let f = self.get_member(&ov, &key)?;
            return self.call_value(&f, vals, Some(ov));
        }
        let f = self.eval(callee, env)?;
        let vals = self.eval_args(args, env)?;
        self.call_value(&f, vals, None)
    }

    /// The values of arguments, with `...` spreading what it names.
    fn eval_args(&mut self, args: &[Arg], env: &Rc<Env>) -> Result<Vec<Value>, String> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            match a {
                Arg::Expr(e) => vals.push(self.eval(e, env)?),
                Arg::Spread(e) => {
                    let v = self.eval(e, env)?;
                    self.spread_into(&v, &mut vals)?;
                }
            }
        }
        Ok(vals)
    }

    /// An optional chain: `undefined` once its base, or a step of it, is
    /// null or undefined.
    fn eval_chain(&mut self, oc: &OptChain, env: &Rc<Env>) -> Result<Value, String> {
        // a function is called with `this` = what it was read from
        let (mut v, mut this) = match &*oc.base {
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = self.prop_key(prop, env)?;
                let f = self.get_member(&ov, &key)?;
                (f, Some(ov))
            }
            base => (self.eval(base, env)?, None),
        };
        if matches!(v, Value::Undefined | Value::Null) {
            return Ok(Value::Undefined);
        }
        for st in &oc.steps {
            match st {
                ChainStep::Member(prop) => {
                    let key = self.prop_key(prop, env)?;
                    let next = self.get_member(&v, &key)?;
                    this = Some(v);
                    v = next;
                }
                ChainStep::Call(args) => {
                    let vals = self.eval_args(args, env)?;
                    v = self.call_value(&v, vals, this.take())?;
                }
                ChainStep::Template(_) => {
                    return Err("tagged templates are not supported yet".into())
                }
            }
        }
        Ok(v)
    }

    /// An object literal.
    fn object_literal(&mut self, props: &[PropDef], env: &Rc<Env>) -> Result<Value, String> {
        let obj = Object::default();
        for p in props {
            match p {
                PropDef::KeyValue { key, value } => {
                    let k = self.key_string(key, env)?;
                    let v = self.eval(value, env)?;
                    obj.borrow_mut().set(&k, v);
                }
                PropDef::Shorthand { name, .. } => {
                    let v = env.lookup(name).unwrap_or(Value::Undefined);
                    obj.borrow_mut().set(name, v);
                }
                PropDef::Method { key, def } => {
                    let k = self.key_string(key, env)?;
                    let f = Value::Function(Function::new(Closure {
                        def: def.clone(),
                        env: env.clone(),
                        this: None,
                    }));
                    obj.borrow_mut().set(&k, f);
                }
                PropDef::Spread(e) => {
                    let v = self.eval(e, env)?;
                    for (k, v) in own_props(&v) {
                        obj.borrow_mut().set(&k, v);
                    }
                }
                PropDef::Get { .. } | PropDef::Set { .. } => {
                    return Err(
                        "getters and setters in object literals are not supported yet".into(),
                    );
                }
            }
        }
        Ok(Value::Object(obj))
    }

    /// The string a property key names; a computed key is evaluated.
    fn key_string(&mut self, key: &PropKey, env: &Rc<Env>) -> Result<String, String> {
        match key {
            PropKey::Name(name) => Ok(name.clone()),
            PropKey::Computed(e) => {
                let v = self.eval(e, env)?;
                self.to_string(&v)
            }
            PropKey::Private(_) => Err("private class members are not supported yet".into()),
        }
    }

    /// The string a member access reads.
    fn prop_key(&mut self, prop: &Prop, env: &Rc<Env>) -> Result<String, String> {
        match prop {
            Prop::Ident(name) => Ok(name.clone()),
            Prop::Computed(e) => {
                let v = self.eval(e, env)?;
                self.to_string(&v)
            }
            Prop::Private(_) => Err("private class members are not supported yet".into()),
        }
    }

    /// The items of `v`, in order, appended to `out`: what `...v` spreads.
    fn spread_into(&mut self, v: &Value, out: &mut Vec<Value>) -> Result<(), String> {
        let mut items = self.make_iter(v)?;
        while let Some(item) = items.next(self)? {
            self.burn()?;
            out.push(item);
        }
        Ok(())
    }

    /// An iterator over `v`: an array, a string, an array-like object (one
    /// with a `length`), or an object with a `next` method (the engine has
    /// no symbols, so `Symbol.iterator` cannot tell an iterator apart).
    fn make_iter(&mut self, v: &Value) -> Result<Items, String> {
        match v {
            Value::Array(a) => Ok(Items::Array(a.borrow().clone().into_iter())),
            Value::Str(s) => Ok(Items::Chars(s.chars().collect::<Vec<_>>().into_iter())),
            Value::Object(o) => {
                // an array-like: its `length` properties `0..length`
                let length = o.borrow().get("length");
                if !matches!(length, Value::Undefined) {
                    let n = length.num();
                    let len = if n.is_nan() || n <= 0.0 {
                        0
                    } else {
                        n as usize
                    };
                    return Ok(Items::ArrayLike {
                        obj: o.clone(),
                        len,
                        next: 0,
                    });
                }
                let next = o.borrow().get("next");
                if matches!(next, Value::Function(_) | Value::Native(_)) {
                    return Ok(Items::Iterator {
                        obj: v.clone(),
                        next,
                        done: false,
                    });
                }
                Err(format!("{} is not iterable", self.describe(v)))
            }
            _ => Err(format!("{} is not iterable", self.describe(v))),
        }
    }

    /// The class value of a class definition: its constructor, methods and
    /// static methods. The rest of the class grammar parses, and is reported here.
    fn make_class(&mut self, def: &ClassDef, env: &Rc<Env>) -> Result<Value, String> {
        if def.heritage.is_some() {
            return Err("classes with `extends` are not supported yet".into());
        }
        let mut ctor = None;
        let mut methods = Vec::new();
        let mut statics = Vec::new();
        for m in &def.members {
            match m {
                ClassMember::Method {
                    key,
                    def: f,
                    is_static,
                } => {
                    // a computed key is evaluated as the class is defined
                    let name = self.key_string(key, env)?;
                    let f = f.as_ref().clone();
                    if *is_static {
                        statics.push((name, f));
                    } else if f.kind == FnKind::Constructor {
                        ctor = Some(f);
                    } else {
                        methods.push((name, f));
                    }
                }
                ClassMember::Get { .. } | ClassMember::Set { .. } => {
                    return Err("getters and setters in classes are not supported yet".into());
                }
                ClassMember::Field { .. } => {
                    return Err("class fields are not supported yet".into())
                }
                ClassMember::StaticBlock(_) => {
                    return Err("class static blocks are not supported yet".into());
                }
            }
        }
        Ok(Value::Class(Class::new(ClassVal {
            name: def.name.clone().unwrap_or_default(),
            ctor,
            methods,
            statics,
            env: env.clone(),
        })))
    }
}

/// Assign to the variable `name`, declaring it globally when nothing declares it.
fn assign_name(it: &mut Interp, name: &str, v: Value, env: &Rc<Env>) -> Result<(), String> {
    if !env.assign(name, v.clone()) {
        // implicit global
        it.global.declare(name, v);
    }
    Ok(())
}

/// The own enumerable string-keyed properties of a value: what an object's
/// rest property copies, and what spreading an object copies. (The engine's
/// objects have no prototypes and nothing non-enumerable.)
fn own_props(v: &Value) -> Vec<(String, Value)> {
    match v {
        Value::Object(o) => {
            let o = o.borrow();
            o.keys().map(|k| (k.clone(), o.get(k))).collect()
        }
        Value::Array(a) => a
            .borrow()
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        Value::Str(s) => s
            .chars()
            .enumerate()
            .map(|(i, c)| (i.to_string(), Value::Str(c.to_string())))
            .collect(),
        // primitives have no such properties, and neither do null and undefined
        _ => Vec::new(),
    }
}

/// The keys `for-in` visits: an object's own enumerable string keys.
fn for_in_keys(v: &Value) -> Vec<String> {
    match v {
        Value::Object(o) => o.borrow().keys().cloned().collect(),
        Value::Array(a) => (0..a.borrow().len()).map(|i| i.to_string()).collect(),
        Value::Str(s) => (0..s.chars().count()).map(|i| i.to_string()).collect(),
        Value::Class(c) => c.statics.iter().map(|(n, _)| n.clone()).collect(),
        // of null and undefined there is nothing to enumerate
        _ => Vec::new(),
    }
}

/// ToInt32: the low 32 bits of a number's integer part, as a signed integer.
fn to_int32(x: f64) -> i32 {
    if !x.is_finite() || x == 0.0 {
        return 0;
    }
    let m = x.trunc().rem_euclid(4294967296.0);
    if m >= 2147483648.0 {
        (m - 4294967296.0) as i32
    } else {
        m as i32
    }
}

/// ToUint32: the low 32 bits of a number's integer part.
fn to_uint32(x: f64) -> u32 {
    if !x.is_finite() || x == 0.0 {
        0
    } else {
        x.trunc().rem_euclid(4294967296.0) as u32
    }
}

/// Number::exponentiate: `powf`, except that `NaN ** x` is NaN (for x ≠ 0),
/// and so is `(-1) ** ±Infinity`.
pub(crate) fn js_pow(a: f64, b: f64) -> f64 {
    if b.is_nan() || (a.is_nan() && b != 0.0) || (a == -1.0 && b.is_infinite()) {
        return f64::NAN;
    }
    a.powf(b)
}

/// The items of an iterable, one at a time.
enum Items {
    Array(std::vec::IntoIter<Value>),
    Chars(std::vec::IntoIter<char>),
    /// an array-like object: its `length` properties `0..length`
    ArrayLike {
        obj: Object,
        len: usize,
        next: usize,
    },
    /// an object with a `next` method
    Iterator {
        obj: Value,
        next: Value,
        done: bool,
    },
}

impl Items {
    /// The next item, or None once the iterable is exhausted. `it` runs the
    /// code an iterator object executes.
    fn next(&mut self, it: &mut Interp) -> Result<Option<Value>, String> {
        match self {
            Items::Array(items) => Ok(items.next()),
            Items::Chars(chars) => Ok(chars.next().map(|c| Value::Str(c.to_string()))),
            Items::ArrayLike { obj, len, next } => {
                if *next >= *len {
                    return Ok(None);
                }
                let v = it.get_member(&Value::Object(obj.clone()), &next.to_string())?;
                *next += 1;
                Ok(Some(v))
            }
            Items::Iterator { obj, next, done } => {
                if *done {
                    return Ok(None);
                }
                it.burn()?;
                let r = it.call_value(next, Vec::new(), Some(obj.clone()))?;
                let Value::Object(r) = r else {
                    return Err(format!(
                        "Iterator result {} is not an object",
                        it.describe(&r)
                    ));
                };
                let (finished, v) = {
                    let r = r.borrow();
                    (r.get("done").truthy(), r.get("value"))
                };
                // a finished iterator ends the loop, whatever value it carries
                if finished {
                    *done = true;
                    return Ok(None);
                }
                Ok(Some(v))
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
