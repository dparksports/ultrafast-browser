//! `Object.prototype`, `Function.prototype` and the iterator prototypes:
//! what every object, every function and every iterator can do.

use std::rc::Rc;

use crate::interp::{FuncInner, FuncObj, Function, Interp, Obj, Value};
use crate::intrinsics::{
    arg, array_iterator_next, iterator_result, iter_state, js_method, native_fn, set_iter_next,
    sym_method, Intrinsics,
};
use crate::object::{
    is_object, Accessor, Attrs, Internal, Key, WK_HAS_INSTANCE, WK_ITERATOR, WK_TO_STRING_TAG,
    MAX_CHAIN,
};
use crate::props::same_object;

/// Most arguments one call may receive through `apply`: a hostile
/// array-like would otherwise be read a billion times.
const MAX_ARGS: usize = 100_000;

pub(crate) fn install(intr: &mut Intrinsics) {
    object_prototype(intr);
    function_prototype(intr);
    iterators(intr);
}

/// `CreateListFromArrayLike`: the elements `0..length` of `v`.
pub(crate) fn list_from_array_like(it: &mut Interp, v: &Value) -> Result<Vec<Value>, String> {
    if matches!(v, Value::Undefined | Value::Null) {
        return Ok(Vec::new());
    }
    let obj = it.to_object(v)?;
    let n = it.get_key(&obj, Key::Str("length"))?;
    let len = it.to_length(&n)?;
    let mut out = Vec::new();
    for i in 0..(len as usize).min(MAX_ARGS) {
        it.burn()?;
        out.push(it.get_key(&obj, Key::Str(&i.to_string()))?);
    }
    Ok(out)
}

/// The tag `Object.prototype.toString` gives a built-in object.
fn builtin_tag(v: &Value) -> &'static str {
    match v {
        Value::Array(_) => "Array",
        Value::Function(_) | Value::Native(_) | Value::Class(_) => "Function",
        Value::Object(o) => match o.borrow().internal() {
            Some(Internal::Date(_)) => "Date",
            Some(Internal::Map(_)) => "Map",
            Some(Internal::Set(_)) => "Set",
            Some(Internal::WeakMap(_)) => "WeakMap",
            Some(Internal::WeakSet(_)) => "WeakSet",
            Some(Internal::Str(_)) => "String",
            Some(Internal::Num(_)) => "Number",
            Some(Internal::Bool(_)) => "Boolean",
            Some(Internal::Sym(_)) => "Symbol",
            _ => "Object",
        },
        _ => "Object",
    }
}

fn object_prototype(intr: &mut Intrinsics) {
    let proto = intr.object_proto.clone();
    let target = Value::Object(proto.clone());
    js_method!(intr, &target, "hasOwnProperty", 1, |it, this, args| {
        it.coercible(&this)?;
        let key = it.to_property_key(&arg(&args, 0))?;
        Ok(Value::Bool(it.has_own(&this, key.as_key())?))
    });
    js_method!(intr, &target, "isPrototypeOf", 1, |it, this, args| {
        let v = arg(&args, 0);
        if !is_object(&v) || !is_object(&this) {
            return Ok(Value::Bool(false));
        }
        let mut cur = it.proto_of(&v);
        for _ in 0..MAX_CHAIN {
            match cur {
                Some(p) => {
                    if same_object(&p, &this) {
                        return Ok(Value::Bool(true));
                    }
                    cur = it.proto_of(&p);
                }
                None => break,
            }
        }
        Ok(Value::Bool(false))
    });
    js_method!(intr, &target, "propertyIsEnumerable", 1, |it, this, args| {
        it.coercible(&this)?;
        let key = it.to_property_key(&arg(&args, 0))?;
        let enumerable = it
            .own_slot(&this, key.as_key())?
            .is_some_and(|s| s.attrs().enumerable);
        Ok(Value::Bool(enumerable))
    });
    js_method!(intr, &target, "toString", 0, |it, this, _args| {
        let tag = match &this {
            Value::Undefined => "Undefined".to_string(),
            Value::Null => "Null".to_string(),
            _ => {
                let obj = it.to_object(&this)?;
                // a `Symbol.toStringTag` names the object
                let wk = it.intr.wk(WK_TO_STRING_TAG);
                match it.get_key(&obj, Key::Sym(&wk))? {
                    Value::Str(s) => s,
                    _ => builtin_tag(&obj).to_string(),
                }
            }
        };
        Ok(Value::Str(format!("[object {tag}]")))
    });
    js_method!(intr, &target, "toLocaleString", 0, |it, this, _args| {
        let s = it.get_member(&this, "toString")?;
        it.call_value(&s, Vec::new(), Some(this))
    });
    js_method!(intr, &target, "valueOf", 0, |it, this, _args| it.to_object(&this));
    // `__proto__`: the prototype, readable and replaceable
    let get = native_fn(intr, "get __proto__", 0, false, Rc::new(|it, _args| {
        let this = it.take_this();
        Ok(it.proto_of(&this).unwrap_or(Value::Null))
    }));
    let set = native_fn(intr, "set __proto__", 1, false, Rc::new(|it, args| {
        let this = it.take_this();
        let v = arg(&args, 0);
        let proto = match &v {
            Value::Null => None,
            v if is_object(v) => Some(v.clone()),
            _ => return Ok(Value::Undefined),
        };
        it.set_proto(&this, proto)?;
        Ok(Value::Undefined)
    }));
    proto.borrow_mut().define_accessor(
        "__proto__",
        Accessor { get: Some(get), set: Some(set) },
        Attrs::HIDDEN_ACCESSOR,
    );
}

/// `Function.prototype.toString`: the source text of a function, or what
/// a built-in shows.
pub(crate) fn function_to_string(it: &mut Interp, f: &Value) -> Result<Value, String> {
    let text = match f {
        Value::Native(n) => format!("function {}() {{ [native code] }}", n.name),
        Value::Function(fw) => {
            let fw = fw.borrow();
            match &fw.inner {
                FuncInner::Native(n) => format!("function {}() {{ [native code] }}", n.name),
                FuncInner::Bound { .. } => "function () { [native code] }".to_string(),
                FuncInner::Code(_) if fw.class.is_some() => {
                    format!("class {} {{ [code] }}", fw.name())
                }
                FuncInner::Code(_) => format!("function {}() {{ [code] }}", fw.name()),
            }
        }
        _ => {
            return Err(it.type_error(
                "Function.prototype.toString requires that 'this' be a Function",
            ))
        }
    };
    Ok(Value::Str(text))
}

fn function_prototype(intr: &mut Intrinsics) {
    let target = Value::Function(intr.function_proto.clone());
    js_method!(intr, &target, "call", 1, |it, this, args| {
        let f = it.callable(&this)?;
        let mut args = args;
        let this_arg = if args.is_empty() {
            Value::Undefined
        } else {
            args.remove(0)
        };
        it.call_value(&f, args, Some(this_arg))
    });
    js_method!(intr, &target, "apply", 1, |it, this, args| {
        let f = it.callable(&this)?;
        let this_arg = arg(&args, 0);
        let list = list_from_array_like(it, &arg(&args, 1))?;
        it.call_value(&f, list, Some(this_arg))
    });
    js_method!(intr, &target, "bind", 1, |it, this, args| {
        let target = it.callable(&this)?;
        let this_arg = arg(&args, 0);
        let mut bound_args: Vec<Value> = args.iter().skip(1).cloned().collect();
        // binding a bound function goes straight to its target: the
        // innermost `this` wins, and the bound arguments come first
        let (target, this_arg, depth, ctor) = match &target {
            Value::Function(f) => {
                let f = f.borrow();
                match &f.inner {
                    FuncInner::Bound {
                        target: inner,
                        this: bound_this,
                        args: inner_args,
                    } => {
                        let mut all = inner_args.clone();
                        all.append(&mut bound_args);
                        bound_args = all;
                        (inner.clone(), bound_this.clone(), f.bound, f.ctor)
                    }
                    _ => (target.clone(), this_arg, 0, f.ctor),
                }
            }
            _ => (target, this_arg, 0, true),
        };
        let obj = FuncObj {
            inner: FuncInner::Bound {
                target,
                this: this_arg,
                args: bound_args,
            },
            obj: Obj::with_proto(Some(Value::Function(it.intr.function_proto.clone()))),
            home: None,
            ctor,
            len: 0,
            name: None,
            strict: true,
            class: None,
            bound: depth.saturating_add(1),
        };
        Ok(Value::Function(Function::new(obj)))
    });
    js_method!(intr, &target, "toString", 0, |it, this, _args| {
        function_to_string(it, &this)
    });
    let has = sym_method!(intr, &target, WK_HAS_INSTANCE, "[Symbol.hasInstance]", 1, |it, this, args| {
        Ok(Value::Bool(it.ordinary_has_instance(&arg(&args, 0), &this)?))
    });
    intr.has_instance = has;
}

fn iterators(intr: &mut Intrinsics) {
    let array = Value::Object(intr.array_iter_proto.clone());
    js_method!(intr, &array, "next", 0, |it, this, _args| array_iterator_next(it, &this));
    sym_method!(intr, &array, WK_ITERATOR, "[Symbol.iterator]", 0, |_it, this, _args| Ok(this));
    let string = Value::Object(intr.string_iter_proto.clone());
    js_method!(intr, &string, "next", 0, |it, this, _args| string_iterator_next(it, &this));
    sym_method!(intr, &string, WK_ITERATOR, "[Symbol.iterator]", 0, |_it, this, _args| Ok(this));
}

/// `next` of an iterator over a string: one code point at a time.
fn string_iterator_next(it: &mut Interp, this: &Value) -> Result<Value, String> {
    let Some((_, target, next, _)) = iter_state(this) else {
        return Err(it.type_error("next called on a non-iterator"));
    };
    let Value::Str(s) = &target else {
        return Err(it.type_error("next called on a non-iterator"));
    };
    set_iter_next(this, next + 1);
    match s.chars().nth(next) {
        Some(c) => iterator_result(it, Value::Str(c.to_string()), false),
        None => iterator_result(it, Value::Undefined, true),
    }
}
