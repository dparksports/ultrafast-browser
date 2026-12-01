//! Property lookup: what `obj[key]` finds along a prototype chain, how a
//! write lands, and what defines, deletes, lists and describes a property.
//! The storage itself, and the attributes, are in `object`.
//!
//! Arrays and functions keep their named properties in an ordinary `Obj`
//! (`Arr::obj`, `FuncObj::obj`), so one set of rules serves everything: an
//! array's elements and `length`, a function's `name`, `length` and
//! `prototype`, and a String object's characters are layered on top as
//! "virtual" own properties, which `own_slot` reports like stored ones.

use std::collections::HashSet;
use std::rc::{Rc, Weak};

use crate::interp::{strict_eq, Array, FuncInner, Function, Interp, Obj, Value, MAX_ARRAY_GAP};
use crate::object::{
    array_index, char_at, find_own, is_callable, is_object, same_value, with_named, with_named_mut,
    Accessor, Attrs, Desc, Internal, Key, PKey, Slot, WK_HAS_INSTANCE,
};

/// How far a prototype chain is walked: see `object::MAX_CHAIN`.
use crate::object::MAX_CHAIN;

/// Most elements an array keeps densely stored. A sparse array (one made
/// with a huge length, or `push`ed past this) is refused rather than
/// allocated: `new Array(1e9).push(x)` must not ask for 24 GB.
pub(crate) const MAX_DENSE: usize = 4_000_000;

/// What a string longer than the engine's limit is refused with.
pub(crate) const INVALID_LENGTH: &str = crate::interp::INVALID_STRING_LENGTH;

/// Whether `new v` can be written.
pub(crate) fn is_constructor(v: &Value) -> bool {
    match v {
        Value::Function(f) => f.borrow().ctor,
        Value::Native(_) | Value::Class(_) => true,
        _ => false,
    }
}

/// Whether two values are the same object.
pub(crate) fn same_object(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => x.ptr_eq(y),
        (Value::Array(x), Value::Array(y)) => x.ptr_eq(y),
        (Value::Function(x), Value::Function(y)) => x.ptr_eq(y),
        (Value::Native(x), Value::Native(y)) => Rc::ptr_eq(x, y),
        (Value::Symbol(x), Value::Symbol(y)) => Rc::ptr_eq(x, y),
        (Value::Class(x), Value::Class(y)) => x.ptr_eq(y),
        (Value::DomNode(x), Value::DomNode(y)) => x.borrow().id == y.borrow().id,
        _ => false,
    }
}

/// The length attributes an array is born with.
const LENGTH_ATTRS: Attrs = Attrs {
    writable: true,
    enumerable: false,
    configurable: false,
};

/// A character of a string: read only, but copied by a spread like any
/// other enumerable property.
const CHAR_ATTRS: Attrs = Attrs {
    writable: false,
    enumerable: true,
    configurable: false,
};

/// `false` where a non-throwing variant would give up, a TypeError otherwise.
fn refuse(it: &mut Interp, throw: bool, msg: String) -> Result<bool, String> {
    if throw {
        Err(it.type_error(msg))
    } else {
        Ok(false)
    }
}

/// The same, for a deletion.
fn refuse_delete(it: &mut Interp, key: &Key<'_>, strict: bool) -> Result<bool, String> {
    if strict {
        Err(it.type_error(format!("Cannot delete property {} of object", key.show())))
    } else {
        Ok(false)
    }
}

impl Interp {
    // ------------------------------------------------------------ reading

    /// The own property `key` of `v`: a slot, when there is one.
    pub(crate) fn own_slot(&mut self, v: &Value, key: Key<'_>) -> Result<Option<Slot>, String> {
        match v {
            Value::Object(o) => {
                let o = o.borrow();
                if let Some(slot) = find_own(&o, key) {
                    return Ok(Some(slot));
                }
                // the prototype object of a function: its `constructor` is
                // the function, which it refers to only weakly
                if key.is("constructor") {
                    if let Some(f) = o.owner.as_ref().and_then(Weak::upgrade) {
                        return Ok(Some(Slot::Data(Value::Function(f.into()), Attrs::HIDDEN)));
                    }
                }
                match (key, o.internal()) {
                    (Key::Str(k), Some(Internal::Str(s))) => {
                        // a String object: its characters and its length
                        if let Some(i) = array_index(k) {
                            return Ok(char_at(s, i as usize)
                                .map(|c| Slot::Data(Value::Str(c.to_string()), CHAR_ATTRS)));
                        }
                        if k == "length" {
                            return Ok(Some(Slot::Data(
                                Value::Num(s.chars().count() as f64),
                                Attrs::LOCKED,
                            )));
                        }
                    }
                    (Key::Str(k), Some(Internal::Global)) => {
                        // the global object's properties are the global variables
                        if let Some(val) = self.global.lookup(k) {
                            return Ok(Some(Slot::Data(val, Attrs::DATA)));
                        }
                    }
                    _ => {}
                }
                Ok(None)
            }
            Value::RegExp(re) => Ok(find_own(&re.borrow().obj, key)),
            Value::Array(a) => {
                let a = a.borrow();
                if let Key::Str(k) = key {
                    if let Some(i) = array_index(k) {
                        let i = i as usize;
                        return Ok(a
                            .has(i)
                            .then(|| Slot::Data(a.get(i).clone(), a.obj.attrs(k))));
                    }
                    if k == "length" {
                        let mut attrs = LENGTH_ATTRS;
                        if let Some(stored) = a.obj.extra.as_ref().and_then(|x| x.attrs.get(k)) {
                            attrs = *stored;
                        }
                        return Ok(Some(Slot::Data(Value::Num(a.len as f64), attrs)));
                    }
                }
                Ok(find_own(&a.obj, key))
            }
            Value::Function(f) => self.function_slot(f, key),
            Value::Native(n) => Ok(match key {
                Key::Str("name") => Some(Slot::Data(Value::Str(n.name.clone()), Attrs::READONLY)),
                Key::Str("length") => Some(Slot::Data(Value::Num(0.0), Attrs::READONLY)),
                _ => None,
            }),
            Value::Str(s) => {
                if let Key::Str(k) = key {
                    if let Some(i) = array_index(k) {
                        return Ok(char_at(s, i as usize)
                            .map(|c| Slot::Data(Value::Str(c.to_string()), CHAR_ATTRS)));
                    }
                    if k == "length" {
                        return Ok(Some(Slot::Data(
                            Value::Num(s.chars().count() as f64),
                            Attrs::LOCKED,
                        )));
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// The own property `key` of the function object `f`: its stored
    /// properties, then `name`, `length` and `prototype`.
    fn function_slot(&mut self, f: &Function, key: Key<'_>) -> Result<Option<Slot>, String> {
        {
            let f = f.borrow();
            if let Some(slot) = find_own(&f.obj, key) {
                return Ok(Some(slot));
            }
            if key.is("name") {
                return Ok(Some(Slot::Data(Value::Str(f.name()), Attrs::READONLY)));
            }
            if key.is("length") {
                return Ok(Some(Slot::Data(
                    Value::Num(f.length() as f64),
                    Attrs::READONLY,
                )));
            }
            if !key.is("prototype") || !f.ctor {
                return Ok(None);
            }
            if let FuncInner::Bound { target, .. } = &f.inner {
                // a bound function has the prototype of its target
                return self.own_slot(target, key);
            }
            // a plain function's prototype is created when first read
        }
        Ok(Some(Slot::Data(
            self.materialize_prototype(f)?,
            Attrs::PROTOTYPE,
        )))
    }

    /// `f.prototype` of a plain function, created when first read. Its
    /// `constructor` is read back through `Obj::owner`.
    pub(crate) fn materialize_prototype(&mut self, f: &Function) -> Result<Value, String> {
        if let Some(p) = f.borrow().obj.props.get("prototype") {
            return Ok(p.clone());
        }
        let proto = Obj::new_object(Some(Value::Object(self.intr.object_proto.clone())));
        proto.borrow_mut().owner = Some(Rc::downgrade(f));
        let v = Value::Object(proto);
        f.borrow_mut()
            .obj
            .define_data("prototype", v.clone(), Attrs::PROTOTYPE);
        Ok(v)
    }

    /// `v.[[Prototype]]`. An array that was given no prototype of its own
    /// has `Array.prototype`.
    pub(crate) fn proto_of(&self, v: &Value) -> Option<Value> {
        match v {
            Value::Object(o) => o.borrow().proto.clone(),
            Value::Array(a) => Some(
                a.borrow()
                    .obj
                    .proto
                    .clone()
                    .unwrap_or_else(|| Value::Object(self.intr.array_proto.clone())),
            ),
            Value::Function(f) => f.borrow().obj.proto.clone(),
            Value::Native(_) | Value::Class(_) => {
                Some(Value::Function(self.intr.function_proto.clone()))
            }
            Value::Str(_) => Some(Value::Object(self.intr.string_proto.clone())),
            Value::Num(_) => Some(Value::Object(self.intr.number_proto.clone())),
            Value::Bool(_) => Some(Value::Object(self.intr.boolean_proto.clone())),
            Value::Symbol(_) => Some(Value::Object(self.intr.symbol_proto.clone())),
            Value::RegExp(_) => Some(Value::Object(self.intr.regexp_proto.clone())),
            _ => None,
        }
    }

    /// `obj[key]` for a string key.
    pub fn get_member(&mut self, obj: &Value, key: &str) -> Result<Value, String> {
        self.get_key(obj, Key::Str(key))
    }

    /// `obj[key]`.
    pub(crate) fn get_key(&mut self, obj: &Value, key: Key<'_>) -> Result<Value, String> {
        match obj {
            Value::Undefined | Value::Null => {
                let name = if matches!(obj, Value::Undefined) {
                    "undefined"
                } else {
                    "null"
                };
                Err(self.type_error(format!(
                    "Cannot read properties of {name} (reading {})",
                    key.show()
                )))
            }
            Value::DomNode(_) | Value::StyleProxy(_) => {
                let hook = Rc::clone(&self.dom_member);
                let name = match key {
                    Key::Str(s) => s.to_string(),
                    Key::Sym(s) => s.to_symbol_string(),
                };
                hook(self, obj, &name)
            }
            _ => self.get_from(obj, key, obj),
        }
    }

    /// The property `key` of `start` or of one of its prototypes, as
    /// `receiver` sees it: `super.x` starts above the home object, and
    /// `Reflect.get` names its own receiver.
    pub(crate) fn get_from(
        &mut self,
        start: &Value,
        key: Key<'_>,
        receiver: &Value,
    ) -> Result<Value, String> {
        let mut cur = start.clone();
        for _ in 0..MAX_CHAIN {
            match self.own_slot(&cur, key)? {
                Some(Slot::Data(v, _)) => return Ok(v),
                Some(Slot::Accessor(acc, _)) => return self.call_getter(acc.get, receiver),
                None => {}
            }
            match self.proto_of(&cur) {
                Some(p) => cur = p,
                None => return Ok(Value::Undefined),
            }
        }
        Err(self.type_error("Maximum prototype chain length exceeded"))
    }

    /// Run a getter, with `receiver` as `this`. An absent getter gives undefined.
    pub(crate) fn call_getter(
        &mut self,
        get: Option<Value>,
        receiver: &Value,
    ) -> Result<Value, String> {
        match get {
            Some(g) => self.call_value(&g, Vec::new(), Some(receiver.clone())),
            None => Ok(Value::Undefined),
        }
    }

    /// `key in obj`.
    pub(crate) fn has_key(&mut self, obj: &Value, key: Key<'_>) -> Result<bool, String> {
        if !is_object(obj) {
            let d = self.describe(obj);
            return Err(self.type_error(format!(
                "Cannot use 'in' operator to search for {} in {d}",
                key.show()
            )));
        }
        if matches!(obj, Value::DomNode(_) | Value::StyleProxy(_)) {
            return Ok(false);
        }
        let mut cur = obj.clone();
        for _ in 0..MAX_CHAIN {
            if self.own_slot(&cur, key)?.is_some() {
                return Ok(true);
            }
            match self.proto_of(&cur) {
                Some(p) => cur = p,
                None => return Ok(false),
            }
        }
        Err(self.type_error("Maximum prototype chain length exceeded"))
    }

    /// `Object.prototype.hasOwnProperty`: whether `key` is an own property.
    pub(crate) fn has_own(&mut self, obj: &Value, key: Key<'_>) -> Result<bool, String> {
        Ok(self.own_slot(obj, key)?.is_some())
    }

    // ------------------------------------------------------------ writing

    /// `obj[key] = value` for a string key.
    pub fn set_member(&mut self, obj: &Value, key: &str, value: Value) -> Result<(), String> {
        self.set_key(obj, Key::Str(key), value)
    }

    /// `obj[key] = v`.
    pub(crate) fn set_key(&mut self, obj: &Value, key: Key<'_>, v: Value) -> Result<(), String> {
        self.set_on(obj, key, v, obj)
    }

    /// `target[key] = v` with the write landing on `receiver` (`Reflect.set`).
    /// An accessor is taken from `target` or a prototype of it, and a new
    /// property is the receiver's.
    pub(crate) fn set_on(
        &mut self,
        target: &Value,
        key: Key<'_>,
        v: Value,
        receiver: &Value,
    ) -> Result<(), String> {
        let strict = self.strict;
        match target {
            Value::Undefined | Value::Null => {
                let name = if matches!(target, Value::Undefined) {
                    "undefined"
                } else {
                    "null"
                };
                return Err(self.type_error(format!(
                    "Cannot set properties of {name} (setting {})",
                    key.show()
                )));
            }
            Value::DomNode(_) | Value::StyleProxy(_) => {
                let hook = Rc::clone(&self.dom_set_member);
                let name = match key {
                    Key::Str(s) => s.to_string(),
                    Key::Sym(s) => s.to_symbol_string(),
                };
                return hook(self, target, &name, v);
            }
            Value::Object(_)
            | Value::Array(_)
            | Value::Function(_)
            | Value::Native(_)
            | Value::RegExp(_)
            | Value::Class(_) => {}
            // a primitive: silently ignored, as sloppy mode does
            other => {
                return if strict {
                    let kind = other.type_name();
                    let d = self.describe(other);
                    Err(self.type_error(format!(
                        "Cannot create property {} on {kind} {d}",
                        key.show()
                    )))
                } else {
                    Ok(())
                };
            }
        }
        let mut cur = target.clone();
        for _ in 0..MAX_CHAIN {
            match self.own_slot(&cur, key)? {
                Some(Slot::Data(_, attrs)) => {
                    if !attrs.writable {
                        return if strict {
                            let msg = format!(
                                "Cannot assign to read only property {} of object",
                                key.show()
                            );
                            Err(self.type_error(msg))
                        } else {
                            Ok(())
                        };
                    }
                    if same_object(&cur, receiver) {
                        return self.write_own(&cur, key, v);
                    }
                    return self.create_own(receiver, key, v, strict);
                }
                Some(Slot::Accessor(acc, _)) => {
                    match acc.set {
                        Some(s) => {
                            self.call_value(&s, vec![v], Some(receiver.clone()))?;
                        }
                        None => {
                            if strict {
                                let msg = format!(
                                    "Cannot set property {} of object which has only a getter",
                                    key.show()
                                );
                                return Err(self.type_error(msg));
                            }
                        }
                    }
                    return Ok(());
                }
                None => {}
            }
            match self.proto_of(&cur) {
                Some(p) => cur = p,
                None => break,
            }
        }
        self.create_own(receiver, key, v, strict)
    }

    /// Overwrite an existing own data property, keeping its attributes.
    fn write_own(&mut self, obj: &Value, key: Key<'_>, v: Value) -> Result<(), String> {
        match obj {
            Value::Array(a) => {
                if let Key::Str(k) = key {
                    if let Some(i) = array_index(k) {
                        a.borrow_mut().set(i as usize, v);
                        return Ok(());
                    }
                    if k == "length" {
                        return self.arr_set_length(a, v);
                    }
                }
            }
            Value::Object(o) => {
                let global = matches!(o.borrow().internal(), Some(Internal::Global));
                if global {
                    if let Key::Str(k) = key {
                        self.global.declare(k, v);
                        return Ok(());
                    }
                }
            }
            _ => {}
        }
        match key {
            Key::Str(k) => {
                with_named_mut(obj, |o| o.props.insert(k.to_string(), v));
            }
            Key::Sym(s) => {
                with_named_mut(obj, |o| {
                    let a = o.find_sym(s).map_or(Attrs::DATA, |x| x.attrs());
                    o.define_sym(s, Slot::Data(v, a));
                });
            }
        }
        Ok(())
    }

    /// Add an own data property to `obj`, unless it is not extensible.
    pub(crate) fn create_own(
        &mut self,
        obj: &Value,
        key: Key<'_>,
        v: Value,
        strict: bool,
    ) -> Result<(), String> {
        match obj {
            Value::Array(a) => {
                if let Key::Str(k) = key {
                    if let Some(i) = array_index(k) {
                        return self.arr_set(a, i as usize, v, strict);
                    }
                    if k == "length" {
                        return self.arr_set_length(a, v);
                    }
                }
            }
            Value::Object(o) if matches!(o.borrow().internal(), Some(Internal::Global)) => {
                if let Key::Str(k) = key {
                    self.global.declare(k, v);
                    return Ok(());
                }
            }
            _ => {}
        }
        let extensible = with_named(obj, Obj::is_extensible).unwrap_or(false);
        if !extensible {
            return if strict {
                let msg = format!(
                    "Cannot add property {}, object is not extensible",
                    key.show()
                );
                Err(self.type_error(msg))
            } else {
                Ok(())
            };
        }
        match key {
            Key::Str(k) => {
                with_named_mut(obj, |o| o.define_data(k, v, Attrs::DATA));
            }
            Key::Sym(s) => {
                with_named_mut(obj, |o| o.define_sym(s, Slot::Data(v, Attrs::DATA)));
            }
        }
        Ok(())
    }

    /// `a[i] = v` past the dense part: the array grows by at most
    /// `MAX_ARRAY_GAP` elements, the gap being holes.
    fn arr_set(&mut self, a: &Array, i: usize, v: Value, strict: bool) -> Result<(), String> {
        if !self.arr_grow(a, i, strict)? {
            return Ok(());
        }
        a.borrow_mut().set(i, v);
        Ok(())
    }

    /// Make room for element `i`: false when the array is not extensible
    /// and the write is silently ignored.
    fn arr_grow(&mut self, a: &Array, i: usize, strict: bool) -> Result<bool, String> {
        let (dense, extensible, len) = {
            let arr = a.borrow();
            (arr.items.len(), arr.obj.is_extensible(), arr.len)
        };
        if i < dense {
            return Ok(true);
        }
        if !extensible {
            return if strict {
                let msg = format!("Cannot add property {i}, object is not extensible");
                Err(self.type_error(msg))
            } else {
                Ok(false)
            };
        }
        if (i + 1).saturating_sub(len) > MAX_ARRAY_GAP || i >= MAX_DENSE {
            return Err(self.range_error("array index too far past the end"));
        }
        a.borrow_mut().grow_to(i + 1);
        Ok(true)
    }

    /// `a.length = v`: an invalid length is a RangeError; a shorter one
    /// drops the elements past it, a longer one leaves holes.
    fn arr_set_length(&mut self, a: &Array, v: Value) -> Result<(), String> {
        let n = self.to_number(&v)?;
        let len = crate::object::to_uint32(n);
        if !crate::object::same_value(&Value::Num(n), &Value::Num(f64::from(len))) {
            return Err(self.range_error("Invalid array length"));
        }
        a.borrow_mut().truncate(len as usize);
        Ok(())
    }

    /// Write the element `i` of an array-like `obj`, however it is stored.
    pub(crate) fn set_element(&mut self, obj: &Value, i: usize, v: Value) -> Result<(), String> {
        if let Value::Array(a) = obj {
            return self.arr_set(a, i, v, true);
        }
        self.set_key(obj, Key::Str(&i.to_string()), v)
    }

    /// Read the element `i` of an array-like `obj`.
    pub(crate) fn get_element(&mut self, obj: &Value, i: usize) -> Result<Value, String> {
        match obj {
            Value::Array(a) => Ok(a.borrow().get(i).clone()),
            other => self.get_key(other, Key::Str(&i.to_string())),
        }
    }

    /// `delete obj[key]`.
    pub(crate) fn delete_key(&mut self, obj: &Value, key: Key<'_>) -> Result<bool, String> {
        let strict = self.strict;
        match obj {
            Value::Undefined | Value::Null => {
                let name = if matches!(obj, Value::Undefined) {
                    "undefined"
                } else {
                    "null"
                };
                return Err(self.type_error(format!("Cannot convert {name} to object")));
            }
            Value::DomNode(_) | Value::StyleProxy(_) => return Ok(true),
            Value::Array(a) if matches!(key, Key::Str(_)) => {
                let Key::Str(k) = key else {
                    unreachable!("a string key")
                };
                if let Some(i) = array_index(k) {
                    let mut arr = a.borrow_mut();
                    if !arr.has(i as usize) {
                        return Ok(true);
                    }
                    if !arr.obj.attrs(k).configurable {
                        return refuse_delete(self, &key, strict);
                    }
                    arr.remove_element(i as usize);
                    return Ok(true);
                }
                if k == "length" {
                    return refuse_delete(self, &key, strict);
                }
            }
            Value::Function(f) => {
                let stored = with_named(obj, |o| find_own(o, key)).flatten();
                if stored.is_none() {
                    // `name`, `length` and a function's `prototype` are its for good
                    let fixed = key.is("name")
                        || key.is("length")
                        || (key.is("prototype") && f.borrow().ctor);
                    return if fixed {
                        refuse_delete(self, &key, strict)
                    } else {
                        Ok(true)
                    };
                }
            }
            Value::Native(_) | Value::Class(_) => {
                return if key.is("name") || key.is("length") {
                    refuse_delete(self, &key, strict)
                } else {
                    Ok(true)
                };
            }
            Value::Str(_) => {
                let fixed =
                    key.is("length") || matches!(key, Key::Str(k) if array_index(k).is_some());
                return if fixed {
                    refuse_delete(self, &key, strict)
                } else {
                    Ok(true)
                };
            }
            _ => {}
        }
        let Some(cur) = self.own_slot(obj, key)? else {
            return Ok(true);
        };
        if !cur.attrs().configurable {
            return refuse_delete(self, &key, strict);
        }
        match key {
            Key::Str(k) => {
                with_named_mut(obj, |o| {
                    o.remove_any(k);
                    if k == "constructor" {
                        o.owner = None;
                    }
                });
            }
            Key::Sym(s) => {
                with_named_mut(obj, |o| o.remove_sym(s));
            }
        }
        Ok(true)
    }

    // ------------------------------------------------------------ defining

    /// `Object.defineProperty(obj, key, desc)`, or `CreateDataProperty`
    /// when `throw` is false: then a definition that cannot be made gives
    /// `Ok(false)` instead of an error.
    pub(crate) fn define_prop(
        &mut self,
        obj: &Value,
        key: Key<'_>,
        desc: &Desc,
        throw: bool,
    ) -> Result<bool, String> {
        if matches!(
            obj,
            Value::Object(_) | Value::Array(_) | Value::Function(_) | Value::RegExp(_)
        ) {
            // an array's elements and `length` are stored apart from its
            // named properties
            if let Value::Array(a) = obj {
                if let Key::Str(k) = key {
                    if let Some(i) = array_index(k) {
                        return self.define_element(a, i as usize, k, desc, throw);
                    }
                    if k == "length" {
                        return self.define_length(a, k, desc, throw);
                    }
                }
            }
            let cur = self.own_slot(obj, key)?;
            if cur.is_none() {
                let global = matches!(obj, Value::Object(o) if matches!(o.borrow().internal(), Some(Internal::Global)));
                let extensible = global || with_named(obj, Obj::is_extensible).unwrap_or(false);
                if !extensible {
                    return refuse(
                        self,
                        throw,
                        format!(
                            "Cannot define property {}, object is not extensible",
                            key.show()
                        ),
                    );
                }
            }
            let Some(new) = self.apply_desc(cur, desc)? else {
                return refuse(
                    self,
                    throw,
                    format!("Cannot redefine property: {}", key.show()),
                );
            };
            self.store_slot(obj, key, new);
            return Ok(true);
        }
        refuse(
            self,
            throw,
            "Object.defineProperty called on non-object".to_string(),
        )
    }

    /// DefineProperty on an array element.
    fn define_element(
        &mut self,
        a: &Array,
        i: usize,
        k: &str,
        desc: &Desc,
        throw: bool,
    ) -> Result<bool, String> {
        let cur = self.own_slot(&Value::Array(a.clone()), Key::Str(k))?;
        if cur.is_none() {
            let extensible = a.borrow().obj.is_extensible();
            if !extensible {
                let msg = format!("Cannot define property {k}, object is not extensible");
                return refuse(self, throw, msg);
            }
        }
        let Some(new) = self.apply_desc(cur, desc)? else {
            return refuse(self, throw, format!("Cannot redefine property: '{k}'"));
        };
        let Slot::Data(v, attrs) = new else {
            return refuse(self, throw, "Cannot redefine property".to_string());
        };
        if !self.arr_grow(a, i, true)? {
            return refuse(self, throw, "Cannot define property".to_string());
        }
        let mut arr = a.borrow_mut();
        arr.set(i, v);
        if attrs == Attrs::DATA {
            if let Some(x) = &mut arr.obj.extra {
                x.attrs.remove(k);
            }
        } else {
            arr.obj.extras_mut().attrs.insert(k.to_string(), attrs);
        }
        Ok(true)
    }

    /// DefineProperty on an array's `length`: the value sets it, and only
    /// the writable attribute may change.
    fn define_length(
        &mut self,
        a: &Array,
        k: &str,
        desc: &Desc,
        throw: bool,
    ) -> Result<bool, String> {
        let cur = self.own_slot(&Value::Array(a.clone()), Key::Str(k))?;
        let Some(new) = self.apply_desc(cur, desc)? else {
            return refuse(self, throw, "Cannot redefine property: length".to_string());
        };
        let Slot::Data(v, attrs) = new else {
            return refuse(self, throw, "Cannot redefine property: length".to_string());
        };
        self.arr_set_length(a, v)?;
        if attrs.writable {
            if let Some(x) = &mut a.borrow_mut().obj.extra {
                x.attrs.remove(k);
            }
        } else {
            a.borrow_mut()
                .obj
                .extras_mut()
                .attrs
                .insert(k.to_string(), LENGTH_ATTRS);
        }
        Ok(true)
    }

    /// `ValidateAndApplyPropertyDescriptor`: `desc` applied to the current
    /// property (`None` for none) is the property it becomes, or `None`
    /// when it may not.
    fn apply_desc(&self, cur: Option<Slot>, desc: &Desc) -> Result<Option<Slot>, String> {
        let Some(cur) = cur else {
            // a new property: what is not given is false (or undefined)
            return Ok(Some(if desc.is_accessor() {
                Slot::Accessor(
                    Accessor {
                        get: desc.get.clone(),
                        set: desc.set.clone(),
                    },
                    Attrs {
                        writable: false,
                        enumerable: desc.enumerable.unwrap_or(false),
                        configurable: desc.configurable.unwrap_or(false),
                    },
                )
            } else {
                Slot::Data(
                    desc.value.clone().unwrap_or(Value::Undefined),
                    Attrs {
                        writable: desc.writable.unwrap_or(false),
                        enumerable: desc.enumerable.unwrap_or(false),
                        configurable: desc.configurable.unwrap_or(false),
                    },
                )
            }));
        };
        if desc.is_empty() {
            return Ok(Some(cur));
        }
        let old = cur.attrs();
        if !old.configurable {
            if desc.configurable == Some(true)
                || desc.enumerable.is_some_and(|e| e != old.enumerable)
            {
                return Ok(None);
            }
            match &cur {
                Slot::Data(old_v, _) => {
                    // a data property may not become an accessor, nor be
                    // made writable again
                    if desc.is_accessor() || (desc.writable == Some(true) && !old.writable) {
                        return Ok(None);
                    }
                    // once read only, only the same value may be written back
                    if !old.writable {
                        if let Some(v) = &desc.value {
                            if !same_value(v, old_v) {
                                return Ok(None);
                            }
                        }
                    }
                }
                Slot::Accessor(acc, _) => {
                    // an accessor may not become data, nor change its functions
                    if desc.value.is_some() || desc.writable.is_some() {
                        return Ok(None);
                    }
                    let same = |given: &Option<Value>, have: &Option<Value>| match (given, have) {
                        (None, _) => true,
                        (Some(g), Some(h)) => strict_eq(g, h),
                        (Some(_), None) => false,
                    };
                    if !same(&desc.get, &acc.get) || !same(&desc.set, &acc.set) {
                        return Ok(None);
                    }
                }
            }
        }
        let attrs = Attrs {
            writable: desc.writable.unwrap_or(old.writable),
            enumerable: desc.enumerable.unwrap_or(old.enumerable),
            configurable: desc.configurable.unwrap_or(old.configurable),
        };
        Ok(Some(match (&cur, desc.is_accessor()) {
            (Slot::Data(v, _), false) => {
                Slot::Data(desc.value.clone().unwrap_or_else(|| v.clone()), attrs)
            }
            (Slot::Accessor(acc, _), true) => Slot::Accessor(
                Accessor {
                    get: desc.get.clone().or_else(|| acc.get.clone()),
                    set: desc.set.clone().or_else(|| acc.set.clone()),
                },
                attrs,
            ),
            (_, true) => Slot::Accessor(
                Accessor {
                    get: desc.get.clone(),
                    set: desc.set.clone(),
                },
                attrs,
            ),
            (Slot::Accessor(..), false) => {
                Slot::Data(desc.value.clone().unwrap_or(Value::Undefined), attrs)
            }
        }))
    }

    /// Store `slot` as the own property `key` of `obj`.
    fn store_slot(&mut self, obj: &Value, key: Key<'_>, slot: Slot) {
        match (key, slot) {
            (Key::Str(k), Slot::Data(v, a)) => {
                with_named_mut(obj, |o| {
                    o.define_data(k, v, a);
                    if k == "constructor" {
                        o.owner = None;
                    }
                });
            }
            (Key::Str(k), Slot::Accessor(acc, a)) => {
                with_named_mut(obj, |o| o.define_accessor(k, acc, a));
            }
            (Key::Sym(s), slot) => {
                with_named_mut(obj, |o| o.define_sym(s, slot));
            }
        }
    }

    /// The string keys `obj` owns, in the order a script lists them.
    pub(crate) fn own_strings(&mut self, obj: &Value) -> Vec<String> {
        match obj {
            Value::Object(o) => {
                let o = o.borrow();
                let mut strings = o.ordered_strings();
                if let Some(Internal::Str(s)) = o.internal() {
                    let n = s.chars().count();
                    let mut all: Vec<String> = (0..n).map(|i| i.to_string()).collect();
                    all.push("length".into());
                    all.extend(strings);
                    strings = all;
                }
                if o.owner.as_ref().and_then(Weak::upgrade).is_some()
                    && !strings.iter().any(|k| k == "constructor")
                {
                    strings.insert(0, "constructor".into());
                }
                strings
            }
            Value::Array(a) => {
                let mut strings: Vec<String> = {
                    let a = a.borrow();
                    (0..a.items.len())
                        .filter(|i| a.has(*i))
                        .map(|i| i.to_string())
                        .collect()
                };
                strings.push("length".into());
                strings.extend(a.borrow().obj.ordered_strings());
                strings
            }
            Value::Function(f) => {
                if f.borrow().ctor && matches!(f.borrow().inner, FuncInner::Code(_)) {
                    let _ = self.materialize_prototype(f);
                }
                let f = f.borrow();
                let mut strings: Vec<String> = vec!["length".into(), "name".into()];
                if f.ctor {
                    strings.push("prototype".into());
                }
                let stored: Vec<String> = f
                    .obj
                    .ordered_strings()
                    .into_iter()
                    .filter(|k| !strings.contains(k))
                    .collect();
                strings.extend(stored);
                strings
            }
            Value::Native(_) | Value::Class(_) => vec!["length".into(), "name".into()],
            Value::Str(s) => {
                let n = s.chars().count();
                (0..n)
                    .map(|i| i.to_string())
                    .chain(["length".to_string()])
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// `obj.[[OwnPropertyKeys]]`: the string keys, then the symbol keys.
    pub(crate) fn own_keys(&mut self, obj: &Value) -> Result<Vec<PKey>, String> {
        if matches!(obj, Value::Undefined | Value::Null) {
            let name = if matches!(obj, Value::Undefined) {
                "undefined"
            } else {
                "null"
            };
            return Err(self.type_error(format!("Cannot convert {name} to object")));
        }
        let mut keys: Vec<PKey> = self.own_strings(obj).into_iter().map(PKey::Str).collect();
        keys.extend(
            with_named(obj, |o| o.syms())
                .unwrap_or_default()
                .into_iter()
                .map(PKey::Sym),
        );
        Ok(keys)
    }

    /// `obj.[[GetOwnProperty]](key)`, as a descriptor.
    pub(crate) fn get_own_desc(
        &mut self,
        obj: &Value,
        key: Key<'_>,
    ) -> Result<Option<Desc>, String> {
        let Some(slot) = self.own_slot(obj, key)? else {
            return Ok(None);
        };
        Ok(Some(match slot {
            Slot::Data(v, a) => Desc::data(v, a),
            Slot::Accessor(acc, a) => Desc {
                get: acc.get,
                set: acc.set,
                enumerable: Some(a.enumerable),
                configurable: Some(a.configurable),
                ..Desc::default()
            },
        }))
    }

    /// The object form of a descriptor: only the fields it has.
    pub(crate) fn desc_to_object(&mut self, desc: &Desc) -> Result<Value, String> {
        let o = Obj::new_object(Some(Value::Object(self.intr.object_proto.clone())));
        let put = |k: &str, v: Value| o.borrow_mut().set(k, v);
        if let Some(v) = &desc.value {
            put("value", v.clone());
        }
        if let Some(v) = &desc.get {
            put("get", v.clone());
        }
        if let Some(v) = &desc.set {
            put("set", v.clone());
        }
        if let Some(v) = desc.writable {
            put("writable", Value::Bool(v));
        }
        if let Some(v) = desc.enumerable {
            put("enumerable", Value::Bool(v));
        }
        if let Some(v) = desc.configurable {
            put("configurable", Value::Bool(v));
        }
        Ok(Value::Object(o))
    }

    /// `ToPropertyDescriptor`.
    pub(crate) fn desc_from_object(&mut self, v: &Value) -> Result<Desc, String> {
        if !is_object(v) {
            let d = self.describe(v);
            return Err(self.type_error(format!("Property description must be an object: {d}")));
        }
        let mut desc = Desc::default();
        for (name, field) in [
            ("enumerable", 0usize),
            ("configurable", 1),
            ("value", 2),
            ("writable", 3),
        ] {
            if self.has_own(v, Key::Str(name))? {
                let got = self.get_member(v, name)?;
                let boolean = match &got {
                    Value::Bool(b) => Some(*b),
                    _ => None,
                };
                match field {
                    2 => desc.value = Some(got),
                    _ => {
                        let Some(b) = boolean else {
                            return Err(self.type_error(format!(
                                "Invalid property descriptor. '{name}' must be a boolean"
                            )));
                        };
                        match field {
                            0 => desc.enumerable = Some(b),
                            1 => desc.configurable = Some(b),
                            _ => desc.writable = Some(b),
                        }
                    }
                }
            }
        }
        for name in ["get", "set"] {
            if self.has_own(v, Key::Str(name))? {
                let got = self.get_member(v, name)?;
                if !matches!(got, Value::Undefined) && !is_callable(&got) {
                    return Err(self.type_error(format!(
                        "Invalid property descriptor. '{name}' must be a function"
                    )));
                }
                if name == "get" {
                    desc.get = Some(got);
                } else {
                    desc.set = Some(got);
                }
            }
        }
        Ok(desc)
    }

    /// `Object.setPrototypeOf(obj, proto)`: the prototype must be an object
    /// or null, and may not lead back to `obj`.
    pub(crate) fn set_proto(&mut self, obj: &Value, proto: Option<Value>) -> Result<(), String> {
        if let Some(p) = &proto {
            if !is_object(p) {
                let d = self.describe(p);
                return Err(self.type_error(format!(
                    "Object prototype may only be an Object or null: {d}"
                )));
            }
            let mut cur = p.clone();
            for _ in 0..MAX_CHAIN {
                if same_object(&cur, obj) {
                    return Err(self.type_error("Cyclic __proto__ value"));
                }
                match self.proto_of(&cur) {
                    Some(next) => cur = next,
                    None => break,
                }
            }
        }
        // on a primitive, the request is silently ignored
        with_named_mut(obj, |o| o.proto = proto.clone());
        Ok(())
    }

    /// `v instanceof target`.
    pub(crate) fn instance_of(&mut self, v: &Value, target: &Value) -> Result<bool, String> {
        if !is_callable(target) {
            return Err(self.type_error("Right-hand side of 'instanceof' is not callable"));
        }
        // a bound function answers for its target
        let unbound = match target {
            Value::Function(f) => match &f.borrow().inner {
                FuncInner::Bound { target, .. } => Some(target.clone()),
                _ => None,
            },
            _ => None,
        };
        if let Some(t) = unbound {
            return self.instance_of(v, &t);
        }
        // `Symbol.hasInstance`, when something replaced the ordinary one
        if let Some(m) = self.sym_method(target, WK_HAS_INSTANCE)? {
            if !same_object(&m, &self.intr.has_instance) {
                let r = self.call_value(&m, vec![v.clone()], Some(target.clone()))?;
                return Ok(r.truthy());
            }
        }
        self.ordinary_has_instance(v, target)
    }

    /// `OrdinaryHasInstance`: whether `target.prototype` is on `v`'s
    /// prototype chain.
    pub(crate) fn ordinary_has_instance(
        &mut self,
        v: &Value,
        target: &Value,
    ) -> Result<bool, String> {
        if !is_constructor(target) {
            return Err(self.type_error("Right-hand side of 'instanceof' is not callable"));
        }
        let proto = self.get_member(target, "prototype")?;
        if !matches!(
            proto,
            Value::Object(_) | Value::Array(_) | Value::Function(_) | Value::DomNode(_)
        ) {
            let d = self.describe(&proto);
            return Err(self.type_error(format!(
                "Function has non-object prototype '{d}' in instanceof check"
            )));
        }
        if !is_object(v) {
            return Ok(false);
        }
        let mut cur = self.proto_of(v);
        for _ in 0..MAX_CHAIN {
            match cur {
                Some(p) => {
                    if same_object(&p, &proto) {
                        return Ok(true);
                    }
                    cur = self.proto_of(&p);
                }
                None => return Ok(false),
            }
        }
        Err(self.type_error("Maximum prototype chain length exceeded"))
    }

    /// The keys `for-in` visits: the enumerable string keys of `v` and of
    /// each of its prototypes, each once. An own property hides the one a
    /// prototype has of the same name, whether or not it is enumerable.
    pub(crate) fn enum_keys(&mut self, v: &Value) -> Result<Vec<String>, String> {
        let (mut seen, mut out) = (HashSet::new(), Vec::new());
        if !is_object(v) || matches!(v, Value::DomNode(_) | Value::StyleProxy(_)) {
            return Ok(out);
        }
        let mut cur = v.clone();
        for _ in 0..MAX_CHAIN {
            for k in self.own_strings(&cur) {
                if !seen.insert(k.clone()) {
                    continue;
                }
                let enumerable = self
                    .own_slot(&cur, Key::Str(&k))?
                    .is_some_and(|s| s.attrs().enumerable);
                if enumerable {
                    out.push(k);
                }
            }
            match self.proto_of(&cur) {
                Some(p) => cur = p,
                None => break,
            }
        }
        Ok(out)
    }
}
