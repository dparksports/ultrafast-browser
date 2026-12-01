//! JS interpreter: values, scope chain, statement and expression
//! evaluation, calls and classes. Properties and the built-ins are in
//! `object`, `props` and the `builtins_*` modules; DOM bindings are
//! injected by the host as native functions (`Interp::set_dom_hooks`).
//!
//! What parses but does not run yet. Each of these is a runtime error naming
//! the feature, raised when the code is reached, never a parse error:
//! regular expression literals (no RegExp engine); tagged templates;
//! generators and async generators; `for await`; `with` statements; ES
//! modules (`import`, `export`, `import()`, `import.meta`); BigInt literals;
//! awaiting a Promise. An `async` function without an awaited Promise runs
//! synchronously, as do `await` of, and `??`-style defaults for, values
//! that are already settled.
//!
//! Nothing here recurses in proportion to what a script builds: shared
//! cells free their contents through an iterative teardown (see
//! `teardown`), string conversion stops at a nesting limit, and strings
//! stop at a length limit.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::{Rc, Weak};

use crate::intrinsics::Intrinsics;
use crate::number::{fmt_num, string_to_number};
use crate::object::{
    is_callable, is_object, Accessor, Attrs, Desc, ErrKind, Extra, Hint, Internal, PKey, Symbol,
    WK_ITERATOR,
};
use crate::parser::{
    Arg, ArrayElem, AssignOp, ChainStep, ClassDef, ClassMember, Expr, FnKind, ForInit, ForTarget,
    FuncDef, OptChain, Param, PatElem, Pattern, Prop, PropDef, PropKey, Stmt, VarKind,
};
use crate::props::{is_constructor, same_object};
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
    /// A regular expression: the pattern as written, the flags, its own
    /// properties, and the compiled program.
    RegExp(RegExp),
    /// A symbol: `typeof` gives "symbol".
    Symbol(Symbol),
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
    /// A JS array: shared elements, with holes, and room for named properties.
    Array(RefCell<Arr>)
}

shared_cell! {
    /// A JS object: a shared property map.
    Object(RefCell<Obj>)
}

shared_cell! {
    /// A JS function object: shared code, and room for its own properties.
    Function(RefCell<FuncObj>)
}

shared_cell! {
    /// A class value: shared, and it keeps its defining scope alive.
    Class(ClassVal)
}

shared_cell! {
    /// A regular expression: shared, with its own properties (`lastIndex`
    /// among them) and its compiled program.
    RegExp(RefCell<crate::regexp::RegExpData>)
}

impl RegExp {
    pub(crate) fn new(data: crate::regexp::RegExpData) -> Self {
        Rc::new(RefCell::new(data)).into()
    }
}

impl Array {
    pub fn new(items: Vec<Value>) -> Self {
        Rc::new(RefCell::new(Arr::new(items))).into()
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
    pub fn new(obj: FuncObj) -> Self {
        Rc::new(RefCell::new(obj)).into()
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
    use super::{Arr, ClassVal, Env, FuncObj, Obj};
    use crate::regexp::RegExpData;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A shared structure whose last reference just gave it up.
    pub(super) enum Job {
        Array(Rc<RefCell<Arr>>),
        Object(Rc<RefCell<Obj>>),
        Function(Rc<RefCell<FuncObj>>),
        Class(Rc<ClassVal>),
        RegExp(Rc<RefCell<RegExpData>>),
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
            // a function object holds its closure (which keeps its scope
            // alive), its own properties and its home object
            Job::Function(rc) => drop(Rc::try_unwrap(rc).ok().map(RefCell::into_inner)),
            Job::Class(rc) => {
                if let Ok(ClassVal { env, .. }) = Rc::try_unwrap(rc) {
                    submit(Job::Env(env));
                }
            }
            // a regex's properties are values, whose wrappers hand their
            // own contents over; the compiled program holds no values
            Job::RegExp(rc) => drop(Rc::try_unwrap(rc).ok().map(RefCell::into_inner)),
            // `Env::drop` hands over the parent scope the same way
            Job::Env(rc) => drop(Rc::try_unwrap(rc).ok()),
        }
    }
}

#[derive(Default)]
pub struct Obj {
    pub props: HashMap<String, Value>,
    /// Keys of `props` in insertion order.
    pub(crate) order: Vec<String>,
    /// `[[Prototype]]`.
    pub(crate) proto: Option<Value>,
    /// The function whose prototype object this is: its `constructor` is
    /// read back through the weak reference, so the two do not form a cycle.
    pub(crate) owner: Option<Weak<RefCell<FuncObj>>>,
    /// Accessors, attributes set away from the default, symbol keys, the
    /// internal slot: nothing, until there is one.
    pub(crate) extra: Option<Box<Extra>>,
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
        if let Some(x) = &mut self.extra {
            x.accessors.remove(k);
            x.attrs.remove(k);
        }
    }

    /// Remove a property; false when there was none.
    pub fn remove(&mut self, k: &str) -> bool {
        self.order.retain(|n| n != k);
        let had = self.props.remove(k).is_some();
        if let Some(x) = &mut self.extra {
            x.accessors.remove(k);
            x.attrs.remove(k);
        }
        had
    }

    /// Property keys in insertion order.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.order.iter()
    }
}

/// An array's storage. The elements are dense up to `items.len()`; `len`
/// is the `length` a script sees, and what lies between the two is holes.
pub struct Arr {
    /// A hole is `Undefined` here, with its bit set in `holes`.
    pub(crate) items: Vec<Value>,
    pub(crate) len: usize,
    holes: Vec<u64>,
    /// The named properties, the prototype and the attributes.
    pub(crate) obj: Obj,
}

/// The value a hole or a missing element reads as.
const UNDEFINED: Value = Value::Undefined;

impl Arr {
    fn new(items: Vec<Value>) -> Arr {
        let len = items.len();
        Arr {
            items,
            len,
            holes: Vec::new(),
            obj: Obj::default(),
        }
    }

    /// The element `i`: `Undefined` for a hole or past the end.
    pub(crate) fn get(&self, i: usize) -> &Value {
        if self.has(i) {
            &self.items[i]
        } else {
            &UNDEFINED
        }
    }

    /// Whether the element `i` exists.
    pub(crate) fn has(&self, i: usize) -> bool {
        i < self.items.len() && !self.is_hole(i)
    }

    pub(crate) fn is_hole(&self, i: usize) -> bool {
        let word = i / 64;
        word < self.holes.len() && (self.holes[word] >> (i % 64)) & 1 == 1
    }

    pub(crate) fn set_hole(&mut self, i: usize, on: bool) {
        let word = i / 64;
        if on {
            if word >= self.holes.len() {
                self.holes.resize(word + 1, 0);
            }
            self.holes[word] |= 1 << (i % 64);
        } else if word < self.holes.len() {
            self.holes[word] &= !(1 << (i % 64));
        }
    }

    /// Store `v` at `i`, which must exist.
    pub(crate) fn set(&mut self, i: usize, v: Value) {
        self.set_hole(i, false);
        self.items[i] = v;
    }

    /// Make the dense part reach `n`, the new slots being holes.
    pub(crate) fn grow_to(&mut self, n: usize) {
        let old = self.items.len();
        self.items.resize(n, Value::Undefined);
        for i in old..n {
            self.set_hole(i, true);
        }
        self.len = self.len.max(n);
    }

    pub(crate) fn push(&mut self, v: Value) {
        let i = self.items.len();
        self.grow_to(i + 1);
        self.set(i, v);
    }

    /// Set `length`. What lies past it is dropped; what a longer length
    /// adds is holes.
    pub(crate) fn truncate(&mut self, n: usize) {
        self.len = n;
        if n < self.items.len() {
            self.items.truncate(n);
            let words = n.div_ceil(64);
            if words < self.holes.len() {
                self.holes.truncate(words);
            }
        }
    }

    /// Delete the element `i`: it becomes a hole.
    pub(crate) fn remove_element(&mut self, i: usize) {
        self.items[i] = Value::Undefined;
        self.set_hole(i, true);
    }
}

/// Reading the elements goes through the slice: a plain `Vec`'s writers
/// would leave the holes behind it out of step, so there are none.
impl Deref for Arr {
    type Target = [Value];

    fn deref(&self) -> &[Value] {
        &self.items
    }
}

/// What a function object runs.
#[derive(Clone)]
pub enum FuncInner {
    Code(Closure),
    Native(Rc<NativeVal>),
    /// `f.bind(thisArg, args...)`: calls and `new` go on to `target`,
    /// which is never a bound function itself (binding one flattens).
    Bound {
        target: Value,
        this: Value,
        args: Vec<Value>,
    },
}

pub struct ClassInfo {
    /// The instance fields, in the order they are initialized.
    pub(crate) fields: RefCell<Vec<FieldInit>>,
    /// The class has an `extends` clause: `this` exists only after `super()`.
    pub(crate) derived: bool,
    /// Where instance fields are at home (`super` in an initializer).
    pub(crate) home: Option<Value>,
}

/// One instance field: its key, evaluated as the class was defined, and its
/// initializer, evaluated per instance.
#[derive(Clone)]
pub struct FieldInit {
    pub(crate) key: PKey,
    pub(crate) init: Option<Expr>,
}

/// A function object: what it runs, and what a script can hang on it.
pub struct FuncObj {
    pub(crate) inner: FuncInner,
    /// The function's own properties, and its prototype.
    pub(crate) obj: Obj,
    /// `[[HomeObject]]`: the object a method was defined on, for `super`.
    pub home: Option<Value>,
    /// Whether `new` may be written.
    pub ctor: bool,
    /// `length` of a native function.
    pub(crate) len: u8,
    /// The name inferred where the function was defined, when it has none
    /// of its own.
    pub(crate) name: Option<String>,
    /// Whether the function's code is strict mode code.
    pub(crate) strict: bool,
    /// What makes the function a class constructor.
    pub(crate) class: Option<Rc<ClassInfo>>,
    /// How many times a bound function was bound.
    pub(crate) bound: u16,
}

impl FuncObj {
    /// A function defined in the script.
    pub(crate) fn code(cl: Closure, ctor: bool) -> FuncObj {
        let strict = cl.def.strict;
        FuncObj {
            inner: FuncInner::Code(cl),
            obj: Obj::default(),
            home: None,
            ctor,
            len: 0,
            name: None,
            strict,
            class: None,
            bound: 0,
        }
    }

    /// A built-in function.
    pub(crate) fn native(name: &str, len: u8, ctor: bool, f: NativeFn, proto: Value) -> FuncObj {
        FuncObj {
            inner: FuncInner::Native(Rc::new(NativeVal {
                name: name.to_string(),
                f,
            })),
            obj: Obj::with_proto(Some(proto)),
            home: None,
            ctor,
            len,
            name: None,
            strict: true,
            class: None,
            bound: 0,
        }
    }

    /// `fn.name`: the declared name, else the inferred one, else `""`.
    pub fn name(&self) -> String {
        match &self.inner {
            FuncInner::Code(cl) => self
                .name
                .clone()
                .or_else(|| cl.def.name.clone())
                .unwrap_or_default(),
            FuncInner::Native(n) => {
                let mut s = "bound ".repeat(self.bound as usize);
                s.push_str(&n.name);
                s
            }
            FuncInner::Bound { target, .. } => {
                let mut s = "bound ".repeat(self.bound as usize);
                s.push_str(&match target {
                    Value::Function(f) => f.borrow().name(),
                    Value::Native(n) => n.name.clone(),
                    Value::Class(c) => c.name.clone(),
                    _ => String::new(),
                });
                s
            }
        }
    }

    /// `fn.length`: the parameters before the first with a default or the rest.
    pub fn length(&self) -> usize {
        match &self.inner {
            FuncInner::Code(cl) => cl
                .def
                .params
                .iter()
                .take_while(|p| p.default.is_none() && !p.rest)
                .count(),
            FuncInner::Native(_) => usize::from(self.len),
            FuncInner::Bound { target, args, .. } => {
                let target = match target {
                    Value::Function(f) => f.borrow().length(),
                    _ => 0,
                };
                target.saturating_sub(args.len())
            }
        }
    }
}

#[derive(Clone)]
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

    /// Give the binding `name`, wherever it is in the chain, the value `v`;
    /// false when nothing declares it.
    pub(crate) fn assign(&self, name: &str, v: Value) -> bool {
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

// ---------------------------------------------------------------- value text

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

    /// The number a value stands for where no script can run: `ToNumber`
    /// of a primitive, NaN for anything but a boxed one.
    pub fn num(&self) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::Str(s) => string_to_number(s),
            Value::Bool(b) => u8::from(*b) as f64,
            Value::Object(o) => match o.borrow().internal() {
                Some(Internal::Num(n)) => *n,
                Some(Internal::Bool(b)) => u8::from(*b) as f64,
                Some(Internal::Str(s)) => string_to_number(s),
                _ => f64::NAN,
            },
            _ => f64::NAN,
        }
    }

    /// The string a script sees for this value where no script can run:
    /// what a property key is made of. Arrays join their elements with
    /// commas, nested no deeper than `MAX_STRING_DEPTH`.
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
            Value::Object(o) => {
                // what a built-in keeps in an object names it
                let o = o.borrow();
                match o.internal() {
                    Some(Internal::Date(t)) => {
                        push_str_limited(out, &crate::builtins_date::date_to_string(*t), max_len)
                    }
                    Some(Internal::Str(s)) => push_str_limited(out, s, max_len),
                    Some(Internal::Num(n)) => push_str_limited(out, &fmt_num(*n), max_len),
                    Some(Internal::Bool(b)) => {
                        push_str_limited(out, if *b { "true" } else { "false" }, max_len)
                    }
                    _ => push_str_limited(out, "[object Object]", max_len),
                }
            }
            Value::Function(f) => {
                let f = f.borrow();
                let text = match &f.inner {
                    FuncInner::Code(_) if f.class.is_some() => {
                        format!("class {} {{ [code] }}", f.name())
                    }
                    FuncInner::Code(_) => format!("function {}() {{ [code] }}", f.name()),
                    FuncInner::Native(n) => format!("function {}() {{ [native code] }}", n.name),
                    FuncInner::Bound { .. } => "function () { [native code] }".to_string(),
                };
                push_str_limited(out, &text, max_len)
            }
            Value::Native(n) => push_str_limited(
                out,
                &format!("function {}() {{ [native code] }}", n.name),
                max_len,
            ),
            Value::DomNode(_) => push_str_limited(out, "[object Node]", max_len),
            Value::StyleProxy(_) => push_str_limited(out, "[object CSSStyleDeclaration]", max_len),
            Value::Class(_) => push_str_limited(out, "[class]", max_len),
            Value::RegExp(re) => {
                let data = re.borrow();
                push_str_limited(out, &format!("/{}/{}", data.source, data.flags), max_len)
            }
            Value::Symbol(s) => push_str_limited(out, &s.to_symbol_string(), max_len),
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Bool(_) => "boolean",
            Value::Undefined => "undefined",
            Value::Symbol(_) => "symbol",
            Value::Null
            | Value::Object(_)
            | Value::Array(_)
            | Value::RegExp(_)
            | Value::DomNode(_)
            | Value::StyleProxy(_) => "object",
            Value::Function(_) | Value::Native(_) | Value::Class(_) => "function",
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
pub(crate) const MAX_ARRAY_GAP: usize = 1_000_000;

/// Longest string a script may build, in bytes: the order of the major
/// engines' limit. Without one, `s += s` in a loop ends in an allocation
/// abort. See `Interp::set_max_string_len`.
pub const MAX_STRING_LEN: usize = 1 << 28;

/// One script function call in progress: what `Error.stack` names it by.
pub(crate) struct Frame {
    pub def: Rc<FuncDef>,
    /// The name inferred where the function was defined.
    pub name: Option<String>,
}

/// The names a method's scope is reached by, which no identifier can have:
/// the object `super` starts from, and the constructor above it.
const HOME: &str = "\u{1}home";
const SUPER: &str = "\u{1}super";
const THIS_CTOR: &str = "\u{1}ctor";
/// Where a class keeps its private names, as `\u{1}#name`.
fn private_binding(name: &str) -> String {
    format!("\u{1}#{name}")
}

pub struct Interp {
    pub global: Rc<Env>,
    pub output: Vec<String>, // console.log sink
    pub(crate) depth: usize,
    /// Remaining units of the execution budget (statements + loop
    /// iterations); None = unlimited.
    fuel: Option<u64>,
    /// Longest string a script may build, in bytes.
    max_string_len: usize,
    pub(crate) dom_member: DomMemberFn,
    pub(crate) dom_set_member: DomSetMemberFn,
    /// The prototypes and constructors every interpreter has.
    pub(crate) intr: Intrinsics,
    /// The receiver of the built-in function being called.
    pub(crate) native_this: Option<Value>,
    /// `new.target` of the `new` in progress, for a built-in constructor.
    pub(crate) constructing: Option<Value>,
    /// The value of the `throw` in flight, with the message it travels as.
    pub(crate) thrown: Option<(String, Value)>,
    /// The function calls in progress, innermost last: what `Error.stack` lists.
    pub(crate) frames: Vec<Frame>,
    /// Whether the code being run is strict mode code.
    pub(crate) strict: bool,
    /// What a derived constructor's `this` is bound to before `super()`.
    pub(crate) uninit_this: Value,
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
        let intr = Intrinsics::build();
        let global = Env::new(None);
        // at the top level, `this` is the global object
        global.declare("this", Value::Object(intr.global.clone()));
        global.declare("globalThis", Value::Object(intr.global.clone()));
        Interp {
            global,
            output: Vec::new(),
            depth: 0,
            fuel: None,
            max_string_len: MAX_STRING_LEN,
            dom_member: no_get,
            dom_set_member: no_set,
            uninit_this: Value::Symbol(crate::object::new_symbol(None, 0, true)),
            native_this: None,
            constructing: None,
            thrown: None,
            frames: Vec::new(),
            strict: false,
            intr,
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
    pub(crate) fn burn(&mut self) -> Result<(), String> {
        if let Some(f) = self.fuel.as_mut() {
            if *f == 0 {
                return Err("script execution budget exhausted".into());
            }
            *f -= 1;
        }
        Ok(())
    }

    /// Charge one level of evaluator recursion; the caller releases it.
    pub(crate) fn enter(&mut self) -> Result<(), String> {
        if self.depth >= MAX_RECURSION {
            return Err(self.error(ErrKind::Range, "maximum call depth exceeded"));
        }
        self.depth += 1;
        Ok(())
    }

    /// Append `piece` to `out` unless that passes the length limit.
    pub(crate) fn push_str(&self, out: &mut String, piece: &str) -> Result<(), String> {
        push_str_limited(out, piece, self.max_string_len)
    }

    /// `s` in upper (`upper`) or lower case, within the length limit: a
    /// mapping that grows the string past it is refused, not allocated.
    pub(crate) fn change_case(&self, s: &str, upper: bool) -> Result<String, String> {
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
    pub(crate) fn arg_str(&mut self, args: &[Value], i: usize) -> Result<String, String> {
        match args.get(i) {
            Some(v) => self.to_string(v),
            None => Ok(String::new()),
        }
    }

    /// The string forms of `args` joined by `sep`: one `console.log` line.
    pub(crate) fn joined(&mut self, args: &[Value], sep: &str) -> Result<String, String> {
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

    /// Run a function body with `strict` telling whether its code is
    /// strict mode code, whatever the code being run around it is.
    fn in_strict<R>(&mut self, strict: bool, f: impl FnOnce(&mut Interp) -> R) -> R {
        let saved = self.strict;
        self.strict = strict;
        let r = f(self);
        self.strict = saved;
        r
    }
}

impl Drop for Interp {
    /// The built-ins refer to each other in rings (`Array.prototype.constructor`
    /// is `Array`, whose prototype property it is): left alone, none would
    /// ever be freed. Empty them first.
    fn drop(&mut self) {
        self.intr.clear();
    }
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

// ---------------------------------------------------------------- statements

/// Whether a statement list starts with a "use strict" directive.
fn is_strict_program(stmts: &[Stmt]) -> bool {
    matches!(stmts.first(), Some(Stmt::Expr(Expr::Str(s))) if s == "use strict")
}

impl Interp {
    /// Evaluate a parsed program.
    pub fn run(&mut self, stmts: &[Stmt]) -> Result<Value, String> {
        let g = self.global.clone();
        // a value thrown by an earlier run is not this run's
        self.thrown = None;
        self.strict = is_strict_program(stmts);
        let r = self.exec_block(stmts, &g).map(|(v, _)| v);
        self.strict = false;
        r
    }

    /// Run a block. Function declarations are bound up front; their
    /// statements are then no-ops, so they never undo a reassignment.
    /// The completion value is that of the last value-producing statement.
    fn exec_block(&mut self, stmts: &[Stmt], env: &Rc<Env>) -> Result<(Value, Flow), String> {
        for s in stmts {
            if let Stmt::Func(def) = s {
                self.declare_function(def, env, None);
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
                        Some(e) => {
                            let v = self.eval(e, env)?;
                            // `var f = function () {}` names the function
                            if let Pattern::Ident(name) = &d.pattern {
                                self.infer_name(&v, name);
                            }
                            v
                        }
                        None => Value::Undefined,
                    };
                    // var hoists to function scope; let/const are block-scoped
                    self.bind(&d.pattern, v, *kind, env)?;
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Func(def) => {
                self.declare_function(def, env, None);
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
                // the keys are read before the loop runs, as the spec reads them per prototype
                let keys = self.enum_keys(&o)?;
                for key in keys {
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
            // any value can be thrown; a `catch` gets it back as it was
            Stmt::Throw(e) => {
                let v = self.eval(e, env)?;
                Err(self.throw_value(v))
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
                                let thrown = self.take_thrown(&msg);
                                self.bind(cp, thrown, VarKind::Let, &cenv)?;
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

    // ------------------------------------------------------------ expressions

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
            Expr::This => {
                // a derived constructor's `this` does not exist before `super()`
                let this = env.lookup("this").unwrap_or(Value::Undefined);
                if same_object(&this, &self.uninit_this) {
                    let msg =
                        "Must call super constructor in derived class before accessing 'this'";
                    return Err(self.error(ErrKind::Reference, msg));
                }
                Ok(this)
            }
            // functions declare `this` where they are called; an arrow's
            // lookup finds the one of the function it is in
            Expr::NewTarget => Ok(env.lookup("new.target").unwrap_or(Value::Undefined)),
            // reading a name nothing declares is a ReferenceError
            Expr::Ident(name) => match env.lookup(name) {
                Some(v) => Ok(v),
                None => Err(self.error(ErrKind::Reference, format!("{name} is not defined"))),
            },
            Expr::Paren(e) => self.eval(e, env),
            Expr::Class(def) => self.make_class(def, env),
            Expr::Func(def) => Ok(self.new_function(def.clone(), env, None, None)),
            Expr::Object(props) => self.object_literal(props, env),
            Expr::Array(items) => self.array_literal(items, env),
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
                // an identifier nothing declares is `undefined` here, and only here
                if *op == "typeof" {
                    let v = match &**e {
                        Expr::Ident(n) => env.lookup(n).unwrap_or(Value::Undefined),
                        other => self.eval(other, env)?,
                    };
                    return Ok(Value::Str(v.type_name().to_string()));
                }
                let v = self.eval(e, env)?;
                match *op {
                    "!" => Ok(Value::Bool(!v.truthy())),
                    "-" => Ok(Value::Num(-self.to_number(&v)?)),
                    "+" => Ok(Value::Num(self.to_number(&v)?)),
                    "~" => Ok(Value::Num(f64::from(!self.to_int32(&v)?))),
                    "void" => Ok(Value::Undefined),
                    _ => Err(format!("unknown operator {op}")),
                }
            }
            // awaited values must already be settled: the engine has no
            // event loop, so it cannot wait for a Promise
            Expr::Await(e) => {
                let v = self.eval(e, env)?;
                let then = match &v {
                    Value::Object(o) => o.borrow().get("then"),
                    _ => Value::Undefined,
                };
                if is_callable(&then) {
                    return Err("awaiting a Promise is not supported yet".into());
                }
                Ok(v)
            }
            Expr::Yield { .. } => Err("generators are not supported yet".into()),
            // `++` and `--` read their target once and write it once
            Expr::Update { op, post, target } => {
                let place = self.place(target, env)?;
                let current = self.read_place(&place, target, env)?;
                let old = self.to_number(&current)?;
                let new = if *op == "++" { old + 1.0 } else { old - 1.0 };
                self.write_place(&place, target, Value::Num(new), env)?;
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
                    it.assign_ident(name, v, env)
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
            Expr::Member { obj, prop } => self.eval_member(obj, prop, env),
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
            Expr::Super => Err(self.type_error("'super' keyword unexpected here")),
            Expr::Import(_) | Expr::ImportMeta => Err("ES modules are not supported yet".into()),
            Expr::TaggedTemplate(_) => Err("tagged templates are not supported yet".into()),
            Expr::Regex(r) => crate::builtins_regexp::make_regex(self, &r.pattern, &r.flags),
        }
    }

    /// `obj.prop`, `obj[expr]` or `obj.#priv`.
    fn eval_member(&mut self, obj: &Expr, prop: &Prop, env: &Rc<Env>) -> Result<Value, String> {
        // `super.x` is looked up above the home object, and is `this`'s
        let (start, this) = match obj {
            Expr::Super => {
                let (start, this) = self.super_start(env)?;
                (Some(start), Some(this))
            }
            _ => (None, None),
        };
        let base = match start {
            Some(s) => s,
            None => self.eval(obj, env)?,
        };
        let key = self.eval_prop(prop, env)?;
        match this {
            Some(this) => self.get_from(&base, key.as_key(), &this),
            None => match key {
                PKey::Sym(s) if s.private => self.get_private(&base, &s),
                _ => self.get_key(&base, key.as_key()),
            },
        }
    }

    /// The key a member access names; a computed key is evaluated.
    fn eval_prop(&mut self, prop: &Prop, env: &Rc<Env>) -> Result<PKey, String> {
        match prop {
            Prop::Ident(name) => Ok(PKey::Str(name.clone())),
            Prop::Computed(e) => {
                let v = self.eval(e, env)?;
                self.to_property_key(&v)
            }
            Prop::Private(name) => Ok(PKey::Sym(self.private_name(name, env)?)),
        }
    }

    /// The key a property definition names; a computed key is evaluated.
    fn eval_key(&mut self, key: &PropKey, env: &Rc<Env>) -> Result<PKey, String> {
        match key {
            PropKey::Name(name) => Ok(PKey::Str(name.clone())),
            PropKey::Computed(e) => {
                let v = self.eval(e, env)?;
                self.to_property_key(&v)
            }
            PropKey::Private(name) => Ok(PKey::Sym(self.private_name(name, env)?)),
        }
    }

    /// The symbol the enclosing class gave its private name `#name`.
    fn private_name(&mut self, name: &str, env: &Rc<Env>) -> Result<Symbol, String> {
        match env.lookup(&private_binding(name)) {
            Some(Value::Symbol(s)) => Ok(s),
            _ => Err(self.type_error(format!(
                "Private member #{name} is used outside the class that declares it"
            ))),
        }
    }

    /// `obj.#x`: a TypeError names the field when `obj` has it not.
    fn get_private(&mut self, obj: &Value, sym: &Symbol) -> Result<Value, String> {
        if matches!(obj, Value::Undefined | Value::Null) {
            // the ordinary message names the field
            return self.get_key(obj, crate::object::Key::Sym(sym));
        }
        if !self.has_key(obj, crate::object::Key::Sym(sym))? {
            return Err(self.type_error(format!(
                "Cannot read private member {} from an object whose class did not declare it",
                sym.to_symbol_string()
            )));
        }
        self.get_key(obj, crate::object::Key::Sym(sym))
    }

    /// Where `super` starts in the method being run: the prototype of its
    /// home object, and the `this` that is the receiver.
    fn super_start(&mut self, env: &Rc<Env>) -> Result<(Value, Value), String> {
        let home = env.lookup(HOME).unwrap_or(Value::Undefined);
        let this = env.lookup("this").unwrap_or(Value::Undefined);
        if !crate::object::is_object(&home) {
            return Err(self.type_error("'super' keyword unexpected here"));
        }
        // the chain is walked from the home object's prototype, with `this`
        // as the receiver
        let start = match self.proto_of(&home) {
            Some(p) => p,
            None => Value::Null,
        };
        Ok((start, this))
    }

    fn binary(&mut self, op: &str, lv: Value, rv: Value) -> Result<Value, String> {
        let v = match op {
            "+" => {
                let lp = self.to_primitive(&lv, Hint::Default)?;
                let rp = self.to_primitive(&rv, Hint::Default)?;
                if matches!(lp, Value::Str(_)) || matches!(rp, Value::Str(_)) {
                    let (l, r) = (self.text_of(&lp)?, self.text_of(&rp)?);
                    Value::Str(self.concat(&l, &r)?)
                } else {
                    Value::Num(self.to_number(&lp)? + self.to_number(&rp)?)
                }
            }
            "-" => Value::Num(self.to_number(&lv)? - self.to_number(&rv)?),
            "*" => Value::Num(self.to_number(&lv)? * self.to_number(&rv)?),
            "/" => Value::Num(self.to_number(&lv)? / self.to_number(&rv)?),
            "%" => Value::Num(self.to_number(&lv)? % self.to_number(&rv)?),
            "**" => Value::Num(js_pow(self.to_number(&lv)?, self.to_number(&rv)?)),
            // the bitwise and shift operators work on 32-bit integers
            "&" | "|" | "^" | "<<" | ">>" | ">>>" => {
                let (a, b) = (self.to_int32(&lv)?, self.to_uint32(&rv)?);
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
                let lp = self.to_primitive(&lv, Hint::Number)?;
                let rp = self.to_primitive(&rv, Hint::Number)?;
                let cmp = match (&lp, &rp) {
                    // two strings compare as strings, in place: no copy of either
                    (Value::Str(a), Value::Str(b)) => match op {
                        "<" => a < b,
                        ">" => a > b,
                        "<=" => a <= b,
                        _ => a >= b,
                    },
                    _ => {
                        let (a, b) = (self.to_number(&lp)?, self.to_number(&rp)?);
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
            "==" => Value::Bool(self.loose_eq(&lv, &rv)?),
            "!=" => Value::Bool(!self.loose_eq(&lv, &rv)?),
            "===" => Value::Bool(strict_eq(&lv, &rv)),
            "!==" => Value::Bool(!strict_eq(&lv, &rv)),
            "in" => {
                let key = self.to_property_key(&lv)?;
                Value::Bool(self.has_key(&rv, key.as_key())?)
            }
            "instanceof" => Value::Bool(self.instance_of(&lv, &rv)?),
            _ => return Err(format!("unknown operator {op}")),
        };
        Ok(v)
    }

    /// `==`: primitives compare after the usual coercions, an object by
    /// what it converts to.
    fn loose_eq(&mut self, a: &Value, b: &Value) -> Result<bool, String> {
        let primitive = |v: &Value| {
            matches!(
                v,
                Value::Num(_) | Value::Str(_) | Value::Bool(_) | Value::Undefined | Value::Null
            )
        };
        if primitive(a) && primitive(b) {
            return Ok(loose_eq(a, b));
        }
        let ap = self.to_primitive(a, Hint::Default)?;
        let bp = self.to_primitive(b, Hint::Default)?;
        Ok(match (&ap, &bp) {
            (Value::Str(x), Value::Str(y)) => x == y,
            _ => loose_eq(&ap, &bp),
        })
    }

    /// `delete obj.prop` removes an own property; any other operand is
    /// just evaluated and yields true (sloppy-mode behaviour).
    fn eval_delete(&mut self, e: &Expr, env: &Rc<Env>) -> Result<Value, String> {
        match e {
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = self.eval_prop(prop, env)?;
                Ok(Value::Bool(self.delete_key(&ov, key.as_key())?))
            }
            _ => {
                self.eval(e, env)?;
                Ok(Value::Bool(true))
            }
        }
    }

    /// Give the variable `name` the value `v`, declaring it globally when
    /// nothing declares it (a ReferenceError where that is forbidden).
    fn assign_ident(&mut self, name: &str, v: Value, env: &Rc<Env>) -> Result<(), String> {
        if env.assign(name, v.clone()) {
            return Ok(());
        }
        // strict mode code has no implicit globals
        if self.strict {
            return Err(self.error(ErrKind::Reference, format!("{name} is not defined")));
        }
        self.global.declare(name, v);
        Ok(())
    }

    fn assign_to(&mut self, target: &Expr, value: Value, env: &Rc<Env>) -> Result<(), String> {
        match target {
            Expr::Ident(name) => self.assign_ident(name, value, env),
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = self.eval_prop(prop, env)?;
                self.set_key(&ov, key.as_key(), value)
            }
            _ => Err("invalid assignment target".into()),
        }
    }

    /// Name a function after the variable or property it is defined in,
    /// when it has no name of its own.
    fn infer_name(&mut self, v: &Value, name: &str) {
        if let Value::Function(f) = v {
            let nameless = match &f.borrow().inner {
                FuncInner::Code(cl) => cl.def.name.is_none() && f.borrow().name.is_none(),
                _ => false,
            };
            if nameless {
                f.borrow_mut().name = Some(name.to_string());
            }
        }
    }

    /// Where an assignment writes: a member property (its object and key
    /// evaluated once), a property above the home object, or a variable.
    fn place(&mut self, target: &Expr, env: &Rc<Env>) -> Result<Place, String> {
        let Expr::Member { obj, prop } = target else {
            return Ok(Place::Local);
        };
        let key = self.eval_prop(prop, env)?;
        if matches!(&**obj, Expr::Super) {
            return Ok(Place::Super(key));
        }
        Ok(Place::Member(self.eval(obj, env)?, key))
    }

    /// The value at a place before an assignment reads it.
    fn read_place(&mut self, place: &Place, target: &Expr, env: &Rc<Env>) -> Result<Value, String> {
        match place {
            Place::Member(obj, key) => self.get_key(obj, key.as_key()),
            Place::Super(key) => {
                let (start, this) = self.super_start(env)?;
                self.get_from(&start, key.as_key(), &this)
            }
            Place::Local => self.eval(target, env),
        }
    }

    fn write_place(
        &mut self,
        place: &Place,
        target: &Expr,
        v: Value,
        env: &Rc<Env>,
    ) -> Result<(), String> {
        match place {
            Place::Member(obj, key) => self.set_key(obj, key.as_key(), v),
            Place::Super(key) => {
                let (start, this) = self.super_start(env)?;
                self.set_on(&start, key.as_key(), v, &this)
            }
            Place::Local => self.assign_to(target, v, env),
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
        let place = match target {
            Expr::Member { .. } => Some(self.place(target, env)?),
            _ => None,
        };
        let store = |it: &mut Interp, v: Value| match &place {
            Some(p) => it.write_place(p, target, v, env),
            None => it.assign_to(target, v, env),
        };
        match op {
            AssignOp::Set => {
                let rhs = self.eval(value, env)?;
                // `f = function () {}` and `o.m = class {}` name what they define
                let name = match target {
                    Expr::Ident(name) => Some(name.clone()),
                    Expr::Member {
                        prop: Prop::Ident(name),
                        ..
                    } => Some(name.clone()),
                    _ => None,
                };
                if let Some(name) = name {
                    self.infer_name(&rhs, &name);
                }
                store(self, rhs.clone())?;
                Ok(rhs)
            }
            AssignOp::Binary(bin) => {
                // the old value is read once the right side is evaluated
                let rhs = self.eval(value, env)?;
                let here = Place::Local;
                let cur = self.read_place(place.as_ref().unwrap_or(&here), target, env)?;
                let v = self.binary(bin, cur, rhs)?;
                store(self, v.clone())?;
                Ok(v)
            }
            AssignOp::Logical(logic) => {
                // the right side is evaluated, and assigned, only when the
                // operator does not short-circuit
                let here = Place::Local;
                let cur = self.read_place(place.as_ref().unwrap_or(&here), target, env)?;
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
                store(self, rhs.clone())?;
                Ok(rhs)
            }
        }
    }

    /// A call. The receiver of a method call becomes `this`.
    fn eval_call(&mut self, callee: &Expr, args: &[Arg], env: &Rc<Env>) -> Result<Value, String> {
        // `super(...)` runs the superclass constructor
        if let Expr::Super = callee {
            let vals = self.eval_args(args, env)?;
            return self.super_call(vals, env);
        }
        if let Expr::Member { obj, prop } = callee {
            // the key, then the arguments, then the function
            if matches!(&**obj, Expr::Super) {
                let key = self.eval_prop(prop, env)?;
                let vals = self.eval_args(args, env)?;
                let (start, this) = self.super_start(env)?;
                let f = self.get_from(&start, key.as_key(), &this)?;
                return self.call_value(&f, vals, Some(this));
            }
            let ov = self.eval(obj, env)?;
            let key = self.eval_prop(prop, env)?;
            let vals = self.eval_args(args, env)?;
            let f = match &key {
                PKey::Sym(s) if s.private => self.get_private(&ov, s)?,
                _ => self.get_key(&ov, key.as_key())?,
            };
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
                let key = self.eval_prop(prop, env)?;
                let f = self.get_key(&ov, key.as_key())?;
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
                    let key = self.eval_prop(prop, env)?;
                    let next = match &key {
                        PKey::Sym(s) if s.private => self.get_private(&v, s)?,
                        _ => self.get_key(&v, key.as_key())?,
                    };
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

    /// The name a key gives a method defined under it.
    fn key_display(key: &PKey) -> String {
        match key {
            PKey::Str(s) => s.clone(),
            PKey::Sym(s) => format!("[{}]", s.desc.as_deref().unwrap_or("")),
        }
    }

    /// An object literal.
    fn object_literal(&mut self, props: &[PropDef], env: &Rc<Env>) -> Result<Value, String> {
        let obj = Obj::new_object(Some(Value::Object(self.intr.object_proto.clone())));
        let home = Value::Object(obj.clone());
        // a getter and a setter of one key make one property
        let mut accessors: Vec<(PKey, Accessor)> = Vec::new();
        for p in props {
            match p {
                PropDef::KeyValue { key, value } => {
                    let k = self.eval_key(key, env)?;
                    let v = self.eval(value, env)?;
                    // `{ __proto__: p }` sets the prototype of the object
                    if matches!(key, PropKey::Name(n) if n == "__proto__") {
                        match &v {
                            Value::Null => obj.borrow_mut().proto = None,
                            v if crate::object::is_object(v) => {
                                self.set_proto(&home, Some(v.clone()))?
                            }
                            _ => {}
                        }
                        continue;
                    }
                    if let PKey::Str(name) = &k {
                        self.infer_name(&v, name);
                    }
                    self.create_own(&home, k.as_key(), v, true)?;
                }
                PropDef::Shorthand { name, default } => {
                    // `{a}`; the default of `{a = 1}` belongs to a pattern,
                    // where it is never evaluated
                    let _ = default;
                    let v = self.eval(&Expr::Ident(name.clone()), env)?;
                    self.create_own(&home, crate::object::Key::Str(name), v, true)?;
                }
                PropDef::Method { key, def } => {
                    let k = self.eval_key(key, env)?;
                    let name = matches!(key, PropKey::Computed(_)).then(|| Self::key_display(&k));
                    let f = self.new_function(def.clone(), env, name, Some(home.clone()));
                    self.create_own(&home, k.as_key(), f, true)?;
                }
                PropDef::Get { key, def } => {
                    let k = self.eval_key(key, env)?;
                    let name = format!("get {}", Self::key_display(&k));
                    let g = self.new_function(def.clone(), env, Some(name), Some(home.clone()));
                    match accessors.iter_mut().find(|(have, _)| pkey_eq(have, &k)) {
                        Some((_, acc)) => acc.get = Some(g),
                        None => accessors.push((
                            k,
                            Accessor {
                                get: Some(g),
                                set: None,
                            },
                        )),
                    }
                }
                PropDef::Set { key, def } => {
                    let k = self.eval_key(key, env)?;
                    let name = format!("set {}", Self::key_display(&k));
                    let s = self.new_function(def.clone(), env, Some(name), Some(home.clone()));
                    match accessors.iter_mut().find(|(have, _)| pkey_eq(have, &k)) {
                        Some((_, acc)) => acc.set = Some(s),
                        None => accessors.push((
                            k,
                            Accessor {
                                get: None,
                                set: Some(s),
                            },
                        )),
                    }
                }
                PropDef::Spread(e) => {
                    let v = self.eval(e, env)?;
                    self.copy_own(&v, &home, &[])?;
                }
            }
        }
        for (k, acc) in accessors {
            let desc = Desc {
                get: acc.get,
                set: acc.set,
                enumerable: Some(true),
                configurable: Some(true),
                ..Desc::default()
            };
            self.define_prop(&home, k.as_key(), &desc, true)?;
        }
        Ok(home)
    }

    /// An array literal; an elided element is a hole.
    fn array_literal(
        &mut self,
        items: &[Option<ArrayElem>],
        env: &Rc<Env>,
    ) -> Result<Value, String> {
        let mut vals = Vec::with_capacity(items.len());
        let mut holes = Vec::new();
        for item in items {
            match item {
                None => {
                    holes.push(vals.len());
                    vals.push(Value::Undefined);
                }
                Some(ArrayElem::Expr(e)) => vals.push(self.eval(e, env)?),
                Some(ArrayElem::Spread(e)) => {
                    let v = self.eval(e, env)?;
                    self.spread_into(&v, &mut vals)?;
                }
            }
        }
        let a = Array::new(vals);
        if !holes.is_empty() {
            let mut arr = a.borrow_mut();
            for i in holes {
                arr.set_hole(i, true);
            }
        }
        Ok(Value::Array(a))
    }

    /// Copy the own enumerable properties of `src` to `dst` (an object's
    /// spread and rest), except those in `skip`.
    pub(crate) fn copy_own(
        &mut self,
        src: &Value,
        dst: &Value,
        skip: &[PKey],
    ) -> Result<(), String> {
        // of null and undefined there is nothing to copy
        if matches!(src, Value::Undefined | Value::Null) {
            return Ok(());
        }
        for key in self.own_keys(src)? {
            if skip.iter().any(|k| pkey_eq(k, &key)) {
                continue;
            }
            let enumerable = self
                .own_slot(src, key.as_key())?
                .is_some_and(|s| s.attrs().enumerable);
            if !enumerable {
                continue;
            }
            let v = self.get_key(src, key.as_key())?;
            self.define_prop(dst, key.as_key(), &Desc::data(v, Attrs::DATA), false)?;
        }
        Ok(())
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

    // ------------------------------------------------------------ functions

    /// A function object for a definition. Its prototype is
    /// `Function.prototype`; `home` is the object a method was defined on.
    pub(crate) fn new_function(
        &mut self,
        def: Rc<FuncDef>,
        env: &Rc<Env>,
        name: Option<String>,
        home: Option<Value>,
    ) -> Value {
        let ctor = matches!(def.kind, FnKind::Function);
        let mut f = FuncObj::code(
            Closure {
                def,
                env: env.clone(),
                this: None,
            },
            ctor,
        );
        f.name = name;
        f.home = home;
        f.obj.proto = Some(Value::Function(self.intr.function_proto.clone()));
        Value::Function(Function::new(f))
    }

    /// Bind a function declaration in `env` (hoisting and in-place declaration).
    fn declare_function(&mut self, def: &Rc<FuncDef>, env: &Rc<Env>, name: Option<String>) {
        let v = self.new_function(def.clone(), env, name, None);
        env.declare(def.name.as_deref().unwrap_or(""), v);
    }

    /// Call any callable value. `this` = method receiver if any.
    pub fn call_value(
        &mut self,
        f: &Value,
        args: Vec<Value>,
        this: Option<Value>,
    ) -> Result<Value, String> {
        match f {
            Value::Native(n) => {
                let call = Rc::clone(&n.f);
                self.native_this = this;
                call(self, args)
            }
            Value::Function(f) => self.call_function(f, args, this, None),
            Value::DomNode(_) => Err("cannot call a DOM node".into()),
            other => {
                let d = self.describe(other);
                Err(self.type_error(format!("{d} is not a function")))
            }
        }
    }

    /// `new f(args)`.
    pub fn construct(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
        let new_target = f.clone();
        self.construct_with(f, args, new_target)
    }

    /// `new f(args)` with `new.target` being `new_target` (`Reflect.construct`).
    pub(crate) fn construct_with(
        &mut self,
        f: &Value,
        mut args: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, String> {
        match f {
            Value::Function(fw) => {
                // a bound function constructs its target, with the bound
                // arguments first and the target's own new.target
                let bound = match &fw.borrow().inner {
                    FuncInner::Bound { target, args, .. } => Some((target.clone(), args.clone())),
                    _ => None,
                };
                if let Some((target, bound_args)) = bound {
                    let mut all = bound_args;
                    all.append(&mut args);
                    let own = if same_object(&new_target, f) {
                        f.clone()
                    } else {
                        new_target
                    };
                    return self.construct_with(&target, all, own);
                }
                if !fw.borrow().ctor {
                    let d = self.describe(f);
                    return Err(self.type_error(format!("{d} is not a constructor")));
                }
                self.call_function(fw, args, None, Some(new_target))
            }
            // a host constructor sees only the real arguments
            Value::Native(n) => {
                let call = Rc::clone(&n.f);
                call(self, args)
            }
            other => {
                let d = self.describe(other);
                Err(self.type_error(format!("{d} is not a constructor")))
            }
        }
    }

    /// Call the function object `f`, or construct with it when `new_target`
    /// is given. The caller owns the depth counter.
    fn call_function(
        &mut self,
        f: &Function,
        args: Vec<Value>,
        this: Option<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, String> {
        self.enter()?;
        let r = self.run_function(f, args, this, new_target);
        self.depth -= 1;
        r
    }

    fn run_function(
        &mut self,
        f: &Function,
        args: Vec<Value>,
        this: Option<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, String> {
        let (inner, home, ctor, name, class) = {
            let f = f.borrow();
            (
                f.inner.clone(),
                f.home.clone(),
                f.ctor,
                f.name.clone(),
                f.class.clone(),
            )
        };
        match inner {
            FuncInner::Native(n) => {
                if new_target.is_some() && !ctor {
                    return Err(self.type_error(format!("{} is not a constructor", n.name)));
                }
                let call = Rc::clone(&n.f);
                self.native_this = this;
                let saved = std::mem::replace(&mut self.constructing, new_target);
                let out = call(self, args);
                self.constructing = saved;
                out
            }
            FuncInner::Bound {
                target,
                this: bound_this,
                args: bound_args,
            } => {
                let mut all = bound_args;
                all.extend(args);
                self.call_value(&target, all, Some(bound_this))
            }
            FuncInner::Code(cl) => {
                // a generator's body runs only as it is iterated
                if cl.def.is_generator {
                    return Err(if cl.def.is_async {
                        "async generators are not supported yet"
                    } else {
                        "generators are not supported yet"
                    }
                    .into());
                }
                let new_target = new_target.unwrap_or(Value::Undefined);
                let env = Env::new_function(Some(cl.env.clone()));
                self.frames.push(Frame {
                    def: cl.def.clone(),
                    name: name.clone(),
                });
                let out = if let Some(class) = class {
                    let named = name.or_else(|| cl.def.name.clone()).unwrap_or_default();
                    if matches!(new_target, Value::Undefined) {
                        let msg =
                            format!("Class constructor {named} cannot be invoked without 'new'");
                        Err(self.type_error(msg))
                    } else {
                        self.run_class_constructor(&cl, &class, f, &env, args, new_target)
                    }
                } else {
                    // in sloppy mode a plain call has the global object as
                    // `this`, and a primitive receiver is boxed
                    let this = if cl.def.strict || cl.def.kind == FnKind::Arrow {
                        this
                    } else {
                        match this {
                            None | Some(Value::Undefined) | Some(Value::Null) => {
                                Some(Value::Object(self.intr.global.clone()))
                            }
                            Some(v) if !crate::object::is_object(&v) => Some(self.to_object(&v)?),
                            other => other,
                        }
                    };
                    self.run_plain_function(
                        &cl,
                        &env,
                        home,
                        args,
                        this,
                        new_target,
                        Some(Value::Function(f.clone())),
                    )
                };
                self.frames.pop();
                out
            }
        }
    }

    /// An object to construct into: `new.target.prototype` is its prototype.
    fn make_instance(&mut self, new_target: &Value, fallback: Value) -> Result<Value, String> {
        let proto = self.get_key(new_target, crate::object::Key::Str("prototype"))?;
        let proto = if crate::object::is_object(&proto) {
            proto
        } else {
            fallback
        };
        Ok(Value::Object(Obj::new_object(Some(proto))))
    }

    /// The body of a function, or of a plain constructor: `this` is `fresh`
    /// when there is one, and `new.target` is `new_target`. (The arguments
    /// are the JS calling convention.)
    #[allow(clippy::too_many_arguments)]
    fn run_plain_function(
        &mut self,
        cl: &Closure,
        env: &Rc<Env>,
        home: Option<Value>,
        args: Vec<Value>,
        this: Option<Value>,
        new_target: Value,
        callee: Option<Value>,
    ) -> Result<Value, String> {
        let fresh = if matches!(new_target, Value::Undefined) {
            None
        } else {
            let fallback = Value::Object(self.intr.object_proto.clone());
            Some(self.make_instance(&new_target, fallback)?)
        };
        let this = match (&fresh, this) {
            (Some(f), _) => Some(f.clone()),
            (None, t) => t,
        };
        let strict = cl.def.strict;
        let out = self.in_strict(strict, |it| {
            it.run_body(cl, env, home, args, this, new_target, callee)
        });
        let (v, flow) = out?;
        Ok(match (&v, flow, fresh) {
            // a constructor returning an object yields the object it built
            (v, Flow::Return, Some(_)) if crate::object::is_object(v) => v.clone(),
            (_, _, Some(f)) => f,
            // a body that does not `return` yields undefined
            (_, Flow::Return, None) => v,
            (_, _, None) => Value::Undefined,
        })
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

    /// Bind parameters, `this`, `new.target`, `super`'s home and
    /// `arguments`, then run the body.
    #[allow(clippy::too_many_arguments)]
    fn run_body(
        &mut self,
        cl: &Closure,
        env: &Rc<Env>,
        home: Option<Value>,
        args: Vec<Value>,
        this: Option<Value>,
        new_target: Value,
        callee: Option<Value>,
    ) -> Result<(Value, Flow), String> {
        if cl.def.kind != FnKind::Arrow {
            if uses_arguments(&cl.def) {
                // `callee` is the function itself in sloppy code only
                let callee = (!cl.def.strict).then(|| callee.clone()).flatten();
                let arguments = self.make_arguments(args.clone(), callee);
                env.declare("arguments", arguments);
            }
            // call-site receiver, or none; an arrow looks `this` up in the
            // function it is in instead
            env.declare("this", this.unwrap_or(Value::Undefined));
            env.declare("new.target", new_target);
            env.declare(HOME, home.unwrap_or(Value::Undefined));
        }
        // an arrow has parameters of its own, whatever it takes from around it
        self.bind_params(cl, &args, env)?;
        self.exec_block(&cl.def.body, env)
    }

    /// The `arguments` object of a call: its arguments, their number, and
    /// (in sloppy code) the function.
    fn make_arguments(&mut self, args: Vec<Value>, callee: Option<Value>) -> Value {
        let o = Obj::new_object(Some(Value::Object(self.intr.object_proto.clone())));
        let count = args.len();
        {
            let mut b = o.borrow_mut();
            for (i, v) in args.into_iter().enumerate() {
                b.define_data(&i.to_string(), v, Attrs::DATA);
            }
            b.define_data("length", Value::Num(count as f64), Attrs::HIDDEN);
            if let Some(c) = callee {
                b.define_data("callee", c, Attrs::HIDDEN);
            }
        }
        let v = Value::Object(o);
        // iterable, like an array
        let values = self.intr.array_values.clone();
        let desc = Desc::data(values, Attrs::HIDDEN);
        let sym = self.intr.wk(WK_ITERATOR);
        let _ = self.define_prop(&v, crate::object::Key::Sym(&sym), &desc, false);
        v
    }

    // ------------------------------------------------------------ classes

    /// The body of a class constructor. A derived one has no `this` until
    /// `super()` ran.
    fn run_class_constructor(
        &mut self,
        cl: &Closure,
        class: &Rc<ClassInfo>,
        f: &Function,
        env: &Rc<Env>,
        args: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, String> {
        let out = self.in_strict(true, |it| {
            it.class_body(cl, class, f, env, args, new_target)
        });
        let (v, flow) = out?;
        let this = env.lookup("this").unwrap_or(Value::Undefined);
        if same_object(&this, &self.uninit_this) {
            let msg = "Must call super constructor in derived class before returning from derived constructor";
            return Err(self.error(ErrKind::Reference, msg));
        }
        Ok(match (&v, flow) {
            (v, Flow::Return) if crate::object::is_object(v) => v.clone(),
            _ => this,
        })
    }

    fn class_body(
        &mut self,
        cl: &Closure,
        class: &Rc<ClassInfo>,
        f: &Function,
        env: &Rc<Env>,
        args: Vec<Value>,
        new_target: Value,
    ) -> Result<(Value, Flow), String> {
        // `super(...)` finds the class it constructs for through this binding
        env.declare(THIS_CTOR, Value::Function(f.clone()));
        self.bind_params(cl, &args, env)?;
        env.declare("new.target", new_target.clone());
        env.declare(HOME, class.home.clone().unwrap_or(Value::Undefined));
        let this = if class.derived {
            self.uninit_this.clone()
        } else {
            // the fields are initialized, in order, before the body runs
            let fallback = Value::Function(self.intr.function_proto.clone());
            let this = self.make_instance(&new_target, fallback)?;
            self.init_fields(class, &this, &cl.env)?;
            this
        };
        env.declare("this", this);
        self.exec_block(&cl.def.body, env)
    }

    /// `super(args)` in a derived constructor: the superclass constructs
    /// `this`, which this class's fields then go on to.
    fn super_call(&mut self, args: Vec<Value>, env: &Rc<Env>) -> Result<Value, String> {
        let ctor = env.lookup(SUPER).unwrap_or(Value::Undefined);
        if !is_constructor(&ctor) {
            let d = self.describe(&ctor);
            return Err(self.type_error(format!(
                "Super constructor {d} of class is not a constructor"
            )));
        }
        let this = env.lookup("this").unwrap_or(Value::Undefined);
        if !same_object(&this, &self.uninit_this) {
            return Err(self.error(
                ErrKind::Reference,
                "Super constructor may only be called once",
            ));
        }
        let new_target = env.lookup("new.target").unwrap_or(Value::Undefined);
        let result = self.construct_with(&ctor, args, new_target)?;
        if !crate::object::is_object(&result) {
            return Err(self.type_error("Super constructor returned non-object"));
        }
        // `this` is the binding of the constructor's own scope
        if !env.assign("this", result.clone()) {
            return Err(self.error(
                ErrKind::Reference,
                "Must call super constructor in derived class before accessing 'this'",
            ));
        }
        let owner = env.lookup(THIS_CTOR);
        if let Some(Value::Function(f)) = owner {
            let class = f.borrow().class.clone();
            let scope = match &f.borrow().inner {
                FuncInner::Code(c) => Some(c.env.clone()),
                _ => None,
            };
            if let (Some(class), Some(scope)) = (class, scope) {
                self.init_fields(&class, &result, &scope)?;
            }
        }
        Ok(result)
    }

    /// Initialize the instance fields of a class on `this`, in order.
    fn init_fields(
        &mut self,
        class: &Rc<ClassInfo>,
        this: &Value,
        scope: &Rc<Env>,
    ) -> Result<(), String> {
        let fields: Vec<FieldInit> = class.fields.borrow().iter().cloned().collect();
        for field in &fields {
            let v = match &field.init {
                Some(e) => self.eval_field(e, this, &class.home, scope)?,
                None => Value::Undefined,
            };
            // a private field is written to each object once
            if field.key.as_str().is_none() && self.has_own(this, field.key.as_key())? {
                let name = match &field.key {
                    PKey::Sym(s) => s.to_symbol_string(),
                    PKey::Str(s) => s.clone(),
                };
                return Err(
                    self.type_error(format!("Cannot initialize {name} twice on the same object"))
                );
            }
            self.define_prop(this, field.key.as_key(), &Desc::data(v, Attrs::DATA), true)?;
        }
        Ok(())
    }

    /// Evaluate a field initializer or run code with the class as `this`:
    /// `this` and `super`'s home are given, and the code is strict.
    fn eval_field(
        &mut self,
        e: &Expr,
        this: &Value,
        home: &Option<Value>,
        scope: &Rc<Env>,
    ) -> Result<Value, String> {
        let fenv = Env::new_function(Some(scope.clone()));
        fenv.declare("this", this.clone());
        fenv.declare("new.target", Value::Undefined);
        fenv.declare(HOME, home.clone().unwrap_or(Value::Undefined));
        self.in_strict(true, |it| it.eval(e, &fenv))
    }

    /// The function object of a class definition: its constructor, whose
    /// `prototype` holds the methods and whose static side holds the rest.
    fn make_class(&mut self, def: &ClassDef, env: &Rc<Env>) -> Result<Value, String> {
        // the superclass: a constructor, or null
        let (super_ctor, proto_parent) = match &def.heritage {
            None => (None, Some(Value::Object(self.intr.object_proto.clone()))),
            Some(e) => {
                let s = self.eval(e, env)?;
                if matches!(s, Value::Null) {
                    (None, None)
                } else if is_constructor(&s) {
                    let proto = self.get_member(&s, "prototype")?;
                    let parent = crate::object::is_object(&proto).then_some(proto);
                    (Some(s), parent)
                } else {
                    let d = self.describe(&s);
                    return Err(self.type_error(format!(
                        "Class extends value {d} is not a constructor or null"
                    )));
                }
            }
        };
        // a scope of the class's own: its private names, and the constructor above it
        let scope = Env::new(Some(env.clone()));
        scope.declare(SUPER, super_ctor.clone().unwrap_or(Value::Undefined));
        for m in &def.members {
            if let Some(PropKey::Private(name)) = member_key(m) {
                let binding = private_binding(name);
                if scope.lookup(&binding).is_none() {
                    let sym = crate::object::new_symbol(Some(name.clone()), 0, true);
                    scope.declare(&binding, Value::Symbol(sym));
                }
            }
        }
        let ctor_def = match def.members.iter().find_map(|m| match m {
            ClassMember::Method {
                key: PropKey::Name(n),
                def: f,
                is_static: false,
            } if n == "constructor" => Some(f.clone()),
            _ => None,
        }) {
            Some(f) => f,
            None => Rc::new(default_constructor(def.heritage.is_some())),
        };
        let ctor_closure = Closure {
            def: ctor_def,
            env: scope.clone(),
            this: None,
        };
        let mut ctor_obj = FuncObj::code(ctor_closure, true);
        ctor_obj.obj.proto = Some(
            super_ctor
                .clone()
                .unwrap_or(Value::Function(self.intr.function_proto.clone())),
        );
        ctor_obj.strict = true;
        ctor_obj.name = def.name.clone();
        let ctor = Function::new(ctor_obj);
        let class = Value::Function(ctor.clone());
        if let Some(name) = &def.name {
            scope.declare(name, class.clone());
        }
        // the prototype: the methods, and a `constructor` that leads back
        let proto = Obj::new_object(proto_parent);
        proto.borrow_mut().owner = Some(Rc::downgrade(&ctor));
        let proto = Value::Object(proto);
        ctor.borrow_mut()
            .obj
            .define_data("prototype", proto.clone(), Attrs::CLASS_PROTOTYPE);
        ctor.borrow_mut().class = Some(Rc::new(ClassInfo {
            fields: RefCell::new(Vec::new()),
            derived: def.heritage.is_some(),
            home: Some(proto.clone()),
        }));
        let mut accessors: Vec<(bool, PKey, Accessor)> = Vec::new();
        for m in &def.members {
            match m {
                ClassMember::Method {
                    key,
                    def: f,
                    is_static,
                } => {
                    // a computed key is evaluated as the class is defined
                    let k = self.eval_key(key, &scope)?;
                    let target = if *is_static { &class } else { &proto };
                    let func = self.new_function(f.clone(), &scope, None, Some(target.clone()));
                    let attrs = if k.as_str().is_some() {
                        Attrs::HIDDEN
                    } else {
                        Attrs::DATA
                    };
                    self.define_prop(target, k.as_key(), &Desc::data(func, attrs), true)?;
                }
                ClassMember::Get {
                    key,
                    def: f,
                    is_static,
                } => {
                    let k = self.eval_key(key, &scope)?;
                    let home = if *is_static {
                        class.clone()
                    } else {
                        proto.clone()
                    };
                    let name = format!("get {}", Self::key_display(&k));
                    let func = self.new_function(f.clone(), &scope, Some(name), Some(home));
                    upsert_accessor(&mut accessors, *is_static, k, Some(func), None);
                }
                ClassMember::Set {
                    key,
                    def: f,
                    is_static,
                } => {
                    let k = self.eval_key(key, &scope)?;
                    let home = if *is_static {
                        class.clone()
                    } else {
                        proto.clone()
                    };
                    let name = format!("set {}", Self::key_display(&k));
                    let func = self.new_function(f.clone(), &scope, Some(name), Some(home));
                    upsert_accessor(&mut accessors, *is_static, k, None, Some(func));
                }
                ClassMember::Field {
                    key,
                    init,
                    is_static,
                } => {
                    let k = self.eval_key(key, &scope)?;
                    if *is_static {
                        let v = match init {
                            Some(e) => self.eval_field(e, &class, &Some(class.clone()), &scope)?,
                            None => Value::Undefined,
                        };
                        self.define_prop(&class, k.as_key(), &Desc::data(v, Attrs::DATA), true)?;
                    } else {
                        let info = ctor.borrow().class.clone().unwrap();
                        info.fields.borrow_mut().push(FieldInit {
                            key: k,
                            init: init.clone(),
                        });
                    }
                }
                ClassMember::StaticBlock(stmts) => {
                    let fenv = Env::new_function(Some(scope.clone()));
                    fenv.declare("this", class.clone());
                    fenv.declare("new.target", Value::Undefined);
                    fenv.declare(HOME, class.clone());
                    self.in_strict(true, |it| it.exec_block(stmts, &fenv))?;
                }
            }
        }
        for (is_static, k, acc) in accessors {
            // a getter and a setter of one key make one property
            let target = if is_static { &class } else { &proto };
            let enumerable = k.as_str().is_none();
            let desc = Desc {
                get: acc.get,
                set: acc.set,
                enumerable: Some(enumerable),
                configurable: Some(true),
                ..Desc::default()
            };
            self.define_prop(target, k.as_key(), &desc, true)?;
        }
        Ok(class)
    }

    // ------------------------------------------------------------ patterns

    /// Bind a (possibly destructuring) pattern to a value, declaring its
    /// identifiers as `kind` declares them.
    pub fn bind(
        &mut self,
        pattern: &Pattern,
        v: Value,
        kind: VarKind,
        env: &Rc<Env>,
    ) -> Result<(), String> {
        self.destructure(pattern, v, env, &mut |_, name, v| {
            match kind {
                VarKind::Var => env.declare_var(name, v),
                _ => env.declare(name, v),
            }
            Ok(())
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
                let key = self.eval_prop(prop, env)?;
                self.set_key(&ov, key.as_key(), value)
            }
            Pattern::Object { props, rest } => {
                let mut used: Vec<PKey> = Vec::new();
                for (key, elem) in props {
                    let k = self.eval_key(key, env)?;
                    let part = match &k {
                        PKey::Sym(s) if s.private => self.get_private(&value, s)?,
                        _ => self.get_key(&value, k.as_key())?,
                    };
                    let v = self.with_default(elem, part, env)?;
                    self.destructure(&elem.target, v, env, &mut *bind)?;
                    used.push(k);
                }
                if let Some(rest) = rest {
                    // a plain object with what was not destructured
                    let left = Obj::new_object(Some(Value::Object(self.intr.object_proto.clone())));
                    let left = Value::Object(left);
                    self.copy_own(&value, &left, &used)?;
                    self.destructure(&rest.target, left, env, &mut *bind)?;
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
                    it.assign_ident(name, v, env)
                })
            }
            ForTarget::Expr(e) => self.assign_to(e, value, env),
        }
    }

    // ------------------------------------------------------------ iteration

    /// An iterator over `v`: what `for-of`, spread and array destructuring
    /// consume. Arrays and strings are read directly; anything else goes
    /// through the iterator protocol (`Symbol.iterator`), with the
    /// leniency the engine always had: an object with a `next` method is
    /// its own iterator, and one with a `length` is read like an array.
    pub(crate) fn make_iter(&mut self, v: &Value) -> Result<Items, String> {
        match v {
            Value::Array(a) => Ok(Items::Array(Elements {
                arr: a.clone(),
                next: 0,
            })),
            Value::Str(s) => Ok(Items::Chars(s.chars().collect::<Vec<_>>().into_iter())),
            Value::Object(o) => {
                if let Some(m) = self.sym_method(v, WK_ITERATOR)? {
                    return Ok(Items::Iterator {
                        obj: self.iterator_from(&m, v)?,
                    });
                }
                let (next, length) = {
                    let o = o.borrow();
                    (o.get("next"), o.get("length"))
                };
                if is_callable(&next) {
                    return Ok(Items::Iterator { obj: v.clone() });
                }
                if !matches!(length, Value::Undefined) {
                    // an array-like: its `length` properties `0..length`
                    let n = self.to_length(&length)?;
                    let len = (n as usize).min(MAX_ARRAY_GAP);
                    return Ok(Items::ArrayLike {
                        obj: o.clone(),
                        len,
                        next: 0,
                    });
                }
                Err(format!("{} is not iterable", self.describe(v)))
            }
            _ => {
                // only an object can have a Symbol.iterator
                if is_object(v) {
                    if let Some(m) = self.sym_method(v, WK_ITERATOR)? {
                        return Ok(Items::Iterator {
                            obj: self.iterator_from(&m, v)?,
                        });
                    }
                }
                Err(format!("{} is not iterable", self.describe(v)))
            }
        }
    }

    /// What `Symbol.iterator` returns, which must be an object.
    fn iterator_from(&mut self, method: &Value, v: &Value) -> Result<Value, String> {
        let iterator = self.call_value(method, Vec::new(), Some(v.clone()))?;
        if !crate::object::is_object(&iterator) {
            let d = self.describe(&iterator);
            let msg = format!("Result of the Symbol.iterator method is not an object: {d}");
            return Err(self.type_error(msg));
        }
        Ok(iterator)
    }
}

/// What becomes of an identifier's part of a destructured value: declaring
/// the identifier, or assigning to it.
type Bind<'a> = &'a mut dyn FnMut(&mut Interp, &str, Value) -> Result<(), String>;

/// Where an assignment writes.
enum Place {
    Member(Value, PKey),
    Super(PKey),
    Local,
}

/// Put a getter or a setter with the class accessors of its key: a getter
/// and a setter declared apart make one property.
fn upsert_accessor(
    accessors: &mut Vec<(bool, PKey, Accessor)>,
    is_static: bool,
    key: PKey,
    get: Option<Value>,
    set: Option<Value>,
) {
    match accessors
        .iter_mut()
        .find(|(static_, have, _)| *static_ == is_static && pkey_eq(have, &key))
    {
        Some((_, _, acc)) => {
            if get.is_some() {
                acc.get = get;
            }
            if set.is_some() {
                acc.set = set;
            }
        }
        None => accessors.push((is_static, key, Accessor { get, set })),
    }
}

/// Whether two keys are the same one.
fn pkey_eq(a: &PKey, b: &PKey) -> bool {
    match (a, b) {
        (PKey::Str(x), PKey::Str(y)) => x == y,
        (PKey::Sym(x), PKey::Sym(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

/// The key of a class member.
fn member_key(m: &ClassMember) -> Option<&PropKey> {
    match m {
        ClassMember::Method { key, .. }
        | ClassMember::Get { key, .. }
        | ClassMember::Set { key, .. }
        | ClassMember::Field { key, .. } => Some(key),
        ClassMember::StaticBlock(_) => None,
    }
}

/// The constructor a class without one gets: empty for a base class,
/// `constructor(...args) { super(...args); }` for a derived one.
fn default_constructor(derived: bool) -> FuncDef {
    let (params, body) = if derived {
        (
            vec![Param {
                pattern: Pattern::Ident("args".into()),
                default: None,
                rest: true,
            }],
            vec![Stmt::Expr(Expr::Call {
                callee: Box::new(Expr::Super),
                args: vec![Arg::Spread(Expr::Ident("args".into()))],
            })],
        )
    } else {
        (Vec::new(), Vec::new())
    };
    FuncDef {
        name: None,
        params,
        body,
        is_async: false,
        is_generator: false,
        kind: FnKind::Constructor,
        strict: true,
        uses_args: Cell::new(0),
    }
}

/// Whether a function's code reads `arguments`: its own, or that of an
/// arrow inside it. Another function inside has one of its own. Computed
/// once per definition.
fn uses_arguments(def: &FuncDef) -> bool {
    match def.uses_args.get() {
        1 => return false,
        2 => return true,
        _ => {}
    }
    let used = params_use(&def.params) || stmts_use(&def.body);
    def.uses_args.set(u8::from(used) + 1);
    used
}

fn stmts_use(stmts: &[Stmt]) -> bool {
    stmts.iter().any(stmt_use)
}

fn stmt_use(s: &Stmt) -> bool {
    match s {
        Stmt::Expr(e) => expr_use(e),
        Stmt::Var(decls, _) => decls
            .iter()
            .any(|d| d.init.as_ref().is_some_and(expr_use) || pattern_use(&d.pattern)),
        Stmt::ClassDecl(c) => class_use(c),
        // another function has an `arguments` of its own
        Stmt::Func(_) => false,
        Stmt::If { c, t, e } => {
            expr_use(c) || stmt_use(t) || e.as_ref().is_some_and(|s| stmt_use(s))
        }
        Stmt::While { c, body, .. } | Stmt::DoWhile { c, body, .. } => {
            expr_use(c) || stmt_use(body)
        }
        Stmt::Switch { disc, cases } => {
            expr_use(disc)
                || cases
                    .iter()
                    .any(|c| c.test.as_ref().is_some_and(expr_use) || stmts_use(&c.body))
        }
        Stmt::For {
            init,
            cond,
            update,
            body,
            ..
        } => {
            init_use(init.as_ref())
                || cond.as_ref().is_some_and(expr_use)
                || update.as_ref().is_some_and(expr_use)
                || stmt_use(body)
        }
        Stmt::ForIn {
            target, obj, body, ..
        }
        | Stmt::ForOf {
            target,
            iter: obj,
            body,
            ..
        } => target_use(target) || expr_use(obj) || stmt_use(body),
        Stmt::Return(e) => e.as_ref().is_some_and(expr_use),
        Stmt::Block(stmts) => stmts_use(stmts),
        Stmt::Break(_) | Stmt::Continue(_) | Stmt::Empty | Stmt::Debugger => false,
        Stmt::Throw(e) => expr_use(e),
        Stmt::Try {
            body,
            param,
            catch,
            final_,
        } => {
            stmts_use(body)
                || param.as_ref().is_some_and(pattern_use)
                || catch.as_ref().is_some_and(|c| stmts_use(c))
                || final_.as_ref().is_some_and(|c| stmts_use(c))
        }
        Stmt::Labeled { body, .. } => stmt_use(body),
        Stmt::With { obj, body } => expr_use(obj) || stmt_use(body),
        Stmt::Using { decls, .. } => decls.iter().any(|d| d.init.as_ref().is_some_and(expr_use)),
        Stmt::Import(_) | Stmt::Export(_) => false,
    }
}

fn target_use(t: &ForTarget) -> bool {
    match t {
        ForTarget::Decl(p, _) => pattern_use(p),
        ForTarget::Pattern(p) => pattern_use(p),
        ForTarget::Expr(e) => expr_use(e),
    }
}

fn init_use(i: Option<&ForInit>) -> bool {
    match i {
        Some(ForInit::Var(decls, _)) => decls
            .iter()
            .any(|d| d.init.as_ref().is_some_and(expr_use) || pattern_use(&d.pattern)),
        Some(ForInit::Expr(e)) => expr_use(e),
        None => false,
    }
}

fn pattern_use(p: &Pattern) -> bool {
    match p {
        Pattern::Ident(_) => false,
        Pattern::Member { obj, prop } => expr_use(obj) || prop_use(prop),
        Pattern::Object { props, rest } => {
            props.iter().any(|(k, e)| propkey_use(k) || elem_use(e))
                || rest.as_ref().is_some_and(|r| elem_use(r))
        }
        Pattern::Array { elems, rest } => {
            elems.iter().flatten().any(elem_use) || rest.as_ref().is_some_and(|r| elem_use(r))
        }
    }
}

fn elem_use(e: &PatElem) -> bool {
    e.default.as_ref().is_some_and(expr_use) || pattern_use(&e.target)
}

fn prop_use(p: &Prop) -> bool {
    matches!(p, Prop::Computed(e) if expr_use(e))
}

fn propkey_use(k: &PropKey) -> bool {
    matches!(k, PropKey::Computed(e) if expr_use(e))
}

fn params_use(params: &[Param]) -> bool {
    params
        .iter()
        .any(|p| p.default.as_ref().is_some_and(expr_use) || pattern_use(&p.pattern))
}

fn class_use(c: &ClassDef) -> bool {
    // a field initializer and a static block have no `arguments` at all
    c.heritage.as_ref().is_some_and(expr_use)
        || c.members.iter().any(|m| match m {
            ClassMember::Method { key, .. }
            | ClassMember::Get { key, .. }
            | ClassMember::Set { key, .. }
            | ClassMember::Field { key, .. } => propkey_use(key),
            ClassMember::StaticBlock(_) => false,
        })
}

fn args_use(args: &[Arg]) -> bool {
    args.iter().any(|a| match a {
        Arg::Expr(e) | Arg::Spread(e) => expr_use(e),
    })
}

fn expr_use(e: &Expr) -> bool {
    match e {
        Expr::Ident(n) => n == "arguments",
        Expr::Paren(e) | Expr::Await(e) => expr_use(e),
        Expr::Unary { e, .. } => expr_use(e),
        Expr::Update { target, .. } => expr_use(target),
        Expr::Binary { l, r, .. } | Expr::Logical { l, r, .. } => expr_use(l) || expr_use(r),
        Expr::Cond { c, t, f } => expr_use(c) || expr_use(t) || expr_use(f),
        Expr::Assign { target, value, .. } => expr_use(target) || expr_use(value),
        Expr::Destructure { pattern, value } => pattern_use(pattern) || expr_use(value),
        Expr::Seq(items) => items.iter().any(expr_use),
        Expr::Member { obj, prop } => expr_use(obj) || prop_use(prop),
        Expr::OptChain(oc) => {
            expr_use(&oc.base)
                || oc.steps.iter().any(|s| match s {
                    ChainStep::Member(p) => prop_use(p),
                    ChainStep::Call(args) => args_use(args),
                    ChainStep::Template(_) => false,
                })
        }
        Expr::Template(t) => t.exprs.iter().any(expr_use),
        Expr::TaggedTemplate(t) => expr_use(&t.tag),
        Expr::Call { callee, args } => expr_use(callee) || args_use(args),
        Expr::New { callee, args } => expr_use(callee) || args_use(args),
        Expr::Array(items) => items.iter().flatten().any(|i| match i {
            ArrayElem::Expr(e) | ArrayElem::Spread(e) => expr_use(e),
        }),
        Expr::Object(props) => props.iter().any(|p| match p {
            PropDef::KeyValue { key, value } => propkey_use(key) || expr_use(value),
            PropDef::Shorthand { default, .. } => default.as_ref().is_some_and(expr_use),
            PropDef::Method { key, .. } | PropDef::Get { key, .. } | PropDef::Set { key, .. } => {
                propkey_use(key)
            }
            PropDef::Spread(e) => expr_use(e),
        }),
        Expr::Class(c) => class_use(c),
        // another function has an `arguments` of its own; an arrow reads this function's
        Expr::Func(f) => f.kind == FnKind::Arrow && (params_use(&f.params) || stmts_use(&f.body)),
        Expr::Yield { arg, .. } => arg.as_ref().is_some_and(|a| expr_use(a)),
        _ => false,
    }
}

// ---------------------------------------------------------------- free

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
        (Value::RegExp(x), Value::RegExp(y)) => x.ptr_eq(y),
        (Value::Symbol(x), Value::Symbol(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

/// `==` of two primitives.
fn loose_eq(a: &Value, b: &Value) -> bool {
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

/// Number::exponentiate: `powf`, except that `NaN ** x` is NaN (for x ≠ 0),
/// and so is `(-1) ** ±Infinity`.
pub(crate) fn js_pow(a: f64, b: f64) -> f64 {
    if b.is_nan() || (a.is_nan() && b != 0.0) || (a == -1.0 && b.is_infinite()) {
        return f64::NAN;
    }
    a.powf(b)
}

/// The items of an iterable, one at a time.
pub(crate) enum Items {
    /// An array's elements, each read as it is reached.
    Array(Elements),
    Chars(std::vec::IntoIter<char>),
    /// an array-like object: its `length` properties `0..length`
    ArrayLike {
        obj: Object,
        len: usize,
        next: usize,
    },
    /// an iterator: whatever its `next` method yields
    Iterator {
        obj: Value,
    },
}

/// An array being iterated, and how far it has got.
pub(crate) struct Elements {
    arr: Array,
    next: usize,
}

impl Items {
    /// The next item, or None once the iterable is exhausted. `it` runs the
    /// code an iterator object executes.
    pub(crate) fn next(&mut self, it: &mut Interp) -> Result<Option<Value>, String> {
        match self {
            Items::Array(e) => {
                let a = e.arr.borrow();
                if e.next >= a.len {
                    return Ok(None);
                }
                let v = a.get(e.next).clone();
                e.next += 1;
                Ok(Some(v))
            }
            Items::Chars(chars) => Ok(chars.next().map(|c| Value::Str(c.to_string()))),
            Items::ArrayLike { obj, len, next } => {
                if *next >= *len {
                    return Ok(None);
                }
                let v = it.get_member(&Value::Object(obj.clone()), &next.to_string())?;
                *next += 1;
                Ok(Some(v))
            }
            Items::Iterator { obj } => {
                it.burn()?;
                let next = it.get_member(obj, "next")?;
                if !is_callable(&next) {
                    return Err(it.type_error("Iterator has no next method"));
                }
                let r = it.call_value(&next, Vec::new(), Some(obj.clone()))?;
                if !crate::object::is_object(&r) {
                    let d = it.describe(&r);
                    return Err(it.type_error(format!("Iterator result {d} is not an object")));
                }
                // a finished iterator ends the loop, whatever value it carries
                if it.get_member(&r, "done")?.truthy() {
                    return Ok(None);
                }
                Ok(Some(it.get_member(&r, "value")?))
            }
        }
    }
}

/// A class value as the first evaluator kept it: no longer made (a class is
/// a function object now), and kept so that values of this kind still read.
pub struct ClassVal {
    pub name: String,
    pub ctor: Option<FuncDef>,
    pub methods: Vec<(String, FuncDef)>,
    pub statics: Vec<(String, FuncDef)>,
    pub env: Rc<Env>,
}
