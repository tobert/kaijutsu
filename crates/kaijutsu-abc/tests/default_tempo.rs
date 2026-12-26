//! A tune that names no tempo can be given one before it is played.

use std::time::Duration;

use kaijutsu_abc::{midi, parse, with_default_tempo, MidiParams};

/// Microseconds per quarter note the MIDI of `abc` plays at.
fn played(abc: &str) -> u32 {
    let tune = parse(abc).value.remove(0);
    let events = midi::events(&tune, &MidiParams::default());
    let tempo = events.iter().find(|e| e.data.starts_with(&[0xFF, 0x51])).unwrap();
    u32::from_be_bytes([0, tempo.data[3], tempo.data[4], tempo.data[5]])
}

#[test]
fn a_tune_without_a_tempo_takes_the_one_given() {
    let at = |abc: &str, us: u64| played(&with_default_tempo(abc, Duration::from_micros(us)));
    for abc in ["X:1\nL:1/4\nK:C\nCD|\n", "X:1\nQ:\"Freely\"\nK:C\nCD|\n", "K:C\nCD|\n", "X:1\nT:t\n  K:G\nCD|"] {
        assert_eq!(at(abc, 666_666), 666_666, "{abc:?}");
    }
    // Not a whole number of quarters per minute.
    for us in [461_538, 500_250, 344_827] {
        assert!(at("X:1\nK:C\nCD|\n", us).abs_diff(us as u32) <= 50, "{us}");
    }
}

#[test]
fn a_tune_with_a_tempo_keeps_it() {
    for abc in ["X:1\nQ:1/4=150\nK:C\nCD|\n", "X:1\nQ:150\nK:C\nCD|\n", "X:1\nQ:\"Fast\" 1/4=150\nK:C\nCD|\n"] {
        assert_eq!(with_default_tempo(abc, Duration::from_secs(1)), abc);
    }
}
