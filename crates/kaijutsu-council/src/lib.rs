//! Thin kaijutsu adapter over `nagaya-client` for a nagaya server (`/v1/nagaya`).
//!
//! - [`client`]: [`CouncilClient`] wrapper, headers, and typed [`CouncilError`].
//! - [`calls`]: `/v1/nagaya` calls and [`GenerationStream`] over `nagaya_client::Client`.
//! - [`json`]: order-preserving JSON value.

pub mod client;
pub mod calls;
pub mod json;
#[cfg(any(test, feature = "test-util"))]
pub mod test_server;

pub use calls::{GenerationEvent, GenerationStream};
pub use client::{CouncilClient, CouncilError};
pub use json::Json;
pub use nagaya_api;
pub use nagaya_client;
