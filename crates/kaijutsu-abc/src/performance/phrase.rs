//! One rehearsal phrase: four bars of 4/4 at 78 BPM for one voice, one note
//! at a time.
//!
//! [`super::plan`] bounds a tune but reports only its notes, so a phrase that
//! stops short or ends in the wrong amount of rest looks the same to it. This
//! planner also requires the exact length, tempo and meter, and keeps every
//! note inside its own bar so a stop at a bar line leaves nothing sounding.

use std::fmt;

use super::{
    JdXiSession, PerformanceError, TICKS_PER_QUARTER, has_inline_field, parse_one_tune, plan_tune, preflight_expanded,
};
use crate::ast::{Accidental, Header, Key, Meter, Mode, NoteName, Tempo};

/// Quarter notes per minute.
pub const PHRASE_BPM: u16 = 78;
pub const BEATS_PER_BAR: u32 = 4;
pub const BARS_PER_PHRASE: u32 = 4;
pub const BAR_TICKS: u32 = BEATS_PER_BAR * TICKS_PER_QUARTER as u32;
pub const PHRASE_TICKS: u32 = BARS_PER_PHRASE * BAR_TICKS;

/// The harmony a phrase is written in: its `K:` tonic and mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyName {
    pub root: NoteName,
    pub accidental: Option<Accidental>,
    pub mode: Mode,
}

impl From<&Key> for KeyName {
    fn from(key: &Key) -> Self {
        Self { root: key.root, accidental: key.accidental, mode: key.mode }
    }
}

/// One note, in ticks from the start of the phrase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhraseNote {
    pub start_tick: u32,
    pub duration_ticks: u32,
    pub pitch: u8,
    pub velocity: u8,
}

/// A validated phrase. No notes is a valid phrase: four bars of rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phrase {
    pub key: KeyName,
    /// In time order, never overlapping.
    pub notes: Vec<PhraseNote>,
}

impl Phrase {
    /// Whether the phrase may play under `harmony`. Silence fits any.
    pub fn fits(&self, harmony: KeyName) -> bool {
        self.notes.is_empty() || self.key == harmony
    }
}

/// Why a tune is not a rehearsal phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhraseError {
    Plan(PerformanceError),
    /// `Q:` is missing, only words, or not 78 quarter notes a minute.
    Tempo,
    /// `M:` is missing or not 4/4.
    Meter,
    /// The voice, rests included, does not last exactly [`PHRASE_TICKS`].
    Length { ticks: u32 },
    /// A second note starts while one is sounding.
    Overlap { tick: u32 },
    /// A note sounds past the end of the bar it starts in.
    CrossesBar { tick: u32 },
    /// `K:` alters single notes, or something shifts the pitches out of the
    /// key it names.
    Key,
    Voices(usize),
}

impl fmt::Display for PhraseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan(error) => error.fmt(f),
            Self::Tempo => write!(f, "a phrase needs Q:1/4={PHRASE_BPM}"),
            Self::Meter => write!(f, "a phrase needs M:4/4"),
            Self::Length { ticks } => {
                write!(f, "a phrase lasts {PHRASE_TICKS} ticks with its rests; this one lasts {ticks}")
            }
            Self::Overlap { tick } => write!(f, "a note starts at tick {tick} while another is sounding"),
            Self::CrossesBar { tick } => write!(f, "the note at tick {tick} sounds past its bar line"),
            Self::Key => write!(f, "a phrase needs a plain K: tonic and mode, sounding as written"),
            Self::Voices(count) => write!(f, "a phrase has one voice, not {count}"),
        }
    }
}

impl std::error::Error for PhraseError {}

/// [`super::plan`] for one exact rehearsal phrase.
pub fn plan_phrase(abc: &str, session: &JdXiSession) -> Result<Phrase, PhraseError> {
    let tune = parse_one_tune(abc).map_err(PhraseError::Plan)?;
    // An inline field could change the tempo, meter or key after the header.
    if tune.voices.iter().any(|voice| has_inline_field(&voice.elements)) {
        return Err(PhraseError::Plan(PerformanceError::UnsupportedElement("inline field")));
    }
    if !tune.header.tempo.as_ref().is_some_and(is_phrase_tempo) {
        return Err(PhraseError::Tempo);
    }
    if !matches!(tune.header.meter, Some(Meter::Common | Meter::Simple { numerator: 4, denominator: 4 })) {
        return Err(PhraseError::Meter);
    }
    if !sounds_in_its_key(&tune.header) {
        return Err(PhraseError::Key);
    }
    let planned = plan_tune(&tune, session).map_err(PhraseError::Plan)?;
    let [voice] = tune.voices.as_slice() else {
        return Err(PhraseError::Voices(tune.voices.len()));
    };
    let ticks = preflight_expanded(&tune, voice, voice.id.as_deref().unwrap_or_default()).map_err(PhraseError::Plan)?;
    if ticks != PHRASE_TICKS {
        return Err(PhraseError::Length { ticks });
    }
    let mut end = 0;
    for note in &planned.notes {
        let tick = note.start_tick;
        if tick < end {
            return Err(PhraseError::Overlap { tick });
        }
        end = note.end_tick();
        if end > (tick / BAR_TICKS + 1) * BAR_TICKS {
            return Err(PhraseError::CrossesBar { tick });
        }
    }
    let notes = planned.notes.iter().map(|note| PhraseNote {
        start_tick: note.start_tick,
        duration_ticks: note.duration_ticks,
        pitch: note.pitch,
        velocity: note.velocity,
    }).collect();
    Ok(Phrase { key: KeyName::from(&tune.header.key), notes })
}

fn is_phrase_tempo(tempo: &Tempo) -> bool {
    let (numerator, denominator) = tempo.beat_unit;
    !tempo.assumed
        && denominator != 0
        && tempo.bpm as u32 * numerator as u32 * 4 == PHRASE_BPM as u32 * denominator as u32
}

/// Whole octaves keep the key; any other shift, or an altered note, does not.
fn sounds_in_its_key(header: &Header) -> bool {
    let voices = header.voice_defs.iter().filter_map(|voice| voice.transpose);
    header.key.explicit_accidentals.is_empty()
        && voices.chain(header.midi_transpose).chain([header.key.transpose]).all(|semitones| semitones % 12 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIXED: &str = "A,,E,zA,,|z4|E,2A,,2|A,,/2A,,/2z3|";

    fn session() -> JdXiSession {
        JdXiSession::new(&[("bass", 3)], 80).unwrap()
    }

    fn tune(tempo: &str, meter: &str, key: &str, body: &str) -> String {
        format!("X:1\nT:phrase\nV:bass\nM:{meter}\nL:1/4\n{tempo}K:{key}\n{body}\n")
    }

    fn phrase(body: &str) -> Result<Phrase, PhraseError> {
        plan_phrase(&tune("Q:1/4=78\n", "4/4", "Am", body), &session())
    }

    fn note(start_tick: u32, duration_ticks: u32, pitch: u8) -> PhraseNote {
        PhraseNote { start_tick, duration_ticks, pitch, velocity: 80 }
    }

    const A_MINOR: KeyName = KeyName { root: NoteName::A, accidental: None, mode: Mode::Minor };

    /// Control: the fixture itself, read by the planner that already exists.
    #[test]
    fn the_fixture_is_the_notes_these_tests_expect() {
        let plan = super::super::plan(&tune("Q:1/4=78\n", "4/4", "Am", MIXED), &session()).unwrap();
        let notes: Vec<_> = plan.notes.iter().map(|n| (n.start_tick, n.duration_ticks, n.pitch, n.channel)).collect();
        assert_eq!(notes, [
            (0, 480, 45, 3), (480, 480, 52, 3), (1440, 480, 45, 3),
            (3840, 960, 52, 3), (4800, 960, 45, 3),
            (5760, 240, 45, 3), (6000, 240, 45, 3),
        ]);
    }

    #[test]
    fn four_bars_plan_to_their_key_and_notes() {
        let planned = phrase(MIXED).unwrap();
        assert_eq!(planned.key, A_MINOR);
        assert_eq!(planned.notes, [
            note(0, 480, 45), note(480, 480, 52), note(1440, 480, 45),
            note(3840, 960, 52), note(4800, 960, 45),
            note(5760, 240, 45), note(6000, 240, 45),
        ]);
    }

    #[test]
    fn four_bars_of_rest_are_a_phrase() {
        assert!(phrase("z4|z4|z4|z4|").unwrap().notes.is_empty());
    }

    #[test]
    fn a_phrase_lasts_exactly_four_bars() {
        for (body, ticks) in [
            ("A,,z3|z4|z4|", 5760),
            ("A,,z3|z4|z4|z3|", 7200),
            ("A,,z3|z4|z4|z4|z4|", 9600),
            ("A,,z3|z4|z4|z4|A,,z3|", 9600),
        ] {
            assert_eq!(phrase(body), Err(PhraseError::Length { ticks }), "{body}");
        }
    }

    #[test]
    fn a_phrase_states_its_tempo_and_meter() {
        let body = "A,,z3|z4|z4|z4|";
        for tempo in ["", "Q:1/4=120\n", "Q:1/8=78\n", "Q:\"Slowly\"\n"] {
            assert_eq!(plan_phrase(&tune(tempo, "4/4", "Am", body), &session()), Err(PhraseError::Tempo), "{tempo:?}");
        }
        for meter in ["3/4", "2/2", "none"] {
            assert_eq!(plan_phrase(&tune("Q:1/4=78\n", meter, "Am", body), &session()), Err(PhraseError::Meter), "{meter}");
        }
    }

    /// The key a phrase names is what the harmony check compares.
    #[test]
    fn a_phrase_sounds_in_the_key_it_names() {
        let body = "A,,z3|z4|z4|z4|";
        for key in ["Am transpose=2", "Am ^f"] {
            assert_eq!(plan_phrase(&tune("Q:1/4=78\n", "4/4", key, body), &session()), Err(PhraseError::Key), "{key}");
        }
        let shifted = tune("Q:1/4=78\n%%MIDI transpose 1\n", "4/4", "Am", body);
        assert_eq!(plan_phrase(&shifted, &session()), Err(PhraseError::Key));
        let octave = tune("Q:1/4=78\n%%MIDI transpose -12\n", "4/4", "Am", body);
        assert_eq!(plan_phrase(&octave, &session()).unwrap().notes, [note(0, 480, 33)]);
    }

    #[test]
    fn a_phrase_plays_one_note_at_a_time_inside_its_bar() {
        assert_eq!(phrase("z[A,,E,]z2|z4|z4|z4|"), Err(PhraseError::Overlap { tick: 480 }));
        assert_eq!(phrase("z3A,,2z3|z4|z4|"), Err(PhraseError::CrossesBar { tick: 1440 }));
    }

    /// Three beats at 78 BPM are 2.3 s, over the 2 s note limit.
    #[test]
    fn a_phrase_keeps_the_planner_limits() {
        let too_long = |duration_us| {
            PhraseError::Plan(PerformanceError::NoteTooLongWall { voice: "bass".into(), duration_us })
        };
        assert_eq!(phrase("A,,4|z4|z4|z4|"), Err(too_long(3_076_920)));
        assert_eq!(phrase("A,,3z|z4|z4|z4|"), Err(too_long(2_307_690)));
        assert_eq!(
            phrase("A,,z3|[Q:1/4=120]z4|z4|z4|"),
            Err(PhraseError::Plan(PerformanceError::UnsupportedElement("inline field")))
        );
        let lead = tune("Q:1/4=78\n", "4/4", "Am", MIXED).replace("V:bass", "V:lead");
        assert_eq!(
            plan_phrase(&lead, &session()),
            Err(PhraseError::Plan(PerformanceError::UnmappedVoice("lead".into())))
        );
    }

    #[test]
    fn a_phrase_fits_its_own_key_and_silence_fits_any() {
        let e_minor = KeyName { root: NoteName::E, ..A_MINOR };
        let sounding = Phrase { key: A_MINOR, notes: vec![note(0, 480, 45)] };
        assert!(sounding.fits(A_MINOR));
        assert!(!sounding.fits(e_minor));
        assert!(!sounding.fits(KeyName { mode: Mode::Major, ..A_MINOR }));
        assert!(Phrase { key: A_MINOR, notes: vec![] }.fits(e_minor));
    }
}
