//! html5lib tree-construction conformance runner — a ratchet, not a target.
//!
//! Runs every test in `tests/data/html5lib/*.dat` (the `tree-construction`
//! corpus of html5lib/html5lib-tests, MIT — see the LICENSE next to it)
//! through `parse_document` / `parse_fragment_in`, serializes the resulting
//! tree in the corpus's own expected-tree format and compares it entry by
//! entry. `BASELINE` pins how many pass so the count can only go up. Raise
//! `BASELINE` when the parser improves — never lower it.
//!
//! Set `HTML5LIB_VERBOSE=1` to list every failing test with the first entry
//! that differs, and `HTML5LIB_FULL=1` as well to print both whole outputs.
//! `HTML5LIB_FILTER=<substring of file:line>` narrows the list to matching
//! tests and prints them in full. (Test output is captured; add
//! `-- --nocapture` to see it.)
//!
//! How the corpus is read:
//!
//! * `#document-fragment` names the context element (`div`, `svg path`,
//!   `math annotation-xml`, ...), which is what the fragment algorithm needs:
//!   the insertion mode to start in, the namespace, the tokenizer state.
//!   Following html5lib's own runner, the `annotation-xml` context gets
//!   `encoding="application/xhtml+xml"`.
//! * Comments are written `<!--data-->` in newer files and with a space
//!   around the data in older ones (`<!--  BAR  -->`); both are read as the
//!   data they hold.
//! * A `<template>`'s content is a `content` line with the children under it;
//!   this DOM keeps them as the template's children, which is how they are
//!   printed here.
//! * A blank line separates tests — except inside a `data` section, where
//!   the corpus also uses it for multi-line input (html5lib's reader splits
//!   those tests; the data-only block is here joined with the rest of its
//!   test).
//! * The corpus expects scripting to be enabled or disabled per test
//!   (`#script-on` / `#script-off`). This parser treats it as disabled.

use std::fs;
use std::path::Path;

use uf_dom::{Node, NodeKind, NodeRef};
use uf_html::{element_namespace, parse_document, parse_fragment_in, Ns};

/// Minimum number of passing tests (measured, rounded down to a multiple of
/// 25 so that unrelated churn cannot move it).
const BASELINE: usize = 1550;

#[test]
fn html5lib_tree_construction() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join("html5lib");
    let verbose = flag("HTML5LIB_VERBOSE");
    let full = flag("HTML5LIB_FULL");
    // `HTML5LIB_FILTER=tests1.dat:355` (a substring of the test's name) lists
    // only those failures, in full
    let filter = std::env::var("HTML5LIB_FILTER").ok();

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
            let fragment = case.text("document-fragment");
            let actual = render(&data, fragment.as_deref());
            let expected = expected_entries(expected);
            if actual == expected {
                passed += 1;
            } else if verbose {
                let name = format!("{}:{}", case.file, case.line);
                if filter.as_deref().is_some_and(|f| !name.contains(f)) {
                    continue;
                }
                let (i, (want, got)) = first_difference(&expected, &actual);
                println!("FAIL {name}");
                println!("  data:     {data:?}");
                if let Some(context) = &fragment {
                    println!("  fragment: {context:?}");
                }
                println!("  expected[{i}]: {want:?}");
                println!("  actual[{i}]:   {got:?}");
                if full || filter.is_some() {
                    println!("  --- expected");
                    for e in &expected {
                        println!("  | {e}");
                    }
                    println!("  --- actual");
                    for e in &actual {
                        println!("  | {e}");
                    }
                }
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

fn flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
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

/// Split one `.dat` file into tests the way html5lib's reader does: a
/// blank line ends the test, a line starting with `#` opens a section (the
/// rest of that line, if any, is its first content line), and any other line
/// continues the current section — `data` until a key appears. Only `\n`
/// separates lines: a `\r` is part of the test input on purpose.
///
/// A block that holds nothing but `data` is not a test on its own (it has no
/// expected tree): the blank line after it is dropped and it is joined with
/// the block that follows, unless that only brings more data, in which case
/// the blank line is part of the data.
fn split_tests<'a>(file: &'a str, text: &'a str) -> Vec<TestCase<'a>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut tests = Vec::new();
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        if raw.is_empty() {
            let data_only = sections.len() == 1 && sections[0].0 == "data";
            let rest_is_test = lines[i + 1..]
                .iter()
                .all(|l| l.is_empty() || l.starts_with('#'));
            if !data_only {
                if !sections.is_empty() {
                    tests.push(TestCase {
                        file,
                        line: start,
                        sections: std::mem::take(&mut sections),
                    });
                }
            } else if !rest_is_test {
                // multi-line input: the blank line belongs to the data
                sections[0].1.push("");
            }
            i += 1;
            continue;
        }
        if sections.is_empty() {
            start = i + 1;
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
        i += 1;
    }
    // a trailing data-only block has no expected tree
    if sections.len() > 1 {
        tests.push(TestCase {
            file,
            line: start,
            sections,
        });
    }
    tests
}

// ------------------------------------------------------------------- compare

/// The `#document` section as entries: a `| ` line starts one, a line without
/// the bar continues the previous one (text with a newline in it).
fn expected_entries(lines: &[&str]) -> Vec<String> {
    let mut entries: Vec<String> = Vec::new();
    for line in lines {
        match line.strip_prefix("| ") {
            Some(rest) => {
                // the corpus indentation stays, as in the actual output
                let indent = rest.len() - rest.trim_start().len();
                entries.push(format!(
                    "| {}{}",
                    &rest[..indent],
                    normalize_comment(rest.trim_start())
                ));
            }
            None => {
                if let Some(last) = entries.last_mut() {
                    last.push('\n');
                    last.push_str(line);
                }
            }
        }
    }
    entries
}

/// The corpus writes a comment as `<!--data-->`, or in its older files as
/// `<!-- data -->` with one space on either side of the data.
fn normalize_comment(entry: &str) -> String {
    let Some(data) = entry
        .strip_prefix("<!--")
        .and_then(|e| e.strip_suffix("-->"))
    else {
        return entry.to_string();
    };
    let data = match data.as_bytes() {
        [b' ', .., b' '] if data.len() >= 2 => &data[1..data.len() - 1],
        _ => data,
    };
    format!("<!--{data}-->")
}

/// Parse `data` and serialize the result in the corpus's expected-tree format,
/// as one full `| ` line per node (or attribute).
fn render(data: &str, fragment: Option<&str>) -> Vec<String> {
    let mut entries = Vec::new();
    match fragment {
        None => {
            let doc = parse_document(data);
            let children = doc.borrow().children.clone();
            dump(&children, 0, Ns::Html, &mut entries);
        }
        Some(context) => {
            // "svg path", "math annotation-xml": the namespace comes first
            let (ns, tag) = match context.split_once(' ') {
                Some(("svg", tag)) => (Ns::Svg, tag),
                Some(("math", tag)) => (Ns::MathMl, tag),
                _ => (Ns::Html, context),
            };
            let attrs: Vec<(&str, &str)> = if tag == "annotation-xml" {
                vec![("encoding", "application/xhtml+xml")]
            } else {
                Vec::new()
            };
            let nodes = parse_fragment_in(data, tag, ns, &attrs);
            // the context element is what decides an element's namespace
            let context = Node::new(NodeKind::Element(uf_dom::ElementData {
                name: tag.to_string(),
                attributes: attrs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            }));
            for node in &nodes {
                uf_dom::append_child(&context, node.clone());
            }
            dump(&nodes, 0, ns, &mut entries);
        }
    }
    entries
}

/// `|`, one space, then two per nesting level. An element's attributes follow
/// on their own lines one level deeper; text is double-quoted; a foreign
/// element is `<namespace name>`. A `template`'s children are its content:
/// they are printed under a `content` line.
fn dump(nodes: &[NodeRef], depth: usize, root_ns: Ns, out: &mut Vec<String>) {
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
            NodeKind::Document => dump(&n.children, depth, root_ns, out),
            NodeKind::Doctype(text) => {
                out.push(format!("{}<!DOCTYPE {}>", bar(depth), doctype(text)));
            }
            NodeKind::Element(e) => {
                let ns = element_namespace(node, root_ns);
                let name = match ns {
                    Ns::Html => e.name.clone(),
                    Ns::Svg => format!("svg {}", e.name),
                    Ns::MathMl => format!("math {}", e.name),
                };
                out.push(format!("{}<{name}>", bar(depth)));
                for (k, v) in &e.attributes {
                    out.push(format!("{}{k}=\"{v}\"", bar(depth + 1)));
                }
                let content = e.name == "template" && ns == Ns::Html;
                if content {
                    out.push(format!("{}content", bar(depth + 1)));
                }
                let child_depth = if content { depth + 2 } else { depth + 1 };
                dump(&n.children, child_depth, root_ns, out);
            }
            NodeKind::Text(t) => out.push(format!("{}\"{t}\"", bar(depth))),
            NodeKind::Comment(c) => out.push(format!("{}<!--{c}-->", bar(depth))),
        }
    }
}

/// A doctype as the corpus writes it: `name`, or with both identifiers in
/// quotes when there is a public or a system one.
fn doctype(text: &str) -> String {
    let (name, public_id, system_id) = uf_html::parse_doctype_text(text);
    if public_id.is_empty() && system_id.is_empty() {
        name.to_string()
    } else {
        format!("{name} \"{public_id}\" \"{system_id}\"")
    }
}

/// Index and values of the first entry that differs, or where one side ends.
fn first_difference(expected: &[String], actual: &[String]) -> (usize, (String, String)) {
    let n = expected.len().max(actual.len());
    for i in 0..n {
        let want = expected.get(i).cloned();
        let got = actual.get(i).cloned();
        if want != got {
            return (
                i,
                (
                    want.unwrap_or_else(|| "<end of expected output>".into()),
                    got.unwrap_or_else(|| "<end of actual output>".into()),
                ),
            );
        }
    }
    (0, (String::new(), String::new()))
}
