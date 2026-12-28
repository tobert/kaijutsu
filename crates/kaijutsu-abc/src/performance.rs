//! Pure, bounded ABC voice-to-channel note plan for a single explicit JD-Xi
//! session.
//!
//! This module does not open a device, emit MIDI bytes, or consult discovery.
//! It parses one ABC tune under [`ParseMode::Strict`], requires every voice to
//! carry an explicit `V:` id mapped in the caller's [`JdXiSession`], and turns
//! the tune into a deterministic list of note-on/note-off spans on the
//! configured JD-Xi channels (a nonempty subset of 1, 2, 3, 10, one-based).
//! There is no fallback channel, no
//! implicit single voice, and no broadcast: an unmapped, duplicate, or
//! anonymous voice is refused.
//!
//! The current ABC render path (`midi::events`) collapses every voice onto one
//! channel and leaves `MidiParams::velocity` unchecked. This plan instead
//! reuses the crate's MIDI writer one voice at a time on an explicitly mapped
//! channel, pre-checks raw AST bounds before repeat expansion, and accepts
//! only Note On / Note Off events. The writer's mandatory Set Tempo meta event
//! is ignored; a `%%MIDI program` change, any other meta/system event, or any
//! unknown `%%MIDI` directive is refused before or during planning.
//!
//! Every note takes the session's velocity: dynamic and accent marks are not
//! applied. Staccato shortens a note as it does elsewhere.
//!
//! Bounds: at most [`MAX_NOTES`] notes, at most [`MAX_PHRASE_TICKS`] ticks per
//! voice, at most [`MAX_NOTE_TICKS`] ticks per note, velocity in
//! `1..=MAX_VELOCITY`, and at most [`MAX_NOTE_WALL`] of wall time per note at
//! the tune's own `Q:` tempo (default quarter = 120 when absent). Ticks are at
//! [`TICKS_PER_QUARTER`] per quarter note.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::time::Duration;

use crate::ast::{Clef, Duration as AbcDuration, Element, Meter, Tune, UnitLength, Voice};
use crate::feedback::FeedbackLevel;
use crate::{midi, parse_with_mode, MidiParams, ParseMode};

pub mod phrase;

/// Ticks per quarter note in a [`NotePlan`].
pub const TICKS_PER_QUARTER: u16 = 480;
/// Highest velocity allowed in a plan.
pub const MAX_VELOCITY: u8 = 96;
/// Lowest velocity allowed in a plan (Note On velocity zero is a note off).
pub const MIN_VELOCITY: u8 = 1;
/// Maximum number of notes in one plan across every voice.
pub const MAX_NOTES: usize = 2048;
/// Maximum ticks one note may sound.
pub const MAX_NOTE_TICKS: u32 = 32 * TICKS_PER_QUARTER as u32;
/// Maximum ticks one voice may span, including rests.
pub const MAX_PHRASE_TICKS: u32 = 32 * TICKS_PER_QUARTER as u32;
/// Maximum wall-clock hold of one note at the tune's declared tempo.
pub const MAX_NOTE_WALL: Duration = Duration::from_secs(2);
/// The JD-Xi channels a session may explicitly configure (one-based).
pub const JD_XI_CHANNELS: [u8; 4] = [1, 2, 3, 10];

const MAX_NOTE_WALL_US: u128 = 2_000_000;
const MAX_ABC_BYTES: usize = 64 * 1024;
const MAX_RAW_ELEMENTS: usize = 4096;
const MAX_EXPANDED_ELEMENTS: usize = 4 * MAX_RAW_ELEMENTS;

/// One explicit `voice id -> JD-Xi channel` route (channels are one-based).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceRoute {
    pub voice: String,
    pub channel: u8,
}

/// A single explicit JD-Xi session: which ABC voices play which device
/// channels, and the velocity every planned note uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JdXiSession {
    routes: Vec<VoiceRoute>,
    velocity: u8,
}

impl JdXiSession {
    /// Build an explicit session mapping from a nonempty subset of JD-Xi
    /// channels `1, 2, 3, 10`. Voice ids must be unique and nonempty, channels
    /// must be unique, and `velocity` must be in `1..=MAX_VELOCITY`.
    ///
    /// The mapping is the only channel authority. Nothing defaults a voice to
    /// another channel, and no route broadcasts to multiple channels.
    pub fn new(routes: &[(&str, u8)], velocity: u8) -> Result<Self, PerformanceError> {
        if !(MIN_VELOCITY..=MAX_VELOCITY).contains(&velocity) {
            return Err(PerformanceError::VelocityOutOfRange(velocity));
        }
        if routes.is_empty() {
            return Err(PerformanceError::EmptySession);
        }
        let mut seen_voices = HashSet::new();
        let mut seen_channels = HashSet::new();
        let mut resolved = Vec::with_capacity(routes.len());
        for &(voice, channel) in routes {
            if voice.is_empty() || voice.trim() != voice {
                return Err(PerformanceError::InvalidVoiceName(voice.to_string()));
            }
            if !JD_XI_CHANNELS.contains(&channel) {
                return Err(PerformanceError::UnsupportedChannel(channel));
            }
            if !seen_voices.insert(voice.to_string()) {
                return Err(PerformanceError::DuplicateVoice(voice.to_string()));
            }
            if !seen_channels.insert(channel) {
                return Err(PerformanceError::DuplicateChannel(channel));
            }
            resolved.push(VoiceRoute { voice: voice.to_string(), channel });
        }
        resolved.sort_by_key(|route| route.channel);
        Ok(Self { routes: resolved, velocity })
    }

    pub fn routes(&self) -> &[VoiceRoute] {
        &self.routes
    }

    pub fn velocity(&self) -> u8 {
        self.velocity
    }

    fn channel_for(&self, voice: &str) -> Option<u8> {
        self.routes.iter().find(|route| route.voice == voice).map(|route| route.channel)
    }
}

/// One validated note span in a [`NotePlan`]. `channel` is one-based (10 is
/// GM percussion); use [`PlannedNote::wire_channel`] for the status byte nibble.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedNote {
    pub voice: String,
    pub channel: u8,
    pub pitch: u8,
    pub velocity: u8,
    pub start_tick: u32,
    pub duration_ticks: u32,
}

impl PlannedNote {
    pub fn end_tick(&self) -> u32 {
        self.start_tick.saturating_add(self.duration_ticks)
    }

    /// Zero-based MIDI channel for the wire status byte (`channel - 1`).
    pub fn wire_channel(&self) -> u8 {
        self.channel.saturating_sub(1)
    }
}

/// A validated, deterministic note plan. Notes are sorted by `(start_tick,
/// channel, pitch, duration_ticks)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotePlan {
    pub notes: Vec<PlannedNote>,
}

impl NotePlan {
    pub fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.notes.len()
    }

    pub fn end_tick(&self) -> u32 {
        self.notes.iter().map(|note| note.end_tick()).max().unwrap_or(0)
    }
}

/// Why a session mapping or ABC performance could not be planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerformanceError {
    EmptySession,
    VelocityOutOfRange(u8),
    InvalidVoiceName(String),
    DuplicateVoice(String),
    UnsupportedChannel(u8),
    DuplicateChannel(u8),
    AbcTooLarge { bytes: usize, max: usize },
    Parse(String),
    MultipleTunes(usize),
    NoTunes,
    NoVoices,
    UnsupportedDirective(String),
    InputTooLarge { elements: usize, max: usize },
    MissingVoiceId,
    AmbiguousVoice(String),
    MissingVoice(String),
    UnmappedVoice(String),
    BroadcastChannelDirective,
    ConflictingChannelDirective { voice: String, mapped: u8, declared: u8 },
    UnsupportedElement(&'static str),
    TooManyNotes { count: usize, max: usize },
    ZeroDurationNote { voice: String },
    NoteTooLong { ticks: u64, max: u32 },
    NoteTooLongWall { voice: String, duration_us: u128 },
    PhraseTooLong { ticks: u64, max: u32 },
    NonNoteOutput(String),
    UnbalancedNote { voice: String, pitch: u8 },
    MalformedEvent(String),
    NotOneNote(usize),
    LeadingRest { ticks: u32 },
}

impl fmt::Display for PerformanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySession => {
                write!(f, "JD-Xi session mapping must configure at least one voice")
            }
            Self::VelocityOutOfRange(velocity) => {
                write!(f, "velocity {velocity} is outside 1..={MAX_VELOCITY}")
            }
            Self::InvalidVoiceName(voice) => {
                write!(f, "voice name {voice:?} must be nonempty without surrounding whitespace")
            }
            Self::DuplicateVoice(voice) => {
                write!(f, "voice {voice:?} is mapped more than once")
            }
            Self::UnsupportedChannel(channel) => {
                write!(f, "channel {channel} is outside the JD-Xi channels 1, 2, 3, 10")
            }
            Self::DuplicateChannel(channel) => {
                write!(f, "channel {channel} is mapped to more than one voice")
            }
            Self::AbcTooLarge { bytes, max } => {
                write!(f, "ABC input is {bytes} bytes, over the {max}-byte limit")
            }
            Self::Parse(message) => write!(f, "ABC did not parse cleanly: {message}"),
            Self::MultipleTunes(count) => {
                write!(f, "ABC contains {count} tunes; a plan accepts exactly one")
            }
            Self::NoTunes => write!(f, "ABC contained no tune"),
            Self::NoVoices => write!(f, "ABC tune has no voices"),
            Self::UnsupportedDirective(directive) => {
                write!(f, "unsupported directive {directive:?}; refusing non-note or unknown %%MIDI directives")
            }
            Self::InputTooLarge { elements, max } => {
                write!(f, "ABC voice has more than {max} elements (stopped at {elements})")
            }
            Self::MissingVoiceId => {
                write!(f, "voice has no explicit V: id; cannot map an implicit voice")
            }
            Self::AmbiguousVoice(voice) => {
                write!(f, "voice id {voice:?} appears more than once")
            }
            Self::MissingVoice(voice) => {
                write!(f, "mapped voice {voice:?} has no music elements")
            }
            Self::UnmappedVoice(voice) => {
                write!(f, "voice {voice:?} has no explicit channel in the JD-Xi session mapping")
            }
            Self::BroadcastChannelDirective => {
                write!(f, "multi-voice tune has a single %%MIDI channel directive; refusing broadcast")
            }
            Self::ConflictingChannelDirective { voice, mapped, declared } => {
                write!(f, "voice {voice:?} maps to channel {mapped} but %%MIDI channel declares {declared}")
            }
            Self::UnsupportedElement(element) => {
                write!(f, "unsupported ABC element {element} for a JD-Xi note plan")
            }
            Self::TooManyNotes { count, max } => {
                write!(f, "plan has {count} notes, over the {max}-note limit")
            }
            Self::ZeroDurationNote { voice } => {
                write!(f, "voice {voice:?} has a note that lasts zero ticks")
            }
            Self::NoteTooLong { ticks, max } => {
                write!(f, "note lasts {ticks} ticks, over the {max}-tick ceiling")
            }
            Self::NoteTooLongWall { voice, duration_us } => {
                write!(
                    f,
                    "voice {voice:?} has a note lasting {duration_us} us, over the {MAX_NOTE_WALL_US} us wall ceiling"
                )
            }
            Self::PhraseTooLong { ticks, max } => {
                write!(f, "voice spans {ticks} ticks, over the {max}-tick phrase ceiling")
            }
            Self::NonNoteOutput(what) => write!(f, "refusing non-note output: {what}"),
            Self::UnbalancedNote { voice, pitch } => {
                write!(f, "voice {voice:?} left pitch {pitch} without a matching Note Off")
            }
            Self::MalformedEvent(message) => write!(f, "malformed MIDI event: {message}"),
            Self::NotOneNote(count) => write!(f, "expected exactly one note, found {count}"),
            Self::LeadingRest { ticks } => {
                write!(f, "the note starts {ticks} ticks in; a single note starts at once")
            }
        }
    }
}

impl std::error::Error for PerformanceError {}

/// Plan one ABC tune for one explicit JD-Xi session.
///
/// Strict parsing, a single tune, explicit unique voice ids, exactly one
/// mapped channel per voice, and bounded note spans/counts are all required.
/// No device or output path is touched.
pub fn plan(abc: &str, session: &JdXiSession) -> Result<NotePlan, PerformanceError> {
    plan_tune(&parse_one_tune(abc)?, session)
}

fn parse_one_tune(abc: &str) -> Result<Tune, PerformanceError> {
    if abc.len() > MAX_ABC_BYTES {
        return Err(PerformanceError::AbcTooLarge { bytes: abc.len(), max: MAX_ABC_BYTES });
    }
    reject_unsupported_directives(abc)?;

    let mut parsed = parse_with_mode(abc, ParseMode::Strict);
    if let Some(feedback) = parsed
        .feedback
        .iter()
        .find(|item| matches!(item.level, FeedbackLevel::Error | FeedbackLevel::Warning))
    {
        return Err(PerformanceError::Parse(feedback.message.clone()));
    }
    match parsed.value.len() {
        0 => Err(PerformanceError::NoTunes),
        1 => Ok(parsed.value.remove(0)),
        count => Err(PerformanceError::MultipleTunes(count)),
    }
}

fn plan_tune(tune: &Tune, session: &JdXiSession) -> Result<NotePlan, PerformanceError> {
    if tune.voices.is_empty() {
        return Err(PerformanceError::NoVoices);
    }
    if tune.header.midi_channel.is_some() && tune.voices.len() > 1 {
        return Err(PerformanceError::BroadcastChannelDirective);
    }

    // Resolve and preflight every raw voice before any repeat expansion.
    let mut seen = HashSet::new();
    let mut resolved: Vec<(&Voice, String, u8)> = Vec::with_capacity(tune.voices.len());
    for voice in &tune.voices {
        let Some(id) = voice
            .id
            .as_deref()
            .filter(|id| !id.is_empty() && id.trim() == *id)
            .map(|id| id.to_string())
        else {
            return Err(PerformanceError::MissingVoiceId);
        };
        if !seen.insert(id.clone()) {
            return Err(PerformanceError::AmbiguousVoice(id));
        }
        let Some(channel) = session.channel_for(&id) else {
            return Err(PerformanceError::UnmappedVoice(id));
        };
        if let Some(declared_wire) = tune.header.midi_channel {
            let declared = declared_wire.saturating_add(1);
            if declared != channel {
                return Err(PerformanceError::ConflictingChannelDirective {
                    voice: id.clone(),
                    mapped: channel,
                    declared,
                });
            }
        }
        if voice.elements.is_empty() {
            return Err(PerformanceError::MissingVoice(id.clone()));
        }
        preflight_raw(tune, voice, &id)?;
        resolved.push((voice, id, channel));
    }

    let microseconds_per_quarter = microseconds_per_quarter(tune);
    let mut notes = Vec::new();

    for (voice, voice_id, channel) in resolved {
        preflight_expanded(tune, voice, &voice_id)?;
        let single = single_voice_tune(tune, voice);
        let params = MidiParams {
            velocity: session.velocity,
            ticks_per_beat: TICKS_PER_QUARTER,
            channel: channel - 1,
            program: None,
        };
        let events = midi::events_at_one_level(&single, &params);
        let mut open: HashMap<u8, VecDeque<(u32, u8)>> = HashMap::new();
        let mut voice_notes = Vec::new();

        for event in events {
            let Some(&status) = event.data.first() else {
                return Err(PerformanceError::MalformedEvent("empty MIDI event".to_string()));
            };
            if status == 0xFF {
                // The crate's writer always emits Set Tempo at tick zero. It is
                // the only non-note event accepted, and it is not put in the plan.
                if event.data.get(1) == Some(&0x51) {
                    continue;
                }
                return Err(PerformanceError::NonNoteOutput(format!(
                    "meta event 0xFF 0x{:02X}",
                    event.data.get(1).copied().unwrap_or(0)
                )));
            }
            if status >= 0xF0 {
                return Err(PerformanceError::NonNoteOutput(format!(
                    "system MIDI status 0x{status:02X}"
                )));
            }
            let kind = status & 0xF0;
            let event_channel = (status & 0x0F) + 1;
            if event_channel != channel {
                return Err(PerformanceError::NonNoteOutput(format!(
                    "voice {voice_id:?} mapped to channel {channel} emitted on channel {event_channel}"
                )));
            }
            match kind {
                0x90 => {
                    if event.data.len() != 3 {
                        return Err(PerformanceError::MalformedEvent(format!(
                            "Note On event has {} data bytes",
                            event.data.len()
                        )));
                    }
                    let pitch = event.data[1];
                    let velocity = event.data[2];
                    if pitch > 127 || velocity > 127 {
                        return Err(PerformanceError::MalformedEvent(format!(
                            "Note On data out of range: pitch {pitch}, velocity {velocity}"
                        )));
                    }
                    if velocity == 0 {
                        close_note(
                            &mut open,
                            pitch,
                            event.tick,
                            &voice_id,
                            channel,
                            &mut voice_notes,
                            microseconds_per_quarter,
                        )?;
                    } else {
                        if !(MIN_VELOCITY..=MAX_VELOCITY).contains(&velocity) {
                            return Err(PerformanceError::VelocityOutOfRange(velocity));
                        }
                        open.entry(pitch).or_default().push_back((event.tick, velocity));
                    }
                }
                0x80 => {
                    if event.data.len() != 3 {
                        return Err(PerformanceError::MalformedEvent(format!(
                            "Note Off event has {} data bytes",
                            event.data.len()
                        )));
                    }
                    let pitch = event.data[1];
                    if pitch > 127 {
                        return Err(PerformanceError::MalformedEvent(format!(
                            "Note Off pitch out of range: {pitch}"
                        )));
                    }
                    close_note(
                        &mut open,
                        pitch,
                        event.tick,
                        &voice_id,
                        channel,
                        &mut voice_notes,
                        microseconds_per_quarter,
                    )?;
                }
                _ => {
                    return Err(PerformanceError::NonNoteOutput(format!(
                        "MIDI status 0x{status:02X}"
                    )));
                }
            }
        }

        for (pitch, queue) in &open {
            if queue.front().is_some() {
                return Err(PerformanceError::UnbalancedNote {
                    voice: voice_id.clone(),
                    pitch: *pitch,
                });
            }
        }
        notes.extend(voice_notes);
    }

    if notes.len() > MAX_NOTES {
        return Err(PerformanceError::TooManyNotes { count: notes.len(), max: MAX_NOTES });
    }
    notes.sort_by_key(|note| {
        (note.start_tick, note.channel, note.pitch, note.duration_ticks)
    });
    Ok(NotePlan { notes })
}

/// One planned note and how long it sounds at the tune's tempo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleNote {
    pub note: PlannedNote,
    pub hold: Duration,
}

/// [`plan`] for a tune that is exactly one note starting at tick zero.
/// Inline fields are refused: the hold comes from the header tempo alone.
pub fn plan_single_note(abc: &str, session: &JdXiSession) -> Result<SingleNote, PerformanceError> {
    let tune = parse_one_tune(abc)?;
    if tune.voices.iter().any(|voice| has_inline_field(&voice.elements)) {
        return Err(PerformanceError::UnsupportedElement("inline field"));
    }
    let mut notes = plan_tune(&tune, session)?.notes;
    if notes.len() != 1 {
        return Err(PerformanceError::NotOneNote(notes.len()));
    }
    let note = notes.remove(0);
    if note.start_tick != 0 {
        return Err(PerformanceError::LeadingRest { ticks: note.start_tick });
    }
    // `plan_tune` bounds this product by `MAX_NOTE_WALL`.
    let hold = Duration::from_micros(
        note.duration_ticks as u64 * microseconds_per_quarter(&tune) / TICKS_PER_QUARTER as u64,
    );
    Ok(SingleNote { note, hold })
}

fn has_inline_field(elements: &[Element]) -> bool {
    elements.iter().any(|element| match element {
        Element::InlineField(_) => true,
        Element::SlurGroup { elements } => has_inline_field(elements),
        Element::Tuplet(tuplet) => has_inline_field(&tuplet.elements),
        _ => false,
    })
}

/// Validate only the header directives we support. `%%MIDI program` is a
/// non-note command and is refused here rather than sent; unknown directives
/// are refused instead of silently ignored. `channel` is still cross-checked
/// against the explicit session mapping, and `transpose` only shifts pitch.
fn reject_unsupported_directives(abc: &str) -> Result<(), PerformanceError> {
    for raw_line in abc.lines() {
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("%%MIDI") else {
            continue;
        };
        let name = rest
            .trim()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        match name.as_str() {
            "channel" | "transpose" => {}
            _ => return Err(PerformanceError::UnsupportedDirective(line.to_string())),
        }
    }
    Ok(())
}

/// Bounded raw preflight: counts elements and notes and checks every duration
/// multiplication with checked/widened arithmetic BEFORE `midi::events` (or
/// even `expand_repeats`) can clone or expand the AST.
fn preflight_raw(tune: &Tune, voice: &Voice, voice_id: &str) -> Result<(), PerformanceError> {
    let mut state = RawScan {
        unit_ticks: unit_ticks_u64(tune.header.unit_length.unwrap_or_default()),
        meter: tune.header.meter.clone(),
        elements: 0,
        notes: 0,
        voice_id,
    };
    scan_raw(&voice.elements, &mut state)
}

struct RawScan<'a> {
    unit_ticks: u64,
    meter: Option<Meter>,
    elements: usize,
    notes: usize,
    voice_id: &'a str,
}

fn scan_raw(elements: &[Element], state: &mut RawScan<'_>) -> Result<(), PerformanceError> {
    for element in elements {
        bump_element(&mut state.elements, MAX_RAW_ELEMENTS)?;
        match element {
            Element::Note(note) => {
                let ticks = duration_ticks_u64(note.duration, state.unit_ticks);
                if ticks == 0 {
                    return Err(PerformanceError::ZeroDurationNote {
                        voice: state.voice_id.to_string(),
                    });
                }
                if ticks > MAX_NOTE_TICKS as u64 {
                    return Err(PerformanceError::NoteTooLong { ticks, max: MAX_NOTE_TICKS });
                }
                add_raw_notes(state, 1)?;
            }
            Element::Chord(chord) => {
                let ticks = duration_ticks_u64(chord.duration, state.unit_ticks);
                if ticks != 0 && ticks > MAX_NOTE_TICKS as u64 {
                    return Err(PerformanceError::NoteTooLong { ticks, max: MAX_NOTE_TICKS });
                }
                if ticks == 0 && !chord.notes.is_empty() {
                    return Err(PerformanceError::ZeroDurationNote {
                        voice: state.voice_id.to_string(),
                    });
                }
                add_raw_notes(state, chord.notes.len())?;
            }
            Element::Rest(rest) => {
                let ticks = if let Some(bars) = rest.multi_measure {
                    let bar_ticks = meter_bar_ticks_u64(state.meter.as_ref());
                    bar_ticks.checked_mul(bars as u64).unwrap_or(u64::MAX)
                } else {
                    duration_ticks_u64(rest.duration, state.unit_ticks)
                };
                if ticks > MAX_PHRASE_TICKS as u64 {
                    return Err(PerformanceError::PhraseTooLong {
                        ticks,
                        max: MAX_PHRASE_TICKS,
                    });
                }
            }
            Element::InlineField(field) => match field.field_type {
                'L' => {
                    if let Some(unit_length) = midi::inline_unit_length(&field.value) {
                        state.unit_ticks = unit_ticks_u64(unit_length);
                    }
                }
                'M' => state.meter = Some(midi::inline_meter(&field.value)),
                _ => {}
            },
            Element::GraceNotes { notes, .. } => {
                add_raw_notes(state, notes.len())?;
            }
            Element::Tuplet(tuplet) => {
                let q = tuplet.q as u64;
                let p = (tuplet.p as u64).max(1);
                for inner in &tuplet.elements {
                    bump_element(&mut state.elements, MAX_RAW_ELEMENTS)?;
                    match inner {
                        Element::Note(note) => {
                            let base = duration_ticks_u64(note.duration, state.unit_ticks);
                            let ticks = base.checked_mul(q).map(|v| v / p).unwrap_or(u64::MAX);
                            if ticks == 0 {
                                return Err(PerformanceError::ZeroDurationNote {
                                    voice: state.voice_id.to_string(),
                                });
                            }
                            if ticks > MAX_NOTE_TICKS as u64 {
                                return Err(PerformanceError::NoteTooLong {
                                    ticks,
                                    max: MAX_NOTE_TICKS,
                                });
                            }
                            add_raw_notes(state, 1)?;
                        }
                        Element::Chord(chord) => {
                            let base = duration_ticks_u64(chord.duration, state.unit_ticks);
                            let ticks = base.checked_mul(q).map(|v| v / p).unwrap_or(u64::MAX);
                            if ticks != 0 && ticks > MAX_NOTE_TICKS as u64 {
                                return Err(PerformanceError::NoteTooLong {
                                    ticks,
                                    max: MAX_NOTE_TICKS,
                                });
                            }
                            if ticks == 0 && !chord.notes.is_empty() {
                                return Err(PerformanceError::ZeroDurationNote {
                                    voice: state.voice_id.to_string(),
                                });
                            }
                            add_raw_notes(state, chord.notes.len())?;
                        }
                        Element::Rest(rest) => {
                            let base = duration_ticks_u64(rest.duration, state.unit_ticks);
                            let ticks = base.checked_mul(q).map(|v| v / p).unwrap_or(u64::MAX);
                            if ticks > MAX_PHRASE_TICKS as u64 {
                                return Err(PerformanceError::PhraseTooLong {
                                    ticks,
                                    max: MAX_PHRASE_TICKS,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            Element::SlurGroup { elements } => scan_raw(elements, state)?,
            Element::Overlay { .. } => {
                return Err(PerformanceError::UnsupportedElement("voice overlay '&'"));
            }
            Element::VoiceSwitch(_) => {
                return Err(PerformanceError::UnsupportedElement("voice switch"));
            }
            _ => {}
        }
    }
    Ok(())
}

fn add_raw_notes(state: &mut RawScan<'_>, count: usize) -> Result<(), PerformanceError> {
    state.notes = state.notes.saturating_add(count);
    if state.notes > MAX_NOTES {
        return Err(PerformanceError::TooManyNotes { count: state.notes, max: MAX_NOTES });
    }
    Ok(())
}

fn bump_element(elements: &mut usize, max: usize) -> Result<(), PerformanceError> {
    *elements += 1;
    if *elements > max {
        return Err(PerformanceError::InputTooLarge { elements: *elements, max });
    }
    Ok(())
}

/// Second bounded pass, after the raw AST has passed preflight: expand slurs
/// and repeats, then re-check exact tick span, note count, and per-note
/// duration ceilings using widened arithmetic before handing the voice to the
/// MIDI writer. Returns how long the voice lasts, rests included.
fn preflight_expanded(tune: &Tune, voice: &Voice, voice_id: &str) -> Result<u32, PerformanceError> {
    let flat = flatten_slurs(&voice.elements);
    let expanded = midi::expand_repeats(&flat);
    let mut state = ExpandedScan {
        unit_ticks: unit_ticks_u64(tune.header.unit_length.unwrap_or_default()),
        meter: tune.header.meter.clone(),
        tick: 0,
        notes: 0,
        elements: 0,
        pending_graces: 0,
        voice_id,
    };
    scan_expanded(&expanded, &mut state)?;
    // `advance` holds the total under `MAX_PHRASE_TICKS`.
    Ok(state.tick as u32)
}

struct ExpandedScan<'a> {
    unit_ticks: u64,
    meter: Option<Meter>,
    tick: u64,
    notes: usize,
    elements: usize,
    pending_graces: usize,
    voice_id: &'a str,
}

impl<'a> ExpandedScan<'a> {
    fn add_notes(&mut self, count: usize) -> Result<(), PerformanceError> {
        self.notes = self.notes.saturating_add(count);
        if self.notes > MAX_NOTES {
            return Err(PerformanceError::TooManyNotes { count: self.notes, max: MAX_NOTES });
        }
        Ok(())
    }

    fn advance(&mut self, amount: u64) -> Result<(), PerformanceError> {
        let next = self.tick.checked_add(amount).unwrap_or(u64::MAX);
        if next > MAX_PHRASE_TICKS as u64 {
            return Err(PerformanceError::PhraseTooLong {
                ticks: next,
                max: MAX_PHRASE_TICKS,
            });
        }
        self.tick = next;
        Ok(())
    }

    fn stolen_grace_ticks(&self, main_ticks: u64, count: usize) -> u64 {
        if count == 0 {
            return 0;
        }
        let base = (self.unit_ticks / 8).max(1);
        let total = base
            .saturating_mul(count as u64)
            .min(main_ticks / 2);
        let each = (total / count as u64).max(1);
        each.saturating_mul(count as u64)
    }
}

fn scan_expanded(elements: &[Element], state: &mut ExpandedScan<'_>) -> Result<(), PerformanceError> {
    for element in elements {
        bump_element(&mut state.elements, MAX_EXPANDED_ELEMENTS)?;
        match element {
            Element::Note(note) => {
                let main_ticks = duration_ticks_u64(note.duration, state.unit_ticks);
                if main_ticks == 0 {
                    return Err(PerformanceError::ZeroDurationNote {
                        voice: state.voice_id.to_string(),
                    });
                }
                if main_ticks > MAX_NOTE_TICKS as u64 {
                    return Err(PerformanceError::NoteTooLong {
                        ticks: main_ticks,
                        max: MAX_NOTE_TICKS,
                    });
                }
                let graces = std::mem::take(&mut state.pending_graces);
                let stolen = state.stolen_grace_ticks(main_ticks, graces);
                state.add_notes(graces.saturating_add(1))?;
                state.advance(main_ticks.max(stolen))?;
            }
            Element::Chord(chord) => {
                let main_ticks = duration_ticks_u64(chord.duration, state.unit_ticks);
                if main_ticks == 0 && !chord.notes.is_empty() {
                    return Err(PerformanceError::ZeroDurationNote {
                        voice: state.voice_id.to_string(),
                    });
                }
                if main_ticks > MAX_NOTE_TICKS as u64 {
                    return Err(PerformanceError::NoteTooLong {
                        ticks: main_ticks,
                        max: MAX_NOTE_TICKS,
                    });
                }
                let graces = std::mem::take(&mut state.pending_graces);
                let stolen = state.stolen_grace_ticks(main_ticks, graces);
                state.add_notes(graces.saturating_add(chord.notes.len()))?;
                state.advance(main_ticks.max(stolen))?;
            }
            Element::Rest(rest) => {
                let amount = if let Some(bars) = rest.multi_measure {
                    let bar_ticks = meter_bar_ticks_u64(state.meter.as_ref());
                    bar_ticks.checked_mul(bars as u64).unwrap_or(u64::MAX)
                } else {
                    duration_ticks_u64(rest.duration, state.unit_ticks)
                };
                state.advance(amount)?;
            }
            Element::Bar(_) => {}
            Element::InlineField(field) => match field.field_type {
                'L' => {
                    if let Some(unit_length) = midi::inline_unit_length(&field.value) {
                        state.unit_ticks = unit_ticks_u64(unit_length);
                    }
                }
                'M' => state.meter = Some(midi::inline_meter(&field.value)),
                _ => {}
            },
            Element::GraceNotes { notes, .. } => {
                // The MIDI writer replaces any unconsumed grace run.
                state.pending_graces = notes.len();
            }
            Element::Tuplet(tuplet) => {
                let q = tuplet.q as u64;
                let p = (tuplet.p as u64).max(1);
                for inner in &tuplet.elements {
                    bump_element(&mut state.elements, MAX_EXPANDED_ELEMENTS)?;
                    match inner {
                        Element::Note(note) => {
                            let base = duration_ticks_u64(note.duration, state.unit_ticks);
                            let ticks = base.checked_mul(q).map(|v| v / p).unwrap_or(u64::MAX);
                            if ticks == 0 {
                                return Err(PerformanceError::ZeroDurationNote {
                                    voice: state.voice_id.to_string(),
                                });
                            }
                            if ticks > MAX_NOTE_TICKS as u64 {
                                return Err(PerformanceError::NoteTooLong {
                                    ticks,
                                    max: MAX_NOTE_TICKS,
                                });
                            }
                            state.add_notes(1)?;
                            state.advance(ticks)?;
                        }
                        Element::Rest(rest) => {
                            let base = duration_ticks_u64(rest.duration, state.unit_ticks);
                            let ticks = base.checked_mul(q).map(|v| v / p).unwrap_or(u64::MAX);
                            state.advance(ticks)?;
                        }
                        Element::Chord(chord) => {
                            let base = duration_ticks_u64(chord.duration, state.unit_ticks);
                            let ticks = base.checked_mul(q).map(|v| v / p).unwrap_or(u64::MAX);
                            if ticks == 0 && !chord.notes.is_empty() {
                                return Err(PerformanceError::ZeroDurationNote {
                                    voice: state.voice_id.to_string(),
                                });
                            }
                            if ticks > MAX_NOTE_TICKS as u64 {
                                return Err(PerformanceError::NoteTooLong {
                                    ticks,
                                    max: MAX_NOTE_TICKS,
                                });
                            }
                            state.add_notes(chord.notes.len())?;
                            state.advance(ticks)?;
                        }
                        _ => {}
                    }
                }
            }
            Element::Overlay { .. } => {
                return Err(PerformanceError::UnsupportedElement("voice overlay '&'"));
            }
            Element::VoiceSwitch(_) => {
                return Err(PerformanceError::UnsupportedElement("voice switch"));
            }
            _ => {}
        }
    }
    Ok(())
}

fn flatten_slurs(elements: &[Element]) -> Vec<Element> {
    let mut out = Vec::with_capacity(elements.len());
    for element in elements {
        match element {
            Element::SlurGroup { elements } => out.extend(flatten_slurs(elements)),
            other => out.push(other.clone()),
        }
    }
    out
}

fn close_note(
    open: &mut HashMap<u8, VecDeque<(u32, u8)>>,
    pitch: u8,
    end_tick: u32,
    voice_id: &str,
    channel: u8,
    voice_notes: &mut Vec<PlannedNote>,
    microseconds_per_quarter: u64,
) -> Result<(), PerformanceError> {
    let Some(queue) = open.get_mut(&pitch) else {
        return Err(PerformanceError::UnbalancedNote {
            voice: voice_id.to_string(),
            pitch,
        });
    };
    let Some((start_tick, velocity)) = queue.pop_front() else {
        return Err(PerformanceError::UnbalancedNote {
            voice: voice_id.to_string(),
            pitch,
        });
    };
    let Some(duration_ticks) = end_tick.checked_sub(start_tick) else {
        return Err(PerformanceError::MalformedEvent(format!(
            "Note Off at tick {end_tick} precedes Note On at tick {start_tick}"
        )));
    };
    if duration_ticks == 0 {
        return Err(PerformanceError::ZeroDurationNote { voice: voice_id.to_string() });
    }
    if duration_ticks > MAX_NOTE_TICKS {
        return Err(PerformanceError::NoteTooLong {
            ticks: duration_ticks as u64,
            max: MAX_NOTE_TICKS,
        });
    }
    if end_tick > MAX_PHRASE_TICKS {
        return Err(PerformanceError::PhraseTooLong {
            ticks: end_tick as u64,
            max: MAX_PHRASE_TICKS,
        });
    }
    let wall_us = (duration_ticks as u128)
        .saturating_mul(microseconds_per_quarter as u128)
        / TICKS_PER_QUARTER as u128;
    if wall_us > MAX_NOTE_WALL_US {
        return Err(PerformanceError::NoteTooLongWall {
            voice: voice_id.to_string(),
            duration_us: wall_us,
        });
    }
    voice_notes.push(PlannedNote {
        voice: voice_id.to_string(),
        channel,
        pitch,
        velocity,
        start_tick,
        duration_ticks,
    });
    Ok(())
}

fn single_voice_tune(tune: &Tune, voice: &Voice) -> Tune {
    let mut header = tune.header.clone();
    // The explicit session mapping is the sole channel authority. Clear the
    // tune-level directive and percussion auto-channel so the MIDI writer uses
    // `MidiParams::channel` rather than silently switching channels.
    header.midi_channel = None;
    if header.key.clef == Some(Clef::Percussion) {
        header.key.clef = None;
    }
    Tune { header, voices: vec![voice.clone()] }
}

fn unit_ticks_u64(unit_length: UnitLength) -> u64 {
    (TICKS_PER_QUARTER as u64 * 4 * unit_length.numerator as u64)
        / unit_length.denominator.max(1) as u64
}

fn duration_ticks_u64(duration: AbcDuration, unit_ticks: u64) -> u64 {
    unit_ticks
        .checked_mul(duration.numerator as u64)
        .map(|value| value / duration.denominator.max(1) as u64)
        .unwrap_or(u64::MAX)
}

fn meter_bar_ticks_u64(meter: Option<&Meter>) -> u64 {
    let (numerator, denominator) = meter.map(|meter| meter.to_fraction()).unwrap_or((4, 4));
    (TICKS_PER_QUARTER as u64 * 4 * numerator as u64) / denominator.max(1) as u64
}

fn microseconds_per_quarter(tune: &Tune) -> u64 {
    let Some(tempo) = &tune.header.tempo else {
        return 500_000;
    };
    let (numerator, denominator) = tempo.beat_unit;
    let divisor = (tempo.bpm as u64)
        .checked_mul(numerator as u64)
        .and_then(|value| value.checked_mul(4));
    let Some(divisor) = divisor.filter(|divisor| *divisor != 0) else {
        return 500_000;
    };
    let micros = (60_000_000u64 * denominator as u64) / divisor;
    micros.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> JdXiSession {
        JdXiSession::new(&[("bass", 1), ("lead", 2), ("pads", 3), ("drums", 10)], 80)
            .expect("explicit four-voice session")
    }

    const ONE_NOTE: &str = "X:1\nT:one\nV:bass\nM:4/4\nL:1/4\nQ:1/4=120\nK:C\nC4 |\n";

    #[test]
    fn one_note_plans_to_its_explicit_channel_at_bounded_velocity() {
        let plan = plan(ONE_NOTE, &session()).expect("one note plans");
        assert_eq!(
            plan.notes,
            vec![PlannedNote {
                voice: "bass".to_string(),
                channel: 1,
                pitch: 60,
                velocity: 80,
                start_tick: 0,
                duration_ticks: 4 * TICKS_PER_QUARTER as u32,
            }]
        );
        assert_eq!(plan.notes[0].end_tick(), 1920);
        assert_eq!(plan.notes[0].wire_channel(), 0);
    }

    #[test]
    fn session_accepts_any_nonempty_subset_of_jdxi_channels() {
        let subset = JdXiSession::new(&[("bass", 3)], 96).expect("one-channel subset");
        assert_eq!(subset.routes().len(), 1);
        assert_eq!(subset.velocity(), 96);
        let plan = plan(ONE_NOTE, &subset).expect("subset maps the voice");
        assert_eq!(plan.notes[0].channel, 3);
        assert_eq!(plan.notes[0].wire_channel(), 2);
        assert_eq!(plan.notes[0].velocity, 96);
    }

    const MULTI: &str = "X:1\nT:tutti\nM:4/4\nL:1/4\nQ:1/4=120\nK:C\n\
V:bass\nC,4 |\n\
V:pads\n[EGB]4 |\n\
V:drums\n[C,,^F,,]2 z2 |\n\
V:lead\ng4 |\n";

    #[test]
    fn multivoice_plan_routes_each_voice_to_its_configured_channel() {
        let plan = plan(MULTI, &session()).expect("multi-voice plan");
        assert_eq!(plan.len(), 7);
        assert!(plan.notes.iter().all(|note| note.velocity == 80));
        assert!(plan.notes.iter().all(|note| matches!(note.channel, 1 | 2 | 3 | 10)));
        assert!(
            plan.notes.iter().all(|note| note.channel != 0),
            "no implicit channel zero fallback"
        );

        let bass: Vec<_> = plan.notes.iter().filter(|note| note.voice == "bass").collect();
        assert_eq!(bass.len(), 1);
        assert_eq!((bass[0].channel, bass[0].pitch, bass[0].duration_ticks), (1, 48, 1920));

        let lead: Vec<_> = plan.notes.iter().filter(|note| note.voice == "lead").collect();
        assert_eq!(lead.len(), 1);
        assert_eq!((lead[0].channel, lead[0].pitch, lead[0].duration_ticks), (2, 79, 1920));

        let pads: Vec<_> = plan.notes.iter().filter(|note| note.voice == "pads").collect();
        let mut pad_pitches: Vec<u8> = pads.iter().map(|note| note.pitch).collect();
        pad_pitches.sort_unstable();
        assert_eq!(pad_pitches, vec![64, 67, 71]);
        assert!(pads.iter().all(|note| note.channel == 3 && note.duration_ticks == 1920));

        let drums: Vec<_> = plan.notes.iter().filter(|note| note.voice == "drums").collect();
        let mut drum_pitches: Vec<u8> = drums.iter().map(|note| note.pitch).collect();
        drum_pitches.sort_unstable();
        assert_eq!(drum_pitches, vec![36, 42]);
        assert!(drums.iter().all(|note| note.channel == 10 && note.duration_ticks == 960));
    }

    #[test]
    fn matching_single_voice_channel_directive_is_accepted_but_never_authoritative() {
        let abc = "X:1\nT:drums\n%%MIDI channel 10\nM:4/4\nL:1/4\nK:C\nV:drums\nC,, D,, |\n";
        let plan = plan(abc, &session()).expect("matching channel directive");
        assert_eq!(plan.len(), 2);
        assert!(plan.notes.iter().all(|note| note.channel == 10));
    }

    #[test]
    fn percussion_clef_does_not_override_the_explicit_mapping() {
        let abc = "X:1\nT:perc\nM:4/4\nL:1/4\nK:perc\nV:drums\nC,, D,, |\n";
        let plan = plan(abc, &session()).expect("percussion clef mapped by session");
        assert!(plan.notes.iter().all(|note| note.channel == 10));
    }

    #[test]
    fn conflicting_channel_directive_is_rejected() {
        let abc = "X:1\nT:bad\n%%MIDI channel 2\nM:4/4\nL:1/4\nK:C\nV:bass\nC|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::ConflictingChannelDirective {
                voice: "bass".to_string(),
                mapped: 1,
                declared: 2,
            })
        );
    }

    #[test]
    fn multi_voice_channel_directive_is_rejected_as_broadcast() {
        let abc = "X:1\nT:bad\n%%MIDI channel 10\nM:4/4\nL:1/4\nK:C\n\
V:bass\nC|\nV:pads\nE|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::BroadcastChannelDirective)
        );
    }

    #[test]
    fn program_directive_is_rejected_as_unsupported_non_note_output() {
        let abc = "X:1\nT:pads\nV:pads\n%%MIDI program 49\nM:4/4\nL:1/4\nK:Em\nE4|\n";
        assert!(matches!(
            plan(abc, &session()),
            Err(PerformanceError::UnsupportedDirective(line)) if line.contains("program")
        ));
    }

    #[test]
    fn unknown_midi_directive_is_rejected() {
        let abc = "X:1\nT:t\nV:bass\n%%MIDI gchord foo\nM:4/4\nL:1/4\nK:C\nC4|\n";
        assert!(matches!(
            plan(abc, &session()),
            Err(PerformanceError::UnsupportedDirective(line)) if line.contains("gchord")
        ));
    }

    #[test]
    fn missing_voice_identity_is_rejected() {
        let abc = "X:1\nT:t\nM:4/4\nL:1/4\nK:C\nC4|\n";
        assert_eq!(plan(abc, &session()), Err(PerformanceError::MissingVoiceId));
    }

    #[test]
    fn unmapped_voice_is_rejected_without_fallback() {
        let abc = "X:1\nT:t\nV:ghost\nM:4/4\nL:1/4\nK:C\nC4|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::UnmappedVoice("ghost".to_string()))
        );
    }

    #[test]
    fn duplicate_voice_id_is_rejected_as_ambiguous() {
        let abc = "X:1\nT:t\nV:bass\nV:bass\nM:4/4\nL:1/4\nK:C\nC4|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::AmbiguousVoice("bass".to_string()))
        );
    }

    #[test]
    fn declared_but_empty_mapped_voice_is_rejected_as_missing() {
        let abc = "X:1\nT:t\nV:bass\nV:pads\nM:4/4\nL:1/4\nK:C\nV:bass\nC4|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::MissingVoice("pads".to_string()))
        );
    }

    #[test]
    fn session_mapping_rejects_bad_velocity_channels_and_duplicate_routes() {
        assert_eq!(
            JdXiSession::new(&[("bass", 1)], 0),
            Err(PerformanceError::VelocityOutOfRange(0))
        );
        assert_eq!(
            JdXiSession::new(&[("bass", 1)], 97),
            Err(PerformanceError::VelocityOutOfRange(97))
        );
        assert_eq!(JdXiSession::new(&[], 80), Err(PerformanceError::EmptySession));
        assert_eq!(
            JdXiSession::new(&[("bass", 5)], 80),
            Err(PerformanceError::UnsupportedChannel(5))
        );
        assert_eq!(
            JdXiSession::new(&[("bass", 1), ("pads", 1)], 80),
            Err(PerformanceError::DuplicateChannel(1))
        );
        assert_eq!(
            JdXiSession::new(&[("bass", 1), ("bass", 2)], 80),
            Err(PerformanceError::DuplicateVoice("bass".to_string()))
        );
        assert_eq!(
            JdXiSession::new(&[("bass ", 1)], 80),
            Err(PerformanceError::InvalidVoiceName("bass ".to_string()))
        );
    }

    #[test]
    fn unbounded_tick_duration_is_rejected_before_expansion() {
        let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/1\nK:C\nC9|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::NoteTooLong {
                ticks: 9 * 4 * TICKS_PER_QUARTER as u64,
                max: MAX_NOTE_TICKS,
            })
        );
    }

    #[test]
    fn phrase_span_over_ceiling_is_rejected() {
        let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nK:C\nZ9|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::PhraseTooLong {
                ticks: 9 * 4 * TICKS_PER_QUARTER as u64,
                max: MAX_PHRASE_TICKS,
            })
        );
    }

    #[test]
    fn repeat_expansion_is_bounded_and_rejected_before_midi_rendering() {
        let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nQ:1/4=1000\nK:C\n|: C16 | C16 :|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::PhraseTooLong {
                ticks: 3 * 16 * TICKS_PER_QUARTER as u64,
                max: MAX_PHRASE_TICKS,
            })
        );
    }

    #[test]
    fn wall_duration_over_two_seconds_is_rejected_additional_to_tick_ceiling() {
        let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nQ:1/4=120\nK:C\nC5|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::NoteTooLongWall {
                voice: "bass".to_string(),
                duration_us: 2_500_000,
            })
        );

        let faster = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nQ:1/4=240\nK:C\nC5|\n";
        let plan = plan(faster, &session()).expect("five beats at 240 BPM is 1.25 s");
        assert_eq!(plan.notes[0].duration_ticks, 5 * TICKS_PER_QUARTER as u32);
    }

    #[test]
    fn tied_note_wall_duration_is_bounded_after_combining() {
        let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nQ:1/4=120\nK:C\nC4-C4|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::NoteTooLongWall {
                voice: "bass".to_string(),
                duration_us: 4_000_000,
            })
        );
    }

    #[test]
    fn zero_duration_note_is_rejected() {
        let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nK:C\nC/1000|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::ZeroDurationNote { voice: "bass".to_string() })
        );
    }

    #[test]
    fn too_many_notes_in_one_chord_is_rejected() {
        let chord = format!("[{}]", "C".repeat(MAX_NOTES + 1));
        let abc = format!("X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nK:C\n{chord}|\n");
        assert_eq!(
            plan(&abc, &session()),
            Err(PerformanceError::TooManyNotes {
                count: MAX_NOTES + 1,
                max: MAX_NOTES,
            })
        );
    }

    #[test]
    fn voice_overlay_is_rejected_as_unsupported() {
        let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nK:C\nCDEF&GABc|\n";
        assert_eq!(
            plan(abc, &session()),
            Err(PerformanceError::UnsupportedElement("voice overlay '&'"))
        );
    }

    #[test]
    fn parse_error_and_multiple_tunes_are_rejected() {
        let broken = "X:1\nT:t\nM:4/4\nL:1/4\nC4|\n";
        assert!(matches!(plan(broken, &session()), Err(PerformanceError::Parse(_))));

        let two = "X:1\nT:a\nV:bass\nM:4/4\nL:1/4\nK:C\nC4|\n\
X:2\nT:b\nV:bass\nM:4/4\nL:1/4\nK:C\nD4|\n";
        assert_eq!(plan(two, &session()), Err(PerformanceError::MultipleTunes(2)));
    }

    #[test]
    fn oversized_abc_input_is_rejected_before_parsing() {
        let oversized = format!("X:1\nT:t\n{}{}", "%".repeat(MAX_ABC_BYTES), "C4|\n");
        assert_eq!(
            plan(&oversized, &session()),
            Err(PerformanceError::AbcTooLarge {
                bytes: oversized.len(),
                max: MAX_ABC_BYTES,
            })
        );
    }

    #[test]
    fn a_single_note_carries_its_hold_at_the_header_tempo() {
        for (tempo, hold_ms) in [("1/4=120", 500), ("1/4=600", 100), ("1/8=120", 1000)] {
            let abc = format!("X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nQ:{tempo}\nK:C\nC|\n");
            let single = plan_single_note(&abc, &session()).expect("one note");
            assert_eq!(single.hold, Duration::from_millis(hold_ms), "{tempo}");
            assert_eq!((single.note.channel, single.note.pitch, single.note.start_tick), (1, 60, 0));
        }
    }

    #[test]
    fn a_single_note_plan_refuses_anything_else() {
        let tune = |body: &str| format!("X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nQ:1/4=600\nK:C\n{body}|\n");
        let of = |body: &str| plan_single_note(&tune(body), &session());
        assert_eq!(of("CD"), Err(PerformanceError::NotOneNote(2)));
        assert_eq!(of("[CE]"), Err(PerformanceError::NotOneNote(2)));
        assert_eq!(of("z"), Err(PerformanceError::NotOneNote(0)));
        assert_eq!(of("zC"), Err(PerformanceError::LeadingRest { ticks: 480 }));
        assert_eq!(of("[Q:1/4=30]C"), Err(PerformanceError::UnsupportedElement("inline field")));
        assert!(of("C").is_ok());
        let field = Element::InlineField(crate::ast::InfoField { field_type: 'Q', value: "1/4=30".into() });
        assert!(has_inline_field(&[Element::SlurGroup { elements: vec![field] }]), "nested in a slur");
    }
}
