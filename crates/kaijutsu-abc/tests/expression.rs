//! Playback of the marks the page shows: dynamics, accents and staccato.

use kaijutsu_abc::performance::{plan, JdXiSession};
use kaijutsu_abc::{midi, parse_with_mode, to_midi, Decoration, Element, MidiParams, ParseMode, Tune};

fn tune(body: &str) -> Tune {
    let abc = format!("X:1\nT:t\nM:4/4\nL:1/4\nK:C\n{body}\n");
    let parsed = parse_with_mode(&abc, ParseMode::Strict);
    assert_eq!(parsed.feedback.len(), 0, "{abc}: {:?}", parsed.feedback);
    parsed.value.into_iter().next().unwrap()
}

/// (on tick, off tick, pitch, velocity) of every sounded note, by onset.
fn sounded_with(tune: &Tune, params: &MidiParams) -> Vec<(u32, u32, u8, u8)> {
    let mut notes: Vec<(u32, u32, u8, u8)> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    for e in midi::events(tune, params) {
        match e.data[0] & 0xF0 {
            0x90 => {
                open.push(notes.len());
                notes.push((e.tick, u32::MAX, e.data[1], e.data[2]));
            }
            0x80 => {
                let at = open.iter().position(|&i| notes[i].2 == e.data[1]).expect("off without on");
                notes[open.remove(at)].1 = e.tick;
            }
            _ => {}
        }
    }
    assert!(open.is_empty(), "notes left sounding: {notes:?}");
    notes
}

fn sounded(body: &str) -> Vec<(u32, u32, u8, u8)> {
    sounded_with(&tune(body), &MidiParams::default())
}

fn velocities(body: &str) -> Vec<u8> {
    sounded(body).iter().map(|n| n.3).collect()
}

fn spans(body: &str) -> Vec<(u32, u32)> {
    sounded(body).iter().map(|n| (n.0, n.1)).collect()
}

/// A tune with no dynamic, accent or staccato keeps these exact bytes.
#[test]
fn a_tune_without_marks_keeps_its_bytes() {
    let midi = to_midi(&tune("{d}C [CE]- | [CE] z (3DEF |"), &MidiParams::default());
    let expected: &[u8] = &[
        77, 84, 104, 100, 0, 0, 0, 6, 0, 0, 0, 1, 1, 224, // header
        77, 84, 114, 107, 0, 0, 0, 73, // track
        0, 255, 81, 3, 7, 161, 32, // Q: 1/4=120
        0, 144, 74, 80, 60, 128, 74, 0, // {d}
        0, 144, 60, 80, 131, 36, 128, 60, 0, // C
        0, 144, 60, 80, 0, 144, 64, 80, 135, 64, 128, 60, 0, 0, 128, 64, 0, // [CE]- | [CE]
        131, 96, 144, 62, 80, 130, 64, 128, 62, 0, // z (3D
        0, 144, 64, 80, 130, 64, 128, 64, 0, // E
        0, 144, 65, 80, 130, 64, 128, 65, 0, // F
        0, 255, 47, 0,
    ];
    assert_eq!(midi, expected);
}

#[test]
fn every_dynamic_sets_its_own_level() {
    assert_eq!(
        velocities("!ppp!C !pp!C !p!C !mp!C | !mf!C !f!C !ff!C !fff!C |"),
        vec![16, 32, 48, 64, 80, 96, 112, 127]
    );
}

#[test]
fn a_dynamic_holds_until_the_next_across_rests_and_bars() {
    assert_eq!(velocities("C !p! z D | E [CE] !f! | {d}G A |"), vec![80, 48, 48, 48, 48, 96, 96, 96]);
}

#[test]
fn a_dynamic_reaches_into_tuplets_and_slurs() {
    assert_eq!(velocities("!p!(3CDE (FG) |"), vec![48; 5]);
}

#[test]
fn a_dynamic_stays_in_its_voice() {
    let tune = tune("V:1\n!ff!C D |\nV:2\nE F |");
    let mut got: Vec<(u8, u8)> = sounded_with(&tune, &MidiParams::default()).iter().map(|n| (n.2, n.3)).collect();
    got.sort();
    assert_eq!(got, vec![(60, 112), (62, 112), (64, 80), (65, 80)]);
    // The format 1 file is written by the same walker, one track per voice.
    let midi = to_midi(&tune, &MidiParams::default());
    let has = |msg: [u8; 3]| midi.windows(3).any(|w| w == msg);
    assert!(has([0x90, 60, 112]) && has([0x91, 64, 80]), "{midi:02x?}");
}

#[test]
fn the_callers_velocity_is_the_level_of_an_unmarked_passage() {
    let params = MidiParams { velocity: 50, ..MidiParams::default() };
    let got: Vec<u8> = sounded_with(&tune("C !f!D"), &params).iter().map(|n| n.3).collect();
    assert_eq!(got, vec![50, 96]);
}

#[test]
fn an_accent_raises_one_note_or_chord() {
    assert_eq!(velocities("!accent!C D !>![CE] F LG A"), vec![96, 80, 96, 96, 80, 96, 80]);
    assert_eq!(velocities("!p!!accent!C D"), vec![64, 48]);
    // The top of the MIDI range.
    assert_eq!(velocities("!fff!!accent!C"), vec![127]);
}

#[test]
fn an_accent_waits_for_a_note_past_rests_and_graces() {
    assert_eq!(velocities("!accent! z | {d}C D"), vec![80, 96, 80]);
}

/// A chord with no notes sounds nothing, so the marks wait for the next one, as
/// they do on the page.
#[test]
fn marks_wait_past_an_empty_chord() {
    let got = sounded("!accent!.[]C D");
    assert_eq!(got.iter().map(|n| (n.1 - n.0, n.3)).collect::<Vec<_>>(), vec![(240, 96), (480, 80)]);
}

/// Hand-built trees may carry marks on the note; the page reads both places.
#[test]
fn marks_on_a_note_itself_play_like_marks_before_it() {
    let mut tune = tune("[CE] D");
    for element in &mut tune.voices[0].elements {
        match element {
            Element::Chord(chord) => chord.notes[0].decorations.push(Decoration::Accent),
            Element::Note(note) => note.decorations.push(Decoration::Staccato),
            _ => {}
        }
    }
    let got = sounded_with(&tune, &MidiParams::default());
    assert_eq!(got.iter().map(|n| n.3).collect::<Vec<_>>(), vec![96, 96, 80]);
    assert_eq!((got[2].0, got[2].1), (480, 720));
}

#[test]
fn staccato_halves_the_sound_and_leaves_the_next_onset() {
    assert_eq!(spans(".C D .[CE] F"), vec![(0, 240), (480, 960), (960, 1200), (960, 1200), (1440, 1920)]);
    // Last in the voice, and before a rest.
    assert_eq!(spans("!staccato!C z .D"), vec![(0, 240), (960, 1200)]);
}

#[test]
fn staccato_halves_what_a_tuplet_or_grace_note_leaves() {
    assert_eq!(spans("(3.CDE F"), vec![(0, 160), (320, 640), (640, 960), (960, 1440)]);
    assert_eq!(spans(".{d}C D"), vec![(0, 60), (60, 270), (480, 960)]);
}

#[test]
fn staccato_on_the_last_note_of_a_tie_shortens_its_end() {
    assert_eq!(spans("C- .C D"), vec![(0, 720), (960, 1440)]);
    assert_eq!(spans("[C-E] .[CE] D"), vec![(0, 720), (0, 480), (480, 720), (960, 1440)]);
}

/// A note tied onward is held, so the dot on it has nothing to shorten.
#[test]
fn staccato_on_a_note_tied_onward_is_not_played() {
    assert_eq!(spans(".C- C D"), vec![(0, 960), (960, 1440)]);
    // The untied note of the chord is still short.
    assert_eq!(spans(".[C-E] C"), vec![(0, 960), (0, 240)]);
}

#[test]
fn a_one_tick_staccato_note_still_sounds() {
    let got = spans(".C/480 D");
    assert_eq!(got[0], (0, 1));
}

/// A JD-Xi session names the one velocity it consents to; marks do not move it.
#[test]
fn a_note_plan_keeps_the_session_velocity() {
    let session = JdXiSession::new(&[("bass", 3)], 90).unwrap();
    let abc = "X:1\nT:t\nV:bass\nM:4/4\nL:1/4\nK:C\n!fff!C !accent!D !ppp!.E F|\n";
    let planned = plan(abc, &session).unwrap();
    assert!(planned.notes.iter().all(|n| n.velocity == 90), "{planned:?}");
    assert_eq!(planned.notes[2].duration_ticks, 240);
}
