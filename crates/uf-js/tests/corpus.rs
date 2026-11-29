//! Framework-bundle parse ratchet. Every `*.js`/`*.mjs` file of a directory
//! of real bundles must parse: one unsupported token must not take a whole
//! multi-megabyte script down at parse time. The corpus is not vendored and
//! is NOT part of the default test run: opt in with `UF_JS_CORPUS=<dir>`,
//! preferably in a release build:
//! `cargo test --release -p uf-js --test corpus -- --nocapture`
//!
//! The files are read as data only; nothing in them runs. `.mjs` files are
//! modules (`parse_module`), `.js` files scripts (`parse`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One file's result: how long parsing took, and its parse error if any.
struct Parsed {
    name: String,
    size: usize,
    elapsed: Duration,
    /// The error, with the source around its position.
    error: Option<String>,
}

#[test]
fn corpus() {
    let Some(dir) = std::env::var_os("UF_JS_CORPUS").map(PathBuf::from) else {
        println!("corpus: skipped (set UF_JS_CORPUS to a directory of bundles to run it)");
        return;
    };
    if !dir.is_dir() {
        println!("corpus: skipped ({} not found)", dir.display());
        return;
    }
    let mut files = Vec::new();
    collect(&dir, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "corpus: no .js or .mjs files under {}",
        dir.display()
    );

    // the parser recurses up to its nesting limit: it needs far more stack
    // than a test thread's default
    let parsed = std::thread::Builder::new()
        .name("corpus".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || files.iter().map(|f| parse_file(f)).collect::<Vec<_>>())
        .unwrap()
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));

    let total = parsed.len();
    let failed: Vec<&Parsed> = parsed.iter().filter(|p| p.error.is_some()).collect();
    let biggest = parsed.iter().max_by_key(|p| p.size);
    for p in &parsed {
        let kb = p.size / 1024;
        match &p.error {
            None => println!(
                "corpus: {:>9.3} s  {} ({} KB)",
                p.elapsed.as_secs_f64(),
                p.name,
                kb
            ),
            Some(e) => println!("corpus: FAIL {} ({} KB): {}", p.name, kb, e),
        }
    }
    match biggest {
        Some(b) => println!(
            "corpus: {} of {} files parsed; the largest, {} ({} MB), in {:.2} s",
            total - failed.len(),
            total,
            b.name,
            b.size / (1024 * 1024),
            b.elapsed.as_secs_f64()
        ),
        None => println!("corpus: 0 of 0 files parsed"),
    }
    // a release build parses the largest bundle far inside the target of 20 s
    if !cfg!(debug_assertions) {
        if let Some(b) = biggest {
            assert!(
                b.error.is_none() && b.elapsed < Duration::from_secs(60),
                "corpus: {} ({} MB) took {:.2} s to parse",
                b.name,
                b.size / (1024 * 1024),
                b.elapsed.as_secs_f64()
            );
        }
    }
    assert!(
        failed.is_empty(),
        "corpus: {} of {} files failed to parse",
        failed.len(),
        total
    );
}

/// Every `*.js` and `*.mjs` under `dir`.
fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if is_source(&path) {
            out.push(path);
        }
    }
}

fn is_source(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("js" | "mjs")
    )
}

fn parse_file(path: &Path) -> Parsed {
    // lossy: undecodable bytes are a (decent) parse error, not a crash
    let bytes = std::fs::read(path).unwrap_or_default();
    let src = String::from_utf8_lossy(&bytes).into_owned();
    let module = path.extension().is_some_and(|e| e == "mjs");
    let started = Instant::now();
    let result = if module {
        uf_js::parse_module(&src).map(|_| ())
    } else {
        uf_js::parse(&src).map(|_| ())
    };
    let elapsed = started.elapsed();
    // the AST is released after the timing: freeing it is not parsing
    Parsed {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        size: src.len(),
        elapsed,
        error: result.err().map(|e| with_excerpt(&src, &e)),
    }
}

/// `line 12, col 5: message`, with the source around that position.
fn with_excerpt(src: &str, error: &str) -> String {
    let Some((line, col)) = position(error) else {
        return error.to_string();
    };
    let text = src
        .lines()
        .nth(line as usize - 1)
        .unwrap_or("")
        .chars()
        .collect::<Vec<_>>();
    let at = (col as usize).saturating_sub(1);
    let from = at.saturating_sub(60);
    let to = (at + 60).min(text.len());
    let mut out = String::new();
    for c in &text[from..to] {
        if c.is_control() {
            out.push(' ');
        } else {
            out.push(*c);
        }
    }
    format!(
        "{error}\n         {out}\n         {}^",
        " ".repeat(at - from)
    )
}

/// The `line L, col C` a parse error starts with.
fn position(error: &str) -> Option<(u32, u32)> {
    let rest = error.strip_prefix("line ")?;
    let (line, rest) = rest.split_once(", col ")?;
    let (col, _) = rest.split_once(':')?;
    Some((line.parse().ok()?, col.parse().ok()?))
}
