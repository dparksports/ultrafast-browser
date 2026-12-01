//! The objects every interpreter starts with: the prototypes, the
//! constructors and their methods. `Intrinsics::build` makes them all once
//! per interpreter, before any script runs; `install_builtins` (in the
//! crate root) then binds the constructors to their global names.
//!
//! A built-in is a function object (`Value::Function`) whose code is a
//! native function. Its receiver arrives through `Interp::native_this`,
//! which is why every built-in method starts with `take_this`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use crate::interp::{Closure, Env, FuncObj, Function, Interp, NativeFn, Obj, Object, Value};
use crate::object::{new_symbol, Attrs, Internal, IterKind, IterState, Key, Symbol, WELL_KNOWN};

/// A built-in function object.
macro_rules! js_fn {
    ($intr:expr, $proto:expr, $name:literal, $len:literal, |$it:ident, $args:ident| $body:expr) => {{
        let f: $crate::interp::NativeFn = std::rc::Rc::new(move |$it, $args| $body);
        $crate::intrinsics::method($intr, $proto, $name, $len, f)
    }};
}

/// A built-in method: `$this` is what it was called on.
macro_rules! js_method {
    ($intr:expr, $proto:expr, $name:literal, $len:literal, |$it:ident, $this:ident, $args:ident| $body:expr) => {{
        let f: $crate::interp::NativeFn = std::rc::Rc::new(move |$it, $args| {
            let $this = $it.take_this();
            $body
        });
        $crate::intrinsics::method($intr, $proto, $name, $len, f)
    }};
}

/// A built-in method under a well-known symbol (`$wk` is its `WK_*` number).
macro_rules! sym_method {
    ($intr:expr, $proto:expr, $wk:expr, $name:literal, $len:literal, |$it:ident, $this:ident, $args:ident| $body:expr) => {{
        let f: $crate::interp::NativeFn = std::rc::Rc::new(move |$it, $args| {
            let $this = $it.take_this();
            $body
        });
        $crate::intrinsics::sym_fn($intr, $proto, $wk, $name, $len, f)
    }};
}

pub(crate) use {js_fn, js_method, sym_method};

pub(crate) struct Intrinsics {
    pub object_proto: Object,
    /// `Function.prototype`: itself callable, and the prototype of every function.
    pub function_proto: Function,
    pub array_proto: Object,
    pub string_proto: Object,
    pub number_proto: Object,
    pub boolean_proto: Object,
    pub symbol_proto: Object,
    pub regexp_proto: Object,
    pub date_proto: Object,
    pub map_proto: Object,
    pub set_proto: Object,
    pub weakmap_proto: Object,
    pub weakset_proto: Object,
    /// `Error.prototype`, then one per `ErrKind`.
    pub error_protos: Vec<Object>,
    pub array_iter_proto: Object,
    pub string_iter_proto: Object,
    pub map_iter_proto: Object,
    pub set_iter_proto: Object,
    /// `globalThis`: its properties are the global variables.
    pub global: Object,
    /// The well-known symbols, by their `WK_*` number (slot 0 unused).
    well_known: Vec<Symbol>,
    /// What `Symbol.for` hands out.
    pub symbol_registry: RefCell<HashMap<String, Symbol>>,
    /// `Function.prototype[Symbol.hasInstance]`, to tell it from a replacement.
    pub has_instance: Value,
    /// `Array.prototype[Symbol.iterator]`: what makes `arguments` iterable.
    pub array_values: Value,
    /// `Array.prototype.join`: `join` writes nested arrays that still use it directly.
    pub array_join: Value,
    /// The `Array` constructor itself.
    pub array_ctor: Value,
    /// The global names the built-ins bind to, for `install_builtins`.
    pub globals: Vec<(&'static str, Value)>,
    /// Every object and function the built-ins made: emptied on drop.
    all: Vec<Value>,
}

impl Intrinsics {
    /// Bind a built-in to its global name.
    pub(crate) fn global(&mut self, name: &'static str, v: Value) {
        self.globals.push((name, v));
    }

    /// A well-known symbol.
    pub(crate) fn wk(&self, id: u8) -> Symbol {
        self.well_known[usize::from(id)].clone()
    }

    /// Remember `v` as one of the built-ins: it is emptied when the
    /// interpreter is dropped.
    pub(crate) fn track(&mut self, v: Value) -> Value {
        self.all.push(v.clone());
        v
    }

    /// Empty every built-in, so that the rings they form (each constructor
    /// is the `constructor` of its prototype) free instead of leaking.
    pub(crate) fn clear(&mut self) {
        let all = std::mem::take(&mut self.all);
        for v in &all {
            match v {
                Value::Object(o) => {
                    let mut o = o.borrow_mut();
                    o.props.clear();
                    o.order.clear();
                    o.proto = None;
                    o.extra = None;
                }
                Value::Function(f) => {
                    let mut f = f.borrow_mut();
                    f.obj.props.clear();
                    f.obj.order.clear();
                    f.obj.proto = None;
                    f.obj.extra = None;
                }
                _ => {}
            }
        }
    }

    /// The prototypes and constructors, with all their methods.
    pub(crate) fn build() -> Intrinsics {
        let mut well_known = Vec::with_capacity(WELL_KNOWN.len());
        well_known.push(new_symbol(None, 0, false));
        for (i, desc) in WELL_KNOWN.iter().enumerate().skip(1) {
            well_known.push(new_symbol(Some((*desc).to_string()), i as u8, false));
        }
        let object_proto = Obj::new_object(None);
        // `Function.prototype` is a callable object with an empty body
        let empty = Rc::new(crate::parser::FuncDef {
            name: Some(String::new()),
            params: Vec::new(),
            body: Vec::new(),
            is_async: false,
            is_generator: false,
            kind: crate::parser::FnKind::Method,
            strict: true,
            uses_args: Cell::new(0),
        });
        let function_proto = Function::new(FuncObj::code(
            Closure {
                def: empty,
                env: Env::new(None),
                this: None,
            },
            false,
        ));
        function_proto.borrow_mut().obj.proto = Some(Value::Object(object_proto.clone()));
        let object = || Some(Value::Object(object_proto.clone()));
        let mut error_protos: Vec<Object> = Vec::with_capacity(8);
        for i in 0..8 {
            // every other error prototype has `Error.prototype` above it
            let proto = if i == 0 {
                object()
            } else {
                Some(Value::Object(error_protos[0].clone()))
            };
            error_protos.push(Obj::new_object(proto));
        }
        let global = Obj::new_object(object());
        global.borrow_mut().set_internal(Internal::Global);
        let mut intr = Intrinsics {
            array_proto: Obj::new_object(object()),
            string_proto: Obj::new_object(object()),
            number_proto: Obj::new_object(object()),
            boolean_proto: Obj::new_object(object()),
            symbol_proto: Obj::new_object(object()),
            regexp_proto: Obj::new_object(object()),
            date_proto: Obj::new_object(object()),
            map_proto: Obj::new_object(object()),
            set_proto: Obj::new_object(object()),
            weakmap_proto: Obj::new_object(object()),
            weakset_proto: Obj::new_object(object()),
            array_iter_proto: Obj::new_object(object()),
            string_iter_proto: Obj::new_object(object()),
            map_iter_proto: Obj::new_object(object()),
            set_iter_proto: Obj::new_object(object()),
            global,
            error_protos,
            well_known,
            symbol_registry: RefCell::new(HashMap::new()),
            has_instance: Value::Undefined,
            array_values: Value::Undefined,
            array_join: Value::Undefined,
            array_ctor: Value::Undefined,
            globals: Vec::new(),
            object_proto,
            function_proto,
            all: Vec::new(),
        };
        for v in [
            Value::Object(intr.object_proto.clone()),
            Value::Function(intr.function_proto.clone()),
            Value::Object(intr.global.clone()),
            Value::Object(intr.array_proto.clone()),
            Value::Object(intr.string_proto.clone()),
            Value::Object(intr.number_proto.clone()),
            Value::Object(intr.boolean_proto.clone()),
            Value::Object(intr.symbol_proto.clone()),
            Value::Object(intr.regexp_proto.clone()),
            Value::Object(intr.date_proto.clone()),
            Value::Object(intr.map_proto.clone()),
            Value::Object(intr.set_proto.clone()),
            Value::Object(intr.weakmap_proto.clone()),
            Value::Object(intr.weakset_proto.clone()),
            Value::Object(intr.array_iter_proto.clone()),
            Value::Object(intr.string_iter_proto.clone()),
            Value::Object(intr.map_iter_proto.clone()),
            Value::Object(intr.set_iter_proto.clone()),
        ] {
            intr.track(v);
        }
        for proto in intr.error_protos.clone() {
            intr.track(Value::Object(proto));
        }
        crate::builtins_core::install(&mut intr);
        crate::builtins_object::install(&mut intr);
        crate::builtins_symbol::install(&mut intr);
        crate::builtins_array::install(&mut intr);
        crate::builtins_error::install(&mut intr);
        crate::builtins_number::install(&mut intr);
        crate::builtins_string::install(&mut intr);
        crate::builtins_regexp::install(&mut intr);
        crate::builtins_collection::install(&mut intr);
        crate::builtins_date::install(&mut intr);
        crate::builtins_json::install(&mut intr);
        intr
    }
}

/// A built-in function object, remembered with the others.
pub(crate) fn native_fn(
    intr: &mut Intrinsics,
    name: &str,
    len: u8,
    ctor: bool,
    f: NativeFn,
) -> Value {
    let proto = Value::Function(intr.function_proto.clone());
    intr.track(Value::Function(Function::new(FuncObj::native(
        name, len, ctor, f, proto,
    ))))
}

/// Define a built-in on `target` (an object or a function object):
/// writable, not enumerated, configurable.
pub(crate) fn method(
    intr: &mut Intrinsics,
    target: &Value,
    name: &str,
    len: u8,
    f: NativeFn,
) -> Value {
    let v = native_fn(intr, name, len, false, f);
    crate::object::with_named_mut(target, |o| o.define_data(name, v.clone(), Attrs::HIDDEN));
    v
}

/// The same, under a well-known symbol.
pub(crate) fn sym_fn(
    intr: &mut Intrinsics,
    target: &Value,
    wk: u8,
    name: &str,
    len: u8,
    f: NativeFn,
) -> Value {
    let v = native_fn(intr, name, len, false, f);
    let sym = intr.wk(wk);
    crate::object::with_named_mut(target, |o| {
        o.define_sym(&sym, crate::object::Slot::Data(v.clone(), Attrs::HIDDEN))
    });
    v
}

/// `args[i]`, or `undefined`.
pub(crate) fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Undefined)
}

/// The object an iterator's `next` returns: `{ value, done }`.
pub(crate) fn iterator_result(it: &mut Interp, value: Value, done: bool) -> Result<Value, String> {
    let o = Obj::new_object(Some(Value::Object(it.intr.object_proto.clone())));
    {
        let mut o = o.borrow_mut();
        o.set("value", value);
        o.set("done", Value::Bool(done));
    }
    Ok(Value::Object(o))
}

/// A new iterator object over `target`, of the kind a `next` reads.
pub(crate) fn new_iterator(
    proto: &Object,
    kind: IterKind,
    target: Value,
    keys: Vec<Value>,
) -> Value {
    let o = Obj::new_object(Some(Value::Object(proto.clone())));
    o.borrow_mut().set_internal(Internal::Iter(IterState {
        kind,
        target,
        next: 0,
        keys,
    }));
    Value::Object(o)
}

/// Read an iterator's state: its kind, target, how far it has got and its keys.
pub(crate) fn iter_state(v: &Value) -> Option<(IterKind, Value, usize, Vec<Value>)> {
    let Value::Object(o) = v else { return None };
    let o = o.borrow();
    match o.internal() {
        Some(Internal::Iter(st)) => Some((st.kind, st.target.clone(), st.next, st.keys.clone())),
        _ => None,
    }
}

/// Advance an iterator object's position to `next`.
pub(crate) fn set_iter_next(v: &Value, next: usize) {
    if let Value::Object(o) = v {
        let mut o = o.borrow_mut();
        if let Some(Internal::Iter(st)) = o.extra.as_mut().and_then(|x| x.internal.as_mut()) {
            st.next = next;
        }
    }
}

/// The `next` of an iterator over an array or an array-like: what
/// `Array.prototype.keys`, `values` and `entries` return.
pub(crate) fn array_iterator_next(it: &mut Interp, this: &Value) -> Result<Value, String> {
    let Some((kind, target, next, _)) = iter_state(this) else {
        return Err(it.type_error("next called on a non-iterator"));
    };
    let length = match &target {
        Value::Array(a) => a.borrow().len as f64,
        other => {
            let n = it.get_key(other, Key::Str("length"))?;
            it.to_length(&n)?
        }
    };
    if next as f64 >= length {
        return iterator_result(it, Value::Undefined, true);
    }
    // the position moves on before the element is read: reading it may run script
    set_iter_next(this, next + 1);
    let value = it.get_element(&target, next)?;
    let value = match kind {
        IterKind::ArrayKey => Value::Num(next as f64),
        IterKind::ArrayValue => value,
        IterKind::ArrayEntry => Value::Array(crate::interp::Array::new(vec![
            Value::Num(next as f64),
            value,
        ])),
        _ => return Err(it.type_error("next called on a non-iterator")),
    };
    iterator_result(it, value, false)
}
