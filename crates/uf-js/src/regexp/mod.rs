//! Regular expressions: the engine (`regexp/engine`), the `RegExp`
//! object, and what a `Value::RegExp` carries.
//!
//! A regex value is a shared cell (`RegExp`), like the engine's other
//! shared structures: its `lastIndex` is an ordinary property on its own
//! property map, so a script can read and write it, and the compiled
//! program is cached for every use after the first.
//!
//! The subject of a match is a slice of code points, and the indices a
//! result reports are code-point based, like every index this engine's
//! string modules give.

pub(crate) mod engine;

use std::collections::HashMap;
use std::rc::Rc;

use crate::interp::Obj;
use engine::{compile, Compiled};

/// A regex value: the pattern as written, its flags, the compiled
/// program once made, and the properties a script hung on it
/// (`lastIndex` among them).
pub struct RegExpData {
    /// The pattern between the slashes, as written.
    pub source: String,
    /// The flags, as written, in any order.
    pub flags: String,
    /// The compiled program, made on first use.
    compiled: Option<Rc<Compiled>>,
    /// The properties of this one regex value.
    pub obj: Obj,
}

impl RegExpData {
    /// A new regex: the pattern and flags are compiled now, and a bad
    /// pattern is the SyntaxError the constructor throws.
    pub(crate) fn new(source: String, flags: String) -> Result<RegExpData, String> {
        let mut data = RegExpData {
            source: source.clone(),
            flags: flags.clone(),
            compiled: None,
            obj: Obj::default(),
        };
        data.compile_now()?;
        // `lastIndex`: writable, not enumerated, not configurable
        data.obj.define_data(
            "lastIndex",
            crate::interp::Value::Num(0.0),
            crate::object::Attrs {
                writable: true,
                enumerable: false,
                configurable: false,
            },
        );
        Ok(data)
    }

    /// Compile the pattern, or name what is wrong with it.
    fn compile_now(&mut self) -> Result<(), String> {
        let compiled = compile(&self.source, &self.flags)?;
        self.compiled = Some(Rc::new(compiled));
        Ok(())
    }

    /// The compiled program, compiling on first use.
    pub(crate) fn compiled(&self) -> Option<Rc<Compiled>> {
        self.compiled.clone()
    }

    /// Whether the pattern has the flag.
    pub(crate) fn has_flag(&self, f: char) -> bool {
        self.flags.contains(f)
    }

    /// The group index a name names, for `exec`'s `groups` object.
    pub(crate) fn group_index(&self, name: &str) -> Option<usize> {
        self.compiled
            .as_ref()
            .and_then(|c| c.program.names.get(name).copied())
    }

    /// The names of the pattern's groups, in capture order.
    pub(crate) fn group_names(&self) -> HashMap<usize, String> {
        let mut out = HashMap::new();
        if let Some(c) = &self.compiled {
            let mut by_index: Vec<(&String, &usize)> = c.program.names.iter().collect();
            by_index.sort_by_key(|(_, i)| **i);
            for (name, i) in by_index {
                out.insert(*i, name.clone());
            }
        }
        out
    }
}
