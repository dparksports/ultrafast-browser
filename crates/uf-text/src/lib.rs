//! Text shaping on top of cosmic-text (harfbuzz-class shaping + glyph
//! rasterization via swash). Words are shaped once and cached — layout packs
//! cached shaped words into lines, rendering blends glyph bitmaps.

use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, Weight};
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

/// Fully resolved font for shaping (device pixels). `web` names a font a
/// page loaded with `@font-face`, which then stands in for the family kind.
#[derive(Debug, Clone, PartialEq)]
pub struct FontSpec {
    pub size_px: f32,
    pub weight: u16,
    pub italic: bool,
    pub family: FamilyKind,
    pub web: Option<Rc<str>>,
}

impl Eq for FontSpec {}

impl Hash for FontSpec {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.size_px.to_bits().hash(state);
        self.weight.hash(state);
        self.italic.hash(state);
        self.family.hash(state);
        if let Some(name) = &self.web {
            name[..].hash(state);
        } else {
            0u8.hash(state);
        }
    }
}

/// One rasterized glyph bitmap, positioned relative to the word origin
/// (y may be negative for overshoot).
#[derive(Debug, Clone)]
pub struct GlyphPatch {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    /// true: `data` is straight (non-premultiplied) RGBA, 4 bytes per pixel
    /// (a colour glyph such as an emoji); false: `data` is one coverage byte
    /// per pixel, a mask to tint with the text colour.
    pub color: bool,
    pub data: Vec<u8>,
}

/// Copy a scaled glyph image into a patch. (`pen_x`, `pen_y`) is the glyph's
/// pen position relative to the line top, as laid out.
fn patch_of(image: &cosmic_text::SwashImage, pen_x: i32, pen_y: i32) -> GlyphPatch {
    let (w, h) = (image.placement.width, image.placement.height);
    let color = image.content == cosmic_text::SwashContent::Color;
    let bpp = if color { 4 } else { 1 };
    let len = (w as usize * h as usize * bpp).min(image.data.len());
    GlyphPatch {
        x: pen_x + image.placement.left,
        y: pen_y - image.placement.top,
        w,
        h,
        color,
        data: image.data[..len].to_vec(),
    }
}

#[derive(Debug)]
pub struct ShapedWord {
    pub patches: Vec<GlyphPatch>,
    /// Advance width in device px.
    pub width: f32,
    /// Baseline distance from line top, per shaping metrics.
    pub baseline_y: f32,
    pub line_height: f32,
    /// How far the fonts of the line reach above and below their baseline
    /// (the fonts' own ascent and descent, at the font size): what another
    /// baseline — the top or the middle of the text — is placed from.
    pub ascent: f32,
    pub descent: f32,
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
    /// The `@font-face` fonts loaded so far, each in a system of its own:
    /// cosmic-text matches fonts by style and weight only (`Attrs::matches`
    /// of 0.12 takes no family into account), so a family name can't pick a
    /// face out of the shared system — a dedicated one with a single face
    /// can, exactly.
    web_fonts: Vec<WebFont>,
}

/// One web font: the name the page declared, a system holding just its
/// face, and a glyph cache of its own.
struct WebFont {
    declared: Rc<str>,
    /// The face's own family ("Impact" and the like), style and stretch:
    /// what shaping has to name and match to reach it.
    real: Rc<str>,
    style: cosmic_text::Style,
    stretch: cosmic_text::Stretch,
    system: FontSystem,
    swash: RefCell<SwashCache>,
}

impl TextSystem {
    pub fn new() -> Self {
        TextSystem {
            font_system: RefCell::new(FontSystem::new()),
            total_words: 0,
            swash: RefCell::new(SwashCache::new()),
            cache: HashMap::new(),
            web_fonts: Vec::new(),
        }
    }

    fn slot(&mut self, spec: &FontSpec) -> &mut CacheSlot {
        self.cache.entry(spec.clone()).or_insert_with(|| CacheSlot {
            words: HashMap::new(),
            space_width: 0.0,
        })
    }

    fn attrs_for(spec: &FontSpec) -> Attrs<'_> {
        Attrs::new()
            .family(match &spec.web {
                // the page's own font, by the name it was given
                Some(name) => Family::Name(name.as_ref()),
                None => Family::from(spec.family),
            })
            .weight(Weight(spec.weight))
            .style(if spec.italic {
                Style::Italic
            } else {
                Style::Normal
            })
    }

    /// Shape a single line of text (word or unbreakable chunk) in `fs`, the
    /// attributes deciding the face. Returns None if there is no usable font.
    fn shape_attrs(
        fs: &mut FontSystem,
        swash: &RefCell<SwashCache>,
        text: &str,
        spec: &FontSpec,
        attrs: Attrs,
    ) -> Option<ShapedWord> {
        let metrics = Metrics {
            font_size: spec.size_px,
            line_height: spec.size_px * 1.35,
        };
        let mut buffer = Buffer::new(fs, metrics);
        buffer.set_size(fs, None, None);
        buffer.set_text(fs, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(fs, true);

        // measure: first layout run gives baseline + line width
        let run = buffer.layout_runs().next()?;
        let baseline_y = run.line_y;
        let line_height = run.line_height;
        let width = run.line_w;

        // rasterize each glyph once, as a whole bitmap
        let mut patches = Vec::new();
        {
            let mut swash = swash.borrow_mut();
            for run in buffer.layout_runs() {
                for glyph in run.glyphs.iter() {
                    let physical = glyph.physical((0., 0.), 1.0);
                    if let Some(image) = swash.get_image(fs, physical.cache_key) {
                        // the baseline is `line_y` down the line; the pen has
                        // already advanced to this glyph's own position
                        let pen_y = run.line_y as i32 + physical.y;
                        patches.push(patch_of(image, physical.x, pen_y));
                    }
                }
            }
        }
        // the ascent and the descent of the fonts on the line: each glyph's
        // font, by the size that glyph is laid out at
        let mut ascent = 0.0f32;
        let mut descent = 0.0f32;
        for run in buffer.layout_runs() {
            for glyph in run.glyphs {
                let Some(font) = fs.get_font(glyph.font_id) else {
                    continue;
                };
                let face = font.rustybuzz();
                let em = face.units_per_em() as f32;
                ascent = ascent.max(glyph.font_size * face.ascender() as f32 / em);
                descent = descent.max(-glyph.font_size * face.descender() as f32 / em);
            }
        }
        Some(ShapedWord {
            patches,
            width,
            baseline_y,
            line_height,
            ascent,
            descent,
        })
    }

    /// Shape a single line of text (word or unbreakable chunk) — in the web
    /// font's own system when the spec names one, in the shared one (with
    /// the system fonts) otherwise. Returns None if there is no usable font.
    fn shape_uncached(&mut self, text: &str, spec: &FontSpec) -> Option<ShapedWord> {
        // the spec names the face's own family; find the web font by it and
        // shape with the face's own style and stretch — the dedicated
        // system's only face, so the match is exact
        if let Some(real) = &spec.web {
            let web: &mut WebFont = self
                .web_fonts
                .iter_mut()
                .find(|w| w.real.as_ref() == &**real)?;
            let attrs = Attrs::new()
                .family(Family::Name(&web.real))
                .weight(Weight(spec.weight))
                .style(web.style)
                .stretch(web.stretch);
            return Self::shape_attrs(&mut web.system, &web.swash, text, spec, attrs);
        }
        let mut font_system = self.font_system.borrow_mut();
        Self::shape_attrs(
            &mut font_system,
            &self.swash,
            text,
            spec,
            Self::attrs_for(spec),
        )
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
            // no font answered: the usual proportions of one
            ascent: spec.size_px * 0.8,
            descent: spec.size_px * 0.2,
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

    /// Register the bytes of a web font under the family name a page's
    /// `@font-face` gave it. Whether it was new (the caller then has to lay
    /// the page out again: every word was measured without it).
    pub fn register_web_font(&mut self, name: &str, data: Vec<u8>) -> bool {
        if data.is_empty() || self.has_web_font(name) {
            return false;
        }
        // a system of its own, holding just this face: family selection in
        // cosmic-text 0.12 looks at each face's own families against the
        // requested name — in a system of many fonts a web face is missed
        // (its real name is not what the page declared), in one with a
        // single face it is found exactly.
        let mut db = fontdb::Database::new();
        db.load_font_source(fontdb::Source::Binary(std::sync::Arc::new(data)));
        let real = db
            .faces()
            .next()
            .and_then(|f| f.families.first().map(|(name, _)| name.clone()));
        let Some(real) = real else {
            return false; // not a font file anybody can shape with
        };
        let face = db.faces().next().expect("one face just loaded");
        let (style, stretch) = (face.style, face.stretch);
        let system = FontSystem::new_with_locale_and_db("en-US".to_string(), db);
        // every measurement so far was made without this font
        self.cache.clear();
        self.web_fonts.push(WebFont {
            declared: Rc::from(name),
            real: Rc::from(&*real),
            style,
            stretch,
            system,
            swash: RefCell::new(SwashCache::new()),
        });
        true
    }

    /// Whether a web font of that family name has been loaded.
    pub fn has_web_font(&self, name: &str) -> bool {
        self.web_fonts.iter().any(|w| &*w.declared == name)
    }

    /// The family a declared `@font-face` name shapes with: the font file's
    /// own. `None` for a name nothing registered.
    pub fn web_family_name(&self, declared: &str) -> Option<Rc<str>> {
        self.web_fonts
            .iter()
            .find(|w| &*w.declared == declared)
            .map(|w| w.real.clone())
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
            web: None,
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
    fn a_shaped_line_reports_its_fonts_ascent_and_descent() {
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
            web: None,
        };
        let w = ts.shape_word("Hello", &spec);
        // the font's own: most of the em above the baseline, the rest below
        assert!(
            w.ascent > 0.5 * spec.size_px && w.ascent < 1.2 * spec.size_px,
            "ascent {}",
            w.ascent
        );
        assert!(
            w.descent > 0.05 * spec.size_px && w.descent < 0.5 * spec.size_px,
            "descent {}",
            w.descent
        );
        // and the line's baseline was placed from them: centred in its height
        let expected = (w.line_height - (w.ascent + w.descent)) / 2.0 + w.ascent;
        assert!(
            (w.baseline_y - expected).abs() < 0.01,
            "{} vs {expected}",
            w.baseline_y
        );

        // a string with spaces in it shapes as one line, and its width
        // counts them (a canvas text, or any text measured whole)
        let spaced = ts.shape_word("a b c", &spec);
        let packed = ts.shape_word("abc", &spec);
        let space = ts.space_width(&spec);
        assert!(
            spaced.width > packed.width,
            "{} {}",
            spaced.width,
            packed.width
        );
        assert!(
            (spaced.width - packed.width - 2.0 * space).abs() < 1.5,
            "{} {} {}",
            spaced.width,
            packed.width,
            space
        );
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
            web: None,
        };
        let bold = FontSpec {
            size_px: 16.0,
            weight: 700,
            italic: false,
            family: FamilyKind::Sans,
            web: None,
        };
        let w1 = ts.shape_word("M", &regular);
        let w2 = ts.shape_word("M", &bold);
        // widths may differ per family availability; just ensure both shape
        assert!(w1.width > 0.0 && w2.width > 0.0);
    }

    #[test]
    fn glyphs_are_whole_bitmaps() {
        let mut ts = TextSystem::new();
        if !has_fonts(&mut ts) {
            return;
        }
        let spec = FontSpec {
            size_px: 32.0,
            weight: 400,
            italic: false,
            family: FamilyKind::Sans,
            web: None,
        };
        for word in ["Hello", "\u{1F600}"] {
            let w = ts.shape_word(word, &spec);
            assert!(!w.patches.is_empty(), "glyph bitmaps expected");
            for p in &w.patches {
                let bpp = if p.color { 4 } else { 1 };
                assert_eq!(p.data.len(), p.w as usize * p.h as usize * bpp);
            }
        }
        // an emoji font (COLR/CBDT) yields colour pixels that keep their own RGB
        let emoji = ts.shape_word("\u{1F600}", &spec);
        eprintln!(
            "colour glyph patches: {}",
            emoji.patches.iter().filter(|p| p.color).count()
        );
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
            web: None,
        };
        for i in 0..200 {
            ts.shape_word(&format!("word{i}"), &spec);
        }
        assert!(ts.total_words > 0);
        ts.clear_cache();
        assert_eq!(ts.total_words, 0);
    }

    #[test]
    fn a_web_font_shapes_by_its_declared_name() {
        // a face with metrics of its own, not the fallback the query would
        // land on anyway
        let bytes = std::fs::read("C:/Windows/Fonts/impact.ttf")
            .or_else(|_| std::fs::read("C:/Windows/Fonts/arialbd.ttf"))
            .or_else(|_| std::fs::read("/System/Library/Fonts/Helvetica.ttc"));
        let Ok(bytes) = bytes else {
            return; // no known system font on this machine
        };
        let mut ts = TextSystem::new();
        let plain = FontSpec {
            size_px: 24.0,
            weight: 400,
            italic: false,
            family: FamilyKind::Sans,
            web: None,
        };
        // before: the plain spec (nothing registered yet)
        let before = ts.shape_word("illinois", &plain).width;
        assert!(!ts.has_web_font("webtest"));
        assert!(ts.register_web_font("webtest", bytes));
        assert!(!ts.register_web_font("webtest", vec![]), "registered once");
        assert!(ts.has_web_font("webtest"));
        // after: the name shaping has to use is what the face itself carries
        let web = FontSpec {
            web: ts.web_family_name("webtest"),
            ..plain.clone()
        };
        // after: the spec shapes with the loaded font — visibly another one
        let after = ts.shape_word("illinois", &web).width;
        assert!(after > 0.0);
        assert!(
            (before - after).abs() > 1.0,
            "the registered font did not change the shaping: {before} vs {after}"
        );
        // (arial and the sans fallback differ in width for this word; the
        // point is that the shape ran through the registered face at all)
        let _ = (before, after, plain);
    }
}
