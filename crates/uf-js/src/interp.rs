//! JS interpreter: values, scope chain, statement/expression evaluation,
//! builtin methods (String/Array), with receivers captured at property-get
//! time. DOM bindings are injected by the host as native functions.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;

use crate::parser::{Expr, ForInit, FuncDef, Prop, Stmt, VarKind};
use uf_dom::NodeRef;

// ---------------------------------------------------------------- values

pub type NativeFn = Rc<dyn Fn(&mut Interp, Vec<Value>) -> Result<Value, String>>;

// (Value has manual Debug below; Clone derived on the enum)
#[derive(Clone)]
pub enum Value {
    Num(f64),
    Str(String),
    Bool(bool),
    Undefined,
    Null,
    Object(Rc<RefCell<Obj>>),
    Array(Rc<RefCell<Vec<Value>>>),
    Function(Rc<Closure>),
    Native(Rc<NativeVal>),
    Class(Rc<ClassVal>),
    DomNode(NodeRef),
    /// `.style` accessor over a DOM node's inline style attribute.
    StyleProxy(NodeRef),
}

pub struct NativeVal {
    pub name: String,
    pub f: NativeFn,
}

#[derive(Default)]
pub struct Obj {
    pub props: HashMap<String, Value>,
}

impl Obj {
    pub fn get(&self, k: &str) -> Value {
        self.props.get(k).cloned().unwrap_or(Value::Undefined)
    }

    pub fn set(&mut self, k: &str, v: Value) {
        self.props.insert(k.to_string(), v);
    }
}

pub struct Closure {
    pub def: Rc<FuncDef>,
    pub env: Rc<Env>,
    /// `this` binding for method-style calls (None = global).
    pub this: Option<Value>,
}

pub struct Env {
    vars: RefCell<HashMap<String, Value>>,
    parent: Option<Rc<Env>>,
    // true at function/global scope: `var` declarations hoist here
    pub fn_scope: bool,
}

impl Env {
    pub fn new(parent: Option<Rc<Env>>) -> Rc<Env> {
        Rc::new(Env {
            vars: RefCell::new(HashMap::new()),
            parent,
            fn_scope: false,
        })
    }

    // function-scope environment (var hoisting target)
    pub fn new_function(parent: Option<Rc<Env>>) -> Rc<Env> {
        Rc::new(Env {
            vars: RefCell::new(HashMap::new()),
            parent,
            fn_scope: true,
        })
    }

    // declare in the nearest function-or-global scope (`var` hoisting)
    pub fn declare_var(&self, name: &str, v: Value) {
        if self.fn_scope {
            self.declare(name, v);
        } else if let Some(p) = &self.parent {
            p.declare_var(name, v);
        } else {
            self.declare(name, v);
        }
    }

    pub fn lookup(&self, name: &str) -> Option<Value> {
        if let Some(v) = self.vars.borrow().get(name) {
            return Some(v.clone());
        }
        self.parent.as_ref().and_then(|p| p.lookup(name))
    }

    pub fn declare(&self, name: &str, v: Value) {
        self.vars.borrow_mut().insert(name.to_string(), v);
    }

    fn assign(&self, name: &str, v: Value) -> bool {
        if self.vars.borrow().contains_key(name) {
            self.vars.borrow_mut().insert(name.to_string(), v);
            true
        } else if let Some(p) = &self.parent {
            p.assign(name, v)
        } else {
            false
        }
    }
}

impl Value {
    pub fn truthy(&self) -> bool {
        match self {
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
            Value::Bool(b) => *b,
            Value::Undefined | Value::Null => false,
            _ => true,
        }
    }

    pub fn num(&self) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::Str(s) => s.trim().parse().unwrap_or(f64::NAN),
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            _ => f64::NAN,
        }
    }

    pub fn str_value(&self) -> String {
        match self {
            Value::Num(n) => fmt_num(*n),
            Value::Str(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Undefined => "undefined".into(),
            Value::Null => "null".into(),
            Value::Object(_) => "[object Object]".into(),
            Value::Array(a) => {
                let items: Vec<String> = a
                    .borrow()
                    .iter()
                    .map(|v| match v {
                        Value::Undefined | Value::Null => String::new(),
                        other => other.str_value(),
                    })
                    .collect();
                items.join(",")
            }
            Value::Function(f) => format!(
                "function {}() {{ [code] }}",
                f.def.name.as_deref().unwrap_or("")
            ),
            Value::Native(n) => format!("function {}() {{ [native code] }}", n.name),
            Value::DomNode(_) => "[object Node]".into(),
            Value::StyleProxy(_) => "[object CSSStyleDeclaration]".into(),
            Value::Class(_) => "[class]".into(),
        }
    }
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Bool(_) => "boolean",
            Value::Undefined => "undefined",
            Value::Null
            | Value::Object(_)
            | Value::Array(_)
            | Value::DomNode(_)
            | Value::StyleProxy(_)
            | Value::Class(_) => "object",
            Value::Function(_) | Value::Native(_) => "function",
        }
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.str_value())
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        strict_eq(self, other)
    }
}

pub fn fmt_num(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        let mut s = String::new();
        let _ = write!(s, "{n}");
        s
    }
}

// ---------------------------------------------------------------- interp

#[derive(Debug, Clone, Copy, PartialEq)]
enum Flow {
    Normal,
    Return,
    Break,
    Continue,
}

pub struct Interp {
    pub global: Rc<Env>,
    pub output: Vec<String>, // console.log sink
    depth: usize,
    dom_member: DomMemberFn,
    dom_set_member: DomSetMemberFn,
}

impl Default for Interp {
    fn default() -> Self {
        Self::new()
    }
}

impl Interp {
    pub fn new() -> Self {
        let no_get: DomMemberFn =
            Rc::new(|_it, _obj, key| Err(format!("DOM access unavailable: {key}")));
        let no_set: DomSetMemberFn =
            Rc::new(|_it, _obj, key, _v| Err(format!("DOM write unavailable: {key}")));
        Interp {
            global: Env::new(None),
            output: Vec::new(),
            depth: 0,
            dom_member: no_get,
            dom_set_member: no_set,
        }
    }

    /// Evaluate a parsed program.
    pub fn run(&mut self, stmts: &[Stmt]) -> Result<Value, String> {
        let mut last = Value::Undefined;
        for s in stmts {
            let g = self.global.clone();
            let (v, _) = self.exec_stmt(s, &g)?;
            if !matches!(v, Value::Undefined) {
                last = v;
            }
        }
        Ok(last)
    }

    fn exec_block(&mut self, stmts: &[Stmt], env: &Rc<Env>) -> Result<(Value, Flow), String> {
        for s in stmts {
            let (v, f) = self.exec_stmt(s, env)?;
            if f != Flow::Normal {
                return Ok((v, f));
            }
        }
        Ok((Value::Undefined, Flow::Normal))
    }

    fn exec_stmt(&mut self, stmt: &Stmt, env: &Rc<Env>) -> Result<(Value, Flow), String> {
        if self.depth > 500 {
            return Err("maximum call depth exceeded".into());
        }
        match stmt {
            Stmt::ClassDecl(def) => {
                // declare the class value (constructor + methods attached at construction)
                let v = self.eval(&Expr::Class(def.clone()), env)?;
                env.declare(&def.name, v);
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Empty => Ok((Value::Undefined, Flow::Normal)),
            Stmt::Expr(e) => {
                let v = self.eval(e, env)?;
                Ok((v, Flow::Normal))
            }
            Stmt::Var(decls, kind) => {
                for (binding, init) in decls {
                    let v = match init {
                        Some(e) => self.eval(e, env)?,
                        None => Value::Undefined,
                    };
                    // var hoists to function scope; let/const are block-scoped
                    self.bind(binding.clone(), v, *kind, env)?;
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Func(def) => {
                env.declare(
                    def.name.as_deref().unwrap_or(""),
                    Value::Function(Rc::new(Closure {
                        def: def.clone(),
                        env: env.clone(),
                        this: None,
                    })),
                );
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::If { c, t, e } => {
                if self.eval(c, env)?.truthy() {
                    self.exec_stmt(t, env)
                } else if let Some(e) = e {
                    self.exec_stmt(e, env)
                } else {
                    Ok((Value::Undefined, Flow::Normal))
                }
            }
            Stmt::While { c, body } => {
                while self.eval(c, env)?.truthy() {
                    let (_, f) = self.exec_stmt(body, env)?;
                    match f {
                        Flow::Break => break,
                        Flow::Return => return Ok((Value::Undefined, Flow::Return)),
                        _ => {}
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::ForOf {
                decl,
                iterable,
                body,
            } => {
                let it_val = self.eval(iterable, env)?;
                let items: Vec<Value> = match &it_val {
                    Value::Array(a) => a.borrow().clone(),
                    Value::Str(s) => s.chars().map(|c| Value::Str(c.into())).collect(),
                    other => {
                        return Err(format!("{} is not iterable", other.str_value()));
                    }
                };
                for item in items {
                    let loop_env = Env::new(Some(env.clone()));
                    if let Some((kind, name)) = decl {
                        match kind {
                            VarKind::Var => loop_env.declare_var(name, item.clone()),
                            _ => loop_env.declare(name, item.clone()),
                        }
                    }
                    let (_, f) = self.exec_stmt(body, &loop_env)?;
                    match f {
                        Flow::Break => break,
                        Flow::Return => return Ok((Value::Undefined, Flow::Return)),
                        _ => {}
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                let loop_env = Env::new(Some(env.clone()));
                match init {
                    Some(ForInit::Var(decls, kind)) => {
                        for (binding, e) in decls {
                            let v = match e {
                                Some(e) => self.eval(e, &loop_env)?,
                                None => Value::Undefined,
                            };
                            self.bind(binding.clone(), v, *kind, &loop_env)?;
                        }
                    }
                    Some(ForInit::Expr(e)) => {
                        self.eval(e, &loop_env)?;
                    }
                    None => {}
                }
                while match cond {
                    Some(c) => self.eval(c, &loop_env)?.truthy(),
                    None => true,
                } {
                    let (_, f) = self.exec_stmt(body, &loop_env)?;
                    match f {
                        Flow::Break => break,
                        Flow::Return => return Ok((Value::Undefined, Flow::Return)),
                        _ => {}
                    }
                    if let Some(u) = update {
                        self.eval(u, &loop_env)?;
                    }
                }
                Ok((Value::Undefined, Flow::Normal))
            }
            Stmt::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e, env)?,
                    None => Value::Undefined,
                };
                Ok((v, Flow::Return))
            }
            Stmt::Block(stmts) => {
                let block_env = Env::new(Some(env.clone()));
                self.exec_block(stmts, &block_env)
            }
            Stmt::Break => Ok((Value::Undefined, Flow::Break)),
            Stmt::Continue => Ok((Value::Undefined, Flow::Continue)),
            Stmt::Throw(e) => {
                let v = self.eval(e, env)?;
                Err(v.str_value())
            }
            Stmt::Try {
                body,
                param,
                catch,
                final_,
            } => {
                let block_env = Env::new(Some(env.clone()));
                let (value, flow) = match self.exec_block(body, &block_env) {
                    Err(msg) => {
                        if let Some((catch_stmts, cp)) = catch.as_ref().zip(param.as_deref()) {
                            let cenv = Env::new(Some(env.clone()));
                            cenv.declare(cp, Value::Str(msg));
                            self.exec_block(catch_stmts, &cenv)?
                        } else {
                            return Err(msg);
                        }
                    }
                    Ok(ok) => ok,
                };
                if let Some(fin) = final_ {
                    let fenv = Env::new(Some(env.clone()));
                    self.exec_block(fin, &fenv)?;
                }
                Ok((value, flow))
            }
        }
    }

    pub fn eval(&mut self, e: &Expr, env: &Rc<Env>) -> Result<Value, String> {
        match e {
            Expr::Num(v) => Ok(Value::Num(*v)),
            Expr::Str(s) => Ok(Value::Str(s.clone())),
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Null => Ok(Value::Null),
            Expr::Undefined => Ok(Value::Undefined),
            Expr::Ident(name) => Ok(env.lookup(name).unwrap_or(Value::Undefined)),
            Expr::Class(def) => Ok(Value::Class(Rc::new(ClassVal {
                name: def.name.clone(),
                ctor: def.ctor.clone(),
                methods: def.methods.clone(),
                statics: def.statics.clone(),
                env: env.clone(),
            }))),
            Expr::Func(def) => Ok(Value::Function(Rc::new(Closure {
                def: def.clone(),
                env: env.clone(),
                this: None,
            }))),
            Expr::Object(props) => {
                let obj = Rc::new(RefCell::new(Obj::default()));
                for (k, v) in props {
                    let val = self.eval(v, env)?;
                    obj.borrow_mut().set(k, val);
                }
                Ok(Value::Object(obj))
            }
            Expr::Array(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(self.eval(item, env)?);
                }
                Ok(Value::Array(Rc::new(RefCell::new(vals))))
            }
            Expr::New { callee, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                let f = self.eval(callee, env)?;
                self.construct(&f, vals)
            }
            Expr::Cond { c, t, f } => {
                if self.eval(c, env)?.truthy() {
                    self.eval(t, env)
                } else {
                    self.eval(f, env)
                }
            }
            Expr::Logical { op, l, r } => {
                let lv = self.eval(l, env)?;
                match (*op, lv.truthy()) {
                    ("&&", true) => self.eval(r, env),
                    ("&&", false) => Ok(lv),
                    ("||", true) => Ok(lv),
                    ("||", false) => self.eval(r, env),
                    _ => unreachable!(),
                }
            }
            Expr::Unary { op, e } => {
                let v = self.eval(e, env)?;
                match *op {
                    "!" => Ok(Value::Bool(!v.truthy())),
                    "-" => Ok(Value::Num(-v.num())),
                    "typeof" => {
                        let is_undef_ident = if let Expr::Ident(n) = &**e {
                            env.lookup(n).is_none()
                        } else {
                            false
                        };
                        Ok(Value::Str(if is_undef_ident {
                            "undefined".to_string()
                        } else {
                            v.type_name().to_string()
                        }))
                    }
                    // single-threaded engine: every awaited value is already
                    // settled, so await just unwraps to the value
                    "await" => Ok(v),
                    _ => unreachable!(),
                }
            }
            Expr::Update { op, post, target } => {
                let old = self.eval(target, env)?.num();
                let new = if *op == "++" { old + 1.0 } else { old - 1.0 };
                self.assign_to(target, Value::Num(new), env)?;
                Ok(if *post {
                    Value::Num(old)
                } else {
                    Value::Num(new)
                })
            }
            Expr::Binary { op, l, r } => {
                let lv = self.eval(l, env)?;
                let rv = self.eval(r, env)?;
                self.binary(op, lv, rv)
            }
            Expr::Assign { target, op, value } => {
                let rhs = self.eval(value, env)?;
                let final_v = if *op == "=" {
                    rhs
                } else {
                    let cur = self.eval(target, env)?;
                    self.binary(&op[0..1], cur, rhs)?
                };
                self.assign_to(target, final_v.clone(), env)?;
                Ok(final_v)
            }
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = match prop {
                    Prop::Ident(name) => name.clone(),
                    Prop::Computed(ix) => self.eval(ix, env)?.str_value(),
                };
                self.get_member(&ov, &key)
            }
            Expr::Call { callee, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                // method call: evaluate the receiver once, bind `this`
                if let Expr::Member { obj, prop } = &**callee {
                    let ov = self.eval(obj, env)?;
                    let key = match prop {
                        Prop::Ident(name) => name.clone(),
                        Prop::Computed(ix) => self.eval(ix, env)?.str_value(),
                    };
                    let f = self.get_member(&ov, &key)?;
                    return self.call_value(&f, vals, Some(ov));
                }
                let f = self.eval(callee, env)?;
                self.call_value(&f, vals, None)
            }
        }
    }

    fn binary(&mut self, op: &str, lv: Value, rv: Value) -> Result<Value, String> {
        let v = match op {
            "+" => {
                if matches!(lv, Value::Str(_)) || matches!(rv, Value::Str(_)) {
                    Value::Str(format!("{}{}", lv.str_value(), rv.str_value()))
                } else {
                    Value::Num(lv.num() + rv.num())
                }
            }
            "-" => Value::Num(lv.num() - rv.num()),
            "*" => Value::Num(lv.num() * rv.num()),
            "/" => Value::Num(lv.num() / rv.num()),
            "%" => Value::Num(lv.num() % rv.num()),
            "<" | ">" | "<=" | ">=" => {
                let cmp = if matches!(lv, Value::Str(_)) && matches!(rv, Value::Str(_)) {
                    let (a, b) = (lv.str_value(), rv.str_value());
                    match op {
                        "<" => a < b,
                        ">" => a > b,
                        "<=" => a <= b,
                        _ => a >= b,
                    }
                } else {
                    let (a, b) = (lv.num(), rv.num());
                    if a.is_nan() || b.is_nan() {
                        false
                    } else {
                        match op {
                            "<" => a < b,
                            ">" => a > b,
                            "<=" => a <= b,
                            _ => a >= b,
                        }
                    }
                };
                Value::Bool(cmp)
            }
            "==" => Value::Bool(loose_eq(&lv, &rv)),
            "!=" => Value::Bool(!loose_eq(&lv, &rv)),
            "===" => Value::Bool(strict_eq(&lv, &rv)),
            "!==" => Value::Bool(!strict_eq(&lv, &rv)),
            _ => return Err(format!("unknown operator {op}")),
        };
        Ok(v)
    }

    fn assign_to(&mut self, target: &Expr, value: Value, env: &Rc<Env>) -> Result<(), String> {
        match target {
            Expr::Ident(name) => {
                if !env.assign(name, value.clone()) {
                    // implicit global
                    self.global.declare(name, value);
                }
                Ok(())
            }
            Expr::Member { obj, prop } => {
                let ov = self.eval(obj, env)?;
                let key = match prop {
                    Prop::Ident(name) => name.clone(),
                    Prop::Computed(ix) => self.eval(ix, env)?.str_value(),
                };
                self.set_member(&ov, &key, value)
            }
            _ => Err("invalid assignment target".into()),
        }
    }

    /// Property get; array/string methods capture their receiver.
    pub fn get_member(&mut self, obj: &Value, key: &str) -> Result<Value, String> {
        match obj {
            Value::Array(a) => {
                let recv = a.clone();
                if let Ok(ix) = key.parse::<usize>() {
                    return Ok(a.borrow().get(ix).cloned().unwrap_or(Value::Undefined));
                }
                match key {
                    "length" => Ok(Value::Num(a.borrow().len() as f64)),
                    "push" => Ok(native("push", move |_it, mut args| {
                        recv.borrow_mut().extend(args.drain(..));
                        Ok(Value::Num(recv.borrow().len() as f64))
                    })),
                    "pop" => Ok(native("pop", move |_it, _args| {
                        Ok(recv.borrow_mut().pop().unwrap_or(Value::Undefined))
                    })),
                    "join" => Ok(native("join", move |_it, args| {
                        let sep = args
                            .first()
                            .map(|v| v.str_value())
                            .unwrap_or_else(|| ",".into());
                        let items: Vec<String> = recv
                            .borrow()
                            .iter()
                            .map(|v| match v {
                                Value::Undefined | Value::Null => String::new(),
                                o => o.str_value(),
                            })
                            .collect();
                        Ok(Value::Str(items.join(&sep)))
                    })),
                    "indexOf" => Ok(native("indexOf", move |_it, args| {
                        let want = args.first().cloned().unwrap_or(Value::Undefined);
                        let idx = recv
                            .borrow()
                            .iter()
                            .position(|v| strict_eq(v, &want))
                            .map(|i| i as f64)
                            .unwrap_or(-1.0);
                        Ok(Value::Num(idx))
                    })),
                    "includes" => Ok(native("includes", move |_it, args| {
                        let want = args.first().cloned().unwrap_or(Value::Undefined);
                        Ok(Value::Bool(
                            recv.borrow().iter().any(|v| strict_eq(v, &want)),
                        ))
                    })),
                    "map" => Ok(native("map", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items: Vec<Value> = recv
                            .borrow()
                            .iter()
                            .enumerate()
                            .map(|(i, v)| {
                                it.call_value(&cb, vec![v.clone(), Value::Num(i as f64)], None)
                                    .unwrap_or(Value::Undefined)
                            })
                            .collect();
                        Ok(Value::Array(Rc::new(RefCell::new(items))))
                    })),
                    "filter" => Ok(native("filter", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items: Vec<Value> = recv
                            .borrow()
                            .iter()
                            .enumerate()
                            .filter(|(i, v)| {
                                it.call_value(&cb, vec![(*v).clone(), Value::Num(*i as f64)], None)
                                    .map(|r| r.truthy())
                                    .unwrap_or(false)
                            })
                            .map(|(_, v)| v.clone())
                            .collect();
                        Ok(Value::Array(Rc::new(RefCell::new(items))))
                    })),
                    "forEach" => Ok(native("forEach", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let items = recv.borrow().clone();
                        for (i, v) in items.iter().enumerate() {
                            let _ = it.call_value(&cb, vec![v.clone(), Value::Num(i as f64)], None);
                        }
                        Ok(Value::Undefined)
                    })),
                    "reduce" => Ok(native("reduce", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        let init = args.get(1).cloned();
                        let items = recv.borrow().clone();
                        let had_init = init.is_some();
                        let mut acc = match init {
                            Some(v) => v,
                            None => match items.first() {
                                Some(v) => v.clone(),
                                None => {
                                    return Err("reduce of empty array with no initial value".into())
                                }
                            },
                        };
                        let start = if had_init { 0 } else { 1 };
                        for (i, v) in items.iter().enumerate().skip(start) {
                            acc = it.call_value(
                                &cb,
                                vec![acc.clone(), v.clone(), Value::Num(i as f64)],
                                None,
                            )?;
                        }
                        Ok(acc)
                    })),
                    "find" => Ok(native("find", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        for (i, v) in recv.borrow().iter().enumerate() {
                            if it
                                .call_value(&cb, vec![v.clone(), Value::Num(i as f64)], None)
                                .map(|r| r.truthy())
                                .unwrap_or(false)
                            {
                                return Ok(v.clone());
                            }
                        }
                        Ok(Value::Undefined)
                    })),
                    "some" => Ok(native("some", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        for (i, v) in recv.borrow().iter().enumerate() {
                            if it
                                .call_value(&cb, vec![v.clone(), Value::Num(i as f64)], None)
                                .map(|r| r.truthy())
                                .unwrap_or(false)
                            {
                                return Ok(Value::Bool(true));
                            }
                        }
                        Ok(Value::Bool(false))
                    })),
                    "every" => Ok(native("every", move |it, args| {
                        let cb = args.first().cloned().unwrap_or(Value::Undefined);
                        for (i, v) in recv.borrow().iter().enumerate() {
                            if !it
                                .call_value(&cb, vec![v.clone(), Value::Num(i as f64)], None)
                                .map(|r| r.truthy())
                                .unwrap_or(true)
                            {
                                return Ok(Value::Bool(false));
                            }
                        }
                        Ok(Value::Bool(true))
                    })),
                    "slice" => Ok(native("slice", move |_it, args| {
                        let len = recv.borrow().len() as f64;
                        let start = norm_index(args.first().map(|v| v.num()).unwrap_or(0.0), len);
                        let end = norm_index(args.get(1).map(|v| v.num()).unwrap_or(len), len);
                        let out: Vec<Value> =
                            recv.borrow()[start as usize..end.max(start) as usize].to_vec();
                        Ok(Value::Array(Rc::new(RefCell::new(out))))
                    })),
                    _ => Ok(Value::Undefined),
                }
            }
            Value::Str(s) => {
                let recv = s.clone();
                match key {
                    "length" => Ok(Value::Num(s.chars().count() as f64)),
                    "toUpperCase" => Ok(native("toUpperCase", move |_it, _a| {
                        Ok(Value::Str(recv.to_uppercase()))
                    })),
                    "toLowerCase" => Ok(native("toLowerCase", move |_it, _a| {
                        Ok(Value::Str(recv.to_lowercase()))
                    })),
                    "trim" => Ok(native("trim", move |_it, _a| {
                        Ok(Value::Str(recv.trim().into()))
                    })),
                    "slice" => Ok(native("slice", move |_it, args| {
                        let chars: Vec<char> = recv.chars().collect();
                        let len = chars.len() as f64;
                        let start = norm_index(args.first().map(|v| v.num()).unwrap_or(0.0), len);
                        let end = norm_index(args.get(1).map(|v| v.num()).unwrap_or(len), len);
                        let e = (end.max(start) as usize).min(chars.len());
                        Ok(Value::Str(chars[start as usize..e].iter().collect()))
                    })),
                    "indexOf" => Ok(native("indexOf", move |_it, args| {
                        let needle = args.first().map(|v| v.str_value()).unwrap_or_default();
                        Ok(Value::Num(
                            recv.find(&needle)
                                .map(|b| recv[..b].chars().count() as f64)
                                .unwrap_or(-1.0),
                        ))
                    })),
                    "includes" => Ok(native("includes", move |_it, args| {
                        let needle = args.first().map(|v| v.str_value()).unwrap_or_default();
                        Ok(Value::Bool(recv.contains(&needle)))
                    })),
                    "charAt" => Ok(native("charAt", move |_it, args| {
                        let i = args.first().map(|v| v.num()).unwrap_or(0.0) as usize;
                        Ok(Value::Str(
                            recv.chars().nth(i).map(String::from).unwrap_or_default(),
                        ))
                    })),
                    "split" => Ok(native("split", move |_it, args| {
                        let parts: Vec<Value> = match args.first().map(|v| v.str_value()) {
                            None => vec![Value::Str(recv.clone())],
                            Some(sep) if sep.is_empty() => {
                                recv.chars().map(|c| Value::Str(c.into())).collect()
                            }
                            Some(sep) => recv
                                .split(&sep)
                                .map(|p| Value::Str(p.to_string()))
                                .collect(),
                        };
                        Ok(Value::Array(Rc::new(RefCell::new(parts))))
                    })),
                    "replace" => Ok(native("replace", move |_it, args| {
                        let from = args.first().map(|v| v.str_value()).unwrap_or_default();
                        let to = args.get(1).map(|v| v.str_value()).unwrap_or_default();
                        Ok(Value::Str(recv.replacen(&from, &to, 1)))
                    })),
                    "concat" => Ok(native("concat", move |_it, args| {
                        let mut s = recv.clone();
                        for a in args {
                            s.push_str(&a.str_value());
                        }
                        Ok(Value::Str(s))
                    })),
                    _ => Ok(Value::Undefined),
                }
            }
            Value::Undefined | Value::Null => Err(format!(
                "Cannot read properties of undefined (reading '{key}')"
            )),
            Value::Class(cv) => {
                // static members live on the class itself
                for (sname, sdef) in &cv.statics {
                    if sname == key {
                        return Ok(Value::Function(Rc::new(Closure {
                            def: Rc::new(sdef.clone()),
                            env: cv.env.clone(),
                            this: None,
                        })));
                    }
                }
                Ok(Value::Undefined)
            }
            Value::Object(o) => Ok(o.borrow().get(key)),
            // DOM property access is host-provided via `dom_get_member` hook
            Value::DomNode(_) | Value::StyleProxy(_) => Rc::clone(&self.dom_member)(self, obj, key),
            _ => Ok(Value::Undefined),
        }
    }

    pub fn set_member(&mut self, obj: &Value, key: &str, value: Value) -> Result<(), String> {
        match obj {
            Value::Object(o) => {
                o.borrow_mut().set(key, value);
                Ok(())
            }
            Value::Array(a) => {
                if key == "length" {
                    let n = value.num() as usize;
                    a.borrow_mut().truncate(n);
                    return Ok(());
                }
                if let Ok(i) = key.parse::<usize>() {
                    let mut arr = a.borrow_mut();
                    if i >= arr.len() {
                        arr.resize(i + 1, Value::Undefined);
                    }
                    arr[i] = value;
                    return Ok(());
                }
                Err(format!("cannot set {key:?} on array"))
            }
            Value::StyleProxy(_) | Value::DomNode(_) => {
                let hook = Rc::clone(&self.dom_set_member);
                hook(self, obj, key, value)
            }
            _ => Ok(()), // silent no-op like JS on primitives
        }
    }

    /// Call any callable value. `this` = method receiver if any.
    pub fn call_value(
        &mut self,
        f: &Value,
        args: Vec<Value>,
        this: Option<Value>,
    ) -> Result<Value, String> {
        match f {
            Value::Native(n) => (n.f)(self, args),
            Value::Function(cl) => {
                if self.depth > 500 {
                    return Err("maximum call depth exceeded".into());
                }
                self.depth += 1;
                let env = Env::new_function(Some(cl.env.clone()));
                for (i, p) in cl.def.params.iter().enumerate() {
                    let v = match args.get(i) {
                        Some(v) => v.clone(),
                        None => match &p.default {
                            Some(d) => self.eval(d, &env)?,
                            None => Value::Undefined,
                        },
                    };
                    env.declare(&p.name, v);
                }
                // call-site receiver wins over creation-time binding
                if let Some(t) = &this {
                    env.declare("this", t.clone());
                }
                let result = self.exec_block(&cl.def.body, &env);
                self.depth -= 1;
                match result? {
                    (v, Flow::Return) => Ok(v),
                    _ => Ok(Value::Undefined),
                }
            }
            Value::DomNode(_) => Err("cannot call a DOM node".into()),
            other => Err(format!("{} is not a function", other.str_value())),
        }
    }
}

/// Host hooks for DOM values (set by the shell before running page scripts).
pub type DomMemberFn = Rc<dyn Fn(&mut Interp, &Value, &str) -> Result<Value, String>>;
pub type DomSetMemberFn = Rc<dyn Fn(&mut Interp, &Value, &str, Value) -> Result<(), String>>;

impl Interp {
    /// Install DOM property accessors (UF shell provides the implementation).
    pub fn set_dom_hooks(&mut self, get: DomMemberFn, set: DomSetMemberFn) {
        self.dom_member = get;
        self.dom_set_member = set;
    }
}

fn norm_index(i: f64, len: f64) -> f64 {
    let i = if i < 0.0 { i + len } else { i };
    i.clamp(0.0, len)
}

pub fn strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Num(x), Value::Num(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Undefined, Value::Undefined) => true,
        (Value::Null, Value::Null) => true,
        (Value::DomNode(x), Value::DomNode(y)) => x.borrow().id == y.borrow().id,
        (Value::Object(x), Value::Object(y)) => Rc::ptr_eq(x, y),
        (Value::Array(x), Value::Array(y)) => Rc::ptr_eq(x, y),
        (Value::Function(x), Value::Function(y)) => Rc::ptr_eq(x, y),
        (Value::Native(x), Value::Native(y)) => Rc::ptr_eq(&x.f, &y.f),
        _ => false,
    }
}

pub fn loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
        (Value::Num(_), Value::Num(_))
        | (Value::Str(_), Value::Str(_))
        | (Value::Bool(_), Value::Bool(_)) => strict_eq(a, b),
        (Value::Num(_), Value::Str(_)) | (Value::Str(_), Value::Num(_)) => a.num() == b.num(),
        (Value::Bool(_), _) => loose_eq(&Value::Num(a.num()), b),
        (_, Value::Bool(_)) => loose_eq(a, &Value::Num(b.num())),
        _ => strict_eq(a, b),
    }
}

fn native<F>(name: &str, f: F) -> Value
where
    F: Fn(&mut Interp, Vec<Value>) -> Result<Value, String> + 'static,
{
    Value::Native(Rc::new(NativeVal {
        name: name.to_string(),
        f: Rc::new(f),
    }))
}

impl Interp {
    /// `new F(args)`: fresh object as `this`; constructor returning an object
    /// wins, otherwise the fresh object comes back.
    pub fn construct(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
        let fresh = Value::Object(Rc::new(RefCell::new(Obj::default())));
        match f {
            Value::Class(cv) => {
                // fresh object + attach instance methods
                if let Value::Object(o) = &fresh {
                    for (mname, mdef) in &cv.methods {
                        let clos = Value::Function(Rc::new(Closure {
                            def: Rc::new(mdef.clone()),
                            env: cv.env.clone(),
                            this: None,
                        }));
                        o.borrow_mut().set(mname, clos);
                    }
                }
                // run the constructor with this = fresh
                if let Some(ctor) = &cv.ctor {
                    let clos = Value::Function(Rc::new(Closure {
                        def: Rc::new(ctor.clone()),
                        env: cv.env.clone(),
                        this: None,
                    }));
                    let mut call_args = vec![fresh.clone()];
                    call_args.extend(args);
                    // strip the synthetic `this` we just pushed: call with real args
                    call_args.remove(0);
                    self.call_value(&clos, call_args, Some(fresh.clone()))?;
                }
                Ok(fresh)
            }
            Value::Function(cl) => {
                if self.depth > 500 {
                    return Err("maximum call depth exceeded".into());
                }
                self.depth += 1;
                let env = Env::new_function(Some(cl.env.clone()));
                for (i, p) in cl.def.params.iter().enumerate() {
                    let v = match args.get(i) {
                        Some(v) => v.clone(),
                        None => match &p.default {
                            Some(d) => self.eval(d, &env)?,
                            None => Value::Undefined,
                        },
                    };
                    env.declare(&p.name, v);
                }
                env.declare("this", fresh.clone());
                let result = self.exec_block(&cl.def.body, &env);
                self.depth -= 1;
                match result? {
                    (v, Flow::Return) => match v {
                        Value::Object(_) | Value::DomNode(_) => Ok(v),
                        _ => Ok(fresh),
                    },
                    _ => Ok(fresh),
                }
            }
            Value::Native(n) => {
                // native constructors receive the fresh object as first arg
                (n.f)(self, {
                    let mut a = vec![fresh.clone()];
                    a.extend(args);
                    a
                })
            }
            _ => Err(format!("{} is not a constructor", f.str_value())),
        }
    }
}

impl Interp {
    /// Bind a (possibly destructuring) pattern to a value.
    pub fn bind(
        &mut self,
        binding: crate::parser::Binding,
        v: Value,
        kind: crate::parser::VarKind,
        env: &Rc<Env>,
    ) -> Result<(), String> {
        use crate::parser::Binding as B;
        let declare = |name: &str, val: Value, env: &Rc<Env>, kind: VarKind| match kind {
            VarKind::Var => env.declare_var(name, val),
            _ => env.declare(name, val),
        };
        match binding {
            B::Ident(name) => {
                declare(&name, v, env, kind);
                Ok(())
            }
            B::Object(pairs) => {
                for (prop, local) in pairs {
                    let item = self.get_member(&v, &prop)?;
                    declare(&local, item, env, kind);
                }
                Ok(())
            }
            B::Array(names) => {
                let arr = match &v {
                    Value::Array(a) => a.borrow().clone(),
                    _ => return Err("array destructuring requires an array".into()),
                };
                for (i, n) in names.into_iter().enumerate() {
                    let item = arr.get(i).cloned().unwrap_or(Value::Undefined);
                    declare(&n, item, env, kind);
                }
                Ok(())
            }
        }
    }
}

pub struct ClassVal {
    pub name: String,
    pub ctor: Option<FuncDef>,
    pub methods: Vec<(String, FuncDef)>,
    pub statics: Vec<(String, FuncDef)>,
    pub env: Rc<Env>,
}
