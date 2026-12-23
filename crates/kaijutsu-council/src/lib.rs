//! Client for a nagaya server (`/v1/nagaya`).
//!
//! - [`client`]: [`CouncilClient`] HTTP transport and typed [`CouncilError`].
//! - [`calls`]: `/v1/nagaya` calls as [`CouncilClient`] methods.
//! - [`sse`]: SSE decoder for streamed replies.
//! - [`json`]: order-preserving JSON value.

pub mod client;
pub mod calls;
pub mod json;
pub mod sse;
#[cfg(any(test, feature = "test-util"))]
pub mod test_server;

pub use calls::{GenerationEvent, GenerationStream};
pub use client::{CouncilClient, CouncilError};
pub use json::Json;
pub use nagaya_api;
pub use nagaya_client;
