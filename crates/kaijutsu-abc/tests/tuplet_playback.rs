//! Inside a tuplet, ties, grace notes and nested tuplets play as they do
//! outside one, with one voice or several.

use kaijutsu_abc::{midi, to_midi, MidiParams};

use crate::score::tune;

/// (tick, on?, pitch) of every note event.
fn events(notes: &str) -> Vec<(u32, bool, u8)> {
    midi::events(&tune(&format!("X:1\nM:4/4\nL:1/4\nK:C\n{notes}|\n")), &MidiParams::default())
        .iter()
        .filter_map(|e| match e.data[0] & 0xF0 {
            0x90 if e.data[2] > 0 => Some((e.tick, true, e.data[1])),
            0x80 | 0x90 => Some((e.tick, false, e.data[1])),
            _ => None,
        })
        .collect()
}

#[test]
fn a_tie_inside_a_tuplet_sounds_once() {
    for notes in ["(3C-CD", "C-(3CDE", "(3DEC-|C"] {
        let struck = events(notes).iter().filter(|e| e.1 && e.2 == 60).count();
        assert_eq!(struck, 1, "{notes}: {:?}", events(notes));
    }
    assert_eq!(events("(3C-CD"), [(0, true, 60), (640, false, 60), (640, true, 62), (960, false, 62)]);
}

#[test]
fn a_nested_tuplet_is_played() {
    let ons: Vec<(u32, u8)> = events("(3A(3Bcd e f").iter().filter(|e| e.1).map(|e| (e.0, e.2)).collect();
    // A triplet third is 320 ticks, and a third of that triplet 213.
    assert_eq!(ons, [(0, 69), (320, 71), (533, 72), (746, 74), (959, 76), (1279, 77)]);
}

#[test]
fn a_grace_note_inside_a_tuplet_is_played() {
    let struck = events("(3C{g}DE").iter().filter(|e| e.1).map(|e| e.2).collect::<Vec<_>>();
    assert_eq!(struck, [60, 79, 62, 64]);
}

#[test]
fn several_voices_play_a_tuplet_as_one_voice_does() {
    let abc = "X:1\nM:4/4\nL:1/4\nV:1\nV:2\nK:C\nV:1\n(3C-CD|\nV:2\nE2|\n";
    let smf = to_midi(&tune(abc), &MidiParams::default());
    let attacks = smf.windows(3).filter(|w| w[0] == 0x90 && w[1] == 60 && w[2] > 0).count();
    assert_eq!(attacks, 1, "{smf:?}");
}
