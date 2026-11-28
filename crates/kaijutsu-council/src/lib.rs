//! Client for a council v2 server.
//!
//! - [`client`]: [`CouncilClient`] HTTP transport and typed [`CouncilError`].
//! - [`calls`]: council v2 calls as [`CouncilClient`] methods.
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
