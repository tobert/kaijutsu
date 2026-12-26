//! VR-first spatial client core inspired by `beyondsky`.
//!
//! Keeps geometry, comfort gating, input mapping, voice draft invariants,
//! `lay_out`-backed score panels, and terminal cell grids pure and testable
//! without a headset or GPU. Enable the `openxr` feature for the live BSB2
//! Vulkan/OpenXR + gamepad session.

pub mod avatar;
pub mod bubbles;
pub mod canopy;
pub mod distance;
pub mod gate;
pub mod input;
pub mod pose;
pub mod record;
pub mod score_panel;
pub mod term_slot;
pub mod voice;
pub mod xr_cmd;

#[cfg(feature = "openxr")]
pub mod live;
#[cfg(feature = "openxr")]
pub mod xr_session;
