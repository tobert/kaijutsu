//! Glyph outlines from the embedded Bravura font.

use std::collections::HashMap;
use std::sync::OnceLock;

use kurbo::{BezPath, Rect, Shape};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::DrawSettings;
use skrifa::raw::{FontRef, TableProvider};
use skrifa::MetadataProvider;

use super::{smufl, svg::path_data};

static BRAVURA_OTF: &[u8] = include_bytes!("../../assets/Bravura.otf");

static FONT_CACHE: OnceLock<FontCache> = OnceLock::new();

/// Outlines of every glyph in [`smufl::ALL`], in font units with y down.
pub struct FontCache {
    glyphs: HashMap<u32, Glyph>,
    upem: f64,
}

struct Glyph {
    outline: BezPath,
    svg: String,
    ink: Rect,
    advance: f64,
}

/// Collects a font outline, turning y up into y down.
struct Pen(BezPath);

impl skrifa::outline::OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to((x as f64, -y as f64));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to((x as f64, -y as f64));
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.0.quad_to((cx as f64, -cy as f64), (x as f64, -y as f64));
    }

    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        self.0.curve_to((ax as f64, -ay as f64), (bx as f64, -by as f64), (x as f64, -y as f64));
    }

    fn close(&mut self) {
        self.0.close_path();
    }
}

impl FontCache {
    /// Panics if the embedded font lacks a glyph the engraver names. The font
    /// is compiled in, so no input can cause that.
    fn load() -> Self {
        let font = FontRef::new(BRAVURA_OTF).expect("Bravura.otf parses");
        let upem = f64::from(font.head().expect("Bravura.otf has a head table").units_per_em());
        let outlines = font.outline_glyphs();
        let charmap = font.charmap();
        let metrics = font.glyph_metrics(Size::unscaled(), LocationRef::default());

        let glyphs = smufl::ALL.iter().map(|&codepoint| {
            let glyph = char::from_u32(codepoint)
                .and_then(|c| charmap.map(c))
                .unwrap_or_else(|| panic!("Bravura.otf has no U+{codepoint:04X}"));
            let mut pen = Pen(BezPath::new());
            outlines.get(glyph)
                .unwrap_or_else(|| panic!("U+{codepoint:04X} has no outline"))
                .draw(DrawSettings::unhinted(Size::unscaled(), LocationRef::default()), &mut pen)
                .unwrap_or_else(|e| panic!("U+{codepoint:04X} does not draw: {e}"));
            let outline = pen.0;
            (codepoint, Glyph {
                svg: path_data(&outline, 0),
                ink: outline.bounding_box(),
                advance: f64::from(metrics.advance_width(glyph).unwrap_or(0.0)),
                outline,
            })
        }).collect();
        FontCache { glyphs, upem }
    }

    /// The SVG path `d` attribute for a glyph.
    pub fn glyph_path(&self, codepoint: u32) -> Option<&str> {
        self.glyphs.get(&codepoint).map(|g| g.svg.as_str())
    }

    /// The outline of a glyph.
    pub fn glyph_bezpath(&self, codepoint: u32) -> Option<&BezPath> {
        self.glyphs.get(&codepoint).map(|g| &g.outline)
    }

    /// The box around a glyph's outline.
    pub fn glyph_ink(&self, codepoint: u32) -> Option<Rect> {
        self.glyphs.get(&codepoint).map(|g| g.ink)
    }

    /// The advance width of a glyph.
    pub fn glyph_advance(&self, codepoint: u32) -> Option<f64> {
        self.glyphs.get(&codepoint).map(|g| g.advance)
    }

    /// Font units per em. One em is four staff spaces.
    pub fn upem(&self) -> f64 {
        self.upem
    }

    /// Advance width in staff spaces.
    pub(super) fn width(&self, codepoint: u32) -> f64 {
        self.glyphs[&codepoint].advance / self.upem * 4.0
    }
}

/// The font cache, loaded on first use.
pub fn font_cache() -> &'static FontCache {
    FONT_CACHE.get_or_init(FontCache::load)
}

/// The embedded font file, for consumers that rasterize it themselves.
pub fn font_bytes() -> &'static [u8] {
    BRAVURA_OTF
}
