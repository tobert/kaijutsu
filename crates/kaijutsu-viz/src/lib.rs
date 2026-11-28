//! D3-inspired scales, data-join reconciler, and layout primitives.
//!
//! Continuous scales extrapolate outside their domain by default; opt into
//! clamping with `.clamp(true)`. Every continuous scale provides `invert` and
//! every threshold scale provides `invert_extent`.

pub mod fsn;
pub mod join;
pub mod layout;
pub mod scales;
