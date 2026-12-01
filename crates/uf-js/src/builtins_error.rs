//! The error constructors (`Error`, `TypeError`, `RangeError`, ...) and
//! what an error object knows: its `name`, its `message`, and the calls
//! that were in progress when it was made (`stack`).
//!
//! Every error the engine itself raises is made here too, so that a
//! `catch` gets a real error object: `e instanceof TypeError` holds for a
//! TypeError the engine threw.

use std::rc::Rc;

use crate::interp::{Interp, Obj, Value};
use crate::intrinsics::{arg, js_method, native_fn, Intrinsics};
use crate::object::{is_object, Attrs, ErrKind, Key};

/// The error kinds, in the order of `Intrinsics::error_protos`.
const KINDS: [ErrKind; 8] = [
    ErrKind::Error,
    ErrKind::Type,
    ErrKind::Range,
    ErrKind::Syntax,
    ErrKind::Reference,
    ErrKind::Eval,
    ErrKind::Uri,
    ErrKind::Aggregate,
];

/// `Error.stack` of an error made now: the functions in progress, innermost first.
fn stack_text(it: &Interp, head: &str) -> String {
    let mut out = String::from(head);
    for frame in it.frames.iter().rev() {
        let name = frame
            .def
            .name
            .clone()
            .or_else(|| frame.name.clone())
            .unwrap_or_else(|| "<anonymous>".to_string());
        out.push_str("\n    at ");
        out.push_str(&name);
    }
    out
}

/// An error object of the kind, with the prototype `proto`.
fn error_with(it: &Interp, kind: ErrKind, message: Option<String>, proto: Value) -> Value {
    let head = match &message {
        Some(m) if m.is_empty() => kind.name().to_string(),
        Some(m) => format!("{}: {m}", kind.name()),
        None => kind.name().to_string(),
    };
    let err = Obj::new_object(Some(proto));
    {
        let mut e = err.borrow_mut();
        if let Some(m) = message {
            e.define_data("message", Value::Str(m), Attrs::HIDDEN);
        }
        e.define_data("stack", Value::Str(stack_text(it, &head)), Attrs::HIDDEN);
    }
    Value::Object(err)
}

/// The error object for an error in flight (`Interp::error`). It runs no
/// script, so it cannot fail.
pub(crate) fn make_error(
    it: &Interp,
    kind: ErrKind,
    message: Option<String>,
) -> Result<Value, String> {
    let proto = Value::Object(it.intr.error_protos[kind.index()].clone());
    Ok(error_with(it, kind, message, proto))
}

/// What `Error(message)` and `new Error(message)` do, for every kind. The
/// prototype comes from `new.target` when there is one.
fn construct_error(it: &mut Interp, kind: ErrKind, args: Vec<Value>) -> Result<Value, String> {
    let (message, errors) = if kind == ErrKind::Aggregate {
        let list = it.to_object(&arg(&args, 0))?;
        let message = match args.get(1) {
            None | Some(Value::Undefined) => None,
            Some(m) => Some(it.to_string(m)?),
        };
        (message, Some(list))
    } else {
        let message = match args.first() {
            None | Some(Value::Undefined) => None,
            Some(m) => Some(it.to_string(m)?),
        };
        (message, None)
    };
    let mut proto = Value::Object(it.intr.error_protos[kind.index()].clone());
    let constructing = it.constructing.clone();
    if let Some(target) = constructing {
        let p = it.get_key(&target, Key::Str("prototype"))?;
        if is_object(&p) {
            proto = p;
        }
    }
    let err = error_with(it, kind, message, proto);
    if let Some(list) = errors {
        crate::object::with_named_mut(&err, |e| {
            e.define_data("errors", list, Attrs::HIDDEN);
        });
    }
    Ok(err)
}

pub(crate) fn install(intr: &mut Intrinsics) {
    for kind in KINDS {
        let proto = intr.error_protos[kind.index()].clone();
        let target = Value::Object(proto.clone());
        if kind == ErrKind::Error {
            // the methods every error kind has, and the two fields the others add to
            js_method!(intr, &target, "toString", 0, |it, this, _args| {
                let is_string = |v: &Value| matches!(v, Value::Str(_));
                let name = it.get_member(&this, "name")?;
                let name = if is_string(&name) {
                    it.to_string(&name)?
                } else {
                    "Error".to_string()
                };
                let message = it.get_member(&this, "message")?;
                let message = if is_string(&message) {
                    it.to_string(&message)?
                } else {
                    String::new()
                };
                Ok(Value::Str(match (name.is_empty(), message.is_empty()) {
                    (true, true) => String::new(),
                    (false, true) => name,
                    (true, false) => message,
                    (false, false) => format!("{name}: {message}"),
                }))
            });
            proto
                .borrow_mut()
                .define_data("name", Value::Str("Error".into()), Attrs::HIDDEN);
            proto
                .borrow_mut()
                .define_data("message", Value::Str(String::new()), Attrs::HIDDEN);
        } else {
            proto
                .borrow_mut()
                .define_data("name", Value::Str(kind.name().into()), Attrs::HIDDEN);
        }
        // callable without `new`, like every error constructor
        let ctor = native_fn(
            intr,
            kind.name(),
            if kind == ErrKind::Aggregate { 2 } else { 1 },
            true,
            Rc::new(move |it, args| construct_error(it, kind, args)),
        );
        proto
            .borrow_mut()
            .define_data("constructor", ctor.clone(), Attrs::HIDDEN);
        if let Value::Function(f) = &ctor {
            f.borrow_mut().obj.define_data(
                "prototype",
                Value::Object(proto.clone()),
                Attrs::LOCKED,
            );
        }
        intr.global(kind.name(), ctor);
    }
}
