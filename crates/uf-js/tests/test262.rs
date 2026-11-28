//! test262 conformance run. The suite is not vendored and is NOT part of the
//! default test run: it takes a quarter of an hour in a debug build. Opt in
//! by pointing `TEST262_PATH` at a test262 checkout, preferably with
//! `cargo test --release -p uf-js --test test262 -- --nocapture`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use uf_js::{install_builtins, parse, Interp, Stmt};

/// Pass-count floor: the suite may only improve. Measured on the fixed
/// engine (9103 of 102529 variants), rounded down to a multiple of 500.
const BASELINE: usize = 9000;

/// Statements and loop iterations one test may execute.
const FUEL: u64 = 20_000_000;

/// Ok when the test variant passes, Err(reason) otherwise.
type Outcome = Result<(), String>;

#[test]
fn test262() {
    let Some(root) = std::env::var_os("TEST262_PATH").map(PathBuf::from) else {
        println!("test262: skipped (set TEST262_PATH to a test262 checkout to run it)");
        return;
    };
    if !root.is_dir() {
        println!("test262: skipped ({} not found)", root.display());
        return;
    }
    let verbose = std::env::var_os("TEST262_VERBOSE").is_some();
    let started = std::time::Instant::now();
    // the evaluator recurses: it needs a much larger stack than default
    let handle = std::thread::Builder::new()
        .name("test262".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || run_suite(&root, verbose))
        .unwrap();
    let report = handle
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));

    let pct = 100.0 * report.passed as f64 / report.total.max(1) as f64;
    println!(
        "test262: passed {} of {} ({pct:.2}%)",
        report.passed, report.total
    );
    println!(
        "test262: {} failed, {:?}",
        report.total - report.passed,
        started.elapsed()
    );
    println!("test262: most common failure messages:");
    for (msg, n) in report.top_messages(30) {
        println!("{n:>7}  {msg}");
    }
    if verbose {
        // <workspace>/target/test262-failures.txt, wherever the test is run from
        let target = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .map(|workspace| workspace.join("target"))
            .filter(|t| t.is_dir())
            .unwrap_or_else(|| PathBuf::from("target"));
        let out = target.join("test262-failures.txt");
        if let Some(dir) = out.parent().map(Path::to_path_buf) {
            let _ = std::fs::create_dir_all(dir);
        }
        let list = report
            .failures
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        match std::fs::write(&out, list) {
            Ok(()) => println!("test262: failing tests listed in {}", out.display()),
            Err(e) => println!("test262: could not write {}: {e}", out.display()),
        }
    }
    assert!(
        report.passed >= BASELINE,
        "test262: passed {} of {}, baseline is {BASELINE}",
        report.passed,
        report.total
    );
}

struct Report {
    passed: usize,
    total: usize,
    /// failure message -> number of test variants that produced it
    messages: HashMap<String, usize>,
    failures: Vec<PathBuf>,
}

impl Report {
    fn record(&mut self, path: &Path, msg: String) {
        *self.messages.entry(first_line(&msg)).or_default() += 1;
        self.failures.push(path.to_path_buf());
    }

    fn top_messages(&self, n: usize) -> Vec<(&str, usize)> {
        let mut all: Vec<(&str, usize)> = self
            .messages
            .iter()
            .map(|(m, c)| (m.as_str(), *c))
            .collect();
        // most common first, then by message, so the output is stable
        all.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        all.truncate(n);
        all
    }
}

fn run_suite(root: &Path, verbose: bool) -> Report {
    let mut files = Vec::new();
    let dir = root.join("test");
    if let Err(e) = collect(&dir, &mut files) {
        panic!("test262: cannot read {}: {e}", dir.display());
    }
    files.sort();

    // an engine panic is a failure of that one test, shown with its message
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let mut harness = Harness {
        dir: root.join("harness"),
        cache: HashMap::new(),
        run_errors: HashMap::new(),
    };
    let mut report = Report {
        passed: 0,
        total: 0,
        messages: HashMap::new(),
        failures: Vec::new(),
    };
    for path in &files {
        // lossy: undecodable bytes are a (decent) parse error, not a crash
        let src = match std::fs::read(path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                report.total += 1;
                report.record(path, format!("read: {e}"));
                continue;
            }
        };
        let fm = frontmatter(&src);
        if fm.flags.iter().any(|f| f == "module" || f == "raw") {
            continue;
        }
        let h = match harness.get(&fm.includes) {
            Ok(h) => h,
            Err(e) => {
                // every variant fails the same way
                report.total += variants(&fm.flags).count();
                for _ in variants(&fm.flags) {
                    report.record(path, e.clone());
                }
                continue;
            }
        };
        for strict in variants(&fm.flags) {
            report.total += 1;
            if verbose && report.total.is_multiple_of(5000) {
                eprintln!(
                    "test262: {} variants, {} passed",
                    report.total, report.passed
                );
            }
            let phase = fm.negative_phase.as_deref();
            match guarded(|| run_variant(&h, &src, strict, phase)) {
                Ok(()) => report.passed += 1,
                Err(msg) => {
                    if let Some(e) = msg.strip_prefix("harness: ") {
                        harness
                            .run_errors
                            .entry(fm.includes.join(","))
                            .or_insert_with(|| e.to_string());
                    }
                    report.record(path, msg);
                }
            }
        }
    }
    std::panic::set_hook(hook);
    if verbose {
        // include sets the engine cannot load: every test using them fails
        let mut broken: Vec<(String, &str)> = harness
            .cache
            .iter()
            .filter_map(|(key, r)| {
                r.as_ref()
                    .err()
                    .map(|e| (key.clone(), e.strip_prefix("harness: ").unwrap_or(e)))
            })
            .collect();
        broken.extend(
            harness
                .run_errors
                .iter()
                .map(|(k, e)| (k.clone(), e.as_str())),
        );
        broken.sort();
        for (key, e) in broken {
            eprintln!("test262: harness [{key}]: {e}");
        }
    }
    report
}

fn run_variant(harness: &[Stmt], src: &str, strict: bool, phase: Option<&str>) -> Outcome {
    let src = if strict {
        format!("\"use strict\";\n{src}")
    } else {
        src.to_string()
    };
    let expected_parse_error = matches!(phase, Some("parse") | Some("early"));
    let test = match parse(&src) {
        Ok(t) => t,
        Err(e) => {
            return if expected_parse_error {
                Ok(())
            } else {
                Err(format!("parse: {e}"))
            }
        }
    };
    if expected_parse_error {
        return Err("expected a parse error".into());
    }
    let mut it = Interp::new();
    install_builtins(&mut it);
    it.set_fuel(Some(FUEL));
    // a harness failure is never the error a negative test expects
    it.run(harness).map_err(|e| format!("harness: {e}"))?;
    match it.run(&test) {
        Ok(_) if phase == Some("runtime") => Err("expected a runtime error".into()),
        Ok(_) => Ok(()),
        Err(_) if phase == Some("runtime") => Ok(()),
        Err(e) => Err(first_line(&e)),
    }
}

/// Which strictness variants a test runs in, per its flags: false = as
/// written, true = with a `"use strict"` prefix.
fn variants(flags: &[String]) -> impl Iterator<Item = bool> {
    let only_strict = flags.iter().any(|f| f == "onlyStrict");
    let both = !only_strict && !flags.iter().any(|f| f == "noStrict");
    [false, true]
        .into_iter()
        .filter(move |strict| both || *strict == only_strict)
}

/// Turn a panic into a failure that carries its message.
fn guarded(f: impl FnOnce() -> Outcome) -> Outcome {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(o) => o,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            Err(format!("panic: {}", first_line(&msg)))
        }
    }
}

/// `harness/assert.js`, `harness/sta.js` and the test's `includes`, parsed
/// once per includes combination.
struct Harness {
    dir: PathBuf,
    cache: HashMap<String, Result<Rc<Vec<Stmt>>, String>>,
    /// first error from executing a loaded include set, by includes key
    run_errors: HashMap<String, String>,
}

impl Harness {
    fn get(&mut self, includes: &[String]) -> Result<Rc<Vec<Stmt>>, String> {
        let key = includes.join(",");
        if let Some(h) = self.cache.get(&key) {
            return h.clone();
        }
        let built = self.build(includes);
        self.cache.insert(key, built.clone());
        built
    }

    fn build(&self, includes: &[String]) -> Result<Rc<Vec<Stmt>>, String> {
        let mut text = String::new();
        let names = ["assert.js", "sta.js"]
            .iter()
            .copied()
            .chain(includes.iter().map(String::as_str));
        for name in names {
            let src = std::fs::read_to_string(self.dir.join(name))
                .map_err(|e| format!("harness {name}: {e}"))?;
            text.push_str(&src);
            text.push('\n');
        }
        parse(&text)
            .map(Rc::new)
            .map_err(|e| format!("harness: {e}"))
    }
}

/// Every `*.js` under `dir`, except the `_engine_` directory and
/// `*FIXTURE*` files.
fn collect(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if name != "_engine_" {
                collect(&path, out)?;
            }
        } else if name.ends_with(".js") && !name.to_ascii_uppercase().contains("FIXTURE") {
            out.push(path);
        }
    }
    Ok(())
}

struct Frontmatter {
    flags: Vec<String>,
    includes: Vec<String>,
    /// `negative: { phase: … }`: the phase in which the test must fail
    negative_phase: Option<String>,
}

/// Read `flags`, `includes` and `negative.phase` from the YAML frontmatter
/// between `/*---` and `---*/`. Lists are inline (`[a, b]`) or block-style
/// (`- a` on the following lines).
fn frontmatter(src: &str) -> Frontmatter {
    let mut fm = Frontmatter {
        flags: Vec::new(),
        includes: Vec::new(),
        negative_phase: None,
    };
    let (start, end) = (src.find("/*---"), src.find("---*/"));
    let (Some(start), Some(end)) = (start, end) else {
        return fm;
    };
    if start >= end {
        return fm;
    }
    // the block-style list being filled and its target: 0 = flags, 1 = includes
    let mut open: Option<usize> = None;
    let mut in_negative = false;
    for line in src[start + 4..end].lines() {
        let indented = line.starts_with([' ', '\t']);
        let t = line.trim();
        if let Some(which) = open {
            if indented && t.starts_with('-') {
                fm.list_mut(which).push(unquote(t[1..].trim()));
                continue;
            }
            open = None;
        }
        if indented {
            if in_negative {
                if let Some(p) = t.strip_prefix("phase:") {
                    fm.negative_phase = Some(unquote(p.trim()));
                }
            }
            continue;
        }
        in_negative = t.starts_with("negative:");
        for (name, which) in [("flags:", 0), ("includes:", 1)] {
            if let Some(rest) = t.strip_prefix(name) {
                let rest = rest.trim();
                if rest.is_empty() {
                    open = Some(which);
                } else {
                    let items = inline_list(rest);
                    fm.list_mut(which).extend(items);
                }
            }
        }
    }
    fm
}

impl Frontmatter {
    fn list_mut(&mut self, which: usize) -> &mut Vec<String> {
        match which {
            0 => &mut self.flags,
            _ => &mut self.includes,
        }
    }
}

/// Items of an inline YAML list: `[a, b]`.
fn inline_list(rest: &str) -> Vec<String> {
    rest.trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(|item| unquote(item.trim()))
        .filter(|item| !item.is_empty())
        .collect()
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches(|c| c == '"' || c == '\'').to_string()
}

/// First line of a message, capped, so that messages group up.
fn first_line(msg: &str) -> String {
    msg.lines().next().unwrap_or("").chars().take(100).collect()
}
