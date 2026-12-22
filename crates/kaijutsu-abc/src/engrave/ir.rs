//! Positioned notation: what the layout produces and every renderer consumes.

use kurbo::{Affine, BezPath, Point, Rect, Shape};

use super::font::font_cache;

/// Options controlling the engraving layout.
#[derive(Debug, Clone)]
pub struct EngravingOptions {
    /// Distance between adjacent staff lines. Every other size follows it.
    pub staff_spacing: f64,
    /// Space around the score.
    pub margin: f64,
    /// CSS color of the notation.
    pub color: String,
}

impl Default for EngravingOptions {
    fn default() -> Self {
        EngravingOptions {
            staff_spacing: 10.0,
            margin: 20.0,
            color: "#ffffff".to_string(),
        }
    }
}

/// One positioned mark, with y pointing down.
#[derive(Debug, Clone)]
pub enum EngravingElement {
    /// A glyph of the music font, at its font origin.
    Glyph { codepoint: u32, x: f64, y: f64, scale: f64 },
    /// A straight stroke with flat ends (staff line, stem, barline, ledger).
    Line { x1: f64, y1: f64, x2: f64, y2: f64, width: f64 },
    /// A filled shape (beam, tie, slur, repeat dot).
    Path { path: BezPath },
    /// Text in the reader's own font, starting at `x` on baseline `y`.
    Text { content: String, x: f64, y: f64, size: f64 },
}

/// Estimated width of `text`. The renderer picks the font, so the layout
/// allows for a wide one.
pub(super) fn text_width(text: &str, size: f64) -> f64 {
    text.chars().map(|c| if u32::from(c) >= 0x1100 { 1.0 } else { 0.55 }).sum::<f64>() * size
}

impl EngravingElement {
    /// The box this mark covers. Text width is an estimate.
    pub fn bounds(&self) -> Rect {
        match self {
            Self::Glyph { codepoint, x, y, scale } => {
                let ink = font_cache().glyph_ink(*codepoint).unwrap_or(Rect::ZERO);
                Rect::new(x + ink.x0 * scale, y + ink.y0 * scale, x + ink.x1 * scale, y + ink.y1 * scale)
            }
            Self::Line { x1, y1, x2, y2, width } => {
                let length = (x2 - x1).hypot(y2 - y1).max(f64::MIN_POSITIVE);
                let (dx, dy) = ((y2 - y1).abs() / length * width / 2.0, (x2 - x1).abs() / length * width / 2.0);
                Rect::from_points(Point::new(*x1, *y1), Point::new(*x2, *y2)).inflate(dx, dy)
            }
            Self::Path { path } => path.bounding_box(),
            Self::Text { content, x, y, size } =>
                Rect::new(*x, y - size * 0.8, x + text_width(content, *size), y + size * 0.25),
        }
    }

    pub(super) fn move_down(&mut self, by: f64) {
        match self {
            Self::Glyph { y, .. } | Self::Text { y, .. } => *y += by,
            Self::Line { y1, y2, .. } => { *y1 += by; *y2 += by; }
            Self::Path { path } => path.apply_affine(Affine::translate((0.0, by))),
        }
    }
}

/// Size and origin of a drawing, margins included.
#[derive(Debug, Clone, Copy)]
pub struct EngravingBounds {
    pub width: f64,
    pub height: f64,
    pub origin_x: f64,
    pub origin_y: f64,
}

/// The box around `elements` with `margin` on each side.
pub fn engraving_bounds(elements: &[EngravingElement], margin: f64) -> EngravingBounds {
    let ink = elements.iter().map(EngravingElement::bounds).reduce(|a, b| a.union(b))
        .unwrap_or(Rect::new(0.0, 0.0, 100.0, 100.0));
    EngravingBounds {
        width: ink.width() + margin * 2.0,
        height: ink.height() + margin * 2.0,
        origin_x: ink.x0 - margin,
        origin_y: ink.y0 - margin,
    }
}

/// Bounds of one system on a page `width` wide. Every system that fits gets
/// the same width and origin, so drawing each at page width keeps one staff
/// size down the page. A system too wide for the page keeps its own width.
pub fn system_bounds(elements: &[EngravingElement], margin: f64, width: f64) -> EngravingBounds {
    let ink = engraving_bounds(elements, margin);
    let left = ink.origin_x.min(-margin);
    let right = (ink.origin_x + ink.width).max(width - margin);
    EngravingBounds { origin_x: left, width: right - left, ..ink }
}
