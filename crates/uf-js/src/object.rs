//! Values beyond the primitives: symbols, and how an object stores its
//! properties. Also the conversions a value goes through on its way to
//! being used (ToPrimitive, ToNumber, ToString, ToPropertyKey).
//!
//! A property is either a data property or an accessor, each with the three
//! attributes writable, enumerable and configurable. What a script creates
//! by assignment has the default attributes, so only the others are stored
//! (`Extra`): an object with ordinary properties holds nothing but its
//! values.
//!
//! Values are reference counted, and a reference cycle is never freed. The
//! engine therefore closes none on its own: a function's prototype object
//! refers back to its function weakly, and the intrinsics are emptied when
//! the interpreter is dropped (`Intrinsics::clear`).
//!
//! Property lookup itself is in `props`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use crate::interp::{Arr, FuncObj, Interp, NativeVal, Obj, Object, Value};
use crate::number::{fmt_num, string_to_number};
use crate::props::{same_object, INVALID_LENGTH};

// ---------------------------------------------------------------- symbols

/// A symbol: a property key that is unique by identity.
pub type Symbol = Rc<SymbolVal>;

#[derive(Debug)]
pub struct SymbolVal {
    /// What `Symbol.prototype.description` gives: `None` for `Symbol()`.
    pub desc: Option<String>,
    /// The well-known symbol this is, one of the `WK_*` constants; 0 for none.
    pub well_known: u8,
    /// A private class name (`#x`): never listed with the property names.
    pub private: bool,
}

impl SymbolVal {
    /// The string `String(sym)` gives.
    pub fn to_symbol_string(&self) -> String {
        if self.private {
            return format!("#{}", self.desc.as_deref().unwrap_or(""));
        }
        match &self.desc {
            None => "Symbol()".to_string(),
            Some(d) => format!("Symbol({d})"),
        }
    }
}

pub(crate) const WK_ITERATOR: u8 = 1;
// the indices of the other well-known symbols live in `WELL_KNOWN` below
pub(crate) const WK_HAS_INSTANCE: u8 = 3;
pub(crate) const WK_TO_STRING_TAG: u8 = 4;
pub(crate) const WK_TO_PRIMITIVE: u8 = 5;
pub(crate) const WK_IS_CONCAT_SPREADABLE: u8 = 7;
pub(crate) const WK_MATCH: u8 = 9;
pub(crate) const WK_REPLACE: u8 = 10;
pub(crate) const WK_SEARCH: u8 = 11;
pub(crate) const WK_SPLIT: u8 = 12;
pub(crate) const WK_MATCH_ALL: u8 = 13;

/// The descriptions of the well-known symbols, by their `WK_*` number.
pub(crate) const WELL_KNOWN: [&str; 14] = [
    "",
    "Symbol.iterator",
    "Symbol.asyncIterator",
    "Symbol.hasInstance",
    "Symbol.toStringTag",
    "Symbol.toPrimitive",
    "Symbol.species",
    "Symbol.isConcatSpreadable",
    "Symbol.unscopables",
    "Symbol.match",
    "Symbol.replace",
    "Symbol.search",
    "Symbol.split",
    "Symbol.matchAll",
];

/// A new symbol, unique from every other.
pub(crate) fn new_symbol(desc: Option<String>, well_known: u8, private: bool) -> Symbol {
    Rc::new(SymbolVal {
        desc,
        well_known,
        private,
    })
}

// ---------------------------------------------------------------- keys

/// A property key once evaluated: a string or a symbol.
#[derive(Clone)]
pub(crate) enum PKey {
    Str(String),
    Sym(Symbol),
}

/// A property key being used.
#[derive(Clone, Copy)]
pub(crate) enum Key<'a> {
    Str(&'a str),
    Sym(&'a Symbol),
}

impl PKey {
    pub(crate) fn as_key(&self) -> Key<'_> {
        match self {
            PKey::Str(s) => Key::Str(s),
            PKey::Sym(s) => Key::Sym(s),
        }
    }

    /// The key as a string, when it is one.
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            PKey::Str(s) => Some(s),
            PKey::Sym(_) => None,
        }
    }
}

impl Key<'_> {
    /// Whether this is the string key `s`.
    pub(crate) fn is(&self, s: &str) -> bool {
        matches!(self, Key::Str(k) if *k == s)
    }

    /// How a message names the key: `'x'` for a string, a symbol as itself.
    pub(crate) fn show(&self) -> String {
        match self {
            Key::Str(s) => format!("'{s}'"),
            Key::Sym(s) => s.to_symbol_string(),
        }
    }
}

/// Whether `k` names an array index: a canonical integer from 0 to 2^32 - 2.
pub(crate) fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || k.len() > 10 || !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if k.len() > 1 && k.starts_with('0') {
        return None;
    }
    k.parse::<u32>().ok().filter(|&i| i != u32::MAX)
}

/// The character at `i` of a string, by code points.
pub(crate) fn char_at(s: &str, i: usize) -> Option<char> {
    s.chars().nth(i)
}

/// How far a prototype chain is walked. `Object.setPrototypeOf` refuses a
/// cycle, so an ordinary chain ends; this is what anything else would hit.
pub(crate) const MAX_CHAIN: usize = 10_000;

// ---------------------------------------------------------------- storage

/// The attributes of a property.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Attrs {
    pub writable: bool,
    pub enumerable: bool,
    pub configurable: bool,
}

impl Attrs {
    /// What assignment creates, and what a plain object literal holds.
    pub(crate) const DATA: Attrs = Attrs {
        writable: true,
        enumerable: true,
        configurable: true,
    };
    /// A built-in method: writable and configurable, but not enumerated.
    pub(crate) const HIDDEN: Attrs = Attrs {
        writable: true,
        enumerable: false,
        configurable: true,
    };
    /// A getter or setter of an object literal or a class body.
    pub(crate) const ACCESSOR: Attrs = Attrs {
        writable: false,
        enumerable: true,
        configurable: true,
    };
    /// A getter or setter a built-in defines.
    pub(crate) const HIDDEN_ACCESSOR: Attrs = Attrs {
        writable: false,
        enumerable: false,
        configurable: true,
    };
    /// Nothing may change any more.
    pub(crate) const LOCKED: Attrs = Attrs {
        writable: false,
        enumerable: false,
        configurable: false,
    };
    /// A function's `name` and `length`.
    pub(crate) const READONLY: Attrs = Attrs {
        writable: false,
        enumerable: false,
        configurable: true,
    };
    /// A function's `prototype`.
    pub(crate) const PROTOTYPE: Attrs = Attrs {
        writable: true,
        enumerable: false,
        configurable: false,
    };
    /// A class's `prototype`: not writable either.
    pub(crate) const CLASS_PROTOTYPE: Attrs = Attrs {
        writable: false,
        enumerable: false,
        configurable: false,
    };
}

impl Default for Attrs {
    /// What `Object.defineProperty` fills in for a field it is not given.
    fn default() -> Self {
        Attrs {
            writable: false,
            enumerable: false,
            configurable: false,
        }
    }
}

/// An accessor property: its getter and setter, either of which may be absent.
#[derive(Clone)]
pub struct Accessor {
    pub get: Option<Value>,
    pub set: Option<Value>,
}

/// One property as stored.
#[derive(Clone)]
pub(crate) enum Slot {
    Data(Value, Attrs),
    Accessor(Accessor, Attrs),
}

impl Slot {
    pub(crate) fn attrs(&self) -> Attrs {
        match self {
            Slot::Data(_, a) | Slot::Accessor(_, a) => *a,
        }
    }
}

/// What an object is besides its properties: the state a built-in keeps.
/// The Map, Set, WeakMap, WeakSet and Date slots are kept ready for those
/// modules, which are installed in a later step of this change.
#[allow(dead_code)]
pub(crate) enum Internal {
    /// `globalThis`: its properties are the global variables.
    Global,
    /// A `new String(s)` object.
    Str(String),
    /// A `new Number(n)` object.
    Num(f64),
    /// A `new Boolean(b)` object.
    Bool(bool),
    /// A `new Symbol(s)` object.
    Sym(Symbol),
    /// A `Date`: milliseconds since the epoch, NaN for an invalid date.
    Date(f64),
    Map(OrderedMap),
    Set(OrderedMap),
    WeakMap(WeakTable),
    WeakSet(WeakTable),
    Iter(IterState),
}

/// What an iterator object has consumed so far.
pub(crate) struct IterState {
    pub kind: IterKind,
    /// The array, array-like, string, map or set being iterated.
    pub target: Value,
    pub next: usize,
    /// The keys a map or a set held when iteration began.
    pub keys: Vec<Value>,
}

/// Which entries an iterator yields. The Map and Set kinds are kept ready
/// for those modules, which are installed in a later step of this change.
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IterKind {
    ArrayKey,
    ArrayValue,
    ArrayEntry,
    /// The characters of a string, one at a time.
    String,
    MapKey,
    MapValue,
    MapEntry,
    Set,
}

/// How a map or set matches keys: primitives by value, the rest by
/// identity. Used by the Map and Set modules, which are installed in a
/// later step of this change.
#[allow(dead_code)]
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum MapKey {
    Num(u64),
    Str(String),
    Bool(bool),
    Null,
    Undef,
    Ptr(usize),
}

impl MapKey {
    #[allow(dead_code)]
    pub(crate) fn of(v: &Value) -> MapKey {
        match v {
            // SameValueZero: NaN equals NaN, and -0 equals +0
            Value::Num(n) if n.is_nan() || *n == 0.0 => MapKey::Num(0),
            Value::Num(n) => MapKey::Num(n.to_bits()),
            Value::Str(s) => MapKey::Str(s.clone()),
            Value::Bool(b) => MapKey::Bool(*b),
            Value::Null => MapKey::Null,
            Value::Undefined => MapKey::Undef,
            other => MapKey::Ptr(value_addr(other).unwrap_or(0)),
        }
    }
}

/// The identity a value has as a key: `None` for a primitive. Used by the
/// Map and Set modules, which are installed in a later step of this change.
#[allow(dead_code)]
pub(crate) fn value_addr(v: &Value) -> Option<usize> {
    match v {
        Value::Object(o) => Some(Rc::as_ptr(o.deref()) as usize),
        Value::Array(a) => Some(Rc::as_ptr(a.deref()) as usize),
        Value::Function(f) => Some(Rc::as_ptr(f.deref()) as usize),
        Value::Native(n) => Some(Rc::as_ptr(n) as usize),
        Value::Symbol(s) => Some(Rc::as_ptr(s) as usize),
        Value::Class(c) => Some(Rc::as_ptr(c.deref()) as usize),
        Value::DomNode(n) => Some(Rc::as_ptr(n) as usize),
        _ => None,
    }
}

use std::ops::Deref;

/// An insertion-ordered map with delete: the entries in order, each still
/// present or deleted, and where each key's entry is. The storage of a
/// `Map` or a `Set`, which are installed in a later step of this change.
#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct OrderedMap {
    pub entries: Vec<Option<(Value, Value)>>,
    index: HashMap<MapKey, usize>,
    live: usize,
}

#[allow(dead_code)]
impl OrderedMap {
    pub(crate) fn len(&self) -> usize {
        self.live
    }

    pub(crate) fn get_index(&self, v: &Value) -> Option<usize> {
        self.index.get(&MapKey::of(v)).copied()
    }

    pub(crate) fn get(&self, v: &Value) -> Option<&Value> {
        self.get_index(v)
            .and_then(|i| self.entries[i].as_ref())
            .map(|(_, value)| value)
    }

    /// Insert or overwrite; false when the key was already there.
    pub(crate) fn insert(&mut self, k: Value, v: Value) -> bool {
        let key = MapKey::of(&k);
        if let Some(&i) = self.index.get(&key) {
            if let Some(entry) = self.entries[i].as_mut() {
                entry.1 = v;
                return false;
            }
        }
        self.entries.push(Some((k, v)));
        self.index.insert(key, self.entries.len() - 1);
        self.live += 1;
        true
    }

    pub(crate) fn remove(&mut self, v: &Value) -> bool {
        let key = MapKey::of(v);
        if let Some(i) = self.index.remove(&key) {
            self.entries[i] = None;
            self.live -= 1;
            // the dead entries must not outnumber the live ones
            if self.entries.len() > 2 * self.live + 16 {
                self.entries.retain(|e| e.is_some());
                let mut index = HashMap::with_capacity(self.entries.len());
                for (i, entry) in self.entries.iter().enumerate() {
                    if let Some((k, _)) = entry {
                        index.insert(MapKey::of(k), i);
                    }
                }
                self.index = index;
            }
            true
        } else {
            false
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
        self.live = 0;
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &(Value, Value)> {
        self.entries.iter().filter_map(Option::as_ref)
    }
}

/// A weak reference a weak collection holds to its key. Used by the
/// WeakMap and WeakSet modules, which are installed in a later step of
/// this change.
#[allow(dead_code)]
pub(crate) enum WeakKey {
    Obj(Weak<RefCell<Obj>>),
    Arr(Weak<RefCell<Arr>>),
    Fun(Weak<RefCell<FuncObj>>),
    Nat(Weak<NativeVal>),
}

#[allow(dead_code)]
impl WeakKey {
    /// The weak reference to `v`, with the address it is keyed by.
    pub(crate) fn new(v: &Value) -> Option<(usize, WeakKey)> {
        let key = match v {
            Value::Object(o) => WeakKey::Obj(Rc::downgrade(o)),
            Value::Array(a) => WeakKey::Arr(Rc::downgrade(a)),
            Value::Function(f) => WeakKey::Fun(Rc::downgrade(f)),
            Value::Native(n) => WeakKey::Nat(Rc::downgrade(n)),
            _ => return None,
        };
        Some((value_addr(v).unwrap_or(0), key))
    }

    fn alive(&self) -> bool {
        match self {
            WeakKey::Obj(w) => w.strong_count() > 0,
            WeakKey::Arr(w) => w.strong_count() > 0,
            WeakKey::Fun(w) => w.strong_count() > 0,
            WeakKey::Nat(w) => w.strong_count() > 0,
        }
    }
}

/// What a `WeakMap` or `WeakSet` holds, by the address of each key. An
/// entry whose key is gone is stale: it is dropped when it is next met.
/// Used by the WeakMap and WeakSet modules, which are installed in a later
/// step of this change.
#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct WeakTable {
    table: HashMap<usize, (WeakKey, Value)>,
}

#[allow(dead_code)]
impl WeakTable {
    pub(crate) fn get(&mut self, addr: usize) -> Option<&Value> {
        if self.table.get(&addr).is_some_and(|(w, _)| !w.alive()) {
            self.table.remove(&addr);
        }
        self.table.get(&addr).map(|(_, v)| v)
    }

    pub(crate) fn has(&mut self, addr: usize) -> bool {
        self.get(addr).is_some()
    }

    pub(crate) fn insert(&mut self, addr: usize, key: WeakKey, value: Value) {
        self.table.insert(addr, (key, value));
    }

    pub(crate) fn remove(&mut self, addr: usize) -> bool {
        self.table.remove(&addr).is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.table.clear();
    }
}

/// Everything about an object that plain properties do not need. Allocated
/// on first use.
pub(crate) struct Extra {
    pub(crate) accessors: HashMap<String, Accessor>,
    /// The attributes of what is not an ordinary data property, by key.
    pub(crate) attrs: HashMap<String, Attrs>,
    /// Symbol-keyed properties, in insertion order.
    pub(crate) symbols: Vec<(Symbol, Slot)>,
    pub(crate) internal: Option<Internal>,
    /// False once `Object.preventExtensions`, `seal` or `freeze` ran.
    pub(crate) extensible: bool,
}

impl Default for Extra {
    fn default() -> Self {
        Extra {
            accessors: HashMap::new(),
            attrs: HashMap::new(),
            symbols: Vec::new(),
            internal: None,
            extensible: true,
        }
    }
}

/// A property descriptor: each field is `Some` where it was given.
#[derive(Default, Clone)]
pub(crate) struct Desc {
    pub value: Option<Value>,
    pub get: Option<Value>,
    pub set: Option<Value>,
    pub writable: Option<bool>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

impl Desc {
    /// A descriptor for a data property with these fields.
    pub(crate) fn data(value: Value, attrs: Attrs) -> Desc {
        Desc {
            value: Some(value),
            writable: Some(attrs.writable),
            enumerable: Some(attrs.enumerable),
            configurable: Some(attrs.configurable),
            ..Desc::default()
        }
    }

    /// Whether it is an accessor descriptor: it names a getter or a setter.
    pub(crate) fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    /// Whether it gives anything at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.value.is_none()
            && self.get.is_none()
            && self.set.is_none()
            && self.writable.is_none()
            && self.enumerable.is_none()
            && self.configurable.is_none()
    }
}

/// The kinds of error the standard constructors make, in the order of
/// `Intrinsics::error_protos`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrKind {
    Error,
    Type,
    Range,
    Syntax,
    Reference,
    Eval,
    Uri,
    Aggregate,
}

impl ErrKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            ErrKind::Error => "Error",
            ErrKind::Type => "TypeError",
            ErrKind::Range => "RangeError",
            ErrKind::Syntax => "SyntaxError",
            ErrKind::Reference => "ReferenceError",
            ErrKind::Eval => "EvalError",
            ErrKind::Uri => "URIError",
            ErrKind::Aggregate => "AggregateError",
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

/// Whether the value is an object: arrays and functions included.
pub(crate) fn is_object(v: &Value) -> bool {
    !matches!(
        v,
        Value::Num(_)
            | Value::Str(_)
            | Value::Bool(_)
            | Value::Undefined
            | Value::Null
            | Value::Symbol(_)
    )
}

/// Whether the value can be called.
pub(crate) fn is_callable(v: &Value) -> bool {
    matches!(v, Value::Function(_) | Value::Native(_) | Value::Class(_))
}

/// The property `key` that is `o`'s own, if any.
pub(crate) fn find_own(o: &Obj, key: Key<'_>) -> Option<Slot> {
    match key {
        Key::Str(k) => {
            if let Some(v) = o.props.get(k) {
                return Some(Slot::Data(v.clone(), o.attrs(k)));
            }
            let extra = o.extra.as_ref()?;
            // an accessor is enumerable and configurable unless told otherwise
            let attrs = extra.attrs.get(k).copied().unwrap_or(Attrs::ACCESSOR);
            extra
                .accessors
                .get(k)
                .map(|a| Slot::Accessor(a.clone(), attrs))
        }
        Key::Sym(s) => o.find_sym(s),
    }
}

/// The named properties of a value: those of an object, of an array (what
/// is not an index or `length`) or of a function object.
pub(crate) fn with_named<T>(v: &Value, with: impl FnOnce(&Obj) -> T) -> Option<T> {
    match v {
        Value::Object(o) => Some(with(&o.borrow())),
        Value::Array(a) => Some(with(&a.borrow().obj)),
        Value::Function(f) => Some(with(&f.borrow().obj)),
        Value::RegExp(re) => Some(with(&re.borrow().obj)),
        _ => None,
    }
}

/// The same, for changing them.
pub(crate) fn with_named_mut<T>(v: &Value, with: impl FnOnce(&mut Obj) -> T) -> Option<T> {
    match v {
        Value::Object(o) => Some(with(&mut o.borrow_mut())),
        Value::Array(a) => Some(with(&mut a.borrow_mut().obj)),
        Value::Function(f) => Some(with(&mut f.borrow_mut().obj)),
        Value::RegExp(re) => Some(with(&mut re.borrow_mut().obj)),
        _ => None,
    }
}

// ---------------------------------------------------------------- Obj

impl Obj {
    /// An object whose prototype is `proto` and that holds nothing else.
    pub(crate) fn with_proto(proto: Option<Value>) -> Self {
        Obj {
            props: HashMap::new(),
            order: Vec::new(),
            proto,
            owner: None,
            extra: None,
        }
    }

    /// A shared new object with the prototype `proto`.
    pub(crate) fn new_object(proto: Option<Value>) -> Object {
        Object::from(Rc::new(RefCell::new(Obj::with_proto(proto))))
    }

    /// The rarely used part, created on first use.
    pub(crate) fn extras_mut(&mut self) -> &mut Extra {
        self.extra.get_or_insert_with(Box::default)
    }

    /// Whether a property may still be added.
    pub(crate) fn is_extensible(&self) -> bool {
        self.extra.as_ref().is_none_or(|x| x.extensible)
    }

    /// The attributes of the data property `k`: the default ones, unless
    /// `Object.defineProperty` or a freeze set others.
    pub(crate) fn attrs(&self, k: &str) -> Attrs {
        self.extra
            .as_ref()
            .and_then(|x| x.attrs.get(k).copied())
            .unwrap_or(Attrs::DATA)
    }

    /// The symbol-keyed property `s`, if it is there.
    pub(crate) fn find_sym(&self, s: &Symbol) -> Option<Slot> {
        self.extra
            .as_ref()?
            .symbols
            .iter()
            .find(|(k, _)| Rc::ptr_eq(k, s))
            .map(|(_, slot)| slot.clone())
    }

    /// The symbol keys, in the order they were added.
    pub(crate) fn syms(&self) -> Vec<Symbol> {
        self.extra
            .as_ref()
            .map(|x| x.symbols.iter().map(|(s, _)| s.clone()).collect())
            .unwrap_or_default()
    }

    /// Create or replace `k` as a data property with the attributes `a`.
    pub(crate) fn define_data(&mut self, k: &str, v: Value, a: Attrs) {
        if self.props.insert(k.to_string(), v).is_none() {
            let fresh = self
                .extra
                .as_ref()
                .is_none_or(|x| !x.accessors.contains_key(k));
            if fresh {
                self.order.push(k.to_string());
            }
        }
        if a == Attrs::DATA {
            // the attributes need no record
            if let Some(x) = &mut self.extra {
                x.accessors.remove(k);
                x.attrs.remove(k);
            }
        } else {
            let x = self.extras_mut();
            x.accessors.remove(k);
            x.attrs.insert(k.to_string(), a);
        }
    }

    /// Create or replace `k` as an accessor property with the attributes `a`.
    pub(crate) fn define_accessor(&mut self, k: &str, acc: Accessor, a: Attrs) {
        if self.props.remove(k).is_none()
            && self
                .extra
                .as_ref()
                .is_none_or(|x| !x.accessors.contains_key(k))
        {
            self.order.push(k.to_string());
        }
        let x = self.extras_mut();
        x.accessors.insert(k.to_string(), acc);
        set_attrs(&mut x.attrs, k, a);
    }

    /// Create or replace the symbol-keyed property `s`.
    pub(crate) fn define_sym(&mut self, s: &Symbol, slot: Slot) {
        let x = self.extras_mut();
        match x.symbols.iter_mut().find(|(k, _)| Rc::ptr_eq(k, s)) {
            Some((_, old)) => *old = slot,
            None => x.symbols.push((s.clone(), slot)),
        }
    }

    /// Remove `k`, whatever kind of property it is.
    pub(crate) fn remove_any(&mut self, k: &str) {
        self.order.retain(|n| n != k);
        self.props.remove(k);
        if let Some(x) = &mut self.extra {
            x.accessors.remove(k);
            x.attrs.remove(k);
        }
    }

    /// Remove the symbol-keyed property `s`.
    pub(crate) fn remove_sym(&mut self, s: &Symbol) {
        if let Some(x) = &mut self.extra {
            x.symbols.retain(|(k, _)| !Rc::ptr_eq(k, s));
        }
    }

    /// The string keys in the order a script sees them: the array indices
    /// ascending, then the rest as they were created.
    pub(crate) fn ordered_strings(&self) -> Vec<String> {
        let mut indices: Vec<u32> = Vec::new();
        let mut rest = Vec::new();
        for k in &self.order {
            match array_index(k) {
                Some(i) => indices.push(i),
                None => rest.push(k.clone()),
            }
        }
        indices.sort_unstable();
        indices
            .into_iter()
            .map(|i| i.to_string())
            .chain(rest)
            .collect()
    }

    /// The internal slot, when the object is one a built-in made.
    pub(crate) fn internal(&self) -> Option<&Internal> {
        self.extra.as_ref().and_then(|x| x.internal.as_ref())
    }

    pub(crate) fn set_internal(&mut self, i: Internal) {
        self.extras_mut().internal = Some(i);
    }
}

/// Record the attributes of `k` when they are not the default ones, and
/// forget them when they are.
pub(crate) fn set_attrs(attrs: &mut HashMap<String, Attrs>, k: &str, a: Attrs) {
    if a == Attrs::DATA {
        attrs.remove(k);
    } else {
        attrs.insert(k.to_string(), a);
    }
}

// ---------------------------------------------------------------- conversion

/// Which primitive type an object is asked to turn into.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hint {
    Number,
    String,
    Default,
}

// The `to_*` conversions take `&mut self`: a conversion may run script
// (an object's `valueOf`), which needs the whole interpreter.
#[allow(clippy::wrong_self_convention)]
impl Interp {
    /// An error object of the given kind, now in flight as a thrown value;
    /// the string returned is what the error travels as.
    pub(crate) fn error(&mut self, kind: ErrKind, msg: impl Into<String>) -> String {
        let msg = msg.into();
        if let Ok(v) = crate::builtins_error::make_error(self, kind, Some(msg.clone())) {
            self.thrown = Some((msg.clone(), v));
        }
        msg
    }

    pub(crate) fn type_error(&mut self, msg: impl Into<String>) -> String {
        self.error(ErrKind::Type, msg)
    }

    pub(crate) fn range_error(&mut self, msg: impl Into<String>) -> String {
        self.error(ErrKind::Range, msg)
    }

    /// Make `v` the value in flight; the string returned is the error it
    /// travels as, and a `catch` takes `v` back for it (`take_thrown`).
    pub(crate) fn throw_value(&mut self, v: Value) -> String {
        let msg = match self.to_string(&v) {
            Ok(m) => m,
            Err(e) => return e,
        };
        self.thrown = Some((msg.clone(), v));
        msg
    }

    /// The value a `catch` clause binds for the error `msg`: the value that
    /// was thrown, or the message itself when it is only a message.
    pub(crate) fn take_thrown(&mut self, msg: &str) -> Value {
        if self.thrown.as_ref().is_some_and(|(m, _)| m == msg) {
            self.thrown
                .take()
                .map(|(_, v)| v)
                .unwrap_or(Value::Undefined)
        } else {
            Value::Str(msg.to_string())
        }
    }

    /// `ToPrimitive`.
    pub(crate) fn to_primitive(&mut self, v: &Value, hint: Hint) -> Result<Value, String> {
        if !is_object(v) || matches!(v, Value::DomNode(_) | Value::StyleProxy(_)) {
            return Ok(v.clone());
        }
        self.enter()?;
        let r = self.to_primitive_object(v, hint);
        self.depth -= 1;
        r
    }

    fn to_primitive_object(&mut self, v: &Value, hint: Hint) -> Result<Value, String> {
        if let Some(tp) = self.sym_method(v, WK_TO_PRIMITIVE)? {
            let name = match hint {
                Hint::Number => "number",
                Hint::String => "string",
                Hint::Default => "default",
            };
            let r = self.call_value(&tp, vec![Value::Str(name.into())], Some(v.clone()))?;
            if !is_object(&r) {
                return Ok(r);
            }
            return Err(self.type_error("Cannot convert object to primitive value"));
        }
        let names: [&str; 2] = match hint {
            Hint::String => ["toString", "valueOf"],
            _ => ["valueOf", "toString"],
        };
        for name in names {
            let m = self.get_member(v, name)?;
            if is_callable(&m) {
                let r = self.call_value(&m, Vec::new(), Some(v.clone()))?;
                if !is_object(&r) {
                    return Ok(r);
                }
            }
        }
        Err(self.type_error("Cannot convert object to primitive value"))
    }

    /// The method `v[Symbol.<well-known>]`, when it is callable.
    pub(crate) fn sym_method(&mut self, v: &Value, wk: u8) -> Result<Option<Value>, String> {
        let sym = self.intr.wk(wk);
        match self.get_key(v, Key::Sym(&sym))? {
            m if is_callable(&m) => Ok(Some(m)),
            _ => Ok(None),
        }
    }

    /// `ToNumber`.
    pub(crate) fn to_number(&mut self, v: &Value) -> Result<f64, String> {
        match v {
            Value::Num(n) => Ok(*n),
            Value::Str(s) => Ok(string_to_number(s)),
            Value::Bool(b) => Ok(u8::from(*b) as f64),
            Value::Undefined => Ok(f64::NAN),
            Value::Null => Ok(0.0),
            other => {
                let p = self.to_primitive(other, Hint::Number)?;
                Ok(match p {
                    Value::Num(n) => n,
                    Value::Str(ref s) => string_to_number(s),
                    Value::Bool(b) => u8::from(b) as f64,
                    Value::Null => 0.0,
                    _ => f64::NAN,
                })
            }
        }
    }

    /// `ToString`, as a script sees it.
    pub(crate) fn to_string(&mut self, v: &Value) -> Result<String, String> {
        match v {
            Value::Str(s) => Ok(s.clone()),
            Value::Num(n) => {
                let s = fmt_num(*n);
                if s.len() > self.max_string_len() {
                    return Err(self.range_error(INVALID_LENGTH));
                }
                Ok(s)
            }
            Value::Bool(b) => Ok(if *b { "true" } else { "false" }.to_string()),
            Value::Undefined => Ok("undefined".to_string()),
            Value::Null => Ok("null".to_string()),
            Value::Symbol(_) => Err(self.type_error("Cannot convert a Symbol value to a string")),
            Value::DomNode(_) | Value::StyleProxy(_) => v.str_value_limited(self.max_string_len()),
            other => match self.to_primitive(other, Hint::String)? {
                Value::Symbol(_) => {
                    Err(self.type_error("Cannot convert a Symbol value to a string"))
                }
                p => self.to_string(&p),
            },
        }
    }

    /// The string form of `v` inside an error message. A value too long to
    /// convert, or one whose conversion throws, is named rather than let
    /// the message fail.
    pub(crate) fn describe(&mut self, v: &Value) -> String {
        self.to_string(v)
            .unwrap_or_else(|_| "[too long to convert]".into())
    }

    /// The string form of `v` for concatenation: the string itself when it
    /// is one, so that joining strings copies each of them only once.
    pub(crate) fn text_of<'a>(
        &mut self,
        v: &'a Value,
    ) -> Result<std::borrow::Cow<'a, str>, String> {
        match v {
            Value::Str(s) => Ok(std::borrow::Cow::Borrowed(s)),
            other => self.to_string(other).map(std::borrow::Cow::Owned),
        }
    }

    /// `ToPropertyKey`.
    pub(crate) fn to_property_key(&mut self, v: &Value) -> Result<PKey, String> {
        match v {
            Value::Symbol(s) => Ok(PKey::Sym(s.clone())),
            Value::Str(s) => Ok(PKey::Str(s.clone())),
            Value::Num(n) => Ok(PKey::Str(fmt_num(*n))),
            Value::Undefined => Ok(PKey::Str("undefined".into())),
            Value::Null => Ok(PKey::Str("null".into())),
            Value::Bool(b) => Ok(PKey::Str(if *b { "true" } else { "false" }.into())),
            other => match self.to_primitive(other, Hint::String)? {
                Value::Symbol(s) => Ok(PKey::Sym(s)),
                p => Ok(PKey::Str(self.to_string(&p)?)),
            },
        }
    }

    /// `ToObject`: the object form of a primitive, as the built-in methods
    /// that work on a receiver need it.
    pub(crate) fn to_object(&mut self, v: &Value) -> Result<Value, String> {
        let proto = match v {
            Value::Undefined | Value::Null => {
                return Err(self.type_error(format!(
                    "Cannot convert {} to object",
                    if matches!(v, Value::Undefined) {
                        "undefined"
                    } else {
                        "null"
                    }
                )));
            }
            Value::Str(_) => self.intr.string_proto.clone(),
            Value::Num(_) => self.intr.number_proto.clone(),
            Value::Bool(_) => self.intr.boolean_proto.clone(),
            Value::Symbol(_) => self.intr.symbol_proto.clone(),
            other => return Ok(other.clone()),
        };
        let o = Obj::new_object(Some(Value::Object(proto)));
        let internal = match v {
            Value::Str(s) => Internal::Str(s.clone()),
            Value::Num(n) => Internal::Num(*n),
            Value::Bool(b) => Internal::Bool(*b),
            Value::Symbol(s) => Internal::Sym(s.clone()),
            _ => unreachable!(),
        };
        o.borrow_mut().set_internal(internal);
        Ok(Value::Object(o))
    }

    /// `ToInt32`.
    pub(crate) fn to_int32(&mut self, v: &Value) -> Result<i32, String> {
        Ok(to_int32(self.to_number(v)?))
    }

    /// `ToUint32`.
    pub(crate) fn to_uint32(&mut self, v: &Value) -> Result<u32, String> {
        Ok(to_uint32(self.to_number(v)?))
    }

    /// `ToLength`: an integer from 0 to 2^53 - 1.
    pub(crate) fn to_length(&mut self, v: &Value) -> Result<f64, String> {
        let n = self.to_number(v)?;
        Ok(if n.is_nan() || n <= 0.0 {
            0.0
        } else {
            n.floor().min(9_007_199_254_740_991.0)
        })
    }

    /// `ToIntegerOrInfinity`.
    pub(crate) fn to_integer(&mut self, v: &Value) -> Result<f64, String> {
        let n = self.to_number(v)?;
        Ok(if n.is_nan() { 0.0 } else { n.trunc() })
    }

    /// The receiver a built-in method was called on.
    pub(crate) fn take_this(&mut self) -> Value {
        self.native_this.clone().unwrap_or(Value::Undefined)
    }

    /// `v` as a callable, or a TypeError.
    pub(crate) fn callable(&mut self, v: &Value) -> Result<Value, String> {
        if is_callable(v) {
            Ok(v.clone())
        } else {
            let d = self.describe(v);
            Err(self.type_error(format!("{d} is not a function")))
        }
    }

    /// `requireObjectCoercible`: `undefined` and `null` have no properties.
    pub(crate) fn coercible(&mut self, v: &Value) -> Result<(), String> {
        if matches!(v, Value::Undefined | Value::Null) {
            let name = if matches!(v, Value::Undefined) {
                "undefined"
            } else {
                "null"
            };
            return Err(self.type_error(format!("Cannot convert {name} to object")));
        }
        Ok(())
    }

    /// The index `i` of something `len` long: negative counts from the end.
    pub(crate) fn rel_index(&mut self, i: Option<&Value>, len: f64) -> Result<usize, String> {
        let n = match i {
            None | Some(Value::Undefined) => 0.0,
            Some(v) => self.to_integer(v)?,
        };
        Ok(relative_index(n, len))
    }
}

/// `n` as an index into `len`: negative counts from the end; then clamped.
pub(crate) fn relative_index(n: f64, len: f64) -> usize {
    let i = if n < 0.0 { n + len } else { n };
    if i.is_nan() || i < 0.0 {
        0
    } else if i > len {
        len as usize
    } else {
        i as usize
    }
}

/// ToInt32: the low 32 bits of a number's integer part, as a signed integer.
pub(crate) fn to_int32(x: f64) -> i32 {
    if !x.is_finite() || x == 0.0 {
        return 0;
    }
    let m = x.trunc().rem_euclid(4294967296.0);
    if m >= 2147483648.0 {
        (m - 4294967296.0) as i32
    } else {
        m as i32
    }
}

/// ToUint32: the low 32 bits of a number's integer part.
pub(crate) fn to_uint32(x: f64) -> u32 {
    if !x.is_finite() || x == 0.0 {
        0
    } else {
        x.trunc().rem_euclid(4294967296.0) as u32
    }
}

/// `SameValue`: `===`, except that NaN equals NaN and +0 differs from -0.
pub(crate) fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Num(x), Value::Num(y)) => {
            if x.is_nan() && y.is_nan() {
                true
            } else {
                x == y && x.is_sign_negative() == y.is_sign_negative()
            }
        }
        _ => crate::interp::strict_eq(a, b) || same_object(a, b),
    }
}

/// `SameValueZero`: `SameValue`, except that +0 equals -0.
pub(crate) fn same_value_zero(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Num(x), Value::Num(y)) => x == y || (x.is_nan() && y.is_nan()),
        _ => crate::interp::strict_eq(a, b) || same_object(a, b),
    }
}
