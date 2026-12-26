//! A tuplet's count covers notes, rests, chords and nested tuplets. Marks
//! written between them belong to the tuplet without using up a place.

use kaijutsu_abc::{midi, MidiParams};

use crate::score::{body, tune};
use kaijutsu_abc::engrave::EngravingElement as E;

/// Ticks of the note-ons, in order.
fn onsets(notes: &str) -> Vec<u32> {
    midi::events(&tune(&format!("X:1\nM:4/4\nL:1/4\nK:C\n{notes} d|\n")), &MidiParams::default())
        .iter()
        .filter(|e| e.data[0] & 0xF0 == 0x90 && e.data[2] > 0)
        .map(|e| e.tick)
        .collect()
}

#[test]
fn marks_between_the_notes_do_not_use_up_places() {
    for notes in ["(3.a.b.c", "(3!f!abc", "(3\"Am\"abc", "(3a\"Am\"b!p!c"] {
        assert_eq!(onsets(notes), [0, 320, 640, 960], "{notes}");
    }
}

#[test]
fn a_grace_run_inside_a_tuplet_does_not_use_up_a_place() {
    // The grace note sounds at 0 and takes its 60 ticks from `a`.
    assert_eq!(onsets("(3{g}abc"), [0, 60, 320, 640, 960]);
}

#[test]
fn marks_inside_a_tuplet_are_still_drawn() {
    let dots = body("C", "(3.A.B.c|");
    assert_eq!((dots.words(), dots.count(0xE4A2)), (vec!["3"], 3));
    let forte = body("C", "(3!f!ABc|");
    assert_eq!((forte.words(), forte.count(0xE522)), (vec!["3"], 1));
    let grace = body("C", "(3{g}ABc|");
    // Grace heads are drawn small, so count every black notehead.
    let black = grace.0.iter().filter(|e| matches!(e, E::Glyph { codepoint: 0xE0A4, .. })).count();
    assert_eq!((grace.words(), black), (vec!["3"], 4));
}
