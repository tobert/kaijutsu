//! Variant endings are expanded one section at a time, so the other repeats
//! in the voice still play (ABC v2.1 §4.8-4.10).

use kaijutsu_abc::{midi, MidiParams};

use crate::score::tune;

/// The pitches struck, as note letters in order.
fn played(body: &str) -> String {
    midi::events(&tune(&format!("X:1\nM:4/4\nL:1/4\nK:C\n{body}\n")), &MidiParams::default())
        .iter()
        .filter(|e| e.data[0] & 0xF0 == 0x90 && e.data[2] > 0)
        .map(|e| match e.data[1] % 12 {
            0 => 'C', 2 => 'D', 4 => 'E', 5 => 'F', 7 => 'G', 9 => 'A', 11 => 'B', _ => '?',
        })
        .collect()
}

#[test]
fn a_plain_repeat_before_an_ended_one_still_repeats() {
    for body in ["|:A:| |:B|1 C:|2 D|]", "|:A:|B|1 C:|2 D|]"] {
        assert_eq!(played(body), "AABCBD", "{body}");
    }
}

#[test]
fn a_plain_repeat_after_an_ended_one_still_repeats() {
    for body in ["|:A|1 B:|2 C|] |:D:|", "|:A|1 B:|2 C|:D:|", "|:A|1 B:|2 C|]D:|", "|:A|1 B:|2 C::D:|"] {
        assert_eq!(played(body), "ABACDD", "{body}");
    }
}

#[test]
fn two_ended_sections_each_take_their_own_endings() {
    for body in ["|:A|1 B:|2 C|| |:D|1 E:|2 F|]", "|:A|1 B:|2 C|:D|1 E:|2 F|]", "|:A|1 B:|2 C|]D|1 E:|2 F|]"] {
        assert_eq!(played(body), "ABACDEDF", "{body}");
    }
}
