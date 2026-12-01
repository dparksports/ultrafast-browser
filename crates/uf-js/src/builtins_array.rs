//! `Array` and `Array.prototype`. The methods work on anything array-like
//! (an object with a `length`); an actual array is read and written
//! directly, without going through its properties.
//!
//! Where the specification has a callback, the callback runs through the
//! interpreter's ordinary call path, and each element is read when its
//! turn comes, so that what the callback does to the array is seen.

use std::cmp::Ordering;
use std::rc::Rc;

use crate::interp::{Array, Interp, Value};
use crate::intrinsics::{arg, js_fn, js_method, native_fn, new_iterator, sym_method, Intrinsics};
use crate::object::{
    is_callable, is_object, relative_index, same_value_zero, Attrs, Desc, IterKind, Key,
    WK_IS_CONCAT_SPREADABLE, WK_ITERATOR,
};
use crate::props::{is_constructor, same_object, MAX_DENSE};

/// The largest `length` an array can have.
const MAX_LENGTH: f64 = 4294967295.0;

/// How deep `join` follows nested arrays before it writes nothing: the
/// nesting limit of string conversion. Without one, an array that
/// contains itself never ran out of levels.
const MAX_JOIN_DEPTH: usize = 64;

// ---------------------------------------------------------------- helpers

/// `ToObject(this)`: what the array methods work on.
pub(crate) fn receiver(it: &mut Interp, this: &Value) -> Result<Value, String> {
    it.coercible(this)?;
    it.to_object(this)
}

/// `length` of an array-like.
pub(crate) fn get_len(it: &mut Interp, o: &Value) -> Result<f64, String> {
    if let Value::Array(a) = o {
        return Ok(a.borrow().len as f64);
    }
    let n = it.get_key(o, Key::Str("length"))?;
    it.to_length(&n)
}

/// Give an array-like a new `length`.
pub(crate) fn set_len(it: &mut Interp, o: &Value, n: f64) -> Result<(), String> {
    it.set_key(o, Key::Str("length"), Value::Num(n))
}

/// Element `i` of an array-like: `None` when there is none (a hole).
pub(crate) fn element(it: &mut Interp, o: &Value, i: usize) -> Result<Option<Value>, String> {
    match o {
        Value::Array(a) => Ok(a.borrow().has(i).then(|| a.borrow().get(i).clone())),
        _ => {
            if !it.has_key(o, Key::Str(&i.to_string()))? {
                return Ok(None);
            }
            Ok(Some(it.get_key(o, Key::Str(&i.to_string()))?))
        }
    }
}

/// Delete element `i` of an array-like.
pub(crate) fn remove(it: &mut Interp, o: &Value, i: usize) -> Result<bool, String> {
    if let Value::Array(a) = o {
        if a.borrow().obj.extra.is_none() {
            let mut arr = a.borrow_mut();
            if arr.has(i) {
                arr.remove_element(i);
            }
            return Ok(true);
        }
    }
    it.delete_key(o, Key::Str(&i.to_string()))
}

/// An array from parts, `None` being a hole.
pub(crate) fn array_of(parts: Vec<Option<Value>>) -> Value {
    let holes: Vec<usize> = parts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_none())
        .map(|(i, _)| i)
        .collect();
    let vals: Vec<Value> = parts
        .into_iter()
        .map(|p| p.unwrap_or(Value::Undefined))
        .collect();
    let a = Array::new(vals);
    if !holes.is_empty() {
        let mut arr = a.borrow_mut();
        for i in holes {
            arr.set_hole(i, true);
        }
    }
    Value::Array(a)
}

/// Call an array method's callback, which must be callable.
pub(crate) fn call_cb(
    it: &mut Interp,
    cb: &Value,
    this_arg: &Option<Value>,
    args: Vec<Value>,
) -> Result<Value, String> {
    if !is_callable(cb) {
        let d = it.describe(cb);
        return Err(it.type_error(format!("{d} is not a function")));
    }
    it.call_value(cb, args, this_arg.clone())
}

/// `thisArg`: the second argument, or `undefined`.
pub(crate) fn this_arg(args: &[Value]) -> Option<Value> {
    Some(arg(args, 1))
}

/// The string `join` writes for an element: an array that still uses the
/// built-in `join` is written here, anything else is what it says it is.
/// A nested array joins its own elements with commas, whatever separator
/// the array it is in was given.
fn element_text(it: &mut Interp, v: &Value, depth: usize) -> Result<String, String> {
    if let Value::Array(_) = v {
        let joined = it.get_key(v, Key::Str("join"))?;
        if same_object(&joined, &it.intr.array_join) {
            return join(it, v, ",", depth + 1);
        }
    }
    it.to_string(v)
}

/// `join` of an array-like. Nested arrays that still use the built-in
/// `join` are written in Rust, nested no deeper than `MAX_JOIN_DEPTH`:
/// deeper, or a cycle, writes nothing, as string conversion does.
fn join(it: &mut Interp, o: &Value, sep: &str, depth: usize) -> Result<String, String> {
    if depth >= MAX_JOIN_DEPTH {
        return Ok(String::new());
    }
    let len = get_len(it, o)?;
    let mut out = String::new();
    for i in 0..len as usize {
        if i > 0 {
            it.push_str(&mut out, sep)?;
        }
        // a hole, undefined and null all write nothing
        if let Some(v) = element(it, o, i)? {
            if !matches!(v, Value::Undefined | Value::Null) {
                let text = element_text(it, &v, depth)?;
                it.push_str(&mut out, &text)?;
            }
        }
    }
    Ok(out)
}

/// The `Array` constructor: no argument, one length, or the elements.
fn array_constructor(_it: &mut Interp, args: Vec<Value>) -> Result<Value, String> {
    match args.as_slice() {
        [] => Ok(Value::Array(Array::default())),
        [Value::Num(n)] if *n >= 0.0 && n.fract() == 0.0 && *n <= MAX_LENGTH => {
            // a length, and nothing else: nothing is stored until an
            // element is
            let a = Array::default();
            a.borrow_mut().len = *n as usize;
            Ok(Value::Array(a))
        }
        _ => Ok(Value::Array(Array::new(args))),
    }
}

// ---------------------------------------------------------------- install

pub(crate) fn install(intr: &mut Intrinsics) {
    constructor(intr);
    let target = Value::Object(intr.array_proto.clone());
    mutators(intr, &target);
    searches(intr, &target);
    iteration(intr, &target);
    iterators(intr, &target);
}

/// The object `Array.of` and `Array.from` collect into: made by `this`
/// when a script subclassed `Array`, else a plain array.
fn collect_into(it: &mut Interp, this: &Value, len: usize) -> Result<(Value, bool), String> {
    let subclassed = is_constructor(this) && !same_object(this, &it.intr.array_ctor);
    if subclassed {
        let a = this.clone();
        Ok((
            it.construct_with(this, vec![Value::Num(len as f64)], a)?,
            true,
        ))
    } else {
        Ok((Value::Array(Array::default()), false))
    }
}

/// Put the collected values on the result of `collect_into`.
fn collect_put(
    it: &mut Interp,
    a: &Value,
    defined: bool,
    values: Vec<Value>,
) -> Result<Value, String> {
    if !defined {
        return Ok(Value::Array(Array::new(values)));
    }
    for (i, v) in values.iter().enumerate() {
        let desc = Desc::data(v.clone(), Attrs::DATA);
        it.define_prop(a, Key::Str(&i.to_string()), &desc, true)?;
    }
    Ok(a.clone())
}

fn constructor(intr: &mut Intrinsics) {
    let ctor = native_fn(intr, "Array", 1, true, Rc::new(array_constructor));
    intr.array_ctor = ctor.clone();
    let proto = Value::Object(intr.array_proto.clone());
    crate::object::with_named_mut(&proto, |o| {
        o.define_data("constructor", ctor.clone(), Attrs::HIDDEN);
    });
    // `Array.prototype` cannot be replaced
    crate::object::with_named_mut(&ctor, |o| {
        o.define_data("prototype", proto.clone(), Attrs::LOCKED);
    });
    js_fn!(intr, &ctor, "isArray", 1, |_it, args| Ok(Value::Bool(
        matches!(arg(&args, 0), Value::Array(_))
    )));
    js_fn!(intr, &ctor, "of", 0, |it, args| {
        let this = it.take_this();
        let (a, defined) = collect_into(it, &this, args.len())?;
        collect_put(it, &a, defined, args)
    });
    js_fn!(intr, &ctor, "from", 1, |it, args| {
        let this = it.take_this();
        let items = arg(&args, 0);
        let mapfn = arg(&args, 1);
        let mapping = !matches!(mapfn, Value::Undefined);
        if mapping && !is_callable(&mapfn) {
            let d = it.describe(&mapfn);
            return Err(it.type_error(format!("{d} is not a function")));
        }
        let this_arg = arg(&args, 2);
        let mut values = Vec::new();
        let mut source = it.make_iter(&items)?;
        while let Some(v) = source.next(it)? {
            it.burn()?;
            let k = Value::Num(values.len() as f64);
            let v = if mapping {
                it.call_value(&mapfn, vec![v, k], Some(this_arg.clone()))?
            } else {
                v
            };
            values.push(v);
        }
        let (a, defined) = collect_into(it, &this, values.len())?;
        collect_put(it, &a, defined, values)
    });
    intr.global("Array", ctor);
}

// ---------------------------------------------------------------- mutators

fn mutators(intr: &mut Intrinsics, target: &Value) {
    js_method!(intr, target, "push", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let mut len = get_len(it, &o)?;
        for v in args {
            it.burn()?;
            it.set_element(&o, len as usize, v)?;
            len += 1.0;
        }
        Ok(Value::Num(len))
    });
    js_method!(intr, target, "pop", 0, |it, this, _args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        if len == 0.0 {
            set_len(it, &o, 0.0)?;
            return Ok(Value::Undefined);
        }
        let last = len as usize - 1;
        let v = element(it, &o, last)?.unwrap_or(Value::Undefined);
        remove(it, &o, last)?;
        set_len(it, &o, len - 1.0)?;
        Ok(v)
    });
    js_method!(intr, target, "shift", 0, |it, this, _args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        if len == 0.0 {
            set_len(it, &o, 0.0)?;
            return Ok(Value::Undefined);
        }
        let first = element(it, &o, 0)?.unwrap_or(Value::Undefined);
        for k in 1..len as usize {
            it.burn()?;
            match element(it, &o, k)? {
                Some(v) => it.set_element(&o, k - 1, v)?,
                None => {
                    remove(it, &o, k - 1)?;
                }
            }
        }
        remove(it, &o, len as usize - 1)?;
        set_len(it, &o, len - 1.0)?;
        Ok(first)
    });
    js_method!(intr, target, "unshift", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let count = args.len();
        if count > 0 {
            if len + count as f64 > MAX_LENGTH {
                return Err(it.type_error("Invalid array length"));
            }
            for k in (0..len as usize).rev() {
                it.burn()?;
                match element(it, &o, k)? {
                    Some(v) => it.set_element(&o, k + count, v)?,
                    None => {
                        remove(it, &o, k + count)?;
                    }
                }
            }
            for (j, v) in args.into_iter().enumerate() {
                it.set_element(&o, j, v)?;
            }
            set_len(it, &o, len + count as f64)?;
        }
        Ok(Value::Num(len + count as f64))
    });
    js_method!(intr, target, "slice", 2, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let start = it.rel_index(args.first(), len)?;
        let end = match args.get(1) {
            None | Some(Value::Undefined) => len as usize,
            Some(v) => relative_index(it.to_integer(v)?, len),
        };
        let out = slice_of(it, &o, start, end)?;
        Ok(out)
    });
    js_method!(intr, target, "splice", 2, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let start = it.rel_index(args.first(), len)?;
        let items = if args.len() > 2 {
            args[2..].to_vec()
        } else {
            Vec::new()
        };
        let remove_count = match args.get(1) {
            None => 0.0,
            Some(Value::Undefined) => len - start as f64,
            Some(v) => it.to_integer(v)?.clamp(0.0, len - start as f64),
        };
        let (removed, _) = splice_at(it, &o, start, remove_count as usize, &items)?;
        Ok(removed)
    });
    js_method!(intr, target, "concat", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let a = Value::Array(Array::default());
        let mut n = 0usize;
        let mut sources = vec![o];
        sources.extend(args);
        for next in sources {
            let spread = match &next {
                Value::Array(_) => true,
                v if is_object(v) => {
                    // `Symbol.isConcatSpreadable` says of an object
                    let flag = it.intr.wk(WK_IS_CONCAT_SPREADABLE);
                    matches!(it.get_key(&next, Key::Sym(&flag))?, Value::Bool(true))
                }
                _ => false,
            };
            if spread {
                let len = get_len(it, &next)?;
                for k in 0..len as usize {
                    it.burn()?;
                    if let Some(v) = element(it, &next, k)? {
                        it.set_element(&a, n, v)?;
                    }
                    n += 1;
                }
            } else {
                it.set_element(&a, n, next)?;
                n += 1;
            }
        }
        set_len(it, &a, n as f64)?;
        Ok(a)
    });
    js_method!(intr, target, "reverse", 0, |it, this, _args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let middle = (len / 2.0).floor() as usize;
        for lower in 0..middle {
            it.burn()?;
            let upper = len as usize - lower - 1;
            let upper_exists = element(it, &o, upper)?;
            let lower_exists = element(it, &o, lower)?;
            match (lower_exists, upper_exists) {
                (Some(l), Some(u)) => {
                    it.set_element(&o, lower, u)?;
                    it.set_element(&o, upper, l)?;
                }
                (Some(l), None) => {
                    it.set_element(&o, upper, l)?;
                    remove(it, &o, lower)?;
                }
                (None, Some(u)) => {
                    it.set_element(&o, lower, u)?;
                    remove(it, &o, upper)?;
                }
                (None, None) => {}
            }
        }
        Ok(o)
    });
    js_method!(intr, target, "fill", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let value = arg(&args, 0);
        let start = it.rel_index(args.get(1), len)?;
        let end = match args.get(2) {
            None | Some(Value::Undefined) => len as usize,
            Some(v) => relative_index(it.to_integer(v)?, len),
        };
        for k in start..end {
            it.burn()?;
            it.set_element(&o, k, value.clone())?;
        }
        Ok(o)
    });
}

/// `o[start..end]` as a new array, holes included, of the same length.
fn slice_of(it: &mut Interp, o: &Value, start: usize, end: usize) -> Result<Value, String> {
    let count = end.saturating_sub(start);
    let out = Array::default();
    {
        let mut dst = out.borrow_mut();
        dst.len = count;
        // only the elements there are read, and only up to the last one
        let mut present: Vec<(usize, Value)> = Vec::new();
        let dense = match o {
            Value::Array(a) => a.borrow().items.len(),
            _ => usize::MAX,
        };
        let upto = end.min(dense).min(start.saturating_add(MAX_DENSE));
        for k in start..upto {
            if let Some(v) = element(it, o, k)? {
                present.push((k - start, v));
            }
        }
        if let Some(&(last, _)) = present.last() {
            dst.items = vec![Value::Undefined; last + 1];
            for j in 0..=last {
                dst.set_hole(j, true);
            }
            for (j, v) in present {
                dst.set(j, v);
            }
        }
    }
    Ok(Value::Array(out))
}

/// `splice` at `start`: `count` elements go, `items` come in their place.
/// The removed elements are the first of what comes back.
fn splice_at(
    it: &mut Interp,
    o: &Value,
    start: usize,
    count: usize,
    items: &[Value],
) -> Result<(Value, usize), String> {
    let len = get_len(it, o)? as usize;
    let mut removed = Vec::new();
    for k in 0..count {
        removed.push(element(it, o, start + k)?);
    }
    // the tail moves by the difference
    let items_len = items.len();
    if items_len < count {
        for k in start + count..len {
            it.burn()?;
            match element(it, o, k)? {
                Some(v) => it.set_element(o, k - count + items_len, v)?,
                None => {
                    remove(it, o, k - count + items_len)?;
                }
            }
        }
        for k in (len - count + items_len..len).rev() {
            remove(it, o, k)?;
        }
    } else if items_len > count {
        for k in (start + count..len).rev() {
            it.burn()?;
            match element(it, o, k)? {
                Some(v) => it.set_element(o, k - count + items_len, v)?,
                None => {
                    remove(it, o, k - count + items_len)?;
                }
            }
        }
    }
    for (j, v) in items.iter().enumerate() {
        it.set_element(o, start + j, v.clone())?;
    }
    let new_len = len - count + items_len;
    set_len(it, o, new_len as f64)?;
    Ok((array_of(removed), new_len))
}

// ---------------------------------------------------------------- search

/// How many elements a method may look at: what an array stores, and for
/// anything else a bounded run.
fn scan_len(o: &Value, len: usize) -> usize {
    match o {
        Value::Array(a) => len.min(a.borrow().items.len()),
        _ => len.min(MAX_DENSE),
    }
}

/// Where a search starts: `fromIndex`, negative from the end.
fn from_index(it: &mut Interp, args: &[Value], i: usize, len: f64) -> Result<usize, String> {
    let n = match args.get(i) {
        None | Some(Value::Undefined) => 0.0,
        Some(v) => it.to_integer(v)?,
    };
    let k = if n < 0.0 { len + n } else { n };
    Ok(if k <= 0.0 {
        0
    } else if k > len {
        len as usize
    } else {
        k as usize
    })
}

fn searches(intr: &mut Intrinsics, target: &Value) {
    js_method!(intr, target, "indexOf", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let search = arg(&args, 0);
        let k = from_index(it, &args, 1, len)?;
        for i in k..scan_len(&o, len as usize) {
            it.burn()?;
            if let Some(v) = element(it, &o, i)? {
                if crate::interp::strict_eq(&v, &search) {
                    return Ok(Value::Num(i as f64));
                }
            }
        }
        Ok(Value::Num(-1.0))
    });
    js_method!(intr, target, "lastIndexOf", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        if len == 0.0 {
            return Ok(Value::Num(-1.0));
        }
        let search = arg(&args, 0);
        let n = match args.get(1) {
            None | Some(Value::Undefined) => len - 1.0,
            Some(v) => it.to_integer(v)?,
        };
        let k = if n >= 0.0 {
            n.min(len - 1.0) as isize
        } else {
            (len as isize).saturating_add(n as isize)
        };
        if k < 0 {
            return Ok(Value::Num(-1.0));
        }
        for i in (0..=k as usize).rev() {
            it.burn()?;
            if let Some(v) = element(it, &o, i)? {
                if crate::interp::strict_eq(&v, &search) {
                    return Ok(Value::Num(i as f64));
                }
            }
        }
        Ok(Value::Num(-1.0))
    });
    js_method!(intr, target, "includes", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let search = arg(&args, 0);
        let k = from_index(it, &args, 1, len)?;
        for i in k..scan_len(&o, len as usize) {
            it.burn()?;
            // a hole reads as undefined, which `includes` finds
            let v = element(it, &o, i)?.unwrap_or(Value::Undefined);
            if same_value_zero(&v, &search) {
                return Ok(Value::Bool(true));
            }
        }
        Ok(Value::Bool(false))
    });
    js_method!(intr, target, "at", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)?;
        let n = it.to_integer(&arg(&args, 0))?;
        let i = if n < 0.0 { len + n } else { n };
        if i < 0.0 || i >= len {
            return Ok(Value::Undefined);
        }
        Ok(element(it, &o, i as usize)?.unwrap_or(Value::Undefined))
    });
}

// ---------------------------------------------------------------- callbacks

/// An array of `len` whose stored elements are at the indices given.
fn array_from_pairs(len: usize, present: Vec<(usize, Value)>) -> Value {
    let a = Array::default();
    if let Some(&(last, _)) = present.last() {
        let mut arr = a.borrow_mut();
        arr.items = vec![Value::Undefined; last + 1];
        for j in 0..=last {
            arr.set_hole(j, true);
        }
        for (j, v) in present {
            arr.set(j, v);
        }
    }
    a.borrow_mut().len = len;
    Value::Array(a)
}

/// `reduce` and `reduceRight`: the elements folded into one value.
fn reduce_body(
    it: &mut Interp,
    this: Value,
    args: Vec<Value>,
    right: bool,
) -> Result<Value, String> {
    let o = receiver(it, &this)?;
    let len = get_len(it, &o)? as usize;
    let (cb, mut acc) = (arg(&args, 0), args.get(1).cloned());
    let range = 0..scan_len(&o, len);
    let indexes: Vec<usize> = if right {
        range.rev().collect()
    } else {
        range.collect()
    };
    for k in indexes {
        it.burn()?;
        let Some(v) = element(it, &o, k)? else {
            continue;
        };
        acc = Some(match acc {
            // with no initial value, the first element is it
            None => v,
            Some(a) => {
                let k = Value::Num(k as f64);
                call_cb(it, &cb, &None, vec![a, v, k, o.clone()])?
            }
        });
    }
    acc.ok_or_else(|| it.type_error("Reduce of empty array with no initial value"))
}

/// `find`, `findIndex` and their `...Last` forms: the first element the
/// predicate accepts, or its index.
fn find_body(
    it: &mut Interp,
    this: Value,
    args: Vec<Value>,
    last: bool,
    index: bool,
) -> Result<Value, String> {
    let o = receiver(it, &this)?;
    let len = get_len(it, &o)? as usize;
    let (cb, this_arg) = (arg(&args, 0), this_arg(&args));
    let range = 0..scan_len(&o, len);
    let indexes: Vec<usize> = if last {
        range.rev().collect()
    } else {
        range.collect()
    };
    for k in indexes {
        it.burn()?;
        // a hole is not skipped: the predicate sees `undefined` for it
        let v = element(it, &o, k)?.unwrap_or(Value::Undefined);
        let k = Value::Num(k as f64);
        if call_cb(it, &cb, &this_arg, vec![v.clone(), k.clone(), o.clone()])?.truthy() {
            return Ok(if index { k } else { v });
        }
    }
    Ok(if index {
        Value::Num(-1.0)
    } else {
        Value::Undefined
    })
}

/// `FlattenIntoArray`: the elements of `src`, one level for an array in it
/// while `depth` lasts, appended to `out`.
fn flatten_into(
    it: &mut Interp,
    src: &Value,
    depth: f64,
    out: &mut Vec<Value>,
) -> Result<(), String> {
    // a level of nesting is a level of recursion, whatever made it
    it.enter()?;
    let r = flatten_level(it, src, depth, out);
    it.depth -= 1;
    r
}

fn flatten_level(
    it: &mut Interp,
    src: &Value,
    depth: f64,
    out: &mut Vec<Value>,
) -> Result<(), String> {
    let len = get_len(it, src)? as usize;
    for k in 0..scan_len(src, len) {
        it.burn()?;
        if let Some(v) = element(it, src, k)? {
            if depth > 0.0 && matches!(v, Value::Array(_)) {
                flatten_into(it, &v, depth - 1.0, out)?;
            } else {
                out.push(v);
            }
        }
    }
    Ok(())
}

/// A stable merge sort with a comparison that may fail.
fn merge_sort(
    v: &mut [Value],
    cmp: &mut dyn FnMut(&Value, &Value) -> Result<Ordering, String>,
) -> Result<(), String> {
    let n = v.len();
    if n < 2 {
        return Ok(());
    }
    let mid = n / 2;
    merge_sort(&mut v[..mid], &mut *cmp)?;
    merge_sort(&mut v[mid..], &mut *cmp)?;
    // already in order: nothing to merge (and the left run keeps its place)
    if cmp(&v[mid - 1], &v[mid])? != Ordering::Greater {
        return Ok(());
    }
    let left = v[..mid].to_vec();
    let (mut i, mut j, mut k) = (0, mid, 0);
    while i < mid && j < n {
        if cmp(&v[j], &left[i])? == Ordering::Less {
            v[k] = v[j].clone();
            j += 1;
        } else {
            v[k] = left[i].clone();
            i += 1;
        }
        k += 1;
    }
    while i < mid {
        v[k] = left[i].clone();
        i += 1;
        k += 1;
    }
    Ok(())
}

/// `sort`: the elements there are, in order, from the first index on;
/// `undefined` after everything; what is left over is deleted.
fn sort_body(it: &mut Interp, this: Value, args: Vec<Value>) -> Result<Value, String> {
    let o = receiver(it, &this)?;
    let cmp = arg(&args, 0);
    let custom = !matches!(cmp, Value::Undefined);
    if custom && !is_callable(&cmp) {
        let d = it.describe(&cmp);
        return Err(it.type_error(format!("{d} is not a function")));
    }
    let len = get_len(it, &o)? as usize;
    let (mut values, mut undefs) = (Vec::new(), 0usize);
    for k in 0..scan_len(&o, len) {
        it.burn()?;
        match element(it, &o, k)? {
            Some(Value::Undefined) => undefs += 1,
            Some(v) => values.push(v),
            None => {}
        }
    }
    if custom {
        let mut compare = |x: &Value, y: &Value| -> Result<Ordering, String> {
            let n = it.call_value(&cmp, vec![x.clone(), y.clone()], None)?;
            let n = it.to_number(&n)?;
            Ok(if n.is_nan() || n == 0.0 {
                Ordering::Equal
            } else if n < 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            })
        };
        merge_sort(&mut values, &mut compare)?;
    } else {
        // the default order is by string
        let mut keyed: Vec<(String, Value)> = Vec::with_capacity(values.len());
        for v in values {
            let s = it.to_string(&v)?;
            keyed.push((s, v));
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        values = keyed.into_iter().map(|(_, v)| v).collect();
    }
    let sorted = values.len();
    values.extend(std::iter::repeat_n(Value::Undefined, undefs));
    for (k, v) in values.iter().enumerate() {
        it.set_element(&o, k, v.clone())?;
    }
    for k in sorted + undefs..len {
        it.burn()?;
        remove(it, &o, k)?;
    }
    Ok(o)
}

fn iteration(intr: &mut Intrinsics, target: &Value) {
    js_method!(intr, target, "forEach", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)? as usize;
        let (cb, this_arg) = (arg(&args, 0), this_arg(&args));
        for k in 0..scan_len(&o, len) {
            it.burn()?;
            if let Some(v) = element(it, &o, k)? {
                let k = Value::Num(k as f64);
                call_cb(it, &cb, &this_arg, vec![v, k, o.clone()])?;
            }
        }
        Ok(Value::Undefined)
    });
    js_method!(intr, target, "map", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)? as usize;
        let (cb, this_arg) = (arg(&args, 0), this_arg(&args));
        let mut present = Vec::new();
        for k in 0..scan_len(&o, len) {
            it.burn()?;
            if let Some(v) = element(it, &o, k)? {
                let mapped = call_cb(it, &cb, &this_arg, vec![v, Value::Num(k as f64), o.clone()])?;
                present.push((k, mapped));
            }
        }
        Ok(array_from_pairs(len, present))
    });
    js_method!(intr, target, "filter", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)? as usize;
        let (cb, this_arg) = (arg(&args, 0), this_arg(&args));
        let mut kept = Vec::new();
        for k in 0..scan_len(&o, len) {
            it.burn()?;
            // a hole is not skipped: the callback sees `undefined` for it
            let v = element(it, &o, k)?.unwrap_or(Value::Undefined);
            let hit = call_cb(
                it,
                &cb,
                &this_arg,
                vec![v.clone(), Value::Num(k as f64), o.clone()],
            )?;
            if hit.truthy() {
                kept.push(v);
            }
        }
        Ok(Value::Array(Array::new(kept)))
    });
    js_method!(intr, target, "reduce", 1, |it, this, args| reduce_body(
        it, this, args, false
    ));
    js_method!(intr, target, "reduceRight", 1, |it, this, args| {
        reduce_body(it, this, args, true)
    });
    js_method!(intr, target, "some", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)? as usize;
        let (cb, this_arg) = (arg(&args, 0), this_arg(&args));
        for k in 0..scan_len(&o, len) {
            it.burn()?;
            if let Some(v) = element(it, &o, k)? {
                let hit = call_cb(it, &cb, &this_arg, vec![v, Value::Num(k as f64), o.clone()])?;
                if hit.truthy() {
                    return Ok(Value::Bool(true));
                }
            }
        }
        Ok(Value::Bool(false))
    });
    js_method!(intr, target, "every", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)? as usize;
        let (cb, this_arg) = (arg(&args, 0), this_arg(&args));
        for k in 0..scan_len(&o, len) {
            it.burn()?;
            if let Some(v) = element(it, &o, k)? {
                let ok = call_cb(it, &cb, &this_arg, vec![v, Value::Num(k as f64), o.clone()])?;
                if !ok.truthy() {
                    return Ok(Value::Bool(false));
                }
            }
        }
        Ok(Value::Bool(true))
    });
    js_method!(intr, target, "find", 1, |it, this, args| find_body(
        it, this, args, false, false
    ));
    js_method!(intr, target, "findIndex", 1, |it, this, args| {
        find_body(it, this, args, false, true)
    });
    js_method!(intr, target, "findLast", 1, |it, this, args| {
        find_body(it, this, args, true, false)
    });
    js_method!(intr, target, "findLastIndex", 1, |it, this, args| {
        find_body(it, this, args, true, true)
    });
    js_method!(intr, target, "flat", 0, |it, this, args| {
        let o = receiver(it, &this)?;
        let depth = match args.first() {
            None | Some(Value::Undefined) => 1.0,
            Some(v) => it.to_integer(v)?,
        };
        let mut out = Vec::new();
        flatten_into(it, &o, depth, &mut out)?;
        Ok(Value::Array(Array::new(out)))
    });
    js_method!(intr, target, "flatMap", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let len = get_len(it, &o)? as usize;
        let (cb, this_arg) = (arg(&args, 0), this_arg(&args));
        let mut out = Vec::new();
        for k in 0..scan_len(&o, len) {
            it.burn()?;
            if let Some(v) = element(it, &o, k)? {
                let mapped = call_cb(it, &cb, &this_arg, vec![v, Value::Num(k as f64), o.clone()])?;
                if matches!(mapped, Value::Array(_)) {
                    flatten_into(it, &mapped, 1.0, &mut out)?;
                } else {
                    out.push(mapped);
                }
            }
        }
        Ok(Value::Array(Array::new(out)))
    });
    js_method!(intr, target, "sort", 1, |it, this, args| sort_body(
        it, this, args
    ));
    intr.array_join = js_method!(intr, target, "join", 1, |it, this, args| {
        let o = receiver(it, &this)?;
        let sep = match args.first() {
            None | Some(Value::Undefined) => ",".to_string(),
            Some(v) => it.to_string(v)?,
        };
        Ok(Value::Str(join(it, &o, &sep, 0)?))
    });
    js_method!(intr, target, "toString", 0, |it, this, _args| {
        // whatever `join` is now
        let f = it.get_member(&this, "join")?;
        it.call_value(&f, Vec::new(), Some(this))
    });
}

// ---------------------------------------------------------------- iterators

fn iterators(intr: &mut Intrinsics, target: &Value) {
    let proto = intr.array_iter_proto.clone();
    js_method!(intr, target, "keys", 0, |it, this, _args| {
        let o = receiver(it, &this)?;
        Ok(new_iterator(&proto, IterKind::ArrayKey, o, Vec::new()))
    });
    let proto = intr.array_iter_proto.clone();
    let values = js_method!(intr, target, "values", 0, |it, this, _args| {
        let o = receiver(it, &this)?;
        Ok(new_iterator(&proto, IterKind::ArrayValue, o, Vec::new()))
    });
    intr.array_values = values.clone();
    let proto = intr.array_iter_proto.clone();
    js_method!(intr, target, "entries", 0, |it, this, _args| {
        let o = receiver(it, &this)?;
        Ok(new_iterator(&proto, IterKind::ArrayEntry, o, Vec::new()))
    });
    let proto = intr.array_iter_proto.clone();
    sym_method!(
        intr,
        target,
        WK_ITERATOR,
        "[Symbol.iterator]",
        0,
        |it, this, _args| {
            let o = receiver(it, &this)?;
            Ok(new_iterator(&proto, IterKind::ArrayValue, o, Vec::new()))
        }
    );
}
