//! Chords in the MIDI generator: pitches are resolved once, so every note-on
//! has its own note-off, and a tie inside a chord sustains it across the bar.

use kaijutsu_abc::{midi, parse_with_mode, MidiParams, ParseMode};

/// (tick, on?, pitch) of every note event; fails on any parser warning.
fn note_events(abc: &str) -> Vec<(u32, bool, u8)> {
    let parsed = parse_with_mode(abc, ParseMode::Strict);
    assert_eq!(parsed.feedback.len(), 0, "no warnings or errors: {abc}: {:?}", parsed.feedback);
    midi::events(&parsed.value[0], &MidiParams::default())
        .iter()
        .filter_map(|e| match e.data[0] & 0xF0 {
            0x90 if e.data[2] > 0 => Some((e.tick, true, e.data[1])),
            0x80 | 0x90 => Some((e.tick, false, e.data[1])),
            _ => None,
        })
        .collect()
}

#[test]
fn a_chord_with_an_accidental_turns_every_note_off_at_the_pitch_it_started() {
    let ev = note_events("X:1\nM:4/4\nL:1/4\nK:C\n[C^C]4 |\n");
    let mut ons: Vec<u8> = ev.iter().filter(|e| e.1).map(|e| e.2).collect();
    let mut offs: Vec<u8> = ev.iter().filter(|e| !e.1).map(|e| e.2).collect();
    ons.sort_unstable();
    offs.sort_unstable();
    assert_eq!(ons, vec![60, 61]);
    assert_eq!(offs, ons, "one off per note, none hanging: {ev:?}");
}

#[test]
fn a_tied_chord_sustains_across_the_bar_line_without_a_new_attack() {
    let ev = note_events("X:1\nM:4/4\nL:1/4\nK:C\n[C-E-]4 | [CE]4 |\n");
    let ons: Vec<_> = ev.iter().filter(|e| e.1).collect();
    assert_eq!(ons.len(), 2, "attacked once: {ev:?}");
    let beat = 480;
    let offs: Vec<_> = ev.iter().filter(|e| !e.1).map(|e| (e.0, e.2)).collect();
    assert_eq!(offs.len(), 2, "{ev:?}");
    assert!(offs.iter().all(|o| o.0 == 8 * beat), "both release after the second bar: {ev:?}");
}

/// The notes still on when the tune ends, and the attack count per pitch.
fn attacks_and_hanging(abc: &str) -> (Vec<u8>, Vec<u8>) {
    let ev = note_events(abc);
    let mut attacks: Vec<u8> = ev.iter().filter(|e| e.1).map(|e| e.2).collect();
    attacks.sort_unstable();
    let mut on = std::collections::BTreeMap::new();
    for e in &ev {
        *on.entry(e.2).or_insert(0i32) += if e.1 { 1 } else { -1 };
    }
    (attacks, on.into_iter().filter(|&(_, n)| n != 0).map(|(p, _)| p).collect())
}

#[test]
fn a_chord_tie_carries_its_accidental_across_the_bar_line() {
    let (attacks, hanging) = attacks_and_hanging("X:1\nM:4/4\nL:1/4\nK:C\n[^F-A-]4 | [FA]4 |\n");
    assert_eq!(attacks, vec![66, 69], "F# is held through bar two, not struck again as F");
    assert!(hanging.is_empty(), "nothing hangs: {hanging:?}");

    let (attacks, hanging) = attacks_and_hanging("X:1\nM:4/4\nL:1/4\nK:C\n[^C-E]2 | C2 |\n");
    assert_eq!(attacks, vec![61, 64]);
    assert!(hanging.is_empty(), "nothing hangs: {hanging:?}");
}

/// §4.11: a tie after a chord ties each of its notes.
#[test]
fn a_tied_chord_sounds_once() {
    let tune = kaijutsu_abc::parse("X:1\nM:4/4\nL:1/4\nK:C\n[CE]2-[CE]2|\n").value.remove(0);
    for tune in [&tune, &kaijutsu_abc::parse(&kaijutsu_abc::to_abc(&tune)).value[0]] {
        let params = MidiParams::default();
        let notes: Vec<_> = kaijutsu_abc::midi::events(tune, &params).iter()
            .map(|e| e.tick / u32::from(params.ticks_per_beat)).filter(|beat| *beat != 0).collect();
        assert_eq!(notes.iter().filter(|b| **b == 2).count(), 0, "nothing restarts at beat 2: {notes:?}");
        assert_eq!(notes.iter().filter(|b| **b == 4).count(), 2, "both end at beat 4: {notes:?}");
    }
}
