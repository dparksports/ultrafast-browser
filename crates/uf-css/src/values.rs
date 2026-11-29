//! CSS value model: lengths, colors, keywords, shorthands.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Color { r, g, b, a }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Color { r, g, b, a: 255 }
    }

    pub const TRANSPARENT: Color = Color::rgba(0, 0, 0, 0);
    pub const BLACK: Color = Color::rgb(0, 0, 0);
    pub const WHITE: Color = Color::rgb(255, 255, 255);
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LengthUnit {
    Px,
    Em,
    Rem,
    Percent,
    Vh,
    Vw,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Length(pub f32, pub LengthUnit);

/// Full resolution context (viewport-aware units need it).
#[derive(Debug, Clone, Copy)]
pub struct ResolveCtx {
    pub parent_font: f32,
    pub root_font: f32,
    pub container_width: f32,
    /// CSS-pixel viewport (width, height)
    pub viewport: (f32, f32),
}

impl Length {
    /// Resolve against `parent_font_size` / `root_font_size` / `container_width`.
    /// Viewport units resolve to 0 here — use `resolve_in` when the viewport
    /// is known (layout time).
    pub fn resolve(&self, parent_font: f32, root_font: f32, container_width: f32) -> f32 {
        match self.1 {
            LengthUnit::Vh | LengthUnit::Vw => 0.0,
            _ => self.resolve_in(&ResolveCtx {
                parent_font,
                root_font,
                container_width,
                viewport: (0.0, 0.0),
            }),
        }
    }

    /// Resolve with a full context.
    pub fn resolve_in(&self, c: &ResolveCtx) -> f32 {
        match self.1 {
            LengthUnit::Px => self.0,
            LengthUnit::Em => self.0 * c.parent_font,
            LengthUnit::Rem => self.0 * c.root_font,
            LengthUnit::Percent => self.0 / 100.0 * c.container_width,
            LengthUnit::Vh => self.0 / 100.0 * c.viewport.1,
            LengthUnit::Vw => self.0 / 100.0 * c.viewport.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Keyword(String),
    Color(Color),
    Length(Length),
    Number(f32),
    Auto,
    None,
    Url(String),
    /// `calc(…)` as a sum of terms. A sum that is one term is a plain `Length`.
    Calc(CalcLength),
    /// Value text that is not parsed yet: it calls `var()`, so it is
    /// substituted and parsed once the element's custom properties are known.
    /// A custom property's own value is kept this way, verbatim.
    Raw(String),
}

/// side = top/right/bottom/left
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Sides<T> {
    pub top: T,
    pub right: T,
    pub bottom: T,
    pub left: T,
}

impl<T: Clone> Sides<T> {
    pub fn uniform(v: T) -> Self {
        Sides {
            top: v.clone(),
            right: v.clone(),
            bottom: v.clone(),
            left: v,
        }
    }
}

/// Expand a 1-4 value CSS shorthand (top right bottom left, clockwise).
pub fn expand_sides<V: Clone>(values: &[V]) -> Option<Sides<V>> {
    match values.len() {
        1 => Some(Sides::uniform(values[0].clone())),
        2 => Some(Sides {
            top: values[0].clone(),
            right: values[1].clone(),
            bottom: values[0].clone(),
            left: values[1].clone(),
        }),
        3 => Some(Sides {
            top: values[0].clone(),
            right: values[1].clone(),
            bottom: values[2].clone(),
            left: values[1].clone(),
        }),
        4 => Some(Sides {
            top: values[0].clone(),
            right: values[1].clone(),
            bottom: values[2].clone(),
            left: values[3].clone(),
        }),
        _ => None,
    }
}

/// The CSS named colors (CSS Color Module Level 4) as `0xRRGGBB`.
const NAMED_COLORS: &[(&str, u32)] = &[
    ("aliceblue", 0xf0_f8_ff),
    ("antiquewhite", 0xfa_eb_d7),
    ("aqua", 0x00_ff_ff),
    ("aquamarine", 0x7f_ff_d4),
    ("azure", 0xf0_ff_ff),
    ("beige", 0xf5_f5_dc),
    ("bisque", 0xff_e4_c4),
    ("black", 0x00_00_00),
    ("blanchedalmond", 0xff_eb_cd),
    ("blue", 0x00_00_ff),
    ("blueviolet", 0x8a_2b_e2),
    ("brown", 0xa5_2a_2a),
    ("burlywood", 0xde_b8_87),
    ("cadetblue", 0x5f_9e_a0),
    ("chartreuse", 0x7f_ff_00),
    ("chocolate", 0xd2_69_1e),
    ("coral", 0xff_7f_50),
    ("cornflowerblue", 0x64_95_ed),
    ("cornsilk", 0xff_f8_dc),
    ("crimson", 0xdc_14_3c),
    ("cyan", 0x00_ff_ff),
    ("darkblue", 0x00_00_8b),
    ("darkcyan", 0x00_8b_8b),
    ("darkgoldenrod", 0xb8_86_0b),
    ("darkgray", 0xa9_a9_a9),
    ("darkgreen", 0x00_64_00),
    ("darkgrey", 0xa9_a9_a9),
    ("darkkhaki", 0xbd_b7_6b),
    ("darkmagenta", 0x8b_00_8b),
    ("darkolivegreen", 0x55_6b_2f),
    ("darkorange", 0xff_8c_00),
    ("darkorchid", 0x99_32_cc),
    ("darkred", 0x8b_00_00),
    ("darksalmon", 0xe9_96_7a),
    ("darkseagreen", 0x8f_bc_8f),
    ("darkslateblue", 0x48_3d_8b),
    ("darkslategray", 0x2f_4f_4f),
    ("darkslategrey", 0x2f_4f_4f),
    ("darkturquoise", 0x00_ce_d1),
    ("darkviolet", 0x94_00_d3),
    ("deeppink", 0xff_14_93),
    ("deepskyblue", 0x00_bf_ff),
    ("dimgray", 0x69_69_69),
    ("dimgrey", 0x69_69_69),
    ("dodgerblue", 0x1e_90_ff),
    ("firebrick", 0xb2_22_22),
    ("floralwhite", 0xff_fa_f0),
    ("forestgreen", 0x22_8b_22),
    ("fuchsia", 0xff_00_ff),
    ("gainsboro", 0xdc_dc_dc),
    ("ghostwhite", 0xf8_f8_ff),
    ("gold", 0xff_d7_00),
    ("goldenrod", 0xda_a5_20),
    ("gray", 0x80_80_80),
    ("green", 0x00_80_00),
    ("greenyellow", 0xad_ff_2f),
    ("grey", 0x80_80_80),
    ("honeydew", 0xf0_ff_f0),
    ("hotpink", 0xff_69_b4),
    ("indianred", 0xcd_5c_5c),
    ("indigo", 0x4b_00_82),
    ("ivory", 0xff_ff_f0),
    ("khaki", 0xf0_e6_8c),
    ("lavender", 0xe6_e6_fa),
    ("lavenderblush", 0xff_f0_f5),
    ("lawngreen", 0x7c_fc_00),
    ("lemonchiffon", 0xff_fa_cd),
    ("lightblue", 0xad_d8_e6),
    ("lightcoral", 0xf0_80_80),
    ("lightcyan", 0xe0_ff_ff),
    ("lightgoldenrodyellow", 0xfa_fa_d2),
    ("lightgray", 0xd3_d3_d3),
    ("lightgreen", 0x90_ee_90),
    ("lightgrey", 0xd3_d3_d3),
    ("lightpink", 0xff_b6_c1),
    ("lightsalmon", 0xff_a0_7a),
    ("lightseagreen", 0x20_b2_aa),
    ("lightskyblue", 0x87_ce_fa),
    ("lightslategray", 0x77_88_99),
    ("lightslategrey", 0x77_88_99),
    ("lightsteelblue", 0xb0_c4_de),
    ("lightyellow", 0xff_ff_e0),
    ("lime", 0x00_ff_00),
    ("limegreen", 0x32_cd32),
    ("linen", 0xfa_f0_e6),
    ("magenta", 0xff_00_ff),
    ("maroon", 0x80_00_00),
    ("mediumaquamarine", 0x66_cd_aa),
    ("mediumblue", 0x00_00_cd),
    ("mediumorchid", 0xba_55_d3),
    ("mediumpurple", 0x93_70_db),
    ("mediumseagreen", 0x3c_b3_71),
    ("mediumslateblue", 0x7b_68_ee),
    ("mediumspringgreen", 0x00_fa_9a),
    ("mediumturquoise", 0x48_d1_cc),
    ("mediumvioletred", 0xc7_15_85),
    ("midnightblue", 0x19_19_70),
    ("mintcream", 0xf5_ff_fa),
    ("mistyrose", 0xff_e4_e1),
    ("moccasin", 0xff_e4_b5),
    ("navajowhite", 0xff_de_ad),
    ("navy", 0x00_00_80),
    ("oldlace", 0xfd_f5_e6),
    ("olive", 0x80_80_00),
    ("olivedrab", 0x6b_8e_23),
    ("orange", 0xff_a5_00),
    ("orangered", 0xff_45_00),
    ("orchid", 0xda_70_d6),
    ("palegoldenrod", 0xee_e8_aa),
    ("palegreen", 0x98_fb_98),
    ("paleturquoise", 0xaf_ee_ee),
    ("palevioletred", 0xdb_70_93),
    ("papayawhip", 0xff_ef_d5),
    ("peachpuff", 0xff_da_b9),
    ("peru", 0xcd_85_3f),
    ("pink", 0xff_c0_cb),
    ("plum", 0xdd_a0_dd),
    ("powderblue", 0xb0_e0_e6),
    ("purple", 0x80_00_80),
    ("rebeccapurple", 0x66_33_99),
    ("red", 0xff_00_00),
    ("rosybrown", 0xbc_8f_8f),
    ("royalblue", 0x41_69_e1),
    ("saddlebrown", 0x8b_45_13),
    ("salmon", 0xfa_80_72),
    ("sandybrown", 0xf4_a4_60),
    ("seagreen", 0x2e_8b_57),
    ("seashell", 0xff_f5_ee),
    ("sienna", 0xa0_52_2d),
    ("silver", 0xc0_c0_c0),
    ("skyblue", 0x87_ce_eb),
    ("slateblue", 0x6a_5a_cd),
    ("slategray", 0x70_80_90),
    ("slategrey", 0x70_80_90),
    ("snow", 0xff_fa_fa),
    ("springgreen", 0x00_ff_7f),
    ("steelblue", 0x46_82_b4),
    ("tan", 0xd2_b4_8c),
    ("teal", 0x00_80_80),
    ("thistle", 0xd8_bf_d8),
    ("tomato", 0xff_63_47),
    ("turquoise", 0x40_e0_d0),
    ("violet", 0xee_82_ee),
    ("wheat", 0xf5_de_b3),
    ("white", 0xff_ff_ff),
    ("whitesmoke", 0xf5_f5_f5),
    ("yellow", 0xff_ff_00),
    ("yellowgreen", 0x9a_cd32),
];

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parse a color literal: `#rgb #rgba #rrggbb #rrggbbaa rgb()/rgba()`
/// `hsl()/hsla()`, a named color, or `transparent`.
pub fn parse_color(s: &str) -> Option<Color> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        let b = hex.as_bytes();
        let h = |i: usize| -> Option<u8> {
            if i < b.len() {
                hex_val(b[i])
            } else {
                None
            }
        };
        return match b.len() {
            3 => Some(Color::rgb(h(0)? * 17, h(1)? * 17, h(2)? * 17)),
            4 => Some(Color::rgba(h(0)? * 17, h(1)? * 17, h(2)? * 17, h(3)? * 17)),
            6 => {
                let hi = |i: usize| -> Option<u8> {
                    Some(h(i)?.wrapping_mul(16).wrapping_add(h(i + 1)?))
                };
                Some(Color::rgb(hi(0)?, hi(2)?, hi(4)?))
            }
            8 => {
                let hi = |i: usize| -> Option<u8> {
                    Some(h(i)?.wrapping_mul(16).wrapping_add(h(i + 1)?))
                };
                Some(Color::rgba(hi(0)?, hi(2)?, hi(4)?, hi(6)?))
            }
            _ => None,
        };
    }
    let lower = s.to_ascii_lowercase();
    if lower == "transparent" {
        return Some(Color::TRANSPARENT);
    }
    // a function call: the arguments run from the first `(` to the last `)`
    if let Some(open) = lower.find('(') {
        let name = &lower[..open];
        if matches!(name, "rgb" | "rgba" | "hsl" | "hsla") {
            let close = s.rfind(')')?;
            if close <= open {
                return None;
            }
            let inner = &s[open + 1..close];
            return match name {
                "rgb" | "rgba" => parse_rgb(inner),
                _ => parse_hsl(inner),
            };
        }
    }
    named_color(&lower)
}

fn named_color(lower: &str) -> Option<Color> {
    let rgb = NAMED_COLORS
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|(_, rgb)| *rgb)?;
    Some(Color::rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

/// `rgb(1, 2, 3)` / `rgb(1 2 3 / 0.5)` / `rgba(1, 2, 3, 0.5)`.
fn parse_rgb(inner: &str) -> Option<Color> {
    let channel = |p: &str| -> Option<f32> {
        let p = p.trim();
        if let Some(pct) = p.strip_suffix('%') {
            pct.trim().parse::<f32>().ok().map(|v| v * 255.0 / 100.0)
        } else {
            p.parse::<f32>().ok()
        }
    };
    let norm = inner.replace('/', " ");
    let parts: Vec<&str> = norm.split(',').flat_map(|g| g.split_whitespace()).collect();
    if parts.len() >= 3 {
        let byte = |v: f32| -> u8 { v.round().clamp(0.0, 255.0) as u8 };
        let a = match parts.get(3) {
            Some(p) if p.trim().ends_with('%') => byte(channel(p)?),
            Some(p) => alpha_byte(p)?,
            None => 255,
        };
        return Some(Color::rgba(
            byte(channel(parts[0])?),
            byte(channel(parts[1])?),
            byte(channel(parts[2])?),
            a,
        ));
    }
    None
}

/// `hsl(120, 50%, 50%)`, `hsl(120 50% 50% / 0.5)` or `hsla(120, 50%, 50%, 0.5)`.
fn parse_hsl(inner: &str) -> Option<Color> {
    // modern syntax separates the alpha with a slash
    let (color, slash_alpha) = match inner.split_once('/') {
        Some((c, a)) => (c, Some(a)),
        None => (inner, None),
    };
    let mut parts: Vec<&str> = if color.contains(',') {
        color.split(',').map(str::trim).collect()
    } else {
        color.split_whitespace().collect()
    };
    // legacy syntax takes the alpha as a fourth comma-separated argument
    let alpha = match (parts.len(), slash_alpha) {
        (4, None) => parts.pop(),
        (3, _) => slash_alpha,
        _ => return None,
    };
    let (r, g, b) = hsl_to_rgb(hue_degrees(parts[0])?, ratio(parts[1])?, ratio(parts[2])?);
    Some(Color::rgba(
        r,
        g,
        b,
        alpha.and_then(alpha_byte).unwrap_or(255),
    ))
}

/// Alpha component: a number in 0..1 or a percentage, as a byte.
fn alpha_byte(p: &str) -> Option<u8> {
    let v = match p.trim().strip_suffix('%') {
        Some(pct) => finite(pct)? / 100.0,
        None => finite(p.trim())?,
    };
    Some((v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Hue: a number is degrees, or an explicit `deg` / `grad` / `rad` / `turn`.
fn hue_degrees(p: &str) -> Option<f32> {
    let p = p.trim().to_ascii_lowercase();
    let (degrees_per_unit, n) = if let Some(n) = p.strip_suffix("deg") {
        (1.0, n)
    } else if let Some(n) = p.strip_suffix("grad") {
        (0.9, n)
    } else if let Some(n) = p.strip_suffix("rad") {
        (180.0 / std::f32::consts::PI, n)
    } else if let Some(n) = p.strip_suffix("turn") {
        (360.0, n)
    } else {
        (1.0, p.as_str())
    };
    Some(finite(n)? * degrees_per_unit)
}

/// Saturation or lightness: a percentage, or a number in 0..1. Clamped.
fn ratio(p: &str) -> Option<f32> {
    let v = match p.trim().strip_suffix('%') {
        Some(pct) => finite(pct)? / 100.0,
        None => finite(p.trim())?,
    };
    Some(v.clamp(0.0, 1.0))
}

fn finite(s: &str) -> Option<f32> {
    s.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

/// HSL (hue in degrees, saturation and lightness in 0..1) to sRGB bytes.
fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0) / 60.0; // 0..6
    let chroma = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = chroma * (1.0 - (h % 2.0 - 1.0).abs());
    let m = l - chroma / 2.0;
    let (r, g, b) = match h as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let byte = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (byte(r), byte(g), byte(b))
}

// ------------------------------------------------------------------ calc()

/// A length that may be a sum of terms, as `calc()` produces it:
/// `calc(100% - 20px + 1em)` is `percent: 100, px: -20, em: 1`. A plain length
/// is the one-term case (`From<Length>`). A percentage is of a size that is
/// only known where the value is used, so the terms are kept apart until then.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CalcLength {
    pub px: f32,
    pub percent: f32,
    pub em: f32,
    pub rem: f32,
    pub vw: f32,
    pub vh: f32,
}

impl From<Length> for CalcLength {
    fn from(l: Length) -> Self {
        let mut sum = CalcLength::ZERO;
        sum.add(l, 1.0);
        sum
    }
}

impl CalcLength {
    pub const ZERO: Self = Self {
        px: 0.0,
        percent: 0.0,
        em: 0.0,
        rem: 0.0,
        vw: 0.0,
        vh: 0.0,
    };

    /// Add `k` times the term of `l`.
    fn add(&mut self, l: Length, k: f32) {
        let v = l.0 * k;
        match l.1 {
            LengthUnit::Px => self.px += v,
            LengthUnit::Em => self.em += v,
            LengthUnit::Rem => self.rem += v,
            LengthUnit::Percent => self.percent += v,
            LengthUnit::Vw => self.vw += v,
            LengthUnit::Vh => self.vh += v,
        }
    }

    fn scaled(self, k: f32) -> Self {
        Self {
            px: self.px * k,
            percent: self.percent * k,
            em: self.em * k,
            rem: self.rem * k,
            vw: self.vw * k,
            vh: self.vh * k,
        }
    }

    /// The term-by-term sum of two values.
    fn added(self, other: Self) -> Self {
        Self {
            px: self.px + other.px,
            percent: self.percent + other.percent,
            em: self.em + other.em,
            rem: self.rem + other.rem,
            vw: self.vw + other.vw,
            vh: self.vh + other.vh,
        }
    }

    fn is_finite(self) -> bool {
        self.px.is_finite()
            && self.percent.is_finite()
            && self.em.is_finite()
            && self.rem.is_finite()
            && self.vw.is_finite()
            && self.vh.is_finite()
    }

    pub fn is_zero(self) -> bool {
        self == Self::ZERO
    }

    /// The one term this sum is, when every other coefficient is zero:
    /// what a property that cannot defer a percentage accepts.
    pub fn single_term(self) -> Option<Length> {
        const UNITS: [LengthUnit; 6] = [
            LengthUnit::Px,
            LengthUnit::Percent,
            LengthUnit::Em,
            LengthUnit::Rem,
            LengthUnit::Vw,
            LengthUnit::Vh,
        ];
        let values = [self.px, self.percent, self.em, self.rem, self.vw, self.vh];
        let mut found = None;
        for (v, unit) in values.iter().zip(UNITS) {
            if *v != 0.0 {
                if found.is_some() {
                    return None;
                }
                found = Some(Length(*v, unit));
            }
        }
        Some(found.unwrap_or(Length(0.0, LengthUnit::Px)))
    }

    /// Resolve like `Length::resolve_in`: the percentage is of `container_width`.
    pub fn resolve_in(self, c: &ResolveCtx) -> f32 {
        self.px
            + self.em * c.parent_font
            + self.rem * c.root_font
            + self.percent / 100.0 * c.container_width
            + self.vw / 100.0 * c.viewport.0
            + self.vh / 100.0 * c.viewport.1
    }

    /// `resolve_in` for a height (`height`, `top`): the percentage is of the
    /// containing block's `container_h`, which must then be known (`Some`).
    pub fn resolve_height_in(self, c: &ResolveCtx, container_h: Option<f32>) -> Option<f32> {
        if self.percent == 0.0 {
            return Some(self.resolve_in(c));
        }
        let mut height_ctx = *c;
        height_ctx.container_width = container_h?;
        Some(self.resolve_in(&height_ctx))
    }
}

/// Parse the inside of a `calc( … )`: a sum of products of lengths,
/// percentages and numbers, with any nesting of parentheses. None unless the
/// whole expression is a valid length (a bare number is not one).
pub fn parse_calc(text: &str) -> Option<CalcLength> {
    let mut parser = CalcParser::new(text);
    let value = parser.sum()?;
    if parser.tok != Tok::End {
        return None; // trailing tokens: the expression is not what it seemed
    }
    let Term::Length(sum) = value else {
        return None; // a plain number: not a length
    };
    sum.is_finite().then_some(sum)
}

/// A `calc()` operand: a number, or a sum of length terms.
#[derive(Debug, Clone, Copy)]
enum Term {
    Number(f32),
    Length(CalcLength),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Tok {
    Number(f32),
    Length(Length),
    Plus,
    Minus,
    Star,
    Slash,
    LParen,
    RParen,
    End,
    /// Anything that is not part of a calc expression.
    Bad,
}

/// Recursive descent over `sum → product (… ∗ value) → value`, with one token
/// of lookahead. `+` and `-` are operators only when whitespace sets them
/// apart from the operands, as CSS requires; otherwise they sign a number.
struct CalcParser<'a> {
    s: &'a [u8],
    pos: usize,
    tok: Tok,
}

impl<'a> CalcParser<'a> {
    fn new(text: &'a str) -> Self {
        let mut parser = CalcParser {
            s: text.as_bytes(),
            pos: 0,
            tok: Tok::End,
        };
        parser.tok = parser.scan();
        parser
    }

    /// The current token; the lookahead moves on.
    fn next(&mut self) -> Tok {
        let next = self.scan();
        std::mem::replace(&mut self.tok, next)
    }

    fn skip_ws(&mut self) {
        while matches!(self.s.get(self.pos), Some(c) if c.is_ascii_whitespace()) {
            self.pos += 1;
        }
    }

    /// The token that starts at `self.pos`.
    fn scan(&mut self) -> Tok {
        self.skip_ws();
        let Some(&c) = self.s.get(self.pos) else {
            return Tok::End;
        };
        match c {
            b'(' => self.single(Tok::LParen),
            b')' => self.single(Tok::RParen),
            b'*' => self.single(Tok::Star),
            b'/' => self.single(Tok::Slash),
            b'+' | b'-' => {
                let signs_number =
                    matches!(self.s.get(self.pos + 1), Some(c) if c.is_ascii_digit() || *c == b'.');
                if signs_number {
                    return self.number();
                }
                // a binary operator: whitespace is required on its left too
                let spaced = self.pos == 0 || self.s[self.pos - 1].is_ascii_whitespace();
                self.single(if !spaced {
                    Tok::Bad
                } else if c == b'+' {
                    Tok::Plus
                } else {
                    Tok::Minus
                })
            }
            c if c.is_ascii_digit() || c == b'.' => self.number(),
            _ => self.single(Tok::Bad),
        }
    }

    fn single(&mut self, tok: Tok) -> Tok {
        self.pos += 1;
        tok
    }

    /// A number with an optional sign, exponent and unit, starting at `self.pos`.
    fn number(&mut self) -> Tok {
        let start = self.pos;
        if matches!(self.s.get(self.pos), Some(b'+') | Some(b'-')) {
            self.pos += 1;
        }
        let digits_from = self.pos;
        self.digits();
        if self.s.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            self.digits();
        }
        let has_digits = self.s[digits_from..self.pos]
            .iter()
            .any(|b| b.is_ascii_digit());
        if !has_digits {
            return Tok::Bad; // `.`, `+` or `-` alone
        }
        // an exponent is part of the number only when digits follow it
        if matches!(self.s.get(self.pos), Some(b'e') | Some(b'E')) {
            let mut after = self.pos + 1;
            if matches!(self.s.get(after), Some(b'+') | Some(b'-')) {
                after += 1;
            }
            if matches!(self.s.get(after), Some(c) if c.is_ascii_digit()) {
                self.pos = after;
                self.digits();
            }
        }
        // the unit: `%` or letters (`1e5px` is a number of px; `2em` a number of em)
        if self.s.get(self.pos) == Some(&b'%') {
            self.pos += 1;
        } else {
            while matches!(self.s.get(self.pos), Some(c) if c.is_ascii_alphabetic()) {
                self.pos += 1;
            }
        }
        let Ok(text) = std::str::from_utf8(&self.s[start..self.pos]) else {
            return Tok::Bad;
        };
        match crate::parser::number(text) {
            Some(n) => Tok::Number(n),
            None => match crate::parser::parse_length(text) {
                Some(l) => Tok::Length(l),
                None => Tok::Bad,
            },
        }
    }

    fn digits(&mut self) {
        while matches!(self.s.get(self.pos), Some(c) if c.is_ascii_digit()) {
            self.pos += 1;
        }
    }

    fn sum(&mut self) -> Option<Term> {
        let mut acc = self.product()?;
        loop {
            match self.tok {
                Tok::Plus | Tok::Minus => {
                    let minus = self.next() == Tok::Minus;
                    let rhs = self.product()?;
                    acc = match (acc, rhs) {
                        (Term::Number(a), Term::Number(b)) => {
                            Term::Number(if minus { a - b } else { a + b })
                        }
                        (Term::Length(a), Term::Length(b)) => {
                            // `a + b`, or `a - b`: `b` is the operand negated
                            Term::Length(if minus {
                                a.added(b.scaled(-1.0))
                            } else {
                                a.added(b)
                            })
                        }
                        // a number and a length do not add up
                        _ => return None,
                    };
                }
                _ => return Some(acc),
            }
        }
    }

    fn product(&mut self) -> Option<Term> {
        let mut acc = self.value()?;
        loop {
            match self.tok {
                Tok::Star => {
                    self.next();
                    acc = multiply(acc, self.value()?)?;
                }
                Tok::Slash => {
                    self.next();
                    acc = divide(acc, self.value()?)?;
                }
                _ => return Some(acc),
            }
        }
    }

    fn value(&mut self) -> Option<Term> {
        match self.next() {
            Tok::Plus => self.value(),
            Tok::Minus => self.value().map(|t| match t {
                Term::Number(n) => Term::Number(-n),
                Term::Length(l) => Term::Length(l.scaled(-1.0)),
            }),
            Tok::LParen => {
                let inner = self.sum()?;
                (self.next() == Tok::RParen).then_some(inner)
            }
            Tok::Number(n) => Some(Term::Number(n)),
            Tok::Length(l) => Some(Term::Length(CalcLength::from(l))),
            _ => None,
        }
    }
}

/// `multiply(a, b)` and `divide(a, b)`: one of the operands a number, a
/// length times a length and a length divided by a length are not lengths.
fn multiply(a: Term, b: Term) -> Option<Term> {
    Some(match (a, b) {
        (Term::Number(n), Term::Number(m)) => Term::Number(n * m),
        (Term::Number(n), Term::Length(l)) | (Term::Length(l), Term::Number(n)) => {
            Term::Length(l.scaled(n))
        }
        _ => return None,
    })
}

fn divide(a: Term, b: Term) -> Option<Term> {
    Some(match (a, b) {
        (Term::Number(n), Term::Number(m)) => Term::Number(n / m),
        (Term::Length(l), Term::Number(m)) => Term::Length(l.scaled(1.0 / m)),
        _ => return None,
    })
}

// ---------------------------------------------------------- linear-gradient()

/// Where a `linear-gradient()` goes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientDirection {
    /// Clockwise from straight up: 0 points to the top, 90 to the right.
    Angle(f32),
    /// `to <corner>`: the line goes through that corner of the box. `x` and
    /// `y` are -1, 0 or 1; `y` is +1 for the top.
    Corner { x: i8, y: i8 },
}

impl GradientDirection {
    /// The direction in degrees (0 = up, clockwise) through a `w × h` box.
    pub fn degrees(self, w: f32, h: f32) -> f32 {
        match self {
            GradientDirection::Angle(degrees) => degrees,
            GradientDirection::Corner { x, y } => (x as f32 * w).atan2(y as f32 * h).to_degrees(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientStop {
    pub color: Color,
    /// Where the stop sits on the gradient line: a percentage of its length,
    /// or a length from its start. None leaves it to the neighbouring stops.
    pub position: Option<Length>,
}

/// A `linear-gradient()` background.
#[derive(Debug, Clone, PartialEq)]
pub struct LinearGradient {
    pub direction: GradientDirection,
    pub stops: Vec<GradientStop>,
}

/// Parse the inside of `linear-gradient( … )`. `currentColor` resolves to `current`.
pub fn parse_linear_gradient(args: &str, current: Color) -> Option<LinearGradient> {
    parse_linear_gradient_stops(args, current).map(|(gradient, _)| gradient)
}

/// `parse_linear_gradient`, also returning the indices of the stops that were
/// `currentColor`: they are resolved to `current` as given, and a caller who
/// does not know the element's colour yet re-resolves them later.
pub(crate) fn parse_linear_gradient_stops(
    args: &str,
    current: Color,
) -> Option<(LinearGradient, Vec<usize>)> {
    let mut direction = GradientDirection::Angle(180.0); // `to bottom`
    let mut stops: Vec<GradientStop> = Vec::new();
    let mut current_stops: Vec<usize> = Vec::new();
    for (i, part) in split_top_level(args, ',').into_iter().enumerate() {
        let part = part.trim();
        if i == 0 {
            if let Some(d) = parse_gradient_direction(part) {
                direction = d;
                continue;
            }
        }
        for (color, was_current, position) in parse_gradient_stops(part, current)? {
            if was_current {
                current_stops.push(stops.len());
            }
            stops.push(GradientStop { color, position });
        }
    }
    (stops.len() >= 2).then_some((LinearGradient { direction, stops }, current_stops))
}

/// The leading `<angle>` or `to <side-or-corner>` of a gradient, when the
/// first component is one.
fn parse_gradient_direction(part: &str) -> Option<GradientDirection> {
    use GradientDirection::{Angle, Corner};
    let lower = part.trim().to_ascii_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let corner = |x: i8, y: i8| Some(Corner { x, y });
    match words.as_slice() {
        ["to", "top"] => Some(Angle(0.0)),
        ["to", "right"] => Some(Angle(90.0)),
        ["to", "bottom"] => Some(Angle(180.0)),
        ["to", "left"] => Some(Angle(270.0)),
        ["to", a, b] => match (*a, *b) {
            ("top", "right") | ("right", "top") => corner(1, 1),
            ("top", "left") | ("left", "top") => corner(-1, 1),
            ("bottom", "right") | ("right", "bottom") => corner(1, -1),
            ("bottom", "left") | ("left", "bottom") => corner(-1, -1),
            _ => None,
        },
        _ if ["deg", "grad", "rad", "turn"]
            .iter()
            .any(|u| lower.ends_with(u)) =>
        {
            hue_degrees(&lower).map(Angle)
        }
        _ => None,
    }
}

/// One gradient component as colour stops: `<color> [ <position> ]{1,2}`, so
/// `red 10% 20%` is two stops. Each is (colour, it was `currentColor`, position).
fn parse_gradient_stops(part: &str, current: Color) -> Option<Vec<(Color, bool, Option<Length>)>> {
    let mut words = crate::parser::split_components(part).into_iter();
    let color_word = words.next()?;
    let was_current = color_word.eq_ignore_ascii_case("currentcolor");
    let color = if was_current {
        current
    } else {
        parse_color(color_word)?
    };
    let mut positions: Vec<Length> = Vec::new();
    for word in words {
        if positions.len() == 2 {
            return None;
        }
        positions.push(crate::parser::parse_length(word)?);
    }
    let stop = |position| (color, was_current, position);
    Some(if positions.is_empty() {
        vec![stop(None)]
    } else {
        positions.into_iter().map(|p| stop(Some(p))).collect()
    })
}

/// Split `text` on `sep` wherever brackets and quotes are closed: the comma
/// of `a:not(.x, .y), b` and of `rgb(1, 2, 3), red` is not a separator.
pub(crate) fn split_top_level(text: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if c == sep && depth == 0 => {
                parts.push(&text[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}
