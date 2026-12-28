//! The `kaijutsu.capnp` wire, as both the client and the server see it.
//!
//! The schema is compiled here, once. Conversions between the generated types
//! and `kaijutsu-types` live here too: `set_*` writes a value into a builder
//! and `parse_*` reads it back.

// Generated Cap'n Proto code. The generator refers to it by this path, so it
// sits at the crate root.
pub mod kaijutsu_capnp {
    include!(concat!(env!("OUT_DIR"), "/kaijutsu_capnp.rs"));
}

pub mod kaishd_capnp {
    include!(concat!(env!("OUT_DIR"), "/kaishd_capnp.rs"));
}

pub mod xr_capnp {
    include!(concat!(env!("OUT_DIR"), "/xr_capnp.rs"));
}

/// XR messages carry only small scalars and capabilities. Limit both ends
/// to 8 KiB of traversal per message, including the RPC envelope.
pub fn xr_reader_options() -> capnp::message::ReaderOptions {
    let mut options = capnp::message::ReaderOptions::new();
    options.traversal_limit_in_words(Some(1024));
    options.nesting_limit(16);
    options
}

mod block;
mod enums;
mod output;

pub use block::{
    parse_block_id, parse_block_metadata, parse_block_snapshot, parse_provenance,
    parse_style_spans, set_block_id, set_block_metadata, set_block_snapshot, set_style_spans,
};
pub use enums::{parse_block_flow_kind, parse_vfs_error_kind, vfs_error_kind_to_wire};
pub use output::{parse_output_data, set_output_data};

/// Why a value could not be read off the wire.
///
/// The variants stay apart because a client treats a kernel that answered with
/// something unreadable differently from a transport that failed.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("Cap'n Proto error: {0}")]
    Capnp(#[from] capnp::Error),
    #[error("Not in schema: {0}")]
    NotInSchema(#[from] capnp::NotInSchema),
    #[error("UTF-8 error: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("{0}")]
    Corrupt(String),
}

impl From<DecodeError> for capnp::Error {
    fn from(error: DecodeError) -> Self {
        match error {
            DecodeError::Capnp(e) => e,
            other => capnp::Error::failed(other.to_string()),
        }
    }
}
