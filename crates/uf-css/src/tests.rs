//! CSS engine tests.

use crate::*;
use uf_dom::{append_child, append_text, Node, NodeKind, NodeRef};

fn zero() -> Length {
    Length(0.0, LengthUnit::Px)
}

/// Set (or replace) an element's `style` attribute.
fn set_style(node: &NodeRef, style: &str) {
    if let NodeKind::Element(e) = &mut node.borrow_mut().kind {
        e.set_attr("style", style);
    }
}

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
fn media_rules_kept_and_other_at_rules_skipped() {
    let sheet = Stylesheet::parse(
        "/* comment */ @media screen { .x { color: red; } } @import url(a.css); \
         p { color: blue; } @supports (a: b) { div { color: green; } }",
    );
    // the @media rule is kept with its condition attached; @import and
    // @supports are dropped
    assert_eq!(sheet.rules.len(), 2);
    assert_eq!(
        sheet.rules[0].media,
        Some(crate::parser::MediaQuery {
            min_width: None,
            max_width: None,
        })
    );
    assert_eq!(sheet.rules[1].media, None);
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

/// Style of an only child `tag` whose parent `div` carries `parent_style`
/// (both inline, no author sheet, 800px viewport).
fn cascade_child(parent_style: &str, tag: &str, child_style: &str) -> ComputedStyle {
    let doc = Node::new(NodeKind::Document);
    let outer = Node::element("div");
    set_style(&outer, parent_style);
    let inner = Node::element(tag);
    set_style(&inner, child_style);
    append_child(&doc, outer.clone());
    append_child(&outer, inner.clone());
    let author = Stylesheet::parse("");
    let outer_style = compute_styles(&outer, ua_stylesheet(), &[&author], None, 800.0);
    compute_styles(
        &inner,
        ua_stylesheet(),
        &[&author],
        Some(&outer_style),
        800.0,
    )
}

/// Text color computed for a bare `tag` under one author sheet.
fn color_at(tag: &str, css: &str, viewport: f32) -> Color {
    let doc = Node::new(NodeKind::Document);
    let el = Node::element(tag);
    append_child(&doc, el.clone());
    let sheet = Stylesheet::parse(css);
    compute_styles(&el, ua_stylesheet(), &[&sheet], None, viewport).color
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
    // UA sets display: block and the 1em margins — author doesn't touch them,
    // so the UA values survive
    assert_eq!(s.display, Display::Block);
    assert_eq!(s.margin.top, Some(Length(1.0, LengthUnit::Em)));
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

// ----------------------------------------------------- regression tests

#[test]
fn rem_and_absolute_units_parse() {
    // `rem` used to hit the `em` branch first and fail on the `2r` prefix
    assert_eq!(
        parse_value("2rem"),
        Some(Value::Length(Length(2.0, LengthUnit::Rem)))
    );
    // unit names are case-insensitive
    assert_eq!(
        parse_value("1.5REM"),
        Some(Value::Length(Length(1.5, LengthUnit::Rem)))
    );
    assert_eq!(
        parse_value("1EM"),
        Some(Value::Length(Length(1.0, LengthUnit::Em)))
    );

    let px = |s: &str| match parse_value(s) {
        Some(Value::Length(Length(v, LengthUnit::Px))) => Some(v),
        other => panic!("{s:?} → {other:?}, expected px"),
    };
    assert_eq!(px("1in"), Some(96.0));
    assert_eq!(px("1pc"), Some(16.0));
    assert!((px("1cm").unwrap() - 96.0 / 2.54).abs() < 1e-3);
    assert!((px("1mm").unwrap() - 96.0 / 25.4).abs() < 1e-3);
    assert!((px("1Q").unwrap() - 96.0 / 101.6).abs() < 1e-3);
    assert!((px("1pt").unwrap() - 4.0 / 3.0).abs() < 1e-3);
    // ex and ch count as half an em
    assert_eq!(
        parse_value("2ex"),
        Some(Value::Length(Length(1.0, LengthUnit::Em)))
    );
    assert_eq!(
        parse_value("3ch"),
        Some(Value::Length(Length(1.5, LengthUnit::Em)))
    );

    // nothing parses as px by accident
    assert!(parse_length_or_none("px").is_none());
    assert!(parse_length_or_none("rem").is_none());
    assert!(parse_length_or_none("infpx").is_none());
}

/// `parser::parse_length` with the `Value` wrapper removed.
fn parse_length_or_none(s: &str) -> Option<Length> {
    crate::parser::parse_length(s)
}

#[test]
fn unitless_zero_applies_to_every_length_property() {
    // `0` parses to Number(0.0), which used to be dropped by every single-value path
    let s = cascade_for("p", None, &[], "", Some("margin:0"));
    assert_eq!(
        s.margin,
        Sides {
            top: Some(zero()),
            right: Some(zero()),
            bottom: Some(zero()),
            left: Some(zero()),
        }
    );
    let s = cascade_for("td", None, &[], "", Some("padding:0")); // UA: 2px 8px
    assert_eq!(s.padding, Sides::uniform(zero()));
    let s = cascade_for("div", None, &[], "div { display: flex; }", Some("gap:0"));
    assert_eq!(s.gap, Some(zero()));
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { border: 2px solid red; border-width: 0; }",
        None,
    );
    assert_eq!(s.border_width, Sides::uniform(0.0));
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { border: 2px solid red; border: 0; }",
        None,
    );
    assert_eq!(s.border_width, Sides::uniform(0.0));

    // single sides: these elements get 40px from the UA sheet
    let s = cascade_for("dd", None, &[], "", Some("margin-left:0"));
    assert_eq!(s.margin.left, Some(zero()));
    let s = cascade_for("ul", None, &[], "", Some("padding-left:0"));
    assert_eq!(s.padding.left, zero());

    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("width:0;height:0;border-radius:0"),
    );
    assert_eq!(s.width, Some(zero()));
    assert_eq!(s.height, Some(zero()));
    assert_eq!(s.border_radius, Some(zero()));
}

#[test]
fn auto_side_margins() {
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("width:100px;margin-left:auto;margin-right:auto"),
    );
    assert_eq!(s.margin.left, None);
    assert_eq!(s.margin.right, None);
    assert!(s.margins_auto_center());

    // `0 auto` mixes the unitless zero with auto
    let s = cascade_for("div", None, &[], "", Some("margin: 0 auto"));
    assert_eq!(s.margin.top, Some(zero()));
    assert_eq!(s.margin.left, None);
}

#[test]
fn percentage_and_viewport_font_size() {
    // font-size percentages are relative to the parent font size (they used
    // to resolve against a zero container width and collapse to 1px)
    let s = cascade_child("font-size: 16px", "p", "font-size: 80%");
    assert!((s.font_size - 12.8).abs() < 1e-4);
    let s = cascade_child("font-size: 20px", "span", "font-size: 150%");
    assert_eq!(s.font_size, 30.0);
    // vw follows the viewport width (the helpers use 800px)
    let s = cascade_for("div", None, &[], "", Some("font-size: 5vw"));
    assert_eq!(s.font_size, 40.0);
}

#[test]
fn percentage_line_height_becomes_a_number() {
    // percent line-height is relative to the element's own font size
    let s = cascade_for("p", None, &[], "p { line-height: 150%; }", None);
    assert_eq!(s.line_height, LineHeight::Number(1.5));
    let s = cascade_for("p", None, &[], "", Some("line-height: 200%"));
    assert_eq!(s.line_height, LineHeight::Number(2.0));
    // absolute lengths stay lengths for layout to resolve
    let s = cascade_for("p", None, &[], "p { line-height: 1.5em; }", None);
    assert_eq!(
        s.line_height,
        LineHeight::Length(Length(1.5, LengthUnit::Em))
    );
}

#[test]
fn parse_sides_rejects_unparsable_components() {
    // a dropped component used to change the arity (`10px calc(...)` → `10px`)
    assert!(crate::parser::parse_sides("10px calc(1px + 2px)").is_none());
    assert!(crate::parser::parse_sides("1px foo").is_none());
    assert!(crate::parser::parse_sides("1px 2px 3px 4px 5px").is_none());
    assert_eq!(
        crate::parser::parse_sides("0 auto").unwrap().top,
        Value::Number(0.0)
    );
    // so the declaration is ignored instead of half-applied
    let s = cascade_for("p", None, &[], "p { margin: 10px foo; }", None);
    assert_eq!(s.margin.top, Some(Length(1.0, LengthUnit::Em))); // UA margin survives
                                                                 // a `calc()` that does not parse is such a component, too
    assert!(crate::parser::parse_sides("10px calc(1px + red)").is_none());
    let s = cascade_for("p", None, &[], "p { margin: 10px calc(1px + red); }", None);
    assert_eq!(s.margin.top, Some(Length(1.0, LengthUnit::Em))); // UA margin survives
                                                                 // while one that does is a length: the value is whole, not one component shorter
    let s = cascade_for("div", None, &[], "", Some("margin: 10px calc(1px + 2px)"));
    assert_eq!(
        s.margin,
        Sides {
            top: Some(Length(10.0, LengthUnit::Px)),
            right: Some(Length(3.0, LengthUnit::Px)),
            bottom: Some(Length(10.0, LengthUnit::Px)),
            left: Some(Length(3.0, LengthUnit::Px)),
        }
    );
}

#[test]
fn hsl_colors() {
    let c = |s: &str| parse_color(s).unwrap();
    assert_eq!(c("hsl(0, 100%, 50%)"), Color::rgb(255, 0, 0));
    assert_eq!(c("hsl(120 50% 50%)"), Color::rgb(64, 191, 64));
    assert_eq!(c("hsl(120 50% 50% / 0.5)"), Color::rgba(64, 191, 64, 128));
    assert_eq!(c("hsl(120, 50%, 50% / 50%)"), Color::rgba(64, 191, 64, 128));
    assert_eq!(c("hsla(240, 100%, 50%, 0.2)"), Color::rgba(0, 0, 255, 51));
    // hue in degrees or turns (half a turn is 180°); negative hues wrap
    assert_eq!(c("hsl(120deg 100% 50%)"), Color::rgb(0, 255, 0));
    assert_eq!(c("hsl(0.5turn, 100%, 50%)"), Color::rgb(0, 255, 255));
    assert_eq!(c("hsl(-240, 100%, 50%)"), Color::rgb(0, 255, 0));
    assert_eq!(c("HSL(0, 100%, 50%)"), Color::rgb(255, 0, 0));
    // saturation and lightness clamp
    assert_eq!(c("hsl(0, 150%, 50%)"), Color::rgb(255, 0, 0));
    assert_eq!(c("hsl(0, 100%, 120%)"), Color::WHITE);
    // malformed calls are not colors
    assert!(parse_color("hsl(1, 2%)").is_none());
    assert!(parse_color("hsl(1, 2, 3, 4, 5)").is_none());
    assert!(parse_color("hsl(120, 50%, 50%, 0.5 / 0.5)").is_none());
    assert!(parse_color("hsl(").is_none());
}

#[test]
fn all_named_colors() {
    // The 148 named colors of CSS Color Module Level 4, as `name=hex`.
    const NAMED: &str = concat!(
        "aliceblue=f0f8ff antiquewhite=faebd7 aqua=00ffff aquamarine=7fffd4 azure=f0ffff ",
        "beige=f5f5dc bisque=ffe4c4 black=000000 blanchedalmond=ffebcd blue=0000ff ",
        "blueviolet=8a2be2 brown=a52a2a burlywood=deb887 cadetblue=5f9ea0 chartreuse=7fff00 ",
        "chocolate=d2691e coral=ff7f50 cornflowerblue=6495ed cornsilk=fff8dc crimson=dc143c ",
        "cyan=00ffff darkblue=00008b darkcyan=008b8b darkgoldenrod=b8860b darkgray=a9a9a9 ",
        "darkgreen=006400 darkgrey=a9a9a9 darkkhaki=bdb76b darkmagenta=8b008b ",
        "darkolivegreen=556b2f darkorange=ff8c00 darkorchid=9932cc darkred=8b0000 ",
        "darksalmon=e9967a darkseagreen=8fbc8f darkslateblue=483d8b darkslategray=2f4f4f ",
        "darkslategrey=2f4f4f darkturquoise=00ced1 darkviolet=9400d3 deeppink=ff1493 ",
        "deepskyblue=00bfff dimgray=696969 dimgrey=696969 dodgerblue=1e90ff firebrick=b22222 ",
        "floralwhite=fffaf0 forestgreen=228b22 fuchsia=ff00ff gainsboro=dcdcdc ",
        "ghostwhite=f8f8ff gold=ffd700 goldenrod=daa520 gray=808080 green=008000 ",
        "greenyellow=adff2f grey=808080 honeydew=f0fff0 hotpink=ff69b4 indianred=cd5c5c ",
        "indigo=4b0082 ivory=fffff0 khaki=f0e68c lavender=e6e6fa lavenderblush=fff0f5 ",
        "lawngreen=7cfc00 lemonchiffon=fffacd lightblue=add8e6 lightcoral=f08080 ",
        "lightcyan=e0ffff lightgoldenrodyellow=fafad2 lightgray=d3d3d3 lightgreen=90ee90 ",
        "lightgrey=d3d3d3 lightpink=ffb6c1 lightsalmon=ffa07a lightseagreen=20b2aa ",
        "lightskyblue=87cefa lightslategray=778899 lightslategrey=778899 ",
        "lightsteelblue=b0c4de lightyellow=ffffe0 lime=00ff00 limegreen=32cd32 ",
        "linen=faf0e6 magenta=ff00ff maroon=800000 mediumaquamarine=66cdaa ",
        "mediumblue=0000cd mediumorchid=ba55d3 mediumpurple=9370db mediumseagreen=3cb371 ",
        "mediumslateblue=7b68ee mediumspringgreen=00fa9a mediumturquoise=48d1cc ",
        "mediumvioletred=c71585 midnightblue=191970 mintcream=f5fffa mistyrose=ffe4e1 ",
        "moccasin=ffe4b5 navajowhite=ffdead navy=000080 oldlace=fdf5e6 olive=808000 ",
        "olivedrab=6b8e23 orange=ffa500 orangered=ff4500 orchid=da70d6 ",
        "palegoldenrod=eee8aa palegreen=98fb98 paleturquoise=afeeee palevioletred=db7093 ",
        "papayawhip=ffefd5 peachpuff=ffdab9 peru=cd853f pink=ffc0cb plum=dda0dd ",
        "powderblue=b0e0e6 purple=800080 rebeccapurple=663399 red=ff0000 rosybrown=bc8f8f ",
        "royalblue=4169e1 saddlebrown=8b4513 salmon=fa8072 sandybrown=f4a460 ",
        "seagreen=2e8b57 seashell=fff5ee sienna=a0522d silver=c0c0c0 skyblue=87ceeb ",
        "slateblue=6a5acd slategray=708090 slategrey=708090 snow=fffafa springgreen=00ff7f ",
        "steelblue=4682b4 tan=d2b48c teal=008080 thistle=d8bfd8 tomato=ff6347 ",
        "turquoise=40e0d0 violet=ee82ee wheat=f5deb3 white=ffffff whitesmoke=f5f5f5 ",
        "yellow=ffff00 yellowgreen=9acd32",
    );
    let mut names = 0;
    for entry in NAMED.split_whitespace() {
        let (name, hex) = entry.split_once('=').unwrap();
        assert_eq!(
            parse_color(name),
            parse_color(&format!("#{hex}")),
            "{name} should be #{hex}"
        );
        assert_eq!(
            parse_color(&name.to_ascii_uppercase()),
            parse_color(&format!("#{hex}")),
            "{name} should match case-insensitively"
        );
        names += 1;
    }
    assert_eq!(names, 148);
    // the samples named in the defect report
    assert_eq!(
        parse_color("mediumseagreen"),
        Some(Color::rgb(60, 179, 113))
    );
    assert_eq!(parse_color("darkorange"), Some(Color::rgb(255, 140, 0)));
    assert_eq!(
        parse_color("lightgoldenrodyellow"),
        Some(Color::rgb(250, 250, 210))
    );
}

#[test]
fn media_features_accept_em_and_nested_media_conjoin() {
    // `em`/`rem` in a feature used to count as px
    let sheet = Stylesheet::parse("@media (min-width: 40em) { p { color: red; } }");
    assert_eq!(
        sheet.rules[0].media,
        Some(crate::parser::MediaQuery {
            min_width: Some(640.0),
            max_width: None,
        })
    );
    assert_eq!(
        color_at("p", "@media (min-width: 40em) { p { color: red; } }", 600.0),
        Color::BLACK
    );
    assert_eq!(
        color_at("p", "@media (min-width: 40em) { p { color: red; } }", 700.0),
        Color::rgb(255, 0, 0)
    );

    // nested @media: outer and inner conditions must both hold
    let css = "@media (min-width: 400px) { @media (max-width: 800px) { p { color: red; } } }";
    let sheet = Stylesheet::parse(css);
    assert_eq!(sheet.rules.len(), 1);
    assert_eq!(
        sheet.rules[0].media,
        Some(crate::parser::MediaQuery {
            min_width: Some(400.0),
            max_width: Some(800.0),
        })
    );
    assert_eq!(color_at("p", css, 300.0), Color::BLACK);
    assert_eq!(color_at("p", css, 600.0), Color::rgb(255, 0, 0));
    assert_eq!(color_at("p", css, 900.0), Color::BLACK);

    // an empty range can never match: the rule is dropped
    for css in [
        "@media (min-width: 800px) { @media (max-width: 400px) { p { color: red; } } }",
        "@media print { @media screen { p { color: red; } } }",
    ] {
        assert!(Stylesheet::parse(css).rules.is_empty(), "{css}");
    }
}

#[test]
fn media_not_negates_the_media_type() {
    // a screen-only browser: `not print` always applies, `not screen` never does
    let css = "@media not print { p { color: red; } } @media not screen { p { color: green; } }";
    assert_eq!(color_at("p", css, 800.0), Color::rgb(255, 0, 0));
    assert_eq!(
        color_at("p", "@media not all { p { color: red; } }", 800.0),
        Color::BLACK
    );
    // the features of a negated-print query still apply
    let css = "@media not print and (min-width: 600px) { p { color: red; } }";
    assert_eq!(color_at("p", css, 500.0), Color::BLACK);
    assert_eq!(color_at("p", css, 700.0), Color::rgb(255, 0, 0));
    // `not screen and (...)` can never hold
    assert_eq!(
        color_at(
            "p",
            "@media not screen and (min-width: 10px) { p { color: red; } }",
            800.0
        ),
        Color::BLACK
    );
}

#[test]
fn media_query_lists_and_types() {
    // a comma-separated list holds when any of its queries does: the print
    // alternative is dropped and the screen one keeps its feature
    let css = "@media only screen and (min-width: 600px), print { p { color: red; } }";
    assert_eq!(color_at("p", css, 500.0), Color::BLACK);
    assert_eq!(color_at("p", css, 700.0), Color::rgb(255, 0, 0));
    assert_eq!(
        color_at("p", "@media screen, print { p { color: red; } }", 100.0),
        Color::rgb(255, 0, 0)
    );
    // overlapping alternatives are one range
    let css = "@media (max-width: 500px), (min-width: 400px) and (max-width: 800px) { p { color: red; } }";
    assert_eq!(color_at("p", css, 300.0), Color::rgb(255, 0, 0));
    assert_eq!(color_at("p", css, 600.0), Color::rgb(255, 0, 0));
    assert_eq!(color_at("p", css, 900.0), Color::BLACK);
    // `only` says nothing, and `and` may start a line
    let css = "@media only screen and (max-width: 400px) { p { color: red; } }";
    assert_eq!(color_at("p", css, 800.0), Color::BLACK);
    let css = "@media screen\nand (max-width: 400px) { p { color: red; } }";
    assert_eq!(color_at("p", css, 800.0), Color::BLACK);
    assert_eq!(color_at("p", css, 300.0), Color::rgb(255, 0, 0));
    // any other media type is not this screen
    assert_eq!(
        color_at("p", "@media speech { p { color: red; } }", 800.0),
        Color::BLACK
    );
}

#[test]
fn media_prelude_with_unicode_whitespace_does_not_panic() {
    // the prelude used to be sliced at a fixed byte offset that can fall
    // inside a multibyte character
    let sheet = Stylesheet::parse("@\u{a0}\u{a0}\u{a0}media screen { p { color: red; } }");
    assert_eq!(sheet.rules.len(), 1);
    // `@mediafoo` is some other at-rule, not a media block
    let sheet = Stylesheet::parse("@mediafoo screen { p { color: red; } }");
    assert!(sheet.rules.is_empty());
}

#[test]
fn hidden_attribute_forces_display_none() {
    let doc = Node::new(NodeKind::Document);
    let el = Node::element("div");
    if let NodeKind::Element(e) = &mut el.borrow_mut().kind {
        e.set_attr("hidden", "");
    }
    append_child(&doc, el.clone());
    let none = Stylesheet::parse("");
    // the UA sheet gives div display: block — the attribute still wins
    let s = compute_styles(&el, ua_stylesheet(), &[&none], None, 800.0);
    assert_eq!(s.display, Display::None);
    // an explicit author `display` beats the attribute
    let author = Stylesheet::parse("div { display: block; }");
    let s = compute_styles(&el, ua_stylesheet(), &[&author], None, 800.0);
    assert_eq!(s.display, Display::Block);
    // ... and so does an inline one
    set_style(&el, "display: inline");
    let s = compute_styles(&el, ua_stylesheet(), &[&none], None, 800.0);
    assert_eq!(s.display, Display::Inline);
}

#[test]
fn font_shorthand() {
    let s = cascade_for("p", None, &[], "", Some("font: bold 14px monospace"));
    assert_eq!(s.font_size, 14.0);
    assert_eq!(s.font_weight, 700);
    assert_eq!(s.font_family, FamilyKind::Mono);
    assert_eq!(s.font_style, FontStyle::Normal);
    assert_eq!(s.line_height, LineHeight::Normal);

    let s = cascade_for("p", None, &[], "", Some("font: 12px/1.5 Arial, sans-serif"));
    assert_eq!(s.font_size, 12.0);
    assert_eq!(s.line_height, LineHeight::Number(1.5));
    assert_eq!(s.font_family, FamilyKind::Sans);

    let s = cascade_for(
        "p",
        None,
        &[],
        "",
        Some("font: italic small-caps bold 16px/2 cursive"),
    );
    assert_eq!(s.font_style, FontStyle::Italic);
    assert_eq!(s.font_weight, 700);
    assert_eq!(s.font_size, 16.0);
    assert_eq!(s.line_height, LineHeight::Number(2.0));

    // other accepted shapes
    let s = cascade_for("p", None, &[], "", Some("font: 700 1.2rem/150% serif"));
    assert_eq!(s.font_weight, 700);
    assert_eq!(s.font_size, 19.2);
    assert_eq!(s.line_height, LineHeight::Number(1.5));
    assert_eq!(s.font_family, FamilyKind::Serif);
    let s = cascade_for(
        "p",
        None,
        &[],
        "",
        Some("font: normal normal 14px / 2 \"Times New Roman\""),
    );
    assert_eq!(s.font_style, FontStyle::Normal);
    assert_eq!(s.font_weight, 400);
    assert_eq!(s.line_height, LineHeight::Number(2.0));
    assert_eq!(s.font_family, FamilyKind::Serif);
    let s = cascade_for("span", None, &[], "", Some("font: smaller serif"));
    assert_eq!(s.font_size, 12.8); // 80% of the inherited 16px
    assert_eq!(s.font_family, FamilyKind::Serif);
}

#[test]
fn font_shorthand_resets_and_rejects() {
    // a shorthand resets the parts it omits, like a real browser
    let s = cascade_child(
        "font-size: 20px; line-height: 2",
        "span",
        "font: 14px serif",
    );
    assert_eq!(s.font_size, 14.0);
    assert_eq!(s.line_height, LineHeight::Normal);
    // ... including a UA weight: <b style="font: 14px serif"> is not bold
    let s = cascade_for("b", None, &[], "", Some("font: 14px serif"));
    assert_eq!(s.font_weight, 400);

    // unsupported or invalid forms are ignored, never half-applied
    let s = cascade_for(
        "p",
        None,
        &[],
        "p { color: red; font-size: 18px; }",
        Some("font: caption; font: 14px; font: bold 14px 700px serif; font: bold bold 14px serif"),
    );
    assert_eq!(s.font_size, 18.0);
    assert_eq!(s.color, Color::rgb(255, 0, 0));

    // `font: inherit` is a supported form: it takes the parent's whole font.
    // On the root that is the initial font
    let s = cascade_for(
        "p",
        None,
        &[],
        "p { color: red; font-size: 18px; }",
        Some("font: inherit"),
    );
    assert_eq!(s.font_size, 16.0);
    assert_eq!(s.color, Color::rgb(255, 0, 0));
    // ... and below a styled parent, every part of it
    let s = cascade_child("font: italic bold 20px/2 serif", "span", "font: inherit");
    assert_eq!(s.font_size, 20.0);
    assert_eq!(s.font_weight, 700);
    assert_eq!(s.font_style, FontStyle::Italic);
    assert_eq!(s.line_height, LineHeight::Number(2.0));
    assert_eq!(s.font_family, FamilyKind::Serif);
}

#[test]
fn important_allows_whitespace_and_case() {
    let decls = parse_declarations(
        "color: red ! important; margin: 0 !IMPORTANT; padding: 1px !importantly",
    );
    assert!(decls[0].important);
    assert_eq!(decls[0].value, Value::Color(Color::rgb(255, 0, 0)));
    assert!(decls[1].important);
    assert_eq!(decls[1].value, Value::Number(0.0));
    // anything else after the `!` is just part of the value
    assert!(!decls[2].important);
    // and it still wins the cascade
    let s = cascade_for(
        "p",
        None,
        &["x"],
        "p { color: red ! important; } .x { color: green; }",
        None,
    );
    assert_eq!(s.color, Color::rgb(255, 0, 0));
}

// --------------------------------------------------- context and borders

/// `Sides` with `value` on the named side and `rest` on the others.
fn one_side<T: Copy>(side: &str, value: T, rest: T) -> Sides<T> {
    let mut sides = Sides::uniform(rest);
    match side {
        "top" => sides.top = value,
        "right" => sides.right = value,
        "bottom" => sides.bottom = value,
        _ => sides.left = value,
    }
    sides
}

#[test]
fn rem_font_size_follows_the_root_font_size() {
    // `rem` used to be hard-coded to 16px at compute time
    let s = cascade_for("p", None, &[], "p { font-size: 2rem; }", None);
    assert_eq!(s.font_size, 32.0);

    let doc = Node::new(NodeKind::Document);
    let el = Node::element("p");
    append_child(&doc, el.clone());
    let css = "p { font-size: 2rem; border-left: 0.1rem solid red; margin-left: 3rem; }";
    let author = Stylesheet::parse(css);
    let ctx = StyleCtx {
        viewport_width: 800.0,
        root_font: 20.0,
    };
    let s = compute_styles_in(&el, ua_stylesheet(), &[&author], None, &ctx);
    assert_eq!(s.font_size, 40.0);
    assert_eq!(s.border_width, one_side("left", 2.0, 0.0));
    // other rem lengths are left for layout, which knows the root font
    assert_eq!(s.margin.left, Some(Length(3.0, LengthUnit::Rem)));
    // the root element's own font is the root font
    let none = Stylesheet::parse("");
    let s = compute_styles_in(&el, ua_stylesheet(), &[&none], None, &ctx);
    assert_eq!(s.font_size, 20.0);
    // the plain entry point keeps assuming 16px
    let s = compute_styles(&el, ua_stylesheet(), &[&none], None, 800.0);
    assert_eq!(s.font_size, 16.0);
}

#[test]
fn border_shorthands_fill_every_side() {
    // the per-side shorthands used to be ignored entirely
    for side in ["top", "right", "bottom", "left"] {
        let css = format!("div {{ border-{side}: 1px solid red; }}");
        let s = cascade_for("div", None, &[], &css, None);
        assert_eq!(s.border_width, one_side(side, 1.0, 0.0), "{side}");
        assert_eq!(
            s.border_style,
            one_side(side, BorderStyle::Solid, BorderStyle::None),
            "{side}"
        );
        assert_eq!(s.border_color, Color::rgb(255, 0, 0), "{side}");
    }
    // width, style and color in any order; a longhand after the shorthand
    // refines one side
    let css = "div { border: red solid 2px; border-top: 4px dotted blue; }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(s.border_width, one_side("top", 4.0, 2.0));
    assert_eq!(
        s.border_style,
        one_side("top", BorderStyle::Dotted, BorderStyle::Solid)
    );
    // one color field: the last declaration's color wins
    assert_eq!(s.border_color, Color::rgb(0, 0, 255));
    // a width given as a keyword
    let s = cascade_for("div", None, &[], "div { border: thin solid red; }", None);
    assert_eq!(s.border_width, Sides::uniform(1.0));
}

#[test]
fn border_longhands() {
    // `border: 1px dashed blue` used to lose the style
    let s = cascade_for("div", None, &[], "div { border: 1px dashed blue; }", None);
    assert_eq!(s.border_style, Sides::uniform(BorderStyle::Dashed));
    assert_eq!(s.border_width, Sides::uniform(1.0));
    // every style keyword, clockwise
    let css =
        "div { border-style: groove ridge inset outset; border-width: thin medium thick 2px; }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(
        s.border_style,
        Sides {
            top: BorderStyle::Groove,
            right: BorderStyle::Ridge,
            bottom: BorderStyle::Inset,
            left: BorderStyle::Outset,
        }
    );
    assert_eq!(
        s.border_width,
        Sides {
            top: 1.0,
            right: 3.0,
            bottom: 5.0,
            left: 2.0,
        }
    );
    // per-side longhands, in em as well as px
    let css = "div { border-top-style: dotted; border-top-width: 0.25em; border-left-color: hsl(120, 100%, 50%); }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(
        s.border_style,
        one_side("top", BorderStyle::Dotted, BorderStyle::None)
    );
    assert_eq!(s.border_width, one_side("top", 4.0, 0.0));
    assert_eq!(s.border_color, Color::rgb(0, 255, 0));
    // a list of colors is one color: the last wins
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { border-color: red blue green yellow; }",
        None,
    );
    assert_eq!(s.border_color, Color::rgb(255, 255, 0));
    // the UA sheet's rule still computes
    let s = cascade_for("hr", None, &[], "", None);
    assert_eq!(s.border_width, Sides::uniform(1.0));
    assert_eq!(s.border_style, Sides::uniform(BorderStyle::Solid));
}

#[test]
fn border_resets_and_undrawn_sides() {
    // these used to leave an earlier border in place
    for reset in ["none", "0", "hidden"] {
        let css = format!("div {{ border: 2px solid red; border: {reset}; }}");
        let s = cascade_for("div", None, &[], &css, None);
        assert_eq!(s.border_width, Sides::uniform(0.0), "{reset}");
        assert!(!s.border_visible(), "{reset}");
    }
    // a side whose style is none or hidden computes to width 0
    let css =
        "div { border: 2px solid red; border-bottom-style: hidden; border-left-style: none; }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(
        s.border_width,
        Sides {
            top: 2.0,
            right: 2.0,
            bottom: 0.0,
            left: 0.0,
        }
    );
    // a width without a style draws nothing; a style without a width is `medium`
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { border-width: 3px; border-color: red; }",
        None,
    );
    assert_eq!(s.border_width, Sides::uniform(0.0));
    let s = cascade_for("div", None, &[], "div { border-style: solid; }", None);
    assert_eq!(s.border_width, Sides::uniform(3.0));
    // `border: 1px red` is solid, `border: solid` is medium
    let s = cascade_for("div", None, &[], "div { border: 1px red; }", None);
    assert_eq!(s.border_style, Sides::uniform(BorderStyle::Solid));
    assert_eq!(s.border_color, Color::rgb(255, 0, 0));
    let s = cascade_for("div", None, &[], "div { border: solid; }", None);
    assert_eq!(s.border_width, Sides::uniform(3.0));
    // the default is `none` on every side
    assert_eq!(
        ComputedStyle::default().border_style,
        Sides::uniform(BorderStyle::None)
    );
    assert_eq!(ComputedStyle::default().border_width, Sides::uniform(0.0));
    // only none and hidden are undrawn
    assert!(!BorderStyle::None.is_visible());
    assert!(!BorderStyle::Hidden.is_visible());
    assert!(BorderStyle::Dotted.is_visible());
}

#[test]
fn invalid_values_leave_earlier_declarations_alone() {
    // an unparsable value is ignored; it must not clear what came before
    let s = cascade_for("td", None, &[], "td { padding: 10px foo; }", None); // UA: 1px
    assert_eq!(
        s.padding,
        Sides {
            top: Length(1.0, LengthUnit::Px),
            right: Length(1.0, LengthUnit::Px),
            bottom: Length(1.0, LengthUnit::Px),
            left: Length(1.0, LengthUnit::Px),
        },
    );
    let css = "div { border: 2px solid red; border-width: 3px foo; border-style: solid bar; border: 1px baz; }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(s.border_width, Sides::uniform(2.0));
    assert_eq!(s.border_style, Sides::uniform(BorderStyle::Solid));
    let css = "div { display: flex; gap: 10px; gap: foo; border-radius: 4px; border-radius: bar; }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(s.gap, Some(Length(10.0, LengthUnit::Px)));
    assert_eq!(s.border_radius, Some(Length(4.0, LengthUnit::Px)));
    // an unterminated url( is a component that does not parse: the shorthand
    // is invalid as a whole rather than one component shorter
    let s = cascade_for("p", None, &[], "", Some("margin: 0 url(x"));
    assert_eq!(s.margin.top, Some(Length(1.0, LengthUnit::Em))); // UA margin survives
    let css = "div { border: 2px solid red; border: 1px url(x; }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(s.border_width, Sides::uniform(2.0));
}

#[test]
fn flex_item_properties_parse() {
    let css = "div { flex-direction: row-reverse; justify-content: space-evenly; \
               align-items: center; align-self: flex-end; align-content: space-between; \
               flex-wrap: wrap-reverse; order: 3; flex-grow: 2; flex-shrink: 0.5; flex-basis: 30% }";
    let s = cascade_for("div", None, &[], css, None);
    assert_eq!(s.flex_direction, FlexDirection::RowReverse);
    assert_eq!(s.justify_content, JustifyContent::SpaceEvenly);
    assert_eq!(s.align_items, AlignItems::Center);
    assert_eq!(s.align_self, Some(AlignItems::FlexEnd));
    assert_eq!(s.align_content, AlignContent::SpaceBetween);
    assert_eq!(s.flex_wrap, FlexWrap::WrapReverse);
    assert_eq!(s.order, 3);
    assert_eq!((s.flex_grow, s.flex_shrink), (2.0, 0.5));
    assert_eq!(s.flex_basis, Some(Length(30.0, LengthUnit::Percent)));
    // nothing of it is inherited: a plain item starts over
    let s = cascade_child("display: flex; order: 3", "span", "");
    assert_eq!(s.order, 0);

    // the `flex` shorthand: what it leaves out, and its two keywords
    let flex = |style: &str| {
        let s = cascade_for("div", None, &[], "", Some(style));
        (s.flex_grow, s.flex_shrink, s.flex_basis)
    };
    assert_eq!(
        flex("flex: 2"),
        (2.0, 1.0, Some(zero())),
        "`flex: 2` is `2 1 0`"
    );
    assert_eq!(
        flex("flex: 1 0 100px"),
        (1.0, 0.0, Some(Length(100.0, LengthUnit::Px)))
    );
    assert_eq!(
        flex("flex: 30%"),
        (1.0, 1.0, Some(Length(30.0, LengthUnit::Percent)))
    );
    assert_eq!(flex("flex: auto"), (1.0, 1.0, None));
    assert_eq!(flex("flex: none"), (0.0, 0.0, None));
    assert_eq!(flex("flex: 1; flex: initial"), (0.0, 1.0, None));
    // a negative factor invalidates the shorthand as a whole
    assert_eq!(flex("flex: 1 1 auto; flex: -1"), (1.0, 1.0, None));

    // `place-*`: two keywords split up, one sets both
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("place-content: center space-between; place-items: end"),
    );
    assert_eq!(s.align_content, AlignContent::Center);
    assert_eq!(s.justify_content, JustifyContent::SpaceBetween);
    assert_eq!(s.align_items, AlignItems::FlexEnd);
    let s = cascade_for("div", None, &[], "", Some("place-content: flex-end"));
    assert_eq!(s.align_content, AlignContent::FlexEnd);
    assert_eq!(s.justify_content, JustifyContent::FlexEnd);
    // `align-self: auto` follows the container's `align-items`
    let s = cascade_for("div", None, &[], "", Some("align-self: auto"));
    assert_eq!(s.align_self, None);
    // out of the flow, an inline box is a block: `inline` and `inline-block`
    // lay out as `block` once absolutely positioned, but not when relative
    let s = cascade_for("span", None, &[], "", Some("position: absolute"));
    assert_eq!(s.display, Display::Block);
    let s = cascade_for("span", None, &[], "", Some("position: fixed"));
    assert_eq!(s.display, Display::Block);
    let s = cascade_for(
        "span",
        None,
        &[],
        "",
        Some("display: inline-block; position: fixed"),
    );
    assert_eq!(s.display, Display::Block);
    let s = cascade_for(
        "span",
        None,
        &[],
        "",
        Some("display: inline-block; position: relative"),
    );
    assert_eq!(s.display, Display::InlineBlock);
}

// ---------------------------------------- custom properties and var()

/// An element with `attrs`.
fn el(tag: &str, attrs: &[(&str, &str)]) -> NodeRef {
    let n = Node::element(tag);
    if let NodeKind::Element(e) = &mut n.borrow_mut().kind {
        for (k, v) in attrs {
            e.set_attr(k, v);
        }
    }
    n
}

/// `node`'s computed `color` under one author sheet.
fn color_with(node: &NodeRef, css: &str) -> Color {
    let sheet = Stylesheet::parse(css);
    compute_styles(node, ua_stylesheet(), &[&sheet], None, 800.0).color
}

#[test]
fn custom_properties_cascade_and_substitute() {
    // names keep their case; the value is whatever text was written
    let s = cascade_for(
        "div",
        None,
        &[],
        ":root { --Brand-Color: 1px  solid  red; } div { border: var(--Brand-Color); }",
        None,
    );
    assert_eq!(s.border_width, Sides::uniform(1.0));
    assert_eq!(s.border_style, Sides::uniform(BorderStyle::Solid));
    assert_eq!(s.border_color, Color::rgb(255, 0, 0));
    // ... so the other spelling is another variable: the fallback is used
    let s = cascade_for(
        "div",
        None,
        &[],
        ":root { --brand: red; } div { color: var(--Brand, blue); }",
        None,
    );
    assert_eq!(s.color, Color::rgb(0, 0, 255));
}

#[test]
fn custom_properties_follow_the_cascade() {
    // later beats earlier at equal specificity, a class beats a tag, and
    // !important beats both
    let css = "div { --c: red; } div { --c: blue; } .x { --c: green; } \
               div { --d: red !important; } .x { --d: blue; }";
    let s = cascade_for("div", None, &["x"], css, None);
    assert_eq!(s.custom_prop("--c"), Some("green"));
    assert_eq!(s.custom_prop("--d"), Some("red"));
    // the inline style is the last word
    let s = cascade_for("div", None, &[], "div { --c: green; }", Some("--c: black"));
    assert_eq!(s.custom_prop("--c"), Some("black"));
}

#[test]
fn custom_properties_are_inherited() {
    let s = cascade_child(
        "--c: green; --pad: 4px 8px",
        "span",
        "color: var(--c); padding: var(--pad)",
    );
    assert_eq!(s.color, Color::rgb(0, 128, 0));
    assert_eq!(
        s.padding,
        Sides {
            top: Length(4.0, LengthUnit::Px),
            right: Length(8.0, LengthUnit::Px),
            bottom: Length(4.0, LengthUnit::Px),
            left: Length(8.0, LengthUnit::Px),
        }
    );
    assert_eq!(s.custom_prop("--c"), Some("green"));
    // an element's own declaration covers what it inherits
    let s = cascade_child("--c: green", "span", "--c: red; color: var(--c)");
    assert_eq!(s.color, Color::rgb(255, 0, 0));
    // a variable may be defined after the property that reads it
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { color: var(--c); } div { --c: teal; }",
        None,
    );
    assert_eq!(s.color, Color::rgb(0, 128, 128));
    // a variable's value may be another var()
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { --a: var(--b); --b: navy; color: var(--a); }",
        None,
    );
    assert_eq!(s.color, Color::rgb(0, 0, 128));
    // `initial` makes an inherited variable undefined again
    let s = cascade_child("--x: red", "span", "--x: initial; color: var(--x, blue)");
    assert_eq!(s.color, Color::rgb(0, 0, 255));
}

#[test]
fn var_fallbacks_and_invalid_values() {
    let s = cascade_for("p", None, &[], "", Some("color: var(--nope, orange)"));
    assert_eq!(s.color, Color::rgb(255, 165, 0));
    // a fallback may hold several values, commas among them, and nest var()
    let s = cascade_for(
        "p",
        None,
        &[],
        "",
        Some("--a: 2px; border: var(--nope, 1px var(--also-nope, dashed) var(--nope, rgb(0, 128, 0)))"),
    );
    assert_eq!(s.border_style, Sides::uniform(BorderStyle::Dashed));
    assert_eq!(s.border_color, Color::rgb(0, 128, 0));
    let s = cascade_for(
        "p",
        None,
        &[],
        "",
        Some("margin: var(--nope, 1px 2px 3px 4px)"),
    );
    assert_eq!(s.margin.top, Some(Length(1.0, LengthUnit::Px)));
    assert_eq!(s.margin.left, Some(Length(4.0, LengthUnit::Px)));
    // an undefined variable without a fallback makes the declaration invalid:
    // it is ignored, and what came before stands
    let s = cascade_for(
        "p",
        None,
        &[],
        "p { color: red; color: var(--nope); }",
        None,
    );
    assert_eq!(s.color, Color::rgb(255, 0, 0));
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { width: 50px; width: var(--nope); }",
        None,
    );
    assert_eq!(s.width, Some(Length(50.0, LengthUnit::Px)));
    // so does a value that is not valid once substituted
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { --w: banana; width: 50px; width: var(--w); }",
        None,
    );
    assert_eq!(s.width, Some(Length(50.0, LengthUnit::Px)));
    // two variables that refer to each other never resolve: the declaration
    // is dropped instead of looping
    let s = cascade_for(
        "p",
        None,
        &[],
        "p { --a: var(--b); --b: var(--a); color: var(--a); }",
        None,
    );
    assert_eq!(s.color, Color::BLACK);
}

// ----------------------------------------------------------------- calc()

#[test]
fn calc_parses_to_a_sum_of_terms() {
    let sum = |text: &str| match parse_value(text) {
        Some(Value::Calc(c)) => Some(c),
        _ => None,
    };
    assert_eq!(
        sum("calc(100% - 20px)"),
        Some(CalcLength {
            percent: 100.0,
            px: -20.0,
            ..CalcLength::ZERO
        })
    );
    // nested parentheses, and products bind tighter than sums
    assert_eq!(
        sum("calc((1px + 2px) * 3)"),
        Some(CalcLength {
            px: 9.0,
            ..CalcLength::ZERO
        })
    );
    assert_eq!(
        sum("calc(1px + 2px * 3)"),
        Some(CalcLength {
            px: 7.0,
            ..CalcLength::ZERO
        })
    );
    assert_eq!(
        sum("calc(10px / 4)"),
        Some(CalcLength {
            px: 2.5,
            ..CalcLength::ZERO
        })
    );
    assert_eq!(
        sum("calc(2 * (50% - 1em))"),
        Some(CalcLength {
            percent: 100.0,
            em: -2.0,
            ..CalcLength::ZERO
        })
    );
    // a `-` before a number signs it, between two operands it subtracts
    assert_eq!(
        sum("calc(5px - -3px)"),
        Some(CalcLength {
            px: 8.0,
            ..CalcLength::ZERO
        })
    );
    assert_eq!(
        sum("calc(2*-3px)"),
        Some(CalcLength {
            px: -6.0,
            ..CalcLength::ZERO
        })
    );
    // units convert as `parse_length` does: 2ex is 1em
    assert_eq!(
        sum("calc( -2ex + 1em )"),
        Some(CalcLength {
            em: 0.0,
            ..CalcLength::ZERO
        })
    );
    // a number is not a length, and neither is a malformed expression
    for bad in [
        "calc(5)",
        "calc(1px + red)",
        "calc(1px + 2)",
        "calc(1px * 2px)",
        "calc(1px / 0)",
        "calc(1px + 2px",
        "calc(1px-2px)",
        "calc(1px +2px)",
        "calc()",
    ] {
        assert!(sum(bad).is_none(), "{bad}");
    }
    // and these are not calc at all
    assert_eq!(
        parse_value("calc"),
        Some(Value::Keyword("calc".to_string()))
    );
    assert_eq!(
        parse_value("var(--x, 1px)"),
        Some(Value::Raw("var(--x, 1px)".to_string()))
    );
}

#[test]
fn calc_lengths_resolve_at_used_value_time() {
    let c = CalcLength {
        px: 10.0,
        percent: 50.0,
        em: 1.0,
        rem: 2.0,
        vw: 10.0,
        vh: 20.0,
    };
    let ctx = ResolveCtx {
        parent_font: 20.0,
        root_font: 10.0,
        container_width: 200.0,
        viewport: (800.0, 600.0),
    };
    // 10 + 50% of 200 + 1em + 2rem + 10vw + 20vh
    assert_eq!(
        c.resolve_in(&ctx),
        10.0 + 100.0 + 20.0 + 20.0 + 80.0 + 120.0
    );
    // for a height the percentage is of the containing height, which has to
    // be known
    assert_eq!(
        c.resolve_height_in(&ctx, Some(100.0)),
        Some(10.0 + 50.0 + 20.0 + 20.0 + 80.0 + 120.0)
    );
    assert_eq!(c.resolve_height_in(&ctx, None), None);
    // a sum without a percentage does not need it
    let plain = CalcLength { percent: 0.0, ..c };
    assert_eq!(
        plain.resolve_height_in(&ctx, None),
        Some(plain.resolve_in(&ctx))
    );
    // a plain length is the one-term case
    let em = CalcLength::from(Length(3.0, LengthUnit::Em));
    assert_eq!(em.single_term(), Some(Length(3.0, LengthUnit::Em)));
    assert_eq!(c.single_term(), None);
    assert!(CalcLength::from(zero()).is_zero());
}

#[test]
fn calc_in_sizing_properties() {
    // several terms: kept as a sum, since a percentage waits for the
    // containing block
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("width: calc(100% - 40px); height: calc(50% + 1em); max-width: calc(10rem + 2vw); min-height: calc(5vh - 2px)"),
    );
    assert_eq!(s.width, None);
    assert_eq!(
        s.used_width(),
        Some(CalcLength {
            percent: 100.0,
            px: -40.0,
            ..CalcLength::ZERO
        })
    );
    assert_eq!(
        s.used_height(),
        Some(CalcLength {
            percent: 50.0,
            em: 1.0,
            ..CalcLength::ZERO
        })
    );
    assert_eq!(
        s.used_max_width(),
        Some(CalcLength {
            rem: 10.0,
            vw: 2.0,
            ..CalcLength::ZERO
        })
    );
    assert_eq!(
        s.used_min_height(),
        Some(CalcLength {
            vh: 5.0,
            px: -2.0,
            ..CalcLength::ZERO
        })
    );
    // one term: it is that length
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("width: calc(2px * 3); height: calc(50% / 2)"),
    );
    assert_eq!(s.width, Some(Length(6.0, LengthUnit::Px)));
    assert_eq!(s.height, Some(Length(25.0, LengthUnit::Percent)));
    assert_eq!(s.calc.width, None);
    // margins, paddings and offsets, per side
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("margin: 0 calc(1em + 4px); padding-left: calc(2rem + 1px); top: calc(50% - 10px)"),
    );
    let frame = CalcLength {
        em: 1.0,
        px: 4.0,
        ..CalcLength::ZERO
    };
    assert_eq!(
        s.used_margin(),
        Sides {
            top: Some(CalcLength::from(zero())),
            right: Some(frame),
            bottom: Some(CalcLength::from(zero())),
            left: Some(frame),
        }
    );
    // the plain side of a calc() margin is a length, not `auto`
    assert_eq!(s.margin.right, Some(zero()));
    assert_eq!(s.padding.left, zero());
    assert_eq!(
        s.used_padding().left,
        CalcLength {
            rem: 2.0,
            px: 1.0,
            ..CalcLength::ZERO
        }
    );
    assert_eq!(
        s.used_offsets().top,
        Some(CalcLength {
            percent: 50.0,
            px: -10.0,
            ..CalcLength::ZERO
        })
    );
    // a later plain value replaces a calc(), and the other way round
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("margin-left: calc(1em + 4px); margin-left: 10px; width: 10px; width: calc(1px + 2%)"),
    );
    assert_eq!(
        s.used_margin().left,
        Some(CalcLength::from(Length(10.0, LengthUnit::Px)))
    );
    assert_eq!(s.calc.margin.left, None);
    assert_eq!(
        s.used_width(),
        Some(CalcLength {
            px: 1.0,
            percent: 2.0,
            ..CalcLength::ZERO
        })
    );
    // auto margins still center a calc() width
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("width: calc(50% - 20px); margin: 0 auto"),
    );
    assert!(s.margins_auto_center());
}

#[test]
fn calc_in_other_properties_needs_a_single_term() {
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { display: flex; }",
        Some("gap: calc(4px * 2); border: calc(1px + 2px) solid red; top: calc(0.5rem * 2); margin-top: calc(1em + 2px)"),
    );
    assert_eq!(s.gap, Some(Length(8.0, LengthUnit::Px)));
    assert_eq!(s.border_width, Sides::uniform(3.0));
    assert_eq!(s.offsets.top, Some(Length(1.0, LengthUnit::Rem)));
    // the margin keeps its sum: there is a containing block for it in layout
    assert_eq!(
        s.used_margin().top,
        Some(CalcLength {
            em: 1.0,
            px: 2.0,
            ..CalcLength::ZERO
        })
    );
    // a sum of terms is not accepted where nothing can resolve the percentage
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { display: flex; gap: 4px; border-radius: 6px; line-height: 1.5; }",
        Some("gap: calc(1em + 2px); border-radius: calc(50% - 5px); line-height: calc(1em + 2px)"),
    );
    assert_eq!(s.gap, Some(Length(4.0, LengthUnit::Px)));
    assert_eq!(s.border_radius, Some(Length(6.0, LengthUnit::Px)));
    assert_eq!(s.line_height, LineHeight::Number(1.5));
    // one term is
    let s = cascade_for("div", None, &[], "", Some("line-height: calc(1px + 1px)"));
    assert_eq!(
        s.line_height,
        LineHeight::Length(Length(2.0, LengthUnit::Px))
    );
    // font-size resolves a calc() at once: a percentage is of the parent's font
    assert_eq!(
        cascade_child("font-size: 20px", "span", "font-size: calc(1em + 4px)").font_size,
        24.0
    );
    let s = cascade_child("font-size: 20px", "span", "font-size: calc(120% - 8px)");
    assert!((s.font_size - 16.0).abs() < 1e-4);
}

// ------------------------------------------- CSS-wide keywords, currentColor

#[test]
fn inherit_takes_the_parents_value() {
    // properties that are not inherited by default
    let s = cascade_child("margin-top: 7px", "p", "margin-top: inherit");
    assert_eq!(s.margin.top, Some(Length(7.0, LengthUnit::Px))); // not the UA sheet's 1em
    let s = cascade_child("display: flex", "span", "display: inherit");
    assert_eq!(s.display, Display::Flex);
    let s = cascade_child(
        "width: 120px; opacity: 0.5",
        "p",
        "width: inherit; opacity: inherit",
    );
    assert_eq!(s.width, Some(Length(120.0, LengthUnit::Px)));
    assert_eq!(s.opacity, 0.5);
    let s = cascade_child("border: 3px dotted red", "p", "border: inherit");
    assert_eq!(s.border_width, Sides::uniform(3.0));
    assert_eq!(s.border_style, Sides::uniform(BorderStyle::Dotted));
    assert_eq!(s.border_color, Color::rgb(255, 0, 0));
    let s = cascade_child(
        "box-sizing: border-box; overflow: hidden; z-index: 4",
        "p",
        "box-sizing: inherit; overflow: inherit; z-index: inherit",
    );
    assert_eq!(s.box_sizing, BoxSizing::BorderBox);
    assert_eq!(s.overflow_x, Overflow::Hidden);
    assert_eq!(s.z_index, ZIndex::Integer(4));
    // ... and those that are, explicitly
    let s = cascade_child("color: red", "p", "color: inherit");
    assert_eq!(s.color, Color::rgb(255, 0, 0));
    // a calc() value is inherited as such
    let s = cascade_child("width: calc(50% - 10px)", "p", "width: inherit");
    assert_eq!(
        s.used_width(),
        Some(CalcLength {
            percent: 50.0,
            px: -10.0,
            ..CalcLength::ZERO
        })
    );
}

#[test]
fn initial_resets_and_unset_follows_inheritance() {
    let css = "div { color: red; margin-top: 5px; visibility: hidden; line-height: 2; }";
    let s = cascade_for(
        "div",
        None,
        &[],
        css,
        Some("color: initial; margin-top: initial; visibility: initial"),
    );
    assert_eq!(s.color, Color::BLACK);
    assert_eq!(s.margin.top, Some(zero()));
    assert_eq!(s.visibility, Visibility::Visible);
    // on the root, `inherit` has nothing to take: the initial value
    let s = cascade_for(
        "div",
        None,
        &[],
        css,
        Some("color: inherit; line-height: inherit"),
    );
    assert_eq!(s.color, Color::BLACK);
    assert_eq!(s.line_height, LineHeight::Normal);
    // a shorthand resets every part it stands for
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { border: 2px solid red; font-size: 20px; }",
        Some("border: initial; font: initial"),
    );
    assert!(!s.border_visible());
    assert_eq!(s.font_size, 16.0);
    assert_eq!(s.line_height, LineHeight::Normal);
    // `unset` inherits what inherits ...
    let s = cascade_child(
        "color: red; visibility: hidden",
        "p",
        "color: unset; visibility: unset",
    );
    assert_eq!(s.color, Color::rgb(255, 0, 0));
    assert_eq!(s.visibility, Visibility::Hidden);
    // ... and resets the rest, whatever came before it in the cascade
    let s = cascade_child("margin-top: 9px", "p", "margin-top: unset; width: unset");
    assert_eq!(s.margin.top, Some(zero()));
    assert_eq!(s.width, None);
}

#[test]
fn current_color_is_the_elements_own_color() {
    // `color: currentColor` is the inherited colour
    assert_eq!(
        cascade_child("color: red", "p", "color: currentColor").color,
        Color::rgb(255, 0, 0)
    );
    // whichever order the two are declared in
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some(
            "border: 2px solid currentColor; background-color: currentColor; color: rgb(0, 128, 0)",
        ),
    );
    assert_eq!(s.border_color, Color::rgb(0, 128, 0));
    assert_eq!(s.background_color, Color::rgb(0, 128, 0));
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { color: blue; border-color: currentcolor; }",
        None,
    );
    assert_eq!(s.border_color, Color::rgb(0, 0, 255));
    // a border colour nobody declared is currentColor, its initial value
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { color: rgb(0, 128, 0); border: 1px solid; }",
        None,
    );
    assert_eq!(s.border_color, Color::rgb(0, 128, 0));
    // ... and so is a gradient stop that says so, even below a later `color`
    let s = cascade_for(
        "div",
        None,
        &[],
        "div { background-image: linear-gradient(currentColor, blue); color: red; }",
        None,
    );
    assert_eq!(
        s.background_gradient.unwrap().stops[0].color,
        Color::rgb(255, 0, 0)
    );
}

// ------------------------------------------------------------- new longhands

#[test]
fn box_model_longhands_compute() {
    let d = ComputedStyle::default();
    assert_eq!(d.box_sizing, BoxSizing::ContentBox);
    assert_eq!(d.visibility, Visibility::Visible);
    assert_eq!(
        (d.overflow_x, d.overflow_y),
        (Overflow::Visible, Overflow::Visible)
    );
    assert_eq!(d.z_index, ZIndex::Auto);
    assert_eq!(d.vertical_align, VerticalAlign::Baseline);
    assert!(!d.line_through);
    assert_eq!(d.text_overflow, TextOverflow::Clip);
    assert_eq!((d.min_height, d.max_height), (None, None));

    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("box-sizing: border-box; min-height: 10px; max-height: 50%; z-index: -3; text-overflow: ellipsis; vertical-align: sub"),
    );
    assert_eq!(s.box_sizing, BoxSizing::BorderBox);
    assert_eq!(s.min_height, Some(Length(10.0, LengthUnit::Px)));
    assert_eq!(s.max_height, Some(Length(50.0, LengthUnit::Percent)));
    assert_eq!(s.z_index, ZIndex::Integer(-3));
    assert_eq!(s.text_overflow, TextOverflow::Ellipsis);
    assert_eq!(s.vertical_align, VerticalAlign::Sub);
    // `max-height: none` is no limit
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("max-height: 50%; max-height: none"),
    );
    assert_eq!(s.max_height, None);
    // vertical-align: a length, or a percentage left for the line height
    let align = |v: &str| cascade_for("img", None, &[], "", Some(v)).vertical_align;
    assert_eq!(
        align("vertical-align: 3px"),
        VerticalAlign::Length(Length(3.0, LengthUnit::Px))
    );
    assert_eq!(
        align("vertical-align: 50%"),
        VerticalAlign::Length(Length(50.0, LengthUnit::Percent))
    );
    assert_eq!(align("vertical-align: middle"), VerticalAlign::Middle);
    assert_eq!(align("vertical-align: top"), VerticalAlign::Top);
    assert_eq!(align("vertical-align: bottom"), VerticalAlign::Bottom);
    assert_eq!(align("vertical-align: super"), VerticalAlign::Super);
    assert_eq!(align("vertical-align: baseline"), VerticalAlign::Baseline);
    // it is not inherited
    assert_eq!(
        cascade_child("vertical-align: super", "span", "").vertical_align,
        VerticalAlign::Baseline
    );
    // a z-index is an integer
    assert_eq!(
        cascade_for("div", None, &[], "", Some("z-index: 2.6")).z_index,
        ZIndex::Integer(3)
    );
    assert_eq!(
        cascade_for("div", None, &[], "", Some("z-index: 10; z-index: auto")).z_index,
        ZIndex::Auto
    );
    assert_eq!(
        cascade_for("div", None, &[], "", Some("z-index: 10; z-index: 5")).z_index,
        ZIndex::Integer(5)
    );
}

#[test]
fn overflow_axes_and_visibility_compute() {
    let s = cascade_for("div", None, &[], "", Some("overflow: hidden"));
    assert_eq!(
        (s.overflow_x, s.overflow_y),
        (Overflow::Hidden, Overflow::Hidden)
    );
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("overflow: clip; overflow-y: scroll"),
    );
    assert_eq!(
        (s.overflow_x, s.overflow_y),
        (Overflow::Clip, Overflow::Scroll)
    );
    let s = cascade_for("div", None, &[], "", Some("overflow: auto"));
    assert_eq!(
        (s.overflow_x, s.overflow_y),
        (Overflow::Auto, Overflow::Auto)
    );
    // one clipped axis makes a `visible` one `auto`: it cannot stay open
    let s = cascade_for("div", None, &[], "", Some("overflow-x: hidden"));
    assert_eq!(
        (s.overflow_x, s.overflow_y),
        (Overflow::Hidden, Overflow::Auto)
    );
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("overflow-y: auto; overflow-x: visible"),
    );
    assert_eq!(
        (s.overflow_x, s.overflow_y),
        (Overflow::Auto, Overflow::Auto)
    );
    // `clip` cuts its own axis off only: the other may stay visible
    let s = cascade_for("div", None, &[], "", Some("overflow-x: clip"));
    assert_eq!(
        (s.overflow_x, s.overflow_y),
        (Overflow::Clip, Overflow::Visible)
    );
    // visibility is inherited, and a child may show itself again
    assert_eq!(
        cascade_child("visibility: hidden", "span", "").visibility,
        Visibility::Hidden
    );
    assert_eq!(
        cascade_child("visibility: hidden", "span", "visibility: visible").visibility,
        Visibility::Visible
    );
    assert_eq!(
        cascade_for("tr", None, &[], "", Some("visibility: collapse")).visibility,
        Visibility::Collapse
    );
}

#[test]
fn text_decoration_lines_compute() {
    let lines = |v: &str| {
        let s = cascade_for("p", None, &[], "", Some(v));
        (s.underline, s.line_through)
    };
    assert_eq!(lines("text-decoration: line-through"), (false, true));
    assert_eq!(
        lines("text-decoration: underline line-through"),
        (true, true)
    );
    assert_eq!(
        lines("text-decoration: underline dotted red"),
        (true, false)
    );
    // `none` clears both
    assert_eq!(
        lines("text-decoration: underline line-through; text-decoration: none"),
        (false, false)
    );
    assert_eq!(lines("text-decoration-line: line-through"), (false, true));
    // the longhand resets the line it does not name
    assert_eq!(
        lines("text-decoration: underline line-through; text-decoration-line: underline"),
        (true, false)
    );
    // the UA sheet: links are underlined, <s> struck through
    assert_eq!(
        (
            cascade_for("a", None, &[], "", None).underline,
            cascade_for("a", None, &[], "", None).line_through
        ),
        (true, false)
    );
    for tag in ["s", "strike", "del"] {
        let s = cascade_for(tag, None, &[], "", None);
        assert!(s.line_through && !s.underline, "<{tag}>");
    }
    assert!(cascade_for("ins", None, &[], "", None).underline);
    // and an author rule turns the link's underline off
    assert_eq!(
        (
            cascade_for("a", None, &[], "a { text-decoration: none; }", None).underline,
            cascade_for("a", None, &[], "a { text-decoration: none; }", None).line_through
        ),
        (false, false)
    );
}

#[test]
fn white_space_variants_compute() {
    let ws = |v: &str| cascade_for("p", None, &[], "", Some(v)).white_space;
    assert_eq!(ws("white-space: normal"), WhiteSpace::Normal);
    assert_eq!(ws("white-space: pre"), WhiteSpace::Pre);
    assert_eq!(ws("white-space: nowrap"), WhiteSpace::NoWrap);
    assert_eq!(ws("white-space: pre-wrap"), WhiteSpace::PreWrap);
    assert_eq!(ws("white-space: pre-line"), WhiteSpace::PreLine);
    assert_eq!(ws("white-space: banana"), WhiteSpace::Normal);
    // inherited
    assert_eq!(
        cascade_child("white-space: nowrap", "span", "").white_space,
        WhiteSpace::NoWrap
    );
    // what each one means to layout
    assert!(WhiteSpace::Normal.wraps());
    assert!(!WhiteSpace::NoWrap.wraps() && !WhiteSpace::NoWrap.preserves_newlines());
    assert!(!WhiteSpace::Pre.wraps() && WhiteSpace::Pre.preserves_spaces());
    assert!(
        WhiteSpace::PreWrap.wraps()
            && WhiteSpace::PreWrap.preserves_spaces()
            && WhiteSpace::PreWrap.preserves_newlines()
    );
    assert!(
        WhiteSpace::PreLine.wraps()
            && !WhiteSpace::PreLine.preserves_spaces()
            && WhiteSpace::PreLine.preserves_newlines()
    );
    // <pre> keeps its newlines from the UA sheet
    assert_eq!(
        cascade_for("pre", None, &[], "", None).white_space,
        WhiteSpace::Pre
    );
}

#[test]
fn ua_sheet_sup_sub_mark_and_th() {
    let sup = cascade_for("sup", None, &[], "", None);
    assert_eq!(sup.vertical_align, VerticalAlign::Super);
    assert!((sup.font_size - 12.8).abs() < 1e-4); // `smaller` than 16px
    assert_eq!(
        cascade_for("sub", None, &[], "", None).vertical_align,
        VerticalAlign::Sub
    );
    let mark = cascade_for("mark", None, &[], "", None);
    assert_eq!(mark.background_color, Color::rgb(255, 255, 0));
    assert_eq!(mark.color, Color::BLACK);
    let th = cascade_for("th", None, &[], "", None);
    assert_eq!(th.text_align, TextAlign::Center);
    assert_eq!(th.font_weight, 700);
    assert_eq!(
        cascade_for("td", None, &[], "", None).text_align,
        TextAlign::Left
    );
    // form controls are inline-blocks, as in browsers (buttons with a look
    // of their own)
    for tag in ["input", "button", "select", "textarea"] {
        assert_eq!(
            cascade_for(tag, None, &[], "", None).display,
            Display::InlineBlock,
            "{tag}"
        );
    }
    let button = cascade_for("button", None, &[], "", None);
    assert_eq!(button.border_width.top, 1.0);
    assert_ne!(button.background_color.a, 0);
    assert_eq!(button.color, Color::BLACK);
    assert_eq!(
        cascade_for("span", None, &[], "", Some("display: inline-block")).display,
        Display::InlineBlock
    );
}

// -------------------------------------------------------------- gradients

#[test]
fn linear_gradients_parse() {
    let gradient = |v: &str| cascade_for("div", None, &[], "", Some(v)).background_gradient;
    let g = gradient("background-image: linear-gradient(red, blue)").unwrap();
    assert_eq!(g.direction, GradientDirection::Angle(180.0)); // `to bottom`
    assert_eq!(g.stops.len(), 2);
    assert_eq!(
        g.stops[0],
        GradientStop {
            color: Color::rgb(255, 0, 0),
            position: None,
        }
    );
    assert_eq!(g.stops[1].color, Color::rgb(0, 0, 255));
    // the direction: a side, a corner, or an angle
    let direction = |v: &str| gradient(v).unwrap().direction;
    assert_eq!(
        direction("background-image: linear-gradient(to right, red, blue)"),
        GradientDirection::Angle(90.0)
    );
    assert_eq!(
        direction("background-image: linear-gradient(to top left, red, blue)"),
        GradientDirection::Corner { x: -1, y: 1 }
    );
    assert_eq!(
        direction("background-image: linear-gradient(45deg, red, blue)"),
        GradientDirection::Angle(45.0)
    );
    // stops with positions; two positions make two stops
    let g =
        gradient("background-image: linear-gradient(red 10%, rgb(0, 128, 0) 50px, blue 20% 30%)")
            .unwrap();
    assert_eq!(g.stops.len(), 4);
    assert_eq!(g.stops[0].position, Some(Length(10.0, LengthUnit::Percent)));
    assert_eq!(g.stops[1].position, Some(Length(50.0, LengthUnit::Px)));
    assert_eq!(g.stops[2].position, Some(Length(20.0, LengthUnit::Percent)));
    assert_eq!(g.stops[3].position, Some(Length(30.0, LengthUnit::Percent)));
    assert_eq!(g.stops[2].color, Color::rgb(0, 0, 255));
    // a corner follows the box: the diagonal of a square, flatter in a wide one
    let corner = GradientDirection::Corner { x: 1, y: 1 };
    assert!((corner.degrees(100.0, 100.0) - 45.0).abs() < 1e-3);
    assert!(corner.degrees(200.0, 100.0) > 45.0);
    // what is not a gradient
    assert!(gradient("background-image: linear-gradient(red)").is_none());
    assert!(gradient("background-image: linear-gradient(red, banana)").is_none());
    assert!(gradient("background-image: radial-gradient(red, blue)").is_none());
    assert!(gradient("background-image: url(a.png)").is_none());
}

#[test]
fn background_shorthand_combines_colour_and_gradient() {
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("background: linear-gradient(to right, red, blue)"),
    );
    assert_eq!(
        s.background_gradient.unwrap().direction,
        GradientDirection::Angle(90.0)
    );
    assert_eq!(s.background_color, Color::TRANSPARENT); // reset, as the shorthand does
                                                        // colour and gradient, either order, among parts this engine skips
    let css = "background: rgb(0, 128, 0) linear-gradient(red, blue) no-repeat";
    let s = cascade_for("div", None, &[], "", Some(css));
    assert_eq!(s.background_color, Color::rgb(0, 128, 0));
    assert!(s.background_gradient.is_some());
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("background: linear-gradient(red, blue) rgb(0, 128, 0)"),
    );
    assert_eq!(s.background_color, Color::rgb(0, 128, 0));
    assert!(s.background_gradient.is_some());
    // the parts a `background` leaves out are reset
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("background-color: red; background: linear-gradient(red, blue)"),
    );
    assert_eq!(s.background_color, Color::TRANSPARENT);
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("background: linear-gradient(red, blue); background: red"),
    );
    assert!(s.background_gradient.is_none());
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("background: red; background: none"),
    );
    assert_eq!(s.background_color, Color::TRANSPARENT);
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("background-image: linear-gradient(red, blue); background-image: none"),
    );
    assert!(s.background_gradient.is_none());
    // an image and a colour
    let s = cascade_for("div", None, &[], "", Some("background: red url(a.png)"));
    assert_eq!(s.background_image.as_deref(), Some("a.png"));
    assert_eq!(s.background_color, Color::rgb(255, 0, 0));
    // a gradient may come from a variable
    let s = cascade_for(
        "div",
        None,
        &[],
        ":root { --bg: linear-gradient(red, blue); } div { background-image: var(--bg); }",
        None,
    );
    assert!(s.background_gradient.is_some());
}

// --------------------------------------------------------------- selectors

/// `html > body` with `children` in the body: (html, body, document).
fn tree(children: &[NodeRef]) -> (NodeRef, NodeRef, NodeRef) {
    let doc = Node::new(NodeKind::Document);
    let html = el("html", &[("lang", "en-US")]);
    let body = el("body", &[("class", "page")]);
    append_child(&doc, html.clone());
    append_child(&html, body.clone());
    for c in children {
        append_child(&body, c.clone());
    }
    (html, body, doc)
}

/// <ul> of four items — the second holds a link, the third has a class — as
/// (ul, items, link).
fn item_list() -> (NodeRef, Vec<NodeRef>, NodeRef) {
    let link = el("a", &[("href", "https://e.test/")]);
    let items = vec![
        el("li", &[("class", "first"), ("data-x", "abc")]),
        el("li", &[("data-x", "ABC")]),
        el("li", &[("class", "x"), ("data-x", "q en-US")]),
        Node::element("li"),
    ];
    let ul = Node::element("ul");
    append_child(&items[1], link.clone());
    for item in &items {
        append_child(&ul, item.clone());
    }
    (ul, items, link)
}

#[test]
fn structural_selectors_match_in_the_cascade() {
    let (ul, items, link) = item_list();
    let blank = Node::element("p");
    append_text(&blank, "   ");
    let (html, body, _) = tree(&[ul, Node::element("div"), blank.clone()]);
    let red = Color::rgb(255, 0, 0);
    let matches = |node: &NodeRef, css: &str| color_with(node, css) == red;

    // where an element sits among its siblings
    assert!(matches(&items[0], "li:first-child { color: red; }"));
    assert!(!matches(&items[1], "li:first-child { color: red; }"));
    assert!(matches(&items[3], "li:last-child { color: red; }"));
    assert!(!matches(&items[2], "li:last-child { color: red; }"));
    assert!(!matches(&items[0], "li:only-child { color: red; }"));
    assert!(matches(&items[1], "li:nth-child(2) { color: red; }"));
    assert!(!matches(&items[2], "li:nth-child(2) { color: red; }"));
    for (i, item) in items.iter().enumerate() {
        assert_eq!(
            matches(item, "li:nth-child(odd) { color: red; }"),
            i % 2 == 0,
            "{i}"
        );
        assert_eq!(
            matches(item, "li:nth-child(2n + 2) { color: red; }"),
            i % 2 == 1,
            "{i}"
        );
        assert_eq!(
            matches(item, "li:nth-child(-n + 3) { color: red; }"),
            i < 3,
            "{i}"
        );
        assert_eq!(
            matches(item, "li:nth-child(n + 3) { color: red; }"),
            i >= 2,
            "{i}"
        );
    }
    assert!(matches(&items[2], "li:nth-last-child(2) { color: red; }"));
    assert!(!matches(&items[3], "li:nth-last-child(2) { color: red; }"));
    assert!(matches(&items[3], "li:nth-last-child(1) { color: red; }"));
    // of-type counts same-tag siblings only: the <a> inside the second item
    // is a first child, but no `li`
    assert!(matches(&items[1], "li:nth-of-type(2) { color: red; }"));
    assert!(!matches(&link, "li:nth-of-type(2) { color: red; }"));
    assert!(matches(&items[0], "li:first-of-type { color: red; }"));
    assert!(matches(&items[3], "li:last-of-type { color: red; }"));
    assert!(!matches(&items[0], "li:only-of-type { color: red; }"));
    assert!(matches(&link, "a:first-of-type { color: red; }"));
    assert!(matches(&link, "a:nth-child(1) { color: red; }"));
    assert!(matches(&link, "a:only-child { color: red; }"));
    assert!(matches(&link, "a:only-of-type { color: red; }"));
    // :root, and :empty (whitespace does not count)
    assert!(matches(&html, ":root { color: red; }"));
    assert!(!matches(&body, ":root { color: red; }"));
    assert!(matches(&body, "html:root > body { color: red; }"));
    assert!(matches(&items[3], "li:empty { color: red; }"));
    assert!(!matches(&items[1], "li:empty { color: red; }"));
    assert!(matches(&blank, "p:empty { color: red; }"));
    // :not, with a list and with a structural selector inside
    assert!(matches(&items[0], "li:not(.x) { color: red; }"));
    assert!(!matches(&items[2], "li:not(.x) { color: red; }"));
    assert!(matches(&items[1], "li:not(:first-child) { color: red; }"));
    assert!(!matches(&items[0], "li:not(:first-child) { color: red; }"));
    assert!(matches(&link, "a:not(li, p) { color: red; }"));
    assert!(matches(&body, "body:not(ul) { color: red; }"));
    assert!(!matches(&body, "body:not(body) { color: red; }"));
}

#[test]
fn attribute_selectors_match_in_the_cascade() {
    let (ul, items, link) = item_list();
    let (html, _, _doc) = tree(&[ul]);
    let red = Color::rgb(255, 0, 0);
    let matches = |node: &NodeRef, css: &str| color_with(node, css) == red;

    assert!(matches(&items[0], "[data-x] { color: red; }"));
    assert!(!matches(&items[3], "[data-x] { color: red; }"));
    assert!(matches(&items[0], "[data-x=abc] { color: red; }"));
    // values keep their case, unless the ` i` flag says otherwise
    assert!(!matches(&items[1], "[data-x=abc] { color: red; }"));
    assert!(matches(&items[1], "[data-x='ABC'] { color: red; }"));
    assert!(matches(&items[1], "[data-x=abc i] { color: red; }"));
    assert!(!matches(&items[1], "[data-x=abc s] { color: red; }"));
    assert!(matches(&items[0], "[data-x^=a] { color: red; }"));
    assert!(!matches(&items[1], "[data-x^=a] { color: red; }"));
    assert!(matches(&items[0], "[data-x$=bc] { color: red; }"));
    assert!(matches(&items[1], "[data-x*=B] { color: red; }"));
    assert!(!matches(&items[0], "[data-x*=B] { color: red; }"));
    assert!(matches(&items[2], "[data-x~=q] { color: red; }"));
    assert!(!matches(&items[2], "[data-x~=Q] { color: red; }"));
    // `|=` needs the value to start with `en-`; a word later in it is not enough
    assert!(!matches(&items[2], "[data-x|=en] { color: red; }"));
    assert!(!matches(&items[2], "[data-x|=q] { color: red; }"));
    assert!(matches(&html, "[lang|=en] { color: red; }"));
    assert!(matches(&html, "[lang|=en-US] { color: red; }"));
    assert!(!matches(&html, "[lang|=e] { color: red; }"));
    assert!(matches(&link, "a[href^='https://'] { color: red; }"));
    assert!(matches(&link, "ul [href$='/'] { color: red; }"));
    // attribute names ignore case
    assert!(matches(&html, "[LANG=en-US] { color: red; }"));
    // a selector list splits on its own commas, not on those inside brackets
    assert!(matches(
        &items[3],
        "[data-x=a,b], li:last-child { color: red; }"
    ));
}

#[test]
fn sibling_combinators_match_in_the_cascade() {
    let (ul, items, link) = item_list();
    // bound by name: a `_` would drop the document, and the ancestors with it
    let (_html, _body, _doc) = tree(&[ul]);
    let red = Color::rgb(255, 0, 0);
    let matches = |node: &NodeRef, css: &str| color_with(node, css) == red;

    // `+`: the element right before it
    assert!(!matches(&items[0], "li + li { color: red; }"));
    assert!(matches(&items[1], "li + li { color: red; }"));
    assert!(matches(&items[3], "li + li { color: red; }"));
    assert!(matches(&items[1], ".first + li { color: red; }"));
    assert!(!matches(&items[2], ".first + li { color: red; }"));
    // `~`: any element before it under the same parent
    assert!(matches(&items[2], ".first ~ li { color: red; }"));
    assert!(!matches(&items[0], ".first ~ li { color: red; }"));
    assert!(matches(&items[3], "li:nth-child(2) ~ li { color: red; }"));
    assert!(!matches(&items[1], "li:nth-child(2) ~ li { color: red; }"));
    // the link has no previous sibling, whatever its parent has
    assert!(!matches(&link, "li + a { color: red; }"));
    // ... and a descendant of a sibling, as `li + li a` reads
    assert!(matches(&link, "li:first-child + li a { color: red; }"));
    assert!(!matches(&link, "li:nth-child(3) + li a { color: red; }"));
    assert!(matches(&link, ".first ~ li a { color: red; }"));
}

#[test]
fn descendant_matching_backtracks() {
    // `.a > .b p`: the nearest .b is not under .a; the one above it is
    let p = Node::element("p");
    let inner = el("div", &[("class", "b")]);
    let section = Node::element("section");
    let outer = el("div", &[("class", "b")]);
    let a = el("div", &[("class", "a")]);
    append_child(&inner, p.clone());
    append_child(&section, inner);
    append_child(&outer, section);
    append_child(&a, outer);
    let red = Color::rgb(255, 0, 0);
    assert_eq!(color_with(&p, ".a > .b p { color: red; }"), red);
    assert_eq!(
        color_with(&p, ".a > section p { color: red; }"),
        Color::BLACK
    );
}

#[test]
fn selector_api_parses_and_reports() {
    let sel =
        parse_selector("li + li.item ~ a[href^='https://']:not(.x, #y):nth-child(2n + 1)").unwrap();
    assert_eq!(sel.compounds.len(), 3);
    assert_eq!(
        sel.combinators,
        [Combinator::NextSibling, Combinator::LaterSibling]
    );
    assert_eq!(
        sel.compounds[2].attributes,
        [AttrSelector {
            name: "href".to_string(),
            op: Some(AttrOp::Prefix),
            value: "https://".to_string(),
            case_insensitive: false,
        }]
    );
    assert_eq!(
        sel.compounds[2].pseudo_classes,
        [
            PseudoClass::Not(vec![
                parse_selector(".x").unwrap(),
                parse_selector("#y").unwrap()
            ]),
            PseudoClass::NthChild(2, 1)
        ]
    );
    // an attribute selector and a pseudo-class count like a class, `:not` as
    // its most specific argument
    assert_eq!(
        sel.specificity(),
        Specificity {
            ids: 1,
            classes: 3,
            elements: 3
        }
    );
    assert!(!sel.has_pseudo);
    // what this engine cannot evaluate never matches, and says so
    assert!(parse_selector("a:hover").unwrap().has_pseudo);
    // a selector list is split by the stylesheet, not by `parse_selector`
    assert!(parse_selector("a:focus, b").is_none());
    let list = Stylesheet::parse("a:focus, b { color: red; }");
    assert_eq!(list.rules[0].selectors.len(), 2);
    assert!(list.rules[0].selectors[0].has_pseudo);
    assert!(!list.rules[0].selectors[1].has_pseudo);
    assert!(parse_selector("a::before").unwrap().has_pseudo);
    assert!(parse_selector("a::first-line(2)").unwrap().has_pseudo);
    // what cannot be parsed is no selector
    for bad in [
        "",
        "  ",
        "> a",
        "a >",
        "a >> b",
        "a +",
        ".",
        "#",
        "[",
        "[a=",
        ":nth-child(2n+)",
        ":not(",
        "a:hover(x",
    ] {
        assert!(parse_selector(bad).is_none(), "{bad:?}");
    }
    // what needs the element's siblings
    assert!(!parse_selector("li").unwrap().needs_siblings());
    assert!(!parse_selector("ul li").unwrap().needs_siblings());
    assert!(!parse_selector(":root").unwrap().needs_siblings());
    assert!(!parse_selector("a:empty").unwrap().needs_siblings());
    assert!(parse_selector("li + li").unwrap().needs_siblings());
    assert!(parse_selector("li ~ a").unwrap().needs_siblings());
    assert!(parse_selector("li:nth-of-type(2)")
        .unwrap()
        .needs_siblings());
    assert!(parse_selector("li:not(:first-child)")
        .unwrap()
        .needs_siblings());
}

#[test]
fn the_array_based_matches_still_works() {
    // the chain and the arrays of `matching_descendant_and_child`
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
    // `:root` needs the chain alone
    let root = parse_selector(":root").unwrap();
    assert!(root.matches("html", None, &[], &[], &[], &[]));
    assert!(!root.matches("p", None, &[], &tags, &ids, &classes));
    // it has no attributes and no siblings to offer
    assert!(!parse_selector("li + li")
        .unwrap()
        .matches("li", None, &[], &[], &[], &[]));
    assert!(!parse_selector("li:first-child")
        .unwrap()
        .matches("li", None, &[], &[], &[], &[]));
    assert!(!parse_selector("[href]")
        .unwrap()
        .matches("a", None, &[], &[], &[], &[]));
    // the rest of the selector engine is reachable
    let s = parse_selector("p:not(.missing)").unwrap();
    assert!(s.matches("p", Some("t"), &classes[3], &tags, &ids, &classes));
}

#[test]
fn matches_node_reads_the_tree() {
    let (ul, items, link) = item_list();
    let in_body = [ul.clone()];
    let (html, body, _) = tree(&in_body);
    let yes = |node: &NodeRef, text: &str| parse_selector(text).unwrap().matches_node(node);
    assert!(yes(&items[0], "li:first-child"));
    assert!(!yes(&items[1], "li:first-child"));
    assert!(yes(&items[2], "li + li"));
    assert!(!yes(&items[0], "li + li"));
    assert!(yes(&items[1], "ul > li[data-x*=B]"));
    assert!(yes(&link, "body :nth-child(2) a[href]"));
    assert!(yes(&link, "html[lang^=en] .page li:nth-child(2) > a"));
    assert!(!yes(&body, "body :nth-child(2)"));
    assert!(yes(&html, ":root"));
    // where an element sits, as the pseudo-classes see it
    let chain = [html.clone(), body.clone(), ul.clone()];
    let target = SelectorTarget::new(&items[2], &chain);
    assert_eq!(
        target.position(),
        ElementPosition {
            index: 3,
            index_of_type: 3,
            later: 1,
            later_of_type: 1,
        }
    );
}

// --------------------------------------------------------------- fuzz

/// Fixed-seed xorshift32, so every run explores the same strings.
struct XorShift(u32);

impl XorShift {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.next() as usize % items.len()]
    }

    /// A short CSS-ish string: punctuation, keywords and raw characters in
    /// random order, multibyte and non-characters included.
    fn cssish(&mut self) -> String {
        const TOKENS: &[&str] = &[
            "{",
            "}",
            ":",
            ";",
            "(",
            ")",
            "[",
            "]",
            "@media",
            "@",
            "media",
            " and ",
            "not ",
            "only ",
            ",",
            "/",
            "!",
            "!important",
            "important",
            "print",
            "screen",
            "all",
            "(min-width:",
            "(max-width:",
            "(orientation:",
            "url(",
            "rgb(",
            "rgba(",
            "hsl(",
            "hsla(",
            "calc(",
            "#f00",
            "#ff000080",
            "px",
            "em",
            "rem",
            "ex",
            "Q",
            "%",
            "vw",
            "/*",
            "*/",
            ">",
            "<",
            "=",
            "+",
            "-",
            "*",
            ".",
            "\"",
            "'",
            "\\",
            "0",
            "14",
            "1e5",
            "div",
            "p",
            ".x",
            "#y",
            ":hover",
            "border",
            "font",
            "color",
            "margin",
            "padding",
            "solid",
            "dashed",
            "hidden",
            "none",
            "auto",
            "inherit",
            "red",
            "aliceblue",
            "--x",
            "var(",
            "~",
            "[a=b]",
            ":not(",
            "linear-gradient(",
            "inherit",
            "initial",
        ];
        const CHARS: &[char] = &[
            '{', '}', ':', ';', '(', ')', '@', '#', '%', '/', ',', '!', '-', '+', '.', '>', ' ',
            '\t', '\n', '\r', 'a', 'z', 'A', '0', '9', '\u{a0}', '\u{2028}', '\u{4e2d}', 'é',
            '\u{fffd}',
        ];
        let mut s = String::new();
        for _ in 0..self.next() % 10 {
            s.push_str(self.pick(TOKENS));
        }
        for _ in 0..self.next() % 6 {
            if self.next().is_multiple_of(3) {
                // any scalar value at all, to hit char boundaries
                if let Some(c) = char::from_u32(self.next() % 0x11_0000) {
                    s.push(c);
                }
            } else {
                s.push(*self.pick(CHARS));
            }
        }
        s
    }
}

/// Bounded fuzz smoke test: the pure parsers must not panic on garbage.
#[test]
fn fuzz_parsers_do_not_panic() {
    let mut rng = XorShift(0x9E37_79B9);
    for _ in 0..20_000 {
        let s = rng.cssish();
        Stylesheet::parse(&s);
        parse_declarations(&s);
        parse_value(&s);
        parse_color(&s);
        parse_selector(&s);
        // the same garbage in the positions real syntax puts it: inside a media
        // prelude (before and after the `media` keyword) and in a rule body
        let wrapped =
            format!("@{s}media {s} {{ p:hover {{ {s}: {s} ! {s}; border: {s}; font: {s} }} }}");
        Stylesheet::parse(&wrapped);
        parse_declarations(&wrapped);
    }
}

/// The same garbage where a page puts it: in a rule and in a `style`
/// attribute, then cascaded. `var()`, `calc()` and the selectors must not
/// panic there either.
#[test]
fn fuzz_cascade_does_not_panic() {
    let mut rng = XorShift(0x1234_5678);
    for _ in 0..2000 {
        let s = rng.cssish();
        let el = Node::element("div");
        set_style(&el, &s);
        let author = Stylesheet::parse(&format!("div {{ {s} }} :root {{ {s} }}"));
        compute_styles(&el, ua_stylesheet(), &[&author], None, 800.0);
    }
}

#[test]
fn grid_properties_parse() {
    use crate::{GridAutoFlow, GridLine, TemplatePart, Track, TrackSize};
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some(
            "display: grid; grid-template-columns: 100px 1fr repeat(2, minmax(4em, 2fr)); gap: 8px",
        ),
    );
    assert_eq!(s.display, Display::Grid);
    assert_eq!(s.gap, Some(Length(8.0, LengthUnit::Px)));
    let columns = &s.grid_template_columns;
    assert_eq!(columns.len(), 4, "{columns:?}");
    // a plain length is both the least and the most; `1fr` is `minmax(auto, 1fr)`
    assert_eq!(
        columns[0],
        TemplatePart {
            track: Track {
                min: TrackSize::Length(Length(100.0, LengthUnit::Px)),
                max: TrackSize::Length(Length(100.0, LengthUnit::Px)),
            },
            count: Some(1),
        }
    );
    assert_eq!(
        columns[1],
        TemplatePart {
            track: Track {
                min: TrackSize::Auto,
                max: TrackSize::Fr(1.0),
            },
            count: Some(1),
        }
    );
    assert_eq!(columns[2], columns[3], "`repeat(2, …)` is the track twice");
    assert_eq!(
        columns[2].track.min,
        TrackSize::Length(Length(4.0, LengthUnit::Em))
    );
    assert_eq!(columns[2].track.max, TrackSize::Fr(2.0));
    assert!(s.grid_template_rows.is_empty(), "none, until declared");

    // `auto-fill` repeats by the room: known only at layout
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("grid-template-columns: repeat(auto-fill, minmax(200px, 1fr))"),
    );
    assert_eq!(s.grid_template_columns.len(), 1);
    assert_eq!(s.grid_template_columns[0].count, None);
    assert_eq!(s.grid_template_columns[0].track.max, TrackSize::Fr(1.0));
    // what does not parse leaves the last good value alone: a share of the
    // room is no minimum
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("grid-template-columns: 1fr 1fr; grid-template-columns: minmax(1fr, 2fr)"),
    );
    assert_eq!(
        s.grid_template_columns.len(),
        2,
        "{:?}",
        s.grid_template_columns
    );

    // placement: a line, a span, both, from the end, and `auto`
    let place = |css: &str| {
        let s = cascade_for("div", None, &[], "", Some(css));
        s.grid_column
    };
    assert_eq!(
        place("grid-column: 2 / span 3"),
        (GridLine::Line(2), GridLine::Span(3))
    );
    assert_eq!(
        place("grid-column: 1 / -1"),
        (GridLine::Line(1), GridLine::Line(-1))
    );
    assert_eq!(
        place("grid-column: span 2"),
        (GridLine::Span(2), GridLine::Auto)
    );
    assert_eq!(place("grid-column: 3"), (GridLine::Line(3), GridLine::Auto));
    assert_eq!(place("grid-column: auto"), (GridLine::Auto, GridLine::Auto));
    assert_eq!(
        place("grid-column-end: 4"),
        (GridLine::Auto, GridLine::Line(4))
    );
    assert_eq!(
        place("grid-column: 1 / -1; grid-column: bogus"),
        (GridLine::Line(1), GridLine::Line(-1))
    );
    let s = cascade_for("div", None, &[], "", Some("grid-row: 2 / 4"));
    assert_eq!(s.grid_row, (GridLine::Line(2), GridLine::Line(4)));

    // alignment along the track, with grid's own keywords
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("justify-items: start; justify-self: end; place-self: center"),
    );
    assert_eq!(s.justify_items, AlignItems::FlexStart);
    assert_eq!(
        s.justify_self,
        Some(AlignItems::Center),
        "place-self's second keyword"
    );
    assert_eq!(s.align_self, Some(AlignItems::Center));
    let s = cascade_for("div", None, &[], "", Some("place-items: end center"));
    assert_eq!(s.align_items, AlignItems::FlexEnd);
    assert_eq!(s.justify_items, AlignItems::Center);
    // the flow, and the implicit tracks
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("grid-auto-flow: column dense; grid-auto-rows: minmax(20px, auto)"),
    );
    assert_eq!(s.grid_auto_flow, GridAutoFlow::ColumnDense);
    assert_eq!(
        s.grid_auto_rows.min,
        TrackSize::Length(Length(20.0, LengthUnit::Px))
    );
    assert_eq!(s.grid_auto_rows.max, TrackSize::Auto);
    // nothing of it is inherited
    let s = cascade_child("grid-column: 2 / 3; justify-items: center", "span", "");
    assert_eq!(s.grid_column, (GridLine::Auto, GridLine::Auto));
    assert_eq!(s.justify_items, AlignItems::Stretch);
    // and a floated or positioned `inline-grid` lays out as a grid of blocks
    let s = cascade_for(
        "span",
        None,
        &[],
        "",
        Some("display: inline-grid; float: left"),
    );
    assert_eq!(s.display, Display::Grid);
}

#[test]
fn font_faces_are_read_out_of_a_sheet() {
    let sheet = Stylesheet::parse(
        "@font-face { font-family: \"Roboto\"; src: url(fonts/r.woff2); }\n\
         p { color: red }\n\
         @FONT-FACE { font-family: Icon; src: url(data:font/woff2;base64,AAECAw==;x=y) }\n\
         @font-face { font-family: broken } /* no src: not a font */\n\
         @font-face { src: url(a.woff2) } /* no family: not a font */",
    );
    let faces: Vec<(String, String)> = sheet
        .font_faces
        .iter()
        .map(|f| (f.family.clone(), f.src.clone()))
        .collect();
    assert_eq!(
        faces,
        [
            // (the parser hands values back in lower case; the name is
            // matched against `font-family`, which is lower-cased the same way)
            ("roboto".to_string(), "fonts/r.woff2".to_string()),
            (
                "icon".to_string(),
                "data:font/woff2;base64,AAECAw==;x=y".to_string()
            ),
        ],
        "{faces:?}"
    );
    // the rules around it still apply
    assert_eq!(sheet.rules.len(), 1);
    // a `;` inside url() does not split declarations anywhere
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("background-image: url(data:image/png;base64,AAA;bBB)"),
    );
    assert_eq!(
        s.background_image,
        Some("data:image/png;base64,AAA;bBB".to_string())
    );
    // a family name a page would use: quoted or not, first of the list
    let s = cascade_for(
        "div",
        None,
        &[],
        "",
        Some("font-family: \"Roboto\", sans-serif"),
    );
    // (the parser hands values back in lower case; matching is by name, so
    // both sides of the lookup are lower-cased the same way)
    assert_eq!(s.font_family_name.as_deref(), Some("roboto"));
    let s = cascade_for("div", None, &[], "", Some("font-family: Roboto"));
    assert_eq!(s.font_family_name.as_deref(), Some("roboto"));
}
