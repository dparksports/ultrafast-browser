//! `String`, `String.prototype`, and the URI functions
//! (`encodeURIComponent` and the rest).
//!
//! Strings are sequences of code points here, not of UTF-16 code units:
//! `length`, an index and `slice` all count code points, so a character
//! outside the BMP is one where a UTF-16 engine counts two.

use std::rc::Rc;

use crate::interp::{Interp, Obj, Value};
use crate::intrinsics::{arg, js_fn, js_method, native_fn, new_iterator, sym_method, Intrinsics};
use crate::number::fmt_num;
use crate::object::{
    is_callable, relative_index, Attrs, Internal, IterKind, Key, WK_ITERATOR, WK_MATCH,
    WK_MATCH_ALL, WK_REPLACE, WK_SEARCH, WK_SPLIT,
};

/// Like `js_method!`, for a name computed at run time (one of a family).
macro_rules! proto_method {
    ($intr:expr, $target:expr, $name:expr, $len:expr, |$it:ident, $this:ident, $args:ident| $body:expr) => {{
        let f: $crate::interp::NativeFn = Rc::new(move |$it, $args| {
            let $this = $it.take_this();
            $body
        });
        crate::intrinsics::method($intr, $target, $name, $len, f)
    }};
}

/// The string a `String.prototype` method was called on: a primitive, or
/// a `new String` object.
pub(crate) fn this_string(it: &mut Interp, this: &Value, method: &str) -> Result<String, String> {
    let boxed = match this {
        Value::Object(o) => match o.borrow().internal() {
            Some(Internal::Str(s)) => Some(s.clone()),
            _ => None,
        },
        _ => None,
    };
    match (this, boxed) {
        (Value::Str(s), _) => Ok(s.clone()),
        (_, Some(s)) => Ok(s),
        _ => Err(it.type_error(format!(
            "String.prototype.{method} requires that 'this' be a String"
        ))),
    }
}

/// `s[start..end]` by code points, both already relative to the string.
fn cp_slice(s: &str, start: usize, end: usize) -> String {
    if start >= end {
        return String::new();
    }
    if s.is_ascii() {
        return s[start..end].to_string();
    }
    s.chars().skip(start).take(end - start).collect()
}

/// The byte offset of code point `i` in `s`, which has at least `i` code points.
fn cp_offset(s: &str, i: usize) -> usize {
    if s.is_ascii() {
        return i;
    }
    s.char_indices().nth(i).map_or(s.len(), |(at, _)| at)
}

/// The number of code points before byte offset `at`.
fn cp_count(s: &str, at: usize) -> usize {
    if s.is_ascii() {
        return at;
    }
    s[..at].chars().count()
}

/// The `String` constructor: the string form of its argument, boxed when
/// constructed with `new`.
fn string_constructor(it: &mut Interp, args: Vec<Value>) -> Result<Value, String> {
    let s = match args.first() {
        None => String::new(),
        Some(v) => it.to_string(v)?,
    };
    let Some(target) = it.constructing.clone() else {
        return Ok(Value::Str(s));
    };
    let mut proto = Value::Object(it.intr.string_proto.clone());
    let p = it.get_key(&target, Key::Str("prototype"))?;
    if crate::object::is_object(&p) {
        proto = p;
    }
    let o = Obj::new_object(Some(proto));
    o.borrow_mut().set_internal(Internal::Str(s));
    Ok(Value::Object(o))
}

/// The `String` constructor and its statics.
fn constructor(intr: &mut Intrinsics) {
    let ctor = native_fn(intr, "String", 1, true, Rc::new(string_constructor));
    let proto = Value::Object(intr.string_proto.clone());
    crate::object::with_named_mut(&proto, |o| {
        o.define_data("constructor", ctor.clone(), Attrs::HIDDEN);
    });
    crate::object::with_named_mut(&ctor, |o| {
        o.define_data("prototype", proto, Attrs::LOCKED);
    });
    js_fn!(intr, &ctor, "fromCharCode", 1, |it, args| {
        let mut out = String::new();
        for v in &args {
            // a code unit: a lone surrogate has no character to be
            let unit = it.to_uint32(v)? & 0xffff;
            it.push_str(
                &mut out,
                &char::from_u32(unit).unwrap_or('\u{FFFD}').to_string(),
            )?;
        }
        Ok(Value::Str(out))
    });
    js_fn!(intr, &ctor, "fromCodePoint", 1, |it, args| {
        let mut out = String::new();
        for v in &args {
            let n = it.to_number(v)?;
            let ok = n.fract() == 0.0 && (0.0..=1_114_111.0).contains(&n);
            if !ok {
                return Err(it.range_error(format!("Invalid code point {}", fmt_num(n))));
            }
            match char::from_u32(n as u32) {
                Some(c) => it.push_str(&mut out, &c.to_string())?,
                None => return Err(it.range_error(format!("Invalid code point {}", fmt_num(n)))),
            }
        }
        Ok(Value::Str(out))
    });
    intr.global("String", ctor);
}

// ---------------------------------------------------------------- URI

/// The characters a URI never escapes.
const URI_UNRESERVED: &str = "-_.!~*'()";

/// The characters a URI gives a meaning.
const URI_RESERVED: &str = ";/?:@&=+$,#";

/// The error every malformed URI fails with.
fn uri_malformed(it: &mut Interp) -> String {
    it.error(crate::object::ErrKind::Uri, "URI malformed")
}

/// `Encode`: every character but an unreserved one, and one of `keep`, is
/// its UTF-8 form in percent.
fn encode_uri(s: &str, keep: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || URI_UNRESERVED.contains(c) || keep.contains(c) {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// The byte the two hex digits after the `%` at `i` name.
fn hex_pair(bytes: &[u8], i: usize) -> Option<u8> {
    if i + 2 >= bytes.len() || bytes[i] != b'%' {
        return None;
    }
    let hi = (bytes[i + 1] as char).to_digit(16)?;
    let lo = (bytes[i + 2] as char).to_digit(16)?;
    Some((hi * 16 + lo) as u8)
}

/// `Decode`: percent-encoded UTF-8 is decoded, except what `reserved` holds.
fn decode_uri(it: &mut Interp, s: &str, reserved: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            let c = s[i..].chars().next().unwrap_or('\u{FFFD}');
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        let malformed = |it: &mut Interp| uri_malformed(it);
        let Some(first) = hex_pair(bytes, i) else {
            return Err(malformed(it));
        };
        let n = match first {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => return Err(malformed(it)),
        };
        let mut seq = Vec::with_capacity(n);
        for k in 0..n {
            match hex_pair(bytes, i + k * 3) {
                Some(b) => seq.push(b),
                None => return Err(malformed(it)),
            }
        }
        // strict UTF-8: no overlong form, no surrogate, no stray byte
        let Some(text) = std::str::from_utf8(&seq).ok() else {
            return Err(malformed(it));
        };
        let c = text.chars().next().unwrap_or('\u{FFFD}');
        if n == 1 && reserved.contains(c) {
            out.push_str(&s[i..i + 3]);
        } else {
            out.push(c);
        }
        i += n * 3;
    }
    Ok(out)
}

/// Annex B `escape`.
fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let cp = c as u32;
        if c.is_ascii_alphanumeric() || "@*_+-./".contains(c) {
            out.push(c);
        } else if cp < 256 {
            out.push_str(&format!("%{cp:02X}"));
        } else if cp < 0x10000 {
            out.push_str(&format!("%u{cp:04X}"));
        } else {
            // a surrogate pair, as UTF-16 would have written it
            let v = cp - 0x10000;
            out.push_str(&format!(
                "%u{:04X}%u{:04X}",
                0xd800 + (v >> 10),
                0xdc00 + (v & 0x3ff)
            ));
        }
    }
    out
}

/// Annex B `unescape`.
fn unescape(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let long = b[i] == b'%' && b.get(i + 1) == Some(&b'u');
        let (width, take) = if long {
            (2, 4)
        } else if b[i] == b'%' {
            (1, 2)
        } else {
            (0, 0)
        };
        let hex: Option<u32> = if width == 0 {
            None
        } else {
            s.get(i + width..i + width + take).and_then(|digits| {
                digits
                    .chars()
                    .try_fold(0u32, |v, c| c.to_digit(16).map(|d| v * 16 + d))
            })
        };
        match hex {
            Some(cp) => {
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                i += width + take;
            }
            None => {
                let c = s[i..].chars().next().unwrap_or('\u{FFFD}');
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

/// One URI function: its name, its length, and what it does.
type UriFn = (
    &'static str,
    u8,
    fn(&mut Interp, Vec<Value>) -> Result<Value, String>,
);

/// The URI functions and Annex B's `escape`/`unescape`.
fn uri_functions(intr: &mut Intrinsics) {
    let pairs: [UriFn; 6] = [
        ("encodeURIComponent", 1, |it, args| {
            let s = it.arg_str(&args, 0)?;
            Ok(Value::Str(encode_uri(&s, "")))
        }),
        ("encodeURI", 1, |it, args| {
            let s = it.arg_str(&args, 0)?;
            Ok(Value::Str(encode_uri(&s, URI_RESERVED)))
        }),
        ("decodeURIComponent", 1, |it, args| {
            let s = it.arg_str(&args, 0)?;
            Ok(Value::Str(decode_uri(it, &s, "")?))
        }),
        ("decodeURI", 1, |it, args| {
            let s = it.arg_str(&args, 0)?;
            Ok(Value::Str(decode_uri(it, &s, URI_RESERVED)?))
        }),
        ("escape", 1, |it, args| {
            let s = it.arg_str(&args, 0)?;
            Ok(Value::Str(escape(&s)))
        }),
        ("unescape", 1, |it, args| {
            let s = it.arg_str(&args, 0)?;
            Ok(Value::Str(unescape(&s)))
        }),
    ];
    for (name, len, f) in pairs {
        let v = native_fn(intr, name, len, false, Rc::new(f));
        intr.global(name, v);
    }
}

// ------------------------------------------------------- String.prototype

/// The character at code point `i`: nothing for a negative or infinite `i`.
fn cp_at(s: &str, i: f64) -> Option<char> {
    if !(0.0..=s.chars().count() as f64).contains(&i) || i.fract() != 0.0 {
        return None;
    }
    s.chars().nth(i as usize)
}

/// `pos`, an argument that names a place in a string of `len` code points:
/// an integer, and not below 0 or above the end.
fn pos_in(it: &mut Interp, v: &Value, len: usize) -> Result<usize, String> {
    let n = it.to_integer(v)?;
    if n.is_nan() || n <= 0.0 {
        return Ok(0);
    }
    Ok(relative_index(n, len as f64))
}

/// `start` and `end` for `slice`: both count from the end when negative,
/// and both stay inside the string.
fn slice_bounds(it: &mut Interp, args: &[Value], len: usize) -> Result<(usize, usize), String> {
    let clamp = |it: &mut Interp, v: &Value| -> Result<usize, String> {
        let n = it.to_integer(v)?;
        if n == f64::NEG_INFINITY {
            return Ok(0);
        }
        if n == f64::INFINITY {
            return Ok(len);
        }
        Ok(relative_index(n, len as f64))
    };
    let start = clamp(it, &arg(args, 0))?;
    let end = match args.get(1) {
        None | Some(Value::Undefined) => len,
        Some(v) => clamp(it, v)?,
    };
    Ok((start, end.max(start)))
}

/// `$&`, `` $` ``, `$'` and `$$` in the text a replacement puts in place of
/// the match at `from..to` of the whole string `s`.
fn expand_replacement(template: &str, s: &str, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        match tail.chars().next() {
            Some('$') => {
                out.push('$');
                rest = &tail[1..];
            }
            Some('&') => {
                out.push_str(&s[from..to]);
                rest = &tail[1..];
            }
            Some('`') => {
                out.push_str(&s[..from]);
                rest = &tail[1..];
            }
            Some('\'') => {
                out.push_str(&s[to..]);
                rest = &tail[1..];
            }
            _ => {
                out.push('$');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// What stands in for one match of a replacement: the text the function
/// returns, or the template with its dollar forms filled in.
fn replacement_text(
    it: &mut Interp,
    replacement: &Value,
    s: &str,
    from: usize,
    to: usize,
) -> Result<String, String> {
    if is_callable(replacement) {
        let matched = Value::Str(s[from..to].to_string());
        let index = Value::Num(cp_count(s, from) as f64);
        let whole = Value::Str(s.to_string());
        let out = it.call_value(
            replacement,
            vec![matched, index, whole],
            Some(Value::Undefined),
        )?;
        return it.to_string(&out);
    }
    let template = it.to_string(replacement)?;
    Ok(expand_replacement(&template, s, from, to))
}

/// Whether `pattern` carries the well-known method: a regular expression
/// does, and the string method is then its business.
fn via_regexp(
    it: &mut Interp,
    pattern: &Value,
    wk: u8,
    args: Vec<Value>,
) -> Result<Option<Value>, String> {
    let Some(m) = it.sym_method(pattern, wk)? else {
        return Ok(None);
    };
    it.call_value(&m, args, Some(pattern.clone())).map(Some)
}

/// `String.prototype.replace` and `replaceAll`: the first match of
/// `search`, or every one, replaced.
fn replace_matches(
    it: &mut Interp,
    this: &Value,
    args: &[Value],
    all: bool,
) -> Result<Value, String> {
    let method = if all { "replaceAll" } else { "replace" };
    let s = this_string(it, this, method)?;
    let replacement = arg(args, 1);
    // a regular expression replaces on its own terms
    if let Some(v) = via_regexp(
        it,
        &arg(args, 0),
        WK_REPLACE,
        vec![Value::Str(s.clone()), replacement],
    )? {
        return Ok(v);
    }
    let search = it.to_string(&arg(args, 0))?;
    let replacement = arg(args, 1);
    let mut out = String::new();
    let mut copied = 0;
    while copied <= s.len() {
        let at = if search.is_empty() {
            // an empty match goes in between the characters
            Some(copied)
        } else {
            s[copied..].find(&search).map(|i| copied + i)
        };
        let Some(at) = at else {
            break;
        };
        out.push_str(&s[copied..at]);
        let text = replacement_text(it, &replacement, &s, at, at + search.len())?;
        it.push_str(&mut out, &text)?;
        copied = at + search.len();
        if !all {
            break;
        }
        if search.is_empty() {
            // step over the character the empty match sits before
            match s[copied..].chars().next() {
                Some(c) => {
                    out.push(c);
                    copied += c.len_utf8();
                }
                None => break,
            }
        }
    }
    it.push_str(&mut out, &s[copied.min(s.len())..])?;
    Ok(Value::Str(out))
}

/// `String.prototype.match` with a string for a pattern: what `exec` gives
/// for one match — the match, with its `index` and `input` — or `null`.
fn match_string(it: &mut Interp, this: &Value, args: &[Value]) -> Result<Value, String> {
    let s = this_string(it, this, "match")?;
    // a regular expression matches on its own terms
    if let Some(v) = via_regexp(it, &arg(args, 0), WK_MATCH, vec![Value::Str(s.clone())])? {
        return Ok(v);
    }
    let search = it.to_string(&arg(args, 0))?;
    let Some(at) = s.find(&search) else {
        return Ok(Value::Null);
    };
    let found = Value::Array(crate::interp::Array::new(vec![Value::Str(
        s[at..at + search.len()].to_string(),
    )]));
    it.set_member(&found, "index", Value::Num(cp_count(&s, at) as f64))?;
    it.set_member(&found, "input", Value::Str(s))?;
    Ok(found)
}

/// The `next` of a string iterator: the next character, until the end.
fn string_iterator_next(it: &mut Interp, this: &Value) -> Result<Value, String> {
    let Some((IterKind::String, target, next, _)) = crate::intrinsics::iter_state(this) else {
        return Err(it.type_error("next called on a non-String iterator"));
    };
    let Value::Str(s) = &target else {
        return Err(it.type_error("next called on a non-String iterator"));
    };
    match s.chars().nth(next) {
        Some(c) => {
            crate::intrinsics::set_iter_next(this, next + 1);
            crate::intrinsics::iterator_result(it, Value::Str(c.to_string()), false)
        }
        None => crate::intrinsics::iterator_result(it, Value::Undefined, true),
    }
}

/// The methods of `String.prototype`, and its iterator.
fn prototype(intr: &mut Intrinsics) {
    let target = Value::Object(intr.string_proto.clone());
    for name in ["toString", "valueOf"] {
        proto_method!(intr, &target, name, 0, |it, this, _args| {
            Ok(Value::Str(this_string(it, &this, name)?))
        });
    }
    js_method!(intr, &target, "charAt", 1, |it, this, args| {
        let s = this_string(it, &this, "charAt")?;
        let i = it.to_integer(&arg(&args, 0))?;
        Ok(Value::Str(
            cp_at(&s, i).map_or_else(String::new, |c| c.to_string()),
        ))
    });
    js_method!(intr, &target, "charCodeAt", 1, |it, this, args| {
        let s = this_string(it, &this, "charCodeAt")?;
        let i = it.to_integer(&arg(&args, 0))?;
        Ok(Value::Num(
            cp_at(&s, i).map_or(f64::NAN, |c| f64::from(c as u32)),
        ))
    });
    js_method!(intr, &target, "codePointAt", 1, |it, this, args| {
        let s = this_string(it, &this, "codePointAt")?;
        let i = it.to_integer(&arg(&args, 0))?;
        Ok(cp_at(&s, i).map_or(Value::Undefined, |c| Value::Num(f64::from(c as u32))))
    });
    js_method!(intr, &target, "at", 1, |it, this, args| {
        let s = this_string(it, &this, "at")?;
        let i = relative_index(it.to_integer(&arg(&args, 0))?, s.chars().count() as f64);
        Ok(s.chars()
            .nth(i)
            .map_or(Value::Undefined, |c| Value::Str(c.to_string())))
    });
    js_method!(intr, &target, "concat", 1, |it, this, args| {
        let mut out = this_string(it, &this, "concat")?;
        for v in &args {
            let piece = it.to_string(v)?;
            it.push_str(&mut out, &piece)?;
        }
        Ok(Value::Str(out))
    });
    js_method!(intr, &target, "indexOf", 1, |it, this, args| {
        let s = this_string(it, &this, "indexOf")?;
        let search = it.to_string(&arg(&args, 0))?;
        let from = pos_in(it, &arg(&args, 1), s.chars().count())?;
        let at = s[cp_offset(&s, from)..].find(&search);
        Ok(Value::Num(match at {
            Some(byte) => (from + cp_count(&s[cp_offset(&s, from)..], byte)) as f64,
            None => -1.0,
        }))
    });
    js_method!(intr, &target, "lastIndexOf", 1, |it, this, args| {
        let s = this_string(it, &this, "lastIndexOf")?;
        let search = it.to_string(&arg(&args, 0))?;
        let len = s.chars().count();
        let end = pos_in(it, &arg(&args, 1), len)?;
        let at = (0..=end)
            .rev()
            .find(|&i| s[cp_offset(&s, i)..].starts_with(&search));
        Ok(Value::Num(match at {
            Some(i) => i as f64,
            None => -1.0,
        }))
    });
    js_method!(intr, &target, "includes", 1, |it, this, args| {
        let s = this_string(it, &this, "includes")?;
        let search = it.to_string(&arg(&args, 0))?;
        let from = pos_in(it, &arg(&args, 1), s.chars().count())?;
        Ok(Value::Bool(s[cp_offset(&s, from)..].contains(&search)))
    });
    js_method!(intr, &target, "startsWith", 1, |it, this, args| {
        let s = this_string(it, &this, "startsWith")?;
        let search = it.to_string(&arg(&args, 0))?;
        let from = pos_in(it, &arg(&args, 1), s.chars().count())?;
        Ok(Value::Bool(s[cp_offset(&s, from)..].starts_with(&search)))
    });
    js_method!(intr, &target, "endsWith", 1, |it, this, args| {
        let s = this_string(it, &this, "endsWith")?;
        let search = it.to_string(&arg(&args, 0))?;
        let len = s.chars().count();
        let end = match args.get(1) {
            None | Some(Value::Undefined) => len,
            Some(v) => pos_in(it, v, len)?,
        };
        let want = search.chars().count();
        let start = end.saturating_sub(want);
        Ok(Value::Bool(
            start + want == end && s[cp_offset(&s, start)..cp_offset(&s, end)] == search,
        ))
    });
    js_method!(intr, &target, "slice", 2, |it, this, args| {
        let s = this_string(it, &this, "slice")?;
        let (start, end) = slice_bounds(it, &args, s.chars().count())?;
        Ok(Value::Str(cp_slice(&s, start, end)))
    });
    js_method!(intr, &target, "substring", 2, |it, this, args| {
        let s = this_string(it, &this, "substring")?;
        let len = s.chars().count();
        let a = pos_in(it, &arg(&args, 0), len)?;
        let b = pos_in(it, &arg(&args, 1), len)?;
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        Ok(Value::Str(cp_slice(&s, start, end)))
    });
    js_method!(intr, &target, "substr", 2, |it, this, args| {
        let s = this_string(it, &this, "substr")?;
        let len = s.chars().count() as f64;
        let start = it.to_integer(&arg(&args, 0))?;
        let start = if start < 0.0 {
            (start + len).max(0.0)
        } else {
            start
        };
        let count = match args.get(1) {
            None | Some(Value::Undefined) => f64::INFINITY,
            Some(v) => it.to_integer(v)?,
        };
        let start = relative_index(start, len);
        let end = if count.is_nan() || count <= 0.0 {
            start
        } else {
            relative_index(start as f64 + count, len)
        };
        Ok(Value::Str(cp_slice(&s, start, end)))
    });
    js_method!(intr, &target, "toUpperCase", 0, |it, this, _args| {
        let s = this_string(it, &this, "toUpperCase")?;
        Ok(Value::Str(it.change_case(&s, true)?))
    });
    js_method!(intr, &target, "toLowerCase", 0, |it, this, _args| {
        let s = this_string(it, &this, "toLowerCase")?;
        Ok(Value::Str(it.change_case(&s, false)?))
    });
    js_method!(intr, &target, "toLocaleUpperCase", 0, |it, this, _args| {
        let s = this_string(it, &this, "toLocaleUpperCase")?;
        Ok(Value::Str(it.change_case(&s, true)?))
    });
    js_method!(intr, &target, "toLocaleLowerCase", 0, |it, this, _args| {
        let s = this_string(it, &this, "toLocaleLowerCase")?;
        Ok(Value::Str(it.change_case(&s, false)?))
    });
    js_method!(intr, &target, "trim", 0, |it, this, _args| {
        let s = this_string(it, &this, "trim")?;
        Ok(Value::Str(s.trim().to_string()))
    });
    for (name, how) in [
        ("trimStart", 0),
        ("trimLeft", 0),
        ("trimEnd", 1),
        ("trimRight", 1),
    ] {
        proto_method!(intr, &target, name, 0, |it, this, _args| {
            let s = this_string(it, &this, name)?;
            Ok(Value::Str(match how {
                0 => s.trim_start().to_string(),
                _ => s.trim_end().to_string(),
            }))
        });
    }
    js_method!(intr, &target, "repeat", 1, |it, this, args| {
        let s = this_string(it, &this, "repeat")?;
        let n = it.to_integer(&arg(&args, 0))?;
        if n < 0.0 || n.is_infinite() {
            return Err(it.range_error(format!("Invalid count value: {}", fmt_num(n))));
        }
        let count = n as usize;
        // too long for a string here: known before anything is built
        if s.len().saturating_mul(count) > it.max_string_len() {
            return Err(it.error(crate::object::ErrKind::Range, "Invalid string length"));
        }
        let mut out = String::with_capacity(s.len() * count);
        for _ in 0..count {
            out.push_str(&s);
        }
        Ok(Value::Str(out))
    });
    for (name, at_end) in [("padStart", false), ("padEnd", true)] {
        proto_method!(intr, &target, name, 1, |it, this, args| {
            let s = this_string(it, &this, name)?;
            let len = s.chars().count();
            let wanted = it.to_length(&arg(&args, 0))? as usize;
            if wanted <= len {
                return Ok(Value::Str(s));
            }
            let fill = match args.get(1) {
                None | Some(Value::Undefined) => " ".to_string(),
                Some(v) => it.to_string(v)?,
            };
            if fill.is_empty() {
                return Ok(Value::Str(s));
            }
            // the string is built under the length limit, so that a
            // multi-byte fill cannot slip past it
            let need = wanted - len;
            let mut out = String::new();
            if at_end {
                it.push_str(&mut out, &s)?;
            }
            let mut buf = [0u8; 4];
            let mut count = 0usize;
            'pad: loop {
                for c in fill.chars() {
                    if count == need {
                        break 'pad;
                    }
                    it.push_str(&mut out, c.encode_utf8(&mut buf))?;
                    count += 1;
                }
            }
            if !at_end {
                it.push_str(&mut out, &s)?;
            }
            Ok(Value::Str(out))
        });
    }
    js_method!(intr, &target, "localeCompare", 1, |it, this, args| {
        let s = this_string(it, &this, "localeCompare")?;
        let other = it.to_string(&arg(&args, 0))?;
        Ok(Value::Num(match s.cmp(&other) {
            std::cmp::Ordering::Less => -1.0,
            std::cmp::Ordering::Equal => 0.0,
            std::cmp::Ordering::Greater => 1.0,
        }))
    });
    js_method!(intr, &target, "normalize", 0, |it, this, _args| {
        // text is kept as it is: nothing here rewrites it into a Unicode form
        let s = this_string(it, &this, "normalize")?;
        Ok(Value::Str(s))
    });
    js_method!(intr, &target, "replace", 2, |it, this, args| {
        replace_matches(it, &this, &args, false)
    });
    js_method!(intr, &target, "replaceAll", 2, |it, this, args| {
        replace_matches(it, &this, &args, true)
    });
    js_method!(intr, &target, "match", 1, |it, this, args| {
        match_string(it, &this, &args)
    });
    js_method!(intr, &target, "search", 1, |it, this, args| {
        let s = this_string(it, &this, "search")?;
        if let Some(v) = via_regexp(it, &arg(&args, 0), WK_SEARCH, vec![Value::Str(s.clone())])? {
            return Ok(v);
        }
        let search = it.to_string(&arg(&args, 0))?;
        Ok(Value::Num(match s.find(&search) {
            Some(byte) => cp_count(&s, byte) as f64,
            None => -1.0,
        }))
    });
    js_method!(intr, &target, "matchAll", 1, |it, this, args| {
        let s = this_string(it, &this, "matchAll")?;
        if let Some(v) = via_regexp(
            it,
            &arg(&args, 0),
            WK_MATCH_ALL,
            vec![Value::Str(s.clone())],
        )? {
            return Ok(v);
        }
        // only a regular expression can be given here
        let pattern = arg(&args, 0);
        let what = it.describe(&pattern);
        Err(it.type_error(format!(
            "String.prototype.matchAll requires a global RegExp, not {what}"
        )))
    });
    js_method!(intr, &target, "split", 2, |it, this, args| {
        let s = this_string(it, &this, "split")?;
        let limit = match args.get(1) {
            None | Some(Value::Undefined) => u32::MAX,
            Some(v) => it.to_uint32(v)?,
        };
        // a regular expression separates on its own terms, captures in
        if let Some(v) = via_regexp(
            it,
            &arg(&args, 0),
            WK_SPLIT,
            vec![Value::Str(s.clone()), Value::Num(f64::from(limit))],
        )? {
            return Ok(v);
        }
        let separator = match args.first() {
            None | Some(Value::Undefined) => {
                return Ok(Value::Array(crate::interp::Array::new(vec![Value::Str(s)])))
            }
            Some(v) => it.to_string(v)?,
        };
        let parts: Vec<Value> = if limit == 0 {
            Vec::new()
        } else if separator.is_empty() {
            s.chars()
                .take(limit as usize)
                .map(|c| Value::Str(c.to_string()))
                .collect()
        } else {
            s.split(&separator)
                .take(limit as usize)
                .map(|p| Value::Str(p.to_string()))
                .collect()
        };
        Ok(Value::Array(crate::interp::Array::new(parts)))
    });
    // Annex B: the HTML wrappers
    for (name, tag, arg_name) in [
        ("anchor", "a", "name"),
        ("fontcolor", "font", "color"),
        ("fontsize", "font", "size"),
        ("link", "a", "href"),
    ] {
        proto_method!(intr, &target, name, 1, |it, this, args| {
            let s = this_string(it, &this, name)?;
            let v = it.to_string(&arg(&args, 0))?;
            Ok(Value::Str(format!(
                "<{tag} {arg_name}=\"{}\">{s}</{tag}>",
                v.replace('"', "&quot;")
            )))
        });
    }
    for (name, tag) in [
        ("big", "big"),
        ("blink", "blink"),
        ("bold", "b"),
        ("fixed", "tt"),
        ("italics", "i"),
        ("small", "small"),
        ("strike", "strike"),
        ("sub", "sub"),
        ("sup", "sup"),
    ] {
        proto_method!(intr, &target, name, 0, |it, this, _args| {
            let s = this_string(it, &this, name)?;
            Ok(Value::Str(format!("<{tag}>{s}</{tag}>")))
        });
    }
    sym_method!(
        intr,
        &target,
        WK_ITERATOR,
        "[Symbol.iterator]",
        0,
        |it, this, _args| {
            let s = this_string(it, &this, "[Symbol.iterator]")?;
            let proto = it.intr.string_iter_proto.clone();
            Ok(new_iterator(
                &proto,
                IterKind::String,
                Value::Str(s),
                Vec::new(),
            ))
        }
    );
    let iter = Value::Object(intr.string_iter_proto.clone());
    js_method!(intr, &iter, "next", 0, |it, this, _args| {
        string_iterator_next(it, &this)
    });
}

pub(crate) fn install(intr: &mut Intrinsics) {
    constructor(intr);
    uri_functions(intr);
    prototype(intr);
}

// @@END@@
