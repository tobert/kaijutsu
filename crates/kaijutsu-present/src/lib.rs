//! Presentation logic shared by kaijutsu's clients (`kaijutsu-tui`, the Android core).
//!
//! Stateless transforms mapping kernel data to display text, folds, markdown
//! spans, and semantic tones (`format::BlockTone`, `markdown::SpanTone`).

pub mod asks;
pub mod beats;
pub mod board;
pub mod context;
pub mod diff;
pub mod fold;
pub mod format;
#[cfg(feature = "kaish")]
pub mod kaish;
pub mod markdown;
pub mod reader;
pub mod source_layout;
pub mod source_style;
