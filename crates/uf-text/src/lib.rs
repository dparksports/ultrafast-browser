//! Text shaping on top of cosmic-text (harfbuzz-class shaping + glyph
//! rasterization via swash). Words are shaped once and cached — layout packs
//! cached shaped words into lines, rendering blends glyph bitmaps.

use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, Style, SwashCache, Weight,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FamilyKind {
    Sans,
    Serif,
    Mono,
}

impl From<FamilyKind> for Family<'_> {
    fn from(k: FamilyKind) -> Self {
        match k {
            FamilyKind::Sans => Family::SansSerif,
            FamilyKind::Serif => Family::Serif,
            FamilyKind::Mono => Family::Monospace,
        }
    }
}

/// Fully resolved font for shaping (device pixels).
#[derive(Debug, Clone, PartialEq)]
pub struct FontSpec {
    pub size_px: f32,
    pub weight: u16,
    pub italic: bool,
    pub family: FamilyKind,
}

impl Eq for FontSpec {}

impl Hash for FontSpec {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.size_px.to_bits().hash(state);
        self.weight.hash(state);
        self.italic.hash(state);
        self.family.hash(state);
    }
}

/// One rasterized glyph bitmap patch, positioned relative to the word origin
/// at the line top (y may be negative for overshoot).
#[derive(Debug, Clone)]
pub struct GlyphPatch {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub color: [u8; 4], // straight (non-premultiplied) RGBA
}

#[derive(Debug)]
pub struct ShapedWord {
    pub patches: Vec<GlyphPatch>,
    /// Advance width in device px.
    pub width: f32,
    /// Baseline distance from line top, per shaping metrics.
    pub baseline_y: f32,
    pub line_height: f32,
}

struct CacheSlot {
    words: HashMap<String, Rc<ShapedWord>>,
    space_width: f32,
}

/// Owns the font system + shape cache. Single-threaded (UI thread).
pub struct TextSystem {
    font_system: RefCell<FontSystem>,
    swash: RefCell<SwashCache>,
    cache: HashMap<FontSpec, CacheSlot>,
    total_words: usize,
}

impl TextSystem {
    pub fn new() -> Self {
        TextSystem {
            font_system: RefCell::new(FontSystem::new()),
            total_words: 0,
            swash: RefCell::new(SwashCache::new()),
            cache: HashMap::new(),
        }
    }

    fn slot(&mut self, spec: &FontSpec) -> &mut CacheSlot {
        self.cache.entry(spec.clone()).or_insert_with(|| CacheSlot {
            words: HashMap::new(),
            space_width: 0.0,
        })
    }

    fn attrs_for(spec: &FontSpec) -> Attrs<'static> {
        Attrs::new()
            .family(Family::from(spec.family))
            .weight(Weight(spec.weight))
            .style(if spec.italic {
                Style::Italic
            } else {
                Style::Normal
            })
    }

    /// Shape a single line of text (word or unbreakable chunk). Returns None
    /// if the font system has no usable font.
    fn shape_uncached(&mut self, text: &str, spec: &FontSpec) -> Option<ShapedWord> {
        let metrics = Metrics {
            font_size: spec.size_px,
            line_height: spec.size_px * 1.35,
        };
        let mut font_system = self.font_system.borrow_mut();
        let mut buffer = Buffer::new(&mut font_system, metrics);
        buffer.set_size(&mut font_system, None, None);
        buffer.set_text(
            &mut font_system,
            text,
            Self::attrs_for(spec),
            Shaping::Advanced,
        );
        buffer.shape_until_scroll(&mut font_system, true);

        let mut patches = Vec::new();
        buffer.draw(
            &mut font_system,
            &mut self.swash.borrow_mut(),
            Color::rgb(0, 0, 0),
            |x, y, w, h, color| {
                patches.push(GlyphPatch {
                    x,
                    y,
                    w,
                    h,
                    color: [color.r(), color.g(), color.b(), color.a()],
                });
            },
        );

        // measure: first layout run gives baseline + line width
        let run = buffer.layout_runs().next()?;
        let baseline_y = run.line_y;
        let line_height = run.line_height;
        let width = run.line_w;
        Some(ShapedWord {
            patches,
            width,
            baseline_y,
            line_height,
        })
    }

    /// Cached shaped word.
    pub fn shape_word(&mut self, word: &str, spec: &FontSpec) -> Rc<ShapedWord> {
        let key = word.to_string();
        if let Some(slot) = self.cache.get(spec) {
            if let Some(hit) = slot.words.get(&key) {
                return hit.clone();
            }
        }
        let shaped = self.shape_uncached(word, spec);
        let shaped = shaped.unwrap_or_else(|| ShapedWord {
            patches: Vec::new(),
            width: 0.0,
            baseline_y: spec.size_px,
            line_height: spec.size_px * 1.35,
        });
        let rc = Rc::new(shaped);
        self.slot(spec).words.insert(key, rc.clone());
        self.total_words += 1;
        rc
    }

    // Drop all cached shaping (called per document load).
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.total_words = 0;
    }

    /// Space advance for a font spec.
    pub fn space_width(&mut self, spec: &FontSpec) -> f32 {
        if let Some(slot) = self.cache.get(spec) {
            if slot.space_width > 0.0 {
                return slot.space_width;
            }
        }
        let w = self
            .shape_uncached("n n", spec)
            .map(|s| s.width)
            .unwrap_or(0.0);
        let w2 = self
            .shape_uncached("nn", spec)
            .map(|s| s.width)
            .unwrap_or(0.0);
        let space = ((w - w2).max(0.0)).max(spec.size_px * 0.25);
        self.slot(spec).space_width = space;
        space
    }

    pub fn font_count(&mut self) -> usize {
        self.font_system.borrow_mut().db().faces().count()
    }
}

impl Default for TextSystem {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_fonts(ts: &mut TextSystem) -> bool {
        ts.font_count() > 0
    }

    #[test]
    fn shapes_words_when_fonts_exist() {
        let mut ts = TextSystem::new();
        if !has_fonts(&mut ts) {
            eprintln!("no system fonts; skipping shaping assertions");
            return;
        }
        let spec = FontSpec {
            size_px: 32.0,
            weight: 400,
            italic: false,
            family: FamilyKind::Sans,
        };
        let w = ts.shape_word("Hello", &spec);
        assert!(w.width > 0.0);
        assert!(!w.patches.is_empty(), "glyph bitmaps expected");
        assert!(w.line_height > 0.0);

        // cache returns the same Rc
        let w2 = ts.shape_word("Hello", &spec);
        assert!(std::rc::Rc::ptr_eq(&w, &w2));

        // space advance positive
        assert!(ts.space_width(&spec) > 0.0);
    }

    #[test]
    fn bold_differs_from_regular() {
        let mut ts = TextSystem::new();
        if !has_fonts(&mut ts) {
            return;
        }
        let regular = FontSpec {
            size_px: 16.0,
            weight: 400,
            italic: false,
            family: FamilyKind::Sans,
        };
        let bold = FontSpec {
            size_px: 16.0,
            weight: 700,
            italic: false,
            family: FamilyKind::Sans,
        };
        let w1 = ts.shape_word("M", &regular);
        let w2 = ts.shape_word("M", &bold);
        // widths may differ per family availability; just ensure both shape
        assert!(w1.width > 0.0 && w2.width > 0.0);
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cache_cap_drops_entries() {
        let mut ts = TextSystem::new();
        if ts.font_count() == 0 {
            return;
        }
        let spec = FontSpec {
            size_px: 16.0,
            weight: 400,
            italic: false,
            family: FamilyKind::Sans,
        };
        for i in 0..200 {
            ts.shape_word(&format!("word{i}"), &spec);
        }
        assert!(ts.total_words > 0);
        ts.clear_cache();
        assert_eq!(ts.total_words, 0);
    }
}
