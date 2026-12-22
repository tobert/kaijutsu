//! Lean spatial/XR client core inspired by `beyondsky`.
//!
//! Keeps geometry, comfort gating, `lay_out`-backed score panels, and terminal
//! cell grids pure and testable without a headset or GPU.

pub mod canopy;
pub mod distance;
pub mod gate;
pub mod score_panel;
pub mod term_slot;
