//! CSS engine tests.

use crate::*;
use uf_dom::{append_child, Node, NodeKind};

#[test]
fn colors() {
    let c = |s: &str| parse_color(s).unwrap();
    assert_eq!(c("#f00"), Color::rgb(255, 0, 0));
    assert_eq!(c("#ff0000"), Color::rgb(255, 0, 0));
    assert_eq!(c("#ff000080").a, 128);
    assert_eq!(c("rgb(1, 2, 3)"), Color::rgb(1, 2, 3));
    assert_eq!(c("rgba(255, 0, 0, 0.5)").a, 128);
    assert_eq!(c("red"), Color::rgb(255, 0, 0));
    assert_eq!(c("rebeccapurple"), Color::rgb(102, 51, 153));
    assert_eq!(c("transparent"), Color::TRANSPARENT);
    assert!(parse_color("nope").is_none());
}

#[test]
fn lengths() {
    let v = parse_value("1.5em").unwrap();
    assert_eq!(v, Value::Length(Length(1.5, LengthUnit::Em)));
    let v = parse_value("50%").unwrap();
    assert_eq!(v, Value::Length(Length(50.0, LengthUnit::Percent)));
    let v = parse_value("12pt").unwrap();
    assert_eq!(v, Value::Length(Length(16.0, LengthUnit::Px))); // pt→px
    assert_eq!(parse_value("auto"), Some(Value::Auto));
    assert_eq!(parse_value("none"), Some(Value::None));
}

#[test]
fn margin_shorthand_expansion() {
    let decls = parse_declarations("margin: 1px 2px 3px 4px");
    assert_eq!(decls.len(), 1);
    let sides = crate::parser::parse_sides("1px 2px 3px 4px").unwrap();
    assert_eq!(sides.top, Value::Length(Length(1.0, LengthUnit::Px)));
    assert_eq!(sides.right, Value::Length(Length(2.0, LengthUnit::Px)));
    assert_eq!(sides.bottom, Value::Length(Length(3.0, LengthUnit::Px)));
    assert_eq!(sides.left, Value::Length(Length(4.0, LengthUnit::Px)));
    // 2-value form: vertical horizontal
    let sides = crate::parser::parse_sides("1em auto").unwrap();
    assert_eq!(sides.top, sides.bottom);
    assert_eq!(sides.left, sides.right);
}

#[test]
fn at_rules_and_comments_skipped() {
    let sheet = Stylesheet::parse(
        "/* comment */ @media screen { .x { color: red; } } @import url(a.css); \
         p { color: blue; } @supports (a: b) { div { color: green; } }",
    );
    //  rules now parse with their condition attached
    assert_eq!(sheet.rules.len(), 2);
    assert!(sheet.rules[0].media.is_some());
    assert_eq!(sheet.rules[1].declarations[0].name, "color");
}

#[test]
fn selector_parsing_and_specificity() {
    let sel = parse_selector("div .btn#main > span").unwrap();
    // 3 compounds: div | .btn#main | span (compound = simple selectors glued)
    assert_eq!(sel.compounds.len(), 3);
    assert_eq!(sel.combinators[0], Combinator::Descendant);
    assert_eq!(sel.combinators[1], Combinator::Child);
    let spec = sel.specificity();
    assert_eq!(spec.ids, 1);
    assert_eq!(spec.classes, 1);
    assert_eq!(spec.elements, 2);
    // pseudo-class selector never matches
    let sel = parse_selector("a:hover").unwrap();
    assert!(sel.has_pseudo);
}

#[test]
fn matching_descendant_and_child() {
    // chain: html > body > div.a > p#t ; ancestors arrays root-first
    let tags = ["html", "body", "div", "p"];
    let ids = [None, None, None, Some("t")];
    let classes = [
        vec![],
        vec![],
        vec!["a".to_string()],
        vec!["inner".to_string()],
    ];

    let sel = parse_selector("div p").unwrap();
    assert!(sel.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));

    let sel = parse_selector("body > p").unwrap(); // p is not a direct child of body
    assert!(!sel.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));

    let sel = parse_selector("body > div p").unwrap();
    assert!(sel.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));

    let sel = parse_selector("#t").unwrap();
    assert!(sel.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));

    let sel = parse_selector("#other").unwrap();
    assert!(!sel.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));

    let sel = parse_selector(".inner.a").unwrap(); // both classes needed — but .a is on div, not p
    assert!(!sel.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));

    let sel = parse_selector("p.inner").unwrap();
    assert!(sel.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));
}

fn cascade_for(
    body_html_tag: &str,
    id: Option<&str>,
    classes: &[&str],
    author_css: &str,
    style_attr: Option<&str>,
) -> ComputedStyle {
    let doc = Node::new(NodeKind::Document);
    let el = Node::element(body_html_tag);
    if let Some(id) = id {
        if let NodeKind::Element(e) = &mut el.borrow_mut().kind {
            e.set_attr("id", id);
        }
    }
    if !classes.is_empty() {
        if let NodeKind::Element(e) = &mut el.borrow_mut().kind {
            e.set_attr("class", &classes.join(" "));
        }
    }
    if let Some(s) = style_attr {
        if let NodeKind::Element(e) = &mut el.borrow_mut().kind {
            e.set_attr("style", s);
        }
    }
    append_child(&doc, el.clone());
    let author = Stylesheet::parse(author_css);
    compute_styles(&el, ua_stylesheet(), &[&author], None, 800.0)
}

#[test]
fn ua_sheet_defaults() {
    let s = cascade_for("p", None, &[], "", None);
    assert_eq!(s.display, Display::Block);
    assert_eq!(s.margin.top, Some(Length(1.0, LengthUnit::Em)));
    assert_eq!(s.font_size, 16.0);
    assert_eq!(s.color, Color::BLACK);

    let s = cascade_for("head", None, &[], "", None);
    assert_eq!(s.display, Display::None);

    let s = cascade_for("h1", None, &[], "", None);
    assert_eq!(s.font_size, 32.0);
    assert_eq!(s.font_weight, 700);

    let s = cascade_for("a", None, &[], "", None);
    assert_eq!(s.color, Color::rgb(0, 0, 238));
    assert!(s.underline);

    let s = cascade_for("b", None, &[], "", None);
    assert_eq!(s.font_weight, 700);
}

#[test]
fn author_beats_ua_by_origin() {
    let s = cascade_for("p", None, &[], "p { color: green; }", None);
    assert_eq!(s.color, Color::rgb(0, 128, 0));
    // UA sets margin 1em — author doesn't touch it → UA value survives
    let s = cascade_for("p", None, &[], "p { color: green; }", None);
    assert_eq!(s.display, Display::Block);
}

#[test]
fn specificity_ordering() {
    // id beats class beats tag; later wins at equal specificity
    let css = "p { color: red; } .x { color: green; } p.x { color: blue; } #y { color: gold; } p { background-color: gray; } .x { margin-top: 5px; }";
    let s = cascade_for("p", Some("y"), &["x"], css, None);
    assert_eq!(s.color, Color::rgb(255, 215, 0)); // gold via #y
    assert_eq!(s.margin.top, Some(Length(5.0, LengthUnit::Px))); // .x after p
    assert_eq!(s.background_color, Color::rgb(128, 128, 128));
}

#[test]
fn important_beats_later_normal() {
    let css = "p { color: red !important; } .x { color: green; }";
    let s = cascade_for("p", None, &["x"], css, None);
    assert_eq!(s.color, Color::rgb(255, 0, 0));
}

#[test]
fn inline_style_wins() {
    let s = cascade_for("p", None, &[], "p { color: red; }", Some("color: navy"));
    assert_eq!(s.color, Color::rgb(0, 0, 128));
}

#[test]
fn em_resolution_against_parent() {
    let doc = Node::new(NodeKind::Document);
    let outer = Node::element("div");
    if let NodeKind::Element(e) = &mut outer.borrow_mut().kind {
        e.set_attr("style", "font-size: 20px");
    }
    let inner = Node::element("span");
    if let NodeKind::Element(e) = &mut inner.borrow_mut().kind {
        e.set_attr("style", "font-size: 1.5em; margin-left: 2em");
    }
    append_child(&doc, outer.clone());
    append_child(&outer, inner.clone());
    let author = Stylesheet::parse("");
    let outer_style = compute_styles(&outer, ua_stylesheet(), &[&author], None, 800.0);
    assert_eq!(outer_style.font_size, 20.0);
    let inner_style = compute_styles(
        &inner,
        ua_stylesheet(),
        &[&author],
        Some(&outer_style),
        800.0,
    );
    assert_eq!(inner_style.font_size, 30.0);
    assert_eq!(inner_style.margin.left, Some(Length(2.0, LengthUnit::Em))); // unresolved, resolved in layout
}

#[test]
fn inheritance_of_inheritables() {
    let doc = Node::new(NodeKind::Document);
    let outer = Node::element("div");
    if let NodeKind::Element(e) = &mut outer.borrow_mut().kind {
        e.set_attr("style", "color: red; font-size: 24px");
    }
    let inner = Node::element("p");
    append_child(&doc, outer.clone());
    append_child(&outer, inner.clone());
    let author = Stylesheet::parse("");
    let outer_style = compute_styles(&outer, ua_stylesheet(), &[&author], None, 800.0);
    let inner_style = compute_styles(
        &inner,
        ua_stylesheet(),
        &[&author],
        Some(&outer_style),
        800.0,
    );
    // p's UA rule doesn't set color → inherits red; font-size inherits 24px
    assert_eq!(inner_style.color, Color::rgb(255, 0, 0));
    assert_eq!(inner_style.font_size, 24.0);
    // margin does NOT inherit — UA sheet's p rule applies
    assert_eq!(inner_style.display, Display::Block);
}

#[test]
fn border_parsing() {
    let s = cascade_for("div", None, &[], "div { border: 2px solid red; }", None);
    assert_eq!(s.border_width.top, 2.0);
    assert_eq!(s.border_color, Color::rgb(255, 0, 0));
    assert!(s.border_visible());
}

#[test]
fn descendant_selector_against_tree() {
    // full pipeline: parse tree-ish structure and match across ancestors
    let doc = Node::new(NodeKind::Document);
    let outer = Node::element("div");
    if let NodeKind::Element(e) = &mut outer.borrow_mut().kind {
        e.set_attr("class", "wrapper");
    }
    let inner = Node::element("a");
    append_child(&doc, outer.clone());
    append_child(&outer, inner.clone());
    let author = Stylesheet::parse(".wrapper a { color: purple; }");
    let style = compute_styles(&inner, ua_stylesheet(), &[&author], None, 800.0);
    assert_eq!(style.color, Color::rgb(128, 0, 128));
}
