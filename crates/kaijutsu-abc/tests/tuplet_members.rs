//! A tuplet's count covers notes, rests, chords and nested tuplets. Marks
//! written between them belong to the tuplet without using up a place.

use kaijutsu_abc::{midi, MidiParams};

use crate::score::{body, tune, Score};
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

/// How far the tuplet number sits from midway between the first and third
/// main notes. A tuplet that ends early pulls its number toward the first.
fn number_offset(score: &Score) -> f64 {
    let number = score.text().into_iter().find(|t| t.0 == "3").expect("a tuplet number").1;
    let heads = score.heads();
    number - (heads[0].x + heads[2].x) / 2.0
}

#[test]
fn marks_inside_a_tuplet_are_drawn_and_it_still_spans_three_notes() {
    let plain = number_offset(&body("C", "(3ABc d|"));
    for (notes, glyph, count) in [("(3.A.B.c d|", 0xE4A2, 3), ("(3!f!ABc d|", 0xE522, 1)] {
        let score = body("C", notes);
        assert_eq!(score.count(glyph), count, "{notes}");
        assert!((number_offset(&score) - plain).abs() < 0.01, "{notes}: {} not {plain}", number_offset(&score));
    }
    let grace = body("C", "(3{g}ABc d|");
    // Grace heads are drawn small, so count every black notehead.
    let black = grace.0.iter().filter(|e| matches!(e, E::Glyph { codepoint: 0xE0A4, .. })).count();
    assert_eq!(black, 5);
    assert!((number_offset(&grace) - plain).abs() < 0.01, "grace: {} not {plain}", number_offset(&grace));
}
