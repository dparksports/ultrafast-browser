//! Hand-rolled JavaScript interpreter for the ES2020 grammar: lexer,
//! recursive-descent parser, tree-walking evaluator with closures, objects
//! on prototype chains, accessors, classes, try/catch. DOM bindings are
//! injected by the host via `Interp::set_dom_hooks`.
//!
//! The parser reads the whole grammar. What the evaluator cannot run yet is
//! listed in `interp`'s module notes: each of it parses, and is a runtime
//! error naming the feature instead.
//!
//! Values and the evaluator are in `interp`; properties in `object` and
//! `props`; numbers as text in `number`; the built-ins in `intrinsics` and
//! the `builtins_*` modules.

pub mod builtins_array;
pub mod builtins_collection;
pub mod builtins_core;
pub mod builtins_date;
pub mod builtins_error;
pub mod builtins_json;
pub mod builtins_number;
pub mod builtins_object;
pub mod builtins_regexp;
pub mod builtins_string;
pub mod builtins_symbol;
pub mod interp;
pub mod intrinsics;
pub mod lexer;
/// Number formatting and parsing. `toFixed`, `toPrecision`,
/// `toExponential` and radix formatting await the `Number.prototype`
/// module, which is installed in a later step of this change: the allow
/// covers them without sprinkling the file.
#[allow(dead_code)]
pub mod number;
pub mod object;
pub mod parser;
pub mod props;
pub mod regexp;

pub use interp::{
    strict_eq, Array, Class, Closure, DomMemberFn, DomSetMemberFn, Function, Interp, NativeFn,
    NativeVal, Obj, Object, Value, INVALID_STRING_LENGTH, MAX_STRING_LEN,
};
pub use lexer::{Tok, Token};
pub use number::fmt_num;
pub use object::SymbolVal;
pub use parser::{parse, parse_module, Expr, FuncDef, Prop, Stmt};

use interp::push_str_limited;
use std::rc::Rc;

/// Install standard globals: the constructors, statics and well-known
/// objects the intrinsics made (Array, String, Error, ...), Math, console,
/// parseInt/parseFloat, isNaN, and setTimeout/alert (host-provided stubs
/// the shell overrides). Every string a script can build here respects the
/// interpreter's length limit.
pub fn install_builtins(it: &mut Interp) {
    let g = it.global.clone();

    // what `Intrinsics::build` made: each constructor bound to the global
    // name it owns
    for (name, v) in std::mem::take(&mut it.intr.globals) {
        g.declare(name, v);
    }

    // console
    let console = Object::default();
    let log: NativeFn = Rc::new(|it, args| {
        let line = it.joined(&args, " ")?;
        it.output.push(line.clone());
        eprintln!("[js] {line}");
        Ok(Value::Undefined)
    });
    console.borrow_mut().set(
        "log",
        Value::Native(Rc::new(NativeVal {
            name: "log".into(),
            f: log.clone(),
        })),
    );
    console.borrow_mut().set(
        "error",
        Value::Native(Rc::new(NativeVal {
            name: "error".into(),
            f: Rc::new(|it, args| {
                let line = it.joined(&args, " ")?;
                it.output.push(format!("ERR {line}"));
                eprintln!("[js:err] {line}");
                Ok(Value::Undefined)
            }),
        })),
    );
    g.declare("console", Value::Object(console));

    // Math
    let math = Object::default();
    macro_rules! math_fn {
        ($name:literal, $f:expr) => {
            math.borrow_mut().set(
                $name,
                Value::Native(Rc::new(NativeVal {
                    name: $name.into(),
                    f: Rc::new(move |_it, args| {
                        let f: fn(f64) -> f64 = $f;
                        Ok(Value::Num(f(args
                            .first()
                            .map(|v| v.num())
                            .unwrap_or(f64::NAN))))
                    }),
                })),
            );
        };
    }
    math_fn!("floor", f64::floor);
    math_fn!("ceil", f64::ceil);
    math_fn!("round", f64::round);
    math_fn!("abs", f64::abs);
    math_fn!("sqrt", f64::sqrt);
    math_fn!("trunc", f64::trunc);
    math.borrow_mut().set(
        "pow",
        Value::Native(Rc::new(NativeVal {
            name: "pow".into(),
            f: Rc::new(move |_it, args| {
                let a = args.first().map(|v| v.num()).unwrap_or(f64::NAN);
                let b = args.get(1).map(|v| v.num()).unwrap_or(f64::NAN);
                Ok(Value::Num(interp::js_pow(a, b)))
            }),
        })),
    );
    math.borrow_mut().set(
        "min",
        Value::Native(Rc::new(NativeVal {
            name: "min".into(),
            f: Rc::new(|_it, args| {
                let m = args.iter().map(|v| v.num()).fold(f64::INFINITY, f64::min);
                Ok(Value::Num(m))
            }),
        })),
    );
    math.borrow_mut().set(
        "max",
        Value::Native(Rc::new(NativeVal {
            name: "max".into(),
            f: Rc::new(|_it, args| {
                let m = args
                    .iter()
                    .map(|v| v.num())
                    .fold(f64::NEG_INFINITY, f64::max);
                Ok(Value::Num(m))
            }),
        })),
    );
    math.borrow_mut().set(
        "random",
        Value::Native(Rc::new(NativeVal {
            name: "random".into(),
            f: Rc::new(|_it, _args| Ok(Value::Num(rand_unit()))),
        })),
    );
    math.borrow_mut()
        .set("PI", Value::Num(std::f64::consts::PI));
    g.declare("Math", Value::Object(math));

    // globals
    g.declare(
        "parseInt",
        Value::Native(Rc::new(NativeVal {
            name: "parseInt".into(),
            f: Rc::new(|it, args| {
                let s = it.arg_str(&args, 0)?;
                // ToInt32-ish: no radix (or `undefined`) is 0 = "auto"
                let radix = it.to_number(args.get(1).unwrap_or(&Value::Undefined))? as i32;
                Ok(Value::Num(number::parse_int(&s, radix)))
            }),
        })),
    );
    g.declare(
        "parseFloat",
        Value::Native(Rc::new(NativeVal {
            name: "parseFloat".into(),
            f: Rc::new(|it, args| {
                let s = it.arg_str(&args, 0)?;
                Ok(Value::Num(number::parse_float(&s)))
            }),
        })),
    );
    g.declare(
        "isNaN",
        Value::Native(Rc::new(NativeVal {
            name: "isNaN".into(),
            f: Rc::new(|it, args| {
                let n = it.to_number(args.first().unwrap_or(&Value::Undefined))?;
                Ok(Value::Bool(n.is_nan()))
            }),
        })),
    );
    // until `builtins_number` exists, `Number` and `Boolean` are plain
    // functions: callable, and constructible into boxes the engine reads
    g.declare(
        "Number",
        Value::Native(Rc::new(NativeVal {
            name: "Number".into(),
            f: Rc::new(|it, args| {
                let n = it.to_number(args.first().unwrap_or(&Value::Num(0.0)))?;
                Ok(Value::Num(n))
            }),
        })),
    );
    g.declare(
        "Boolean",
        Value::Native(Rc::new(NativeVal {
            name: "Boolean".into(),
            f: Rc::new(|_it, args| {
                let b = args.first().map(|v| v.truthy()).unwrap_or(false);
                Ok(Value::Bool(b))
            }),
        })),
    );

    g.declare("NaN", Value::Num(f64::NAN));
    g.declare("Infinity", Value::Num(f64::INFINITY));
    // `undefined` is an ordinary global property, not a keyword
    g.declare("undefined", Value::Undefined);

    // JSON
    let json = Object::default();
    json.borrow_mut().set(
        "parse",
        Value::Native(Rc::new(NativeVal {
            name: "parse".into(),
            f: Rc::new(|it, args| {
                let s = it.arg_str(&args, 0)?;
                json_parse(&s)
            }),
        })),
    );
    json.borrow_mut().set(
        "stringify",
        Value::Native(Rc::new(NativeVal {
            name: "stringify".into(),
            // fallible: a cyclic structure is an error, not a crash
            f: Rc::new(|it, args| {
                let v = args.first().cloned().unwrap_or(Value::Undefined);
                let mut out = String::new();
                json_stringify_value(&v, &mut out, 0, it.max_string_len()).map(|_| Value::Str(out))
            }),
        })),
    );
    g.declare("JSON", Value::Object(json));

    // timers: host (shell) overrides these with real implementations
    g.declare(
        "setTimeout",
        Value::Native(Rc::new(NativeVal {
            name: "setTimeout".into(),
            f: Rc::new(|_it, _args| Err("setTimeout requires host support".into())),
        })),
    );
    g.declare(
        "alert",
        Value::Native(Rc::new(NativeVal {
            name: "alert".into(),
            f: Rc::new(|it, args| {
                let msg = it.arg_str(&args, 0)?;
                it.output.push(format!("alert: {msg}"));
                Ok(Value::Undefined)
            }),
        })),
    );
}

fn rand_unit() -> f64 {
    // xorshift from a time seed — deterministic-ish is fine for a toy engine
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut x = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ d.as_secs())
        .unwrap_or(0x9E3779B97F4A7C15);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    (x % 1_000_000) as f64 / 1_000_000.0
}

// ---------------------------------------------------------------- tests

pub fn run(src: &str) -> Result<Value, String> {
    let stmts = parse(src)?;
    let mut it = Interp::new();
    install_builtins(&mut it);
    it.run(&stmts)
}

/// Run `f` on a thread with room for the evaluator's frames: a debug
/// build needs tens of MB of native stack at its nesting and recursion
/// limits.
#[cfg(test)]
fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[cfg(test)]
fn num(src: &str) -> f64 {
    match run(src) {
        Ok(Value::Num(n)) => n,
        other => panic!("expected number from {src:?}, got {other:?}"),
    }
}

#[cfg(test)]
fn str_of(src: &str) -> String {
    match run(src) {
        Ok(Value::Str(s)) => s,
        other => panic!("expected string from {src:?}, got {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic() {
        assert_eq!(num("1 + 2 * 3"), 7.0);
        assert_eq!(num("(1 + 2) * 3"), 9.0);
        assert_eq!(num("10 / 4"), 2.5);
        assert_eq!(num("10 % 3"), 1.0);
        assert_eq!(num("-5 + 2"), -3.0);
        assert_eq!(num("2 * 3 + 4"), 10.0);
    }

    #[test]
    fn strings() {
        assert_eq!(str_of("'a' + 'b' + 'c'"), "abc");
        assert_eq!(str_of("\"hi\" + 5"), "hi5");
        assert_eq!(str_of("'Hello'.toUpperCase()"), "HELLO");
        assert_eq!(str_of("'  x  '.trim()"), "x");
        assert_eq!(str_of("'a,b,c'.split(',').join('-')"), "a-b-c");
        assert_eq!(str_of("'hello'.slice(1, 3)"), "el");
        assert_eq!(str_of("'hello'.charAt(1)"), "e");
        assert_eq!(num("'hello'.length"), 5.0);
        assert_eq!(num("'hello'.indexOf('llo')"), 2.0);
        assert_eq!(str_of("'aaa'.replace('a', 'b')"), "baa");
    }

    #[test]
    fn vars_and_scopes() {
        assert_eq!(num("var x = 5; let y = x * 2; y + 1"), 11.0);
        assert_eq!(
            num("var a = 1;
                 function f() { var a = 2; return a; }
                 f() + a"),
            3.0
        );
        assert_eq!(
            num("var c = 0; function inc() { c += 1; return c; } inc(); inc(); inc()"),
            3.0
        );
    }

    #[test]
    fn closures_and_counters() {
        let v = run("function makeCounter() {
                 var n = 0;
                 return function () { n += 1; return n; };
             }
             var c1 = makeCounter();
             var c2 = makeCounter();
             c1(); c1(); c1();
             c2();
             c1() + c2()")
        .unwrap();
        // c1 called 3 times => 3; then c2 => 1; then c1() => 4; c2() => 2; sum 6.
        assert_eq!(v, Value::Num(6.0));
    }

    #[test]
    fn control_flow() {
        assert_eq!(
            num("var t = 0; for (var i = 0; i < 5; i++) { if (i === 2) continue; if (i === 4) break; t += i; } t"),
            1.0 + 3.0
        );
        assert_eq!(
            num("var n = 10, f = 1; while (n > 1) { f *= n; n -= 1; } f"),
            3628800.0
        );
        assert_eq!(num("true ? 1 : 2"), 1.0);
        assert_eq!(num("false ? 1 : 2"), 2.0);
    }

    #[test]
    fn logical_ops() {
        assert_eq!(num("0 || 42"), 42.0);
        assert_eq!(num("7 && 3"), 3.0);
        assert!(matches!(run("null || 'x'"), Ok(Value::Str(s)) if s == "x"));
    }

    #[test]
    fn equality_kinds() {
        assert!(matches!(run("1 == '1'"), Ok(Value::Bool(true))));
        assert!(matches!(run("1 === '1'"), Ok(Value::Bool(false))));
        assert!(matches!(run("null == undefined"), Ok(Value::Bool(true))));
        assert!(matches!(run("null === undefined"), Ok(Value::Bool(false))));
        assert!(matches!(run("NaN === NaN"), Ok(Value::Bool(false))));
    }

    #[test]
    fn arrays() {
        assert_eq!(
            num("var a = [1, 2, 3]; a.push(4); a[0] + a[3] + a.length"),
            1.0 + 4.0 + 4.0
        );
        assert_eq!(num("var a = [10, 20, 30]; a.pop(); a[1]"), 20.0);
        assert_eq!(str_of("[1, 2, 3].join('+')"), "1+2+3");
        assert_eq!(num("[5, 1, 8].indexOf(8)"), 2.0);
        assert_eq!(num("[1,2,3,4].slice(1,3).length"), 2.0);
        assert_eq!(
            num("var s = 0; var a = [1,2,3]; for (var i = 0; i < a.length; i++) s += a[i]; s"),
            6.0
        );
    }

    #[test]
    fn objects() {
        assert_eq!(num("var o = {x: 10, y: 32}; o.x + o['y']"), 42.0);
        assert_eq!(num("var o = {}; o.count = 7; o.count * 6"), 42.0);
        assert_eq!(str_of("var o = {name: 'uf'}; o.name"), "uf");
        assert_eq!(
            num("var o = {add: function (a, b) { return a + b; }};
                 o.add(20, 22)"),
            42.0
        );
        assert_eq!(
            num("var o = {n: 5, double: function () { return this.n * 2; }};
                 o.double()"),
            10.0
        );
    }

    #[test]
    fn typeof_and_unary() {
        assert!(matches!(run("typeof 5"), Ok(Value::Str(s)) if s == "number"));
        assert!(matches!(run("typeof 'x'"), Ok(Value::Str(s)) if s == "string"));
        assert!(matches!(run("typeof undefined_var_xyz"), Ok(Value::Str(s)) if s == "undefined"));
        assert!(matches!(run("typeof [1]"), Ok(Value::Str(s)) if s == "object"));
        assert!(matches!(run("typeof function f(){}"), Ok(Value::Str(s)) if s == "function"));
        assert_eq!(num("var i = 5; i++; i"), 6.0);
        assert_eq!(num("var i = 5; ++i * 2"), 12.0);
    }

    #[test]
    fn try_catch() {
        assert_eq!(
            num("var r = 0;
                 try { throw 'boom'; r = 1; } catch (e) { r = 42; }
                 r"),
            42.0
        );
        assert_eq!(
            num("var r = 0;
                 try { r = JSON_NOPE.x; } catch (e) { r = 1; } finally { r += 10; }
                 r"),
            11.0
        );
    }

    #[test]
    fn math_builtins() {
        assert_eq!(num("Math.floor(3.7)"), 3.0);
        assert_eq!(num("Math.max(1, 9, 4)"), 9.0);
        assert_eq!(num("Math.abs(-5)"), 5.0);
        assert!(matches!(run("Math.random()"), Ok(Value::Num(n)) if (0.0..1.0).contains(&n)));
        assert_eq!(num("parseInt('42px')"), 42.0);
        assert_eq!(num("parseFloat('3.5rem')"), 3.5);
        assert_eq!(str_of("String(99)"), "99");
        assert_eq!(num("Number('12') + 1"), 13.0);
    }

    #[test]
    fn recursion_fib() {
        assert_eq!(
            num("function fib(n) {
                     if (n < 2) return n;
                     return fib(n - 1) + fib(n - 2);
                 }
                 fib(15)"),
            610.0
        );
    }

    #[test]
    fn undefined_and_null() {
        assert!(matches!(run("var x; x"), Ok(Value::Undefined)));
        assert!(matches!(run("var o = {}; o.nope"), Ok(Value::Undefined)));
        assert!(num("var x; x + 1").is_nan());
    }

    #[test]
    fn async_await_parse_and_run() {
        // async functions execute synchronously; await unwraps the value
        assert_eq!(num("async function f() { return 41; } f() + 1"), 42.0);
        assert_eq!(num("async function f() { return 41; } await f() + 1"), 42.0);
        assert_eq!(
            str_of("async function g() { return 'ok'; } String(await g())"),
            "ok"
        );
        // async stays usable as an identifier outside declarations
        assert_eq!(num("var async = 5; async + 1"), 6.0);

        // the flag belongs to the function it prefixes, not to one nested inside
        let stmts = parse("async function outer() { function inner() {} }").unwrap();
        let Stmt::Func(outer) = &stmts[0] else {
            panic!("expected a function declaration");
        };
        assert!(outer.is_async);
        let Stmt::Func(inner) = &outer.body[0] else {
            panic!("expected a nested function declaration");
        };
        assert!(!inner.is_async);
    }
}

/// Nesting limit for JSON values; deeper input is an error, not a crash.
const MAX_JSON_DEPTH: usize = 200;

/// JSON.parse / JSON.stringify (recursive, no reviver/indent options).
fn json_parse(text: &str) -> Result<Value, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pos = 0usize;
    let v = json_value(&chars, &mut pos, 0)?;
    json_skip_ws(&chars, &mut pos);
    if pos != chars.len() {
        return Err("trailing characters in JSON".into());
    }
    Ok(v)
}

fn json_skip_ws(c: &[char], pos: &mut usize) {
    while *pos < c.len() && c[*pos].is_whitespace() {
        *pos += 1;
    }
}

fn json_value(c: &[char], pos: &mut usize, depth: usize) -> Result<Value, String> {
    if depth > MAX_JSON_DEPTH {
        return Err("nesting too deep".into());
    }
    json_skip_ws(c, pos);
    match c.get(*pos) {
        Some('{') => {
            *pos += 1;
            let o = Object::default();
            json_skip_ws(c, pos);
            if c.get(*pos) == Some(&'}') {
                *pos += 1;
                return Ok(Value::Object(o));
            }
            loop {
                json_skip_ws(c, pos);
                let key = match json_value(c, pos, depth + 1)? {
                    Value::Str(s) => s,
                    _ => return Err("object keys must be strings".into()),
                };
                json_skip_ws(c, pos);
                if c.get(*pos) != Some(&':') {
                    return Err("expected ':'".into());
                }
                *pos += 1;
                let v = json_value(c, pos, depth + 1)?;
                o.borrow_mut().set(&key, v);
                json_skip_ws(c, pos);
                match c.get(*pos) {
                    Some(',') => {
                        *pos += 1;
                    }
                    Some('}') => {
                        *pos += 1;
                        return Ok(Value::Object(o));
                    }
                    _ => return Err("expected ',' or '}'".into()),
                }
            }
        }
        Some('[') => {
            *pos += 1;
            let a = Array::default();
            json_skip_ws(c, pos);
            if c.get(*pos) == Some(&']') {
                *pos += 1;
                return Ok(Value::Array(a));
            }
            loop {
                let v = json_value(c, pos, depth + 1)?;
                a.borrow_mut().push(v);
                json_skip_ws(c, pos);
                match c.get(*pos) {
                    Some(',') => {
                        *pos += 1;
                    }
                    Some(']') => {
                        *pos += 1;
                        return Ok(Value::Array(a));
                    }
                    _ => return Err("expected ',' or ']'".into()),
                }
            }
        }
        Some('"') => {
            *pos += 1;
            let mut s = String::new();
            loop {
                let ch = c.get(*pos).copied().ok_or("unterminated string")?;
                *pos += 1;
                match ch {
                    '"' => return Ok(Value::Str(s)),
                    '\\' => {
                        let esc = c.get(*pos).copied().ok_or("bad escape")?;
                        *pos += 1;
                        match esc {
                            'n' => s.push('\n'),
                            't' => s.push('\t'),
                            'r' => s.push('\r'),
                            'b' => s.push('\u{08}'),
                            'f' => s.push('\u{0c}'),
                            '/' => s.push('/'),
                            '\\' => s.push('\\'),
                            '"' => s.push('"'),
                            'u' => s.push(json_unicode(c, pos)?),
                            _ => return Err("bad escape".into()),
                        }
                    }
                    // raw control characters are not valid JSON
                    ctrl if (ctrl as u32) < 0x20 => {
                        return Err("control character in string".into())
                    }
                    other => s.push(other),
                }
            }
        }
        Some(_) => {
            // number / true / false / null
            let start = *pos;
            while *pos < c.len()
                && (c[*pos].is_ascii_alphanumeric()
                    || c[*pos] == '-'
                    || c[*pos] == '+'
                    || c[*pos] == '.')
            {
                *pos += 1;
            }
            let tok: String = c[start..*pos].iter().collect();
            match tok.as_str() {
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                "null" => Ok(Value::Null),
                _ => tok
                    .parse::<f64>()
                    .map(Value::Num)
                    .map_err(|_| format!("bad json token {tok:?}")),
            }
        }
        None => Err("unexpected end of json".into()),
    }
}

/// Four hex digits of a `\uXXXX` escape, starting at `pos`.
fn json_hex4(c: &[char], pos: &mut usize) -> Result<u32, String> {
    let mut v = 0u32;
    for _ in 0..4 {
        let d = c
            .get(*pos)
            .and_then(|ch| ch.to_digit(16))
            .ok_or("bad escape")?;
        v = v * 16 + d;
        *pos += 1;
    }
    Ok(v)
}

/// The `\uXXXX` escape at `pos` (just past the `u`), joining a surrogate
/// pair. A lone surrogate has no Rust `char`: it becomes U+FFFD.
fn json_unicode(c: &[char], pos: &mut usize) -> Result<char, String> {
    let unit = json_hex4(c, pos)?;
    if (0xDC00..0xE000).contains(&unit) {
        return Ok('\u{FFFD}');
    }
    if (0xD800..0xDC00).contains(&unit) {
        if c.get(*pos) == Some(&'\\') && c.get(*pos + 1) == Some(&'u') {
            let save = *pos;
            *pos += 2;
            if let Ok(low) = json_hex4(c, pos) {
                if (0xDC00..0xE000).contains(&low) {
                    let cp = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                    return char::from_u32(cp).ok_or("bad escape".into());
                }
            }
            // not a pair after all: leave the lookahead untouched
            *pos = save;
        }
        return Ok('\u{FFFD}');
    }
    char::from_u32(unit).ok_or_else(|| "bad escape".into())
}

/// Append `s` as a quoted JSON string, within the length limit.
fn json_quote(s: &str, out: &mut String, max_len: usize) -> Result<(), String> {
    push_str_limited(out, "\"", max_len)?;
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        match ch {
            '"' => push_str_limited(out, "\\\"", max_len)?,
            '\\' => push_str_limited(out, "\\\\", max_len)?,
            '\n' => push_str_limited(out, "\\n", max_len)?,
            '\t' => push_str_limited(out, "\\t", max_len)?,
            '\r' => push_str_limited(out, "\\r", max_len)?,
            '\u{08}' => push_str_limited(out, "\\b", max_len)?,
            '\u{0c}' => push_str_limited(out, "\\f", max_len)?,
            // every other control character must be escaped
            ctrl if (ctrl as u32) < 0x20 => {
                let esc = format!("\\u{:04x}", ctrl as u32);
                push_str_limited(out, &esc, max_len)?;
            }
            other => push_str_limited(out, other.encode_utf8(&mut buf), max_len)?,
        }
    }
    push_str_limited(out, "\"", max_len)
}

fn json_stringify_value(
    v: &Value,
    out: &mut String,
    depth: usize,
    max_len: usize,
) -> Result<(), String> {
    if depth > MAX_JSON_DEPTH {
        return Err("Converting circular structure to JSON".into());
    }
    match v {
        Value::Str(s) => json_quote(s, out, max_len),
        // NaN and Infinity have no JSON form
        Value::Num(n) if n.is_finite() => push_str_limited(out, &fmt_num(*n), max_len),
        Value::Num(_) => push_str_limited(out, "null", max_len),
        Value::Bool(b) => push_str_limited(out, if *b { "true" } else { "false" }, max_len),
        Value::Null | Value::Undefined => push_str_limited(out, "null", max_len),
        Value::Array(a) => {
            push_str_limited(out, "[", max_len)?;
            for (i, item) in a.borrow().iter().enumerate() {
                if i > 0 {
                    push_str_limited(out, ",", max_len)?;
                }
                json_stringify_value(item, out, depth + 1, max_len)?;
            }
            push_str_limited(out, "]", max_len)
        }
        Value::Object(o) => {
            push_str_limited(out, "{", max_len)?;
            let mut first = true;
            let o = o.borrow();
            for k in o.keys() {
                let val = match o.props.get(k) {
                    Some(val) => val,
                    None => continue,
                };
                if matches!(
                    val,
                    Value::Undefined | Value::Function(_) | Value::Native(_)
                ) {
                    continue;
                }
                if !first {
                    push_str_limited(out, ",", max_len)?;
                }
                first = false;
                json_quote(k, out, max_len)?;
                push_str_limited(out, ":", max_len)?;
                json_stringify_value(val, out, depth + 1, max_len)?;
            }
            push_str_limited(out, "}", max_len)
        }
        _ => push_str_limited(out, "null", max_len),
    }
}

pub fn json_stringify(v: &Value) -> String {
    let mut out = String::new();
    if json_stringify_value(v, &mut out, 0, usize::MAX).is_err() {
        out = "null".into();
    }
    out
}

#[cfg(test)]
mod iter2_tests {
    use super::*;

    #[test]
    fn block_scoped_let() {
        // let inside a block does NOT leak (var does)
        let v = run(
            "{ let x = 1; } { var y = 2; }\n            typeof_x = typeof x; typeof_y = typeof y; y",
        )
        .expect("run");
        let _ = v;
        // check via separate expressions:
        assert!(matches!(
            run("{ let x = 1; }\n                 typeof x"),
            Ok(Value::Str(s)) if s == "undefined"
        ));
        assert!(matches!(
            run("{ var y = 2; }\n                 y"),
            Ok(Value::Num(n)) if n == 2.0
        ));
    }

    #[test]
    fn template_literals() {
        assert_eq!(str_of("`hello ${1 + 2}`"), "hello 3");
        let name = "uf";
        assert_eq!(
            str_of(&format!("var name = '{name}'; `hi ${{name}}!`")),
            "hi uf!"
        );
        assert_eq!(num("`line1\nline2`.length"), 11.0);
    }

    #[test]
    fn arrow_functions() {
        assert_eq!(str_of("[1,2,3].map(x => x * 2).join(',')"), "2,4,6");
        assert_eq!(num("var add = (a, b) => a + b; add(20, 22)"), 42.0);
        assert_eq!(num("var f = () => { return 7; }; f()"), 7.0);
    }

    #[test]
    fn for_of_loops() {
        assert_eq!(
            num("var s = 0; for (const v of [1, 2, 3]) { s += v; } s"),
            6.0
        );
        assert_eq!(
            str_of("var out = ''; for (const ch of 'abc') out += ch; out"),
            "abc"
        );
        assert_eq!(num("var s = 0; for (x of [5, 5]) { s += x; } s"), 10.0);
    }

    #[test]
    fn default_params() {
        assert_eq!(num("function f(a, b = 10) { return a + b; } f(1)"), 11.0);
        assert_eq!(num("function f(a, b = 10) { return a + b; } f(1, 2)"), 3.0);
        assert_eq!(num("var g = (x = 3) => x * 2; g()"), 6.0);
    }

    #[test]
    fn json_round_trip() {
        assert_eq!(num("JSON.parse('{\"a\": 1, \"b\": [2, 3]}').a"), 1.0);
        assert_eq!(num("JSON.parse('{\"a\": 1, \"b\": [2, 3]}').b[1]"), 3.0);
        assert_eq!(str_of("JSON.stringify({x: 5})"), "{\"x\":5}");
        assert_eq!(str_of("JSON.stringify([1, 'a', null])"), "[1,\"a\",null]");
    }

    #[test]
    fn array_extras() {
        assert_eq!(num("[1, 2, 3, 4].filter(x => x % 2 === 0).length"), 2.0);
        assert_eq!(num("[1, 2, 3].reduce((acc, v) => acc + v, 0)"), 6.0);
        assert_eq!(num("[1, 2, 3].find(x => x > 1)"), 2.0);
        assert!(matches!(
            run("[1, 2].some(x => x === 2)"),
            Ok(Value::Bool(true))
        ));
        assert!(matches!(
            run("[1, 2].every(x => x === 2)"),
            Ok(Value::Bool(false))
        ));
        var_counter_via_for_each();
    }

    fn var_counter_via_for_each() {
        let v = run("var t = 0; [1, 2, 3].forEach(function (v, i) { t += v + i; }); t").unwrap();
        assert_eq!(v, Value::Num(9.0)); // (1+0)+(2+1)+(3+2)
    }
}

#[test]
fn scratch_parse() {
    for src in ["x => x % 2 === 0", "[1, 2, 3].map(x => x * 2)", "`a${1}b`"] {
        match crate::parser::parse(src) {
            Ok(_) => println!("OK   {src}"),
            Err(e) => println!("FAIL {src} -> {e}"),
        }
    }
}

#[test]
fn scratch_lex() {
    let t = crate::lexer::tokenize("x => x % 2 === 0").unwrap();
    println!("{:?}", t);
}

#[cfg(test)]
mod iter8_tests {
    use super::*;

    #[test]
    fn new_with_plain_function_constructor() {
        let v = run("function Point(x, y) { this.x = x; this.y = y; }
             var p = new Point(3, 4);
             p.x + p.y")
        .unwrap();
        assert_eq!(v, Value::Num(7.0));
    }

    #[test]
    fn class_syntax_construction_and_methods() {
        let v = run("class Point {
                 constructor(x, y) { this.x = x; this.y = y; }
                 sum() { return this.x + this.y; }
             }
             var p = new Point(3, 4);
             p.sum()")
        .unwrap();
        assert_eq!(v, Value::Num(7.0));
    }

    #[test]
    fn class_static_methods() {
        let v = run("class Math2 {
                 static double(n) { return n * 2; }
             }
             Math2.double(21)")
        .unwrap();
        assert_eq!(v, Value::Num(42.0));
    }

    #[test]
    fn object_destructuring() {
        let v = run("const {a, b} = {a: 1, b: 2}; a + b").unwrap();
        assert_eq!(v, Value::Num(3.0));
    }

    #[test]
    fn array_destructuring() {
        let v = run("const [x, y] = [10, 20]; y - x").unwrap();
        assert_eq!(v, Value::Num(10.0));
    }
}

#[cfg(test)]
mod harden_tests {
    use super::*;

    /// The error `src` fails with.
    fn err_of(src: &str) -> String {
        run(src).expect_err(src)
    }

    /// The error `src` fails to parse with (None when it parses).
    fn parse_err(src: &str) -> Option<String> {
        parse(src).err()
    }

    // 1: `return` inside a loop keeps its value
    #[test]
    fn return_value_survives_loops() {
        assert_eq!(num("function f() { for (;;) { return 42; } } f()"), 42.0);
        assert_eq!(
            num("function f() { while (true) { return 42; } } f()"),
            42.0
        );
        assert_eq!(
            num("function f() { for (var x of [1, 2, 3]) { return x + 40; } } f()"),
            41.0
        );
        assert_eq!(
            num("function f() { do { return 7; } while (true); } f()"),
            7.0
        );
    }

    // 2: a catch block without a binding still catches
    #[test]
    fn catch_without_binding_still_catches() {
        assert_eq!(
            num("var r = 0; try { throw 'boom'; r = 1; } catch { r = 42; } r"),
            42.0
        );
        assert_eq!(
            num("var r = 0; try { null.x; r = 1; } catch { r = 7; } r"),
            7.0
        );
        // a binding still receives the thrown value
        assert_eq!(
            str_of("var m = ''; try { throw 'boom'; } catch (e) { m = e; } m"),
            "boom"
        );
    }

    // 3: finally always runs
    #[test]
    fn finally_always_runs() {
        // the catch block throws: finally runs, then the error escapes
        assert_eq!(
            str_of("var m = ''; try { try { throw 'inner'; } catch (e) { throw 'from-catch'; } finally { m += 'F'; } } catch (e) { m += ':' + e; } m"),
            "F:from-catch"
        );
        // an uncaught error: finally runs before it propagates
        assert_eq!(
            num("var r = 0; try { try { r = 1; throw 'x'; } finally { r += 10; } } catch (e) { r += 100; } r"),
            111.0
        );
        // normal completion keeps its value and flow
        assert_eq!(
            num("function f() { try { return 1; } finally { var x = 2; } } f()"),
            1.0
        );
        assert_eq!(
            num("var r = 0; for (var i = 0; i < 3; i++) { try { if (i === 1) continue; r += 10; } finally { r += 1; } } r"),
            23.0
        );
        // an abrupt completion inside finally wins
        assert_eq!(
            num("function f() { try { return 1; } finally { return 2; } } f()"),
            2.0
        );
    }

    // 4: JSON escapes
    #[test]
    fn json_parse_decodes_escapes() {
        // (JSON text, the string JSON.parse must produce)
        let cases = [
            (r#""\u0041""#, "A"),
            (r#""\u00e9""#, "é"),
            (r#""😀""#, "😀"),
            (r#""\b\f\/\\\"""#, "\u{08}\u{0c}/\\\""),
            (r#""line\nnext\ttab\r""#, "line\nnext\ttab\r"),
        ];
        for (json, want) in cases {
            // Rust's Debug string is a valid JS string literal for ASCII
            let src = format!("JSON.parse({:?})", json);
            assert_eq!(str_of(&src), want, "parsing {json}");
        }
        // raw control characters are not valid JSON
        assert_eq!(
            run("JSON.parse('\"a\\tb\"')"),
            Err("control character in string".into())
        );
        assert_eq!(run("JSON.parse('\"\\\\u12\"')"), Err("bad escape".into()));
    }

    #[test]
    fn json_stringify_emits_valid_json() {
        // control characters are escaped, in values and in keys
        let obj = {
            let mut o = Obj::default();
            o.set("k\u{1}", Value::Str("a\u{1}b\"c\\".into()));
            Object::new(o)
        };
        assert_eq!(
            json_stringify(&Value::Object(obj)),
            "{\"k\\u0001\":\"a\\u0001b\\\"c\\\\\"}"
        );
        // keys keep insertion order
        assert_eq!(
            str_of("var o = {b: 1, a: 2}; JSON.stringify(o)"),
            "{\"b\":1,\"a\":2}"
        );
        // NaN and Infinity have no JSON form
        assert_eq!(
            str_of("JSON.stringify([NaN, Infinity, -Infinity])"),
            "[null,null,null]"
        );
        // what stringify emits, parse reads back
        assert_eq!(
            str_of("var o = {k: JSON.parse('\"\\\\u0001\"')}; JSON.stringify(o)"),
            "{\"k\":\"\\u0001\"}"
        );
        assert_eq!(
            str_of("JSON.parse(JSON.stringify({s: 'a\\nb', t: ['x', null]})).s"),
            "a\nb"
        );
        // a cyclic structure is an error, not a crash
        assert_eq!(
            err_of("var a = []; a[0] = a; JSON.stringify(a)"),
            "Converting circular structure to JSON"
        );
    }

    // 5: unary plus converts to a number
    #[test]
    fn unary_plus_converts_to_number() {
        assert_eq!(num("+'42'"), 42.0);
        assert_eq!(num("var s = '7'; +s + 1"), 8.0);
        assert_eq!(num("+true"), 1.0);
        assert!(num("+ 'nope'").is_nan());
        assert!(matches!(
            run("typeof +'x'"),
            Ok(Value::Str(s)) if s == "number"
        ));
    }

    // 6: a template made only of interpolations is still a string
    #[test]
    fn template_of_only_interpolations_is_a_string() {
        assert_eq!(str_of("`${5}`"), "5");
        assert_eq!(str_of("`${1 + 1}${2}`"), "22");
        assert_eq!(str_of("`${{}}`"), "[object Object]");
        assert_eq!(str_of("var n = null; `${n}`"), "null");
    }

    // 7: array methods let callback exceptions escape
    #[test]
    fn array_callbacks_propagate_errors() {
        let boom = "function (x) { if (x === 1) throw 'boom'; return x; }";
        for m in [
            "map", "filter", "forEach", "find", "some", "every", "reduce",
        ] {
            let src = format!("[1, 2, 3].{m}({boom})");
            assert_eq!(run(&src), Err("boom".into()), "{m}");
        }
        // a callback that mutates the array must not break the iteration
        assert_eq!(
            num("var a = [1, 2, 3]; a.map(function (x) { a.push(x); return x; }).length"),
            3.0
        );
    }

    // 8: function declarations are hoisted to the top of their scope
    #[test]
    fn function_declarations_hoist() {
        assert_eq!(num("f(); function f() { return 1; } f()"), 1.0);
        assert_eq!(
            num("function g() { return h() + 1; function h() { return 41; } } g()"),
            42.0
        );
        // nested blocks hoist only within their block
        assert_eq!(
            num("var r = 0; { h(); function h() { r = 5; } } (typeof h === 'undefined') ? r : -1"),
            5.0
        );
        // the declaration statement never undoes an assignment
        assert_eq!(
            num("var f = function () { return 1; }; function f() { return 2; } f()"),
            1.0
        );
        assert_eq!(
            num("function f() { return 1; } f = function () { return 3; }; function f() { return 2; } f()"),
            3.0
        );
    }

    // 9: reserved words
    #[test]
    fn reserved_words_are_keywords() {
        let toks = crate::lexer::tokenize(
            "in instanceof delete void do switch case default with debugger enum export import super",
        )
        .unwrap();
        assert!(toks[..14].iter().all(|t| matches!(t, Tok::Keyword(_))));
        assert_eq!(toks[14], Tok::Eof);
        // they stay usable as property names
        assert_eq!(
            num("var o = {default: 1, case: 2, in: 3, delete: 4}; o.default + o.case + o['in'] + o.delete"),
            10.0
        );
        assert_eq!(
            num("class K { default() { return 3; } static case() { return 4; } } new K().default() + K.case()"),
            7.0
        );
        assert_eq!(
            num("var {default: d, case: c} = {default: 5, case: 6}; d + c"),
            11.0
        );
    }

    // 9b: what used to be rejected at parse time. Reserved words still are;
    //     `import`/`export` and `debugger` now parse and are reported (or
    //     run) when they are reached.
    #[test]
    fn reserved_words_stay_errors_where_no_grammar_has_them() {
        for kw in ["with", "debugger", "enum", "export", "import", "super"] {
            // no operand may be a reserved word
            let err = parse_err(&format!("var x = {kw};")).unwrap_or_default();
            assert!(
                err.starts_with("line 1, col 9: unexpected"),
                "{kw} as an operand: {err}"
            );
            // `with`/`export`/`import`/`super` alone are incomplete
            if !matches!(kw, "debugger") {
                assert!(parse_err(kw).is_some(), "{kw} alone");
            }
        }
        // `debugger` is a statement
        assert!(parse("debugger;").is_ok());
        assert!(parse("debugger").is_ok());
    }

    #[test]
    fn unsupported_constructs_are_runtime_errors_not_parse_errors() {
        // ES modules parse at the top level of a script; running them says so
        assert!(parse("import x from 'y';").is_ok());
        assert_eq!(
            run("import x from 'y';"),
            Err("ES modules are not supported yet".into())
        );
        assert_eq!(
            run("import { a as b } from 'm';"),
            Err("ES modules are not supported yet".into())
        );
        assert_eq!(
            run("export const x = 1;"),
            Err("ES modules are not supported yet".into())
        );
        // ...but not inside a block
        assert!(parse("{ import x from 'y'; }").is_err());
        // `with` parses (it is strict-mode-only that is an error) and is
        // reported when it runs
        assert!(parse("with (o) { x; }").is_ok());
        assert_eq!(
            run("with (o) { x; }"),
            Err("`with` statements are not supported yet".into())
        );
        // a regex literal is a regex now
        assert!(parse("var r = /ab+c/gi;").is_ok());
        assert!(matches!(run("/ab+c/gi;"), Ok(Value::RegExp(_))));
        // for-in parses and runs
        assert_eq!(
            str_of("var o = {a: 1, b: 2}; var s = ''; for (var k in o) { s += k; } s"),
            "ab"
        );
    }

    #[test]
    fn do_while_and_switch() {
        assert_eq!(num("var i = 0; do { i++; } while (i < 3); i"), 3.0);
        // the body runs once before the condition
        assert_eq!(
            num("var i = 0, n = 0; do { n++; i++; } while (i < 0); n"),
            1.0
        );
        assert_eq!(
            num("var i = 0, s = 0; do { i++; if (i % 2) continue; s += i; } while (i < 6); s"),
            12.0
        );
        // fall-through from the matching case; `break` stops it
        assert_eq!(
            str_of("var r = ''; switch (2) { case 1: r += 'a'; case 2: r += 'b'; case 3: r += 'c'; break; case 4: r += 'd'; } r"),
            "bc"
        );
        // default keeps its place, and later cases are still tested first
        assert_eq!(
            str_of("var r = ''; switch (9) { case 1: r += 'a'; default: r += 'D'; case 2: r += 'b'; } r"),
            "Db"
        );
        assert_eq!(
            num("var n = 0; switch ('b') { case 'a': n = 1; break; default: n = 2; break; case 'b': n = 3; break; } n"),
            3.0
        );
        assert_eq!(
            str_of("var r = 'x'; switch (9) { case 1: r = 'y'; } r"),
            "x"
        );
        // matching is strict
        assert_eq!(
            str_of("var r = 'no'; switch ('1') { case 1: r = 'loose'; break; default: r = 'strict'; } r"),
            "strict"
        );
        // break/continue/return pass through to the enclosing loop or function
        assert_eq!(
            num("var s = 0; for (var i = 0; i < 3; i++) { switch (i) { case 1: continue; } s += i; } s"),
            2.0
        );
        assert_eq!(
            str_of("function f(x) { switch (x) { case 1: return 'one'; default: return 'other'; } } f(1) + f(9)"),
            "oneother"
        );
    }

    #[test]
    fn void_delete_and_in() {
        assert!(matches!(run("void 0"), Ok(Value::Undefined)));
        assert!(matches!(
            run("var o = {}; o.a = void 'x'; typeof o.a"),
            Ok(Value::Str(s)) if s == "undefined"
        ));
        // delete removes an own property and returns true
        assert_eq!(
            str_of("var o = {a: 1, b: 2}; var r = delete o.a; '' + r + (typeof o.a) + ('a' in o) + ('b' in o)"),
            "trueundefinedfalsetrue"
        );
        assert_eq!(
            str_of("var a = [1, 2]; delete a[0]; '' + a.length + a[0]"),
            "2undefined"
        );
        // a non-member operand is just evaluated, and yields true
        assert_eq!(str_of("var x = 1; '' + delete x + x"), "true1");
        // `in` looks up properties and array indices, along the prototype chain
        assert_eq!(
            num("var o = {a: 1}; ('a' in o) + ('b' in o) + ('toString' in o)"),
            2.0
        );
        assert_eq!(num("var a = [7]; (0 in a) + (1 in a)"), 1.0);
        assert_eq!(
            err_of("'a' in 5"),
            "Cannot use 'in' operator to search for 'a' in 5"
        );
        // same precedence tier as the relational operators
        assert!(matches!(
            run("var o = {a: 1}; ('a' in o) === true"),
            Ok(Value::Bool(true))
        ));
    }

    #[test]
    fn instanceof_checks_the_constructor() {
        assert_eq!(
            num("function C() {} var o = new C(); (o instanceof C) ? 1 : 0"),
            1.0
        );
        assert!(matches!(
            run("function C() {} ({}) instanceof C"),
            Ok(Value::Bool(false))
        ));
        assert!(matches!(
            run("function C() {} 5 instanceof C"),
            Ok(Value::Bool(false))
        ));
        assert!(matches!(
            run("class A {} new A() instanceof A"),
            Ok(Value::Bool(true))
        ));
        assert!(matches!(
            run("class A {} class B {} new A() instanceof B"),
            Ok(Value::Bool(false))
        ));
        // a constructor declared further down the body is hoisted
        assert!(matches!(
            run("function f() { var o = new C(); return o instanceof C; function C() {} } f()"),
            Ok(Value::Bool(true))
        ));
        // never evaluates to its left operand
        assert!(matches!(
            run("function g(x) { return x instanceof g; } g({})"),
            Ok(Value::Bool(false))
        ));
        assert_eq!(
            err_of("function C() {} ({}) instanceof 5"),
            "Right-hand side of 'instanceof' is not callable"
        );
    }

    // 10: nesting limits, and call depth is always restored
    #[test]
    fn deep_nesting_is_an_error_not_a_crash() {
        on_big_stack(|| {
            for (open, close) in [("(", ")"), ("[", "]"), ("{a: ", "}")] {
                let src = format!("x = {open}{open}{open}1{close}{close}{close}");
                assert!(parse(&src).is_ok(), "{src}");
            }
            let want = Some("nesting too deep".to_string());
            assert_eq!(
                parse_err(&format!("x = {}1{}", "(".repeat(5000), ")".repeat(5000))),
                want
            );
            assert_eq!(
                parse_err(&format!("x = {}1{}", "[".repeat(5000), "]".repeat(5000))),
                want
            );
            assert_eq!(
                parse_err(&format!("x = {}1{}", "{a: ".repeat(5000), "}".repeat(5000))),
                want
            );
            assert_eq!(parse_err(&format!("{}1;", "if (1) ".repeat(5000))), want);
            // nested templates re-enter the parser but share the budget
            assert_eq!(
                parse_err(&format!("{}1{}", "`${".repeat(500), "}`".repeat(500))),
                want
            );
            // the same for JSON
            assert_eq!(
                run(&format!(
                    "JSON.parse('{}1{}')",
                    "[".repeat(5000),
                    "]".repeat(5000)
                )),
                Err("nesting too deep".into())
            );
        });
    }

    #[test]
    fn call_depth_is_restored_after_early_returns() {
        // a throwing default parameter returns before the body: the depth
        // counter must not leak, or later calls start failing
        assert_eq!(
            num("function boom() { throw 'x'; } \
                 function f(a = boom()) { return 1; } \
                 function C(a = boom()) {} \
                 var ok = 0; \
                 for (var i = 0; i < 600; i++) { try { f(); } catch (e) { ok++; } try { new C(); } catch (e) { ok++; } } \
                 function g() { return 5; } g() + ok"),
            1205.0
        );
    }

    // recursion budget: calls, nested statements and expressions share it
    #[test]
    fn recursion_budget_covers_nested_statements() {
        // 40 nested blocks per call level, about 80 statement frames each.
        // Counting only calls, this needed more than 64 MB of native stack.
        let deep = format!(
            "function f(n) {{ {} if (n > 0) {{ return f(n - 1); }} return 0; {} }} f(100000)",
            "if (1) {".repeat(40),
            "}".repeat(40)
        );
        // plain recursion costs 4 units per level (call, `return`, the
        // ternary, the call expression): 700 levels fit in 3000, 2000 do not
        let shallow = "function f(n) { return n === 0 ? 0 : f(n - 1); } f(700)".to_string();
        let too_deep = "function f(n) { return n === 0 ? 0 : f(n - 1); } f(2000)".to_string();
        let got = on_big_stack(move || {
            let run_src = |src: &str| {
                let mut it = Interp::new();
                install_builtins(&mut it);
                match it.run(&parse(src).unwrap()) {
                    Ok(v) => format!("Ok({v:?})"),
                    Err(e) => format!("Err({e})"),
                }
            };
            (run_src(&deep), run_src(&shallow), run_src(&too_deep))
        });
        assert_eq!(
            got,
            (
                "Err(maximum call depth exceeded)".to_string(),
                "Ok(0)".to_string(),
                "Err(maximum call depth exceeded)".to_string()
            )
        );
    }

    // blocks forward the value of their last expression statement
    #[test]
    fn block_completion_value() {
        assert_eq!(num("{ 1; }"), 1.0);
        assert_eq!(num("if (true) { 2; }"), 2.0);
        assert_eq!(num("try { 3; } finally { var x = 1; }"), 3.0);
        assert_eq!(num("var r = ''; try { throw 'x'; } catch (e) { 4; }"), 4.0);
        assert_eq!(str_of("switch (1) { case 1: 's'; }"), "s");
        assert_eq!(
            str_of("switch (1) { case 1: 's'; break; case 2: 't'; }"),
            "s"
        );
        // a function without `return` still yields undefined
        assert!(matches!(
            run("function f() { 1; } f()"),
            Ok(Value::Undefined)
        ));
    }

    // 11: an execution budget stops infinite loops
    #[test]
    fn fuel_limit_stops_infinite_loops() {
        let mut it = Interp::new();
        install_builtins(&mut it);
        it.set_fuel(Some(1000));
        let started = std::time::Instant::now();
        let r = it.run(&parse("while (true) {}").unwrap());
        assert_eq!(r, Err("script execution budget exhausted".into()));
        assert!(started.elapsed().as_secs() < 5);
        // once exhausted, try/catch/finally cannot keep a loop alive
        let r = it.run(&parse("while (true) { try {} catch (e) {} finally {} }").unwrap());
        assert_eq!(r, Err("script execution budget exhausted".into()));
        let r = it.run(&parse("1").unwrap());
        assert_eq!(r, Err("script execution budget exhausted".into()));
        // a new budget re-arms the interpreter
        it.set_fuel(Some(50_000));
        assert_eq!(
            it.run(&parse("var i = 0; for (;;) { i++; if (i >= 5000) break; } i").unwrap()),
            Ok(Value::Num(5000.0))
        );
        // None lifts the limit
        it.set_fuel(None);
        assert_eq!(
            it.run(&parse("var i = 0; for (;;) { i++; if (i >= 5000) break; } i").unwrap()),
            Ok(Value::Num(5000.0))
        );
    }

    // 12: two references to the same class are equal
    #[test]
    fn class_identity() {
        assert!(matches!(run("class A {} A === A"), Ok(Value::Bool(true))));
        assert!(matches!(run("class A {} A !== A"), Ok(Value::Bool(false))));
        assert!(matches!(
            run("class A {} class B {} A === B"),
            Ok(Value::Bool(false))
        ));
    }

    // 13: native constructors receive the real arguments
    #[test]
    fn native_constructors_get_real_arguments() {
        assert_eq!(num("new Number(5) + 1"), 6.0);
        assert_eq!(num("Number(new Number('3'))"), 3.0);
    }

    // 14: parseInt honours the radix and the 0x/0o/0b prefixes
    #[test]
    fn parse_int_honours_radix_and_prefixes() {
        let cases = [
            ("parseInt('0x1F')", 31.0),
            ("parseInt('0X1f', 16)", 31.0),
            ("parseInt('0b101')", 5.0),
            ("parseInt('0o17')", 15.0),
            ("parseInt('ff', 16)", 255.0),
            ("parseInt('101', 2)", 5.0),
            ("parseInt('777', 8)", 511.0),
            ("parseInt('z', 36)", 35.0),
            ("parseInt('10')", 10.0),
            ("parseInt('10', 10)", 10.0),
            ("parseInt('10', undefined)", 10.0),
            ("parseInt('08')", 8.0),
            ("parseInt('  -42px')", -42.0),
            ("parseInt('-0x10', 16)", -16.0),
            ("parseInt('1F', 16)", 31.0),
            // the prefix is skipped only when the radix agrees
            ("parseInt('0x10', 10)", 0.0),
        ];
        for (src, want) in cases {
            assert_eq!(num(src), want, "{src}");
        }
        for src in [
            "parseInt('10', 1)",
            "parseInt('10', 37)",
            "parseInt('', 2)",
            "parseInt('x')",
            "parseInt('0x')",
        ] {
            assert!(num(src).is_nan(), "{src}");
        }
    }

    // hardening: a huge index must not allocate gigabytes
    #[test]
    fn huge_array_index_is_an_error() {
        assert_eq!(
            str_of("var a = []; try { a[1000000000] = 1; } catch (e) { 'capped ' + a.length }"),
            "capped 0"
        );
        // at most MAX_ARRAY_GAP elements of growth per write
        assert_eq!(num("var a = []; a[999999] = 1; a.length"), 1_000_000.0);
        assert_eq!(
            str_of("var a = []; try { a[1000000] = 1; } catch (e) { 'cap ' + a.length }"),
            "cap 0"
        );
        // ordinary growth and in-bounds writes are unaffected
        assert_eq!(
            num("var a = [1]; a[3] = 4; a[0] = 9; a.length + a[0]"),
            13.0
        );
    }

    // hardening of the built-ins added with the property layer: `flat`
    // walks what it flattens inside the recursion budget, and a refusal
    // leaves the budget as it found it
    #[test]
    fn flat_depth_is_bounded_by_the_recursion_budget() {
        on_big_stack(|| {
            // built by a loop, so the parser's own nesting limit is not involved
            assert_eq!(
                str_of(
                    "var a = [1]; for (var i = 0; i < 4000; i++) { a = [a]; } \
                     var caught = ''; \
                     try { a.flat(Infinity); caught = 'no'; } catch (e) { caught = 'yes'; } \
                     caught"
                ),
                "yes"
            );
            // the ordinary depths are what they should be
            assert_eq!(num("[[1, [2]], 3].flat(2).length"), 3.0);
            assert_eq!(num("[[1, [2]], 3].flat(2)[1]"), 2.0);
            assert_eq!(num("[1, [2], [[3]]].flat().length"), 3.0);
            // the budget comes back whole after the refusal
            assert_eq!(
                num("function f(n) { return n === 0 ? 42 : f(n - 1); } f(100)"),
                42.0
            );
        });
    }
}

/// Bounded fuzz smoke test: random JS-ish input must never panic the
/// lexer, parser or evaluator. Fixed seed, small, about a second.
#[cfg(test)]
mod fuzz {
    use super::*;

    /// xorshift64* with a fixed seed, so every run sees the same inputs.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) % n as u64) as usize
        }

        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }
    }

    /// JS-ish fragments: keywords, operators, brackets, strings, numbers,
    /// unicode. Concatenated at random these are mostly syntax errors.
    const FRAGMENTS: &[&str] = &[
        // keywords, reserved ones included
        "var",
        "let",
        "const",
        "function",
        "return",
        "if",
        "else",
        "while",
        "for",
        "true",
        "false",
        "null",
        "undefined",
        "typeof",
        "break",
        "continue",
        "new",
        "try",
        "catch",
        "finally",
        "throw",
        "class",
        "async",
        "await",
        "in",
        "instanceof",
        "delete",
        "void",
        "do",
        "switch",
        "case",
        "default",
        "with",
        "debugger",
        "enum",
        "export",
        "import",
        "super",
        // identifiers
        "x",
        "y",
        "obj",
        "a",
        "f",
        "of",
        "static",
        "this",
        "_$",
        "é",
        "中文",
        "\u{feff}",
        // operators
        "+",
        "-",
        "*",
        "/",
        "%",
        "=",
        "==",
        "===",
        "!=",
        "!==",
        "<",
        ">",
        "<=",
        ">=",
        "&&",
        "||",
        "!",
        "?",
        ":",
        "=>",
        "++",
        "--",
        "+=",
        "**",
        "?.",
        // brackets and separators
        "(",
        ")",
        "[",
        "]",
        "{",
        "}",
        ",",
        ";",
        ".",
        "...",
        // strings and templates
        "'s'",
        "\"t\"",
        "`tpl`",
        "`${x}`",
        "`${",
        "}$",
        "}`",
        "'\\n'",
        "\"\\u0041\"",
        "'\\",
        "\"",
        "`",
        // numbers
        "0",
        "1",
        "2.5",
        "1e3",
        "0x1F",
        ".5",
        "1_000",
        "NaN",
        "Infinity",
        "1e",
        // comments, whitespace, unicode
        "//c\n",
        "/*c*/",
        "/*",
        "*/",
        " ",
        "\n",
        "\u{2028}",
        "\u{1F600}",
        "\0",
        "\\",
    ];

    /// Statements the engine accepts; random sequences of them are scripts
    /// that mostly parse and run.
    const STATEMENTS: &[&str] = &[
        "var x = 1;",
        "let y = x + 1;",
        "const z = [1, 2, 3];",
        "x++;",
        "--y;",
        "function f(a) { return a + x; }",
        "f(1);",
        "f(f(x));",
        "if (x > 0) { x = -1; } else if (y) y = 0;",
        "while (x < 3) { x++; }",
        "for (var i = 0; i < 3; i++) continue;",
        "for (const v of [1, 2]) { x += v; }",
        "for (;;);",
        "do { x++; } while (x < 0);",
        "while (true) break;",
        "switch (x) { case 1: x = 2; break; default: x = 3; }",
        "try { throw 'e'; } catch (e) { x = 1; } finally { y = 0; }",
        "try { null.p; } catch { x = 0; }",
        "var o = { a: 1, default: 2, in: 3 };",
        "delete o.a;",
        "'a' in o;",
        "o['default'];",
        "x = void 0;",
        "x = void f();",
        "x = +y;",
        "var a = [x, y, [1, [2]]];",
        "delete a[0];",
        "a.push(x);",
        "a[3] = 9;",
        "a[1000000000] = 1;",
        "a.map(function (v) { a.push(v); return v; });",
        "a.filter(v => v > 0);",
        "a.forEach(function () { throw 'stop'; });",
        "[1, 2].reduce((p, v) => p + v);",
        "class K { constructor(v) { this.v = v; } get() { return this.v; } }",
        "var k = new K(1);",
        "k instanceof K;",
        "({}) instanceof K;",
        "x instanceof 5;",
        "var s = `x=${x} y=${y}`;",
        "var t = `${x}`;",
        "s = 'a' + 'b'.toUpperCase();",
        "JSON.stringify({ x: x, y: [1] });",
        "JSON.parse('[1, {\"a\": 2}]');",
        "JSON.parse('{\"a\":\"\\\\u0041}');",
        "x = typeof y;",
        "throw 'done';",
        "break;",
        "continue;",
        "return;",
        "x = y === x ? 1 : 2;",
        "var p = a[0];",
        "function r(n) { return n > 0 ? r(n - 1) : 0; } r(5000);",
        "(function () { var x = 5; return x; })();",
        "var g = (q, w = 1) => q + w;",
        "g(1);",
        "x += y;",
        "x = -x;",
        "x = !x;",
        "{ let q = 1; }",
        "var { a: aa, b: bb } = { a: 1, b: 2 };",
        "var [q, w] = [1, 2];",
        "f.a = 1;",
        "Math.max(x, y);",
        "parseInt('0x1F', 16);",
    ];

    /// Run `f`, reporting the input it panicked on.
    fn no_panic<T>(src: &str, f: impl FnOnce() -> T) -> T {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(v) => v,
            Err(_) => panic!("panicked on {src:?}"),
        }
    }

    #[test]
    fn random_input_never_panics() {
        // scripts reach the recursion limit, which takes more native stack
        // than a default test thread has in a debug build
        let (parsed, reached, ran, elapsed) = on_big_stack(|| {
            let started = std::time::Instant::now();
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            // 20,000 strings of random fragments through lexer + parser
            let mut parsed = 0usize;
            for _ in 0..20_000 {
                let src: String = (0..1 + rng.below(24))
                    .map(|_| rng.pick(FRAGMENTS))
                    .collect();
                if no_panic(&src, || parse(&src)).is_ok() {
                    parsed += 1;
                }
            }
            // 3,000 scripts of random statements, some with noise mixed in,
            // through the evaluator on a fuel budget. A syntax error from
            // the noise is fine; a panic is not.
            let (mut reached, mut ran) = (0usize, 0usize);
            for _ in 0..3_000 {
                let mut src = String::new();
                for _ in 0..1 + rng.below(10) {
                    if rng.below(8) == 0 {
                        src.push_str(rng.pick(FRAGMENTS));
                    }
                    src.push_str(rng.pick(STATEMENTS));
                    src.push('\n');
                }
                if let Ok(stmts) = no_panic(&src, || parse(&src)) {
                    reached += 1;
                    let mut it = Interp::new();
                    install_builtins(&mut it);
                    it.set_fuel(Some(2000));
                    if no_panic(&src, || it.run(&stmts)).is_ok() {
                        ran += 1;
                    }
                }
            }
            (parsed, reached, ran, started.elapsed())
        });
        println!(
            "fuzz: {parsed} of 20000 noise strings parsed; \
             {reached} of 3000 scripts executed, {ran} without error; {elapsed:?}"
        );
        // the corpus must really exercise the engine. (Measured: 990, 1896,
        // 236. The floors used to be 1000, 2000 and 500, for an engine that
        // read any unknown identifier as `undefined`: random scripts then
        // completed often. Reading one now throws ReferenceError, as the
        // specification has it, so far fewer random scripts run to the end
        // without an error — the no-panic guarantee is unchanged, and every
        // script here still goes through the evaluator.)
        assert!(parsed > 800, "only {parsed} noise strings parsed");
        assert!(reached > 1600, "only {reached} scripts executed");
        assert!(ran > 200, "only {ran} scripts ran without error");
        // well under a second here; generous for slower machines
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "fuzzing took {elapsed:?}"
        );
    }
}

/// What a page script can build but used to kill the process: an array
/// holding itself, arrays, objects or closures nested 300,000 deep (their
/// drop glue recursed once per level), a string doubled in a loop until
/// allocation aborted. Each script runs on a thread with a 2 MB stack: a
/// debug build of the evaluator alone needs 64 MB at its recursion limit,
/// so anything here that still recursed per nesting level would overflow
/// that stack, taking the test process down with it.
#[cfg(test)]
mod deep_structure_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Run `f` on a thread with a 2 MB stack. Whatever `f` builds must be
    /// dropped inside `f`: only its return value comes back to this thread.
    fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))
    }

    /// Evaluate `src` in `it`.
    fn eval_in(it: &mut Interp, src: &str) -> Result<Value, String> {
        it.run(&parse(src)?)
    }

    // An array holding itself: string conversion never ran out of levels.
    // A cyclic array shows its own contents once per level, down to the
    // nesting limit, where they stop.
    #[test]
    fn cyclic_array_stringifies() {
        let got = on_small_stack(|| {
            [
                "var a = []; a[0] = a; a + ''",
                "var a = []; a[0] = a; String(a)",
                "var a = [1]; a[1] = a; '' + a",
                "var a = [1]; a[1] = a; a.join('-')",
                "var a = []; a[0] = a; `${a}`",
                "var a = []; a.push(a, 2); [a].join('')",
            ]
            .map(str_of)
        });
        assert_eq!(
            got,
            [
                String::new(),
                String::new(),
                "1,".repeat(64),
                format!("1-{}", "1,".repeat(63)),
                String::new(),
                ",2".repeat(63),
            ]
        );
        assert!(got.iter().all(|s| !s.contains("undefined")), "{got:?}");
    }

    // An object holding itself, directly and through an array
    #[test]
    fn cyclic_object_stringifies() {
        let got = on_small_stack(|| {
            str_of("var o = {}; o.self = o; var a = [o]; o.a = a; '' + [o, a, o.self, o.a]")
        });
        assert_eq!(
            got,
            "[object Object],[object Object],[object Object],[object Object]"
        );
        assert!(!got.contains("undefined"), "{got:?}");
    }

    // Exactly `MAX_STRING_DEPTH` levels of nesting render; the next one is
    // the empty string. Ordinary arrays are what they always were.
    #[test]
    fn arrays_stringify_as_before() {
        assert_eq!(str_of("[1,[2,[3]]] + ''"), "1,2,3");
        assert_eq!(str_of("String([1,[2,[3]]])"), "1,2,3");
        assert_eq!(str_of("[1, [2, [3]]].join('-')"), "1-2,3");
        // built by a loop: the parser's own nesting limit is 200
        // `wraps + 1` arrays around a 1
        let around_one = |wraps: usize, rest: &str| {
            format!("var a = [1]; for (var i = 0; i < {wraps}; i++) {{ a = [a]; }} {rest}")
        };
        assert_eq!(str_of(&around_one(63, "a + ''")), "1");
        assert_eq!(str_of(&around_one(64, "a + ''")), "");
        // the levels that do render keep their separators
        assert_eq!(str_of(&around_one(64, "[7, a, 8] + ''")), "7,,8");
        assert_eq!(str_of(&around_one(1000, "[7, a, 8] + ''")), "7,,8");
    }

    // 300,000 nested arrays: freeing them recursed once per level
    #[test]
    fn deep_nested_array_is_freed_iteratively() {
        let depth = on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            // the completion value is the outermost array
            let head = eval_in(
                &mut it,
                "var a = []; \
                 for (var i = 0; i < 300000; i++) { a = [a]; } \
                 var depth = 0; \
                 (function walk(x) { while (x.length === 1) { x = x[0]; depth++; } })(a); \
                 a",
            )
            .unwrap();
            let depth = it.global.lookup("depth").map(|v| v.num());
            drop(it);
            assert!(matches!(head, Value::Array(_)));
            // the whole chain is freed here, on this thread's small stack
            drop(head);
            depth
        });
        assert_eq!(depth, Some(300_000.0));
    }

    // A chain of 300,000 objects, freed together with the interpreter
    #[test]
    fn deep_object_chain_is_freed_iteratively() {
        on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            let r = eval_in(
                &mut it,
                "var o = {}; var c = o; \
                 for (var i = 0; i < 300000; i++) { c.next = {}; c = c.next; } \
                 var depth = 0; \
                 (function walk(x) { while (x.next) { x = x.next; depth++; } })(o); \
                 0",
            );
            assert_eq!(r, Ok(Value::Num(0.0)));
            let depth = it.global.lookup("depth").map(|v| v.num());
            // the chain lives in the global scope: it is freed right here
            drop(it);
            assert_eq!(depth, Some(300_000.0));
        });
    }

    // 300,000 closures, each capturing the previous one
    #[test]
    fn deep_closure_chain_is_freed_iteratively() {
        on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            // The chain is a reference cycle through the global scope, so
            // the script gives up its head explicitly: the whole chain is
            // freed by that assignment, while the loop's scope is alive.
            let r = eval_in(
                &mut it,
                "var f = function () {}; \
                 for (var i = 0; i < 300000; i++) { \
                     f = (function (g) { return function () { return g; }; })(f); \
                 } \
                 var n = 0; var h = f; while (typeof h === 'function') { n++; h = h(); } \
                 f = null; n",
            );
            assert_eq!(r, Ok(Value::Num(300_001.0)));
            drop(it);
        });
    }

    // `s += s` in a loop used to end in an allocation abort
    #[test]
    fn string_growth_stops_at_the_limit() {
        /// Every way a script has of making a string twice as long as `s`.
        const DOUBLINGS: [&str; 12] = [
            "s + s",
            "s += s",
            "s.concat(s)",
            "''.concat(s, s)",
            "[s, s].join('')",
            "[s, s].join(s)",
            "`${s}${s}`",
            "'' + [s, [s]]",
            "String([s, s])",
            "JSON.stringify([s, s])",
            "console.log(s, s)",
            "s.replace('x', s)",
        ];
        const LIMIT: usize = 1 << 20;
        // Only plain data leaves the thread: a `Value` is not `Send`.
        let (first, refused, held, after, raised, elapsed) = on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            it.set_max_string_len(LIMIT);
            let started = Instant::now();
            let first = eval_in(
                &mut it,
                "var s = 'x'; for (var i = 0; i < 40; i++) { s += s; } s.length",
            )
            .map(|v| v.num());
            // on a string that is already as long as the limit allows
            let refused = DOUBLINGS.map(|src| eval_in(&mut it, src).err());
            // the largest string the script holds, buffers included
            let held = match it.global.lookup("s") {
                Some(Value::Str(s)) => (s.len(), s.capacity()),
                other => panic!("s is not a string: {other:?}"),
            };
            // the interpreter is none the worse
            let after = eval_in(&mut it, "s.length").map(|v| v.num());
            assert!(it.output.is_empty());
            // with room for it, the same expression succeeds
            it.set_max_string_len(2 * LIMIT);
            let raised = eval_in(&mut it, "var t = s + s; t.length").map(|v| v.num());
            (first, refused, held, after, raised, started.elapsed())
        });
        let too_long = Some(INVALID_STRING_LENGTH.to_string());
        assert_eq!(first, Err(INVALID_STRING_LENGTH.to_string()));
        for (src, r) in DOUBLINGS.into_iter().zip(refused) {
            assert_eq!(r, too_long, "{src}");
        }
        // the last string the loop could build: exactly at the limit
        assert_eq!(held, (LIMIT, LIMIT));
        assert_eq!(after, Ok(LIMIT as f64));
        assert_eq!(raised, Ok((2 * LIMIT) as f64));
        assert!(
            elapsed < Duration::from_secs(10),
            "the limit took {elapsed:?} to stop the loop"
        );
    }

    #[test]
    fn string_limit_defaults_to_the_engines_order() {
        assert_eq!(MAX_STRING_LEN, 1 << 28);
        assert_eq!(Interp::new().max_string_len(), MAX_STRING_LEN);
    }

    // `replace` in a loop doubles too, and a case mapping can expand a
    // string that is already at the limit; a literal past a lowered limit
    // is refused like any other string.
    #[test]
    fn string_limit_covers_the_other_growers() {
        on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            it.set_max_string_len(1 << 20);
            let too_long = Err(INVALID_STRING_LENGTH.to_string());
            // `ΐ` (U+0390, two bytes) upper-cases to three code points (six
            // bytes); `İ` (U+0130, two bytes) lower-cases to `i` plus a
            // combining mark (three bytes)
            let cases = [
                ("var u = 'ΐ'; for (var i = 0; i < 19; i++) { u += u; } u.length", Ok(524_288.0)),
                ("u.toUpperCase()", too_long.clone()),
                ("var w = u.toLowerCase(); w.length", Ok(524_288.0)),
                ("var v = 'İ'; for (var i = 0; i < 19; i++) { v += v; } v.length", Ok(524_288.0)),
                ("v.toLowerCase()", too_long.clone()),
                ("var s = 'x'; for (var i = 0; i < 20; i++) { s += s; } s.length", Ok(1_048_576.0)),
                ("var w = s.toUpperCase(); w.length", Ok(1_048_576.0)),
                // a loop through `replace` is stopped like one through `+`
                // (`xy` → `xxy` → `xxxxy` → ...: one short of doubling)
                (
                    "var r = 'xy'; for (var i = 0; i < 40; i++) { r = r.replace('y', r); } r.length",
                    too_long.clone(),
                ),
            ];
            for (src, want) in cases {
                assert_eq!(eval_in(&mut it, src).map(|v| v.num()), want, "{src}");
            }
            // a string literal is a string like any other
            it.set_max_string_len(4);
            assert_eq!(
                eval_in(&mut it, "'12345'"),
                Err(INVALID_STRING_LENGTH.to_string())
            );
            assert_eq!(eval_in(&mut it, "'1234'"), Ok(Value::Str("1234".into())));
        });
    }

    // 300,000 bound array methods, each held by an array holding the
    // previous one: the nesting sits inside what a native function captured
    #[test]
    fn deep_native_chain_is_freed_iteratively() {
        on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            let r = eval_in(
                &mut it,
                "var f = function () {}; \
                 for (var i = 0; i < 300000; i++) { f = [f].map; } \
                 f = null; 0",
            );
            assert_eq!(r, Ok(Value::Num(0.0)));
            drop(it);
        });
    }

    // Arrays and objects 300,000 deep in turn: one worklist, two kinds
    #[test]
    fn deep_mixed_chain_is_freed_iteratively() {
        on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            let r = eval_in(
                &mut it,
                "var x = []; \
                 for (var i = 0; i < 300000; i++) { if (i % 2) { x = [x]; } else { x = { next: x }; } } \
                 x = null; 0",
            );
            assert_eq!(r, Ok(Value::Num(0.0)));
            drop(it);
        });
    }

    // `repeat` and `padStart`/`padEnd` refuse what would pass the length
    // limit, a multi-byte fill included: the string is built under the
    // limit, so no allocation can slip past it
    #[test]
    fn repeat_and_pad_respect_the_string_limit() {
        on_small_stack(|| {
            let mut it = Interp::new();
            install_builtins(&mut it);
            it.set_max_string_len(1 << 20);
            let too_long = Err(INVALID_STRING_LENGTH.to_string());
            // each case is refused before anything that long is built
            for (src, want) in [
                ("var s = 'x'.repeat(1048576); s.length", Ok(1_048_576.0)),
                // one byte past
                ("var s = 'x'.repeat(1048577); s.length", too_long.clone()),
                ("var s = 'xy'.repeat(524289); s.length", too_long.clone()),
                // `padStart` counts code points, the limit counts bytes: a
                // three-byte fill at three times the rate must be caught
                (
                    "var s = '€'.padStart(600000, '€'); s.length",
                    too_long.clone(),
                ),
                ("var s = 'ab'.padEnd(1048577); s.length", too_long.clone()),
            ] {
                assert_eq!(eval_in(&mut it, src).map(|v| v.num()), want, "{src}");
            }
            // what fits, in code points and in bytes
            assert_eq!(
                eval_in(&mut it, "var p = '€'.padStart(100000); p.length").map(|v| v.num()),
                Ok(100_000.0)
            );
            assert_eq!(
                eval_in(&mut it, "var p = 'ab'.padStart(10, '123'); p"),
                Ok(Value::Str("12312312ab".into()))
            );
            assert_eq!(
                eval_in(&mut it, "var p = 'ab'.padEnd(10, 'xyz'); p"),
                Ok(Value::Str("abxyzxyzxy".into()))
            );
            // the interpreter is none the worse for the refusals
            assert_eq!(eval_in(&mut it, "6 * 7"), Ok(Value::Num(42.0)));
        });
    }
}

/// The ES2020 grammar: what parses, what runs, and what is a precise
/// runtime error rather than a parse error.
#[cfg(test)]
mod es2020_tests {
    use super::*;
    use crate::parser::parse_module;

    /// The error `src` fails to parse with (None when it parses).
    fn parse_err(src: &str) -> Option<String> {
        parse(src).err()
    }

    #[test]
    fn parse_errors_carry_a_position() {
        assert_eq!(
            parse("var a = 1;\n  var b = ;").unwrap_err(),
            "line 2, col 11: unexpected ';'"
        );
        assert_eq!(
            parse("var a = (1 + 2;\n").unwrap_err(),
            "line 1, col 15: expected ')', found ';'"
        );
        assert_eq!(
            parse("var s = 'abc").unwrap_err(),
            "line 1, col 9: unterminated string literal"
        );
        // a raw line feed ends the string, as an unterminated one
        assert_eq!(
            parse("var s = 'abc\n';").unwrap_err(),
            "line 1, col 9: unterminated string literal"
        );
        assert_eq!(
            parse("/* never closed").unwrap_err(),
            "line 1, col 1: unterminated comment"
        );
        assert_eq!(
            parse("var \u{1F600} = 1;").unwrap_err(),
            "line 1, col 5: unexpected character '\u{1F600}'"
        );
        // tokens know their line and column, and whether a line break precedes
        let toks = crate::lexer::lex("a\r\n  b\n// c\nd").unwrap();
        let at: Vec<(u32, u32, bool)> = toks.iter().map(|t| (t.line, t.col, t.nl_before)).collect();
        assert_eq!(
            at,
            vec![(1, 1, false), (2, 3, true), (4, 1, true), (4, 2, false)]
        );
    }

    #[test]
    fn automatic_semicolons_and_their_restrictions() {
        // a line break, `}` or the end of the input ends a statement
        assert!(parse("a = 1\nb = 2\n").is_ok());
        assert!(parse_err("a = 1 b = 2").is_some());
        assert_eq!(num("var a = 1\na"), 1.0);
        // `(` and `[` on the next line continue the expression
        assert_eq!(
            num("var a = function (x) { return x + 1 }; var b = 5;\na\n(b)"),
            6.0
        );
        assert_eq!(num("var a = [7];\na\n[0]"), 7.0);
        // no line break between `return` and its value
        assert_eq!(
            str_of("function f() { return\n1; } typeof f()"),
            "undefined"
        );
        // ...nor between `throw` and its operand: that is a SyntaxError
        assert!(parse_err("function f() {\n throw\n new Error('x');\n}").is_some());
        // no line break between `break`/`continue` and a label: with one, the
        // statement ends there, and the label is an ordinary identifier
        assert_eq!(
            str_of("function f() { while (true) { break\nundefinedLabel; } return 'ok'; } f()"),
            "ok"
        );
        assert_eq!(
            num("function f() { var n = 0; while (n < 2) { n++; continue\nundefinedLabel; } return n; } f()"),
            2.0
        );
        // ...nor before a postfix operator
        assert!(parse_err("x\n++").is_some());
        assert_eq!(num("var i = 0; do i++; while (i < 3)\ni"), 3.0);
    }

    #[test]
    fn regex_or_division() {
        // after an operand, `/` divides
        assert_eq!(num("var x = 9, y = 3; x / y / y"), 1.0);
        assert_eq!(num("var b = 2, c = 3; (b) / c"), 2.0 / 3.0);
        assert_eq!(num("var a = [8]; a[0] / 2"), 4.0);
        assert_eq!(num("var x = 4; x /= 2; x"), 2.0);
        assert_eq!(str_of("var o = this; o === o ? 'ok' : 'no'"), "ok");
        // after `if (...)`, a keyword, an operator or `(`, it starts a regex
        assert!(parse(r"var re = /ab+c/gi; var r2 = /[\\/]/; var r3 = /a\/b/;").is_ok());
        assert!(parse("if (a) /x/.test(b);").is_ok());
        assert!(parse("var r = typeof /x/; return /y/.test(s);").is_ok());
        assert!(parse("var n = /x/ / 2;").is_ok());
        // `?.3` is a conditional with the number `.3`
        assert_eq!(num("var a = 1; a?.3:2"), 0.3);
        assert_eq!(num("var a = 0; a?.3:2"), 2.0);
        // right after `await` (an operator wherever it is most used), a regex
        assert!(parse("async function f() { return /a/.test('a'); }").is_ok());
        // the `${` of a template opens an expression
        assert!(parse(r"var p = `${/a/.source}`;").is_ok());
        // a regex literal evaluates to a regex
        assert!(matches!(run("/a/;"), Ok(Value::RegExp(_))));
    }

    #[test]
    fn numeric_literals() {
        assert_eq!(
            num("0x1F + 0Xf + 0o17 + 0O2 + 0b101 + 0B11"),
            31.0 + 15.0 + 15.0 + 2.0 + 5.0 + 3.0
        );
        assert_eq!(num("1_000_000"), 1_000_000.0);
        assert_eq!(num("1_000.5 + 1_0e1_0"), 1_000.5 + 10.0e10);
        assert_eq!(
            num(".5 + 5. + 1e2 + 1E+2 + .5e1"),
            0.5 + 5.0 + 100.0 + 100.0 + 5.0
        );
        assert_eq!(num("0777"), 511.0);
        assert_eq!(num("08 + 09"), 17.0);
        assert_eq!(num("0xFFFFFFFFFFFFFFFF"), 18446744073709551616.0);
        assert_eq!(num("1e400"), f64::INFINITY);
        // legacy octal is a SyntaxError in strict mode
        assert!(parse_err("'use strict'; 0777").is_some());
        assert!(parse_err("'use strict'; '\\07'").is_some());
        for bad in ["1__0", "1_", "0x_1", "0x", "1e", "1_.0", "3in x", "0x1.5"] {
            assert!(parse_err(bad).is_some(), "{bad:?}");
        }
        // a BigInt literal parses, and is reported when it runs
        assert_eq!(
            run("1n"),
            Err("BigInt literals are not supported yet".into())
        );
    }

    #[test]
    fn string_escapes_and_templates() {
        assert_eq!(
            str_of(r"'\x41\u0042\u{43}\u{1F600}'")
                .chars()
                .take(3)
                .collect::<String>(),
            "ABC"
        );
        assert_eq!(str_of(r"'\q\8\9'"), "q89");
        assert_eq!(str_of("'a\\\nb'"), "ab");
        assert_eq!(str_of("var s = 'a\\\r\nb'; s"), "ab");
        assert_eq!(str_of(r"'\0' === '\u0000' ? 'y' : 'n'"), "y");
        for bad in [r"'\x4'", r"'\u{110000}'", r"'\u12'"] {
            assert!(parse_err(bad).is_some(), "{bad:?}");
        }
        // templates: substitutions, nesting, braces inside their strings
        assert_eq!(str_of(r"`a\u0041${1 + 1}b`"), "aA2b");
        assert_eq!(str_of("var n = 2; `a${`b${n}c`}d`"), "ab2cd");
        assert_eq!(str_of("`${ {a: '}'} .a }`"), "}");
        assert_eq!(str_of("`${`x`}`"), "x");
        assert_eq!(num("var s = `a\r\nb`; s.length"), 3.0);
        assert_eq!(
            str_of("var s = `a\r\nb`; s === 'a\\nb' ? 'lf' : 'no'"),
            "lf"
        );
        assert_eq!(str_of("`${a = {}}`"), "[object Object]");
        // an invalid escape leaves a template fit for a tag only
        assert!(parse_err(r"`\u{}`").is_some());
        assert!(parse_err(r"`\1`").is_some());
        assert!(parse("tag`\\unicode`").is_ok());
    }

    #[test]
    fn contextual_keywords() {
        // only reserved words are reserved
        let words = [
            "async", "let", "yield", "await", "static", "of", "get", "set", "from", "as",
        ];
        let decls: Vec<String> = words.iter().map(|w| format!("{w} = 1")).collect();
        let (decls, sum) = (decls.join(", "), words.join(" + "));
        assert_eq!(num(&format!("var {decls}; {sum}")), 10.0);
        assert_eq!(num("(async => async)(5)"), 5.0);
        assert_eq!(num("let = 5; let"), 5.0);
        assert!(parse("let x = 1; let [y] = [2]; let {z} = {z: 3};").is_ok());
        // as property names and method names
        assert_eq!(
            str_of("var o = { get() { return 'g'; }, set() { return 's'; }, async() { return 'a'; }, if() { return 'i'; }, true: 1, null: 2 }; o.get() + o.set() + o.async() + o.if() + o.true + o.null"),
            "gsai12"
        );
        // an accessor is a property with a getter and a setter
        assert_eq!(
            num("var o = { get x() { return 1; }, set x(v) { this.y = v; } }; o.x = 7; o.x + o.y"),
            8.0
        );
        // `yield` is reserved in strict mode only
        assert_eq!(num("var yield = 2; yield * 3"), 6.0);
        assert!(parse_err("'use strict'; var yield;").is_some());
        // `async function` needs no line break in between
        assert!(parse("var async = 1;\nasync\nfunction f() {}").is_ok());
    }

    #[test]
    fn precedence_and_associativity() {
        assert_eq!(num("2 ** 3 ** 2"), 512.0);
        assert_eq!(num("2 ** 3 * 2"), 16.0);
        assert_eq!(num("2 ** -2"), 0.25);
        assert!(parse_err("-2 ** 2").is_some());
        assert!(parse_err("a++ ** 2").is_some());
        assert!(parse_err("typeof a ** 2").is_some());
        assert_eq!(num("-(2 ** 2)"), -4.0);
        assert_eq!(num("1 << 2 + 1"), 8.0);
        assert_eq!(num("1 + 2 << 1"), 6.0);
        assert_eq!(num("7 & 3 ^ 1 | 8"), 10.0);
        assert_eq!(num("1 ? 2 : 0 ? 3 : 4"), 2.0);
        assert_eq!(num("0 ? 2 : 0 ? 3 : 4"), 4.0);
        assert_eq!(num("var a, b; a = b = 5; a + b"), 10.0);
        assert_eq!(num("(1, 2, 3)"), 3.0);
        assert_eq!(num("var i, j; for (i = 0, j = 5; i < j; i++, j--); i"), 3.0);
        // `in` binds like a relational operator
        assert_eq!(num("var o = {1: 1}; (1 in o) === true ? 3 : 4"), 3.0);
    }

    #[test]
    fn bitwise_shift_and_power_operators() {
        assert_eq!(num("5 & 3"), 1.0);
        assert_eq!(num("5 | 3"), 7.0);
        assert_eq!(num("5 ^ 3"), 6.0);
        assert_eq!(num("~5"), -6.0);
        assert_eq!(num("-1 >>> 0"), 4294967295.0);
        assert_eq!(num("-1 >> 0"), -1.0);
        assert_eq!(num("1 << 31"), -2147483648.0);
        assert_eq!(num("2147483648 << 1"), 0.0);
        assert_eq!(num("1 << 33"), 2.0);
        assert_eq!(num("4294967296.9 | 0"), 0.0);
        assert_eq!(num("NaN | 0"), 0.0);
        assert_eq!(num("Infinity | 0"), 0.0);
        assert_eq!(num("'6' & 3"), 2.0);
        assert_eq!(num("2 ** 10"), 1024.0);
        assert!(num("1 ** NaN").is_nan());
        assert!(num("(-1) ** Infinity").is_nan());
        assert_eq!(num("NaN ** 0"), 1.0);
        // compound assignment
        assert_eq!(num("var x = 2; x **= 3; x"), 8.0);
        assert_eq!(num("var x = 5; x <<= 1; x |= 8; x ^= 2; x >>>= 1; x"), 4.0);
        assert_eq!(num("var x = -1; x >>>= 0; x"), 4294967295.0);
        assert_eq!(num("var x = 0; x ||= 7; x"), 7.0);
        assert_eq!(num("var y = 1; y &&= 5; y"), 5.0);
        assert_eq!(num("var z = null; z ??= 3; z"), 3.0);
        // the target of a compound assignment is evaluated once
        assert_eq!(
            num("var c = 0; function f() { c++; return {v: 1}; } f().v += 1; c"),
            1.0
        );
    }

    #[test]
    fn nullish_coalescing() {
        assert_eq!(num("null ?? 5"), 5.0);
        assert_eq!(num("undefined ?? 5"), 5.0);
        assert_eq!(str_of("'' + (false ?? 5) + (0 ?? 5) + ('' ?? 5)"), "false0");
        // the right side runs only when needed
        assert_eq!(num("var n = 0; null ?? n++; n"), 1.0);
        // `||` binds tighter than `??`
        assert_eq!(num("null ?? (0 || 5)"), 5.0);
        assert_eq!(num("(null ?? 0) || 5"), 5.0);
        // mixing them without parentheses is a SyntaxError
        for bad in [
            "null ?? 0 || 5",
            "0 || 1 ?? 2",
            "a && b ?? c",
            "a ?? b && c",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
        assert!(parse("(a || b) ?? c").is_ok());
        assert!(parse("a || (b ?? c)").is_ok());
        assert!(parse("a || b ? c ?? d : e").is_ok());
        assert!(parse("[a ?? b, c || d]").is_ok());
    }

    #[test]
    fn optional_chaining() {
        assert_eq!(
            str_of("var o = {a: {b: () => 'ab', c: 5}}; o.a?.b() + o.a?.c + o.x?.y + null?.z + (o.a?.['c'] ?? 0)"),
            "ab5undefinedundefined5"
        );
        // the rest of a chain is skipped, calls included
        assert_eq!(num("var n = 0; var o = null; o?.m(++n); n"), 0.0);
        assert_eq!(num("var n = 0; var o = {x: null}; o.x?.m(++n); n"), 0.0);
        // `this` is what the function was read from
        assert_eq!(
            str_of("var o = {x: 7, m() { return this.x; }}; o?.m() + ''"),
            "7"
        );
        assert_eq!(
            str_of("var o = {a: {x: 8, m() { return this.x; }}}; o.a?.m() + ''"),
            "8"
        );
        // parentheses end the chain
        assert_eq!(
            run("var o = null; (o?.a).b"),
            Err("Cannot read properties of undefined (reading 'b')".into())
        );
        // an optional chain is not an assignment target
        for bad in ["o?.a = 1", "o?.a++", "new o?.a()", "for (o?.x of y) ;"] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn object_literals() {
        let v = run("var a = 1, b = 2; var k = 'c'; var o = { a, b, [k]: 3, 'd': 4, 5: 6, 0x10: 16, m() { return this.a + 10; }, async am() { return 20; }, ['computed']: 30, ...{ a: 100, e: 5 } }; '' + o.a + o.b + o.c + o.d + o[5] + o[16] + o.m() + o.am() + o.computed + o.e").unwrap();
        assert_eq!(v, Value::Str("10023461611020305".into()));
        // object spread copies own enumerable properties, and skips what has none
        assert_eq!(num("({...null, ...undefined, ...5, a: 1}).a"), 1.0);
        assert_eq!(str_of("var o = {...[7, 8], ...'ab'}; o[0] + o[1]"), "ab");
        // a getter or setter makes an accessor property
        assert_eq!(
            str_of("var o = { set x(v) { this.n = v; } }; o.x = 'ab'; o.n"),
            "ab"
        );
        assert!(parse(
            "var o = { get, set: 1, async: 2, async *m() {}, *g() {}, 's'() {}, 1.5e3: 3 };"
        )
        .is_ok());
    }

    #[test]
    fn spread_and_rest() {
        // holes and spreads in an array literal
        assert_eq!(
            num("var a = [1, , 3, ...[4, 5], ...'ab']; a.length + a[3] + (a[1] === undefined ? 100 : 0)"),
            111.0
        );
        // spreads in a call: an array, a string, an array-like, an iterator
        assert_eq!(
            num("function f(a, b, c) { return a + b + c; } var args = [1, 2]; f(...args, 3)"),
            6.0
        );
        assert_eq!(
            num("function f(a, b) { return a * 10 + b; } f(...{length: 2, 0: 7, 1: 8})"),
            78.0
        );
        assert_eq!(
            str_of("var s = ''; function f() { for (var i = 0; i < arguments_length; i++) {} return 'x'; } var it = { i: 0, next() { return { done: this.i > 2, value: this.i++ }; } }; [...it].join('')"),
            "012"
        );
        assert_eq!(run("[...5]"), Err("5 is not iterable".into()));
        assert_eq!(
            run("[...{}]"),
            Err("[object Object] is not iterable".into())
        );
        // the callee of a plain call is evaluated before the arguments:
        // `f` being undeclared fails before the spread does
        assert_eq!(run("var o = {}; f(...o)"), Err("f is not defined".into()));
        // rest parameters
        assert_eq!(
            num("function f(a, ...rest) { return rest.length; } f(1, 2, 3)"),
            2.0
        );
        assert_eq!(num("function f(...rest) { return rest.length; } f()"), 0.0);
        assert_eq!(
            num("function h(...{length}) { return length; } h(1, 2, 3)"),
            3.0
        );
        assert_eq!(
            num("var g = (a = 2, ...r) => a + r.length; g(undefined, 7, 8)"),
            4.0
        );
        assert!(parse("function f(a, ...rest,) {}").is_ok());
        assert!(parse_err("function f(a, ...rest, b) {}").is_some());
    }

    #[test]
    fn parameters_with_patterns_and_defaults() {
        assert_eq!(
            num("function f([a, b = 5], {c, d: {e}} = {}) { return a + b + c + (e || 0); } f([1], {c: 2, d: {e: 3}})"),
            11.0
        );
        assert_eq!(num("function f([a, b = 5]) { return a + b; } f([1])"), 6.0);
        // a default replaces an undefined argument, not a missing one only
        assert_eq!(num("function f(a = 5) { return a; } f(undefined)"), 5.0);
        assert_eq!(
            str_of("function f(a = 5) { return '' + a; } f(null)"),
            "null"
        );
        // duplicate names: allowed for a simple sloppy list only
        assert!(parse("function f(a, a) {}").is_ok());
        assert!(parse_err("'use strict'; function f(a, a) {}").is_some());
        assert!(parse_err("function f(a, a = 1) {}").is_some());
        assert!(parse_err("(a, a) => a").is_some());
        assert!(parse_err("function f(a = 1) { 'use strict'; }").is_some());
        assert!(parse("function f(a,) {}").is_ok());
        // a later parameter may default to an earlier one
        assert_eq!(num("function f(a, b = a * 2) { return b; } f(3)"), 6.0);
    }

    #[test]
    fn destructuring() {
        assert_eq!(
            num("var {a, b: {c}, d = 5, ...rest} = {a: 1, b: {c: 2}, x: 9}; a + c + d + rest.x"),
            17.0
        );
        assert_eq!(
            num("var [x, , y = 3, ...zs] = [1, 2]; x + y + zs.length"),
            4.0
        );
        assert_eq!(num("var [...[p, q]] = [7, 8]; p + q"), 15.0);
        assert_eq!(
            str_of("var {0: first, length} = 'abc'; first + length"),
            "a3"
        );
        // a default replaces undefined only
        assert_eq!(str_of("var [a = 1] = [null]; '' + a"), "null");
        // destructuring assignments, to variables and to members
        assert_eq!(num("var o = {p: 0}; ({a: o.p} = {a: 7}); o.p"), 7.0);
        assert_eq!(num("var a, b; [a, b] = [b, a] = [1, 2]; a * 10 + b"), 12.0);
        assert_eq!(
            num("var a, b, r = ({a, b} = {a: 1, b: 2}); a + b + r.a"),
            4.0
        );
        assert_eq!(num("var o = {}; [o.x] = [({y} = {y: 3})]; o.x.y"), 3.0);
        // in for-in and for-of heads
        assert_eq!(
            num("var x = 0; for (var [k, v] of [['k', 5]]) { x = v; } x"),
            5.0
        );
        assert_eq!(
            num("var s = 0; for (const {v} of [{v: 4}, {v: 6}]) s += v; s"),
            10.0
        );
        // the iteration runs out: the rest is empty, defaults apply
        assert_eq!(num("var [a = 1, b = 2, ...r] = []; a + b + r.length"), 3.0);
        // a pattern may not be parenthesized, nor contain anything but targets
        for bad in [
            "({a}) = x",
            "[a.b + 1] = x",
            "[...a, b] = x",
            "[...a = 1] = x",
            "({a: 1}) = x",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
        assert_eq!(run("var [a] = null;"), Err("null is not iterable".into()));
        assert_eq!(
            run("var {a} = 5; '' + a"),
            Ok(Value::Str("undefined".into()))
        );
    }

    #[test]
    fn for_in_loops() {
        assert_eq!(
            str_of("var r = ''; for (var k in {a: 1, b: 2}) r += k; r"),
            "ab"
        );
        assert_eq!(str_of("var i = 0; for (i in {a: 1}) ; i"), "a");
        assert_eq!(
            num("var s = 0; for (const k in [4, 5]) s += k === '1' ? 1 : 0; s"),
            1.0
        );
        assert_eq!(
            num("var n = 0; for (var k in null) n++; for (var k in 5) n++; n"),
            0.0
        );
        assert_eq!(
            str_of("var r = ''; var o = {}; for (o.k in {x: 1}) r += o.k; r"),
            "x"
        );
        // `for-in` is reported when it runs (it runs)
        assert_eq!(str_of("var o = {a: 1}; var r = ''; try { for (var k in o) { r += k; } } catch (e) { r += 'c'; } r"), "a");
        // the four heads
        assert!(parse("for (;;) ; for (var i = 0; i < 1; i++) ; for (i; ; ) ; for (const x = 1, y = 2; ; ) break;").is_ok());
        assert!(parse_err("for (const x; ; ) ;").is_some());
        assert!(parse_err("for (var x = 1 in o) ;").is_some());
        assert!(parse_err("for (let x = 1 of y) ;").is_some());
        // `in` is not an operator in the head's first part, but is one again
        // in what the grammar marks [+In]
        assert!(parse_err("for (var a = 'x' in {}; false; ) ;").is_some());
        assert!(parse("for (var a = ('x' in {}); false; ) ;").is_ok());
        assert!(parse("for (var a = ['x' in {}]; false; ) ;").is_ok());
        assert!(parse("for (var a = {v: 'x' in {}}; false; ) ;").is_ok());
        assert!(parse("for (f('x' in {}); false; ) ;").is_ok());
        assert!(parse("for (var a = b ? 'x' in {} : 0; false; ) ;").is_ok());
        assert!(parse("for (var a = function () { return 'x' in {}; }; false; ) ;").is_ok());
        assert!(parse("for (var a = `${'x' in {}}`; false; ) ;").is_ok());
        assert!(parse("for await (const x of [1]) ;").is_ok());
        assert_eq!(
            run("for await (const x of [1]) ;"),
            Err("`for await` is not supported yet".into())
        );
    }

    #[test]
    fn labelled_statements() {
        assert_eq!(
            str_of("var r = ''; outer: for (var i = 0; i < 3; i++) { for (var j = 0; j < 3; j++) { if (j === 1) continue outer; if (i === 2) break outer; r += '' + i + j; } } r"),
            "0010"
        );
        assert_eq!(
            num("var n = 0; a: b: for (;;) { n++; if (n === 1) continue a; if (n === 2) continue b; break a; } n"),
            3.0
        );
        assert_eq!(str_of("var r = ''; blk: { r += 'x'; break blk; } r"), "x");
        assert_eq!(
            num("var n = 0; l: do { n++; if (n < 2) continue l; } while (false); n"),
            1.0
        );
        assert_eq!(str_of("var o = {a: {b: 1}}; var r = ''; for (var k in o) { for (var j in o[k]) { r = j; break; } break; } r"), "b");
        for bad in [
            "function f() { continue nowhere; }",
            "function f() { continue; }",
            "function f() { break; }",
            "a: a: 1;",
            "a: for (;;) {} break a;",
            "a: { continue a; }",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn new_and_new_target() {
        // a constructor returning something else yields the object it built
        assert_eq!(
            str_of("function F() { this.t = new.target === F; } new F().t + ''"),
            "true"
        );
        assert_eq!(
            str_of("(function () { return typeof new.target; })()"),
            "undefined"
        );
        assert_eq!(
            str_of("class A { constructor() { this.t = new.target === A; } m() { return (() => new.target) === A; } } var a = new A(); '' + a.t + a.m()"),
            "truefalse"
        );
        assert!(parse_err("new.target").is_some());
        assert_eq!(str_of("new (function () { return {v: 9}; })().v + ''"), "9");
        assert_eq!(num("function A(x) { this.x = x; } new A(1).x"), 1.0);
        assert_eq!(
            num("function F() { return function G(x) { this.x = x; }; } new new F()(5).x"),
            5.0
        );
        // methods and arrows are not constructors (the callee is evaluated first)
        assert_eq!(
            run("new ({ m() {} }).m()"),
            Err("[object Object] is not a constructor".into())
        );
        assert!(parse("var C = class Name {}; var D = class {};").is_ok());
    }

    #[test]
    fn classes_parse_completely() {
        assert!(parse("class A extends (B || C) { static #p = 1; #m() {} get #q() {} set #q(v) {} async *am() {} static async m() {} ['x' + 1]() {} constructor() { super.x; } }").is_ok());
        assert!(parse("(class { m() { return super.toString(); } })").is_ok());
        assert!(parse("class A { get\nx() {} }").is_ok());
        // a line break after `get` makes it a field name
        assert!(parse("class A { get /*\n*/ x = 1; }").is_ok());
        for bad in [
            "class A { constructor() {} constructor() {} }",
            "class A { static prototype() {} }",
            "class A { #x; #x() {} }",
            "class A { get constructor() {} }",
            "class A { *constructor() {} }",
            "class A { set x(a, b) {} }",
            "class A { get x(a) {} }",
            "class",
            "class A { constructor() { super(); } m() { super(); } }",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
        // a computed method name is evaluated as the class is defined
        assert_eq!(
            num("var k = 'm'; class A { [k]() { return 7; } static ['s']() { return 8; } } new A().m() + A.s()"),
            15.0
        );
        assert!(parse("class A { ['constructor']() {} }").is_ok());
        // `await` and `yield` in computed names mean what they mean around the class
        assert!(parse("async function f() { var C = class { [await x]() {} }; }").is_ok());
        assert!(parse("function* g() { var C = class { [yield x]() {} }; }").is_ok());
        // the evaluator holds extends, fields, private members and
        // accessors now; each runs
        assert_eq!(
            num("class A extends Object { constructor() { super(); this.x = 1; } } new A().x"),
            1.0
        );
        assert_eq!(num("class A { x = 1; } new A().x"), 1.0);
        assert_eq!(num("class A { static s = 2; } A.s"), 2.0);
        assert_eq!(num("class A { static { this.s = 3; } } A.s"), 3.0);
        assert_eq!(
            num("class A { #x() { return 4; } m() { return this.#x(); } } new A().m()"),
            4.0
        );
        assert_eq!(num("class A { get x() { return 5; } } new A().x"), 5.0);
    }

    #[test]
    fn generators_async_await() {
        assert!(
            parse("function* g() { var x = yield; var y = yield 1 + 2; var z = yield* h(); }")
                .is_ok()
        );
        assert!(parse("function* g() { yield\n1; }").is_ok());
        assert!(parse("function* g(yield) {}").is_err());
        assert!(parse("function* g() { (function yield() {}); }").is_ok());
        assert!(parse("({ *m() {}, async *n() {} }); class A { *m() {} async *n() {} }").is_ok());
        // generators are reported when called
        assert_eq!(
            run("function* g() { yield 1; } g()"),
            Err("generators are not supported yet".into())
        );
        assert_eq!(
            run("async function* g() { yield 1; } g()"),
            Err("async generators are not supported yet".into())
        );
        assert_eq!(
            run("new (function* g() {})()"),
            Err("generators are not supported yet".into())
        );
        // await: an operator in async code and at the top level of a module
        assert!(parse("async function f() { var x = await p; }").is_ok());
        assert!(parse("async () => await p, async function g() { await p; }").is_ok());
        assert!(parse_err("async function f(await) {}").is_some());
        assert!(parse_module("const a = await f();").is_ok());
        assert!(parse_module("var await = 1;").is_err());
        assert!(parse("var await = 1;").is_ok());
        // async functions run synchronously; a settled value is awaited as itself
        assert_eq!(num("async function f() { return 41; } f() + 1"), 42.0);
        assert_eq!(num("async function f() { return await 41; } f() + 1"), 42.0);
        // a Promise cannot be awaited
        assert_eq!(
            run("async function f() { return await {then() {}}; } f()"),
            Err("awaiting a Promise is not supported yet".into())
        );
    }

    #[test]
    fn modules_parse_in_both_goals() {
        let module = "import a, { b as c, } from 'm'; import * as ns from 'n'; import 's';\
            export default function () {} export default class {}\
            export const x = 1; export { x as y }; export * from 'z'; export * as w from 'z';\
            export var v = 2; export function f() {} export class K {}";
        assert!(parse_module(module).is_ok());
        assert!(parse_module("import a from './x.json' with { type: 'json' };").is_ok());
        assert!(
            parse_module("import('./x.json', with { type: 'json' }); import.meta.url;").is_ok()
        );
        // at the top level of a script, import and export parse too, so that
        // the evaluator can report the limitation
        assert!(parse("import x from 'y';").is_ok());
        assert!(parse("export default 1;").is_ok());
        assert!(parse("import('./m');").is_ok());
        assert!(parse_err("import.meta").is_some());
        assert!(parse_err("{ import x from 'y'; }").is_some());
        assert!(parse_err("{ export {}; }").is_some());
        assert!(parse_err("import").is_some());
        assert!(parse_err("export").is_some());
        assert!(parse_err("var x = import;").is_some());
        assert_eq!(
            run("import x from 'y';"),
            Err("ES modules are not supported yet".into())
        );
        assert_eq!(
            run("export {}"),
            Err("ES modules are not supported yet".into())
        );
        assert_eq!(
            run("import('./m')"),
            Err("ES modules are not supported yet".into())
        );
        // `using` declarations parse wherever they are, and are reported when they run
        assert!(parse("{ using x = f(), y = g(); }").is_ok());
        assert!(parse_module("await using x = f();").is_ok());
        assert!(parse("var using = 1; using\nx = 1;").is_ok());
        assert_eq!(
            run("{ using x = f(); }"),
            Err("`using` declarations are not supported yet".into())
        );
    }

    #[test]
    fn strict_mode_early_errors() {
        for bad in [
            "'use strict'; var eval;",
            "'use strict'; var arguments;",
            "'use strict'; with (o) ;",
            "'use strict'; delete x;",
            "'use strict'; arguments = 1;",
            "'use strict'; var let;",
            "'use strict'; let: 1;",
            "function f() { 'use strict'; var implements; }",
            "function f() { 'use strict'; 'octal' === '\\01'; }",
            "function f() { 'a'; 'use strict'; var package; }",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
        // the same, outside strict mode or through parentheses
        assert!(parse("var eval; var arguments; with (o) ; delete x; var let;").is_ok());
        assert!(parse("'use strict'; delete (x);").is_ok());
        assert!(parse("'use strict'; var o = {}; delete o.x;").is_ok());
        assert!(parse("function f() { 'not a directive'; var package; }").is_ok());
        // a class body is strict mode code
        assert!(parse_err("class A { m() { delete x; } }").is_some());
    }

    #[test]
    fn other_statements() {
        // a catch clause may bind a pattern (a thrown value is a string here)
        assert_eq!(
            str_of("try { throw 'abc'; } catch ({length, 0: first}) { first + length; }"),
            "a3"
        );
        assert_eq!(num("var r = 0; switch (2) { case 1: let a = 1; r += a; case 2: let b = 2; r += b; default: r += 100; } r"), 102.0);
        // `debugger` does nothing; `with` is reported when it runs
        assert_eq!(num("var x = 1; debugger; x"), 1.0);
        assert_eq!(
            run("with (o) { x; }"),
            Err("`with` statements are not supported yet".into())
        );
        // tagged templates
        assert!(parse("tag`a${b}c`; obj.t`\\unicode`; a?.t`x`;").is_ok());
        assert_eq!(
            run("tag`x`"),
            Err("tagged templates are not supported yet".into())
        );
        // `this`: an arrow takes the one of the function it is in; a plain
        // sloppy call has the global object
        assert_eq!(
            str_of("var o = { v: 2, m() { return (() => this.v)(); } }; o.m() + ''"),
            "2"
        );
        assert_eq!(
            str_of(
                "var o = { v: 2, m() { return (function () { return typeof this; })(); } }; o.m()"
            ),
            "object"
        );
        // hashbang and HTML comments
        assert_eq!(
            num("#!/usr/bin/env node\nvar x = 1; <!-- a comment\nx"),
            1.0
        );
        assert_eq!(num("var x = 1;\n--> a comment at line start\nx"), 1.0);
        assert_eq!(num("var a = 1, b = a-->0; b ? 1 : 0"), 1.0);
    }

    #[test]
    fn redeclaration_early_errors() {
        // a lexically declared name may not be declared twice in one list
        for bad in [
            "let x; let x;",
            "let x; var x;",
            "{ var x; } let x;",
            "{ let f; var f }",
            "{ const f = 1; var f }",
            "{ class C {} var C }",
            "function f(a) { let a; }",
            "function f() { { var x; } let x; }",
            "switch (1) { case 1: let a; case 2: const a = 1; }",
            "try {} catch (e) { let e; }",
            "for (let x; false;) { var x; }",
            "for (let x, x;;) ;",
            "for (const x of []) { var x; }",
            "for (const let of []) ;",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
        // ...while `var` may be redeclared, a block may shadow, a lexical
        // declaration in a loop body may shadow the head, and Annex B lets a
        // function in a block share its name
        for ok in [
            "var x; var x;",
            "var x; { let x; }",
            "let x; { var x; }",
            "for (let x; false;) { let x; }",
            "for (var x; false;) { var x; }",
            "for (let e = 0, s = 1; e < s; e++) { const s = 2; }",
            "{ function f() {} function f() {} }",
            "{ function f() {} var f; }",
            "try {} catch (e) { var e; }",
            "let f = 1; if (true) function f() {}",
        ] {
            assert!(parse(ok).is_ok(), "{ok}");
        }
        // strict mode has none of Annex B
        for bad in [
            "'use strict'; { function f() {} function f() {} }",
            "'use strict'; { function f() {} var f; }",
            "'use strict'; try {} catch (e) { var e; }",
            "'use strict'; if (x) function f() {}",
            "'use strict'; while (x) function f() {}",
            "'use strict'; for (;;) function f() {}",
            "'use strict'; l: function f() {}",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
        assert!(parse("if (x) function f() {} else function g() {}").is_ok());
        assert!(parse("if (x) { function f() {} }").is_ok());
    }

    #[test]
    fn class_early_errors() {
        for bad in [
            "class A { m() { delete this.#x; } }",
            "class A { m() { delete o.#x; } }",
            "class A { x = arguments; }",
            "class A { static { arguments; } }",
            "class let {}",
            "function f() { class eval {} }",
        ] {
            assert!(parse_err(bad).is_some(), "{bad}");
        }
        // an arrow in a field initializer has its own `arguments`
        let ok = "class A { #x; m() { delete this.x; } x = () => arguments; }";
        assert!(parse(ok).is_ok(), "{:?}", parse(ok).err());
    }
}

/// The regular-expression engine and the `RegExp` built-in: what each
/// grammar feature matches, greedy and lazy quantifiers, capture order,
/// the empty match, `lastIndex`, and where the step budget stops a
/// pattern that would backtrack catastrophically.
#[cfg(test)]
mod regexp_tests {
    use super::*;

    /// What `/pattern/flags` gives for `exec(subject)`, as the strings of
    /// the match and its captures (`None` for a capture that took no part;
    /// an empty capture comes back as an empty string).
    fn exec_with(pattern: &str, flags: &str, subject: &str) -> Option<Vec<Option<String>>> {
        let src = format!(
            "var m = /{pattern}/{flags}.exec('{}'); \
             m === null ? 'null' : m.map(function (v) {{ return v === undefined ? '\\u0001' : v; }}).join('\\u0000')",
            js(subject)
        );
        match run(&src) {
            Ok(Value::Str(s)) if s == "null" => None,
            Ok(Value::Str(s)) => Some(
                s.split('\u{0}')
                    .map(|p| {
                        if p == "\u{1}" {
                            None
                        } else {
                            Some(p.to_string())
                        }
                    })
                    .collect(),
            ),
            other => panic!("exec(/{pattern}/{flags}, {subject:?}) gave {other:?}"),
        }
    }

    /// The same, without flags.
    fn exec(pattern: &str, subject: &str) -> Option<Vec<Option<String>>> {
        exec_with(pattern, "", subject)
    }

    /// A subject string as a JS string literal: single quotes escaped.
    fn js(subject: &str) -> String {
        subject.replace('\'', "\\'")
    }

    /// Whether the pattern matches the subject at all.
    fn hits(pattern: &str, subject: &str) -> bool {
        matches!(
            run(&format!("/{pattern}/.test('{}')", js(subject))),
            Ok(Value::Bool(true))
        )
    }

    /// The same, with flags.
    fn hits_with(pattern: &str, flags: &str, subject: &str) -> bool {
        matches!(
            run(&format!("/{pattern}/{flags}.test('{}')", js(subject))),
            Ok(Value::Bool(true))
        )
    }

    /// A single group's capture, for brevity in the assertions.
    fn group1(pattern: &str, subject: &str) -> Option<String> {
        exec(pattern, subject).and_then(|v| v.get(1).cloned().flatten())
    }

    /// Whether the source throws a SyntaxError when it runs.
    fn syntax_error_of(src: &str) -> bool {
        matches!(
            run(&format!(
                "try {{ {src} 'no'; }} catch (e) {{ e instanceof SyntaxError ? 'yes' : 'no'; }}"
            )),
            Ok(Value::Str(s)) if s == "yes"
        )
    }

    #[test]
    fn literals_classes_and_anchors() {
        assert_eq!(exec("abc", "xxabcxx"), Some(vec![Some("abc".into())]));
        assert_eq!(exec("a.c", "abc"), Some(vec![Some("abc".into())]));
        // `.` stops at a line terminator without the `s` flag
        assert_eq!(exec("a.c", "a\\nc"), None);
        // classes: ranges, negation, shorthands
        assert_eq!(exec("[b-d]+", "abcd"), Some(vec![Some("bcd".into())]));
        assert_eq!(exec("[^a-z]+", "abc123"), Some(vec![Some("123".into())]));
        assert_eq!(exec("\\d+", "a42"), Some(vec![Some("42".into())]));
        assert_eq!(exec("\\D+", "42ab"), Some(vec![Some("ab".into())]));
        assert_eq!(exec("\\w+", "  ab_1"), Some(vec![Some("ab_1".into())]));
        assert_eq!(exec("\\s+", "a  b"), Some(vec![Some("  ".into())]));
        // anchors
        assert_eq!(exec("^ab", "abab"), Some(vec![Some("ab".into())]));
        assert_eq!(exec("ab$", "abab"), Some(vec![Some("ab".into())]));
        assert_eq!(exec("ab$", "abax"), None);
        // `\b` and `\B`
        assert_eq!(
            exec("\\bcat\\b", "a cat here"),
            Some(vec![Some("cat".into())])
        );
        assert_eq!(exec("\\bcat\\b", "scatter"), None);
        // `\B`: a non-boundary before and a boundary after
        assert_eq!(exec("\\Boo\\b", "aboo!"), Some(vec![Some("oo".into())]));
    }

    #[test]
    fn quantifiers_greedy_lazy_and_counted() {
        // greedy takes the longest, lazy the shortest
        assert_eq!(exec("a+", "aaab"), Some(vec![Some("aaa".into())]));
        assert_eq!(exec("a+?", "aaab"), Some(vec![Some("a".into())]));
        assert_eq!(exec("a*a", "aaa"), Some(vec![Some("aaa".into())]));
        // lazy: the whole match is as short as it can be
        assert_eq!(exec("a*?a", "aaa"), Some(vec![Some("a".into())]));
        assert_eq!(exec("<.+>", "<a><b>"), Some(vec![Some("<a><b>".into())]));
        assert_eq!(exec("<.+?>", "<a><b>"), Some(vec![Some("<a>".into())]));
        assert_eq!(exec("a?", "baa"), Some(vec![Some("".into())]));
        // counted: {n}, {n,}, {n,m}
        assert_eq!(exec("a{3}", "aaaa"), Some(vec![Some("aaa".into())]));
        assert_eq!(exec("a{2,}", "aaaa"), Some(vec![Some("aaaa".into())]));
        assert_eq!(exec("a{2,3}", "aaaa"), Some(vec![Some("aaa".into())]));
        assert_eq!(exec("a{2,3}?", "aaaa"), Some(vec![Some("aa".into())]));
        assert_eq!(exec("a{4}", "aaa"), None);
        // `{2,1}` is no valid quantifier, so it is literal characters
        assert_eq!(exec("a{2,1}", "a{2,1}"), Some(vec![Some("a{2,1}".into())]));
        // a `{` that opens no quantifier is a literal
        assert_eq!(exec("a{", "xa{y"), Some(vec![Some("a{".into())]));
        assert_eq!(exec("a{1x}", "a{1x}"), Some(vec![Some("a{1x}".into())]));
        // the whole match backs out of a greedy run to let the rest match
        assert_eq!(exec("a+b", "aaab"), Some(vec![Some("aaab".into())]));
    }

    #[test]
    fn alternation_groups_and_captures() {
        assert_eq!(exec("cat|dog", "hotdog"), Some(vec![Some("dog".into())]));
        assert_eq!(
            exec("^(a|b)+$", "abba"),
            Some(vec![Some("abba".into()), Some("a".into())])
        );
        // captures, in order; a group that took no part is undefined
        assert_eq!(
            exec("(a)(b)?(c)", "ac"),
            Some(vec![
                Some("ac".into()),
                Some("a".into()),
                None,
                Some("c".into())
            ])
        );
        // a group under a quantifier keeps its last iteration
        assert_eq!(
            exec("(a|b)+", "ab"),
            Some(vec![Some("ab".into()), Some("b".into())])
        );
        // non-capturing groups do not shift the numbers
        assert_eq!(
            exec("(?:x)(y)", "xy"),
            Some(vec![Some("xy".into()), Some("y".into())])
        );
        // named groups and their `groups` object
        let src = "var m = /(?<year>\\d{4})-(?<month>\\d{2})/.exec('2024-05'); \
                   m.groups.year + ':' + m.groups.month + ':' + m[1]";
        assert_eq!(str_of(src), "2024:05:2024");
        // a named backreference: two of the same character in a row
        assert!(hits("(?<q>o)\\k<q>", "boom"));
        assert!(!hits("(?<q>o)\\k<q>", "bom"));
        assert_eq!(group1("(a)(a)", "aa"), Some("a".into()));
    }

    #[test]
    fn backreferences_and_lookahead() {
        // the greedy run shortens until the backreference fits
        assert_eq!(
            exec("(a+)\\1", "xaaaa"),
            Some(vec![Some("aaaa".into()), Some("aa".into())])
        );
        assert_eq!(
            exec("(ab|cd)\\1", "cdcd"),
            Some(vec![Some("cdcd".into()), Some("cd".into())])
        );
        assert!(hits("(ab)\\1", "abab"));
        // a match anywhere counts: the tail is unanchored
        assert!(hits("(ab)\\1", "ababx"));
        assert!(!hits("^(ab)\\1$", "ababx"));
        // lookaround: zero width, and a lookahead's captures persist
        assert_eq!(
            exec("\\d+(?= dollars)", "100 dollars"),
            Some(vec![Some("100".into())])
        );
        assert_eq!(exec("\\d+(?= dollars)", "100 euros"), None);
        // a negative lookahead and a literal `x` cannot both hold: no match
        assert_eq!(exec("(?!x)x", "yx"), None);
        assert_eq!(
            exec("(?=(a+))a", "aaa"),
            Some(vec![Some("a".into()), Some("aaa".into())])
        );
        // negative lookahead captures do not persist
        assert_eq!(exec("(?!(b))a", "a"), Some(vec![Some("a".into()), None]));
        // lookbehind is refused, with a SyntaxError a script can catch
        assert!(syntax_error_of("var r = /(?<=a)b/;"));
        assert!(syntax_error_of("var r = /(?<!a)b/;"));
    }

    #[test]
    fn flags_i_m_s_y_u() {
        // i: a class folds too, and a negated class keeps excluding
        assert_eq!(
            exec_with("[a-c]+", "i", "ABC"),
            Some(vec![Some("ABC".into())])
        );
        assert!(!hits_with("[^a]", "i", "A"));
        assert!(hits_with("[^a]", "i", "b"));
        // m: ^ and $ per line; without the flag they are whole-string only
        assert_eq!(exec("^b", "a\\nb"), None);
        assert_eq!(exec("^b", "a\\nb"), None);
        assert_eq!(exec_with("^b", "m", "a\\nb"), Some(vec![Some("b".into())]));
        assert_eq!(exec_with("a$", "m", "a\\nb"), Some(vec![Some("a".into())]));
        // s: `.` crosses lines, but only with the flag
        assert_eq!(exec("a.c", "a\\nc"), None);
        let src = "var m = /a.b/s.exec('a\\nb'); m === null ? 'no' : m[0]";
        assert_eq!(str_of(src), "a\nb");
        // y: sticky, driven by lastIndex
        assert_eq!(
            str_of("var r = /a/y; r.lastIndex = 1; r.test('xay') + ' ' + r.lastIndex"),
            "true 2"
        );
        assert_eq!(
            str_of("var r = /a/y; r.lastIndex = 0; r.test('xay') + '' + r.lastIndex"),
            "false0"
        );
        // g: lastIndex walks the whole subject
        assert_eq!(
            str_of(
                "var r = /a/g; var out = ''; \
                 while (r.exec('ababa')) { out += r.lastIndex; } out"
            ),
            "135"
        );
        // the flags read back, in their canonical order
        assert_eq!(str_of("/a/gim.flags"), "gim");
        assert_eq!(
            str_of("/a/gi.global + '' + /a/i.ignoreCase + '' + /a/m.multiline"),
            "truetruetrue"
        );
        assert_eq!(
            str_of("/a/.global + '' + /a/.sticky + '' + /a/.unicode + '' + /a/s.dotAll"),
            "falsefalsefalsetrue"
        );
        assert_eq!(str_of("String(/ab+c/g)"), "/ab+c/g");
        assert_eq!(str_of("/a/.source"), "a");
    }

    #[test]
    fn exec_result_shape() {
        let src = "var m = /b(c)/.exec('abc'); \
                   m.length + ':' + m[0] + ':' + m[1] + ':' + m.index + ':' + m.input";
        assert_eq!(str_of(src), "2:bc:c:1:abc");
        // an unmatched capture is undefined, not absent
        assert_eq!(
            str_of("var m = /(x)?b/.exec('b'); m.length + ':' + m[1]"),
            "2:undefined"
        );
        // `exec` on no match is null, `test` is its shadow
        assert_eq!(str_of("/z/.exec('abc') === null ? 'y' : 'n'"), "y");
        assert_eq!(
            str_of("/b/.test('abc') + '' + /z/.test('abc')"),
            "truefalse"
        );
        // lastIndex only moves for g and y
        assert_eq!(num("var r = /a/; r.exec('aaa'); r.lastIndex"), 0.0);
        // `RegExp(pattern, flags)` and a copy of a regex
        assert_eq!(str_of("new RegExp('a+').test('caaat') + ''"), "true");
        assert_eq!(str_of("new RegExp('a', 'i').test('A') + ''"), "true");
        assert_eq!(
            num("var r = /b/g; r.exec('ab'); var c = new RegExp(r); c.lastIndex"),
            2.0
        );
    }

    #[test]
    fn string_methods_through_regexp() {
        // match: one result without g, all matches with
        assert_eq!(str_of("'a b c'.match(/\\w/)[0]"), "a");
        assert_eq!(str_of("'a b c'.match(/\\w/g).join('|')"), "a|b|c");
        assert_eq!(str_of("'abc'.match(/x/) === null ? 'y' : 'n'"), "y");
        // search
        assert_eq!(num("'abcabc'.search(/cab/)"), 2.0);
        assert_eq!(num("'abc'.search(/x/)"), -1.0);
        // replace: the `$` patterns
        assert_eq!(str_of("'abc'.replace(/(a)(b)/, '$2$1')"), "bac");
        assert_eq!(str_of("'aaa'.replace(/a/, '[$&]')"), "[a]aa");
        assert_eq!(str_of("'abc'.replace(/b/, '$`')"), "aac");
        assert_eq!(str_of("'abc'.replace(/b/, \"$'\")"), "acc");
        assert_eq!(str_of("'ab'.replace(/a(b)/, '$1$1')"), "bb");
        assert_eq!(str_of("'xy'.replace(/x/, '$$')"), "$y");
        // a named group in the replacement
        assert_eq!(
            str_of("'2024-05'.replace(/(?<y>\\d{4})/, '$<y>!')"),
            "2024!-05"
        );
        // replace with a function: match, captures, offset, whole string
        assert_eq!(
            str_of("'abc'.replace(/(b)/, function (m, g1, off, s) { return off + ':' + g1; })"),
            "a1:bc"
        );
        // g replaces all, without g only the first
        assert_eq!(str_of("'aaa'.replace(/a/g, 'b')"), "bbb");
        assert_eq!(str_of("'aaa'.replace(/a/, 'b')"), "baa");
        // an empty match replaces between characters, once per position
        assert_eq!(str_of("'ab'.replace(/x*/g, '-')"), "-a-b-");
        // split: pieces, captures in between, and the limit
        assert_eq!(str_of("'a,b,c'.split(/,/).join('|')"), "a|b|c");
        assert_eq!(str_of("'a1b2c'.split(/\\d/).join('|')"), "a|b|c");
        assert_eq!(str_of("'a1b2c'.split(/(\\d)/).join('|')"), "a|1|b|2|c");
        assert_eq!(str_of("'a,b,c'.split(/,/, 2).join('|')"), "a|b");
        assert_eq!(num("'test'.split(/x*/).length"), 4.0);
        // matchAll needs g, and walks exec results
        assert_eq!(
            str_of(
                "var out = []; \
                 for (var m of 'a1b2'.matchAll(/\\d/g)) { out.push(m[0] + '@' + m.index); } \
                 out.join('|')"
            ),
            "1@1|2@3"
        );
        assert_eq!(
            str_of(
                "try { 'a'.matchAll(/\\d/); 'no'; } \
                 catch (e) { e instanceof TypeError ? 'yes' : 'no'; }"
            ),
            "yes"
        );
    }

    // hardening: a pattern that would backtrack catastrophically stops at
    // the step budget, as a failed match, and the engine is none the worse
    #[test]
    fn catastrophic_backtracking_stops_at_the_budget() {
        let started = std::time::Instant::now();
        let a28 = "a".repeat(28);
        let a50k = "a".repeat(50_000);
        // `(a+)+$` on a subject of `a`s and a final `b`: no match, but a
        // naive engine tries every decomposition
        let r1 = format!("var r = /(a+)+$/; r.test('{a28}b') === false ? 1 : 0");
        assert_eq!(num(&r1), 1.0);
        // `(a|a)*$`: the same shape, one loop deeper
        let r2 = format!("var r = /(a|a)*$/; r.test('{a28}b') === false ? 1 : 0");
        assert_eq!(num(&r2), 1.0);
        // a plain long subject still matches, in time
        let r3 = format!("var r = /a+$/; r.test('{a50k}') === true ? 1 : 0");
        assert_eq!(num(&r3), 1.0);
        // and the engine carries on
        assert_eq!(num("'aaa'.match(/a+/)[0].length"), 3.0);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "the budget took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pattern_errors_are_syntax_errors() {
        // unbalanced groups and classes, an out-of-order range
        assert!(syntax_error_of("var r = new RegExp('(');"));
        assert!(syntax_error_of("var r = new RegExp(')');"));
        assert!(syntax_error_of("var r = new RegExp('[a');"));
        assert!(syntax_error_of("var r = new RegExp('[z-a]');"));
        // `{2,1}` is no quantifier per Annex B, so it is literal text here
        assert!(hits("a{2,1}", "a{2,1}"));
        assert!(syntax_error_of("var r = /(?<n>a)\\k<n>(?<n>b)/;"));
        // a quantified anchor is the anchor (Annex B), a dangling one is not
        assert!(hits("^*", ""));
        assert!(syntax_error_of("var r = /(*a)/;"));
        // a huge count is refused as too large, not built
        assert!(syntax_error_of("var r = /a{1000000000}/;"));
        // lookbehind says what it is
        assert!(syntax_error_of("var r = /(?<=x)y/;"));
        // an unknown or repeated flag is a lex-time error
        assert!(parse("var r = /a/q;").is_err());
        assert!(parse("var r = /a/gg;").is_err());
    }
}
