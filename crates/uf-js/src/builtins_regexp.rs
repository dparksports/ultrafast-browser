//! The `RegExp` built-in: the constructor, the prototype's accessors and
//! methods, and the `Symbol.match`, `Symbol.search`, `Symbol.replace`,
//! `Symbol.split` and `Symbol.matchAll` methods the string methods
//! dispatch to.
//!
//! Exec results are arrays with `index`, `input` and `groups` (and, with
//! the `d` flag, `indices`). The indices are code-point based, like every
//! index this engine gives.

use std::cell::RefCell;
use std::rc::Rc;

use crate::interp::{Array, Interp, Obj, Value};
use crate::intrinsics::{arg, iterator_result, js_method, native_fn, sym_method, Intrinsics};
use crate::object::{
    is_callable, Attrs, Key, WK_ITERATOR, WK_MATCH, WK_MATCH_ALL, WK_REPLACE, WK_SEARCH, WK_SPLIT,
    WK_TO_STRING_TAG,
};
use crate::regexp::engine::RegexMatch;
use crate::regexp::RegExpData;

/// The flags a pattern may have, in the order `flags` shows them.
const FLAG_ORDER: [char; 8] = ['d', 'g', 'i', 'm', 's', 'u', 'v', 'y'];

/// Build a regex value: what the constructor and the literals both use.
pub(crate) fn make_regex(it: &mut Interp, pattern: &str, flags: &str) -> Result<Value, String> {
    validate_flags(it, flags)?;
    let data = RegExpData::new(pattern.to_string(), flags.to_string())
        .map_err(|e| it.error(crate::object::ErrKind::Syntax, e))?;
    Ok(Value::RegExp(crate::interp::RegExp::new(data)))
}

/// The flags must be known, each once.
fn validate_flags(it: &mut Interp, flags: &str) -> Result<(), String> {
    let mut seen = String::new();
    for f in flags.chars() {
        if !FLAG_ORDER.contains(&f) {
            return Err(it.error(
                crate::object::ErrKind::Syntax,
                format!("Invalid regular expression flag '{f}'"),
            ));
        }
        if seen.contains(f) {
            return Err(it.error(
                crate::object::ErrKind::Syntax,
                format!("Duplicate regular expression flag '{f}'"),
            ));
        }
        seen.push(f);
    }
    Ok(())
}

/// `RegExp(pattern, flags?)`: callable and constructible alike. A regex
/// pattern with no flags of its own copies it, `lastIndex` included.
fn regexp_constructor(it: &mut Interp, args: Vec<Value>) -> Result<Value, String> {
    let pattern = arg(&args, 0);
    let flags_arg = arg(&args, 1);
    let (source, flags) = match &pattern {
        Value::RegExp(re) => {
            let flags = match &flags_arg {
                Value::Undefined => re.borrow().flags.clone(),
                f => it.to_string(f)?,
            };
            (re.borrow().source.clone(), flags)
        }
        Value::Undefined => (
            String::new(),
            match &flags_arg {
                Value::Undefined => String::new(),
                f => it.to_string(f)?,
            },
        ),
        other => {
            let source = it.to_string(other)?;
            let flags = match &flags_arg {
                Value::Undefined => String::new(),
                f => it.to_string(f)?,
            };
            (source, flags)
        }
    };
    let re = make_regex(it, &source, &flags)?;
    if let (Value::RegExp(old), Value::RegExp(new)) = (&pattern, &re) {
        if matches!(flags_arg, Value::Undefined) {
            let last = old.borrow().obj.get("lastIndex");
            new.borrow_mut().obj.set("lastIndex", last);
        }
    }
    Ok(re)
}

/// The regex the method was called on.
fn this_regex(
    it: &mut Interp,
    this: &Value,
    method: &str,
) -> Result<crate::interp::RegExp, String> {
    match this {
        Value::RegExp(re) => Ok(re.clone()),
        _ => Err(it.type_error(format!(
            "RegExp.prototype.{method} requires that 'this' be a RegExp"
        ))),
    }
}

/// A regex's `lastIndex`, as a length.
fn last_index(it: &mut Interp, re: &crate::interp::RegExp) -> Result<f64, String> {
    let v = re.borrow().obj.get("lastIndex");
    it.to_length(&v)
}

fn set_last_index(re: &crate::interp::RegExp, n: f64) {
    re.borrow_mut().obj.set("lastIndex", Value::Num(n));
}

/// The text between two code points.
fn slice(chars: &[char], from: usize, to: usize) -> String {
    if from >= to || from >= chars.len() {
        return String::new();
    }
    chars[from..to.min(chars.len())].iter().collect()
}

/// One exec: the match at or after `lastIndex` (sticky: only there), the
/// result array, and the `lastIndex` update. `None` for no match.
/// `reset_on_fail` is what `exec` and `test` do for `g` and `y`.
fn exec_at(
    it: &mut Interp,
    re: &crate::interp::RegExp,
    chars: &[char],
    reset_on_fail: bool,
) -> Result<Option<Value>, String> {
    let compiled = re
        .borrow()
        .compiled()
        .ok_or_else(|| it.type_error("RegExp has no compiled pattern"))?;
    let (global, sticky, has_indices, group_count) = {
        let data = re.borrow();
        (
            data.has_flag('g'),
            data.has_flag('y'),
            data.has_flag('d'),
            compiled.program.group_count,
        )
    };
    let last = last_index(it, re)?;
    let hit = if sticky {
        if last <= chars.len() as f64 {
            compiled.match_at(chars, last as usize)
        } else {
            None
        }
    } else {
        compiled.find_at(chars, last as usize)
    };
    let Some(m) = hit else {
        if reset_on_fail && (global || sticky) {
            set_last_index(re, 0.0);
        }
        return Ok(None);
    };
    if global || sticky {
        set_last_index(re, m.end as f64);
    }
    Ok(Some(exec_result(
        it,
        re,
        &m,
        chars,
        group_count,
        has_indices,
    )?))
}

/// The array an `exec` returns: the match and its captures, with `index`,
/// `input`, `groups` and, with the `d` flag, `indices`.
fn exec_result(
    it: &mut Interp,
    re: &crate::interp::RegExp,
    m: &RegexMatch,
    chars: &[char],
    group_count: usize,
    has_indices: bool,
) -> Result<Value, String> {
    let text = slice(chars, m.start, m.end);
    let mut items = vec![Value::Str(text)];
    for i in 1..=group_count {
        items.push(match m.group(i) {
            Some((a, b)) => Value::Str(slice(chars, a, b)),
            None => Value::Undefined,
        });
    }
    let result = Value::Array(Array::new(items));
    let desc = |v: Value| crate::object::Desc::data(v, Attrs::HIDDEN);
    it.define_prop(
        &result,
        Key::Str("index"),
        &desc(Value::Num(m.start as f64)),
        true,
    )?;
    it.define_prop(
        &result,
        Key::Str("input"),
        &desc(Value::Str(chars.iter().collect())),
        true,
    )?;
    // `groups`: the named captures, or undefined when the pattern has none
    let names = re.borrow().group_names();
    if names.is_empty() {
        it.define_prop(&result, Key::Str("groups"), &desc(Value::Undefined), true)?;
    } else {
        let groups = Obj::new_object(None);
        for (i, name) in &names {
            let i = *i;
            let v = match m.group(i) {
                Some((a, b)) => Value::Str(slice(chars, a, b)),
                None => Value::Undefined,
            };
            groups.borrow_mut().set(name, v);
        }
        it.define_prop(
            &result,
            Key::Str("groups"),
            &desc(Value::Object(groups)),
            true,
        )?;
    }
    if has_indices {
        let mut items = Vec::with_capacity(group_count + 1);
        for i in 0..=group_count {
            let item = match m.group(i) {
                Some((a, b)) => {
                    Value::Array(Array::new(vec![Value::Num(a as f64), Value::Num(b as f64)]))
                }
                None => Value::Undefined,
            };
            items.push(item);
        }
        it.define_prop(
            &result,
            Key::Str("indices"),
            &desc(Value::Array(Array::new(items))),
            true,
        )?;
    }
    Ok(result)
}

/// `exec` on a subject: the raw result, for the string methods.
pub(crate) fn exec_of(
    it: &mut Interp,
    re: &crate::interp::RegExp,
    s: &str,
) -> Result<Option<Value>, String> {
    let chars: Vec<char> = s.chars().collect();
    exec_at(it, re, &chars, true)
}

/// `RegExp.prototype.exec`.
fn exec_fn(it: &mut Interp, this: Value, args: Vec<Value>) -> Result<Value, String> {
    let re = this_regex(it, &this, "exec")?;
    let s = it.to_string(&arg(&args, 0))?;
    match exec_of(it, &re, &s)? {
        Some(result) => Ok(result),
        None => Ok(Value::Null),
    }
}

/// `RegExp.prototype[Symbol.replace]`: the matches, one after another,
/// with the replacement between them.
fn replace_body(
    it: &mut Interp,
    re: &crate::interp::RegExp,
    s: &str,
    replacement: &Value,
) -> Result<Value, String> {
    let chars: Vec<char> = s.chars().collect();
    let global = re.borrow().has_flag('g');
    let compiled = re
        .borrow()
        .compiled()
        .ok_or_else(|| it.type_error("RegExp has no compiled pattern"))?;
    let group_count = compiled.program.group_count;
    let callable = is_callable(replacement);
    let mut out = String::new();
    let mut prev = 0usize;
    let mut done = false;
    while !done {
        it.burn()?;
        let from = if global {
            last_index(it, re)? as usize
        } else {
            0
        };
        let Some(m) = compiled.find_at(&chars, from) else {
            break;
        };
        if global {
            set_last_index(re, m.end as f64);
        }
        done = !global;
        let text = slice(&chars, m.start, m.end);
        it.push_str(&mut out, &slice(&chars, prev, m.start))?;
        if callable {
            // replace with a function: the match, the captures, the
            // offset and the whole string
            let mut args = vec![Value::Str(text.clone())];
            for i in 1..=group_count {
                args.push(match m.group(i) {
                    Some((a, b)) => Value::Str(slice(&chars, a, b)),
                    None => Value::Undefined,
                });
            }
            args.push(Value::Num(m.start as f64));
            args.push(Value::Str(s.to_string()));
            let piece = it.call_value(replacement, args, None)?;
            let piece = it.to_string(&piece)?;
            it.push_str(&mut out, &piece)?;
        } else {
            let template = it.to_string(replacement)?;
            let piece = expand_template(it, &template, &chars, &m, re)?;
            it.push_str(&mut out, &piece)?;
        }
        prev = m.end;
        // an empty match must not repeat on the same spot: step over the
        // character that follows it
        if global && m.end == m.start {
            if m.end < chars.len() {
                let next = slice(&chars, m.end, m.end + 1);
                it.push_str(&mut out, &next)?;
                prev = m.end + 1;
                set_last_index(re, (m.end + 1) as f64);
            } else {
                break;
            }
        }
    }
    it.push_str(&mut out, &slice(&chars, prev, chars.len()))?;
    Ok(Value::Str(out))
}

/// `$` patterns in a replacement string: `$$ $& $` $' $1..$99 $<name>`.
fn expand_template(
    it: &mut Interp,
    template: &str,
    chars: &[char],
    m: &RegexMatch,
    re: &crate::interp::RegExp,
) -> Result<String, String> {
    let group_count = m.group_count();
    let t: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < t.len() {
        let c = t[i];
        if c != '$' || i + 1 >= t.len() {
            it.push_str(&mut out, &c.to_string())?;
            i += 1;
            continue;
        }
        let next = t[i + 1];
        match next {
            '$' => {
                out.push('$');
                i += 2;
            }
            '&' => {
                let text = slice(chars, m.start, m.end);
                it.push_str(&mut out, &text)?;
                i += 2;
            }
            '`' => {
                let text = slice(chars, 0, m.start);
                it.push_str(&mut out, &text)?;
                i += 2;
            }
            '\'' => {
                let text = slice(chars, m.end, chars.len());
                it.push_str(&mut out, &text)?;
                i += 2;
            }
            '0'..='9' => {
                // one or two digits: the largest number that names a group
                let d1 = next.to_digit(10).unwrap() as usize;
                let two = i + 2 < t.len()
                    && t[i + 2].is_ascii_digit()
                    && d1 * 10 + t[i + 2].to_digit(10).unwrap() as usize <= group_count;
                let (value, take) = if two {
                    (d1 * 10 + t[i + 2].to_digit(10).unwrap() as usize, 3usize)
                } else if d1 >= 1 && d1 <= group_count {
                    (d1, 2)
                } else {
                    // no group: the `$` stands, the digit follows
                    it.push_str(&mut out, &c.to_string())?;
                    i += 1;
                    continue;
                };
                if let Some((a, b)) = m.group(value) {
                    let text = slice(chars, a, b);
                    it.push_str(&mut out, &text)?;
                }
                i += take;
            }
            '<' => {
                // `$<name>`: a named group, or the text as written
                let rest: String = t[i + 2..].iter().collect();
                if let Some(close) = rest.find('>') {
                    let name = &rest[..close];
                    let index = re.borrow().group_index(name);
                    let text = match index.and_then(|i| m.group(i)) {
                        Some((a, b)) => slice(chars, a, b),
                        None => rest[..close + 1].to_string(),
                    };
                    let shown = match index {
                        Some(_) => text,
                        // an unknown name is the text as written, `$` included
                        None => format!("${text}"),
                    };
                    it.push_str(&mut out, &shown)?;
                    i += 2 + close + 1;
                } else {
                    it.push_str(&mut out, &c.to_string())?;
                    i += 1;
                }
            }
            other => {
                it.push_str(&mut out, &c.to_string())?;
                it.push_str(&mut out, &other.to_string())?;
                i += 2;
            }
        }
    }
    Ok(out)
}

/// `RegExp.prototype[Symbol.split]`: the pieces between the matches, the
/// captures of each match between two pieces.
fn split_body(
    it: &mut Interp,
    re: &crate::interp::RegExp,
    s: &str,
    limit: Option<f64>,
) -> Result<Value, String> {
    let chars: Vec<char> = s.chars().collect();
    let compiled = re
        .borrow()
        .compiled()
        .ok_or_else(|| it.type_error("RegExp has no compiled pattern"))?;
    let group_count = compiled.program.group_count;
    let lim = match limit {
        None => usize::MAX,
        Some(l) => it.to_length(&Value::Num(l))? as usize,
    };
    let mut pieces: Vec<Value> = Vec::new();
    if chars.is_empty() {
        return Ok(Value::Array(Array::new(vec![Value::Str(String::new())])));
    }
    let (mut p, mut q) = (0usize, 0usize);
    while q < chars.len() {
        if pieces.len() == lim {
            return Ok(Value::Array(Array::new(pieces)));
        }
        let m = compiled.match_at(&chars, q);
        match m {
            None => q += 1,
            // an empty match at the position the last separator ended at
            // separates nothing; one further on does
            Some(m) if m.end == p => {
                q += 1;
            }
            Some(m) => {
                pieces.push(Value::Str(slice(&chars, p, q)));
                for i in 1..=group_count {
                    if pieces.len() == lim {
                        return Ok(Value::Array(Array::new(pieces)));
                    }
                    pieces.push(match m.group(i) {
                        Some((a, b)) => Value::Str(slice(&chars, a, b)),
                        None => Value::Undefined,
                    });
                }
                p = m.end;
                q = p;
            }
        }
    }
    if p < chars.len() && pieces.len() < lim {
        pieces.push(Value::Str(slice(&chars, p, chars.len())));
    }
    Ok(Value::Array(Array::new(pieces)))
}

pub(crate) fn install(intr: &mut Intrinsics) {
    let ctor = native_fn(intr, "RegExp", 2, true, Rc::new(regexp_constructor));
    let proto = Value::Object(intr.regexp_proto.clone());
    crate::object::with_named_mut(&proto, |o| {
        o.define_data("constructor", ctor.clone(), Attrs::HIDDEN);
    });
    crate::object::with_named_mut(&ctor, |o| {
        o.define_data("prototype", proto.clone(), Attrs::LOCKED);
    });
    js_method!(intr, &proto, "exec", 1, |it, this, args| {
        exec_fn(it, this, args)
    });
    js_method!(intr, &proto, "test", 1, |it, this, args| {
        let re = this_regex(it, &this, "test")?;
        let s = it.to_string(&arg(&args, 0))?;
        let chars: Vec<char> = s.chars().collect();
        Ok(Value::Bool(exec_at(it, &re, &chars, true)?.is_some()))
    });
    js_method!(intr, &proto, "toString", 0, |it, this, _args| {
        let re = this_regex(it, &this, "toString")?;
        let data = re.borrow();
        Ok(Value::Str(format!("/{}/{}", data.source, data.flags)))
    });
    // the accessors: source, flags, and the per-flag booleans
    for (name, kind) in [
        ("source", SourceKind::Source),
        ("flags", SourceKind::Flags),
        ("global", SourceKind::Flag('g')),
        ("ignoreCase", SourceKind::Flag('i')),
        ("multiline", SourceKind::Flag('m')),
        ("dotAll", SourceKind::Flag('s')),
        ("sticky", SourceKind::Flag('y')),
        ("unicode", SourceKind::Flag('u')),
        ("hasIndices", SourceKind::Flag('d')),
    ] {
        let get = native_fn(
            intr,
            &format!("get {name}"),
            0,
            false,
            Rc::new(move |it, _args| {
                let this = it.take_this();
                let re = this_regex(it, &this, "get")?;
                let data = re.borrow();
                let v = match kind {
                    SourceKind::Source => Value::Str(data.source.clone()),
                    SourceKind::Flags => {
                        let mut flags = String::new();
                        for f in FLAG_ORDER {
                            if data.has_flag(f) {
                                flags.push(f);
                            }
                        }
                        Value::Str(flags)
                    }
                    SourceKind::Flag(f) => Value::Bool(data.has_flag(f)),
                };
                Ok(v)
            }),
        );
        crate::object::with_named_mut(&proto, |o| {
            o.define_accessor(
                name,
                crate::object::Accessor {
                    get: Some(get),
                    set: None,
                },
                Attrs::HIDDEN_ACCESSOR,
            );
        });
    }
    // `RegExp.prototype[Symbol.toStringTag]` is "RegExp"
    let tag = intr.wk(WK_TO_STRING_TAG);
    crate::object::with_named_mut(&proto, |o| {
        o.define_sym(
            &tag,
            crate::object::Slot::Data(Value::Str("RegExp".into()), Attrs::HIDDEN),
        );
    });
    // (`lastIndex` lives on each regex value, not on the prototype)
    sym_method!(
        intr,
        &proto,
        WK_MATCH,
        "[Symbol.match]",
        1,
        |it, this, args| {
            let re = this_regex(it, &this, "Symbol.match")?;
            let s = it.to_string(&arg(&args, 0))?;
            let chars: Vec<char> = s.chars().collect();
            if !re.borrow().has_flag('g') {
                return match exec_at(it, &re, &chars, true)? {
                    Some(result) => Ok(result),
                    None => Ok(Value::Null),
                };
            }
            // global: the matched strings, one per match
            set_last_index(&re, 0.0);
            let mut items: Vec<Value> = Vec::new();
            loop {
                it.burn()?;
                let from = last_index(it, &re)? as usize;
                if from > chars.len() {
                    break;
                }
                let compiled = re.borrow().compiled().unwrap();
                let Some(m) = compiled.find_at(&chars, from) else {
                    set_last_index(&re, 0.0);
                    break;
                };
                items.push(Value::Str(slice(&chars, m.start, m.end)));
                set_last_index(&re, m.end as f64);
                // an empty match must not repeat on the same spot
                if m.end == m.start {
                    if m.end >= chars.len() {
                        break;
                    }
                    set_last_index(&re, (m.end + 1) as f64);
                }
                if m.end >= chars.len() {
                    break;
                }
            }
            Ok(Value::Array(Array::new(items)))
        }
    );
    sym_method!(
        intr,
        &proto,
        WK_SEARCH,
        "[Symbol.search]",
        1,
        |it, this, args| {
            let re = this_regex(it, &this, "Symbol.search")?;
            let s = it.to_string(&arg(&args, 0))?;
            let chars: Vec<char> = s.chars().collect();
            // `lastIndex` is what it was before the search
            let saved = last_index(it, &re)?;
            set_last_index(&re, 0.0);
            let hit = exec_at(it, &re, &chars, false)?;
            set_last_index(&re, saved);
            Ok(match hit {
                Some(result) => crate::object::with_named(&result, |o| o.get("index"))
                    .unwrap_or(Value::Undefined),
                None => Value::Num(-1.0),
            })
        }
    );
    sym_method!(
        intr,
        &proto,
        WK_REPLACE,
        "[Symbol.replace]",
        2,
        |it, this, args| {
            let re = this_regex(it, &this, "Symbol.replace")?;
            let s = it.to_string(&arg(&args, 0))?;
            let replacement = arg(&args, 1);
            replace_body(it, &re, &s, &replacement)
        }
    );
    sym_method!(
        intr,
        &proto,
        WK_SPLIT,
        "[Symbol.split]",
        3,
        |it, this, args| {
            let re = this_regex(it, &this, "Symbol.split")?;
            let s = it.to_string(&arg(&args, 0))?;
            let limit = match arg(&args, 1) {
                Value::Undefined => None,
                v => Some(it.to_number(&v)?),
            };
            split_body(it, &re, &s, limit)
        }
    );
    sym_method!(
        intr,
        &proto,
        WK_MATCH_ALL,
        "[Symbol.matchAll]",
        1,
        |it, this, args| {
            let re = this_regex(it, &this, "Symbol.matchAll")?;
            if !re.borrow().has_flag('g') {
                return Err(it.type_error(
                "String.prototype.matchAll requires that the regular expression have the 'g' flag",
            ));
            }
            let s = it.to_string(&arg(&args, 0))?;
            set_last_index(&re, 0.0);
            let sym = it.intr.wk(WK_ITERATOR);
            make_match_all_iterator(&re, s, sym)
        }
    );
    intr.global("RegExp", ctor);
}

/// What a `get` accessor of the prototype reads.
#[derive(Clone, Copy)]
enum SourceKind {
    Source,
    Flags,
    Flag(char),
}

/// The iterator `matchAll` gives: an `exec` per `next`, until none. Its
/// state is the regex and the subject, held beside the `next` closure.
fn make_match_all_iterator(
    re: &crate::interp::RegExp,
    s: String,
    iterator_symbol: crate::object::Symbol,
) -> Result<Value, String> {
    let o = Obj::new_object(None);
    let state = Rc::new(RefCell::new((re.clone(), s)));
    let state_for_next = Rc::clone(&state);
    let next: crate::interp::NativeFn = Rc::new(move |it: &mut Interp, _args| {
        let (re, s) = state_for_next.borrow().clone();
        let chars: Vec<char> = s.chars().collect();
        let last = last_index(it, &re)?;
        if last > chars.len() as f64 {
            return iterator_result(it, Value::Undefined, true);
        }
        let compiled = re
            .borrow()
            .compiled()
            .ok_or_else(|| it.type_error("RegExp has no compiled pattern"))?;
        let Some(m) = compiled.find_at(&chars, last as usize) else {
            return iterator_result(it, Value::Undefined, true);
        };
        set_last_index(&re, m.end as f64);
        if m.end == m.start {
            // an empty match must not repeat on the same spot
            set_last_index(&re, (m.end + 1) as f64);
        }
        let result = exec_result(it, &re, &m, &chars, m.group_count(), false)?;
        iterator_result(it, result, false)
    });
    o.borrow_mut().set(
        "next",
        Value::Native(Rc::new(crate::interp::NativeVal {
            name: "next".into(),
            f: next,
        })),
    );
    let iter = o.clone();
    let iter_fn: crate::interp::NativeFn =
        Rc::new(move |_it, _args| Ok(Value::Object(iter.clone())));
    crate::object::with_named_mut(&Value::Object(o.clone()), |obj| {
        obj.define_sym(
            &iterator_symbol,
            crate::object::Slot::Data(
                Value::Native(Rc::new(crate::interp::NativeVal {
                    name: "[Symbol.iterator]".into(),
                    f: iter_fn,
                })),
                Attrs::HIDDEN,
            ),
        );
    });
    Ok(Value::Object(o))
}
