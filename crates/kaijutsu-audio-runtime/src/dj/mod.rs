//! Musical cue scheduling and playback.
mod audio;
pub mod core;
pub(crate) mod midi;
mod prefetch;
pub(crate) mod thread;

pub use thread::DjPulse;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use audio::{dispatch_render_cue, handle_prefetch_outcome};
#[cfg(all(test, target_os = "linux"))]
pub(crate) use prefetch::{CasPrefetch, PrefetchKind};
