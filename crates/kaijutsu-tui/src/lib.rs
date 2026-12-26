//! `kaijutsu-tui` — standalone ratatui terminal client over `kaijutsu-client`.
//!
//! [`bridge`] speaks Cap'n Proto via `ActorHandle`, [`present`] is the pure
//! block-to-lines mapper, [`render`] is the `Backend`-generic renderer, [`app`]
//! holds client state, and [`run`] drives the event loop.

pub mod app;
pub mod asks;
pub mod boards;
pub mod bridge;
pub mod client_id;
pub mod cmdline;
pub mod compose;
pub mod completion;
pub mod console;
pub mod copy;
pub mod entry;
pub mod inflight;
pub mod interrupt;
pub mod keys;
pub mod layout;
pub mod overlay_work;
pub mod picker;
pub mod refresh;
pub mod register_outbox;
pub mod repl;
pub mod present;
pub mod render;
pub mod run;
pub mod status;
pub mod diagnostics;
pub mod diff;
pub mod editor;
pub mod kitty;
pub mod score;
pub mod stage;
pub mod terminal_safe;
pub(crate) mod width;
