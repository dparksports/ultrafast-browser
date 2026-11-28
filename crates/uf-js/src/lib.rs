//! Hand-rolled ES5-ish JavaScript interpreter: lexer, recursive-descent
//! parser, tree-walking evaluator with closures, objects, arrays, try/catch.
//! DOM bindings are injected by the host via `Interp::set_dom_hooks`.

pub mod interp;
pub mod lexer;
pub mod parser;

pub use interp::{
    fmt_num, strict_eq, Closure, DomMemberFn, DomSetMemberFn, Interp, NativeFn, NativeVal, Obj,
    Value,
};
pub use lexer::Tok;
pub use parser::{parse, Expr, FuncDef, Prop, Stmt};

use std::cell::RefCell;
use std::rc::Rc;

/// Install standard globals: Math, console, parseInt/parseFloat, isNaN,
/// String/Number/Boolean, setTimeout/clearTimeout (host-provided stubs the
/// shell overrides).
pub fn install_builtins(it: &mut Interp) {
    let g = it.global.clone();

    // console
    let console = Rc::new(std::cell::RefCell::new(Obj::default()));
    let log: NativeFn = Rc::new(|it, args| {
        let line = args
            .iter()
            .map(|v| v.str_value())
            .collect::<Vec<_>>()
            .join(" ");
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
                let line = args
                    .iter()
                    .map(|v| v.str_value())
                    .collect::<Vec<_>>()
                    .join(" ");
                it.output.push(format!("ERR {line}"));
                eprintln!("[js:err] {line}");
                Ok(Value::Undefined)
            }),
        })),
    );
    g.declare("console", Value::Object(console));

    // Math
    let math = Rc::new(std::cell::RefCell::new(Obj::default()));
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
            f: Rc::new(|_it, args| {
                let a = args.first().map(|v| v.num()).unwrap_or(f64::NAN);
                let b = args.get(1).map(|v| v.num()).unwrap_or(f64::NAN);
                Ok(Value::Num(a.powf(b)))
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
            f: Rc::new(|_it, args| {
                let s = args.first().map(|v| v.str_value()).unwrap_or_default();
                let n: f64 = s
                    .trim()
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '-' || *c == '+')
                    .collect::<String>()
                    .parse()
                    .unwrap_or(f64::NAN);
                Ok(Value::Num(n))
            }),
        })),
    );
    g.declare(
        "parseFloat",
        Value::Native(Rc::new(NativeVal {
            name: "parseFloat".into(),
            f: Rc::new(|_it, args| {
                let s = args.first().map(|v| v.str_value()).unwrap_or_default();
                let b: Vec<char> = s.trim_start().chars().collect();
                let mut end = 0usize;
                let mut seen_digit = false;
                let mut seen_dot = false;
                let mut i = 0usize;
                if matches!(b.first(), Some('+') | Some('-')) {
                    i = 1;
                }
                while i < b.len() {
                    let c = b[i];
                    if c.is_ascii_digit() {
                        seen_digit = true;
                        end = i + 1;
                    } else if c == '.' && !seen_dot {
                        seen_dot = true;
                        end = i + 1;
                    } else if (c == 'e' || c == 'E') && seen_digit {
                        // exponent marker; sign after it is fine
                    } else {
                        break;
                    }
                    i += 1;
                }
                let text: String = b[..end].iter().collect();
                let n: f64 = text.parse().unwrap_or(f64::NAN);
                Ok(Value::Num(n))
            }),
        })),
    );
    g.declare(
        "isNaN",
        Value::Native(Rc::new(NativeVal {
            name: "isNaN".into(),
            f: Rc::new(|_it, args| {
                Ok(Value::Bool(
                    args.first().map(|v| v.num()).unwrap_or(f64::NAN).is_nan(),
                ))
            }),
        })),
    );
    g.declare(
        "String",
        Value::Native(Rc::new(NativeVal {
            name: "String".into(),
            f: Rc::new(|_it, args| {
                Ok(Value::Str(
                    args.first().map(|v| v.str_value()).unwrap_or_default(),
                ))
            }),
        })),
    );
    g.declare(
        "Number",
        Value::Native(Rc::new(NativeVal {
            name: "Number".into(),
            f: Rc::new(|_it, args| Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0)))),
        })),
    );
    g.declare(
        "Boolean",
        Value::Native(Rc::new(NativeVal {
            name: "Boolean".into(),
            f: Rc::new(|_it, args| {
                Ok(Value::Bool(
                    args.first().map(|v| v.truthy()).unwrap_or(false),
                ))
            }),
        })),
    );

    g.declare("NaN", Value::Num(f64::NAN));
    g.declare("Infinity", Value::Num(f64::INFINITY));

    // JSON
    let json = Rc::new(std::cell::RefCell::new(Obj::default()));
    json.borrow_mut().set(
        "parse",
        Value::Native(Rc::new(NativeVal {
            name: "parse".into(),
            f: Rc::new(|_it, args| {
                let s = args.first().map(|v| v.str_value()).unwrap_or_default();
                json_parse(&s)
            }),
        })),
    );
    json.borrow_mut().set(
        "stringify",
        Value::Native(Rc::new(NativeVal {
            name: "stringify".into(),
            f: Rc::new(|_it, args| {
                Ok(Value::Str(json_stringify(
                    &args.first().cloned().unwrap_or(Value::Undefined),
                )))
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
                let msg = args.first().map(|v| v.str_value()).unwrap_or_default();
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

/// JSON.parse / JSON.stringify (recursive, no reviver/indent options).
fn json_parse(text: &str) -> Result<Value, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pos = 0usize;
    let v = json_value(&chars, &mut pos)?;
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

fn json_value(c: &[char], pos: &mut usize) -> Result<Value, String> {
    json_skip_ws(c, pos);
    match c.get(*pos) {
        Some('{') => {
            *pos += 1;
            let o = Rc::new(RefCell::new(Obj::default()));
            json_skip_ws(c, pos);
            if c.get(*pos) == Some(&'}') {
                *pos += 1;
                return Ok(Value::Object(o));
            }
            loop {
                json_skip_ws(c, pos);
                let key = match json_value(c, pos)? {
                    Value::Str(s) => s,
                    _ => return Err("object keys must be strings".into()),
                };
                json_skip_ws(c, pos);
                if c.get(*pos) != Some(&':') {
                    return Err("expected ':'".into());
                }
                *pos += 1;
                let v = json_value(c, pos)?;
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
            let a = Rc::new(RefCell::new(Vec::new()));
            json_skip_ws(c, pos);
            if c.get(*pos) == Some(&']') {
                *pos += 1;
                return Ok(Value::Array(a));
            }
            loop {
                let v = json_value(c, pos)?;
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
            while *pos < c.len() {
                let ch = c[*pos];
                *pos += 1;
                match ch {
                    '"' => return Ok(Value::Str(s)),
                    '\\' => match c.get(*pos) {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some('r') => s.push('\r'),
                        Some(other) => s.push(*other),
                        None => return Err("bad escape".into()),
                    },
                    other => s.push(other),
                }
            }
            Err("unterminated string".into())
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

fn json_stringify_value(v: &Value, out: &mut String) {
    match v {
        Value::Str(s) => {
            out.push('"');
            for ch in s.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\t' => out.push_str("\\t"),
                    '\r' => out.push_str("\\r"),
                    other => out.push(other),
                }
            }
            out.push('"');
        }
        Value::Num(n) => out.push_str(&fmt_num(*n)),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Null | Value::Undefined => out.push_str("null"),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.borrow().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_stringify_value(item, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            let mut first = true;
            for (k, val) in o.borrow().props.iter() {
                if matches!(
                    val,
                    Value::Undefined | Value::Function(_) | Value::Native(_)
                ) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                out.push('"');
                out.push_str(k);
                out.push_str("\":");
                json_stringify_value(val, out);
            }
            out.push('}');
        }
        _ => out.push_str("null"),
    }
}

pub fn json_stringify(v: &Value) -> String {
    let mut out = String::new();
    json_stringify_value(v, &mut out);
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
