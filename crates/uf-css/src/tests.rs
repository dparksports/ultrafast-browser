//! CSS engine tests.

use crate::*;
use uf_dom::{append_child, Node, NodeKind, NodeRef};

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
    let s = cascade_for("p", None, &[], "p { margin: 10px calc(1px + 2px); }", None);
    assert_eq!(s.margin.top, Some(Length(1.0, LengthUnit::Em))); // UA margin survives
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
    let s = cascade_for("p", None, &[], "p { color: red; font-size: 18px; }", Some("font: inherit; font: caption; font: 14px; font: bold 14px 700px serif; font: bold bold 14px serif"));
    assert_eq!(s.font_size, 18.0);
    assert_eq!(s.color, Color::rgb(255, 0, 0));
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
    let s = cascade_for("td", None, &[], "td { padding: 10px foo; }", None); // UA: 2px 8px
    assert_eq!(
        s.padding,
        Sides {
            top: Length(2.0, LengthUnit::Px),
            right: Length(8.0, LengthUnit::Px),
            bottom: Length(2.0, LengthUnit::Px),
            left: Length(8.0, LengthUnit::Px),
        }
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
