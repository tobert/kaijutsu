//! Cap'n Proto wire modules shared by client and server.
//!
//! Each SSH subsystem has its own standalone schema (`ui.capnp`, `console.capnp`,
//! `control.capnp`, `audio.capnp`, `video.capnp`, `xr.capnp`, `kaishd.capnp`).
//! Shared pure value types live in `common.capnp` (zero interfaces), so `capnpc`
//! emits one canonical Rust module in [`common_capnp`].

pub mod common_capnp {
    include!(concat!(env!("OUT_DIR"), "/common_capnp.rs"));
}

pub mod ui_capnp {
    include!(concat!(env!("OUT_DIR"), "/ui_capnp.rs"));
}

pub mod console_capnp {
    include!(concat!(env!("OUT_DIR"), "/console_capnp.rs"));
}

pub mod control_capnp {
    include!(concat!(env!("OUT_DIR"), "/control_capnp.rs"));
}

pub mod audio_capnp {
    include!(concat!(env!("OUT_DIR"), "/audio_capnp.rs"));
}

pub mod video_capnp {
    include!(concat!(env!("OUT_DIR"), "/video_capnp.rs"));
}

pub mod kaishd_capnp {
    include!(concat!(env!("OUT_DIR"), "/kaishd_capnp.rs"));
}

pub mod xr_capnp {
    include!(concat!(env!("OUT_DIR"), "/xr_capnp.rs"));
}

pub mod surface_capnp {
    include!(concat!(env!("OUT_DIR"), "/surface_capnp.rs"));
}

fn reader_options(traversal_limit_in_words: u64, nesting_limit: i32) -> capnp::message::ReaderOptions {
    let mut options = capnp::message::ReaderOptions::new();
    options.traversal_limit_in_words(Some(traversal_limit_in_words as usize));
    options.nesting_limit(nesting_limit);
    options
}

/// `kaijutsu-ui` (`ui.capnp`): 16 MiB traversal, nesting 32.
pub fn ui_reader_options() -> capnp::message::ReaderOptions {
    reader_options(2 * 1024 * 1024, 32)
}

/// `kaijutsu-console` (`console.capnp`): 8 MiB traversal, nesting 32.
pub fn console_reader_options() -> capnp::message::ReaderOptions {
    reader_options(1024 * 1024, 32)
}

/// `kaijutsu-control` (`control.capnp`): 4 MiB traversal, nesting 24.
pub fn control_reader_options() -> capnp::message::ReaderOptions {
    reader_options(512 * 1024, 24)
}

/// `kaijutsu-audio` (`audio.capnp`): 4 MiB traversal, nesting 16.
pub fn audio_reader_options() -> capnp::message::ReaderOptions {
    reader_options(512 * 1024, 16)
}

/// `kaijutsu-video` (`video.capnp`, reserved): 512 KiB traversal, nesting 16.
pub fn video_reader_options() -> capnp::message::ReaderOptions {
    reader_options(64 * 1024, 16)
}

/// `kaijutsu-xr` (`xr.capnp`): 16 KiB traversal, nesting 16.
pub fn xr_reader_options() -> capnp::message::ReaderOptions {
    reader_options(2048, 16)
}

/// `kaijutsu-surface` (`surface.capnp`): 32 KiB traversal, nesting 16.
pub fn surface_reader_options() -> capnp::message::ReaderOptions {
    reader_options(4096, 16)
}

mod block;
mod enums;
mod output;
mod surface;
mod xr;

pub use block::{
    parse_block_id, parse_block_metadata, parse_block_snapshot, parse_provenance,
    parse_style_spans, set_block_id, set_block_metadata, set_block_snapshot, set_style_spans,
};
pub use enums::{parse_block_flow_kind, parse_vfs_error_kind, vfs_error_kind_to_wire};
pub use output::{parse_output_data, set_output_data};
pub use surface::{
    parse_record_stop_action, parse_surface_brightness_mode, parse_surface_command,
    parse_surface_command_reply, parse_surface_hello, parse_surface_kind, parse_surface_mode,
    parse_surface_reading_mode, parse_surface_state, set_record_stop_action,
    set_surface_brightness_mode, set_surface_command, set_surface_command_reply,
    set_surface_hello, set_surface_kind, set_surface_mode, set_surface_reading_mode,
    set_surface_state,
};
pub use xr::{
    parse_xr_command, parse_xr_command_reply, parse_xr_react_tone, parse_xr_recenter_mode,
    parse_xr_scene_state, parse_xr_step_dir, set_xr_command, set_xr_command_reply,
    set_xr_react_tone, set_xr_recenter_mode, set_xr_scene_state, set_xr_step_dir,
};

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
