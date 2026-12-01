//! `Symbol`: unique property keys, `Symbol.for`/`keyFor`, and the
//! well-known symbols as properties of the `Symbol` object.
//!
//! A symbol is a primitive: `typeof` gives "symbol", and converting one
//! to a string is a TypeError (the engine's `to_string` raises it).

use std::rc::Rc;

use crate::interp::{Interp, Value};
use crate::intrinsics::{arg, js_fn, js_method, native_fn, Intrinsics};
use crate::object::{new_symbol, Accessor, Attrs, Symbol, WELL_KNOWN};

/// The `Symbol` constructor: a new symbol with an optional description.
/// Not a constructor: `new Symbol()` is a TypeError.
fn symbol_fn(it: &mut Interp, args: Vec<Value>) -> Result<Value, String> {
    let desc = match args.first() {
        None | Some(Value::Undefined) => None,
        Some(v) => Some(it.to_string(v)?),
    };
    Ok(Value::Symbol(new_symbol(desc, 0, false)))
}

/// The receiver of a `Symbol.prototype` method, which must be a symbol.
fn this_symbol(it: &mut Interp, this: &Value, method: &str) -> Result<Symbol, String> {
    match this {
        Value::Symbol(s) => Ok(s.clone()),
        _ => Err(it.type_error(format!(
            "Symbol.prototype.{method} requires that 'this' be a Symbol"
        ))),
    }
}

pub(crate) fn install(intr: &mut Intrinsics) {
    let target = native_fn(intr, "Symbol", 0, false, Rc::new(symbol_fn));
    let proto = intr.symbol_proto.clone();
    let proto = Value::Object(proto);
    crate::object::with_named_mut(&proto, |o| {
        o.define_data("constructor", target.clone(), Attrs::HIDDEN);
    });
    crate::object::with_named_mut(&target, |o| {
        o.define_data("prototype", proto.clone(), Attrs::LOCKED);
    });
    // the well-known symbols, as `Symbol.iterator` and its kin
    for (i, desc) in WELL_KNOWN.iter().enumerate().skip(1) {
        let name = desc.strip_prefix("Symbol.").unwrap_or(desc);
        crate::object::with_named_mut(&target, |o| {
            o.define_data(name, Value::Symbol(intr.wk(i as u8)), Attrs::HIDDEN);
        });
    }
    js_fn!(intr, &target, "for", 1, |it, args| {
        let key = it.arg_str(&args, 0)?;
        // one symbol per key, for the whole interpreter
        let registry = &it.intr.symbol_registry;
        let existing = registry.borrow().get(&key).cloned();
        let sym = match existing {
            Some(s) => s,
            None => {
                let s = new_symbol(Some(key.clone()), 0, false);
                registry.borrow_mut().insert(key, s.clone());
                s
            }
        };
        Ok(Value::Symbol(sym))
    });
    js_fn!(intr, &target, "keyFor", 1, |it, args| match arg(&args, 0) {
        Value::Symbol(s) => {
            // the key `Symbol.for` made this symbol under, if any
            let found = it
                .intr
                .symbol_registry
                .borrow()
                .iter()
                .find(|(_, v)| Rc::ptr_eq(v, &s))
                .map(|(k, _)| Value::Str(k.clone()))
                .unwrap_or(Value::Undefined);
            Ok(found)
        }
        other => {
            let d = it.describe(&other);
            Err(it.type_error(format!("{d} is not a symbol")))
        }
    });
    intr.global("Symbol", target.clone());

    // `Symbol.prototype`: the description, and the conversions
    let proto = proto_value(intr);
    js_method!(intr, &proto, "toString", 0, |it, this, _args| {
        let s = this_symbol(it, &this, "toString")?;
        Ok(Value::Str(s.to_symbol_string()))
    });
    js_method!(intr, &proto, "valueOf", 0, |it, this, _args| {
        this_symbol(it, &this, "valueOf").map(Value::Symbol)
    });
    // `description`
    let get = native_fn(
        intr,
        "get description",
        0,
        false,
        Rc::new(|it, _args| {
            let this = it.take_this();
            match this {
                Value::Symbol(s) => match &s.desc {
                    Some(d) => Ok(Value::Str(d.clone())),
                    None => Ok(Value::Undefined),
                },
                _ => Err(
                    it.type_error("Symbol.prototype.description requires that 'this' be a Symbol")
                ),
            }
        }),
    );
    crate::object::with_named_mut(&proto, |o| {
        o.define_accessor(
            "description",
            Accessor {
                get: Some(get),
                set: None,
            },
            Attrs::HIDDEN_ACCESSOR,
        );
    });
    // `Symbol.prototype[Symbol.toStringTag]` is "Symbol"
    let tag = intr.wk(crate::object::WK_TO_STRING_TAG);
    crate::object::with_named_mut(&proto, |o| {
        o.define_sym(
            &tag,
            crate::object::Slot::Data(Value::Str("Symbol".into()), Attrs::HIDDEN),
        );
    });
}

/// `Symbol.prototype` as a `Value`, for the macros that define on it.
fn proto_value(intr: &mut Intrinsics) -> Value {
    Value::Object(intr.symbol_proto.clone())
}
