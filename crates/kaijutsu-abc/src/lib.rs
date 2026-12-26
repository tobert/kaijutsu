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
    /// MIDI velocity for notes (1-127)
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

/// Convert a Tune back to ABC notation string
pub fn to_abc(tune: &Tune) -> String {
    let mut output = String::new();

    // Header fields
    output.push_str(&format!("X:{}\n", tune.header.reference));
    output.push_str(&format!("T:{}\n", tune.header.title));

    for title in &tune.header.titles {
        output.push_str(&format!("T:{}\n", title));
    }

    if let Some(composer) = &tune.header.composer {
        output.push_str(&format!("C:{}\n", composer));
    }
    if let Some(rhythm) = &tune.header.rhythm {
        output.push_str(&format!("R:{}\n", rhythm));
    }

    if let Some(meter) = &tune.header.meter {
        output.push_str("M:");
        match meter {
            Meter::Simple {
                numerator,
                denominator,
            } => {
                output.push_str(&format!("{}/{}\n", numerator, denominator));
            }
            Meter::Common => output.push_str("C\n"),
            Meter::Cut => output.push_str("C|\n"),
            Meter::None => output.push_str("none\n"),
        }
    }

    if let Some(unit_length) = &tune.header.unit_length {
        output.push_str(&format!(
            "L:{}/{}\n",
            unit_length.numerator, unit_length.denominator
        ));
    }

    if let Some(tempo) = &tune.header.tempo {
        output.push_str(&format!(
            "Q:{}/{}={}\n",
            tempo.beat_unit.0, tempo.beat_unit.1, tempo.bpm
        ));
    }

    // Key (must be last in header)
    output.push_str("K:");
    output.push_str(format_note_name(&tune.header.key.root));
    if let Some(acc) = tune.header.key.accidental {
        output.push_str(format_accidental(&acc));
    }
    if tune.header.key.mode != Mode::Major {
        output.push_str(format_mode(&tune.header.key.mode));
    }
    output.push('\n');

    // Voice bodies
    for voice in &tune.voices {
        for element in &voice.elements {
            format_element(&mut output, element);
        }
    }

    output.push('\n');
    output
}

fn format_note_name(note: &NoteName) -> &'static str {
    match note {
        NoteName::C => "C",
        NoteName::D => "D",
        NoteName::E => "E",
        NoteName::F => "F",
        NoteName::G => "G",
        NoteName::A => "A",
        NoteName::B => "B",
    }
}

/// Key-signature accidental syntax (`K:F#`, `K:Bb`). For a note prefix use
/// [`format_note_accidental`] instead — notes use `^/_/=`, not `#/b`.
fn format_accidental(acc: &Accidental) -> &'static str {
    match acc {
        Accidental::Sharp => "#",
        Accidental::Flat => "b",
        Accidental::DoubleSharp => "##",
        Accidental::DoubleFlat => "bb",
        Accidental::Natural => "=",
    }
}

/// Note-accidental syntax (ABC v2.1 §4.2): `^`/`_`/`=` and the doubled `^^`/`__`.
/// `#`/`b` are key-signature spellings the parser does NOT accept on a note, so
/// emitting them here would break to_abc → parse round-trips.
fn format_note_accidental(acc: &Accidental) -> &'static str {
    match acc {
        Accidental::Sharp => "^",
        Accidental::Flat => "_",
        Accidental::DoubleSharp => "^^",
        Accidental::DoubleFlat => "__",
        Accidental::Natural => "=",
    }
}

fn format_mode(mode: &Mode) -> &'static str {
    match mode {
        Mode::Major => "",
        Mode::Minor => "m",
        Mode::Ionian => "Ion",
        Mode::Dorian => "Dor",
        Mode::Phrygian => "Phr",
        Mode::Lydian => "Lyd",
        Mode::Mixolydian => "Mix",
        Mode::Aeolian => "Aeo",
        Mode::Locrian => "Loc",
    }
}

fn format_note(output: &mut String, note: &Note) {
    if let Some(acc) = note.accidental {
        output.push_str(format_note_accidental(&acc));
    }
    let note_name = format_note_name(&note.pitch);
    if note.octave >= 1 {
        output.push_str(&note_name.to_lowercase());
        for _ in 1..note.octave {
            output.push('\'');
        }
    } else {
        output.push_str(note_name);
        for _ in note.octave..0 {
            output.push(',');
        }
    }
    format_duration(output, &note.duration);
    if note.tie {
        output.push('-');
    }
}

fn format_element(output: &mut String, element: &Element) {
    match element {
        Element::Note(note) => format_note(output, note),
        Element::Chord(chord) => {
            output.push('[');
            for note in &chord.notes {
                if let Some(acc) = note.accidental {
                    output.push_str(format_note_accidental(&acc));
                }
                let note_name = format_note_name(&note.pitch);
                if note.octave >= 1 {
                    output.push_str(&note_name.to_lowercase());
                    for _ in 1..note.octave {
                        output.push('\'');
                    }
                } else {
                    output.push_str(note_name);
                    for _ in note.octave..0 {
                        output.push(',');
                    }
                }
                if note.tie {
                    output.push('-');
                }
            }
            output.push(']');
            format_duration(output, &chord.duration);
        }
        Element::Rest(rest) => {
            if rest.visible {
                if let Some(bars) = rest.multi_measure {
                    output.push_str(&format!("Z{}", bars));
                } else {
                    output.push('z');
                    format_duration(output, &rest.duration);
                }
            } else {
                output.push('x');
                format_duration(output, &rest.duration);
            }
        }
        Element::Bar(bar) => match bar {
            Bar::Single => output.push('|'),
            Bar::Double => output.push_str("||"),
            Bar::End => output.push_str("|]"),
            Bar::Start => output.push_str("[|"),
            Bar::RepeatStart => output.push_str("|:"),
            Bar::RepeatEnd => output.push_str(":|"),
            Bar::RepeatBoth => output.push_str("::"),
            Bar::FirstEnding => output.push_str("|1"),
            Bar::SecondEnding => output.push_str(":|2"),
            Bar::NthEnding(nums) => {
                output.push('|');
                for n in nums {
                    output.push_str(&n.to_string());
                }
            }
        },
        Element::LineBreak => output.push('\n'),
        Element::Space => output.push(' '),
        Element::ChordSymbol(symbol) => {
            output.push('"');
            output.push_str(symbol);
            output.push('"');
        }
        Element::Tuplet(tuplet) => {
            output.push_str(&format!("({}:{}", tuplet.p, tuplet.q));
            for elem in &tuplet.elements {
                format_element(output, elem);
            }
        }
        Element::GraceNotes {
            acciaccatura,
            notes,
        } => {
            if *acciaccatura {
                output.push_str("{/");
            } else {
                output.push('{');
            }
            for note in notes {
                format_note(output, note);
            }
            output.push('}');
        }
        Element::Lyrics { aligned, text } => {
            output.push_str(if *aligned { "w:" } else { "W:" });
            output.push_str(text);
        }
        Element::SymbolLine(text) => {
            output.push_str("s:");
            output.push_str(text);
        }
        Element::Overlay { layers } => {
            for _ in 0..*layers {
                output.push('&');
            }
        }
        Element::SlurGroup { elements: inner } => {
            output.push('(');
            for elem in inner {
                format_element(output, elem);
            }
            output.push(')');
        }
        Element::InlineField(_)
        | Element::Decoration(_)
        | Element::VoiceSwitch(_) => {}
    }
}

fn format_duration(output: &mut String, duration: &Duration) {
    if duration.numerator == 1 && duration.denominator == 1 {
        return;
    }
    if duration.denominator == 1 {
        output.push_str(&duration.numerator.to_string());
    } else if duration.numerator == 1 {
        output.push('/');
        if duration.denominator != 2 {
            output.push_str(&duration.denominator.to_string());
        }
    } else {
        output.push_str(&format!("{}/{}", duration.numerator, duration.denominator));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_abc_round_trips_note_accidentals() {
        // A note accidental must render in ABC note syntax (^ _ ^^ __ =), not
        // key-style #/b, so to_abc output re-parses to the same accidentals. §4.2.
        let abc = "X:1\nT:t\nM:4/4\nL:1/4\nK:C\n^C _D ^^E __F =G|\n";
        let tune = &parse(abc).value[0];
        let rendered = to_abc(tune);
        let reparsed = &parse(&rendered).value[0];
        let accs: Vec<Option<Accidental>> = reparsed.voices[0]
            .elements
            .iter()
            .filter_map(|e| match e {
                Element::Note(n) => Some(n.accidental),
                _ => None,
            })
            .collect();
        assert_eq!(
            accs,
            vec![
                Some(Accidental::Sharp),
                Some(Accidental::Flat),
                Some(Accidental::DoubleSharp),
                Some(Accidental::DoubleFlat),
                Some(Accidental::Natural),
            ],
            "note accidentals must round-trip; rendered: {rendered}"
        );
    }

    fn round_trip(abc: &str) -> String {
        let result = parse(abc);
        assert!(
            !result.has_errors(),
            "parse errors: {:?}",
            result.errors().collect::<Vec<_>>()
        );
        to_abc(&result.value[0])
    }

    #[test]
    fn tuplet_round_trip_preserves_ratio() {
        let abc = "X:1\nT:Test\nM:4/4\nL:1/8\nK:C\n(3:2ABC\n";
        let output = round_trip(abc);
        assert!(
            output.contains("(3:2"),
            "expected tuplet (3:2, got: {}",
            output
        );
    }

    #[test]
    fn grace_notes_round_trip() {
        let abc = "X:1\nT:Test\nM:4/4\nL:1/8\nK:C\n{AB}c\n";
        let output = round_trip(abc);
        assert!(
            output.contains("{AB}"),
            "expected grace notes {{AB}}, got: {}",
            output
        );
    }

    #[test]
    fn acciaccatura_round_trip() {
        let abc = "X:1\nT:Test\nM:4/4\nL:1/8\nK:C\n{/A}B\n";
        let output = round_trip(abc);
        assert!(
            output.contains("{/A}"),
            "expected acciaccatura {{/A}}, got: {}",
            output
        );
    }

    #[test]
    fn chord_symbol_round_trip() {
        let abc = "X:1\nT:Test\nM:4/4\nL:1/8\nK:C\n\"Am\"A2\n";
        let output = round_trip(abc);
        assert!(
            output.contains("\"Am\""),
            "expected chord symbol \"Am\", got: {}",
            output
        );
    }
}
