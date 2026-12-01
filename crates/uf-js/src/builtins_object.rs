//! `Object` and `Function`: the two constructors every script reaches for,
//! with their statics. `Object.prototype` and `Function.prototype` are
//! installed in `builtins_core`.
//!
//! `freeze`, `seal` and their predicates are shallow, as the specification
//! has them: the attributes of the properties an object owns change, what
//! those properties refer to does not.

use std::rc::Rc;

use crate::interp::{Array, FuncObj, Function, Interp, Obj, Value};
use crate::intrinsics::{arg, js_fn, native_fn, Intrinsics};
use crate::object::{array_index, find_own, is_object, same_value, Attrs, Desc, Key, PKey, Slot};

/// The `Object` constructor: `Object(x)` is `x` when it is an object, the
/// box of `x` when it is a primitive, and an empty object otherwise.
fn object_constructor(it: &mut Interp, args: Vec<Value>) -> Result<Value, String> {
    let v = arg(&args, 0);
    match &v {
        Value::Undefined | Value::Null => Ok(Value::Object(Obj::new_object(Some(Value::Object(
            it.intr.object_proto.clone(),
        ))))),
        v if is_object(v) => Ok(v.clone()),
        other => it.to_object(other),
    }
}

/// What `freeze` and `seal` do to a property.
#[derive(Clone, Copy)]
enum Harden {
    /// `configurable` becomes false.
    Seal,
    /// `configurable` and, on a data property, `writable` become false.
    Freeze,
}

/// The attributes `kind` gives a property that now has `a`.
fn hardened(a: Attrs, kind: Harden) -> Attrs {
    Attrs {
        writable: match kind {
            Harden::Seal => a.writable,
            Harden::Freeze => false,
        },
        enumerable: a.enumerable,
        configurable: false,
    }
}

/// Harden one own property of `o`. False when it was already
/// non-configurable (nothing changed there).
fn harden_own(o: &mut Obj, key: &PKey, kind: Harden) -> bool {
    match key.as_key() {
        Key::Str(name) => match find_own(o, Key::Str(name)) {
            Some(slot) => {
                let attrs = slot.attrs();
                if !attrs.configurable {
                    return false;
                }
                let slot = slot_with_attrs(slot, hardened(attrs, kind));
                store_slot(o, name, slot);
                true
            }
            None => true,
        },
        Key::Sym(sym) => match o.find_sym(sym) {
            Some(slot) => {
                let attrs = slot.attrs();
                if !attrs.configurable {
                    return false;
                }
                o.define_sym(sym, slot_with_attrs(slot, hardened(attrs, kind)));
                true
            }
            None => true,
        },
    }
}

/// `slot` with other attributes, whatever kind of property it is.
fn slot_with_attrs(slot: Slot, a: Attrs) -> Slot {
    match slot {
        Slot::Data(v, _) => Slot::Data(v, a),
        Slot::Accessor(acc, _) => Slot::Accessor(acc, a),
    }
}

/// Store `slot` under the string key `name`, as the kind of property it is.
fn store_slot(o: &mut Obj, name: &str, slot: Slot) {
    match slot {
        Slot::Data(v, a) => o.define_data(name, v, a),
        Slot::Accessor(acc, a) => o.define_accessor(name, acc, a),
    }
}

/// `Object.freeze` and `Object.seal`: the object stops being extensible,
/// and each own property is hardened. An array's elements and its `length`
/// are properties like any other here.
fn harden_object(it: &mut Interp, o: &Value, kind: Harden) -> Result<Value, String> {
    let keys = it.own_keys(o)?;
    for key in keys {
        // an array's elements and its `length` are stored apart
        let is_array_store = matches!(o, Value::Array(_))
            && matches!(&key, PKey::Str(s) if array_index(s).is_some() || s == "length");
        if is_array_store {
            let PKey::Str(name) = &key else {
                unreachable!("a string key")
            };
            let attrs = it
                .own_slot(o, key.as_key())?
                .map(|s| s.attrs())
                .unwrap_or(Attrs::DATA);
            if attrs.configurable {
                let new_attrs = hardened(attrs, kind);
                crate::object::with_named_mut(o, |obj| {
                    if new_attrs == Attrs::DATA {
                        if let Some(x) = &mut obj.extra {
                            x.attrs.remove(name);
                        }
                    } else {
                        obj.extras_mut().attrs.insert(name.clone(), new_attrs);
                    }
                });
            }
            continue;
        }
        crate::object::with_named_mut(o, |obj| {
            harden_own(obj, &key, kind);
        });
    }
    crate::object::with_named_mut(o, |obj| obj.extras_mut().extensible = false);
    Ok(o.clone())
}

/// Whether `o` has every own property `frozen` (`frozen`) or
/// `sealed` (`sealed`) requires.
fn seal_state(it: &mut Interp, o: &Value, frozen: bool) -> Result<Value, String> {
    if !is_object(o) {
        // a primitive is always sealed: nothing can be added to it
        return Ok(Value::Bool(true));
    }
    if !crate::object::with_named(o, Obj::is_extensible).unwrap_or(false) {
        let keys = it.own_keys(o)?;
        let mut all = true;
        for key in keys {
            let slot = it.own_slot(o, key.as_key())?;
            let Some(slot) = slot else { continue };
            let attrs = slot.attrs();
            if attrs.configurable {
                all = false;
                break;
            }
            if frozen {
                if let Slot::Data(_, a) = slot {
                    if a.writable {
                        all = false;
                        break;
                    }
                }
            }
        }
        return Ok(Value::Bool(all));
    }
    Ok(Value::Bool(false))
}

/// The keys of `o` an enumeration sees, filtered by `keep`.
fn enum_own_keys(it: &mut Interp, o: &Value, symbols: bool) -> Result<Vec<Value>, String> {
    let obj = it.to_object(o)?;
    let mut out = Vec::new();
    if !symbols {
        for k in it.own_strings(&obj) {
            if it
                .own_slot(&obj, Key::Str(&k))?
                .is_some_and(|s| s.attrs().enumerable)
            {
                out.push(Value::Str(k));
            }
        }
    } else {
        for s in crate::object::with_named(&obj, Obj::syms).unwrap_or_default() {
            if it
                .own_slot(&obj, Key::Sym(&s))?
                .is_some_and(|slot| slot.attrs().enumerable)
            {
                out.push(Value::Symbol(s));
            }
        }
    }
    Ok(out)
}

pub(crate) fn install(intr: &mut Intrinsics) {
    let target = native_fn(intr, "Object", 1, true, Rc::new(object_constructor));
    let proto = Value::Object(intr.object_proto.clone());
    crate::object::with_named_mut(&proto, |o| {
        o.define_data("constructor", target.clone(), Attrs::HIDDEN);
    });
    crate::object::with_named_mut(&target, |o| {
        o.define_data("prototype", proto, Attrs::LOCKED);
    });
    let object = target.clone();

    js_fn!(intr, &object, "keys", 1, |it, args| {
        let keys = enum_own_keys(it, &arg(&args, 0), false)?;
        Ok(Value::Array(Array::new(keys)))
    });
    js_fn!(intr, &object, "values", 1, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        let mut out = Vec::new();
        for k in enum_own_keys(it, &o, false)? {
            let Value::Str(k) = k else { continue };
            out.push(it.get_key(&o, Key::Str(&k))?);
        }
        Ok(Value::Array(Array::new(out)))
    });
    js_fn!(intr, &object, "entries", 1, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        let mut out = Vec::new();
        for k in enum_own_keys(it, &o, false)? {
            let Value::Str(k) = k else { continue };
            out.push(Value::Array(Array::new(vec![
                Value::Str(k.clone()),
                it.get_key(&o, Key::Str(&k))?,
            ])));
        }
        Ok(Value::Array(Array::new(out)))
    });
    js_fn!(intr, &object, "assign", 2, |it, args| {
        let to = it.to_object(&arg(&args, 0))?;
        for source in args.iter().skip(1) {
            it.burn()?;
            it.copy_own(source, &to, &[])?;
        }
        Ok(to)
    });
    js_fn!(intr, &object, "create", 2, |it, args| {
        let proto = arg(&args, 0);
        let proto = match &proto {
            Value::Null => None,
            p if is_object(p) => Some(p.clone()),
            other => {
                let d = it.describe(other);
                return Err(it.type_error(format!(
                    "Object prototype may only be an Object or null: {d}"
                )));
            }
        };
        let o = Value::Object(Obj::new_object(proto));
        let descs = arg(&args, 1);
        if !matches!(descs, Value::Undefined) {
            for k in enum_own_keys(it, &descs, false)? {
                let Value::Str(k) = k else { continue };
                let desc = it.get_key(&descs, Key::Str(&k))?;
                let desc = it.desc_from_object(&desc)?;
                it.define_prop(&o, Key::Str(&k), &desc, true)?;
            }
        }
        Ok(o)
    });
    js_fn!(intr, &object, "defineProperty", 3, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        let key = it.to_property_key(&arg(&args, 1))?;
        let desc_obj = arg(&args, 2);
        let desc = it.desc_from_object(&desc_obj)?;
        it.define_prop(&o, key.as_key(), &desc, true)?;
        Ok(o)
    });
    js_fn!(intr, &object, "defineProperties", 2, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        let descs = it.to_object(&arg(&args, 1))?;
        for k in enum_own_keys(it, &descs, false)? {
            let Value::Str(k) = k else { continue };
            let desc = it.get_key(&descs, Key::Str(&k))?;
            let desc = it.desc_from_object(&desc)?;
            it.define_prop(&o, Key::Str(&k), &desc, true)?;
        }
        Ok(o)
    });
    js_fn!(intr, &object, "getOwnPropertyDescriptor", 2, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        let key = it.to_property_key(&arg(&args, 1))?;
        match it.get_own_desc(&o, key.as_key())? {
            Some(desc) => it.desc_to_object(&desc),
            None => Ok(Value::Undefined),
        }
    });
    js_fn!(intr, &object, "getOwnPropertyNames", 1, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        let names = it.own_strings(&o).into_iter().map(Value::Str).collect();
        Ok(Value::Array(Array::new(names)))
    });
    js_fn!(intr, &object, "getOwnPropertySymbols", 1, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        let syms = crate::object::with_named(&o, Obj::syms).unwrap_or_default();
        Ok(Value::Array(Array::new(
            syms.into_iter().map(Value::Symbol).collect(),
        )))
    });
    js_fn!(intr, &object, "getPrototypeOf", 1, |it, args| {
        let o = it.to_object(&arg(&args, 0))?;
        Ok(it.proto_of(&o).unwrap_or(Value::Null))
    });
    js_fn!(intr, &object, "setPrototypeOf", 2, |it, args| {
        let o = arg(&args, 0);
        it.coercible(&o)?;
        let proto = arg(&args, 1);
        let proto = if matches!(proto, Value::Null) {
            None
        } else {
            Some(proto)
        };
        it.set_proto(&o, proto)?;
        Ok(o)
    });
    js_fn!(intr, &object, "is", 2, |_it, args| {
        Ok(Value::Bool(same_value(&arg(&args, 0), &arg(&args, 1))))
    });
    js_fn!(intr, &object, "freeze", 1, |it, args| {
        let o = arg(&args, 0);
        if is_object(&o) {
            return harden_object(it, &o, Harden::Freeze);
        }
        Ok(o)
    });
    js_fn!(intr, &object, "isFrozen", 1, |it, args| {
        seal_state(it, &arg(&args, 0), true)
    });
    js_fn!(intr, &object, "seal", 1, |it, args| {
        let o = arg(&args, 0);
        if is_object(&o) {
            return harden_object(it, &o, Harden::Seal);
        }
        Ok(o)
    });
    js_fn!(intr, &object, "isSealed", 1, |it, args| {
        seal_state(it, &arg(&args, 0), false)
    });
    js_fn!(intr, &object, "preventExtensions", 1, |_it, args| {
        let o = arg(&args, 0);
        if is_object(&o) {
            crate::object::with_named_mut(&o, |obj| obj.extras_mut().extensible = false);
        }
        Ok(o)
    });
    js_fn!(intr, &object, "isExtensible", 1, |_it, args| {
        let o = arg(&args, 0);
        Ok(Value::Bool(
            is_object(&o) && crate::object::with_named(&o, Obj::is_extensible).unwrap_or(false),
        ))
    });
    js_fn!(intr, &object, "fromEntries", 1, |it, args| {
        let o = Value::Object(Obj::new_object(Some(Value::Object(
            it.intr.object_proto.clone(),
        ))));
        let mut source = it.make_iter(&arg(&args, 0))?;
        while let Some(entry) = source.next(it)? {
            it.burn()?;
            let Value::Array(_) = &entry else {
                let d = it.describe(&entry);
                return Err(it.type_error(format!(
                    "Object.fromEntries requires an iterable of key/value pairs, got {d}"
                )));
            };
            let key = it.get_element(&entry, 0)?;
            let key = it.to_property_key(&key)?;
            let value = it.get_element(&entry, 1)?;
            it.define_prop(&o, key.as_key(), &Desc::data(value, Attrs::DATA), true)?;
        }
        Ok(o)
    });
    intr.global("Object", target);

    // `Function`: a constructor the scripts can name; its prototype is
    // where call, apply, bind and toString live. `new Function(body)` is
    // not compiled here: what it hands back is an empty function.
    let function = native_fn(
        intr,
        "Function",
        1,
        true,
        Rc::new(|it, _args| {
            let empty = Rc::new(crate::parser::FuncDef {
                name: Some("anonymous".into()),
                params: Vec::new(),
                body: Vec::new(),
                is_async: false,
                is_generator: false,
                kind: crate::parser::FnKind::Function,
                strict: true,
                uses_args: std::cell::Cell::new(0),
            });
            let f = Function::new(FuncObj::code(
                crate::interp::Closure {
                    def: empty,
                    env: crate::interp::Env::new(None),
                    this: None,
                },
                true,
            ));
            f.borrow_mut().obj.proto = Some(Value::Function(it.intr.function_proto.clone()));
            Ok(Value::Function(f))
        }),
    );
    let fproto = Value::Function(intr.function_proto.clone());
    crate::object::with_named_mut(&fproto, |o| {
        o.define_data("constructor", function.clone(), Attrs::HIDDEN);
    });
    crate::object::with_named_mut(&function, |o| {
        o.define_data("prototype", fproto, Attrs::LOCKED);
    });
    intr.global("Function", function);
}
