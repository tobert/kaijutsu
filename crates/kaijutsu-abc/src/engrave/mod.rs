//! Music engraving: ABC tune to positioned notation to SVG.
//!
//! 1. `plan` reads each voice once and settles everything that does not
//!    depend on width: staff positions, rhythm glyphs, beams, curves, lyrics.
//! 2. `space` lines up the voices in time columns, breaks them into systems
//!    and stretches each system to the width.
//! 3. `draw` places the marks.
//!
//! A new width repeats only the last two steps. [`layout`] has the entry points and
//! [`svg`] writes the result.

mod draw;
pub mod font;
pub mod ir;
mod kit;
pub mod layout;
mod plan;
pub mod smufl;
mod space;
pub mod svg;

pub use ir::{EngravingElement, EngravingOptions};

use crate::ast::Tune;

/// Engrave a tune on one long system as an SVG document.
pub fn engrave_to_svg(tune: &Tune, options: &EngravingOptions) -> String {
    svg::to_svg(&layout::engrave(tune, options), options.margin, &options.color)
}
