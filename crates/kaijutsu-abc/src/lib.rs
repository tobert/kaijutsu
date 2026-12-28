//! ABC notation parser and MIDI generator.
//!
//! This crate provides tools for parsing ABC music notation into a structured
//! AST, and converting that AST to MIDI.
//!
//! # Example
//!
//! ```
//! use kaijutsu_abc::{parse, to_midi, MidiParams};
//!
//! let abc = r#"
//! X:1
//! T:Test Tune
//! M:4/4
//! L:1/8
//! K:G
//! GABc dedB|cBAG D2D2|
//! "#;
//!
//! let result = parse(abc);
//! if !result.has_errors() {
//!     // parse() returns Vec<Tune> — files can hold multiple tunes
//!     let tune = &result.value[0];
//!     let midi_bytes = to_midi(tune, &MidiParams::default());
//!     // midi_bytes is a valid SMF format 0 MIDI file
//! }
//! ```

use std::borrow::Cow;

pub mod ast;
pub mod engrave;
pub mod feedback;
pub mod midi;
pub mod performance;
pub mod parser;
pub mod transcribe;

pub use ast::*;
pub use feedback::{Feedback, FeedbackLevel, ParseResult};

/// Controls how strictly the parser treats incomplete or malformed input.
///
/// The same parser front-end is used for all modes; the mode only changes
/// which conditions are reported as errors vs warnings vs silently accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParseMode {
    /// Structural violations (body before K:, missing X:, missing K:) are
    /// errors. Use for inputs that claim to be complete tunes.
    Strict,
    /// Missing required fields warn but parsing continues with defaults.
    /// The historical behavior of [`parse`]; preserved for back-compat.
    #[default]
    Generous,
    /// Treat input as a fragment per spec §2.3 — no header is expected, so
    /// missing X:/K:/M: and "body before K:" are not reported. Used for
    /// spec-example fixtures and inline ABC.
    Fragment,
}

/// Parse ABC notation into a list of Tune ASTs (generous mode).
///
/// A `.abc` source can contain multiple tunes delimited by `X:N` lines.
/// Even single-tune input returns a `Vec<Tune>` of length 1; fragments
/// without any `X:` line still return a one-element Vec containing the
/// fragment as a single Tune.
pub fn parse(input: &str) -> ParseResult<Vec<Tune>> {
    parser::parse(input, ParseMode::Generous)
}

/// Parse ABC notation with an explicit [`ParseMode`].
///
/// Use [`ParseMode::Strict`] for inputs claimed to be complete tunes,
/// [`ParseMode::Fragment`] for embedded snippets without headers, or
/// [`ParseMode::Generous`] to preserve the historical lenient behavior.
pub fn parse_with_mode(input: &str, mode: ParseMode) -> ParseResult<Vec<Tune>> {
    parser::parse(input, mode)
}

/// Parameters for MIDI generation
#[derive(Debug, Clone)]
pub struct MidiParams {
    /// MIDI velocity for notes (1-127), until a voice's first dynamic mark
    pub velocity: u8,
    /// Ticks per quarter note (typically 480)
    pub ticks_per_beat: u16,
    /// MIDI channel (0-15, default 0). Use 9 for GM drums.
    pub channel: u8,
    /// MIDI program number (0-127). If Some, a program change is emitted at track start.
    /// See General MIDI for standard mappings (e.g., 0=Piano, 33=Bass, 56=Trumpet).
    pub program: Option<u8>,
}

impl Default for MidiParams {
    fn default() -> Self {
        MidiParams {
            velocity: 80,
            ticks_per_beat: 480,
            channel: 0,
            program: None, // No program change by default (uses synth's default)
        }
    }
}

/// `abc` with a `Q:` header that plays a quarter note every `quarter`, when its
/// first tune's header names no tempo. A header `Q:` with a number is left
/// alone; words alone (`Q:"Freely"`) name no tempo. A `Q:` after `K:` is not
/// read, here or by the MIDI writer, so such a tune gets the given tempo. A
/// source without a `K:` line is returned unchanged.
pub fn with_default_tempo(abc: &str, quarter: std::time::Duration) -> Cow<'_, str> {
    let named = parse(abc)
        .value
        .first()
        .is_none_or(|tune| tune.header.tempo.as_ref().is_some_and(|tempo| !tempo.assumed));
    if named {
        return Cow::Borrowed(abc);
    }
    let mut at = 0;
    for line in abc.split_inclusive('\n') {
        if line.trim_start().starts_with("K:") {
            let field = tempo_field(quarter);
            return Cow::Owned(format!("{}{field}\n{}", &abc[..at], &abc[at..]));
        }
        at += line.len();
    }
    Cow::Borrowed(abc)
}

/// The `Q:` field for one quarter note every `quarter`. `Q:` counts whole beats,
/// so a tempo that is not a whole number of quarters per minute counts in
/// 1/200 notes, which holds it to 0.01 quarter per minute.
fn tempo_field(quarter: std::time::Duration) -> String {
    let us = quarter.as_micros().max(1) as f64;
    let whole = (60_000_000.0 / us).round();
    let fine = (3_000_000_000.0 / us).round();
    let exact = whole >= 1.0 && (60_000_000.0 / whole - us).abs() < 1.0;
    if exact || fine > f64::from(u16::MAX) {
        format!("Q:1/4={}", whole.clamp(1.0, f64::from(u16::MAX)) as u16)
    } else {
        format!("Q:1/200={}", fine.max(1.0) as u16)
    }
}

/// Convert a parsed Tune to MIDI bytes (SMF format 0)
pub fn to_midi(tune: &Tune, params: &MidiParams) -> Vec<u8> {
    midi::generate(tune, params)
}
