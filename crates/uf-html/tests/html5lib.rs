//! html5lib tree-construction conformance runner — a ratchet, not a target.
//!
//! Runs every test in `tests/data/html5lib/*.dat` (the `tree-construction`
//! corpus of html5lib/html5lib-tests, MIT — see the LICENSE next to it)
//! through `parse_document` / `parse_fragment`, serializes the resulting tree
//! in the corpus's own expected-tree format and compares it line by line.
//!
//! Most tests exercise spec areas this parser deliberately leaves
//! unimplemented (adoption agency, foster parenting, foreign content,
//! templates, ...). Those fail; `BASELINE` pins how many pass so the count can
//! only go up. Raise `BASELINE` when the parser improves — never lower it.
//!
//! Set `HTML5LIB_VERBOSE=1` to list every failing test with the first line
//! that differs. (Test output is captured; add `-- --nocapture` to see it.)

use std::fs;
use std::path::Path;

use uf_dom::{NodeKind, NodeRef};
use uf_html::{parse_document, parse_fragment};

/// Minimum number of passing tests (measured, rounded down to a multiple of
/// 25 so that unrelated churn cannot move it).
const BASELINE: usize = 700;

#[test]
fn html5lib_tree_construction() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join("html5lib");
    let verbose = std::env::var("HTML5LIB_VERBOSE").is_ok_and(|v| !v.is_empty() && v != "0");

    let entries =
        fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    let mut paths: Vec<_> = entries
        .map(|e| e.expect("directory entry"))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "dat"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no .dat files under {}", dir.display());

    let mut passed = 0;
    let mut total = 0;
    for path in paths {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        for case in split_tests(&file, &text) {
            // Only utf-8 input is meaningful here: the parser takes a &str.
            if let Some(enc) = case.text("encoding") {
                if enc != "utf-8" {
                    continue;
                }
            }
            // A test without an expected tree cannot be compared.
            let Some(expected) = case.lines("document") else {
                continue;
            };
            total += 1;
            let data = case.text("data").unwrap_or_default();
            let actual = render(&data, case.text("document-fragment").as_deref());
            if actual == expected {
                passed += 1;
            } else if verbose {
                let name = format!("{}:{}", case.file, case.line);
                let (i, (want, got)) = first_difference(expected, &actual);
                println!("FAIL {name}");
                println!("  data:     {data:?}");
                println!("  expected[{i}]: {want:?}");
                println!("  actual[{i}]:   {got:?}");
            }
        }
    }

    let pct = if total == 0 {
        0.0
    } else {
        passed as f64 * 100.0 / total as f64
    };
    println!("html5lib: passed {passed} of {total} ({pct:.2}%)");
    assert!(
        passed >= BASELINE,
        "html5lib conformance regressed: {passed} passed, baseline is {BASELINE}"
    );
}

// ---------------------------------------------------------------- .dat reader

/// One test of a `.dat` file: its sections with their raw lines.
struct TestCase<'a> {
    file: &'a str,
    /// 1-based source line the test starts on.
    line: usize,
    sections: Vec<(&'a str, Vec<&'a str>)>,
}

impl<'a> TestCase<'a> {
    fn lines(&self, key: &str) -> Option<&[&'a str]> {
        self.sections
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, lines)| lines.as_slice())
    }

    /// A section's content with its lines re-joined by `\n`.
    fn text(&self, key: &str) -> Option<String> {
        self.lines(key).map(|lines| lines.join("\n"))
    }
}

/// Split one `.dat` file into tests the way html5lib's own reader does: a
/// blank line ends the test, a line starting with `#` opens a section (the
/// rest of that line, if any, is its first content line), and any other line
/// continues the current section — `data` until a key appears. Only `\n`
/// separates lines: a `\r` is part of the test input on purpose.
fn split_tests<'a>(file: &'a str, text: &'a str) -> Vec<TestCase<'a>> {
    let mut tests = Vec::new();
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut start = 0;
    for (idx, raw) in text.split('\n').enumerate() {
        if raw.is_empty() {
            if !sections.is_empty() {
                tests.push(TestCase {
                    file,
                    line: start,
                    sections: std::mem::take(&mut sections),
                });
            }
            continue;
        }
        if sections.is_empty() {
            start = idx + 1;
        }
        match raw.strip_prefix('#') {
            Some(rest) => {
                let (key, first) = rest.split_once(' ').unwrap_or((rest, ""));
                let lines = if first.is_empty() {
                    Vec::new()
                } else {
                    vec![first]
                };
                sections.push((key, lines));
            }
            None => match sections.last_mut() {
                Some((_, lines)) => lines.push(raw),
                None => sections.push(("data", vec![raw])),
            },
        }
    }
    if !sections.is_empty() {
        tests.push(TestCase {
            file,
            line: start,
            sections,
        });
    }
    tests
}

// ------------------------------------------------------------------- compare

/// Parse `data` and serialize the result in the corpus's expected-tree format,
/// as one entry per line.
fn render(data: &str, fragment: Option<&str>) -> Vec<String> {
    // `#document-fragment` names the context element ("div", "svg title",
    // ...); its tag is the last word.
    let top: Vec<NodeRef> = match fragment {
        Some(_) => parse_fragment(data),
        None => parse_document(data).borrow().children.clone(),
    };
    let mut entries = Vec::new();
    dump(&top, 0, &mut entries);
    // An entry is one line unless its text contains a newline, which the
    // corpus format writes as a continuation on the following lines.
    entries
        .iter()
        .flat_map(|e| e.split('\n'))
        .map(str::to_string)
        .collect()
}

/// `|`, one space, then two per nesting level. An element's attributes follow
/// on their own lines one level deeper; text is double-quoted, so a newline in
/// the text simply continues on the next line.
fn dump(nodes: &[NodeRef], depth: usize, out: &mut Vec<String>) {
    let bar = |depth: usize| {
        let mut s = String::from("| ");
        for _ in 0..depth {
            s.push_str("  ");
        }
        s
    };
    for node in nodes {
        let n = node.borrow();
        match &n.kind {
            NodeKind::Document => dump(&n.children, depth, out),
            NodeKind::Doctype(name) => {
                out.push(format!("{}<!DOCTYPE {}>", bar(depth), name));
            }
            NodeKind::Element(e) => {
                out.push(format!("{}<{}>", bar(depth), e.name));
                for (k, v) in &e.attributes {
                    out.push(format!("{}{}=\"{}\"", bar(depth + 1), k, v));
                }
                dump(&n.children, depth + 1, out);
            }
            NodeKind::Text(t) => out.push(format!("{}\"{}\"", bar(depth), t)),
            NodeKind::Comment(c) => out.push(format!("{}<!--{}-->", bar(depth), c)),
        }
    }
}

/// Index and values of the first line that differs, or where one side ends.
fn first_difference<'a>(expected: &[&'a str], actual: &[String]) -> (usize, (&'a str, String)) {
    let n = expected.len().max(actual.len());
    for i in 0..n {
        let want = expected.get(i).copied();
        let got = actual.get(i).cloned();
        if want != got.as_deref() {
            return (
                i,
                (
                    want.unwrap_or("<end of expected output>"),
                    got.unwrap_or_else(|| "<end of actual output>".to_string()),
                ),
            );
        }
    }
    (0, ("", String::new()))
}
