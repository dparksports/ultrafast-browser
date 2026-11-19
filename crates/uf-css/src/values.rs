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

const NAMED_COLORS: &[(&str, (u8, u8, u8))] = &[
    ("black", (0, 0, 0)),
    ("white", (255, 255, 255)),
    ("red", (255, 0, 0)),
    ("green", (0, 128, 0)),
    ("lime", (0, 255, 0)),
    ("blue", (0, 0, 255)),
    ("yellow", (255, 255, 0)),
    ("cyan", (0, 255, 255)),
    ("aqua", (0, 255, 255)),
    ("magenta", (255, 0, 255)),
    ("fuchsia", (255, 0, 255)),
    ("gray", (128, 128, 128)),
    ("grey", (128, 128, 128)),
    ("silver", (192, 192, 192)),
    ("maroon", (128, 0, 0)),
    ("olive", (128, 128, 0)),
    ("teal", (0, 128, 128)),
    ("navy", (0, 0, 128)),
    ("purple", (128, 0, 128)),
    ("orange", (255, 165, 0)),
    ("pink", (255, 192, 203)),
    ("brown", (165, 42, 42)),
    ("gold", (255, 215, 0)),
    ("indigo", (75, 0, 130)),
    ("violet", (238, 130, 238)),
    ("crimson", (220, 20, 60)),
    ("salmon", (250, 128, 114)),
    ("coral", (255, 127, 80)),
    ("khaki", (240, 230, 140)),
    ("tomato", (255, 99, 71)),
    ("orchid", (218, 112, 214)),
    ("plum", (221, 160, 221)),
    ("tan", (210, 180, 140)),
    ("beige", (245, 245, 220)),
    ("wheat", (245, 222, 179)),
    ("ivory", (255, 255, 240)),
    ("snow", (255, 250, 250)),
    ("seashell", (255, 245, 238)),
    ("lavender", (230, 230, 250)),
    ("whitesmoke", (245, 245, 245)),
    ("ghostwhite", (248, 248, 255)),
    ("rebeccapurple", (102, 51, 153)),
    ("lightgray", (211, 211, 211)),
    ("lightgrey", (211, 211, 211)),
    ("lightblue", (173, 216, 230)),
    ("lightgreen", (144, 238, 144)),
    ("lightyellow", (255, 255, 224)),
    ("lightpink", (255, 182, 193)),
    ("darkgray", (169, 169, 169)),
    ("darkgrey", (169, 169, 169)),
    ("darkblue", (0, 0, 139)),
    ("darkgreen", (0, 100, 0)),
    ("darkred", (139, 0, 0)),
    ("steelblue", (70, 130, 180)),
    ("royalblue", (65, 105, 225)),
    ("skyblue", (135, 206, 235)),
    ("dodgerblue", (30, 144, 255)),
    ("midnightblue", (25, 25, 112)),
    ("slategray", (112, 128, 144)),
    ("olivedrab", (107, 142, 35)),
    ("forestgreen", (34, 139, 34)),
    ("seagreen", (46, 139, 87)),
    ("chocolate", (210, 105, 30)),
    ("firebrick", (178, 34, 34)),
    ("goldenrod", (218, 165, 32)),
    ("hotpink", (255, 105, 180)),
    ("deeppink", (255, 20, 147)),
    ("turquoise", (64, 224, 208)),
    ("springgreen", (0, 255, 127)),
    ("azure", (240, 255, 255)),
];

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parse a color literal: `#rgb #rgba #rrggbb #rrggbbaa rgb()/rgba() named transparent`.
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
    if lower.starts_with("rgb(") || lower.starts_with("rgba(") {
        let inner = &s[s.find('(')? + 1..s.rfind(')')?];
        // rgb(1, 2, 3) / rgb(1 2 3 / 0.5) / rgba(1, 2, 3, 0.5)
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
            let clamp = |v: f32| -> u8 { v.round().clamp(0.0, 255.0) as u8 };
            let a = match parts.get(3) {
                Some(p) => {
                    if p.trim().ends_with('%') {
                        clamp(channel(p)?)
                    } else {
                        // alpha channel is 0.0..1.0
                        let v: f32 = p.trim().parse().ok()?;
                        (v.clamp(0.0, 1.0) * 255.0).round() as u8
                    }
                }
                None => 255,
            };
            return Some(Color::rgba(
                clamp(channel(parts[0])?),
                clamp(channel(parts[1])?),
                clamp(channel(parts[2])?),
                a,
            ));
        }
        return None;
    }
    NAMED_COLORS
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|(_, (r, g, b))| Color::rgb(*r, *g, *b))
}
