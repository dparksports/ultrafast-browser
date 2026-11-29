//! HTML5 tokenizer + tree construction, following the HTML Standard's parsing
//! algorithm: the tokenizer is the spec's state machine (tags, attributes,
//! comments, doctypes, CDATA sections, RAWTEXT/RCDATA, script data and
//! PLAINTEXT) and the tree builder implements the insertion modes with the
//! stack of open elements, the list of active formatting elements (reconstruction,
//! Noah's Ark clause and the adoption agency), table foster parenting,
//! `<template>`, and SVG/MathML foreign content.
//!
//! Deliberate differences from a browser's parser, forced by the DOM this crate
//! builds into (`uf-dom`):
//!
//! * Elements carry no namespace. Foreign elements are built with the
//!   namespace-correct tag and attribute names (camelCase SVG names, etc.), and
//!   their namespace can be recovered from the tree with [`element_namespace`].
//! * A `<template>` element keeps its content as ordinary children; there is no
//!   separate content document fragment.
//! * The doctype's public and system identifiers live in the doctype node's
//!   text (see [`doctype_text`]); they are what the quirks mode is decided on.
//! * Scripting is treated as disabled, so `<noscript>` content is parsed as
//!   markup rather than as raw text.
//!
//! Nesting is limited to [`MAX_DEPTH`] elements: on a document nested deeper
//! than that, start tags past the limit are dropped (with their end tags) and
//! their content goes to the deepest ancestor that was kept.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::OnceLock;

use uf_dom::{append_child, append_text, ElementData, Node, NodeKind, NodeRef};

// ---------------------------------------------------------------- entities

/// One named character reference: its name after the `&`, the text it denotes,
/// and whether the closing `;` may be left out (the references HTML inherited
/// from before it was required).
#[derive(Clone, Copy)]
struct Ent {
    name: &'static str,
    text: &'static str,
    legacy: bool,
}

/// Named character references. The table is sorted on first use, so order here
/// is free. `LEGACY` marks the no-semicolon names.
macro_rules! entities {
    ($(($name:literal, $text:literal)),* $(,)?) => {
        &[ $(($name, $text)),* ]
    };
}

/// References that may be written without `;` (106 of them: Latin-1 and a few
/// punctuation characters). They all have a `;` form too.
const LEGACY_ENTITIES: &[(&str, &str)] = &[
    ("AElig", "\u{C6}"),
    ("AMP", "&"),
    ("Aacute", "\u{C1}"),
    ("Acirc", "\u{C2}"),
    ("Agrave", "\u{C0}"),
    ("Aring", "\u{C5}"),
    ("Atilde", "\u{C3}"),
    ("Auml", "\u{C4}"),
    ("COPY", "\u{A9}"),
    ("Ccedil", "\u{C7}"),
    ("ETH", "\u{D0}"),
    ("Eacute", "\u{C9}"),
    ("Ecirc", "\u{CA}"),
    ("Egrave", "\u{C8}"),
    ("Euml", "\u{CB}"),
    ("GT", ">"),
    ("Iacute", "\u{CD}"),
    ("Icirc", "\u{CE}"),
    ("Igrave", "\u{CC}"),
    ("Iuml", "\u{CF}"),
    ("LT", "<"),
    ("Ntilde", "\u{D1}"),
    ("Oacute", "\u{D3}"),
    ("Ocirc", "\u{D4}"),
    ("Ograve", "\u{D2}"),
    ("Oslash", "\u{D8}"),
    ("Otilde", "\u{D5}"),
    ("Ouml", "\u{D6}"),
    ("QUOT", "\""),
    ("REG", "\u{AE}"),
    ("THORN", "\u{DE}"),
    ("Uacute", "\u{DA}"),
    ("Ucirc", "\u{DB}"),
    ("Ugrave", "\u{D9}"),
    ("Uuml", "\u{DC}"),
    ("Yacute", "\u{DD}"),
    ("aacute", "\u{E1}"),
    ("acirc", "\u{E2}"),
    ("acute", "\u{B4}"),
    ("aelig", "\u{E6}"),
    ("agrave", "\u{E0}"),
    ("amp", "&"),
    ("aring", "\u{E5}"),
    ("atilde", "\u{E3}"),
    ("auml", "\u{E4}"),
    ("brvbar", "\u{A6}"),
    ("ccedil", "\u{E7}"),
    ("cedil", "\u{B8}"),
    ("cent", "\u{A2}"),
    ("copy", "\u{A9}"),
    ("curren", "\u{A4}"),
    ("deg", "\u{B0}"),
    ("divide", "\u{F7}"),
    ("eacute", "\u{E9}"),
    ("ecirc", "\u{EA}"),
    ("egrave", "\u{E8}"),
    ("eth", "\u{F0}"),
    ("euml", "\u{EB}"),
    ("frac12", "\u{BD}"),
    ("frac14", "\u{BC}"),
    ("frac34", "\u{BE}"),
    ("gt", ">"),
    ("iacute", "\u{ED}"),
    ("icirc", "\u{EE}"),
    ("iexcl", "\u{A1}"),
    ("igrave", "\u{EC}"),
    ("iquest", "\u{BF}"),
    ("iuml", "\u{EF}"),
    ("laquo", "\u{AB}"),
    ("lt", "<"),
    ("macr", "\u{AF}"),
    ("micro", "\u{B5}"),
    ("middot", "\u{B7}"),
    ("nbsp", "\u{A0}"),
    ("not", "\u{AC}"),
    ("ntilde", "\u{F1}"),
    ("oacute", "\u{F3}"),
    ("ocirc", "\u{F4}"),
    ("ograve", "\u{F2}"),
    ("ordf", "\u{AA}"),
    ("ordm", "\u{BA}"),
    ("oslash", "\u{F8}"),
    ("otilde", "\u{F5}"),
    ("ouml", "\u{F6}"),
    ("para", "\u{B6}"),
    ("plusmn", "\u{B1}"),
    ("pound", "\u{A3}"),
    ("quot", "\""),
    ("raquo", "\u{BB}"),
    ("reg", "\u{AE}"),
    ("sect", "\u{A7}"),
    ("shy", "\u{AD}"),
    ("sup1", "\u{B9}"),
    ("sup2", "\u{B2}"),
    ("sup3", "\u{B3}"),
    ("szlig", "\u{DF}"),
    ("thorn", "\u{FE}"),
    ("times", "\u{D7}"),
    ("uacute", "\u{FA}"),
    ("ucirc", "\u{FB}"),
    ("ugrave", "\u{F9}"),
    ("uml", "\u{A8}"),
    ("uuml", "\u{FC}"),
    ("yacute", "\u{FD}"),
    ("yen", "\u{A5}"),
    ("yuml", "\u{FF}"),
];

/// Named character references that need the `;`: the HTML 4 set plus the
/// widely used part of the HTML 5 additions (arrows, operators with a slash or
/// bar through them, double-struck letters, spaces).
const OTHER_ENTITIES: &[(&str, &str)] = entities![
    // ASCII characters and whitespace
    ("Tab", "\u{9}"),
    ("NewLine", "\u{A}"),
    ("NonBreakingSpace", "\u{A0}"),
    ("excl", "!"),
    ("num", "#"),
    ("dollar", "$"),
    ("percnt", "%"),
    ("apos", "'"),
    ("lpar", "("),
    ("rpar", ")"),
    ("ast", "*"),
    ("midast", "*"),
    ("plus", "+"),
    ("comma", ","),
    ("period", "."),
    ("sol", "/"),
    ("colon", ":"),
    ("semi", ";"),
    ("equals", "="),
    ("quest", "?"),
    ("commat", "@"),
    ("lsqb", "["),
    ("bsol", "\\"),
    ("rsqb", "]"),
    ("Hat", "^"),
    ("lowbar", "_"),
    ("grave", "`"),
    ("lcub", "{"),
    ("verbar", "|"),
    ("vert", "|"),
    ("rcub", "}"),
    // Latin extended
    ("Amacr", "\u{100}"),
    ("amacr", "\u{101}"),
    ("Aogon", "\u{104}"),
    ("aogon", "\u{105}"),
    ("Cacute", "\u{106}"),
    ("cacute", "\u{107}"),
    ("Ccirc", "\u{108}"),
    ("ccirc", "\u{109}"),
    ("Ccaron", "\u{10C}"),
    ("ccaron", "\u{10D}"),
    ("Dcaron", "\u{10E}"),
    ("dcaron", "\u{10F}"),
    ("Dstrok", "\u{110}"),
    ("dstrok", "\u{111}"),
    ("Emacr", "\u{112}"),
    ("emacr", "\u{113}"),
    ("Edot", "\u{116}"),
    ("edot", "\u{117}"),
    ("Eogon", "\u{118}"),
    ("eogon", "\u{119}"),
    ("Gcirc", "\u{11C}"),
    ("gcirc", "\u{11D}"),
    ("Gbreve", "\u{11E}"),
    ("gbreve", "\u{11F}"),
    ("Gdot", "\u{120}"),
    ("gdot", "\u{121}"),
    ("Hcirc", "\u{126}"),
    ("hcirc", "\u{127}"),
    ("Hstrok", "\u{126}"),
    ("hstrok", "\u{127}"),
    ("Imacr", "\u{12A}"),
    ("imacr", "\u{12B}"),
    ("Iogon", "\u{12E}"),
    ("iogon", "\u{12F}"),
    ("Itilde", "\u{128}"),
    ("itilde", "\u{129}"),
    ("Jcirc", "\u{134}"),
    ("jcirc", "\u{135}"),
    ("Lacute", "\u{139}"),
    ("lacute", "\u{13A}"),
    ("Lcaron", "\u{13D}"),
    ("lcaron", "\u{13E}"),
    ("Lmidot", "\u{13B}"),
    ("lmidot", "\u{13C}"),
    ("Lstrok", "\u{141}"),
    ("lstrok", "\u{142}"),
    ("Nacute", "\u{143}"),
    ("nacute", "\u{144}"),
    ("Ncaron", "\u{147}"),
    ("ncaron", "\u{148}"),
    ("Odblac", "\u{150}"),
    ("odblac", "\u{151}"),
    ("OElig", "\u{152}"),
    ("oelig", "\u{153}"),
    ("Omacr", "\u{14C}"),
    ("omacr", "\u{14D}"),
    ("Racute", "\u{154}"),
    ("racute", "\u{155}"),
    ("Rcaron", "\u{158}"),
    ("rcaron", "\u{159}"),
    ("Sacute", "\u{15A}"),
    ("sacute", "\u{15B}"),
    ("Scaron", "\u{160}"),
    ("scaron", "\u{161}"),
    ("Scedil", "\u{15E}"),
    ("scedil", "\u{15F}"),
    ("Tcaron", "\u{164}"),
    ("tcaron", "\u{165}"),
    ("Tstrok", "\u{166}"),
    ("tstrok", "\u{167}"),
    ("Ubreve", "\u{16C}"),
    ("ubreve", "\u{16D}"),
    ("Umacr", "\u{16A}"),
    ("umacr", "\u{16B}"),
    ("Uogon", "\u{172}"),
    ("uogon", "\u{173}"),
    ("Uring", "\u{16E}"),
    ("uring", "\u{16F}"),
    ("Utilde", "\u{168}"),
    ("utilde", "\u{169}"),
    ("Wcirc", "\u{174}"),
    ("wcirc", "\u{175}"),
    ("Ycirc", "\u{176}"),
    ("ycirc", "\u{177}"),
    ("Yuml", "\u{178}"),
    ("Zacute", "\u{179}"),
    ("zacute", "\u{17A}"),
    ("Zdot", "\u{17B}"),
    ("zdot", "\u{17C}"),
    ("Zcaron", "\u{17D}"),
    ("zcaron", "\u{17E}"),
    ("fnof", "\u{192}"),
    ("imath", "\u{131}"),
    ("jmath", "\u{237}"),
    ("circ", "\u{2C6}"),
    ("tilde", "\u{2DC}"),
    // Greek
    ("Alpha", "\u{391}"),
    ("Beta", "\u{392}"),
    ("Gamma", "\u{393}"),
    ("Delta", "\u{394}"),
    ("Epsilon", "\u{395}"),
    ("Zeta", "\u{396}"),
    ("Eta", "\u{397}"),
    ("Theta", "\u{398}"),
    ("Iota", "\u{399}"),
    ("Kappa", "\u{39A}"),
    ("Lambda", "\u{39B}"),
    ("Mu", "\u{39C}"),
    ("Nu", "\u{39D}"),
    ("Xi", "\u{39E}"),
    ("Omicron", "\u{39F}"),
    ("Pi", "\u{3A0}"),
    ("Rho", "\u{3A1}"),
    ("Sigma", "\u{3A3}"),
    ("Tau", "\u{3A4}"),
    ("Upsilon", "\u{3A5}"),
    ("Phi", "\u{3A6}"),
    ("Chi", "\u{3A7}"),
    ("Psi", "\u{3A8}"),
    ("Omega", "\u{3A9}"),
    ("alpha", "\u{3B1}"),
    ("beta", "\u{3B2}"),
    ("gamma", "\u{3B3}"),
    ("delta", "\u{3B4}"),
    ("epsilon", "\u{3B5}"),
    ("zeta", "\u{3B6}"),
    ("eta", "\u{3B7}"),
    ("theta", "\u{3B8}"),
    ("iota", "\u{3B9}"),
    ("kappa", "\u{3BA}"),
    ("lambda", "\u{3BB}"),
    ("mu", "\u{3BC}"),
    ("nu", "\u{3BD}"),
    ("xi", "\u{3BE}"),
    ("omicron", "\u{3BF}"),
    ("pi", "\u{3C0}"),
    ("rho", "\u{3C1}"),
    ("sigmaf", "\u{3C2}"),
    ("sigma", "\u{3C3}"),
    ("tau", "\u{3C4}"),
    ("upsilon", "\u{3C5}"),
    ("phi", "\u{3C6}"),
    ("chi", "\u{3C7}"),
    ("psi", "\u{3C8}"),
    ("omega", "\u{3C9}"),
    ("thetasym", "\u{3D1}"),
    ("upsih", "\u{3D2}"),
    ("piv", "\u{3D6}"),
    ("vartheta", "\u{3D1}"),
    ("varpi", "\u{3D6}"),
    ("varrho", "\u{3F1}"),
    ("varsigma", "\u{3C2}"),
    ("varphi", "\u{3D5}"),
    ("varkappa", "\u{3F0}"),
    // punctuation
    ("ensp", "\u{2002}"),
    ("emsp", "\u{2003}"),
    ("emsp13", "\u{2004}"),
    ("emsp14", "\u{2005}"),
    ("numsp", "\u{2007}"),
    ("puncsp", "\u{2008}"),
    ("thinsp", "\u{2009}"),
    ("ThinSpace", "\u{2009}"),
    ("hairsp", "\u{200A}"),
    ("VeryThinSpace", "\u{200A}"),
    ("MediumSpace", "\u{205F}"),
    ("ThickSpace", "\u{205F}\u{200A}"),
    ("nnbsp", "\u{202F}"),
    ("zwnj", "\u{200C}"),
    ("zwj", "\u{200D}"),
    ("lrm", "\u{200E}"),
    ("rlm", "\u{200F}"),
    ("hyphen", "\u{2010}"),
    ("dash", "\u{2010}"),
    ("ndash", "\u{2013}"),
    ("mdash", "\u{2014}"),
    ("horbar", "\u{2015}"),
    ("Verbar", "\u{2016}"),
    ("Vert", "\u{2016}"),
    ("lsquo", "\u{2018}"),
    ("rsquo", "\u{2019}"),
    ("sbquo", "\u{201A}"),
    ("ldquo", "\u{201C}"),
    ("rdquo", "\u{201D}"),
    ("bdquo", "\u{201E}"),
    ("dagger", "\u{2020}"),
    ("Dagger", "\u{2021}"),
    ("bull", "\u{2022}"),
    ("hellip", "\u{2026}"),
    ("permil", "\u{2030}"),
    ("pertenk", "\u{2031}"),
    ("prime", "\u{2032}"),
    ("Prime", "\u{2033}"),
    ("lsaquo", "\u{2039}"),
    ("rsaquo", "\u{203A}"),
    ("oline", "\u{203E}"),
    ("frasl", "\u{2044}"),
    ("euro", "\u{20AC}"),
    // letterlike symbols
    ("image", "\u{2111}"),
    ("Ifrak", "\u{2111}"),
    ("weierp", "\u{2118}"),
    ("Bscr", "\u{212C}"),
    ("real", "\u{211C}"),
    ("Rfrak", "\u{211C}"),
    ("trade", "\u{2122}"),
    ("alefsym", "\u{2135}"),
    ("aleph", "\u{2135}"),
    ("Cscr", "\u{1D49E}"),
    ("Pscr", "\u{1D4AB}"),
    ("Rscr", "\u{211B}"),
    ("escr", "\u{212F}"),
    ("gscr", "\u{210A}"),
    ("oscr", "\u{2134}"),
    ("Cfrak", "\u{212D}"),
    ("Hfrak", "\u{210C}"),
    ("Zfrak", "\u{2128}"),
    ("Copf", "\u{2102}"),
    ("Hopf", "\u{210D}"),
    ("Nopf", "\u{2115}"),
    ("Popf", "\u{2119}"),
    ("Qopf", "\u{211A}"),
    ("Ropf", "\u{211D}"),
    ("Zopf", "\u{2124}"),
    ("Aopf", "\u{1D538}"),
    ("Bopf", "\u{1D539}"),
    ("Dopf", "\u{1D53A}"),
    ("Eopf", "\u{1D53B}"),
    ("Fopf", "\u{1D53C}"),
    ("Gopf", "\u{1D53D}"),
    ("Iopf", "\u{1D53E}"),
    ("Jopf", "\u{1D53F}"),
    ("Kopf", "\u{1D540}"),
    ("Lopf", "\u{1D541}"),
    ("Mopf", "\u{1D542}"),
    ("Oopf", "\u{1D543}"),
    ("Sopf", "\u{1D544}"),
    ("Topf", "\u{1D545}"),
    ("Uopf", "\u{1D546}"),
    ("Vopf", "\u{1D547}"),
    ("Wopf", "\u{1D548}"),
    ("Xopf", "\u{1D549}"),
    ("Yopf", "\u{1D54A}"),
    ("aopf", "\u{1D552}"),
    ("bopf", "\u{1D553}"),
    ("copf", "\u{1D554}"),
    ("dopf", "\u{1D555}"),
    ("eopf", "\u{1D556}"),
    ("fopf", "\u{1D557}"),
    ("gopf", "\u{1D558}"),
    ("hopf", "\u{1D559}"),
    ("iopf", "\u{1D55A}"),
    ("jopf", "\u{1D55B}"),
    ("kopf", "\u{1D55C}"),
    ("lopf", "\u{1D55D}"),
    ("mopf", "\u{1D55E}"),
    ("nopf", "\u{1D55F}"),
    ("oopf", "\u{1D560}"),
    ("popf", "\u{1D561}"),
    ("qopf", "\u{1D562}"),
    ("ropf", "\u{1D563}"),
    ("sopf", "\u{1D564}"),
    ("topf", "\u{1D565}"),
    ("uopf", "\u{1D566}"),
    ("vopf", "\u{1D567}"),
    ("wopf", "\u{1D568}"),
    ("xopf", "\u{1D569}"),
    ("yopf", "\u{1D56A}"),
    ("zopf", "\u{1D56B}"),
    ("ImaginaryI", "\u{2148}"),
    ("ImaginaryJ", "\u{2149}"),
    ("Planck", "\u{210F}"),
    ("Planckover2pi", "\u{210F}"),
    ("hamilt", "\u{210D}"),
    ("HilbertSpace", "\u{210D}"),
    ("ell", "\u{2113}"),
    ("part", "\u{2202}"),
    ("infin", "\u{221E}"),
    // arrows
    ("larr", "\u{2190}"),
    ("uarr", "\u{2191}"),
    ("rarr", "\u{2192}"),
    ("darr", "\u{2193}"),
    ("harr", "\u{2194}"),
    ("varr", "\u{2195}"),
    ("crarr", "\u{21B5}"),
    ("lArr", "\u{21D0}"),
    ("uArr", "\u{21D1}"),
    ("rArr", "\u{21D2}"),
    ("dArr", "\u{21D3}"),
    ("hArr", "\u{21D4}"),
    ("nlarr", "\u{2196}"),
    ("nrarr", "\u{2197}"),
    ("drarr", "\u{2198}"),
    ("dlarr", "\u{2199}"),
    ("map", "\u{21A6}"),
    ("mapsto", "\u{21A6}"),
    ("mapstol", "\u{21A4}"),
    ("Larr", "\u{219E}"),
    ("Rarr", "\u{21A0}"),
    ("larrb", "\u{21A4}"),
    ("rarrb", "\u{21A5}"),
    ("twoheadleftarrow", "\u{219E}"),
    ("twoheadrightarrow", "\u{21A0}"),
    ("leftarrowtail", "\u{21A2}"),
    ("rightarrowtail", "\u{21A3}"),
    ("looparrowleft", "\u{21AB}"),
    ("looparrowright", "\u{21AC}"),
    ("curvearrowleft", "\u{21B6}"),
    ("curvearrowright", "\u{21B7}"),
    ("circlearrowleft", "\u{21BA}"),
    ("circlearrowright", "\u{21BB}"),
    ("leftrightharpoons", "\u{21CB}"),
    ("rightleftharpoons", "\u{21CC}"),
    ("lharu", "\u{21BC}"),
    ("lhard", "\u{21BD}"),
    ("uharr", "\u{21BE}"),
    ("uharl", "\u{21BF}"),
    ("rharu", "\u{21C0}"),
    ("rhard", "\u{21C1}"),
    ("dharr", "\u{21C2}"),
    ("dharl", "\u{21C3}"),
    ("harrw", "\u{21AD}"),
    // operators
    ("forall", "\u{2200}"),
    ("exist", "\u{2203}"),
    ("nexist", "\u{2204}"),
    ("empty", "\u{2205}"),
    ("varnothing", "\u{2205}"),
    ("nabla", "\u{2207}"),
    ("isin", "\u{2208}"),
    ("in", "\u{2208}"),
    ("notin", "\u{2209}"),
    ("notinva", "\u{2209}"),
    ("ni", "\u{220B}"),
    ("prod", "\u{220F}"),
    ("coprod", "\u{2210}"),
    ("sum", "\u{2211}"),
    ("minus", "\u{2212}"),
    ("lowast", "\u{2217}"),
    ("radic", "\u{221A}"),
    ("prop", "\u{221D}"),
    ("ang", "\u{2220}"),
    ("and", "\u{2227}"),
    ("wedge", "\u{2227}"),
    ("or", "\u{2228}"),
    ("vee", "\u{2228}"),
    ("cap", "\u{2229}"),
    ("cup", "\u{222A}"),
    ("int", "\u{222B}"),
    ("there4", "\u{2234}"),
    ("sim", "\u{223C}"),
    ("cong", "\u{2245}"),
    ("asymp", "\u{2248}"),
    ("approx", "\u{2248}"),
    ("ne", "\u{2260}"),
    ("equiv", "\u{2261}"),
    ("le", "\u{2264}"),
    ("ge", "\u{2265}"),
    ("sub", "\u{2282}"),
    ("sup", "\u{2283}"),
    ("nsub", "\u{2284}"),
    ("nsup", "\u{2285}"),
    ("sube", "\u{2286}"),
    ("supe", "\u{2287}"),
    ("nsube", "\u{2288}"),
    ("nsupe", "\u{2289}"),
    ("oplus", "\u{2295}"),
    ("otimes", "\u{2297}"),
    ("perp", "\u{22A5}"),
    ("sdot", "\u{22C5}"),
    ("lceil", "\u{2308}"),
    ("rceil", "\u{2309}"),
    ("lfloor", "\u{230A}"),
    ("rfloor", "\u{230B}"),
    ("lang", "\u{27E8}"),
    ("rang", "\u{27E9}"),
    ("loz", "\u{25CA}"),
    ("spades", "\u{2660}"),
    ("clubs", "\u{2663}"),
    ("hearts", "\u{2665}"),
    ("diams", "\u{2666}"),
    ("nless", "\u{226E}"),
    ("ngtr", "\u{226F}"),
    ("nle", "\u{2270}"),
    ("nge", "\u{2271}"),
    ("les", "\u{2A7D}"),
    ("ges", "\u{2A7E}"),
    ("nsim", "\u{2241}"),
    ("ncong", "\u{2247}"),
    ("npar", "\u{2226}"),
    ("nmid", "\u{2224}"),
    ("par", "\u{2225}"),
    ("mid", "\u{2223}"),
    ("square", "\u{25A1}"),
    ("squ", "\u{25A1}"),
    ("Square", "\u{25A1}"),
    ("squf", "\u{25AA}"),
    ("check", "\u{2713}"),
    ("maltese", "\u{2720}"),
    ("starf", "\u{2606}"),
    ("star", "\u{2605}"),
    ("phone", "\u{260E}"),
    ("male", "\u{2642}"),
    ("female", "\u{2640}"),
    ("odash", "\u{2299}"),
    ("odot", "\u{2299}"),
    ("cir", "\u{25CB}"),
    ("smile", "\u{2323}"),
    ("frown", "\u{2322}"),
    ("blk14", "\u{2591}"),
    ("blk12", "\u{2592}"),
    ("blk34", "\u{2593}"),
    ("block", "\u{2588}"),
    ("uhblk", "\u{2580}"),
    ("lhblk", "\u{2584}"),
    ("ApplyFunction", "\u{2061}"),
    ("af", "\u{2061}"),
    ("InvisibleTimes", "\u{2062}"),
    ("it", "\u{2062}"),
    ("InvisibleComma", "\u{2063}"),
    ("ic", "\u{2063}"),
    // negations (slash or vertical bar combined)
    ("NotEqual", "\u{2260}"),
    ("NotEqualTilde", "\u{2242}\u{338}"),
    ("NotGreater", "\u{226F}"),
    ("NotGreaterEqual", "\u{2271}"),
    ("NotGreaterFullEqual", "\u{2267}\u{338}"),
    ("NotGreaterGreater", "\u{226B}\u{338}"),
    ("NotGreaterLess", "\u{2279}"),
    ("NotGreaterSlantEqual", "\u{2A7E}\u{338}"),
    ("NotGreaterTilde", "\u{2275}"),
    ("NotHumpDownHump", "\u{224E}\u{338}"),
    ("NotHumpEqual", "\u{224F}\u{338}"),
    ("NotLeftTriangle", "\u{22EA}"),
    ("NotLeftTriangleBar", "\u{29CF}\u{338}"),
    ("NotLeftTriangleEqual", "\u{22EC}"),
    ("NotLess", "\u{226E}"),
    ("NotLessEqual", "\u{2270}"),
    ("NotLessGreater", "\u{2278}"),
    ("NotLessLess", "\u{226A}\u{338}"),
    ("NotLessSlantEqual", "\u{2A7D}\u{338}"),
    ("NotLessTilde", "\u{2274}"),
    ("NotNestedGreaterGreater", "\u{2AA2}\u{338}"),
    ("NotNestedLessLess", "\u{2AA1}\u{338}"),
    ("NotPrecedes", "\u{2280}"),
    ("NotPrecedesEqual", "\u{2AAF}\u{338}"),
    ("NotPrecedesSlantEqual", "\u{22E0}"),
    ("NotReverseElement", "\u{220C}"),
    ("NotRightTriangle", "\u{22EB}"),
    ("NotRightTriangleBar", "\u{29D0}\u{338}"),
    ("NotRightTriangleEqual", "\u{22ED}"),
    ("NotSquareSubset", "\u{228F}\u{338}"),
    ("NotSquareSubsetEqual", "\u{22E2}"),
    ("NotSquareSuperset", "\u{2290}\u{338}"),
    ("NotSquareSupersetEqual", "\u{22E3}"),
    ("NotSubset", "\u{2282}\u{20D2}"),
    ("NotSubsetEqual", "\u{2288}"),
    ("NotSucceeds", "\u{2281}"),
    ("NotSucceedsEqual", "\u{2AB0}\u{338}"),
    ("NotSucceedsSlantEqual", "\u{22E1}"),
    ("NotSucceedsTilde", "\u{227F}"),
    ("NotSuperset", "\u{2283}\u{20D2}"),
    ("NotSupersetEqual", "\u{2289}"),
    ("NotTilde", "\u{2241}"),
    ("NotTildeEqual", "\u{2242}\u{338}"),
    ("NotTildeFullEqual", "\u{2247}"),
    ("NotTildeTilde", "\u{2249}"),
    ("NotCongruent", "\u{2262}"),
    ("NotCupCap", "\u{226D}"),
    ("NotDoubleVerticalBar", "\u{2226}"),
    ("NotElement", "\u{2209}"),
    ("NotExists", "\u{2204}"),
    ("NotVerticalBar", "\u{2224}"),
];

/// The whole table (`LEGACY_ENTITIES` + the rest), sorted on first use.
fn entities() -> &'static [Ent] {
    static TABLE: OnceLock<Vec<Ent>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut all: Vec<Ent> = LEGACY_ENTITIES
            .iter()
            .map(|(name, text)| Ent {
                name,
                text,
                legacy: true,
            })
            .collect();
        all.extend(OTHER_ENTITIES.iter().map(|(name, text)| Ent {
            name,
            text,
            legacy: false,
        }));
        all.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        all
    })
}

fn find_entity(name: &[u8]) -> Option<&'static Ent> {
    let table = entities();
    table
        .binary_search_by(|e| e.name.as_bytes().cmp(name))
        .ok()
        .map(|i| &table[i])
}

/// What a numeric character reference in the C1 range 0x80–0x9F denotes: the
/// Windows-1252 character browsers have always shown there, or the control
/// itself where Windows-1252 has none.
const C1_REPLACEMENTS: [u32; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, //
    0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D, 0x017D, 0x008F, //
    0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, //
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

/// The character a numeric character reference denotes: zero, surrogates and
/// values beyond U+10FFFF are not characters and denote U+FFFD.
fn numeric_reference_char(value: u32) -> char {
    let value = match value {
        0 => return '\u{FFFD}',
        0x80..=0x9F => C1_REPLACEMENTS[(value - 0x80) as usize],
        _ => value,
    };
    char::from_u32(value).unwrap_or('\u{FFFD}')
}

/// The longest name in the reference table, plus room for longer candidates.
const MAX_REFERENCE_NAME: usize = 32;

/// The character reference that starts at `at` (the `&`) of `input`: its text
/// and the index just past it. None when there is no reference there — the `&`
/// is then literal text. The longest matching name wins. `in_attr` applies the
/// rule for attribute values: a reference may not end without `;` when the
/// next character is `=` or alphanumeric.
fn reference_at(input: &[u8], at: usize, in_attr: bool) -> Option<(Cow<'static, str>, usize)> {
    let mut i = at + 1;
    match input.get(i) {
        Some(b'#') => {
            i += 1;
            let radix = match input.get(i) {
                Some(b'x') | Some(b'X') => {
                    i += 1;
                    16
                }
                _ => 10,
            };
            let digits_start = i;
            let (mut value, mut overflow) = (0u32, false);
            while let Some(&c) = input.get(i) {
                match (c as char).to_digit(radix) {
                    Some(d) => {
                        i += 1;
                        if !overflow {
                            match value.checked_mul(radix).and_then(|v| v.checked_add(d)) {
                                Some(v) => value = v,
                                None => overflow = true,
                            }
                        }
                    }
                    None => break,
                }
            }
            if i == digits_start {
                return None;
            }
            if input.get(i) == Some(&b';') {
                i += 1;
            }
            let c = if overflow {
                '\u{FFFD}'
            } else {
                numeric_reference_char(value)
            };
            Some((Cow::Owned(c.to_string()), i))
        }
        Some(_) => {
            let start = at + 1;
            let end = (start + MAX_REFERENCE_NAME).min(input.len());
            let mut word_end = start;
            while word_end < end && input[word_end].is_ascii_alphanumeric() {
                word_end += 1;
            }
            let word = &input[start..word_end];
            for len in (1..=word.len()).rev() {
                let name = &word[..len];
                match find_entity(name) {
                    Some(e) if input.get(start + len) == Some(&b';') => {
                        return Some((Cow::Borrowed(e.text), start + len + 1));
                    }
                    Some(e) if e.legacy => {
                        let next = input.get(start + len).copied();
                        let blocked =
                            in_attr && next.is_some_and(|c| c == b'=' || c.is_ascii_alphanumeric());
                        if !blocked {
                            return Some((Cow::Borrowed(e.text), start + len));
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        None => None,
    }
}

/// Decode character references. `in_text` is for text content, where the HTML5
/// references written without a `;` are always decoded; in attribute values
/// (`in_text` false) they are only when not followed by an alphanumeric or `=`.
pub fn decode_entities_in(input: &str, in_text: bool) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some((text, end)) = reference_at(bytes, i, !in_text) {
                out.push_str(&text);
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Decode entities in text content.
pub fn decode_entities(input: &str) -> String {
    decode_entities_in(input, true)
}

// -------------------------------------------------------------------- tags

/// The HTML tag names the tree builder has rules for. Any other name (unknown
/// elements, SVG and MathML elements) is `Other`; those are compared by name.
macro_rules! define_tags {
    ($($id:ident => $name:literal),* $(,)?) => {
        /// A known tag name (lowercase).
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum TagId {
            Other,
            $($id,)*
        }

        impl TagId {
            fn of(name: &str) -> TagId {
                match name {
                    $($name => TagId::$id,)*
                    _ => TagId::Other,
                }
            }
        }
    };
}

define_tags! {
    a => "a", abbr => "abbr", acronym => "acronym", address => "address",
    annotation_xml => "annotation-xml", applet => "applet", area => "area", article => "article",
    aside => "aside", audio => "audio",
    b => "b", base => "base", basefont => "basefont", bdi => "bdi", bdo => "bdo", bgsound => "bgsound",
    big => "big",
    blockquote => "blockquote", body => "body", br => "br", button => "button",
    canvas => "canvas", caption => "caption", center => "center", cite => "cite", code => "code",
    col => "col", colgroup => "colgroup",
    data => "data", datalist => "datalist", dd => "dd", del => "del", desc => "desc",
    details => "details", dfn => "dfn", dialog => "dialog", dir => "dir", div => "div", dl => "dl",
    dt => "dt",
    em => "em", embed => "embed",
    fieldset => "fieldset", figcaption => "figcaption", figure => "figure", font => "font",
    footer => "footer", form => "form", frame => "frame", frameset => "frameset",
    h1 => "h1", h2 => "h2", h3 => "h3", h4 => "h4", h5 => "h5", h6 => "h6",
    head => "head", header => "header", hgroup => "hgroup", hr => "hr", html => "html",
    i => "i", iframe => "iframe", img => "img", image => "image", input => "input", ins => "ins",
    kbd => "kbd", keygen => "keygen",
    label => "label", legend => "legend", li => "li", link => "link", listing => "listing",
    main => "main", malignmark => "malignmark", map => "map", mark => "mark",
    marquee => "marquee", math => "math", menu => "menu", meta => "meta", mglyph => "mglyph",
    mi => "mi", mn => "mn", mo => "mo", ms => "ms", mtext => "mtext", meter => "meter",
    nav => "nav", noembed => "noembed", noframes => "noframes", nobr => "nobr",
    noscript => "noscript",
    object => "object", ol => "ol", optgroup => "optgroup", option => "option", output => "output",
    p => "p", param => "param", picture => "picture", plaintext => "plaintext", pre => "pre",
    progress => "progress",
    q => "q", rb => "rb", rp => "rp", rt => "rt", rtc => "rtc", ruby => "ruby",
    s => "s", samp => "samp", script => "script", search => "search", section => "section",
    select => "select", slot => "slot", small => "small", source => "source", span => "span",
    strike => "strike", strong => "strong", style => "style",
    sub => "sub", summary => "summary", sup => "sup", svg => "svg",
    table => "table", tbody => "tbody", td => "td", template => "template", textarea => "textarea",
    tfoot => "tfoot", th => "th", thead => "thead", time => "time", title => "title", tr => "tr",
    track => "track", tt => "tt",
    u => "u", ul => "ul",
    var => "var", video => "video",
    wbr => "wbr",
    xmp => "xmp",
    foreignobject => "foreignobject",
}

const HEAD_ONLY_TAGS: &[TagId] = &[
    TagId::base,
    TagId::basefont,
    TagId::bgsound,
    TagId::link,
    TagId::meta,
    TagId::noframes,
    TagId::script,
    TagId::style,
    TagId::template,
    TagId::title,
];

const BLOCK_END_TAGS: &[TagId] = &[
    TagId::address,
    TagId::article,
    TagId::aside,
    TagId::blockquote,
    TagId::button,
    TagId::center,
    TagId::details,
    TagId::dialog,
    TagId::dir,
    TagId::div,
    TagId::dl,
    TagId::fieldset,
    TagId::figcaption,
    TagId::figure,
    TagId::footer,
    TagId::header,
    TagId::hgroup,
    TagId::listing,
    TagId::main,
    TagId::menu,
    TagId::nav,
    TagId::ol,
    TagId::pre,
    TagId::section,
    TagId::summary,
    TagId::ul,
];

/// Formatting elements: they go on the list of active formatting elements.
const FORMATTING_TAGS: &[TagId] = &[
    TagId::a,
    TagId::b,
    TagId::big,
    TagId::code,
    TagId::em,
    TagId::font,
    TagId::i,
    TagId::nobr,
    TagId::s,
    TagId::small,
    TagId::strike,
    TagId::strong,
    TagId::tt,
    TagId::u,
];

/// Elements whose end tag may be implied.
const IMPLIED_END_TAGS: &[TagId] = &[
    TagId::dd,
    TagId::dt,
    TagId::li,
    TagId::optgroup,
    TagId::option,
    TagId::p,
    TagId::rb,
    TagId::rp,
    TagId::rt,
    TagId::rtc,
];

const VOID_TAGS: &[TagId] = &[
    TagId::area,
    TagId::base,
    TagId::basefont,
    TagId::bgsound,
    TagId::br,
    TagId::col,
    TagId::embed,
    TagId::frame,
    TagId::hr,
    TagId::img,
    TagId::input,
    TagId::keygen,
    TagId::link,
    TagId::meta,
    TagId::param,
    TagId::source,
    TagId::track,
    TagId::wbr,
];

/// Start tags that close an open `p` (the rest — headings, `pre`, `form`,
/// `li`, ... — have rules of their own that do it too).
const P_CLOSERS: &[TagId] = &[
    TagId::address,
    TagId::article,
    TagId::aside,
    TagId::blockquote,
    TagId::center,
    TagId::details,
    TagId::dialog,
    TagId::dir,
    TagId::div,
    TagId::dl,
    TagId::fieldset,
    TagId::figcaption,
    TagId::figure,
    TagId::footer,
    TagId::header,
    TagId::hgroup,
    TagId::main,
    TagId::menu,
    TagId::nav,
    TagId::ol,
    TagId::p,
    TagId::search,
    TagId::section,
    TagId::summary,
    TagId::ul,
];

/// The special elements: formatting is not reconstructed across them, and the
/// adoption agency looks for them.
const SPECIAL_TAGS: &[TagId] = &[
    TagId::address,
    TagId::annotation_xml,
    TagId::applet,
    TagId::area,
    TagId::article,
    TagId::aside,
    TagId::base,
    TagId::basefont,
    TagId::bgsound,
    TagId::blockquote,
    TagId::body,
    TagId::br,
    TagId::button,
    TagId::caption,
    TagId::center,
    TagId::col,
    TagId::colgroup,
    TagId::dd,
    TagId::desc,
    TagId::details,
    TagId::dir,
    TagId::div,
    TagId::dl,
    TagId::dt,
    TagId::embed,
    TagId::fieldset,
    TagId::figcaption,
    TagId::figure,
    TagId::foreignobject,
    TagId::footer,
    TagId::form,
    TagId::frame,
    TagId::frameset,
    TagId::h1,
    TagId::h2,
    TagId::h3,
    TagId::h4,
    TagId::h5,
    TagId::h6,
    TagId::head,
    TagId::header,
    TagId::hgroup,
    TagId::hr,
    TagId::html,
    TagId::iframe,
    TagId::img,
    TagId::input,
    TagId::keygen,
    TagId::li,
    TagId::link,
    TagId::listing,
    TagId::main,
    TagId::malignmark,
    TagId::marquee,
    TagId::menu,
    TagId::meta,
    TagId::mi,
    TagId::mn,
    TagId::mo,
    TagId::ms,
    TagId::mtext,
    TagId::nav,
    TagId::noembed,
    TagId::noframes,
    TagId::noscript,
    TagId::object,
    TagId::ol,
    TagId::p,
    TagId::param,
    TagId::plaintext,
    TagId::pre,
    TagId::script,
    TagId::search,
    TagId::section,
    TagId::select,
    TagId::source,
    TagId::style,
    TagId::summary,
    TagId::table,
    TagId::tbody,
    TagId::td,
    TagId::template,
    TagId::textarea,
    TagId::tfoot,
    TagId::th,
    TagId::thead,
    TagId::title,
    TagId::tr,
    TagId::track,
    TagId::ul,
    TagId::wbr,
    TagId::xmp,
];

fn is_heading(tag: TagId) -> bool {
    matches!(
        tag,
        TagId::h1 | TagId::h2 | TagId::h3 | TagId::h4 | TagId::h5 | TagId::h6
    )
}

fn is_special(tag: TagId) -> bool {
    SPECIAL_TAGS.contains(&tag)
}

fn is_formatting(tag: TagId) -> bool {
    FORMATTING_TAGS.contains(&tag)
}

fn is_implied_end(tag: TagId) -> bool {
    IMPLIED_END_TAGS.contains(&tag)
}

fn is_void(tag: TagId) -> bool {
    VOID_TAGS.contains(&tag)
}

fn is_table_section(tag: TagId) -> bool {
    matches!(
        tag,
        TagId::table | TagId::tbody | TagId::tfoot | TagId::thead | TagId::tr
    )
}

fn is_ws_byte(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | 0x0C | b' ')
}

// ---------------------------------------------------------------- tokenizer

/// A run of character data. `ws_only` says whether it is all whitespace.
#[derive(Clone)]
struct Chars<'a> {
    text: Cow<'a, str>,
    ws_only: bool,
}

impl<'a> Chars<'a> {
    fn new(text: Cow<'a, str>) -> Self {
        let ws_only = text.bytes().all(is_ws_byte);
        Chars { text, ws_only }
    }
}

#[derive(Clone)]
struct Attr<'a> {
    name: Cow<'a, str>,
    value: Cow<'a, str>,
}

/// A start or end tag: lowercased name, attributes (first occurrence of a name
/// wins, duplicates dropped), and the self-closing flag. End tags carry no
/// attributes.
#[derive(Clone)]
struct Tag<'a> {
    name: Cow<'a, str>,
    id: TagId,
    attrs: Vec<Attr<'a>>,
    self_closing: bool,
}

impl<'a> Tag<'a> {
    fn simple(name: &'static str) -> Self {
        Tag {
            name: Cow::Borrowed(name),
            id: TagId::of(name),
            attrs: Vec::new(),
            self_closing: false,
        }
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.value.as_ref())
    }
}

/// A DOCTYPE token. `name` is lowercased; identifiers keep their case.
#[derive(Clone)]
struct Doctype {
    name: String,
    public_id: String,
    system_id: String,
    force_quirks: bool,
}

impl Doctype {
    fn empty() -> Self {
        Doctype {
            name: String::new(),
            public_id: String::new(),
            system_id: String::new(),
            force_quirks: false,
        }
    }
}

/// The text stored in a doctype node: the name, followed — when the doctype has
/// a public or a system identifier — by both in quotes. `<!DOCTYPE html>` is
/// `html`; `<!DOCTYPE html PUBLIC "-//W3C//DTD HTML 4.01//EN">` is
/// `html "-//W3C//DTD HTML 4.01//EN" ""`.
pub fn doctype_text(name: &str, public_id: &str, system_id: &str) -> String {
    if public_id.is_empty() && system_id.is_empty() {
        return name.to_string();
    }
    format!("{name} \"{public_id}\" \"{system_id}\"")
}

/// The text of a doctype node, split back into name, public identifier and
/// system identifier.
pub fn parse_doctype_text(text: &str) -> (&str, &str, &str) {
    match text.find(" \"") {
        Some(i) => {
            let ids = &text[i + 2..];
            let close = ids.rfind('"').unwrap_or(ids.len());
            let ids = &ids[..close];
            let (public_id, system_id) = match ids.rfind("\" \"") {
                Some(j) => (&ids[..j], Some(&ids[j + 3..])),
                None => (ids, None),
            };
            (&text[..i], public_id, system_id.unwrap_or(""))
        }
        None => (text, "", ""),
    }
}

/// A DOCTYPE token puts a document in quirks mode unless it is `html` without
/// identifiers, or with identifiers that keep standards (or limited quirks)
/// mode. Any other public identifier is quirks mode.
fn doctype_quirks(dt: &Doctype) -> bool {
    if dt.force_quirks || dt.name != "html" {
        return true;
    }
    let public = dt.public_id.to_ascii_lowercase();
    let system = dt.system_id.to_ascii_lowercase();
    const QUIRKS_SYSTEM: &[&str] = &[
        "http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd",
        "http://www.ibm.com/data/dtd/v11/ibmxhtml1-strict.dtd",
    ];
    const STANDARDS_PUBLIC: &[&str] = &[
        "-//w3c//dtd xhtml 1.0 frameset//",
        "-//w3c//dtd xhtml 1.0 transitional//",
        "-//w3c//dtd html 4.01 frameset//",
        "-//w3c//dtd html 4.01 transitional//",
        "-//w3c//dtd xhtml 1.1//",
        "-//w3c//dtd/xhtml1//",
    ];
    if QUIRKS_SYSTEM.contains(&system.as_str()) {
        return true;
    }
    // a system identifier alone never forces quirks; a public identifier does
    // unless it is one of the ones that stand for (near-)standards rendering
    !public.is_empty() && !STANDARDS_PUBLIC.iter().any(|p| public.starts_with(p))
}

// ---------------------------------------------------------------- tokenizer

/// Tokenizer states (the HTML Standard's, minus the ones that only differ in
/// which characters are allowed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ts {
    Data,
    TagOpen,
    EndTagOpen,
    TagName,
    BeforeAttrName,
    AttrName,
    AfterAttrName,
    BeforeAttrValue,
    AttrValueDq,
    AttrValueSq,
    AttrValueUq,
    AfterAttrValueQuoted,
    SelfClosing,
    BogusComment,
    MarkupDecl,
    CommentStart,
    CommentStartDash,
    Comment,
    CommentLt,
    CommentLtBang,
    CommentLtBangDash,
    CommentLtBangDashDash,
    CommentEndDash,
    CommentEnd,
    CommentEndBang,
    Doctype,
    BeforeDoctypeName,
    DoctypeName,
    AfterDoctypeName,
    BeforeDoctypeKeyword,
    DoctypeKeyword,
    BeforeDoctypePublicId,
    DoctypePublicIdDq,
    DoctypePublicIdSq,
    AfterDoctypePublicId,
    BetweenDoctypeIds,
    BeforeDoctypeSystemId,
    DoctypeSystemIdDq,
    DoctypeSystemIdSq,
    AfterDoctypeSystemId,
    BogusDoctype,
    Cdata,
    RcData,
    RawText,
    ScriptData,
    ScriptDataEscaped,
    ScriptDataDoubleEscaped,
    ScriptDataEscapedDash,
    ScriptDataEscapedDashDash,
    ScriptDataDoubleEscapedDash,
    ScriptDataDoubleEscapedDashDash,
    Plaintext,
}

/// Tokens produced by the tokenizer.
#[derive(Clone)]
enum Tok<'a> {
    Doctype(Doctype),
    Start(Tag<'a>),
    End(Tag<'a>),
    Comment(String),
    Chars(Chars<'a>),
    Eof,
}

/// Spec input preprocessing: `\r\n` and a lone `\r` are newlines too. Borrows
/// the input untouched when it has no `\r`.
fn normalize_newlines(input: &str) -> Cow<'_, str> {
    if !input.contains('\r') {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

struct Tokenizer<'a> {
    input: &'a [u8],
    pos: usize,
    state: Ts,
    /// Start of the character data not yet emitted; text is emitted lazily so
    /// that a `<` or `&` that turns out to be literal stays part of its run.
    run: usize,
    /// Position of the `<` that began the markup being tokenized.
    lt: usize,
    out: VecDeque<Tok<'a>>,
    done: bool,
    /// The adjusted current node is not in the HTML namespace: `<![CDATA[` is
    /// then a CDATA section rather than a bogus comment.
    foreign: bool,
    // tag token being built
    is_end: bool,
    name_start: usize,
    name_end: usize,
    /// start of the attribute name being read
    attr_start: usize,
    /// start of the DOCTYPE name being read
    dt_name_start: usize,
    attrs: Vec<Attr<'a>>,
    cur: Option<Attr<'a>>,
    self_closing: bool,
    /// The name of the last start tag token emitted: the tag an RCDATA,
    /// RAWTEXT or script end tag has to match.
    last_start: (usize, usize),
    // comment token being built
    /// start of a bogus comment's data
    cstart: usize,
    /// the data of the comment token being built
    cbuf: String,
    // doctype token being built
    dt: Doctype,
    /// letters of the DOCTYPE's PUBLIC / SYSTEM keyword read so far
    keyword: [u8; 6],
    keyword_len: usize,
    /// start of the public or system identifier being read, and what came
    /// before a NUL in it
    id_start: usize,
    id_text: String,
}

impl<'a> Tokenizer<'a> {
    fn new(input: &'a str, state: Ts) -> Self {
        Tokenizer {
            input: input.as_bytes(),
            pos: 0,
            state,
            run: 0,
            lt: 0,
            out: VecDeque::new(),
            done: false,
            foreign: false,
            is_end: false,
            name_start: 0,
            name_end: 0,
            attr_start: 0,
            dt_name_start: 0,
            attrs: Vec::new(),
            cur: None,
            self_closing: false,
            last_start: (0, 0),
            cstart: 0,
            cbuf: String::new(),
            dt: Doctype::empty(),
            keyword: [0; 6],
            keyword_len: 0,
            id_start: 0,
            id_text: String::new(),
        }
    }

    fn slice(&self, a: usize, b: usize) -> &'a str {
        std::str::from_utf8(&self.input[a..b]).unwrap_or("")
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn eof(&mut self) {
        self.flush();
        self.done = true;
    }

    /// Emit the character data before `end`. `self.run` moves up to `end`.
    fn flush_to(&mut self, end: usize) {
        if end > self.run {
            let text = self.slice(self.run, end);
            self.out
                .push_back(Tok::Chars(Chars::new(Cow::Borrowed(text))));
        }
        self.run = self.run.max(end);
    }

    fn flush(&mut self) {
        let pos = self.pos;
        self.flush_to(pos);
    }

    /// A NUL in character data is U+FFFD.
    fn replacement(&mut self) {
        self.flush();
        self.out
            .push_back(Tok::Chars(Chars::new(Cow::Borrowed("\u{FFFD}"))));
        self.pos += 1;
        self.run = self.pos;
    }

    /// Try for a character reference at `self.pos` (a `&`). A `&` that starts
    /// none stays part of the current text run.
    fn reference(&mut self) {
        match reference_at(self.input, self.pos, false) {
            Some((text, end)) => {
                self.flush();
                self.out.push_back(Tok::Chars(Chars::new(text)));
                self.pos = end;
                self.run = end;
            }
            None => self.pos += 1,
        }
    }

    fn next_token(&mut self) -> Tok<'a> {
        loop {
            if let Some(t) = self.out.pop_front() {
                return t;
            }
            if self.done {
                return Tok::Eof;
            }
            match self.state {
                Ts::Data => self.st_data(),
                Ts::RcData => self.st_rcdata(),
                Ts::RawText => self.st_rawtext(),
                Ts::Plaintext => self.st_plaintext(),
                Ts::ScriptData
                | Ts::ScriptDataEscaped
                | Ts::ScriptDataDoubleEscaped
                | Ts::ScriptDataEscapedDash
                | Ts::ScriptDataEscapedDashDash
                | Ts::ScriptDataDoubleEscapedDash
                | Ts::ScriptDataDoubleEscapedDashDash => self.st_script(),
                Ts::Cdata => self.st_cdata(),
                Ts::BogusComment | Ts::BogusDoctype => self.st_bogus(),
                Ts::Comment => self.st_comment(),
                Ts::AttrValueDq | Ts::AttrValueSq | Ts::AttrValueUq => self.st_attr_value(),
                Ts::EndTagOpen
                | Ts::TagName
                | Ts::BeforeAttrName
                | Ts::AttrName
                | Ts::AfterAttrName
                | Ts::BeforeAttrValue
                | Ts::AfterAttrValueQuoted
                | Ts::SelfClosing => self.st_tag(),
                _ => self.step(),
            }
        }
    }

    fn st_data(&mut self) {
        let off = self.input[self.pos..]
            .iter()
            .position(|&b| b == b'<' || b == b'&' || b == 0);
        let Some(off) = off else {
            self.pos = self.input.len();
            self.eof();
            return;
        };
        self.pos += off;
        match self.input[self.pos] {
            b'<' => {
                self.lt = self.pos;
                self.pos += 1;
                self.state = Ts::TagOpen;
            }
            b'&' => self.reference(),
            // a NUL stays in the text: the tree builder decides what it is
            _ => self.pos += 1,
        }
    }

    /// Shared by RCDATA and RAWTEXT: text up to the next `<` (or `&` for
    /// RCDATA); `</tag` matching the element's own tag starts its end tag.
    fn st_rawtext_like(&mut self) {
        let amp = self.state == Ts::RcData;
        let off = self.input[self.pos..]
            .iter()
            .position(|&b| b == b'<' || b == 0 || (amp && b == b'&'));
        let Some(off) = off else {
            self.pos = self.input.len();
            self.eof();
            return;
        };
        self.pos += off;
        match self.input[self.pos] {
            b'<' => {
                self.lt = self.pos;
                self.pos += 1;
                self.match_end_tag();
            }
            b'&' => self.reference(),
            _ => self.replacement(),
        }
    }

    fn st_rcdata(&mut self) {
        self.st_rawtext_like();
    }

    fn st_rawtext(&mut self) {
        self.st_rawtext_like();
    }

    fn st_plaintext(&mut self) {
        let off = self.input[self.pos..].iter().position(|&b| b == 0);
        match off {
            None => {
                self.pos = self.input.len();
                self.eof();
            }
            Some(off) => {
                self.pos += off;
                self.replacement();
            }
        }
    }

    /// Whether `</` at `self.pos` begins the end tag matching the last start
    /// tag. On a match the rest of the tag is left to the regular tag states.
    fn match_end_tag(&mut self) -> bool {
        let (ns, ne) = self.last_start;
        if self.peek() != Some(b'/') || ns == ne {
            return false;
        }
        let name = &self.input[ns..ne];
        let mut i = self.pos + 1;
        let mut n = 0;
        while n < name.len() && i < self.input.len() && name[n].eq_ignore_ascii_case(&self.input[i])
        {
            i += 1;
            n += 1;
        }
        let terminator = matches!(
            self.input.get(i),
            Some(b'\t' | b'\n' | 0x0C | b' ' | b'/' | b'>')
        );
        if n != name.len() || !terminator {
            return false;
        }
        self.flush_to(self.lt);
        self.pos = i;
        self.is_end = true;
        self.name_start = i - n;
        self.name_end = i;
        self.attrs.clear();
        self.cur = None;
        self.self_closing = false;
        self.state = Ts::BeforeAttrName;
        true
    }

    fn st_cdata(&mut self) {
        let mut i = self.pos;
        loop {
            let off = self.input[i..].iter().position(|&b| b == b']' || b == 0);
            let Some(off) = off else {
                self.pos = self.input.len();
                self.eof();
                return;
            };
            i += off;
            if self.input[i] == 0 {
                self.pos = i;
                self.replacement();
                i += 1;
            } else if self.input[i..].starts_with(b"]]>") {
                self.pos = i;
                self.flush();
                self.pos = i + 3;
                self.run = self.pos;
                self.state = Ts::Data;
                return;
            } else {
                i += 1;
            }
        }
    }

    fn st_bogus(&mut self) {
        let end = self.input[self.pos..]
            .iter()
            .position(|&b| b == b'>')
            .map(|i| self.pos + i);
        let stop = end.unwrap_or(self.input.len());
        if self.state == Ts::BogusDoctype {
            self.pos = end.map_or(self.input.len(), |e| e + 1);
            self.dt.force_quirks = true;
            self.emit_doctype();
        } else {
            let mut data = self.slice(self.cstart, stop).to_string();
            if data.contains('\0') {
                data = data.replace('\0', "\u{FFFD}");
            }
            self.pos = end.map_or(self.input.len(), |e| e + 1);
            self.run = self.pos;
            self.state = Ts::Data;
            self.out.push_back(Tok::Comment(data));
        }
        if end.is_none() {
            self.done = true;
        }
    }

    /// Emit the comment token. The text before the `<` goes out first.
    fn emit_comment(&mut self) {
        let data = std::mem::take(&mut self.cbuf);
        self.flush_to(self.lt);
        self.run = self.pos;
        self.state = Ts::Data;
        self.out.push_back(Tok::Comment(data));
    }

    /// Comment state: a run of ordinary characters goes to the comment's data.
    fn st_comment(&mut self) {
        let start = self.pos;
        let off = self.input[self.pos..]
            .iter()
            .position(|&b| b == b'-' || b == b'<' || b == 0);
        let Some(off) = off else {
            self.pos = self.input.len();
            self.cbuf.push_str(self.slice(start, self.pos));
            self.emit_comment();
            self.done = true;
            return;
        };
        self.pos += off;
        self.cbuf.push_str(self.slice(start, self.pos));
        match self.input[self.pos] {
            b'-' => {
                self.pos += 1;
                self.state = Ts::CommentEndDash;
            }
            b'<' => {
                self.pos += 1;
                self.cbuf.push('<');
                self.state = Ts::CommentLt;
            }
            _ => {
                self.cbuf.push('\u{FFFD}');
                self.pos += 1;
            }
        }
    }

    // ---- tags

    fn start_tag_name(&mut self) {
        self.name_start = self.pos;
        self.pos += 1;
        self.state = Ts::TagName;
    }

    fn start_attr(&mut self) {
        self.finish_attr();
        self.attr_start = self.pos;
        self.state = Ts::AttrName;
    }

    fn finish_attr(&mut self) {
        let Some(attr) = self.cur.take() else {
            return;
        };
        if !self.attrs.iter().any(|a| a.name == attr.name) {
            self.attrs.push(attr);
        }
    }

    /// The `<...` being tokenized is cut short by the end of the input: it is
    /// dropped, the text before `<` is not.
    fn eof_in_tag(&mut self) {
        self.flush_to(self.lt);
        self.run = self.pos;
        self.is_end = false;
        self.cur = None;
        self.attrs.clear();
        self.state = Ts::Data;
        self.done = true;
    }

    /// The name between `start` and `end`, lowercased (a NUL in it is U+FFFD).
    fn lowercased(&self, start: usize, end: usize) -> Cow<'a, str> {
        let bytes = &self.input[start..end];
        if bytes.contains(&0) {
            let text: String = self
                .slice(start, end)
                .chars()
                .map(|c| if c == '\0' { '\u{FFFD}' } else { c })
                .collect();
            return Cow::Owned(text.to_ascii_lowercase());
        }
        match std::str::from_utf8(bytes) {
            Ok(s) if !s.bytes().any(|b| b.is_ascii_uppercase()) => Cow::Borrowed(s),
            _ => Cow::Owned(self.slice(start, end).to_ascii_lowercase()),
        }
    }

    fn emit_tag(&mut self) {
        self.finish_attr();
        self.flush_to(self.lt);
        let name = self.lowercased(self.name_start, self.name_end);
        let attrs = std::mem::take(&mut self.attrs);
        self.pos += 1;
        self.run = self.pos;
        self.state = Ts::Data;
        let tag = Tag {
            id: TagId::of(&name),
            name,
            attrs,
            self_closing: self.self_closing,
        };
        if self.is_end {
            self.is_end = false;
            self.out.push_back(Tok::End(tag));
        } else {
            self.last_start = (self.name_start, self.name_end);
            self.out.push_back(Tok::Start(tag));
        }
    }

    fn st_tag(&mut self) {
        loop {
            match self.state {
                Ts::EndTagOpen => match self.peek() {
                    None => self.eof(),
                    Some(b'>') => {
                        self.flush_to(self.lt);
                        self.run = self.pos + 1;
                        self.pos += 1;
                        self.state = Ts::Data;
                    }
                    Some(b) if b.is_ascii_alphabetic() => {
                        self.is_end = true;
                        self.start_tag_name();
                    }
                    Some(_) => {
                        self.flush_to(self.lt);
                        self.cstart = self.pos;
                        self.state = Ts::BogusComment;
                    }
                },
                Ts::TagName => {
                    while !matches!(
                        self.peek(),
                        None | Some(b'\t' | b'\n' | 0x0C | b' ' | b'/' | b'>')
                    ) {
                        self.pos += 1;
                    }
                    self.name_end = self.pos;
                    match self.peek() {
                        None => self.eof_in_tag(),
                        Some(b'\t' | b'\n' | 0x0C | b' ') => {
                            self.pos += 1;
                            self.state = Ts::BeforeAttrName;
                        }
                        Some(b'/') => {
                            self.pos += 1;
                            self.state = Ts::SelfClosing;
                        }
                        Some(b'>') => self.emit_tag(),
                        Some(_) => unreachable!(),
                    }
                }
                Ts::BeforeAttrName => match self.peek() {
                    None => self.eof_in_tag(),
                    Some(b'\t' | b'\n' | 0x0C | b' ') => self.pos += 1,
                    Some(b'/') => {
                        self.pos += 1;
                        self.state = Ts::SelfClosing;
                    }
                    Some(b'>') => self.emit_tag(),
                    Some(_) => self.start_attr(),
                },
                Ts::AttrName => {
                    while !matches!(
                        self.peek(),
                        None | Some(b'\t' | b'\n' | 0x0C | b' ' | b'/' | b'>' | b'=')
                    ) {
                        self.pos += 1;
                    }
                    let name = self.lowercased(self.attr_start, self.pos);
                    match &mut self.cur {
                        Some(attr) => attr.name = name,
                        None => {
                            self.cur = Some(Attr {
                                name,
                                value: Cow::Borrowed(""),
                            })
                        }
                    }
                    match self.peek() {
                        None => self.eof_in_tag(),
                        Some(b'=') => {
                            self.pos += 1;
                            self.state = Ts::BeforeAttrValue;
                        }
                        Some(_) => self.state = Ts::AfterAttrName,
                    }
                }
                Ts::AfterAttrName => match self.peek() {
                    None => self.eof_in_tag(),
                    Some(b'\t' | b'\n' | 0x0C | b' ') => self.pos += 1,
                    Some(b'/') => {
                        self.pos += 1;
                        self.state = Ts::SelfClosing;
                    }
                    Some(b'=') => {
                        self.pos += 1;
                        self.state = Ts::BeforeAttrValue;
                    }
                    Some(b'>') => self.emit_tag(),
                    Some(_) => self.start_attr(),
                },
                Ts::BeforeAttrValue => match self.peek() {
                    None => self.eof_in_tag(),
                    Some(b'\t' | b'\n' | 0x0C | b' ') => self.pos += 1,
                    Some(b'"') => {
                        self.pos += 1;
                        self.state = Ts::AttrValueDq;
                    }
                    Some(b'\'') => {
                        self.pos += 1;
                        self.state = Ts::AttrValueSq;
                    }
                    Some(b'>') => self.emit_tag(),
                    Some(_) => self.state = Ts::AttrValueUq,
                },
                Ts::AfterAttrValueQuoted => match self.peek() {
                    None => self.eof_in_tag(),
                    Some(b'\t' | b'\n' | 0x0C | b' ') => {
                        self.pos += 1;
                        self.state = Ts::BeforeAttrName;
                    }
                    Some(b'/') => {
                        self.pos += 1;
                        self.state = Ts::SelfClosing;
                    }
                    Some(b'>') => self.emit_tag(),
                    Some(_) => self.state = Ts::BeforeAttrName,
                },
                Ts::SelfClosing => match self.peek() {
                    None => self.eof_in_tag(),
                    Some(b'>') => {
                        self.self_closing = true;
                        self.emit_tag();
                    }
                    Some(_) => self.state = Ts::BeforeAttrName,
                },
                _ => return,
            }
            if self.done || !self.out.is_empty() {
                return;
            }
        }
    }

    fn st_attr_value(&mut self) {
        let quote = match self.state {
            Ts::AttrValueDq => Some(b'"'),
            Ts::AttrValueSq => Some(b'\''),
            _ => None,
        };
        let mut start = self.pos;
        let mut buf = String::new();
        let stop = |&b: &u8| {
            b == b'&'
                || b == 0
                || Some(b) == quote
                || (quote.is_none() && (is_ws_byte(b) || b == b'>'))
        };
        loop {
            let off = self.input[self.pos..].iter().position(stop);
            let Some(off) = off else {
                self.pos = self.input.len();
                self.store_value(start, &mut buf);
                self.eof_in_tag();
                return;
            };
            self.pos += off;
            match self.input[self.pos] {
                // the closing quote ends the value
                b if Some(b) == quote => {
                    self.store_value(start, &mut buf);
                    self.pos += 1;
                    self.state = Ts::AfterAttrValueQuoted;
                    return;
                }
                b'&' => match reference_at(self.input, self.pos, true) {
                    Some((text, end)) => {
                        buf.push_str(self.slice(start, self.pos));
                        buf.push_str(&text);
                        self.pos = end;
                        start = self.pos;
                    }
                    None => self.pos += 1,
                },
                0 => {
                    buf.push_str(self.slice(start, self.pos));
                    buf.push('\u{FFFD}');
                    self.pos += 1;
                    start = self.pos;
                }
                // unquoted: whitespace or `>` ends the value, which is
                // reconsumed by the next state
                _ => {
                    self.store_value(start, &mut buf);
                    self.state = Ts::BeforeAttrName;
                    return;
                }
            }
        }
    }

    /// Store the attribute value read since `start`, with `buf` holding what
    /// came before it.
    fn store_value(&mut self, start: usize, buf: &mut String) {
        let value = if buf.is_empty() {
            Cow::Borrowed(self.slice(start, self.pos))
        } else {
            buf.push_str(self.slice(start, self.pos));
            Cow::Owned(std::mem::take(buf))
        };
        match &mut self.cur {
            Some(attr) => attr.value = value,
            None => {
                self.cur = Some(Attr {
                    name: Cow::Borrowed(""),
                    value,
                })
            }
        }
    }

    /// The `<`...`>` (or `<!...`) being tokenized is a bogus comment: emit the
    /// text before `<` and start the comment's data here.
    fn begin_bogus(&mut self) {
        self.flush_to(self.lt);
        self.cstart = self.pos;
        self.state = Ts::BogusComment;
    }

    fn emit_doctype(&mut self) {
        self.run = self.pos;
        self.state = Ts::Data;
        self.out.push_back(Tok::Doctype(std::mem::replace(
            &mut self.dt,
            Doctype::empty(),
        )));
    }

    fn begin_id(&mut self, quote: u8) {
        self.pos += 1;
        self.id_start = self.pos;
        self.id_text.clear();
        self.state = match (
            matches!(
                self.state,
                Ts::BeforeDoctypeKeyword | Ts::BeforeDoctypePublicId
            ),
            quote,
        ) {
            (true, b'"') => Ts::DoctypePublicIdDq,
            (true, _) => Ts::DoctypePublicIdSq,
            (false, b'"') => Ts::DoctypeSystemIdDq,
            (false, _) => Ts::DoctypeSystemIdSq,
        };
    }

    /// Store the identifier read since `id_start` (with `id_text` holding what
    /// came before a NUL in it) as the public or the system identifier.
    fn store_id(&mut self, public: bool) {
        let mut text = std::mem::take(&mut self.id_text);
        text.push_str(self.slice(self.id_start, self.pos));
        if public {
            self.dt.public_id = text;
        } else {
            self.dt.system_id = text;
        }
    }

    fn doctype_eof(&mut self) {
        self.dt.force_quirks = true;
        self.emit_doctype();
        self.done = true;
    }

    /// The rest of the DOCTYPE is garbage: it is read past without effect.
    fn bogus_doctype(&mut self) {
        self.dt.force_quirks = true;
        self.state = Ts::BogusDoctype;
    }

    fn step(&mut self) {
        match self.state {
            Ts::TagOpen => match self.peek() {
                None => self.eof(),
                Some(b'!') => {
                    self.pos += 1;
                    self.state = Ts::MarkupDecl;
                }
                Some(b'/') => {
                    self.pos += 1;
                    self.state = Ts::EndTagOpen;
                }
                Some(b) if b.is_ascii_alphabetic() => {
                    self.is_end = false;
                    self.self_closing = false;
                    self.cur = None;
                    self.attrs.clear();
                    self.start_tag_name();
                }
                Some(b'?') => self.begin_bogus(),
                Some(_) => self.state = Ts::Data,
            },
            Ts::MarkupDecl => {
                let rest = &self.input[self.pos..];
                if rest.starts_with(b"--") {
                    self.pos += 2;
                    self.cbuf.clear();
                    self.state = Ts::CommentStart;
                } else if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"doctype") {
                    self.pos += 7;
                    self.dt = Doctype::empty();
                    self.state = Ts::Doctype;
                } else if rest.starts_with(b"[CDATA[") && self.foreign {
                    self.pos += 7;
                    self.flush_to(self.lt);
                    self.run = self.pos;
                    self.state = Ts::Cdata;
                } else {
                    self.begin_bogus();
                }
            }
            // ---- comments
            Ts::CommentStart => match self.peek() {
                None => {
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.state = Ts::CommentStartDash;
                }
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_comment();
                }
                Some(_) => self.state = Ts::Comment,
            },
            Ts::CommentStartDash => match self.peek() {
                None => {
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.state = Ts::CommentEnd;
                }
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_comment();
                }
                Some(_) => {
                    self.cbuf.push('-');
                    self.state = Ts::Comment;
                }
            },
            Ts::CommentLt => match self.peek() {
                None => {
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'!') => {
                    self.pos += 1;
                    self.state = Ts::CommentLtBang;
                }
                Some(b'<') => {
                    self.pos += 1;
                    self.cbuf.push('<');
                }
                Some(_) => self.state = Ts::Comment,
            },
            Ts::CommentLtBang => match self.peek() {
                None => {
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.state = Ts::CommentLtBangDash;
                }
                Some(_) => self.state = Ts::Comment,
            },
            Ts::CommentLtBangDash => match self.peek() {
                None => {
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.state = Ts::CommentLtBangDashDash;
                }
                Some(_) => self.state = Ts::CommentEndDash,
            },
            Ts::CommentLtBangDashDash => self.state = Ts::CommentEnd,
            Ts::CommentEndDash => match self.peek() {
                None => {
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.state = Ts::CommentEnd;
                }
                Some(_) => {
                    self.cbuf.push('-');
                    self.state = Ts::Comment;
                }
            },
            Ts::CommentEnd => match self.peek() {
                None => {
                    self.cbuf.push_str("--");
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_comment();
                }
                Some(b'!') => {
                    self.pos += 1;
                    self.state = Ts::CommentEndBang;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.cbuf.push('-');
                }
                Some(_) => {
                    self.cbuf.push_str("--");
                    self.state = Ts::Comment;
                }
            },
            Ts::CommentEndBang => match self.peek() {
                None => {
                    self.cbuf.push_str("--!");
                    self.emit_comment();
                    self.done = true;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.cbuf.push_str("--!");
                    self.state = Ts::CommentEndDash;
                }
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_comment();
                }
                Some(_) => {
                    self.cbuf.push_str("--!");
                    self.state = Ts::Comment;
                }
            },
            // ---- DOCTYPE
            Ts::Doctype => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.dt.force_quirks = true;
                    self.emit_doctype();
                }
                Some(_) => self.state = Ts::BeforeDoctypeName,
            },
            Ts::BeforeDoctypeName => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.dt.force_quirks = true;
                    self.emit_doctype();
                }
                Some(b) if is_ws_byte(b) => self.pos += 1,
                Some(_) => {
                    self.dt_name_start = self.pos;
                    self.state = Ts::DoctypeName;
                }
            },
            Ts::DoctypeName => {
                while !matches!(self.peek(), None | Some(b'\t' | b'\n' | 0x0C | b' ' | b'>')) {
                    self.pos += 1;
                }
                self.dt.name = self.lowercased(self.dt_name_start, self.pos).into_owned();
                match self.peek() {
                    None => self.doctype_eof(),
                    Some(b'>') => {
                        self.pos += 1;
                        self.emit_doctype();
                    }
                    // the whitespace itself is left to the next state
                    Some(_) => self.state = Ts::AfterDoctypeName,
                }
            }
            Ts::AfterDoctypeName => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_doctype();
                }
                Some(b) if is_ws_byte(b) => {
                    self.pos += 1;
                    self.state = Ts::BeforeDoctypeKeyword;
                }
                Some(_) => self.bogus_doctype(),
            },
            Ts::BeforeDoctypeKeyword => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.dt.force_quirks = true;
                    self.emit_doctype();
                }
                Some(b) if is_ws_byte(b) => self.pos += 1,
                Some(b @ (b'"' | b'\'')) => self.begin_id(b),
                Some(b) if b.is_ascii_alphabetic() => {
                    self.keyword_len = 0;
                    self.state = Ts::DoctypeKeyword;
                }
                Some(_) => self.bogus_doctype(),
            },
            Ts::DoctypeKeyword => match self.peek() {
                None => self.doctype_eof(),
                Some(b) if b.is_ascii_alphabetic() => {
                    self.keyword[self.keyword_len] = b.to_ascii_lowercase();
                    self.keyword_len += 1;
                    self.pos += 1;
                    if self.keyword_len == 6 {
                        self.state = match &self.keyword {
                            b"public" => Ts::BeforeDoctypePublicId,
                            b"system" => Ts::BeforeDoctypeSystemId,
                            _ => return self.bogus_doctype(),
                        };
                    }
                }
                Some(_) => self.bogus_doctype(),
            },
            Ts::BeforeDoctypePublicId | Ts::BeforeDoctypeSystemId => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.dt.force_quirks = true;
                    self.emit_doctype();
                }
                Some(b) if is_ws_byte(b) => self.pos += 1,
                Some(b @ (b'"' | b'\'')) => self.begin_id(b),
                Some(_) => self.bogus_doctype(),
            },
            Ts::DoctypePublicIdDq
            | Ts::DoctypePublicIdSq
            | Ts::DoctypeSystemIdDq
            | Ts::DoctypeSystemIdSq => {
                let public = matches!(self.state, Ts::DoctypePublicIdDq | Ts::DoctypePublicIdSq);
                let quote = if matches!(self.state, Ts::DoctypePublicIdDq | Ts::DoctypeSystemIdDq) {
                    b'"'
                } else {
                    b'\''
                };
                let off = self.input[self.pos..]
                    .iter()
                    .position(|&b| b == quote || b == b'>' || b == 0);
                let Some(off) = off else {
                    self.pos = self.input.len();
                    self.store_id(public);
                    self.doctype_eof();
                    return;
                };
                self.pos += off;
                match self.input[self.pos] {
                    b if b == quote => {
                        self.store_id(public);
                        self.pos += 1;
                        self.state = if public {
                            Ts::AfterDoctypePublicId
                        } else {
                            Ts::AfterDoctypeSystemId
                        };
                    }
                    0 => {
                        self.id_text.push_str(self.slice(self.id_start, self.pos));
                        self.id_text.push('\u{FFFD}');
                        self.pos += 1;
                        self.id_start = self.pos;
                    }
                    _ => {
                        self.store_id(public);
                        self.pos += 1;
                        self.dt.force_quirks = true;
                        self.emit_doctype();
                    }
                }
            }
            Ts::AfterDoctypePublicId => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_doctype();
                }
                Some(b) if is_ws_byte(b) => {
                    self.pos += 1;
                    self.state = Ts::BetweenDoctypeIds;
                }
                Some(b @ (b'"' | b'\'')) => self.begin_id(b),
                Some(b) if b.is_ascii_alphabetic() => {
                    self.keyword_len = 0;
                    self.state = Ts::DoctypeKeyword;
                }
                Some(_) => self.bogus_doctype(),
            },
            Ts::BetweenDoctypeIds => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_doctype();
                }
                Some(b) if is_ws_byte(b) => self.pos += 1,
                Some(b @ (b'"' | b'\'')) => self.begin_id(b),
                Some(b) if b.is_ascii_alphabetic() => {
                    self.keyword_len = 0;
                    self.state = Ts::DoctypeKeyword;
                }
                Some(_) => self.bogus_doctype(),
            },
            Ts::AfterDoctypeSystemId => match self.peek() {
                None => self.doctype_eof(),
                Some(b'>') => {
                    self.pos += 1;
                    self.emit_doctype();
                }
                Some(b) if is_ws_byte(b) => self.pos += 1,
                Some(_) => self.bogus_doctype(),
            },
            _ => {}
        }
    }

    // ---- script data

    fn st_script(&mut self) {
        if matches!(
            self.state,
            Ts::ScriptDataEscapedDash
                | Ts::ScriptDataEscapedDashDash
                | Ts::ScriptDataDoubleEscapedDash
                | Ts::ScriptDataDoubleEscapedDashDash
        ) && self.script_dash()
        {
            return;
        }
        loop {
            let double = self.state == Ts::ScriptDataDoubleEscaped;
            let dashes = self.state != Ts::ScriptData;
            let off = self.input[self.pos..]
                .iter()
                .position(|&b| b == b'<' || b == 0 || (dashes && b == b'-'));
            let Some(off) = off else {
                self.pos = self.input.len();
                self.eof();
                return;
            };
            self.pos += off;
            match self.input[self.pos] {
                b'<' => {
                    self.lt = self.pos;
                    self.pos += 1;
                    if self.script_lt() {
                        return;
                    }
                }
                0 => self.replacement(),
                _ => {
                    self.pos += 1;
                    self.state = if double {
                        Ts::ScriptDataDoubleEscapedDash
                    } else {
                        Ts::ScriptDataEscapedDash
                    };
                    if self.script_dash() {
                        return;
                    }
                }
            }
        }
    }

    /// Just past a `<` in script data. True if the element's end tag follows
    /// (its tokenization is then left to the tag states).
    fn script_lt(&mut self) -> bool {
        match self.state {
            Ts::ScriptData => match self.peek() {
                Some(b'/') => self.match_end_tag(),
                Some(b'!') => {
                    self.pos += 1;
                    self.escape_start();
                    false
                }
                _ => false,
            },
            Ts::ScriptDataEscaped => match self.peek() {
                Some(b'/') => self.match_end_tag(),
                Some(b) if b.is_ascii_alphabetic() => {
                    self.escape_word(true);
                    false
                }
                _ => false,
            },
            _ => {
                if self.peek() == Some(b'/') {
                    self.pos += 1;
                    self.escape_word(false);
                }
                false
            }
        }
    }

    /// Just past `<!`: a `<!--` starts escaped script data.
    fn escape_start(&mut self) {
        if self.peek() == Some(b'-') {
            self.pos += 1;
            if self.peek() == Some(b'-') {
                self.pos += 1;
                self.state = Ts::ScriptDataEscapedDashDash;
                self.script_dash();
            } else {
                self.state = Ts::ScriptData;
            }
        } else {
            self.state = Ts::ScriptData;
        }
    }

    /// The word after `<` (`start`) or `</` (not `start`) in escaped script
    /// data: `<script` double-escapes when it is "script", `</script` ends the
    /// double escaping when it is.
    fn escape_word(&mut self, start: bool) {
        let mut word = [0u8; 6];
        let mut len = 0;
        let mut overflow = false;
        while let Some(b) = self.peek() {
            if !b.is_ascii_alphabetic() {
                break;
            }
            if len == word.len() {
                overflow = true;
            } else {
                word[len] = b.to_ascii_lowercase();
                len += 1;
            }
            self.pos += 1;
        }
        let is_script = !overflow && &word[..len] == b"script";
        if matches!(self.peek(), Some(b'\t' | b'\n' | 0x0C | b' ' | b'/' | b'>')) {
            self.pos += 1;
            self.state = if is_script == start {
                Ts::ScriptDataDoubleEscaped
            } else {
                Ts::ScriptDataEscaped
            };
        } else {
            self.state = Ts::ScriptDataEscaped;
        }
    }

    /// Just past a `-` in (double) escaped script data: the dash states. True
    /// when a token was emitted or the input ended.
    fn script_dash(&mut self) -> bool {
        loop {
            let double = matches!(
                self.state,
                Ts::ScriptDataDoubleEscapedDash | Ts::ScriptDataDoubleEscapedDashDash
            );
            let dash_dash = matches!(
                self.state,
                Ts::ScriptDataEscapedDashDash | Ts::ScriptDataDoubleEscapedDashDash
            );
            let main = if double {
                Ts::ScriptDataDoubleEscaped
            } else {
                Ts::ScriptDataEscaped
            };
            match self.peek() {
                None => {
                    self.eof();
                    return true;
                }
                Some(b'-') => {
                    self.pos += 1;
                    self.state = if double {
                        Ts::ScriptDataDoubleEscapedDashDash
                    } else {
                        Ts::ScriptDataEscapedDashDash
                    };
                }
                Some(b'<') => {
                    self.pos += 1;
                    self.lt = self.pos - 1;
                    self.state = main;
                    return self.script_lt();
                }
                Some(b'>') if dash_dash => {
                    self.pos += 1;
                    self.state = Ts::ScriptData;
                    return false;
                }
                Some(0) => {
                    self.replacement();
                    self.state = main;
                    return false;
                }
                Some(_) => {
                    self.pos += 1;
                    self.state = main;
                    return false;
                }
            }
        }
    }
}

// ------------------------------------------------------------- tree builder

/// Maximum number of nested elements. Consumers recurse over the tree, so the
/// builder refuses to nest deeper: a start tag past the limit is dropped along
/// with its end tag, and the rest of the document is unaffected.
pub const MAX_DEPTH: usize = 512;

/// The namespace an element was created in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ns {
    Html,
    Svg,
    MathMl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    InHeadNoscript,
    AfterHead,
    InBody,
    Text,
    InTable,
    InTableText,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    InSelect,
    InSelectInTable,
    InTemplate,
    AfterBody,
    InFrameset,
    AfterFrameset,
    AfterAfterBody,
    AfterAfterFrameset,
}

/// What a token handler returns to the driver.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Done,
    /// The insertion mode (or stack) changed: dispatch the token again.
    Reprocess,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
    Select,
}

/// An element on the stack of open elements.
struct Open {
    node: NodeRef,
    ns: Ns,
    tag: TagId,
    name: Box<str>,
    /// The element is on the list of active formatting elements.
    in_afe: bool,
}

/// The list of active formatting elements.
enum Afe {
    Marker,
    Elem {
        node: NodeRef,
        tag: TagId,
        on_stack: bool,
    },
}

/// The context element of fragment parsing.
struct Context {
    node: NodeRef,
    tag: TagId,
    ns: Ns,
}

struct Builder<'a> {
    tok: Tokenizer<'a>,
    document: Option<NodeRef>,
    stack: Vec<Open>,
    mode: Mode,
    /// The insertion mode to return to when a text element closes, and
    /// whether that element was actually inserted.
    text_mode: Mode,
    text_open: bool,
    text_tag: TagId,
    /// The insertion mode before "in table text", and the characters it holds.
    table_text_mode: Mode,
    pending: Vec<Chars<'a>>,
    /// Insert (foster parent) before a `table`, `tbody`, `tfoot`, `thead` or
    /// `tr` instead of into it.
    foster: bool,
    frameset_ok: bool,
    /// The next token goes through the HTML rules even in foreign content.
    force_html: bool,
    /// The next character token loses a leading newline (`<pre>`, `<textarea>`).
    skip_lf: bool,
    head: Option<NodeRef>,
    body: Option<NodeRef>,
    form: Option<NodeRef>,
    afe: Vec<Afe>,
    template_modes: Vec<Mode>,
    doctype_seen: bool,
    quirks: bool,
    context: Option<Context>,
    /// Start tags dropped for nesting past the depth limit, innermost last.
    dropped: Vec<(TagId, Box<str>)>,
    /// How deep the stack of open elements may grow: `MAX_DEPTH` for a
    /// document (its `html` element is the first level), one more for a
    /// fragment, whose root is not part of the fragment.
    depth_limit: usize,
    /// A `frameset` element was created: the document gets no `body`.
    frameset: bool,
}

fn parent_of(node: &NodeRef) -> Option<NodeRef> {
    node.borrow().parent.as_ref().and_then(|w| w.upgrade())
}

fn is_text(node: &NodeRef) -> bool {
    matches!(node.borrow().kind, NodeKind::Text(_))
}

fn node_attr(node: &NodeRef, name: &str) -> Option<String> {
    if let NodeKind::Element(e) = &node.borrow().kind {
        return e.attr(name).map(str::to_string);
    }
    None
}

fn owned_attrs(attrs: &[Attr<'_>]) -> Vec<(String, String)> {
    attrs
        .iter()
        .map(|a| (a.name.to_string(), a.value.to_string()))
        .collect()
}

fn clone_element_data(node: &NodeRef) -> ElementData {
    match &node.borrow().kind {
        NodeKind::Element(e) => e.clone(),
        _ => ElementData::new(""),
    }
}

/// Attributes of an explicit `<html>`/`<head>`/`<body>` tag land on the
/// element the builder already implied; an attribute already set is kept.
fn merge_attributes(el: &NodeRef, attrs: &[Attr<'_>]) {
    let mut node = el.borrow_mut();
    let NodeKind::Element(e) = &mut node.kind else {
        return;
    };
    for attr in attrs {
        if e.attr(&attr.name).is_none() {
            e.attributes
                .push((attr.name.to_string(), attr.value.to_string()));
        }
    }
}

/// Insert `node` into `parent` just before `before`.
fn insert_before(parent: &NodeRef, before: &NodeRef, node: &NodeRef) {
    node.borrow_mut().parent = Some(Rc::downgrade(parent));
    let mut p = parent.borrow_mut();
    let index = p
        .children
        .iter()
        .position(|c| Rc::ptr_eq(c, before))
        .unwrap_or(p.children.len());
    p.children.insert(index, node.clone());
}

/// Insert character data at `index` in `parent`, joining the text node before
/// it when there is one.
fn insert_text_at(parent: &NodeRef, index: usize, text: &str) {
    // join the text node before, when there is one
    if index > 0 {
        let prev = parent.borrow().children.get(index - 1).cloned();
        if let Some(prev) = prev.filter(is_text) {
            if let NodeKind::Text(t) = &mut prev.borrow_mut().kind {
                t.push_str(text);
                return;
            }
        }
    }
    let node = Node::text(text);
    node.borrow_mut().parent = Some(Rc::downgrade(parent));
    parent.borrow_mut().children.insert(index, node);
}

/// Make `child` the last child of `parent`, detaching it from its old parent.
fn reparent(parent: &NodeRef, child: &NodeRef) {
    append_child(parent, child.clone());
}

/// SVG tag names that keep their camel case.
const SVG_TAG_NAMES: &[(&str, &str)] = &[
    ("altglyph", "altGlyph"),
    ("altglyphdef", "altGlyphDef"),
    ("altglyphitem", "altGlyphItem"),
    ("animatecolor", "animateColor"),
    ("animatemotion", "animateMotion"),
    ("animatetransform", "animateTransform"),
    ("clippath", "clipPath"),
    ("feblend", "feBlend"),
    ("fecolormatrix", "feColorMatrix"),
    ("fecomponenttransfer", "feComponentTransfer"),
    ("fecomposite", "feComposite"),
    ("feconvolvematrix", "feConvolveMatrix"),
    ("fediffuselighting", "feDiffuseLighting"),
    ("fedisplacementmap", "feDisplacementMap"),
    ("fedistantlight", "feDistantLight"),
    ("fedropshadow", "feDropShadow"),
    ("feflood", "feFlood"),
    ("fefunca", "feFuncA"),
    ("fefuncb", "feFuncB"),
    ("fefuncg", "feFuncG"),
    ("fefuncr", "feFuncR"),
    ("fegaussianblur", "feGaussianBlur"),
    ("feimage", "feImage"),
    ("femerge", "feMerge"),
    ("femergenode", "feMergeNode"),
    ("femorphology", "feMorphology"),
    ("feoffset", "feOffset"),
    ("fepointlight", "fePointLight"),
    ("fespecularlighting", "feSpecularLighting"),
    ("fespotlight", "feSpotLight"),
    ("fetile", "feTile"),
    ("feturbulence", "feTurbulence"),
    ("foreignobject", "foreignObject"),
    ("glyphref", "glyphRef"),
    ("lineargradient", "linearGradient"),
    ("radialgradient", "radialGradient"),
    ("textpath", "textPath"),
];

/// SVG attribute names that keep their camel case.
const SVG_ATTR_NAMES: &[(&str, &str)] = &[
    ("attributename", "attributeName"),
    ("attributetype", "attributeType"),
    ("basefrequency", "baseFrequency"),
    ("baseprofile", "baseProfile"),
    ("calcmode", "calcMode"),
    ("clippathunits", "clipPathUnits"),
    ("contentscripttype", "contentScriptType"),
    ("contentstyletype", "contentStyleType"),
    ("diffuseconstant", "diffuseConstant"),
    ("edgemode", "edgeMode"),
    ("externalresourcesrequired", "externalResourcesRequired"),
    ("filterres", "filterRes"),
    ("filterunits", "filterUnits"),
    ("glyphref", "glyphRef"),
    ("gradienttransform", "gradientTransform"),
    ("gradientunits", "gradientUnits"),
    ("kernelmatrix", "kernelMatrix"),
    ("kernelunitlength", "kernelUnitLength"),
    ("keypoints", "keyPoints"),
    ("keysplines", "keySplines"),
    ("keytimes", "keyTimes"),
    ("lengthadjust", "lengthAdjust"),
    ("limitingconeangle", "limitingConeAngle"),
    ("markerheight", "markerHeight"),
    ("markerunits", "markerUnits"),
    ("markerwidth", "markerWidth"),
    ("maskcontentunits", "maskContentUnits"),
    ("maskunits", "maskUnits"),
    ("numoctaves", "numOctaves"),
    ("pathlength", "pathLength"),
    ("patterncontentunits", "patternContentUnits"),
    ("patterntransform", "patternTransform"),
    ("patternunits", "patternUnits"),
    ("pointsatx", "pointsAtX"),
    ("pointsaty", "pointsAtY"),
    ("pointsatz", "pointsAtZ"),
    ("preservealpha", "preserveAlpha"),
    ("preserveaspectratio", "preserveAspectRatio"),
    ("primitiveunits", "primitiveUnits"),
    ("refx", "refX"),
    ("refy", "refY"),
    ("repeatcount", "repeatCount"),
    ("repeatdur", "repeatDur"),
    ("requiredextensions", "requiredExtensions"),
    ("requiredfeatures", "requiredFeatures"),
    ("specularconstant", "specularConstant"),
    ("specularexponent", "specularExponent"),
    ("spreadmethod", "spreadMethod"),
    ("startoffset", "startOffset"),
    ("stddeviation", "stdDeviation"),
    ("stitchtiles", "stitchTiles"),
    ("surfacescale", "surfaceScale"),
    ("systemlanguage", "systemLanguage"),
    ("tablevalues", "tableValues"),
    ("targetx", "targetX"),
    ("targety", "targetY"),
    ("textlength", "textLength"),
    ("viewbox", "viewBox"),
    ("viewtarget", "viewTarget"),
    ("xchannelselector", "xChannelSelector"),
    ("ychannelselector", "yChannelSelector"),
    ("zoomandpan", "zoomAndPan"),
];

/// The name a tag gets in the SVG namespace.
pub fn svg_tag_name(name: &str) -> &str {
    SVG_TAG_NAMES
        .iter()
        .find(|(from, _)| *from == name)
        .map_or(name, |(_, to)| *to)
}

/// The name an attribute gets on an SVG element.
pub fn svg_attr_name(name: &str) -> &str {
    SVG_ATTR_NAMES
        .iter()
        .find(|(from, _)| *from == name)
        .map_or(name, |(_, to)| *to)
}

/// A MathML `annotation-xml` element is an HTML integration point when its
/// `encoding` says its content is HTML or XHTML.
fn annotation_xml_is_html(node: &NodeRef) -> bool {
    node_attr(node, "encoding").is_some_and(|v| {
        v.eq_ignore_ascii_case("text/html") || v.eq_ignore_ascii_case("application/xhtml+xml")
    })
}

fn is_mathml_text_integration_point(tag: TagId, ns: Ns) -> bool {
    ns == Ns::MathMl
        && matches!(
            tag,
            TagId::mi | TagId::mo | TagId::mn | TagId::ms | TagId::mtext
        )
}

fn is_html_integration_point(node: &NodeRef, tag: TagId, ns: Ns) -> bool {
    match ns {
        Ns::Svg => matches!(tag, TagId::foreignobject | TagId::desc | TagId::title),
        Ns::MathMl => tag == TagId::annotation_xml && annotation_xml_is_html(node),
        Ns::Html => false,
    }
}

/// Whether an element with this tag name is one of those that leave foreign
/// content (SVG/MathML) for HTML rules.
fn breaks_out(tag: TagId, font_attrs: bool) -> bool {
    match tag {
        TagId::b
        | TagId::big
        | TagId::blockquote
        | TagId::body
        | TagId::br
        | TagId::center
        | TagId::code
        | TagId::dd
        | TagId::div
        | TagId::dl
        | TagId::dt
        | TagId::em
        | TagId::embed
        | TagId::h1
        | TagId::h2
        | TagId::h3
        | TagId::h4
        | TagId::h5
        | TagId::h6
        | TagId::head
        | TagId::hr
        | TagId::i
        | TagId::img
        | TagId::li
        | TagId::listing
        | TagId::menu
        | TagId::meta
        | TagId::nobr
        | TagId::ol
        | TagId::p
        | TagId::pre
        | TagId::ruby
        | TagId::s
        | TagId::small
        | TagId::span
        | TagId::strong
        | TagId::strike
        | TagId::sub
        | TagId::sup
        | TagId::table
        | TagId::tt
        | TagId::u
        | TagId::ul
        | TagId::var => true,
        TagId::font => font_attrs,
        _ => false,
    }
}

/// Start tags that leave foreign content (SVG/MathML) for HTML rules.
fn breaks_out_of_foreign(t: &Tag<'_>) -> bool {
    breaks_out(
        t.id,
        t.attr("color").is_some() || t.attr("face").is_some() || t.attr("size").is_some(),
    )
}

impl<'a> Builder<'a> {
    fn new(tok: Tokenizer<'a>, document: Option<NodeRef>) -> Self {
        Builder {
            tok,
            document,
            stack: Vec::new(),
            mode: Mode::Initial,
            // a document's root `html` element counts towards the depth
            depth_limit: MAX_DEPTH,
            frameset: false,
            text_mode: Mode::InBody,
            text_open: false,
            text_tag: TagId::Other,
            table_text_mode: Mode::InTable,
            pending: Vec::new(),
            foster: false,
            frameset_ok: true,
            force_html: false,
            skip_lf: false,
            head: None,
            body: None,
            form: None,
            afe: Vec::new(),
            template_modes: Vec::new(),
            doctype_seen: false,
            quirks: true,
            context: None,
            dropped: Vec::new(),
        }
    }

    /// A parser for the HTML fragment algorithm: the root `html` element is the
    /// only open element, and the context element decides the insertion mode
    /// and the tokenizer state.
    fn for_fragment(tok: Tokenizer<'a>, context: Context) -> Self {
        let mut builder = Builder::new(tok, None);
        builder.quirks = false;
        builder.depth_limit += 1;
        builder.tok.foreign = context.ns != Ns::Html;
        builder.context = Some(context);
        builder.stack.push(Open {
            node: Node::element("html"),
            ns: Ns::Html,
            tag: TagId::html,
            name: "".into(),
            in_afe: false,
        });
        if builder
            .context
            .as_ref()
            .is_some_and(|c| c.tag == TagId::template)
        {
            builder.template_modes.push(Mode::InTemplate);
        }
        builder.reset_insertion_mode();
        builder.tok.state = match builder.context.as_ref().map(|c| c.tag) {
            Some(TagId::title | TagId::textarea) => Ts::RcData,
            Some(TagId::style | TagId::xmp | TagId::iframe | TagId::noembed | TagId::noframes) => {
                Ts::RawText
            }
            Some(TagId::script) => Ts::ScriptData,
            Some(TagId::plaintext) => Ts::Plaintext,
            _ => Ts::Data,
        };
        builder
    }

    fn run(&mut self) {
        loop {
            let tok = self.tok.next_token();
            let eof = matches!(tok, Tok::Eof);
            self.process(tok);
            if eof {
                break;
            }
            // the tokenizer looks at this before the next token: `<![CDATA[`
            // in a just-opened `svg` is already a CDATA section
            self.tok.foreign = self.adjusted_ns() != Ns::Html;
        }
        self.complete_document();
    }

    fn top(&self) -> &Open {
        self.stack.last().expect("stack never empty")
    }

    fn top_tag(&self) -> TagId {
        self.top().tag
    }

    fn top_is_table_section(&self) -> bool {
        let top = self.top();
        top.ns == Ns::Html && is_table_section(top.tag)
    }

    /// The current node, or — in fragment parsing, while the root is the only
    /// open element — the context element. None while a document has no
    /// `html` element yet (the insertion point is the Document).
    fn adjusted(&self) -> Option<Adjusted<'_>> {
        match (&self.context, self.stack.last()) {
            (Some(c), Some(_)) if self.stack.len() == 1 => Some(Adjusted::Context(c)),
            (_, Some(top)) => Some(Adjusted::Open(top)),
            (_, None) => None,
        }
    }

    fn adjusted_ns(&self) -> Ns {
        self.adjusted().map_or(Ns::Html, |adjusted| adjusted.ns())
    }

    /// The root `html` element of a document, the root of a fragment.
    fn root_node(&self) -> Option<NodeRef> {
        self.stack.first().map(|o| o.node.clone())
    }

    // ---- driver

    fn process(&mut self, tok: Tok<'a>) {
        let mut tok = tok;
        // set when a token leaves foreign content: the rest of its processing
        // follows the HTML rules whatever the current node is
        self.force_html = false;
        loop {
            if let Tok::End(t) = &tok {
                if self.end_tag_is_dropped(t) {
                    return;
                }
            }
            match &mut tok {
                Tok::Chars(c) => {
                    if self.skip_lf {
                        self.skip_lf = false;
                        let stripped: Option<Cow<'a, str>> = match &c.text {
                            Cow::Borrowed(s) => s.strip_prefix('\n').map(Cow::Borrowed),
                            Cow::Owned(s) => {
                                s.strip_prefix('\n').map(|r| Cow::Owned(r.to_string()))
                            }
                        };
                        if let Some(rest) = stripped {
                            c.text = rest;
                        }
                        if c.text.is_empty() {
                            return;
                        }
                    }
                }
                Tok::Eof => {}
                _ => self.skip_lf = false,
            }
            // The spec's character tokens hold one character; where a mode
            // treats whitespace on its own, a mixed token is split so that its
            // leading whitespace gets that treatment and the rest the other.
            if let Tok::Chars(c) = &mut tok {
                let ws = c.text.bytes().take_while(|b| is_ws_byte(*b)).count();
                if ws > 0 && !c.ws_only && self.splits_whitespace() {
                    let whitespace = c.text[..ws].to_string();
                    let rest = match &c.text {
                        Cow::Borrowed(s) => Cow::Borrowed(&s[ws..]),
                        Cow::Owned(s) => Cow::Owned(s[ws..].to_string()),
                    };
                    if !matches!(
                        self.mode,
                        Mode::Initial | Mode::BeforeHtml | Mode::BeforeHead
                    ) {
                        self.insert_characters(&whitespace);
                    }
                    c.text = rest;
                    c.ws_only = false;
                }
            }
            if matches!(tok, Tok::Eof) {
                self.eof();
                return;
            }
            self.tok.foreign = self.adjusted_ns() != Ns::Html;
            let html = self.force_html || self.html_rules(&tok);
            // a NUL character token is ignored in HTML content and is U+FFFD
            // in foreign content
            if let Tok::Chars(c) = &mut tok {
                if c.text.contains('\0') {
                    let cleaned: String = if html {
                        c.text.chars().filter(|ch| *ch != '\0').collect()
                    } else {
                        c.text.replace('\0', "\u{FFFD}")
                    };
                    if cleaned.is_empty() {
                        return;
                    }
                    c.text = Cow::Owned(cleaned);
                }
            }
            let flow = if html {
                match self.mode {
                    Mode::Initial => self.m_initial(&mut tok),
                    Mode::BeforeHtml => self.m_before_html(&mut tok),
                    Mode::BeforeHead => self.m_before_head(&mut tok),
                    Mode::InHead => self.m_in_head(&mut tok),
                    Mode::InHeadNoscript => self.m_in_head_noscript(&mut tok),
                    Mode::AfterHead => self.m_after_head(&mut tok),
                    Mode::InBody => self.m_in_body(&mut tok),
                    Mode::Text => self.m_text(&mut tok),
                    Mode::InTable => self.m_in_table(&mut tok),
                    Mode::InTableText => self.m_in_table_text(&mut tok),
                    Mode::InCaption => self.m_in_caption(&mut tok),
                    Mode::InColumnGroup => self.m_in_column_group(&mut tok),
                    Mode::InTableBody => self.m_in_table_body(&mut tok),
                    Mode::InRow => self.m_in_row(&mut tok),
                    Mode::InCell => self.m_in_cell(&mut tok),
                    Mode::InSelect => self.m_in_select(&mut tok, false),
                    Mode::InSelectInTable => self.m_in_select(&mut tok, true),
                    Mode::InTemplate => self.m_in_template(&mut tok),
                    Mode::AfterBody => self.m_after_body(&mut tok),
                    Mode::InFrameset => self.m_in_frameset(&mut tok),
                    Mode::AfterFrameset => self.m_after_frameset(&mut tok),
                    Mode::AfterAfterBody | Mode::AfterAfterFrameset => self.m_after_after(&mut tok),
                }
            } else {
                self.in_foreign(&mut tok)
            };
            if flow == Flow::Done {
                return;
            }
        }
    }

    /// Whether the current insertion mode treats whitespace character tokens
    /// differently from other characters.
    fn splits_whitespace(&self) -> bool {
        matches!(
            self.mode,
            Mode::Initial
                | Mode::BeforeHtml
                | Mode::BeforeHead
                | Mode::InHead
                | Mode::InHeadNoscript
                | Mode::AfterHead
                | Mode::InColumnGroup
                | Mode::InFrameset
        )
    }

    /// The end tag of a start tag dropped for nesting past `MAX_DEPTH` closes
    /// nothing: it is swallowed here, unless a real element of that name is
    /// still open (then everything dropped inside it goes with it).
    fn end_tag_is_dropped(&mut self, t: &Tag<'_>) -> bool {
        if self.dropped.is_empty() || self.mode == Mode::Text {
            return false;
        }
        let same = |tag: TagId, name: &str| {
            tag == t.id && (t.id != TagId::Other || name.eq_ignore_ascii_case(&t.name))
        };
        if self.stack.iter().any(|o| same(o.tag, &o.name)) {
            return false;
        }
        if let Some(i) = self.dropped.iter().rposition(|d| same(d.0, &d.1)) {
            self.dropped.truncate(i);
            return true;
        }
        false
    }

    /// The tree construction dispatcher: whether the token follows the HTML
    /// rules. In foreign content it does only at an integration point.
    fn html_rules(&self, tok: &Tok<'a>) -> bool {
        let Some(adjusted) = self.adjusted() else {
            return true;
        };
        let (node, tag, ns) = (adjusted.node(), adjusted.tag(), adjusted.ns());
        if ns == Ns::Html {
            return true;
        }
        if is_mathml_text_integration_point(tag, ns) {
            return match tok {
                Tok::Start(t) => !matches!(t.id, TagId::mglyph | TagId::malignmark),
                Tok::Chars(_) => true,
                _ => false,
            };
        }
        is_html_integration_point(node, tag, ns) && matches!(tok, Tok::Start(_) | Tok::Chars(_))
    }

    fn eof(&mut self) {
        loop {
            match self.mode {
                Mode::InBody
                | Mode::Initial
                | Mode::BeforeHtml
                | Mode::BeforeHead
                | Mode::InHead
                | Mode::InHeadNoscript
                | Mode::AfterHead
                | Mode::InFrameset
                | Mode::AfterFrameset
                | Mode::AfterAfterBody
                | Mode::AfterAfterFrameset => return,
                Mode::InTemplate => {
                    if !self.has_on_stack(TagId::template) {
                        self.mode = Mode::InBody;
                        continue;
                    }
                    self.pop_until(&[TagId::template]);
                    self.template_modes.pop();
                    self.clear_afe_to_marker();
                    self.reset_insertion_mode();
                }
                Mode::InTable => {
                    if !self.has_in_scope(&[TagId::table], Scope::Table) {
                        self.mode = Mode::InBody;
                        continue;
                    }
                    self.pop_until(&[TagId::table]);
                    self.reset_insertion_mode();
                }
                Mode::InTableText => {
                    self.flush_table_text();
                    self.mode = self.table_text_mode;
                }
                Mode::InTableBody | Mode::InRow => self.mode = Mode::InTable,
                Mode::Text => self.leave_text(),
                Mode::InCaption
                | Mode::InCell
                | Mode::InColumnGroup
                | Mode::InSelect
                | Mode::InSelectInTable
                | Mode::AfterBody => self.mode = Mode::InBody,
            }
        }
    }

    /// A document that never got to its `html`, `head` or `body` element still
    /// ends as `html` with a `head` and a `body`.
    fn complete_document(&mut self) {
        let Some(doc) = self.document.clone() else {
            return;
        };
        if self.stack.is_empty() {
            let html = Node::element("html");
            append_child(&doc, html.clone());
            self.stack.push(Open {
                node: html,
                ns: Ns::Html,
                tag: TagId::html,
                name: "".into(),
                in_afe: false,
            });
        }
        let html = self.stack[0].node.clone();
        if self.head.is_none() {
            let head = Node::element("head");
            let before = self.body.clone();
            let index = before.as_ref().map_or(0, |body| {
                html.borrow()
                    .children
                    .iter()
                    .position(|c| Rc::ptr_eq(c, body))
                    .unwrap_or(0)
            });
            head.borrow_mut().parent = Some(Rc::downgrade(&html));
            html.borrow_mut().children.insert(index, head.clone());
            self.head = Some(head);
        }
        if self.body.is_none() && !self.frameset {
            let body = Node::element("body");
            append_child(&html, body.clone());
            self.body = Some(body);
        }
    }

    // ---- stack of open elements

    fn pop(&mut self) {
        if self.stack.len() <= 1 {
            return;
        }
        let open = self.stack.pop().expect("checked above");
        self.dropped.clear();
        if open.in_afe {
            self.afe_set_off_stack(&open.node);
        }
    }

    fn pop_if(&mut self, tag: TagId) {
        if self.top_tag() == tag {
            self.pop();
        }
    }

    fn afe_set_off_stack(&mut self, node: &NodeRef) {
        for entry in self.afe.iter_mut().rev() {
            if let Afe::Elem {
                node: n, on_stack, ..
            } = entry
            {
                if Rc::ptr_eq(n, node) {
                    *on_stack = false;
                    return;
                }
            }
        }
    }

    /// Take `node` off the stack of open elements, wherever it is.
    fn remove_open(&mut self, node: &NodeRef) -> bool {
        match self.stack.iter().position(|o| Rc::ptr_eq(&o.node, node)) {
            Some(i) if i > 0 => {
                self.remove_open_at(i);
                true
            }
            _ => false,
        }
    }

    fn remove_open_at(&mut self, i: usize) {
        let open = self.stack.remove(i);
        self.dropped.clear();
        if open.in_afe {
            self.afe_set_off_stack(&open.node);
        }
    }

    fn scope_blocks(&self, o: &Open, scope: Scope) -> bool {
        let html = |tags: &[TagId]| o.ns == Ns::Html && tags.contains(&o.tag);
        match scope {
            Scope::Select => !html(&[TagId::optgroup, TagId::option]),
            Scope::Table => html(&[TagId::html, TagId::table, TagId::template]),
            _ => {
                html(&[
                    TagId::applet,
                    TagId::caption,
                    TagId::html,
                    TagId::table,
                    TagId::td,
                    TagId::th,
                    TagId::marquee,
                    TagId::object,
                    TagId::template,
                ]) || (o.ns == Ns::MathMl
                    && matches!(
                        o.tag,
                        TagId::mi | TagId::mo | TagId::mn | TagId::ms | TagId::mtext
                    ))
                    || (o.ns == Ns::Svg
                        && matches!(o.tag, TagId::foreignobject | TagId::desc | TagId::title))
                    || (scope == Scope::ListItem && html(&[TagId::ol, TagId::ul]))
                    || (scope == Scope::Button && html(&[TagId::button]))
            }
        }
    }

    fn has_in_scope(&self, tags: &[TagId], scope: Scope) -> bool {
        for o in self.stack.iter().rev() {
            if o.ns == Ns::Html && tags.contains(&o.tag) {
                return true;
            }
            if self.scope_blocks(o, scope) {
                return false;
            }
        }
        false
    }

    fn has_on_stack(&self, tag: TagId) -> bool {
        self.stack.iter().any(|o| o.tag == tag && o.ns == Ns::Html)
    }

    fn find_open(&self, tag: TagId) -> Option<NodeRef> {
        self.stack
            .iter()
            .rev()
            .find(|o| o.tag == tag && o.ns == Ns::Html)
            .map(|o| o.node.clone())
    }

    /// Whether `node` is on the stack with no scope blocker above it.
    fn node_in_scope(&self, node: &NodeRef) -> bool {
        for o in self.stack.iter().rev() {
            if Rc::ptr_eq(&o.node, node) {
                return true;
            }
            if self.scope_blocks(o, Scope::Default) {
                return false;
            }
        }
        false
    }

    fn generate_implied_end_tags(&mut self, except: Option<TagId>) {
        while self.stack.len() > 1
            && is_implied_end(self.top_tag())
            && Some(self.top_tag()) != except
        {
            self.pop();
        }
    }

    fn close_p(&mut self) {
        self.generate_implied_end_tags(Some(TagId::p));
        self.pop_until(&[TagId::p]);
    }

    fn close_p_in_button_scope(&mut self) {
        if self.has_in_scope(&[TagId::p], Scope::Button) {
            self.close_p();
        }
    }

    /// Pop until an element with one of `tags` has been popped (or only the
    /// root is left).
    fn pop_until(&mut self, tags: &[TagId]) {
        while self.stack.len() > 1 {
            let tag = self.top_tag();
            self.pop();
            if tags.contains(&tag) {
                break;
            }
        }
    }

    fn pop_until_node(&mut self, node: &NodeRef) {
        while self.stack.len() > 1 {
            let top = self.top().node.clone();
            self.pop();
            if Rc::ptr_eq(&top, node) {
                break;
            }
        }
    }

    fn clear_back_to_table_context(&mut self) {
        while self.stack.len() > 1
            && !matches!(self.top_tag(), TagId::table | TagId::template | TagId::html)
        {
            self.pop();
        }
    }

    fn clear_back_to_table_body_context(&mut self) {
        while self.stack.len() > 1
            && !matches!(
                self.top_tag(),
                TagId::tbody | TagId::tfoot | TagId::thead | TagId::template | TagId::html
            )
        {
            self.pop();
        }
    }

    fn clear_back_to_table_row_context(&mut self) {
        while self.stack.len() > 1
            && !matches!(self.top_tag(), TagId::tr | TagId::template | TagId::html)
        {
            self.pop();
        }
    }

    /// Pop until the current node is an HTML element or an integration point.
    fn pop_until_integration_point(&mut self) {
        while self.stack.len() > 1 {
            let top = self.top();
            let stop = top.ns == Ns::Html
                || is_mathml_text_integration_point(top.tag, top.ns)
                || is_html_integration_point(&top.node, top.tag, top.ns);
            if stop {
                break;
            }
            self.pop();
        }
    }

    /// Reset the insertion mode appropriately.
    fn reset_insertion_mode(&mut self) {
        let mut i = self.stack.len();
        while i > 0 {
            i -= 1;
            let tag = self.stack[i].tag;
            let ns = self.stack[i].ns;
            if tag == TagId::select && ns == Ns::Html && i > 0 {
                // a table between the select and the current node (with no
                // template in between) makes it "in select in table"
                self.mode = Mode::InSelect;
                for o in &self.stack[i + 1..] {
                    if o.tag == TagId::template {
                        break;
                    }
                    if o.tag == TagId::table && o.ns == Ns::Html {
                        self.mode = Mode::InSelectInTable;
                        break;
                    }
                }
                return;
            }
            if i == 0 {
                // the root: a document's html element, or the fragment context
                if let Some(c) = &self.context {
                    let (tag, ns, node) = (c.tag, c.ns, c.node.clone());
                    if tag == TagId::select {
                        self.mode = Mode::InBody;
                    } else if tag == TagId::html {
                        self.mode = Mode::BeforeHead;
                    } else {
                        self.set_mode_for(tag, ns, &node, true);
                    }
                } else {
                    self.mode = if self.head.is_some() {
                        Mode::AfterHead
                    } else {
                        Mode::BeforeHead
                    };
                }
                return;
            }
            let node = self.stack[i].node.clone();
            if self.set_mode_for(tag, ns, &node, false) {
                return;
            }
        }
    }

    /// The insertion mode that `node` puts the parser in; false when `node`
    /// does not decide it.
    fn set_mode_for(&mut self, tag: TagId, ns: Ns, node: &NodeRef, last: bool) -> bool {
        if ns == Ns::Html {
            self.mode = match tag {
                TagId::td | TagId::th => Mode::InCell,
                TagId::tr => Mode::InRow,
                TagId::tbody | TagId::tfoot | TagId::thead => Mode::InTableBody,
                TagId::caption => Mode::InCaption,
                TagId::colgroup => Mode::InColumnGroup,
                TagId::table => Mode::InTable,
                TagId::template => self.template_modes.last().copied().unwrap_or(Mode::InBody),
                TagId::head => Mode::InHead,
                TagId::body => Mode::InBody,
                TagId::frameset => Mode::InFrameset,
                TagId::html => return false,
                _ => {
                    if last {
                        self.mode = Mode::InBody;
                        return true;
                    }
                    return false;
                }
            };
            return true;
        }
        if last {
            self.mode = Mode::InBody;
            return true;
        }
        // a foreign element: only an integration point with HTML content decides
        if is_html_integration_point(node, tag, ns) || is_mathml_text_integration_point(tag, ns) {
            self.mode = Mode::InBody;
            return true;
        }
        false
    }

    // ---- insertion

    /// Insert `node` at the appropriate place: into the current node, or —
    /// with foster parenting enabled — just before the `table`/row it would
    /// otherwise land in.
    fn place(&mut self, node: &NodeRef) {
        let Some(top) = self.stack.last() else {
            if let Some(doc) = &self.document {
                append_child(doc, node.clone());
            }
            return;
        };
        if self.foster && top.ns == Ns::Html && is_table_section(top.tag) {
            if let Some(parent) = parent_of(&top.node) {
                insert_before(&parent, &top.node, node);
                return;
            }
        }
        append_child(&top.node, node.clone());
    }

    fn insert_characters(&mut self, text: &str) {
        let Some(top) = self.stack.last() else {
            return;
        };
        if self.foster && top.ns == Ns::Html && is_table_section(top.tag) {
            if let Some(parent) = parent_of(&top.node) {
                let index = parent
                    .borrow()
                    .children
                    .iter()
                    .position(|c| Rc::ptr_eq(c, &top.node))
                    .unwrap_or(0);
                insert_text_at(&parent, index, text);
                return;
            }
        }
        append_text(&top.node, text);
    }

    fn insert_comment(&mut self, text: String) {
        let node = Node::new(NodeKind::Comment(text));
        self.place(&node);
    }

    fn insert_comment_into(&mut self, text: String, target: &NodeRef) {
        append_child(target, Node::new(NodeKind::Comment(text)));
    }

    /// Insert an element at the appropriate place. `extra` is the number of
    /// elements implied just before it (a `tbody` for a `tr` straight in a
    /// table). None when the nesting limit is reached.
    fn insert_element(&mut self, data: ElementData, extra: usize) -> Option<NodeRef> {
        if self.stack.len() + 1 + extra > self.depth_limit {
            return None;
        }
        let node = Node::new(NodeKind::Element(data));
        self.place(&node);
        Some(node)
    }

    /// Push an element onto the stack of open elements.
    fn open_element(&mut self, node: NodeRef, ns: Ns, tag: TagId, name: &str) {
        // only names without a TagId are ever compared
        let name: Box<str> = if tag == TagId::Other {
            name.into()
        } else {
            String::new().into_boxed_str()
        };
        self.stack.push(Open {
            node,
            ns,
            tag,
            name,
            in_afe: false,
        });
    }

    /// Insert an HTML element for the token and push it unless it cannot have
    /// content. None when dropped for nesting past `MAX_DEPTH`.
    fn insert_html(&mut self, t: &Tag<'_>, extra: usize) -> Option<NodeRef> {
        let data = ElementData {
            name: t.name.to_string(),
            attributes: owned_attrs(&t.attrs),
        };
        let Some(node) = self.insert_element(data, extra) else {
            if !is_void(t.id) {
                self.dropped
                    .push((t.id, t.name.to_string().into_boxed_str()));
            }
            return None;
        };
        if !is_void(t.id) {
            self.open_element(node.clone(), Ns::Html, t.id, &t.name);
        }
        if t.id == TagId::frameset {
            self.frameset = true;
        }
        Some(node)
    }

    /// Insert an element in a foreign namespace for the token, with its tag
    /// and attribute names adjusted the way the HTML parser does.
    fn insert_foreign(&mut self, t: &Tag<'a>, ns: Ns) {
        let mut name = t.name.to_string();
        if ns == Ns::Svg {
            name = svg_tag_name(&name).to_string();
        }
        let mut attrs: Vec<(String, String)> = Vec::with_capacity(t.attrs.len());
        for a in &t.attrs {
            let adjusted = match ns {
                Ns::MathMl if a.name == "definitionurl" => "definitionURL",
                Ns::Svg => svg_attr_name(&a.name),
                _ => a.name.as_ref(),
            };
            if !attrs.iter().any(|(k, _)| k == adjusted) {
                attrs.push((adjusted.to_string(), a.value.to_string()));
            }
        }
        let tag = TagId::of(&name.to_ascii_lowercase());
        let data = ElementData {
            name,
            attributes: attrs,
        };
        let Some(node) = self.insert_element(data, 0) else {
            if !t.self_closing {
                self.dropped.push((tag, name_for(t)));
            }
            return;
        };
        if !t.self_closing {
            let name = match &node.borrow().kind {
                NodeKind::Element(e) => e.name.clone(),
                _ => String::new(),
            };
            self.open_element(node, ns, tag, &name);
        }
    }

    fn merge_into_html(&mut self, t: &Tag<'_>) {
        if let Some(html) = self.root_node() {
            merge_attributes(&html, &t.attrs);
        }
    }

    // ---- list of active formatting elements

    fn clear_afe_to_marker(&mut self) {
        while let Some(entry) = self.afe.pop() {
            if matches!(entry, Afe::Marker) {
                break;
            }
        }
    }

    fn afe_position(&self, node: &NodeRef) -> Option<usize> {
        self.afe
            .iter()
            .position(|e| matches!(e, Afe::Elem { node: n, .. } if Rc::ptr_eq(n, node)))
    }

    fn afe_remove(&mut self, node: &NodeRef) {
        if let Some(i) = self.afe_position(node) {
            self.afe.remove(i);
        }
    }

    /// Whether the list of active formatting elements has `tag` after its last
    /// marker, and the position of the last such entry.
    fn afe_find_tag(&self, tag: TagId) -> Option<usize> {
        let pos = self
            .afe
            .iter()
            .rposition(|e| matches!(e, Afe::Elem { tag: t, .. } if *t == tag));
        match (pos, self.afe.iter().rposition(|e| matches!(e, Afe::Marker))) {
            (Some(p), Some(m)) if p < m => None,
            (p, _) => p,
        }
    }

    /// Push an element onto the list of active formatting elements, applying
    /// the Noah's Ark clause: a fourth element with the same tag name and
    /// attributes after the last marker replaces the earliest of them.
    fn push_formatting(&mut self, node: NodeRef, tag: TagId) {
        let mut same = 0;
        let mut earliest = None;
        for (i, entry) in self.afe.iter().enumerate().rev() {
            match entry {
                Afe::Marker => break,
                Afe::Elem {
                    node: other,
                    tag: t,
                    ..
                } if *t == tag && same_attributes(other, &node) => {
                    same += 1;
                    earliest = Some(i);
                    if same == 3 {
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(i) = earliest.filter(|_| same >= 3) {
            self.afe.remove(i);
        }
        self.afe.push(Afe::Elem {
            node: node.clone(),
            tag,
            on_stack: true,
        });
        if let Some(top) = self.stack.last_mut() {
            top.in_afe = true;
        }
    }

    /// Reconstruct the active formatting elements.
    fn reconstruct(&mut self) {
        let on_stack = match self.afe.last() {
            None | Some(Afe::Marker) => return,
            Some(Afe::Elem { on_stack, .. }) => *on_stack,
        };
        if on_stack {
            return;
        }
        // the entries to recreate start after the last marker or open element
        let mut start = self.afe.len() - 1;
        while start > 0
            && matches!(
                self.afe[start - 1],
                Afe::Elem {
                    on_stack: false,
                    ..
                }
            )
        {
            start -= 1;
        }
        for i in start..self.afe.len() {
            let (node, tag) = match &self.afe[i] {
                Afe::Elem { node, tag, .. } => (node.clone(), *tag),
                Afe::Marker => continue,
            };
            let data = clone_element_data(&node);
            let name = data.name.clone();
            if let Some(new) = self.insert_element(data, 0) {
                self.open_element(new.clone(), Ns::Html, tag, &name);
                self.afe[i] = Afe::Elem {
                    node: new,
                    tag,
                    on_stack: true,
                };
                if let Some(top) = self.stack.last_mut() {
                    top.in_afe = true;
                }
            }
        }
    }

    /// An end tag for a formatting element: the adoption agency algorithm.
    fn adoption_agency(&mut self, subject: TagId) {
        if self.top_tag() == subject
            && self.top().ns == Ns::Html
            && self.afe_position(&self.top().node).is_none()
        {
            self.pop();
            return;
        }
        for _ in 0..8 {
            // the formatting element: the last entry with this tag name
            let Some(idx) = self.afe_find_tag(subject) else {
                self.any_other_end_tag(subject, "");
                return;
            };
            let fe_node = match &self.afe[idx] {
                Afe::Elem { node, on_stack, .. } if *on_stack => node.clone(),
                Afe::Elem { node, .. } => {
                    let _ = node;
                    self.afe.remove(idx);
                    return;
                }
                Afe::Marker => return,
            };
            if !self.has_in_scope(&[subject], Scope::Default) {
                return;
            }
            let Some(fe_pos) = self
                .stack
                .iter()
                .position(|o| Rc::ptr_eq(&o.node, &fe_node))
            else {
                self.afe.remove(idx);
                return;
            };
            // the topmost special element below the formatting element
            let furthest = self.stack[fe_pos + 1..]
                .iter()
                .rposition(|o| is_special(o.tag));
            let Some(fb_off) = furthest else {
                self.pop_until_node(&fe_node);
                self.afe_remove(&fe_node);
                return;
            };
            let fb_pos = fe_pos + 1 + fb_off;
            let fb_node = self.stack[fb_pos].node.clone();
            let common_ancestor = self.stack[fe_pos - 1].node.clone();
            let mut last_node = fb_node.clone();
            let mut cur = fb_pos;
            let mut inner = 0;
            while cur > fe_pos {
                cur -= 1;
                if Rc::ptr_eq(&self.stack[cur].node, &fe_node) {
                    break;
                }
                inner += 1;
                if inner > 3 {
                    let node = self.stack[cur].node.clone();
                    self.afe_remove(&node);
                    self.remove_open_at(cur);
                    continue;
                }
                let node = self.stack[cur].node.clone();
                let Some(afe_i) = self.afe_position(&node) else {
                    self.remove_open_at(cur);
                    continue;
                };
                // a new element takes node's place in both lists; node's
                // children (the furthest block, or the clones made so far)
                // move into it
                let data = clone_element_data(&node);
                let tag = self.stack[cur].tag;
                let new = Node::new(NodeKind::Element(data));
                self.afe[afe_i] = Afe::Elem {
                    node: new.clone(),
                    tag,
                    on_stack: true,
                };
                self.stack[cur] = Open {
                    node: new.clone(),
                    ns: Ns::Html,
                    tag,
                    name: String::new().into_boxed_str(),
                    in_afe: true,
                };
                reparent(&new, &last_node);
                last_node = new;
            }
            // the chain built above goes back into the document: before a
            // table section when the common ancestor is one
            let ancestor = &self.stack[fe_pos - 1];
            let in_table = ancestor.ns == Ns::Html && is_table_section(ancestor.tag);
            if in_table {
                if let Some(parent) = parent_of(&common_ancestor) {
                    insert_before(&parent, &common_ancestor, &last_node);
                } else {
                    reparent(&common_ancestor, &last_node);
                }
            } else {
                reparent(&common_ancestor, &last_node);
            }
            // the formatting element is replaced in the stack by a clone; the
            // clone takes the furthest block's content and goes into it. The
            // clone leaves the list of active formatting elements, so this end
            // tag is finished with it
            self.afe_remove(&fe_node);
            let new = Node::new(NodeKind::Element(clone_element_data(&fe_node)));
            self.stack[fe_pos] = Open {
                node: new.clone(),
                ns: Ns::Html,
                tag: subject,
                name: String::new().into_boxed_str(),
                in_afe: false,
            };
            // (the borrow of the block ends before the children are moved:
            // moving one re-enters the block to detach it)
            let children = std::mem::take(&mut fb_node.borrow_mut().children);
            for child in children {
                reparent(&new, &child);
            }
            reparent(&fb_node, &new);
        }
    }

    /// An end tag no rule is specific about: close the nearest open HTML
    /// element with that name, unless a special element is open above it.
    fn any_other_end_tag(&mut self, id: TagId, name: &str) {
        let mut i = self.stack.len();
        while i > 0 {
            i -= 1;
            let o = &self.stack[i];
            let matches = o.tag == id
                && (id != TagId::Other || o.name.eq_ignore_ascii_case(name))
                && o.ns == Ns::Html
                && i > 0;
            let special = is_special(o.tag);
            let node = o.node.clone();
            if matches {
                self.generate_implied_end_tags(Some(id));
                self.pop_until_node(&node);
                return;
            }
            if special {
                return;
            }
        }
    }

    fn parse_text_element(&mut self, t: &Tag<'_>, state: Ts) -> Flow {
        self.text_mode = self.mode;
        self.text_tag = t.id;
        self.text_open = self.insert_html(t, 0).is_some();
        self.tok.state = state;
        self.mode = Mode::Text;
        Flow::Done
    }

    fn leave_text(&mut self) {
        if self.text_open {
            self.pop();
        } else if let Some(i) = self.dropped.iter().rposition(|d| d.0 == self.text_tag) {
            self.dropped.truncate(i);
        }
        self.mode = self.text_mode;
    }

    fn open_html(&mut self, t: Option<&Tag<'_>>) {
        if self.stack.is_empty() {
            let html = Node::element("html");
            if let Some(doc) = &self.document {
                append_child(doc, html.clone());
            }
            self.stack.push(Open {
                node: html,
                ns: Ns::Html,
                tag: TagId::html,
                name: "".into(),
                in_afe: false,
            });
        }
        if let Some(t) = t {
            self.merge_into_html(t);
        }
    }

    fn open_head(&mut self, t: Option<&Tag<'_>>) {
        let Some(html) = self.root_node() else {
            return;
        };
        if self.head.is_none() {
            let head = Node::element("head");
            if let Some(t) = t {
                merge_attributes(&head, &t.attrs);
            }
            append_child(&html, head.clone());
            self.head = Some(head);
        }
        let Some(head) = self.head.clone() else {
            return;
        };
        self.stack.push(Open {
            node: head,
            ns: Ns::Html,
            tag: TagId::head,
            name: "".into(),
            in_afe: false,
        });
    }

    fn open_body(&mut self, t: Option<&Tag<'_>>) {
        self.frameset_ok = false;
        let Some(html) = self.root_node() else {
            return;
        };
        if self.body.is_none() {
            let body = Node::element("body");
            if let Some(t) = t {
                merge_attributes(&body, &t.attrs);
            }
            append_child(&html, body.clone());
            self.body = Some(body);
        }
        let Some(body) = self.body.clone() else {
            return;
        };
        self.stack.push(Open {
            node: body,
            ns: Ns::Html,
            tag: TagId::body,
            name: "".into(),
            in_afe: false,
        });
    }
}

/// Whether two elements have the same tag name and attributes.
fn same_attributes(a: &NodeRef, b: &NodeRef) -> bool {
    let (a, b) = (a.borrow(), b.borrow());
    match (&a.kind, &b.kind) {
        (NodeKind::Element(x), NodeKind::Element(y)) => {
            x.attributes.len() == y.attributes.len()
                && x.attributes
                    .iter()
                    .all(|(k, v)| y.attributes.iter().any(|(k2, v2)| k == k2 && v == v2))
        }
        _ => false,
    }
}

fn name_for(t: &Tag<'_>) -> Box<str> {
    t.name.to_string().into_boxed_str()
}

/// The element the next token is inserted into.
enum Adjusted<'b> {
    Open(&'b Open),
    Context(&'b Context),
}

impl<'b> Adjusted<'b> {
    fn node(&self) -> &'b NodeRef {
        match self {
            Adjusted::Open(o) => &o.node,
            Adjusted::Context(c) => &c.node,
        }
    }

    fn tag(&self) -> TagId {
        match self {
            Adjusted::Open(o) => o.tag,
            Adjusted::Context(c) => c.tag,
        }
    }

    fn ns(&self) -> Ns {
        match self {
            Adjusted::Open(o) => o.ns,
            Adjusted::Context(c) => c.ns,
        }
    }
}

/// Start tags with rules of their own in the table insertion modes.
fn is_table_tag(tag: TagId) -> bool {
    matches!(
        tag,
        TagId::caption
            | TagId::col
            | TagId::colgroup
            | TagId::table
            | TagId::tbody
            | TagId::td
            | TagId::tfoot
            | TagId::th
            | TagId::thead
            | TagId::tr
    )
}

impl<'a> Builder<'a> {
    // ---- insertion modes: before the body

    fn m_initial(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => {}
            Tok::Comment(text) => {
                if let Some(doc) = self.document.clone() {
                    self.insert_comment_into(std::mem::take(text), &doc);
                }
            }
            Tok::Doctype(dt) => {
                if !self.doctype_seen {
                    self.doctype_seen = true;
                    self.quirks = doctype_quirks(dt);
                    let text = doctype_text(&dt.name, &dt.public_id, &dt.system_id);
                    let doc = self.document.clone().expect("document");
                    append_child(&doc, Node::new(NodeKind::Doctype(text)));
                }
            }
            _ => {
                self.mode = Mode::BeforeHtml;
                return Flow::Reprocess;
            }
        }
        Flow::Done
    }

    fn m_before_html(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Doctype(_) => {}
            Tok::Comment(text) => {
                if let Some(doc) = self.document.clone() {
                    self.insert_comment_into(std::mem::take(text), &doc);
                }
            }
            Tok::Chars(c) if c.ws_only => {}
            Tok::Start(t) if t.id == TagId::html => {
                self.open_html(Some(t));
                self.mode = Mode::BeforeHead;
            }
            _ => {
                self.open_html(None);
                self.mode = Mode::BeforeHead;
                return Flow::Reprocess;
            }
        }
        Flow::Done
    }

    fn m_before_head(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => {}
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) => {}
            Tok::Start(t) if t.id == TagId::html => self.merge_into_html(t),
            Tok::Start(t) if t.id == TagId::head => {
                self.open_head(Some(t));
                self.mode = Mode::InHead;
            }
            Tok::End(t) if is_head_body_html_br(t.id) => {
                self.open_head(None);
                self.mode = Mode::InHead;
                return Flow::Reprocess;
            }
            Tok::End(_) => {}
            _ => {
                self.open_head(None);
                self.mode = Mode::InHead;
                return Flow::Reprocess;
            }
        }
        Flow::Done
    }

    fn m_in_head(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => self.insert_characters(&c.text),
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) => {}
            Tok::Start(t) if t.id == TagId::noscript => return self.in_head_start(t),
            Tok::Start(t) if HEAD_ONLY_TAGS.contains(&t.id) => return self.in_head_start(t),
            Tok::Start(t) if t.id == TagId::html => self.merge_into_html(t),
            Tok::End(t) => return self.in_head_end(t),
            _ => return self.leave_head(),
        }
        Flow::Done
    }

    /// The head is done: close it and let the token start the body.
    fn leave_head(&mut self) -> Flow {
        self.pop_if(TagId::head);
        self.mode = Mode::AfterHead;
        Flow::Reprocess
    }

    fn in_head_start(&mut self, t: &mut Tag<'a>) -> Flow {
        match t.id {
            TagId::base | TagId::basefont | TagId::bgsound | TagId::link | TagId::meta => {
                self.insert_html(t, 0);
            }
            TagId::title => return self.parse_text_element(t, Ts::RcData),
            TagId::noscript => {
                if self.insert_html(t, 0).is_some() {
                    self.mode = Mode::InHeadNoscript;
                }
            }
            TagId::noframes | TagId::style => return self.parse_text_element(t, Ts::RawText),
            TagId::script => return self.parse_text_element(t, Ts::ScriptData),
            TagId::template => {
                self.frameset_ok = false;
                if self.insert_html(t, 0).is_some() {
                    self.afe.push(Afe::Marker);
                    self.template_modes.push(Mode::InTemplate);
                    self.mode = Mode::InTemplate;
                }
            }
            _ => {}
        }
        Flow::Done
    }

    fn in_head_end(&mut self, t: &Tag<'_>) -> Flow {
        match t.id {
            TagId::template => self.end_template(),
            TagId::head => {
                self.pop_if(TagId::head);
                self.mode = Mode::AfterHead;
            }
            _ => {}
        }
        Flow::Done
    }

    fn end_template(&mut self) {
        if !self.has_on_stack(TagId::template) {
            return;
        }
        self.generate_implied_end_tags(None);
        self.pop_until(&[TagId::template]);
        self.clear_afe_to_marker();
        self.template_modes.pop();
        self.reset_insertion_mode();
    }

    fn m_in_head_noscript(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Doctype(_) => {}
            Tok::Start(t) if t.id == TagId::html => self.merge_into_html(t),
            Tok::Chars(c) if c.ws_only => self.insert_characters(&c.text),
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::End(t) if t.id == TagId::noscript => {
                self.pop_if(TagId::noscript);
                self.mode = Mode::InHead;
            }
            Tok::Start(t)
                if matches!(
                    t.id,
                    TagId::basefont
                        | TagId::bgsound
                        | TagId::link
                        | TagId::meta
                        | TagId::noframes
                        | TagId::style
                ) =>
            {
                return self.in_head_start(t)
            }
            _ => {
                self.pop_if(TagId::noscript);
                self.mode = Mode::InHead;
                return Flow::Reprocess;
            }
        }
        Flow::Done
    }

    fn m_after_head(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => self.insert_characters(&c.text),
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) => {}
            Tok::Start(t) if t.id == TagId::html => self.merge_into_html(t),
            Tok::Start(t) if t.id == TagId::body => {
                self.open_body(Some(t));
                self.mode = Mode::InBody;
            }
            Tok::Start(t) if t.id == TagId::frameset => {
                self.insert_html(t, 0);
                self.mode = Mode::InFrameset;
            }
            Tok::Start(t) if HEAD_ONLY_TAGS.contains(&t.id) => {
                // the head element is reopened for this one token
                let head = self.head.clone().expect("head element exists");
                self.stack.push(Open {
                    node: head.clone(),
                    ns: Ns::Html,
                    tag: TagId::head,
                    name: "".into(),
                    in_afe: false,
                });
                self.in_head_start(t);
                self.remove_open(&head);
            }
            Tok::End(t) if t.id == TagId::template => self.end_template(),
            Tok::End(t) if t.id == TagId::head => {}
            // any other token starts the body and is processed there
            _ => {
                self.open_body(None);
                self.mode = Mode::InBody;
                return Flow::Reprocess;
            }
        }
        Flow::Done
    }

    // ---- insertion mode: in body

    fn m_in_body(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) => {
                self.reconstruct();
                if !c.ws_only {
                    self.frameset_ok = false;
                }
                self.insert_characters(&c.text);
            }
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) => {}
            Tok::Start(t) => return self.in_body_start(t),
            Tok::End(t) => return self.in_body_end(t),
            Tok::Eof => {}
        }
        Flow::Done
    }

    /// `<li>`, `<dd>` and `<dt>`: close the open one, unless a special element
    /// that is not `address`, `div` or `p` is open in between.
    fn close_list_item(&mut self, tag: TagId) {
        let mut i = self.stack.len();
        while i > 1 {
            i -= 1;
            let o = &self.stack[i];
            let found = o.tag == tag && o.ns == Ns::Html;
            let blocker =
                is_special(o.tag) && !matches!(o.tag, TagId::address | TagId::div | TagId::p);
            if found {
                self.generate_implied_end_tags(Some(tag));
                self.pop_until(&[tag]);
                return;
            }
            if blocker {
                return;
            }
        }
    }

    /// `<rb>`, `<rt>`, `<rp>`, `<rtc>`: close what is open inside the `ruby`
    /// element (implied end tags and anything else) so the token goes into it.
    fn close_ruby(&mut self, except: Option<TagId>) {
        if self.has_in_scope(&[TagId::ruby], Scope::Default) {
            self.generate_implied_end_tags(except);
            while self.stack.len() > 1 && self.top_tag() != TagId::ruby {
                self.pop();
            }
        }
    }

    fn in_body_start(&mut self, t: &mut Tag<'a>) -> Flow {
        match t.id {
            TagId::html => {
                if !self.has_on_stack(TagId::template) {
                    self.merge_into_html(t);
                }
            }
            TagId::base
            | TagId::basefont
            | TagId::bgsound
            | TagId::link
            | TagId::meta
            | TagId::noframes
            | TagId::script
            | TagId::style
            | TagId::template
            | TagId::title => return self.in_head_start(t),
            TagId::body => {
                if self.has_in_scope(&[TagId::body], Scope::Default) {
                    self.frameset_ok = false;
                    if !self.has_on_stack(TagId::template) {
                        if let Some(body) = self.find_open(TagId::body) {
                            merge_attributes(&body, &t.attrs);
                        }
                    }
                }
            }
            TagId::frameset => {
                if !self.has_in_scope(&[TagId::body], Scope::Default)
                    || !self.frameset_ok
                    || self.has_on_stack(TagId::template)
                {
                    return Flow::Done;
                }
                if let Some(body) = self.find_open(TagId::body) {
                    if let Some(parent) = parent_of(&body) {
                        uf_dom::remove_child(&parent, &body);
                    }
                }
                while self.stack.len() > 1 {
                    self.pop();
                }
                self.insert_html(t, 0);
                self.mode = Mode::InFrameset;
            }
            tag if P_CLOSERS.contains(&tag) => {
                self.close_p_in_button_scope();
                self.insert_html(t, 0);
            }
            tag if is_heading(tag) => {
                self.close_p_in_button_scope();
                if is_heading(self.top_tag()) {
                    self.pop();
                }
                self.insert_html(t, 0);
            }
            TagId::pre | TagId::listing => {
                self.close_p_in_button_scope();
                if self.insert_html(t, 0).is_some() {
                    self.skip_lf = true;
                }
                self.frameset_ok = false;
            }
            TagId::form => {
                if self.form.is_some() && !self.has_on_stack(TagId::template) {
                    return Flow::Done;
                }
                self.close_p_in_button_scope();
                if let Some(form) = self.insert_html(t, 0) {
                    if !self.has_on_stack(TagId::template) {
                        self.form = Some(form);
                    }
                }
            }
            TagId::li => {
                self.frameset_ok = false;
                self.close_list_item(TagId::li);
                self.close_p_in_button_scope();
                self.insert_html(t, 0);
            }
            TagId::dd | TagId::dt => {
                self.close_list_item(t.id);
                self.close_p_in_button_scope();
                self.insert_html(t, 0);
            }
            TagId::plaintext => {
                self.close_p_in_button_scope();
                if self.insert_html(t, 0).is_some() {
                    self.tok.state = Ts::Plaintext;
                }
                self.frameset_ok = false;
            }
            TagId::button => {
                if self.has_in_scope(&[TagId::button], Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&[TagId::button]);
                }
                self.reconstruct();
                self.insert_html(t, 0);
                self.frameset_ok = false;
            }
            TagId::nobr => {
                self.reconstruct();
                if self.has_in_scope(&[TagId::nobr], Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&[TagId::nobr]);
                    self.reconstruct();
                }
                if let Some(node) = self.insert_html(t, 0) {
                    self.push_formatting(node, TagId::nobr);
                }
            }
            TagId::applet | TagId::marquee | TagId::object => {
                self.reconstruct();
                self.insert_html(t, 0);
                self.afe.push(Afe::Marker);
                self.frameset_ok = false;
            }
            TagId::table => {
                if !self.quirks {
                    self.close_p_in_button_scope();
                }
                if self.insert_html(t, 0).is_some() {
                    self.afe.push(Afe::Marker);
                    self.frameset_ok = false;
                    self.mode = Mode::InTable;
                }
            }
            TagId::area | TagId::br | TagId::embed | TagId::img | TagId::keygen | TagId::wbr => {
                self.reconstruct();
                self.insert_html(t, 0);
                self.frameset_ok = false;
            }
            TagId::input => {
                self.reconstruct();
                self.insert_html(t, 0);
                if !t
                    .attr("type")
                    .is_some_and(|v| v.eq_ignore_ascii_case("hidden"))
                {
                    self.frameset_ok = false;
                }
            }
            TagId::param | TagId::source | TagId::track => {
                self.insert_html(t, 0);
            }
            TagId::hr => {
                self.close_p_in_button_scope();
                self.insert_html(t, 0);
                self.frameset_ok = false;
            }
            TagId::image => {
                t.id = TagId::img;
                t.name = Cow::Borrowed("img");
                return Flow::Reprocess;
            }
            TagId::textarea => {
                self.text_mode = self.mode;
                self.text_tag = TagId::textarea;
                self.text_open = self.insert_html(t, 0).is_some();
                if self.text_open {
                    self.skip_lf = true;
                }
                self.tok.state = Ts::RcData;
                self.mode = Mode::Text;
                self.frameset_ok = false;
            }
            TagId::xmp => {
                self.close_p_in_button_scope();
                self.reconstruct();
                self.frameset_ok = false;
                return self.parse_text_element(t, Ts::RawText);
            }
            TagId::iframe => {
                self.frameset_ok = false;
                return self.parse_text_element(t, Ts::RawText);
            }
            TagId::noembed => return self.parse_text_element(t, Ts::RawText),
            TagId::select => {
                self.reconstruct();
                if self.insert_html(t, 0).is_some() {
                    self.mode = if matches!(
                        self.mode,
                        Mode::InTable | Mode::InTableBody | Mode::InRow | Mode::InCell
                    ) {
                        Mode::InSelectInTable
                    } else {
                        Mode::InSelect
                    };
                }
                self.frameset_ok = false;
            }
            TagId::optgroup | TagId::option => {
                self.pop_if(TagId::option);
                self.reconstruct();
                self.insert_html(t, 0);
            }
            TagId::rb | TagId::rtc => {
                self.close_ruby(None);
                self.insert_html(t, 0);
            }
            TagId::rp | TagId::rt => {
                self.close_ruby(Some(TagId::rtc));
                self.insert_html(t, 0);
            }
            TagId::math => self.insert_foreign(t, Ns::MathMl),
            TagId::svg => self.insert_foreign(t, Ns::Svg),
            TagId::caption
            | TagId::col
            | TagId::colgroup
            | TagId::frame
            | TagId::head
            | TagId::tbody
            | TagId::td
            | TagId::tfoot
            | TagId::th
            | TagId::thead
            | TagId::tr => {}
            TagId::a => {
                if let Some(i) = self.afe_find_tag(TagId::a) {
                    let node = match &self.afe[i] {
                        Afe::Elem { node, .. } => node.clone(),
                        _ => unreachable!("markers are found by afe_find_tag"),
                    };
                    self.adoption_agency(TagId::a);
                    self.afe_remove(&node);
                }
                self.reconstruct();
                if let Some(node) = self.insert_html(t, 0) {
                    self.push_formatting(node, TagId::a);
                }
            }
            _ => {
                self.reconstruct();
                if let Some(node) = self.insert_html(t, 0) {
                    if is_formatting(t.id) {
                        self.push_formatting(node, t.id);
                    }
                }
            }
        }
        Flow::Done
    }

    fn in_body_end(&mut self, t: &Tag<'_>) -> Flow {
        match t.id {
            TagId::template => self.end_template(),
            TagId::body => {
                if self.closes_body() {
                    self.mode = Mode::AfterBody;
                }
            }
            TagId::html => {
                if self.closes_body() {
                    self.mode = Mode::AfterAfterBody;
                }
            }
            tag if BLOCK_END_TAGS.contains(&tag) => {
                if self.has_in_scope(&[tag], Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&[tag]);
                }
            }
            TagId::form => {
                if !self.has_on_stack(TagId::template) {
                    let form = self.form.take();
                    if let Some(form) = form.filter(|f| self.node_in_scope(f)) {
                        self.generate_implied_end_tags(None);
                        self.remove_open(&form);
                    }
                } else if self.has_in_scope(&[TagId::form], Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&[TagId::form]);
                }
            }
            TagId::p => {
                if !self.has_in_scope(&[TagId::p], Scope::Button) {
                    // an empty paragraph takes the end tag
                    if self.insert_html(&Tag::simple("p"), 0).is_some() {
                        self.pop();
                    }
                } else {
                    self.generate_implied_end_tags(Some(TagId::p));
                    self.pop_until(&[TagId::p]);
                }
            }
            TagId::li => {
                if self.has_in_scope(&[TagId::li], Scope::ListItem) {
                    self.generate_implied_end_tags(Some(TagId::li));
                    self.pop_until(&[TagId::li]);
                }
            }
            TagId::dd | TagId::dt => {
                if self.has_in_scope(&[t.id], Scope::ListItem) {
                    self.generate_implied_end_tags(Some(t.id));
                    self.pop_until(&[t.id]);
                }
            }
            tag if is_heading(tag) => {
                if self.has_in_scope(&[tag], Scope::Default) {
                    self.generate_implied_end_tags(None);
                    while self.stack.len() > 1 {
                        let top = self.top_tag();
                        self.pop();
                        if is_heading(top) {
                            break;
                        }
                    }
                }
            }
            tag if is_formatting(tag) => self.adoption_agency(tag),
            TagId::applet | TagId::marquee | TagId::object => {
                if self.has_in_scope(&[t.id], Scope::Default) {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&[t.id]);
                    self.clear_afe_to_marker();
                }
            }
            TagId::br => {
                self.in_body_start(&mut Tag::simple("br"));
            }
            _ => self.any_other_end_tag(t.id, &t.name),
        }
        Flow::Done
    }

    /// Whether `</body>`/`</html>` closes the body now: there is one in scope,
    /// no template is open, and this is not a fragment (in a fragment they
    /// are ignored).
    fn closes_body(&self) -> bool {
        self.document.is_some()
            && self.has_in_scope(&[TagId::body], Scope::Default)
            && !self.has_on_stack(TagId::template)
    }

    // ---- insertion mode: text

    fn m_text(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) => self.insert_characters(&c.text),
            Tok::End(t) => {
                let matches = t.id == self.text_tag;
                self.leave_text();
                return if matches { Flow::Done } else { Flow::Reprocess };
            }
            _ => {
                self.leave_text();
                return Flow::Reprocess;
            }
        }
        Flow::Done
    }

    // ---- insertion modes: tables

    fn m_in_table(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(_) if self.top_is_table_section() => {
                self.table_text_mode = self.mode;
                self.mode = Mode::InTableText;
                Flow::Reprocess
            }
            Tok::Chars(_) => self.in_table_other(tok),
            Tok::Comment(text) => {
                self.insert_comment(std::mem::take(text));
                Flow::Done
            }
            Tok::Doctype(_) | Tok::Eof => Flow::Done,
            Tok::Start(t) => match t.id {
                TagId::caption => {
                    self.clear_back_to_table_context();
                    if self.insert_html(t, 0).is_some() {
                        self.mode = Mode::InCaption;
                    }
                    Flow::Done
                }
                TagId::colgroup => {
                    self.clear_back_to_table_context();
                    if self.insert_html(t, 0).is_some() {
                        self.mode = Mode::InColumnGroup;
                    }
                    Flow::Done
                }
                TagId::col => {
                    self.clear_back_to_table_context();
                    if self.insert_html(&Tag::simple("colgroup"), 0).is_some() {
                        self.mode = Mode::InColumnGroup;
                        return Flow::Reprocess;
                    }
                    Flow::Done
                }
                TagId::tbody | TagId::tfoot | TagId::thead => {
                    self.clear_back_to_table_context();
                    if self.insert_html(t, 0).is_some() {
                        self.mode = Mode::InTableBody;
                    }
                    Flow::Done
                }
                TagId::td | TagId::th | TagId::tr => {
                    self.clear_back_to_table_context();
                    if self.insert_html(&Tag::simple("tbody"), 0).is_some() {
                        self.mode = Mode::InTableBody;
                        return Flow::Reprocess;
                    }
                    Flow::Done
                }
                TagId::table => {
                    // acts as `</table>`, after which the token is processed again
                    if self.has_in_scope(&[TagId::table], Scope::Table) {
                        self.close_table();
                        return Flow::Reprocess;
                    }
                    Flow::Done
                }
                TagId::style | TagId::script | TagId::template => self.in_head_start(t),
                TagId::input
                    if t.attr("type")
                        .is_some_and(|v| v.eq_ignore_ascii_case("hidden")) =>
                {
                    self.insert_html(t, 0);
                    Flow::Done
                }
                TagId::form => {
                    self.insert_html(t, 0);
                    self.pop();
                    Flow::Done
                }
                _ => self.in_table_other(tok),
            },
            Tok::End(t) => match t.id {
                TagId::table => self.close_table(),
                TagId::template => {
                    self.end_template();
                    Flow::Done
                }
                TagId::body
                | TagId::caption
                | TagId::col
                | TagId::colgroup
                | TagId::html
                | TagId::td
                | TagId::th
                | TagId::tr
                | TagId::tbody
                | TagId::tfoot
                | TagId::thead => Flow::Done,
                _ => self.in_table_other(tok),
            },
        }
    }

    /// `</table>`: pop the table and reset the insertion mode.
    fn close_table(&mut self) -> Flow {
        if self.has_in_scope(&[TagId::table], Scope::Table) {
            self.pop_until(&[TagId::table]);
            self.reset_insertion_mode();
        }
        Flow::Done
    }

    /// "Anything else" in a table mode: foster parenting is on while the HTML
    /// rules run.
    fn in_table_other(&mut self, tok: &mut Tok<'a>) -> Flow {
        self.foster = true;
        let flow = self.m_in_body(tok);
        self.foster = false;
        flow
    }

    fn m_in_table_text(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) => {
                self.pending.push(c.clone());
                Flow::Done
            }
            _ => {
                self.flush_table_text();
                self.mode = self.table_text_mode;
                Flow::Reprocess
            }
        }
    }

    /// Characters collected in a table: whitespace goes into the table, any
    /// other text is foster parented (through the formatting reconstruction).
    fn flush_table_text(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        self.foster = pending.iter().any(|c| !c.ws_only);
        if self.foster {
            self.reconstruct();
        }
        for c in &pending {
            self.insert_characters(&c.text);
        }
        self.foster = false;
    }

    fn m_in_caption(&mut self, tok: &mut Tok<'a>) -> Flow {
        let caption = self.has_in_scope(&[TagId::caption], Scope::Table);
        match tok {
            Tok::Start(t) if is_table_tag(t.id) => {
                if caption {
                    self.close_caption();
                    self.mode = Mode::InTable;
                    return Flow::Reprocess;
                }
            }
            Tok::End(t) if t.id == TagId::caption => {
                if caption {
                    self.close_caption();
                    self.reset_insertion_mode();
                }
            }
            Tok::End(t) if t.id == TagId::table => {
                if caption {
                    self.close_caption();
                    self.reset_insertion_mode();
                    return Flow::Reprocess;
                }
            }
            Tok::End(t) if t.id == TagId::br => {
                self.in_body_start(&mut Tag::simple("br"));
            }
            _ => return self.m_in_body(tok),
        }
        Flow::Done
    }

    fn close_caption(&mut self) {
        self.generate_implied_end_tags(None);
        self.pop_until(&[TagId::caption]);
        self.clear_afe_to_marker();
    }

    fn m_in_column_group(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => self.insert_characters(&c.text),
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) | Tok::Eof => {}
            Tok::Start(t) if t.id == TagId::html => self.merge_into_html(t),
            Tok::Start(t) if t.id == TagId::col => {
                self.insert_html(t, 0);
            }
            Tok::Start(t) if t.id == TagId::template => return self.in_head_start(t),
            Tok::End(t) if t.id == TagId::colgroup => {
                if self.top_tag() == TagId::colgroup {
                    self.pop();
                    self.mode = Mode::InTable;
                }
            }
            Tok::End(t) if t.id == TagId::col => {}
            _ => {
                if self.top_tag() == TagId::colgroup {
                    self.pop();
                    self.mode = Mode::InTable;
                    return Flow::Reprocess;
                }
            }
        }
        Flow::Done
    }

    fn m_in_table_body(&mut self, tok: &mut Tok<'a>) -> Flow {
        let sections =
            |b: &Self| b.has_in_scope(&[TagId::tbody, TagId::tfoot, TagId::thead], Scope::Table);
        match tok {
            Tok::Start(t) if t.id == TagId::tr => {
                self.clear_back_to_table_body_context();
                if self.insert_html(t, 0).is_some() {
                    self.mode = Mode::InRow;
                }
            }
            Tok::Start(t) if matches!(t.id, TagId::td | TagId::th) => {
                // a cell implies its row
                self.clear_back_to_table_body_context();
                if self.insert_html(&Tag::simple("tr"), 0).is_some() {
                    self.mode = Mode::InRow;
                    return Flow::Reprocess;
                }
            }
            Tok::Start(t)
                if matches!(
                    t.id,
                    TagId::caption
                        | TagId::col
                        | TagId::colgroup
                        | TagId::tbody
                        | TagId::tfoot
                        | TagId::thead
                ) =>
            {
                if sections(self) {
                    self.leave_table_body();
                    return Flow::Reprocess;
                }
            }
            Tok::End(t) if t.id == TagId::table => {
                if sections(self) {
                    self.leave_table_body();
                    return Flow::Reprocess;
                }
            }
            Tok::End(t) if matches!(t.id, TagId::tbody | TagId::tfoot | TagId::thead) => {
                if sections(self) {
                    self.leave_table_body();
                }
            }
            Tok::End(t) if is_table_tag(t.id) => {}
            _ => return self.m_in_table(tok),
        }
        Flow::Done
    }

    fn leave_table_body(&mut self) {
        self.clear_back_to_table_body_context();
        self.pop();
        self.mode = Mode::InTable;
    }

    fn m_in_row(&mut self, tok: &mut Tok<'a>) -> Flow {
        let row = self.has_in_scope(&[TagId::tr], Scope::Table);
        match tok {
            Tok::Start(t) if matches!(t.id, TagId::td | TagId::th) => {
                self.clear_back_to_table_row_context();
                if self.insert_html(t, 0).is_some() {
                    self.mode = Mode::InCell;
                    self.afe.push(Afe::Marker);
                }
            }
            Tok::Start(t) if is_table_tag(t.id) => {
                if row {
                    self.close_row();
                    return Flow::Reprocess;
                }
            }
            Tok::End(t) if t.id == TagId::tr => {
                if row {
                    self.close_row();
                }
            }
            Tok::End(t)
                if matches!(
                    t.id,
                    TagId::table | TagId::tbody | TagId::tfoot | TagId::thead
                ) =>
            {
                if row {
                    self.close_row();
                    return Flow::Reprocess;
                }
            }
            Tok::End(t) if is_table_tag(t.id) => {}
            _ => return self.m_in_table(tok),
        }
        Flow::Done
    }

    fn close_row(&mut self) {
        self.clear_back_to_table_row_context();
        self.pop();
        self.mode = Mode::InTableBody;
    }

    fn m_in_cell(&mut self, tok: &mut Tok<'a>) -> Flow {
        let cell = self.has_in_scope(&[TagId::td, TagId::th], Scope::Table);
        match tok {
            Tok::Start(t) if is_table_tag(t.id) => {
                if cell {
                    self.close_cell();
                    return Flow::Reprocess;
                }
            }
            Tok::End(t)
                if matches!(
                    t.id,
                    TagId::table | TagId::tbody | TagId::tfoot | TagId::thead | TagId::tr
                ) =>
            {
                if cell {
                    self.close_cell();
                    return Flow::Reprocess;
                }
            }
            Tok::End(t) if matches!(t.id, TagId::td | TagId::th) => {
                if cell {
                    self.generate_implied_end_tags(None);
                    self.pop_until(&[TagId::td, TagId::th]);
                    self.clear_afe_to_marker();
                    self.mode = Mode::InRow;
                }
            }
            _ => return self.m_in_body(tok),
        }
        Flow::Done
    }

    fn close_cell(&mut self) {
        self.generate_implied_end_tags(None);
        self.pop_until(&[TagId::td, TagId::th]);
        self.clear_afe_to_marker();
        self.mode = Mode::InRow;
    }

    // ---- insertion modes: select

    /// "in select", and "in select in table" when `in_table`.
    fn m_in_select(&mut self, tok: &mut Tok<'a>, in_table: bool) -> Flow {
        let select = |b: &Self| b.has_in_scope(&[TagId::select], Scope::Select);
        match tok {
            Tok::Chars(c) => self.insert_characters(&c.text),
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) | Tok::Eof => {}
            Tok::Start(t) => match t.id {
                TagId::html => self.merge_into_html(t),
                TagId::option => {
                    self.pop_if(TagId::option);
                    self.insert_html(t, 0);
                }
                TagId::optgroup => {
                    self.pop_if(TagId::option);
                    self.pop_if(TagId::optgroup);
                    self.insert_html(t, 0);
                }
                TagId::hr => {
                    self.pop_if(TagId::option);
                    self.pop_if(TagId::optgroup);
                    self.insert_html(t, 0);
                    self.frameset_ok = false;
                }
                // acts as `</select>`: the start tag itself is dropped
                TagId::select => self.close_select(),
                TagId::input | TagId::keygen | TagId::textarea => {
                    if select(self) {
                        self.close_select();
                        return Flow::Reprocess;
                    }
                }
                TagId::script | TagId::template => return self.in_head_start(t),
                TagId::caption
                | TagId::table
                | TagId::tbody
                | TagId::tfoot
                | TagId::thead
                | TagId::tr
                | TagId::td
                | TagId::th
                    if in_table && select(self) =>
                {
                    self.close_select();
                    return Flow::Reprocess;
                }
                _ => {}
            },
            Tok::End(t) => match t.id {
                TagId::optgroup => {
                    let under_option = self.stack.len() > 1
                        && self.stack[self.stack.len() - 2].tag == TagId::optgroup;
                    if self.top_tag() == TagId::option && under_option {
                        self.pop();
                    }
                    self.pop_if(TagId::optgroup);
                }
                TagId::option => self.pop_if(TagId::option),
                TagId::select => {
                    if select(self) {
                        self.close_select();
                    }
                }
                TagId::template => self.end_template(),
                _ if in_table && is_table_tag(t.id) && select(self) => {
                    self.close_select();
                    return Flow::Reprocess;
                }
                _ => {}
            },
        }
        Flow::Done
    }

    fn close_select(&mut self) {
        self.pop_until(&[TagId::select]);
        self.reset_insertion_mode();
    }

    // ---- insertion mode: in template

    fn m_in_template(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(_) | Tok::Comment(_) | Tok::Doctype(_) => return self.m_in_body(tok),
            Tok::Start(t) => match t.id {
                _ if HEAD_ONLY_TAGS.contains(&t.id) => return self.in_head_start(t),
                TagId::caption | TagId::colgroup | TagId::tbody | TagId::tfoot | TagId::thead => {
                    self.template_modes.push(Mode::InTable);
                    self.mode = Mode::InTable;
                    return Flow::Reprocess;
                }
                TagId::col => {
                    self.template_modes.push(Mode::InColumnGroup);
                    self.mode = Mode::InColumnGroup;
                    return Flow::Reprocess;
                }
                TagId::tr => {
                    self.template_modes.push(Mode::InTableBody);
                    self.mode = Mode::InTableBody;
                    return Flow::Reprocess;
                }
                TagId::td | TagId::th => {
                    self.template_modes.push(Mode::InRow);
                    self.mode = Mode::InRow;
                    return Flow::Reprocess;
                }
                _ => {
                    self.template_modes.push(Mode::InBody);
                    self.mode = Mode::InBody;
                    return Flow::Reprocess;
                }
            },
            Tok::End(t) => match t.id {
                TagId::caption => return self.end_in_template(Mode::InCaption),
                TagId::colgroup => return self.end_in_template(Mode::InColumnGroup),
                TagId::tbody | TagId::tfoot | TagId::thead => {
                    return self.end_in_template(Mode::InTableBody)
                }
                TagId::td | TagId::th | TagId::tr => return self.end_in_template(Mode::InRow),
                _ => return self.m_in_body(tok),
            },
            Tok::Eof => {}
        }
        Flow::Done
    }

    /// The end tag of a table element inside a `<template>`: it closes the
    /// template when the template's insertion modes have one for it.
    fn end_in_template(&mut self, mode: Mode) -> Flow {
        let Some(i) = self.template_modes.iter().rposition(|m| *m == mode) else {
            return Flow::Done;
        };
        self.pop_until(&[TagId::template]);
        self.template_modes.truncate(i);
        self.reset_insertion_mode();
        Flow::Reprocess
    }

    // ---- insertion modes: after the body

    fn m_after_body(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => self.m_in_body(tok),
            Tok::Comment(text) => {
                if let Some(html) = self.root_node() {
                    self.insert_comment_into(std::mem::take(text), &html);
                }
                Flow::Done
            }
            Tok::Doctype(_) => Flow::Done,
            Tok::Start(t) if t.id == TagId::html => {
                self.merge_into_html(t);
                Flow::Done
            }
            Tok::End(t) if t.id == TagId::html => {
                self.mode = Mode::AfterAfterBody;
                Flow::Done
            }
            _ => {
                self.mode = Mode::InBody;
                Flow::Reprocess
            }
        }
    }

    fn m_in_frameset(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => self.insert_characters(&c.text),
            Tok::Chars(_) => {}
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) | Tok::Eof => {}
            Tok::Start(t) if t.id == TagId::html => self.merge_into_html(t),
            Tok::Start(t) if t.id == TagId::frameset => {
                self.insert_html(t, 0);
            }
            // inserted and closed at once
            Tok::Start(t) if t.id == TagId::frame => {
                self.insert_html(t, 0);
            }
            Tok::Start(t) if matches!(t.id, TagId::noframes | TagId::template) => {
                return self.in_head_start(t)
            }
            Tok::End(t) if t.id == TagId::frameset && self.stack.len() > 1 => {
                self.pop();
                if self.document.is_some() && self.top_tag() != TagId::html {
                    self.mode = Mode::AfterFrameset;
                }
            }
            _ => {}
        }
        Flow::Done
    }

    fn m_after_frameset(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) if c.ws_only => self.insert_characters(&c.text),
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) | Tok::Eof => {}
            Tok::Start(t) if t.id == TagId::html => self.merge_into_html(t),
            Tok::Start(t) if t.id == TagId::noframes => return self.in_head_start(t),
            Tok::End(t) if t.id == TagId::html => {
                self.mode = Mode::AfterAfterFrameset;
            }
            _ => {}
        }
        Flow::Done
    }

    /// "after after body" (and "after after frameset", which only differs in
    /// ignoring what would restart the body).
    fn m_after_after(&mut self, tok: &mut Tok<'a>) -> Flow {
        let frameset = self.mode == Mode::AfterAfterFrameset;
        match tok {
            Tok::Comment(text) => {
                let target = self
                    .document
                    .clone()
                    .or_else(|| self.root_node())
                    .unwrap_or_else(|| Node::new(NodeKind::Document));
                self.insert_comment_into(std::mem::take(text), &target);
            }
            Tok::Doctype(_) | Tok::Eof => {}
            Tok::Chars(c) if c.ws_only => return self.m_in_body(tok),
            Tok::Start(t) if t.id == TagId::html => return self.m_in_body(tok),
            _ => {
                if !frameset {
                    self.mode = Mode::InBody;
                    return Flow::Reprocess;
                }
            }
        }
        Flow::Done
    }

    // ---- foreign content

    fn in_foreign(&mut self, tok: &mut Tok<'a>) -> Flow {
        match tok {
            Tok::Chars(c) => {
                if !c.ws_only {
                    self.frameset_ok = false;
                }
                self.insert_characters(&c.text);
            }
            Tok::Comment(text) => self.insert_comment(std::mem::take(text)),
            Tok::Doctype(_) | Tok::Eof => {}
            Tok::Start(t) => {
                if breaks_out_of_foreign(t) {
                    self.pop_until_integration_point();
                    self.force_html = true;
                    return Flow::Reprocess;
                }
                self.insert_foreign(t, self.adjusted_ns());
            }
            Tok::End(t) => return self.foreign_end_tag(t),
        }
        Flow::Done
    }

    /// An end tag in foreign content: pop to the nearest element with that
    /// name, or switch to the HTML rules when an HTML element is reached
    /// first.
    fn foreign_end_tag(&mut self, t: &Tag<'_>) -> Flow {
        if matches!(t.id, TagId::br | TagId::p) {
            self.pop_until_integration_point();
            self.force_html = true;
            return Flow::Reprocess;
        }
        let Some(mut i) = self.stack.len().checked_sub(1) else {
            return Flow::Done;
        };
        loop {
            let o = &self.stack[i];
            let same =
                o.tag == t.id && (t.id != TagId::Other || o.name.eq_ignore_ascii_case(&t.name));
            if same {
                while self.stack.len() > i + 1 {
                    self.pop();
                }
                self.pop();
                return Flow::Done;
            }
            if i == 0 {
                return Flow::Done;
            }
            i -= 1;
            if self.stack[i].ns == Ns::Html {
                self.force_html = true;
                return Flow::Reprocess;
            }
        }
    }
}

fn is_head_body_html_br(tag: TagId) -> bool {
    matches!(tag, TagId::head | TagId::body | TagId::html | TagId::br)
}

// ---------------------------------------------------------------- public API

/// Build a DOM from an HTML string.
///
/// Every document ends as `html` with a `head` and a `body` under it, both
/// possibly empty, so nothing is ever a direct child of the Document but the
/// doctype, comments and `html`.
pub fn parse_document(html: &str) -> NodeRef {
    let doc = Node::new(NodeKind::Document);
    let html = normalize_newlines(html);
    Builder::new(Tokenizer::new(&html, Ts::Data), Some(doc.clone())).run();
    doc
}

/// Build nodes for innerHTML-style fragment insertion; returns top-level nodes.
///
/// The context element is an ordinary HTML element (`div`-like): nothing is
/// implied, `html`, `head` and `body` are ordinary elements. For a specific
/// context (a `select`, a `td`, an SVG element, ...) use [`parse_fragment_in`].
pub fn parse_fragment(html: &str) -> Vec<NodeRef> {
    parse_fragment_in(html, "", Ns::Html, &[])
}

/// Build nodes for inserting `html` into the element `context_tag`, which is
/// in `namespace` and has `context_attrs` (the HTML fragment parsing
/// algorithm). The context decides where the parser starts: text in a `table`
/// is foster parented, `<option>` closes an open `option` in a `select`, the
/// content of a `style` is raw text, an element in `svg` is an SVG element.
pub fn parse_fragment_in(
    html: &str,
    context_tag: &str,
    namespace: Ns,
    context_attrs: &[(&str, &str)],
) -> Vec<NodeRef> {
    let html = normalize_newlines(html);
    let name = context_tag.to_ascii_lowercase();
    let context = Context {
        tag: TagId::of(&name),
        ns: namespace,
        node: Node::new(NodeKind::Element(ElementData {
            name,
            attributes: context_attrs
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                .collect(),
        })),
    };
    let mut builder = Builder::for_fragment(Tokenizer::new(&html, Ts::Data), context);
    builder.run();
    let root = builder.stack[0].node.clone();
    let children = std::mem::take(&mut root.borrow_mut().children);
    children
}

/// The namespace of an element in a tree this crate built. `svg` and `math`
/// elements are always SVG and MathML; any other element takes the namespace of
/// its parent, except where an HTML integration point (SVG `foreignObject`,
/// `desc`, `title`, a MathML `annotation-xml` with an HTML `encoding`) or a
/// MathML text integration point makes its children HTML elements.
///
/// `root_namespace` is the namespace of the topmost ancestor: [`Ns::Html`] for
/// a document's `html` element, or the namespace of a fragment's context
/// element when the tree is a fragment.
pub fn element_namespace(element: &NodeRef, root_namespace: Ns) -> Ns {
    // the chain of ancestors, outermost first
    let mut chain: Vec<NodeRef> = Vec::new();
    let mut node = Some(element.clone());
    while let Some(n) = node {
        node = parent_of(&n);
        chain.push(n);
    }
    // the namespace of each element in turn, and of its parent
    let mut parent: Option<(NodeRef, Ns)> = None;
    for n in chain.iter().rev() {
        let ns = namespace_in(n, parent.as_ref(), root_namespace);
        parent = Some((n.clone(), ns));
    }
    parent.map_or(root_namespace, |(_, ns)| ns)
}

/// The namespace `node` is created in below `parent` (None for the outermost
/// element, whose parent is taken to be in `root_namespace`).
fn namespace_in(node: &NodeRef, parent: Option<&(NodeRef, Ns)>, root_namespace: Ns) -> Ns {
    let (name, has_font_attrs, is_annotation_html) = {
        let n = node.borrow();
        match &n.kind {
            NodeKind::Element(e) => (
                e.name.clone(),
                e.attr("color").is_some() || e.attr("face").is_some() || e.attr("size").is_some(),
                e.name == "annotation-xml" && annotation_xml_is_html(node),
            ),
            _ => (String::new(), false, false),
        }
    };
    if name == "svg" {
        return Ns::Svg;
    }
    if name == "math" {
        return Ns::MathMl;
    }
    let tag = TagId::of(name.to_ascii_lowercase().as_str());
    let Some((parent, parent_ns)) = parent else {
        // no parent: an element of a foreign fragment, unless it is one of
        // the tags that never stay in foreign content
        return match root_namespace {
            Ns::Html => Ns::Html,
            _ if breaks_out(tag, has_font_attrs) => Ns::Html,
            _ => root_namespace,
        };
    };
    match parent_ns {
        Ns::Html => Ns::Html,
        Ns::Svg => {
            if is_html_integration_point(parent, TagId::of(&parent_tag(parent)), Ns::Svg)
                || breaks_out(tag, has_font_attrs)
            {
                Ns::Html
            } else {
                Ns::Svg
            }
        }
        Ns::MathMl => {
            let parent_tag = TagId::of(&parent_tag(parent));
            if is_mathml_text_integration_point(parent_tag, Ns::MathMl) {
                // mglyph and malignmark are the only MathML elements allowed here
                if matches!(tag, TagId::mglyph | TagId::malignmark) {
                    Ns::MathMl
                } else {
                    Ns::Html
                }
            } else if is_annotation_html || breaks_out(tag, has_font_attrs) {
                Ns::Html
            } else {
                Ns::MathMl
            }
        }
    }
}

fn parent_tag(parent: &NodeRef) -> String {
    if let NodeKind::Element(e) = &parent.borrow().kind {
        return e.name.clone();
    }
    String::new()
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use uf_dom::{find_by_tag, tag_name, walk};

    fn doc_tree(html: &str) -> NodeRef {
        parse_document(html)
    }

    fn element_names(root: &NodeRef) -> Vec<String> {
        walk(root)
            .iter()
            .filter(|n| uf_dom::is_element(n))
            .map(tag_name)
            .collect()
    }

    /// `tag_name` of a node's direct children: elements by name, the rest as
    /// `#text` / `#comment` / `#doctype`.
    fn child_tags(node: &NodeRef) -> Vec<String> {
        node.borrow().children.iter().map(tag_name).collect()
    }

    /// Elements on the longest chain below `root`, which is not counted.
    /// Iterative on purpose: the point of the limit is that deep trees must
    /// not need recursion.
    fn max_depth(root: &NodeRef) -> usize {
        let mut max = 0;
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((node, depth)) = stack.pop() {
            let children = node.borrow().children.clone();
            for child in children.iter().filter(|c| uf_dom::is_element(c)) {
                max = max.max(depth + 1);
                stack.push((child.clone(), depth + 1));
            }
        }
        max
    }

    /// The text directly inside `node`.
    fn text_of(node: &NodeRef) -> String {
        node.borrow()
            .children
            .iter()
            .filter_map(|c| match &c.borrow().kind {
                NodeKind::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    /// The elements named `tag` below `root`, in document order.
    fn elements_named(root: &NodeRef, tag: &str) -> Vec<NodeRef> {
        walk(root)
            .iter()
            .filter(|n| uf_dom::is_element(n) && tag_name(n) == tag)
            .cloned()
            .collect()
    }

    fn attrs(node: &NodeRef) -> Vec<(String, String)> {
        uf_dom::element_data(node)
            .map(|e| e.attributes.clone())
            .unwrap_or_default()
    }

    fn body(doc: &NodeRef) -> NodeRef {
        find_by_tag(doc, "body").expect("body")
    }

    #[test]
    fn basic_structure() {
        let doc = doc_tree("<html><body><h1>Title</h1><p>Hello</p></body></html>");
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "h1", "p"]);
    }

    #[test]
    fn attributes_quoted_unquoted_empty() {
        let doc = doc_tree(r#"<div id=a class="box big" disabled data-x='1 &amp; 2'>x</div>"#);
        let div = find_by_tag(&doc, "div").unwrap();
        let e = uf_dom::element_data(&div).unwrap();
        assert_eq!(e.attr("id"), Some("a"));
        assert_eq!(e.attr("class"), Some("box big"));
        assert_eq!(e.attr("disabled"), Some(""));
        assert_eq!(e.attr("data-x"), Some("1 & 2"));
    }

    #[test]
    fn duplicate_attribute_first_wins() {
        let doc = doc_tree(r#"<p class="one" class="two">t</p>"#);
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(uf_dom::element_data(&p).unwrap().attr("class"), Some("one"));
    }

    #[test]
    fn attribute_edge_cases() {
        // `/` ends the tag name and starts a "self-closing" that is not one
        let doc = doc_tree("<rdar://problem/6869687>");
        let el = elements_named(&doc, "rdar:").pop().unwrap();
        assert_eq!(
            attrs(&el),
            vec![("problem".into(), "".into()), ("6869687".into(), "".into())]
        );
        // `/` inside an unquoted value is part of the value
        let doc = doc_tree("<div a=b/>");
        assert_eq!(
            attrs(&elements_named(&doc, "div").pop().unwrap()),
            vec![("a".into(), "b/".into())]
        );
        // `<` is an ordinary attribute-name character
        let doc = doc_tree("<option><XH<optgroup></optgroup>");
        let option = find_by_tag(&doc, "option").unwrap();
        assert_eq!(child_tags(&option), vec!["xh<optgroup"]);
        // a tag cut off by the end of the input is dropped
        let doc = doc_tree("<p>x</p><div a=\"unterminated");
        assert!(find_by_tag(&doc, "div").is_none());
        // a NUL in a value is U+FFFD
        let doc = doc_tree("<div a=\"x\0y\">");
        assert_eq!(
            attrs(&find_by_tag(&doc, "div").unwrap()),
            vec![("a".into(), "x\u{FFFD}y".into())]
        );
    }

    #[test]
    fn void_elements_do_not_nest() {
        let doc = doc_tree("<p>a<br>b<img src=x>c</p>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "p", "br", "img"]
        );
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(p.borrow().children.len(), 5); // text, br, text, img, text
    }

    #[test]
    fn paragraph_auto_close_on_block() {
        let doc = doc_tree("<p>one<p>two<div>three</div>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "p", "p", "div"]
        );
    }

    #[test]
    fn list_items_close_each_other() {
        let doc = doc_tree("<ul><li>a<li>b<li>c</ul>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "ul", "li", "li", "li"]
        );
        let ul = find_by_tag(&doc, "ul").unwrap();
        assert_eq!(ul.borrow().children.len(), 3);
    }

    #[test]
    fn formatting_element_is_reconstructed_after_its_block_closes() {
        // `</div>` closes the `b` with it, but the `b` stays "active": the text
        // after the block is wrapped in a new `b`, as in browsers
        let doc = doc_tree("<div><b>bold</div>after");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "b", "b"]
        );
        let divs_and_bs = uf_dom::child_elements(&body(&doc));
        assert_eq!(divs_and_bs.len(), 2);
        assert_eq!(tag_name(&divs_and_bs[0]), "div");
        assert_eq!(tag_name(&divs_and_bs[1]), "b");
        assert_eq!(text_of(&divs_and_bs[1]), "after");
    }

    #[test]
    fn misnested_formatting_is_adopted() {
        // the adoption agency algorithm: the `b` that `</b>` closes is
        // rebuilt inside the paragraph around its content; what follows the
        // end tag goes into the paragraph, not into the rebuilt `b`
        let doc = doc_tree("<b>1<p>2</b>3");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "b", "p", "b"]
        );
        assert_eq!(child_tags(&body(&doc)), vec!["b", "p"]);
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(child_tags(&p), vec!["b", "#text"]);
        assert_eq!(text_of(&p), "3");
        assert_eq!(text_of(&elements_named(&p, "b").pop().unwrap()), "2");

        // one formatting element inside another: both are rebuilt in order
        let doc = doc_tree("<b>1<i>2<p>3</b>4");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "b", "i", "i", "p", "b"]
        );
        assert_eq!(child_tags(&body(&doc)), vec!["b", "i"]);
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(child_tags(&p), vec!["b", "#text"]);
        assert_eq!(text_of(&p), "4");
        assert_eq!(text_of(&elements_named(&p, "b").pop().unwrap()), "3");

        // attributes survive the rebuild
        let doc = doc_tree("<p>1<s id=\"A\">2<b id=\"B\">3</p>4</s>5</b>");
        assert_eq!(child_tags(&body(&doc)), vec!["p", "s", "b"]);
        let rebuilt = uf_dom::child_elements(&body(&doc));
        assert_eq!(attrs(&rebuilt[1]), vec![("id".into(), "A".into())]);
        assert_eq!(
            attrs(&uf_dom::child_elements(&rebuilt[1])[0]),
            vec![("id".into(), "B".into())]
        );
        assert_eq!(text_of(&uf_dom::child_elements(&rebuilt[1])[0]), "4");
        assert_eq!(attrs(&rebuilt[2]), vec![("id".into(), "B".into())]);
        assert_eq!(text_of(&rebuilt[2]), "5");
    }

    #[test]
    fn noahs_ark_clause() {
        // a fourth formatting element with the same name and attributes takes
        // the place of the first in the list of active formatting elements:
        // only the last three are rebuilt
        let doc = doc_tree("<p><font size=4><font size=4><font size=4><font size=4><p>X");
        let ps = elements_named(&doc, "p");
        assert_eq!(ps.len(), 2);
        // the rebuilt ones nest, the innermost holding the text
        let mut node = ps[1].clone();
        let mut fonts = 0;
        while let Some(font) = uf_dom::child_elements(&node).first().cloned() {
            assert_eq!(tag_name(&font), "font");
            node = font;
            fonts += 1;
        }
        assert_eq!(fonts, 3);
        assert_eq!(text_of(&node), "X");
    }

    #[test]
    fn table_content_is_foster_parented() {
        // what does not belong in a table goes in front of it
        let doc = doc_tree("<table>x<tr><td>a</td></tr></table>y");
        assert_eq!(child_tags(&body(&doc)), vec!["#text", "table", "#text"]);
        assert_eq!(text_of(&body(&doc)), "xy");
        // a cell straight in a table gets its row and section
        let doc = doc_tree("<table><th>a<td>b");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "tbody", "tr", "th", "td"]
        );
        // whitespace stays where the current node is: in the table before the
        // row, in the row inside it
        let doc = doc_tree("<table> <tr> </tr></table>");
        assert_eq!(
            child_tags(&find_by_tag(&doc, "table").unwrap()),
            vec!["#text", "tbody"]
        );
        assert_eq!(text_of(&find_by_tag(&doc, "tr").unwrap()), " ");
        // formatting elements opened in a table are rebuilt for foster parented text
        let doc = doc_tree("<table><b>x</b></table>");
        assert_eq!(child_tags(&body(&doc)), vec!["b", "table"]);
        assert_eq!(text_of(&find_by_tag(&doc, "b").unwrap()), "x");
    }

    #[test]
    fn select_mode() {
        let doc = doc_tree("<!doctype html><select><select>X");
        assert_eq!(child_tags(&body(&doc)), vec!["select", "#text"]);
        let doc = doc_tree("<!doctype html><select><input>X");
        assert_eq!(child_tags(&body(&doc)), vec!["select", "input", "#text"]);
        // in a table, a table tag closes the select
        let doc = doc_tree("<table><select><option>3</select></table>");
        assert_eq!(child_tags(&body(&doc)), vec!["select", "table"]);
    }

    #[test]
    fn template_content_stays_inside_the_template() {
        // what `</template>` leaves open is closed with it; what follows is
        // the template's sibling
        let doc = doc_tree("<div><template><div><span></template><b>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "template", "div", "span", "b"]
        );
        assert_eq!(
            child_tags(&find_by_tag(&doc, "div").unwrap()),
            vec!["template", "b"]
        );
        // a template in a table takes rows without table rules
        let doc = doc_tree("<table><template><tr><td>cell</td></tr></template></table>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "template", "tr", "td"]
        );
    }

    #[test]
    fn svg_and_mathml() {
        let doc = doc_tree(
            "<!doctype html><svg viewBox=\"0 0 1 1\"><g xml:lang=\"en\">\
             <foreignObject><div xlink:href=\"#a\"><b>x</b></div></foreignObject></g></svg>",
        );
        assert_eq!(
            element_names(&doc),
            vec![
                "html",
                "head",
                "body",
                "svg",
                "g",
                "foreignObject",
                "div",
                "b"
            ]
        );
        let ns = |tag: &str| {
            let node = elements_named(&doc, tag).pop().unwrap();
            element_namespace(&node, Ns::Html)
        };
        assert_eq!(ns("svg"), Ns::Svg);
        assert_eq!(ns("g"), Ns::Svg);
        assert_eq!(ns("foreignObject"), Ns::Svg);
        assert_eq!(ns("div"), Ns::Html);
        assert_eq!(ns("b"), Ns::Html);
        assert_eq!(
            attrs(&elements_named(&doc, "svg").pop().unwrap()),
            vec![("viewBox".into(), "0 0 1 1".into())]
        );
        assert_eq!(
            attrs(&elements_named(&doc, "g").pop().unwrap()),
            vec![("xml:lang".into(), "en".into())]
        );
        assert_eq!(
            attrs(&elements_named(&doc, "div").pop().unwrap()),
            vec![("xlink:href".into(), "#a".into())]
        );

        // a MathML text integration point takes HTML, except mglyph/malignmark
        let doc = doc_tree("<math><mi><b>x</b><mglyph/></mi></math>");
        let all: Vec<(String, Ns)> = walk(&doc)
            .iter()
            .filter(|n| uf_dom::is_element(n))
            .map(|n| (tag_name(n), element_namespace(n, Ns::Html)))
            .collect();
        assert_eq!(
            all,
            vec![
                ("html".into(), Ns::Html),
                ("head".into(), Ns::Html),
                ("body".into(), Ns::Html),
                ("math".into(), Ns::MathMl),
                ("mi".into(), Ns::MathMl),
                ("b".into(), Ns::Html),
                ("mglyph".into(), Ns::MathMl),
            ]
        );
        // `definitionurl` keeps its camel case on MathML
        let doc = doc_tree("<math definitionurl=\"u\"><mi definitionurl=\"v\"/>");
        assert_eq!(
            attrs(&find_by_tag(&doc, "math").unwrap()),
            vec![("definitionURL".into(), "u".into())]
        );

        // HTML tags leave SVG content
        let doc = doc_tree("<svg><p>x");
        assert_eq!(child_tags(&body(&doc)), vec!["svg", "p"]);
        assert_eq!(
            element_namespace(&find_by_tag(&doc, "p").unwrap(), Ns::Html),
            Ns::Html
        );
        // `<font>` only with color/face/size
        let doc = doc_tree("<svg><font></font><font color=red></font></svg>");
        let fonts = elements_named(&doc, "font");
        assert_eq!(element_namespace(&fonts[0], Ns::Html), Ns::Svg);
        assert_eq!(element_namespace(&fonts[1], Ns::Html), Ns::Html);
        // a self-closing flag counts in foreign content
        let doc = doc_tree("<svg><path/><g></g></svg><p>");
        assert_eq!(
            child_tags(&find_by_tag(&doc, "svg").unwrap()),
            vec!["path", "g"]
        );
    }

    #[test]
    fn script_data_comment_states() {
        // `<!--` in script data escapes it, and `<script>` inside that comment
        // double-escapes it: the first `</script>` only ends the double escape
        let doc = doc_tree("<script><!--<script></script><script></script></script>x");
        assert_eq!(
            text_of(&find_by_tag(&doc, "script").unwrap()),
            "<!--<script></script><script></script>"
        );
        assert_eq!(child_tags(&body(&doc)), vec!["#text"]);
        assert_eq!(text_of(&body(&doc)), "x");
        let doc = doc_tree("<script><!--<script>---</script></script>x");
        assert_eq!(
            text_of(&find_by_tag(&doc, "script").unwrap()),
            "<!--<script>---</script>"
        );
        assert_eq!(text_of(&body(&doc)), "x");
        // only "script" double-escapes
        let doc = doc_tree("<script><!--<scr'+'ipt></script>--></script>");
        assert_eq!(
            text_of(&find_by_tag(&doc, "script").unwrap()),
            "<!--<scr'+'ipt>"
        );
        assert_eq!(text_of(&body(&doc)), "-->");
        let doc = doc_tree("<script>a='<b' && c > d; <!-- x --></script>y");
        assert_eq!(
            text_of(&find_by_tag(&doc, "script").unwrap()),
            "a='<b' && c > d; <!-- x -->"
        );
        assert_eq!(text_of(&body(&doc)), "y");
    }

    #[test]
    fn comment_end_states() {
        let comment = |html: &str| {
            walk(&doc_tree(html))
                .iter()
                .find_map(|n| match &n.borrow().kind {
                    NodeKind::Comment(c) => Some(c.clone()),
                    _ => None,
                })
                .expect("a comment")
        };
        assert_eq!(comment("<!-- a -->"), " a ");
        assert_eq!(comment("<!-- a --!>"), " a ");
        assert_eq!(comment("<!-- a --x -->"), " a --x ");
        assert_eq!(comment("<!-- a --->"), " a -");
        assert_eq!(comment("<!--->"), "");
        assert_eq!(comment("<!---->"), "");
        // `<!--` inside a comment: the `!` is lost, the two dashes kept
        assert_eq!(comment("<!-- a <!-- b -->"), " a <-- b ");
        assert_eq!(comment("<!-- a"), " a");
        assert_eq!(comment("<!---"), "");
        // a NUL in a comment is U+FFFD
        assert_eq!(comment("<!-- a\0b -->"), " a\u{FFFD}b ");
        // bogus comments
        assert_eq!(comment("<?xml version=\"1.0\">"), "?xml version=\"1.0\"");
        assert_eq!(comment("</ COMMENT >"), " COMMENT ");
        assert_eq!(comment("<!x>"), "x");
        assert_eq!(comment("<!"), "");
    }

    #[test]
    fn stray_markup() {
        // `</>` is dropped, `</` at the end is text; an end tag before the
        // document has its `html` element is ignored
        let doc = doc_tree("</p>a</>b</");
        assert_eq!(child_tags(&body(&doc)), vec!["#text"]);
        assert_eq!(text_of(&body(&doc)), "ab</");
    }

    #[test]
    fn cdata_in_html_content_is_a_comment() {
        // outside foreign content `<![CDATA[` is a bogus comment
        let doc = doc_tree("<div><![CDATA[x < y & z]]>tail</div>");
        let div = find_by_tag(&doc, "div").unwrap();
        assert_eq!(child_tags(&div), vec!["#comment", "#text"]);
        assert_eq!(
            div.borrow().children[0].borrow().kind,
            NodeKind::Comment("[CDATA[x < y & z]]".into())
        );
        assert_eq!(text_of(&div), "tail");
        // in SVG it is text
        let doc = doc_tree("<svg><![CDATA[x < y & z]]></svg>");
        assert_eq!(text_of(&find_by_tag(&doc, "svg").unwrap()), "x < y & z");
    }

    #[test]
    fn doctype_identifiers() {
        let doctype = |html: &str| {
            walk(&doc_tree(html))
                .iter()
                .find_map(|n| match &n.borrow().kind {
                    NodeKind::Doctype(d) => Some(d.clone()),
                    _ => None,
                })
                .expect("a doctype")
        };
        assert_eq!(doctype("<!DOCTYPE html>"), "html");
        assert_eq!(doctype("<!dOctYpE HtMl>"), "html");
        assert_eq!(doctype("<!DOCTYPE>"), "");
        assert_eq!(doctype("<!DOCTYPE potato>"), "potato");
        assert_eq!(doctype("<!DOCTYPE potato SYSTEMtaco \"ddd\">"), "potato");
        let text = doctype(
            "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01//EN\"\
             \"http://www.w3.org/TR/html4/strict.dtd\">",
        );
        assert_eq!(
            text,
            "html \"-//W3C//DTD HTML 4.01//EN\" \"http://www.w3.org/TR/html4/strict.dtd\""
        );
        assert_eq!(
            parse_doctype_text(&text),
            (
                "html",
                "-//W3C//DTD HTML 4.01//EN",
                "http://www.w3.org/TR/html4/strict.dtd"
            )
        );
        // only the first doctype counts
        let doc = doc_tree("<!DOCTYPE html><html><!DOCTYPE html>");
        assert_eq!(
            walk(&doc)
                .iter()
                .filter(|n| matches!(n.borrow().kind, NodeKind::Doctype(_)))
                .count(),
            1
        );
    }

    #[test]
    fn quirks_mode_keeps_a_table_inside_an_open_paragraph() {
        // the one place the doctype changes the tree: without a standards
        // doctype, `<table>` does not close an open `<p>`
        let inside =
            |html: &str| child_tags(&find_by_tag(&doc_tree(html), "p").unwrap()) == vec!["table"];
        assert!(inside("<p><table></table>"));
        assert!(inside("<!DOCTYPE potato><p><table>"));
        assert!(!inside("<!DOCTYPE html><p><table></table>"));
        assert!(!inside(
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Frameset//EN\"><p><table>"
        ));
    }

    #[test]
    fn frameset_replaces_body() {
        let doc = doc_tree("<!doctype html><frameset><frame><noframes>x</noframes></frameset><p>a");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "frameset", "frame", "noframes"]
        );
        // once there is body content, a frameset is ignored
        let doc = doc_tree("<!doctype html><body><p>a</p></body><frameset>");
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "p"]);
    }

    #[test]
    fn leading_newline_is_dropped_in_pre_and_textarea() {
        let doc = doc_tree(
            "<!doctype html><pre>\nA</pre><pre>\n\nB</pre><textarea>\nC</textarea><p>\nD</p>",
        );
        let pres = elements_named(&doc, "pre");
        assert_eq!(text_of(&pres[0]), "A");
        assert_eq!(text_of(&pres[1]), "\nB");
        assert_eq!(text_of(&find_by_tag(&doc, "textarea").unwrap()), "C");
        assert_eq!(text_of(&find_by_tag(&doc, "p").unwrap()), "\nD");
        // the newline a character reference denotes counts too
        let doc = doc_tree("<!doctype html><pre>&#10;&#x0a;A</pre>");
        assert_eq!(text_of(&find_by_tag(&doc, "pre").unwrap()), "\nA");
    }

    #[test]
    fn image_is_img() {
        let doc = doc_tree("<p><image></p>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "p", "img"]
        );
    }

    #[test]
    fn nul_and_control_characters_in_text() {
        // a NUL in text is U+FFFD, in the tree-building modes that ignore
        // character tokens it is dropped
        let doc = doc_tree("<!doctype html>\0<body>\0a\0a<frameset></frameset>");
        assert_eq!(child_tags(&body(&doc)), vec!["#text"]);
        assert_eq!(text_of(&body(&doc)), "aa");
        let doc = doc_tree("<p>a\0b");
        assert_eq!(text_of(&find_by_tag(&doc, "p").unwrap()), "ab");
        // in foreign content it is U+FFFD
        let doc = doc_tree("<svg>a\0b</svg>");
        assert_eq!(text_of(&find_by_tag(&doc, "svg").unwrap()), "a\u{FFFD}b");
    }

    #[test]
    fn entities_named_numeric_hex() {
        let doc = doc_tree("<p>a &amp; b &#65; &#x42; &copy; &unknown; &lt</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        let kind = p.borrow().children[0].borrow().kind.clone();
        assert_eq!(
            kind,
            NodeKind::Text("a & b A B \u{00a9} &unknown; <".into())
        );
    }

    #[test]
    fn named_references_longest_match() {
        // the longest name wins; a legacy one matches without `;`
        assert_eq!(
            decode_entities("I'm &notit; I tell you"),
            "I'm \u{ac}it; I tell you"
        );
        assert_eq!(
            decode_entities("I'm &notin; I tell you"),
            "I'm \u{2209} I tell you"
        );
        assert_eq!(decode_entities("&lang;&rang;"), "\u{27e8}\u{27e9}");
        assert_eq!(
            decode_entities("&NotEqualTilde;&ThickSpace;&Gopf;"),
            "\u{2242}\u{338}\u{205f}\u{200a}\u{1d53d}"
        );
        // in an attribute, a legacy reference is not decoded before `=` or a letter
        assert_eq!(
            decode_entities_in("<div bar=\"ZZ&pound_id=23\">", false),
            "<div bar=\"ZZ\u{a3}_id=23\">"
        );
        assert_eq!(
            decode_entities_in("<div bar=\"ZZ&pound=23\">", false),
            "<div bar=\"ZZ&pound=23\">"
        );
        assert_eq!(
            decode_entities("<div>ZZ&pound=23</div>"),
            "<div>ZZ\u{a3}=23</div>"
        );
        assert_eq!(decode_entities("FOO&&&&gt;BAR"), "FOO&&&>BAR");
    }

    #[test]
    fn numeric_references_use_windows1252_table() {
        // one entry per value 0x80..=0x9F; a value Windows-1252 has no
        // character for stays the control it is
        let expected = "\u{20AC}\u{0081}\u{201A}\u{0192}\u{201E}\u{2026}\u{2020}\u{2021}\
            \u{02C6}\u{2030}\u{0160}\u{2039}\u{0152}\u{008D}\u{017D}\u{008F}\
            \u{0090}\u{2018}\u{2019}\u{201C}\u{201D}\u{2022}\u{2013}\u{2014}\
            \u{02DC}\u{2122}\u{0161}\u{203A}\u{0153}\u{009D}\u{017E}\u{0178}";
        let input: String = (0x80..=0x9Fu32).map(|n| format!("&#{n};")).collect();
        assert_eq!(decode_entities(&input), expected);
        // the ones that show up in real-world content
        assert_eq!(decode_entities("&#150; &#146;"), "\u{2013} \u{2019}");
        assert_eq!(decode_entities("&#x96; &#x85;"), "\u{2013} \u{2026}");
    }

    #[test]
    fn numeric_references_invalid_become_replacement_char() {
        let fffd = "\u{FFFD}";
        let many = format!("{fffd} {fffd} {fffd} {fffd} {fffd}");
        assert_eq!(
            decode_entities("&#0; &#xD800; &#xDFFF; &#x110000; &#1114112;"),
            many
        );
        // a number too large for a u32 is still one replacement character
        assert_eq!(decode_entities("&#99999999999999999999;"), fffd);
        // valid edge values are kept (a reference to CR is not an input newline)
        assert_eq!(
            decode_entities("&#x10FFFF; &#13; &#1;"),
            "\u{10FFFF} \r \u{1}"
        );
        // no digits at all: literal text
        assert_eq!(decode_entities("&#; &#x; &#"), "&#; &#x; &#");
    }

    #[test]
    fn numeric_references_without_semicolon() {
        assert_eq!(decode_entities("&#65"), "A");
        assert_eq!(decode_entities("&#65bc &#x41z"), "Abc Az");
        assert_eq!(decode_entities_in("&#65=", false), "A=");
        // the digits decide where the reference ends
        assert_eq!(decode_entities("&#1234"), "\u{4D2}");
        // in a document, in text and in an attribute value
        let doc = doc_tree("<p title=\"a&#65b\">&#150;x</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(uf_dom::attr(&p, "title"), Some("aAb".into()));
        let kind = p.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("\u{2013}x".into()));
    }

    #[test]
    fn comments_preserved() {
        let doc = doc_tree("<!-- hello --><p>x</p>");
        let has_comment = walk(&doc)
            .iter()
            .any(|n| matches!(&n.borrow().kind, NodeKind::Comment(c) if c == " hello "));
        assert!(has_comment);
    }

    #[test]
    fn comment_after_text() {
        // text before a comment stays text, the comment is only the comment,
        // and nothing after it is skipped (multi-byte text used to panic here)
        for (before, comment, after) in [
            ("abc", " c ", "d"),
            ("ab\u{4e2d}", " e ", "f"),
            (" \n", "", "!"),
        ] {
            let html = format!("<p>{before}<!--{comment}-->{after}</p>");
            let doc = doc_tree(&html);
            let p = find_by_tag(&doc, "p").unwrap();
            assert_eq!(
                child_tags(&p),
                vec!["#text", "#comment", "#text"],
                "{html:?}"
            );
            let children = p.borrow().children.clone();
            assert_eq!(children[0].borrow().kind, NodeKind::Text(before.into()));
            assert_eq!(children[1].borrow().kind, NodeKind::Comment(comment.into()));
            assert_eq!(children[2].borrow().kind, NodeKind::Text(after.into()));
        }
    }

    #[test]
    fn script_raw_text_keeps_angle_brackets() {
        let doc = doc_tree("<script>if (a < b && c > d) { x(); }</script><p>after</p>");
        let script = find_by_tag(&doc, "script").unwrap();
        let kind = script.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("if (a < b && c > d) { x(); }".into()));
        // <script> before any body content belongs to the implied <head>
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "script", "body", "p"]
        );
    }

    #[test]
    fn style_raw_text() {
        let doc = doc_tree("<style>p > a { color: red; }</style>");
        let style = find_by_tag(&doc, "style").unwrap();
        let kind = style.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("p > a { color: red; }".into()));
    }

    #[test]
    fn rcdata_decodes_entities_but_has_no_tags() {
        let doc = doc_tree(
            "<textarea>a &amp; &lt;b&gt; &#65;<i>x</i></textarea><title>T &copy; U</title>",
        );
        let textarea = find_by_tag(&doc, "textarea").unwrap();
        let kind = textarea.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("a & <b> A<i>x</i>".into()));
        let title = find_by_tag(&doc, "title").unwrap();
        let kind = title.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("T \u{00a9} U".into()));
        // `<i>` was text, never an element
        assert!(find_by_tag(&doc, "i").is_none());
    }

    #[test]
    fn raw_text_stays_raw() {
        let doc = doc_tree("<script>if (a &lt; b) x();</script><xmp>&amp;</xmp>");
        let script = find_by_tag(&doc, "script").unwrap();
        let kind = script.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("if (a &lt; b) x();".into()));
        let xmp = find_by_tag(&doc, "xmp").unwrap();
        let kind = xmp.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("&amp;".into()));
    }

    #[test]
    fn newlines_normalized_before_tokenizing() {
        // CRLF and a lone CR are newlines: a tag split by either still parses
        let doc = doc_tree("<pre>a\r\nb\rc\nd</pre><div\r\nid=x>text</div>");
        let pre = find_by_tag(&doc, "pre").unwrap();
        let kind = pre.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("a\nb\nc\nd".into()));
        let div = find_by_tag(&doc, "div").unwrap();
        assert_eq!(uf_dom::element_data(&div).unwrap().attr("id"), Some("x"));
        // a character reference to CR is not an input newline and is kept
        assert_eq!(decode_entities("&#13;&#xD;"), "\r\r");
        // fragments take the same path
        let nodes = parse_fragment("<p>a\r\nb</p>");
        let p = &nodes[0];
        let kind = p.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("a\nb".into()));
    }

    #[test]
    fn doctype_captured() {
        let doc = doc_tree("<!DOCTYPE html><html></html>");
        assert!(walk(&doc)
            .iter()
            .any(|n| matches!(n.borrow().kind, NodeKind::Doctype(_))));
    }

    #[test]
    fn implied_html_head_and_body() {
        // Without <html>/<head>/<body> the document still gets them, so a
        // consumer of the Document's single element child sees every element,
        // not only the first — and bare text is not lost either.
        let doc = doc_tree("<div>a</div><div>b</div><p>c</p>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "div", "p"]
        );
        assert_eq!(child_tags(&doc), vec!["html"]);
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let head = find_by_tag(&doc, "head").unwrap();
        assert!(head.borrow().children.is_empty());
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div", "div", "p"]);

        let doc = doc_tree("Hello");
        assert_eq!(element_names(&doc), vec!["html", "head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        let kind = body.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("Hello".into()));
    }

    #[test]
    fn head_and_body_always_present() {
        // both may be empty, and `head` always comes before `body`
        for html in [
            "<html>",
            "<html></html>",
            "<head></head>",
            "<body></body>",
            "</body>",
        ] {
            let doc = doc_tree(html);
            assert_eq!(child_tags(&doc), vec!["html"], "{html:?}");
            let root = find_by_tag(&doc, "html").unwrap();
            assert_eq!(child_tags(&root), vec!["head", "body"], "{html:?}");
            let head = find_by_tag(&doc, "head").unwrap();
            assert!(head.borrow().children.is_empty(), "{html:?}");
            let body = find_by_tag(&doc, "body").unwrap();
            assert!(body.borrow().children.is_empty(), "{html:?}");
        }
        // head-only content still leaves an (empty) body
        let doc = doc_tree("<title>T</title>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        // created where the source puts them rather than up front, so
        // comments around them stay where they are
        let doc = doc_tree("<html><!--a--><head></head><!--b--><p>x</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(
            child_tags(&html),
            vec!["#comment", "head", "#comment", "body"]
        );
        // a fragment never gets them
        let nodes = parse_fragment("<div>");
        assert_eq!(nodes.len(), 1);
        assert_eq!(tag_name(&nodes[0]), "div");
    }

    #[test]
    fn empty_documents_still_have_html_head_body() {
        // `html` is not created by content alone: a document without a single
        // content token still ends as html > (head, body)
        for html in ["", "  ", "\n", "<!DOCTYPE html>", "<!--c-->"] {
            let doc = doc_tree(html);
            let elements = uf_dom::child_elements(&doc);
            assert_eq!(elements.len(), 1, "{html:?}");
            assert_eq!(tag_name(&elements[0]), "html", "{html:?}");
            assert_eq!(child_tags(&elements[0]), vec!["head", "body"], "{html:?}");
            let head = find_by_tag(&doc, "head").unwrap();
            assert!(head.borrow().children.is_empty(), "{html:?}");
            let body = find_by_tag(&doc, "body").unwrap();
            assert!(body.borrow().children.is_empty(), "{html:?}");
        }
        // whatever came before `html` stays on the Document, in order
        let doc = doc_tree("\n<!DOCTYPE html>\n<!--c-->\n");
        assert_eq!(child_tags(&doc), vec!["#doctype", "#comment", "html"]);
        // a fragment implies nothing, ever
        for html in ["", "  ", "<!DOCTYPE html>", "<!--c-->"] {
            let nodes = parse_fragment(html);
            assert!(
                nodes
                    .iter()
                    .all(|n| walk(n).iter().all(|m| !uf_dom::is_element(m))),
                "{html:?}"
            );
        }
    }

    #[test]
    fn implied_head() {
        let doc = doc_tree("<title>T</title><p>p</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let head = find_by_tag(&doc, "head").unwrap();
        assert_eq!(child_tags(&head), vec!["title"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p"]);
    }

    #[test]
    fn head_element_content_stays_inside_it() {
        let doc = doc_tree(
            "<title>T &amp; U</title><style>p { }</style><meta charset=\"utf-8\"><p>body</p>",
        );
        let head = find_by_tag(&doc, "head").unwrap();
        assert_eq!(child_tags(&head), vec!["title", "style", "meta"]);
        let title = find_by_tag(&doc, "title").unwrap();
        let kind = title.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("T & U".into()));
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p"]);
    }

    #[test]
    fn explicit_document_and_merged_attributes() {
        let doc = doc_tree(
            "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>T</title>\
             </head><body class=\"x\"><p>Hi</p></body></html>",
        );
        assert_eq!(child_tags(&doc), vec!["#doctype", "html"]);
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "meta", "title", "body", "p"]
        );
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(uf_dom::attr(&html, "lang"), Some("en".into()));
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(uf_dom::attr(&body, "class"), Some("x".into()));
        assert_eq!(child_tags(&body), vec!["p"]);

        // explicit tags arriving after the elements were implied are merged
        let doc = doc_tree("<p>a</p><html lang=\"en\" id=\"root\"><body class=\"x\">");
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "p"]);
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(uf_dom::attr(&html, "lang"), Some("en".into()));
        assert_eq!(uf_dom::attr(&html, "id"), Some("root".into()));
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(uf_dom::attr(&body, "class"), Some("x".into()));
    }

    #[test]
    fn content_after_body_end_tag_goes_into_body() {
        let doc = doc_tree("<html><body><p>a</p></body><p>b</p></html>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "p"]);
    }

    #[test]
    fn head_and_body_end_tags_pop_back_to_html() {
        let doc = doc_tree("<html><head><title>T</title></head><!--c--><p>a</p></body><p>b</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "#comment", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "p"]);
    }

    #[test]
    fn whitespace_before_head_and_body_is_dropped() {
        let doc = doc_tree("\n  <!DOCTYPE html>\n  <!-- top -->\n  <div>x</div>\n  ");
        // the Document only ever gets the doctype, leading comments and `html`
        assert_eq!(child_tags(&doc), vec!["#doctype", "#comment", "html"]);
        let html = find_by_tag(&doc, "html").unwrap();
        // the whitespace before them is dropped, the (empty) head is not
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        // whitespace inside the body is kept
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div", "#text"]);
    }

    #[test]
    fn whitespace_in_and_after_head_is_kept() {
        let doc = doc_tree("<title>T</title>\n<meta charset=\"x\">\n</head>\n<p>p</p>");
        let head = find_by_tag(&doc, "head").unwrap();
        assert_eq!(child_tags(&head), vec!["title", "#text", "meta", "#text"]);
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "#text", "body"]);
        // a whitespace-only fragment of a mixed text token stays where the
        // mode puts whitespace; the rest starts the body
        let doc = doc_tree("<title>T</title>\n x");
        assert_eq!(text_of(&find_by_tag(&doc, "head").unwrap()), "\n ");
        assert_eq!(text_of(&find_by_tag(&doc, "body").unwrap()), "x");
    }

    #[test]
    fn after_html_end_tag() {
        // content after </html> is still body content
        let doc = doc_tree("<html><body><p>a</p></body></html><p>b</p>");
        let html = find_by_tag(&doc, "html").unwrap();
        assert_eq!(child_tags(&html), vec!["head", "body"]);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "p"]);
        // a comment after `</html>` is the Document's, the whitespace before
        // it the body's (as in browsers)
        let doc = doc_tree("<html><body>x</body></html>\n<!-- after -->");
        assert_eq!(child_tags(&doc), vec!["html", "#comment"]);
        assert_eq!(text_of(&find_by_tag(&doc, "body").unwrap()), "x\n");
        // before `</html>`, a comment after `</body>` is the html element's
        let doc = doc_tree("<html><body>x</body><!-- c --></html>");
        assert_eq!(
            child_tags(&find_by_tag(&doc, "html").unwrap()),
            vec!["head", "body", "#comment"]
        );
    }

    #[test]
    fn fragments_have_no_implied_elements() {
        let names = |nodes: &[NodeRef]| -> Vec<String> { nodes.iter().map(tag_name).collect() };
        assert_eq!(
            names(&parse_fragment("<div>a</div><div>b</div><p>c</p>")),
            vec!["div", "div", "p"]
        );
        let nodes = parse_fragment("Hello");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].borrow().kind, NodeKind::Text("Hello".into()));
        assert_eq!(
            names(&parse_fragment(
                "<title>T</title><meta charset=\"x\"><p>p</p>"
            )),
            vec!["title", "meta", "p"]
        );
        // <html>/<body> merge into the elements a document would have, which a
        // fragment does not: they are ignored, their content is the fragment
        assert_eq!(
            names(&parse_fragment("<html><body><p>x</p></body></html>")),
            vec!["p"]
        );
    }

    #[test]
    fn fragment_context_decides_the_rules() {
        let names = |nodes: &[NodeRef]| -> Vec<String> { nodes.iter().map(tag_name).collect() };
        // a cell gets its row, and in a table its section
        let nodes = parse_fragment_in("<td>x", "table", Ns::Html, &[]);
        assert_eq!(element_names(&nodes[0]), vec!["tbody", "tr", "td"]);
        assert_eq!(
            names(&parse_fragment_in("</tr><td>", "tr", Ns::Html, &[])),
            vec!["td"]
        );
        // stray text in a colgroup is dropped
        assert_eq!(
            names(&parse_fragment_in("foo<col>", "colgroup", Ns::Html, &[])),
            vec!["col"]
        );
        // a `select` context starts in "in body" (as html5lib's tests expect)
        assert_eq!(
            names(&parse_fragment_in(
                "<keygen><option>",
                "select",
                Ns::Html,
                &[]
            )),
            vec!["keygen", "option"]
        );
        // the context's tokenizer state
        let nodes = parse_fragment_in("a<b>c", "style", Ns::Html, &[]);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].borrow().kind, NodeKind::Text("a<b>c".into()));
        // SVG context: elements are SVG unless they leave foreign content (a
        // `p` leaves it, and goes in front of the `svg`)
        let nodes = parse_fragment_in("<svg><p>", "svg", Ns::Svg, &[]);
        assert_eq!(names(&nodes), vec!["svg", "p"]);
        assert_eq!(element_namespace(&nodes[0], Ns::Svg), Ns::Svg);
        assert_eq!(element_namespace(&nodes[1], Ns::Svg), Ns::Html);
        let nodes = parse_fragment_in("<svg><g/></svg>", "div", Ns::Html, &[]);
        let g = &uf_dom::child_elements(&nodes[0])[0];
        assert_eq!(element_namespace(g, Ns::Svg), Ns::Svg);
        let nodes = parse_fragment_in("<font></font>X", "path", Ns::Svg, &[]);
        assert_eq!(names(&nodes), vec!["font", "#text"]);
        assert_eq!(element_namespace(&nodes[0], Ns::Svg), Ns::Svg);
        // an annotation-xml with an HTML encoding is an HTML integration point
        let nodes = parse_fragment_in(
            "<div></div>",
            "annotation-xml",
            Ns::MathMl,
            &[("encoding", "application/xhtml+xml")],
        );
        assert_eq!(names(&nodes), vec!["div"]);
        assert_eq!(element_namespace(&nodes[0], Ns::MathMl), Ns::Html);
    }

    #[test]
    fn uppercase_tags_lowered() {
        let doc = doc_tree("<DIV CLASS=\"X\"><P>Hi</P></DIV>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "p"]
        );
    }

    #[test]
    fn self_closing_non_void() {
        // the flag is ignored on an HTML element: the element stays open
        let doc = doc_tree("<div><span/>tail</div>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "div", "span"]
        );
        let span = find_by_tag(&doc, "span").unwrap();
        assert_eq!(text_of(&span), "tail");
        assert_eq!(
            uf_dom::child_elements(&find_by_tag(&doc, "div").unwrap()).len(),
            1
        );
    }

    #[test]
    fn text_coalesced_across_tokens() {
        let doc = doc_tree("<p>hello <b>x</b> world</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        // children: text("hello "), b, text(" world")
        assert_eq!(p.borrow().children.len(), 3);
        let kind = p.borrow().children[2].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text(" world".into()));
    }

    #[test]
    fn fragment_parse() {
        let nodes = parse_fragment("a<b>b</b><i>c</i>");
        assert_eq!(nodes.len(), 3);
    }

    #[test]
    fn lone_lt_is_text() {
        let doc = doc_tree("<p>3 < 5 and a< b</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        let all_text: String = p
            .borrow()
            .children
            .iter()
            .filter_map(|c| match &c.borrow().kind {
                NodeKind::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(all_text, "3 < 5 and a< b");
    }

    #[test]
    fn unterminated_raw_text_takes_rest() {
        let doc = doc_tree("<script>var x = 1;");
        let script = find_by_tag(&doc, "script").unwrap();
        let kids = script.borrow().children.len();
        assert_eq!(kids, 1);
    }

    #[test]
    fn table_rows() {
        let doc = doc_tree("<table><tr><td>a<td>b<tr><td>c</table>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "tbody", "tr", "td", "td", "tr", "td"]
        );
    }

    #[test]
    fn table_row_closes_open_cell() {
        // the second row is a sibling of the first, not nested in its cell
        let doc = doc_tree("<table><tr><td>a<tr><td>b</table>");
        let tbody = find_by_tag(&doc, "tbody").unwrap();
        let rows = uf_dom::child_elements(&tbody);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(child_tags(row), vec!["td"]);
        }
    }

    #[test]
    fn implied_tbody_wraps_rows_directly_in_table() {
        let doc = doc_tree("<table><tr><td>a</td></tr><tr><td>b</td></tr></table>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "tbody", "tr", "td", "tr", "td"]
        );
        // a row inside a table section is not wrapped again
        let doc = doc_tree("<table><thead><tr><td>h</table>");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "thead", "tr", "td"]
        );
        // a table section ends the open row and cell
        let doc = doc_tree("<table><thead><tr><td>a<tbody><tr><td>b");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "table", "thead", "tr", "td", "tbody", "tr", "td"]
        );
        // fragments get it too
        let nodes = parse_fragment("<table><tr><td>x");
        assert_eq!(element_names(&nodes[0]), vec!["table", "tbody", "tr", "td"]);
    }

    #[test]
    fn headings_close_open_heading() {
        let doc = doc_tree("<h1>a<h2>b<h3>c");
        assert_eq!(
            element_names(&doc),
            vec!["html", "head", "body", "h1", "h2", "h3"]
        );
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["h1", "h2", "h3"]);
        // a heading still closes an open paragraph
        let doc = doc_tree("<p>a<h1>b</h1>");
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "h1"]);
    }

    #[test]
    fn anchor_closes_open_anchor() {
        let doc = doc_tree("<a href=\"1\">x<a href=\"2\">y");
        let body = find_by_tag(&doc, "body").unwrap();
        let links = uf_dom::child_elements(&body);
        assert_eq!(links.len(), 2);
        assert_eq!(uf_dom::attr(&links[0], "href"), Some("1".into()));
        assert_eq!(uf_dom::attr(&links[1], "href"), Some("2".into()));
    }

    #[test]
    fn more_tags_close_open_paragraph() {
        for tag in ["center", "summary", "search", "listing", "plaintext", "xmp"] {
            let doc = doc_tree(&format!("<p>a<{tag}>b"));
            let body = find_by_tag(&doc, "body").unwrap();
            assert_eq!(
                child_tags(&body),
                vec!["p", tag],
                "<{tag}> must close the <p>"
            );
        }
    }

    #[test]
    fn option_group_closes_open_option() {
        let doc = doc_tree("<select><option>a<optgroup label=\"g\"><option>b</select>");
        let select = find_by_tag(&doc, "select").unwrap();
        assert_eq!(child_tags(&select), vec!["option", "optgroup"]);
        let optgroup = find_by_tag(&doc, "optgroup").unwrap();
        assert_eq!(child_tags(&optgroup), vec!["option"]);
    }

    #[test]
    fn end_br_is_a_br() {
        let doc = doc_tree("<p>a</br>b</p>");
        let p = find_by_tag(&doc, "p").unwrap();
        assert_eq!(child_tags(&p), vec!["#text", "br", "#text"]);
        assert_eq!(
            p.borrow().children[1].borrow().kind.clone(),
            NodeKind::Element(ElementData::new("br"))
        );
        // `</br>` never closes anything
        assert_eq!(element_names(&doc), vec!["html", "head", "body", "p", "br"]);
    }

    #[test]
    fn end_p_without_open_p_inserts_empty_p() {
        let doc = doc_tree("<div></p>x</div>");
        let div = find_by_tag(&doc, "div").unwrap();
        // the paragraph is empty: what follows is not inside it
        assert_eq!(child_tags(&div), vec!["p", "#text"]);
        let p = find_by_tag(&doc, "p").unwrap();
        assert!(p.borrow().children.is_empty());
        // in an open `p` it is closed as usual
        let doc = doc_tree("<p>a</p>b");
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p", "#text"]);
        // before the document has its `html` element the end tag is ignored
        let doc = doc_tree("</p><p>a</p>");
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["p"]);
    }

    #[test]
    fn end_tag_of_a_special_element_is_ignored_above_an_open_one() {
        // `</menuitem>` does not close the open `p` (a special element) to
        // reach the menuitem
        let doc = doc_tree("<!doctype html><menuitem><p></menuitem>x");
        assert_eq!(
            child_tags(&find_by_tag(&doc, "menuitem").unwrap()),
            vec!["p"]
        );
        assert_eq!(text_of(&find_by_tag(&doc, "p").unwrap()), "x");
        // an ordinary element in between is closed
        let doc = doc_tree("<!doctype html><menuitem><asdf></menuitem>x");
        assert_eq!(
            child_tags(&find_by_tag(&doc, "menuitem").unwrap()),
            vec!["asdf"]
        );
        assert_eq!(text_of(&body(&doc)), "x");
    }

    #[test]
    fn nesting_depth_is_limited() {
        let doc = doc_tree(&"<div>".repeat(50_000));
        assert_eq!(max_depth(&doc), MAX_DEPTH);

        // what follows the over-deep part is unaffected: the end tags of the
        // dropped elements pop nothing
        let html = format!(
            "{}{}<p>after</p>",
            "<div>".repeat(600),
            "</div>".repeat(600)
        );
        let doc = doc_tree(&html);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div", "p"]);

        // content of a dropped element goes to its deepest real ancestor
        let html = format!("{}tail{}", "<div>".repeat(520), "</div>".repeat(520));
        let doc = doc_tree(&html);
        let mut node = find_by_tag(&doc, "body").unwrap();
        while let Some(child) = uf_dom::child_elements(&node).into_iter().next() {
            node = child;
        }
        assert_eq!(child_tags(&node), vec!["#text"]);
        assert_eq!(max_depth(&doc), MAX_DEPTH);

        // end tags inside the dropped part match their own element
        let html = format!(
            "{}<span></span><b></b>{}",
            "<div>".repeat(520),
            "</div>".repeat(520)
        );
        let doc = doc_tree(&html);
        let body = find_by_tag(&doc, "body").unwrap();
        assert_eq!(child_tags(&body), vec!["div"]);
        assert!(find_by_tag(&doc, "span").is_none());

        // fragments are limited the same way
        let nodes = parse_fragment(&"<i>".repeat(5_000));
        assert_eq!(nodes.len(), 1);
        assert_eq!(max_depth(&nodes[0]) + 1, MAX_DEPTH);

        // a dropped element's text content is still plain text for a raw text
        // element, and its end tag does not close a real ancestor
        let html = format!(
            "{}<style><div></style></div>{}",
            "<div>".repeat(MAX_DEPTH),
            "</div>".repeat(MAX_DEPTH)
        );
        let doc = doc_tree(&html);
        assert_eq!(max_depth(&doc), MAX_DEPTH);
        assert!(find_by_tag(&doc, "style").is_none());
        assert!(find_by_tag(&doc, "head").is_some());
    }

    /// xorshift64* with a fixed seed, so a failure reproduces.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn fuzz_smoke_never_panics() {
        // HTML-ish pieces: balanced and unbalanced tags, attributes, raw text
        // and RCDATA elements, entities, stray `<`, comments, CDATA, unicode
        const PIECES: &[&str] = &[
            "<div>",
            "</div>",
            "<p>",
            "</p>",
            "<a href=\"x\">",
            "</a>",
            "<br>",
            "</br>",
            "<img src=x>",
            "<table>",
            "<tr>",
            "<td>",
            "</table>",
            "</td>",
            "<tbody>",
            "<caption>",
            "<colgroup>",
            "<col>",
            "</caption>",
            "<th>",
            "</tr>",
            "<select>",
            "</select>",
            "<option>",
            "<optgroup>",
            "<ul>",
            "<li>",
            "</li>",
            "<dl>",
            "<dd>",
            "<b>",
            "</b>",
            "<i>",
            "<font size=1>",
            "<nobr>",
            "<form>",
            "</form>",
            "<button>",
            "<object>",
            "<template>",
            "</template>",
            "<script>",
            "</script>",
            "<script type=\"text/plain\">",
            "<!--<script>",
            "-->",
            "<style>",
            "</style>",
            "<title>",
            "</title>",
            "<textarea>",
            "</textarea>",
            "<pre>",
            "</pre>",
            "<xmp>",
            "</xmp>",
            "<iframe>",
            "<noembed>",
            "<noframes>",
            "<plaintext>",
            "<html>",
            "</html>",
            "<head>",
            "</head>",
            "<body>",
            "</body>",
            "<frameset>",
            "<frame>",
            "<svg>",
            "</svg>",
            "<svg/>",
            "<foreignObject>",
            "<desc>",
            "<title>",
            "<path/>",
            "<g xml:lang=en>",
            "<math>",
            "</math>",
            "<mi>",
            "<mtext>",
            "<annotation-xml encoding=\"text/html\">",
            "<mglyph/>",
            "<!DOCTYPE html>",
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01//EN\" \"x.dtd\">",
            "<!DOCTYPE potato SYSTEMtaco>",
            "<!doctype",
            "<!--",
            "<!--x",
            "<!--x--",
            "<!--x--!",
            "<!---->",
            "--!>",
            "<![CDATA[",
            "]]>",
            "<?",
            "</>",
            "</ ",
            "</",
            "<!",
            "<",
            ">",
            "<svg",
            "<div",
            "<div a",
            "<div a=",
            "<div a='",
            "&amp;",
            "&lt",
            "&notit;",
            "&#65;",
            "&#x41",
            "&#xZZ;",
            "&#",
            "&#99999999999999999999;",
            "&",
            "&copy",
            "&pound=",
            "\u{00e9}\u{4e2d}\u{1F600}",
            "text",
            " ",
            "\n",
            "\r\n",
            "\r",
            "\0",
            "\u{FFFD}",
            "<span class='a b' data-x=1&amp;y=2>",
            "<option>",
            "<h1>",
            "</h1>",
            "<noscript>",
            "</noscript>",
            "\"",
            "'",
            "=",
            "/",
            "<xmp>",
            "</xmp>",
            "<li",
            "<p ",
            "</p ",
            "<div ",
            "<div/",
            "<div /",
            "<a=",
            "<b=\"",
            "<rb>",
            "<rt>",
            "<rp>",
            "</p>",
            "<image>",
            "<keygen>",
            "<input type=hidden>",
            "<base>",
            "<meta charset=x>",
            "<link>",
            "<isindex>",
        ];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let start = std::time::Instant::now();
        let mut inputs: Vec<String> = Vec::with_capacity(20_000);
        for _ in 0..20_000 {
            let mut html = String::new();
            for _ in 0..1 + rng.below(24) {
                html.push_str(PIECES[rng.below(PIECES.len())]);
            }
            inputs.push(html);
        }
        // random pieces rarely produce deep or very unbalanced input; these do
        inputs.extend([
            format!("{}{}", "<div>".repeat(2_000), "</div>".repeat(2_000)),
            format!("{}x", "<p>".repeat(2_000)),
            format!("<table>{}", "<tr>".repeat(2_000)),
            "<title>".repeat(1_000),
            format!("{}{}", "&".repeat(5_000), "#x".repeat(500)),
            format!("&{}x", "a".repeat(5_000)),
            format!("<!{}", "[".repeat(20)),
            format!("<!--{}", "-".repeat(1_000)),
            format!("<div {}>", "a=".repeat(1_000)),
            format!("<script>{}", "</scr".repeat(500)),
            format!("<script>{}", "<!--<script>".repeat(500)),
            format!("<table>{}", "<b><td>".repeat(1_000)),
            format!("<b>{}{}", "<p>".repeat(2_000), "</b>".repeat(2_000)),
            format!("<template>{}", "<tr>".repeat(1_000)),
            format!("<svg>{}", "<font>".repeat(1_000)),
            format!("<math><mi>{}", "<b>".repeat(1_000)),
            format!("<select>{}", "<table>".repeat(1_000)),
            format!("{}<style>a</style>", "<div>".repeat(600)),
            "\u{FFFD}".repeat(10_000),
            "<p>a</p>".repeat(5_000),
        ]);
        // the fragment contexts with rules of their own
        type Context<'a> = (&'a str, Ns, &'a [(&'a str, &'a str)]);
        let contexts: &[Context] = &[
            ("", Ns::Html, &[]),
            ("table", Ns::Html, &[]),
            ("select", Ns::Html, &[]),
            ("tr", Ns::Html, &[]),
            ("colgroup", Ns::Html, &[]),
            ("html", Ns::Html, &[]),
            ("template", Ns::Html, &[]),
            ("svg", Ns::Svg, &[]),
            ("svg foreignObject", Ns::Svg, &[]),
            (
                "math annotation-xml",
                Ns::MathMl,
                &[("encoding", "text/html")],
            ),
            ("math mi", Ns::MathMl, &[]),
            ("style", Ns::Html, &[]),
            ("script", Ns::Html, &[]),
            ("plaintext", Ns::Html, &[]),
        ];
        for html in &inputs {
            let doc = parse_document(html);
            assert!(!walk(&doc).is_empty());
            assert!(max_depth(&doc) <= MAX_DEPTH, "{html:?}");
            // each tree is walked and dropped here, inside the loop
            let nodes = parse_fragment(html);
            for node in &nodes {
                assert!(!walk(node).is_empty());
                assert!(max_depth(node) <= MAX_DEPTH, "{html:?}");
            }
            let (tag, ns, attrs) = contexts[rng.below(contexts.len())];
            let nodes = parse_fragment_in(html, tag, ns, attrs);
            for node in &nodes {
                assert!(!walk(node).is_empty());
            }
        }
        // informational: this is a smoke test, so it has to stay quick
        println!("fuzz: {} inputs in {:?}", inputs.len(), start.elapsed());
    }
}
