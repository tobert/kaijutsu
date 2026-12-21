//! MIDI a human played becomes ABC plus a feel line: windowing, quantizing,
//! voices, and a round trip through the ABC parser and MIDI generator.

use kaijutsu_abc::transcribe::{transcribe, PlayedEvent, TranscribeOptions};
use kaijutsu_abc::{midi, parse_with_mode, MidiParams, ParseMode};

fn on(beat: f64, ch: u8, pitch: u8, vel: u8) -> PlayedEvent {
    PlayedEvent { beat, data: vec![0x90 | ch, pitch, vel] }
}
fn off(beat: f64, ch: u8, pitch: u8) -> PlayedEvent {
    PlayedEvent { beat, data: vec![0x80 | ch, pitch, 0] }
}
fn note(beat: f64, len: f64, ch: u8, pitch: u8, vel: u8) -> [PlayedEvent; 2] {
    [on(beat, ch, pitch, vel), off(beat + len, ch, pitch)]
}
fn body(abc: &str) -> String {
    abc.lines().skip_while(|l| !l.starts_with("K:")).skip(1).collect::<Vec<_>>().join("\n")
}
fn bar(beats: u32) -> TranscribeOptions {
    TranscribeOptions { beats, ..Default::default() }
}

/// Every tune in `abc`, parsed strictly; any warning or error fails the test.
fn parse_strict(abc: &str) -> Vec<kaijutsu_abc::Tune> {
    let parsed = parse_with_mode(abc, ParseMode::Strict);
    assert_eq!(parsed.feedback.len(), 0, "parses with no feedback: {abc}: {:?}", parsed.feedback);
    parsed.value
}

/// (channel, pitch, on step, off step) of every note in every tune, sorted,
/// by way of the MIDI generator (so ties are merged as playback does).
fn played_from_abc(abc: &str) -> Vec<(u8, u8, u32, u32)> {
    let params = MidiParams::default();
    let tpb = u32::from(params.ticks_per_beat);
    let mut out = Vec::new();
    for tune in parse_strict(abc) {
        let mut open = std::collections::HashMap::new();
        for e in midi::events(&tune, &params) {
            let (status, pitch) = (e.data[0] & 0xF0, e.data.get(1).copied().unwrap_or(0));
            let step = e.tick * 4 / tpb;
            match status {
                0x90 if e.data[2] > 0 => {
                    open.insert((e.data[0] & 0xF, pitch), step);
                }
                0x80 | 0x90 => {
                    let on = open.remove(&(e.data[0] & 0xF, pitch)).expect("off follows on");
                    out.push((e.data[0] & 0xF, pitch, on, step));
                }
                _ => {}
            }
        }
        assert!(open.is_empty(), "no hanging notes: {abc}");
    }
    out.sort();
    out
}

#[test]
fn a_sixteenth_run_writes_bare_letters_and_the_default_header() {
    let mut ev = Vec::new();
    for (i, p) in [60u8, 62, 64, 65, 67, 69, 71, 72].iter().enumerate() {
        ev.extend(note(i as f64 * 0.25, 0.25, 0, *p, 80));
    }
    let t = transcribe(&ev, &bar(4));
    assert_eq!(t.abc, "X:1\nM:4/4\nL:1/16\nK:C\nC D E F G A B c z8 |\n");
    assert_eq!(t.notes, 8);
    assert_eq!(t.off_grid, 0);
}

#[test]
fn velocity_zero_note_on_is_a_note_off_and_realtime_bytes_are_ignored() {
    let ev = vec![
        PlayedEvent { beat: 0.0, data: vec![0xFA] },
        on(0.0, 0, 60, 90),
        PlayedEvent { beat: 0.1, data: vec![0xF8] },
        PlayedEvent { beat: 0.5, data: vec![0xFE] },
        PlayedEvent { beat: 0.5, data: vec![0xB0, 1, 99] },
        PlayedEvent { beat: 0.5, data: vec![0xE0, 0, 70] },
        on(1.0, 0, 60, 0),
        PlayedEvent { beat: 3.0, data: vec![0xFC] },
    ];
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "C4 z12 |");
}

#[test]
fn held_at_window_end_is_cut_and_notes_over_before_the_window_are_not_emitted() {
    let ev = vec![
        // Over before the window starts: not written.
        on(-3.0, 0, 48, 80),
        off(-0.5, 0, 48),
        // Never released: cut at the end of the 1-bar window.
        on(2.0, 0, 60, 80),
    ];
    let t = transcribe(&ev, &bar(4));
    assert_eq!(t.notes, 1);
    assert_eq!(body(&t.abc).trim(), "z8 C8 |");
    assert!(!t.feel.contains("held over"), "{}", t.feel);
    parse_strict(&t.abc);
}

#[test]
fn a_window_not_starting_at_zero_is_measured_from_its_start() {
    let ev = [note(8.0, 1.0, 0, 62, 80), note(12.0, 1.0, 0, 64, 80)].concat();
    let opts = TranscribeOptions { start_beat: 8.0, beats: 4, ..Default::default() };
    let t = transcribe(&ev, &opts);
    assert_eq!(body(&t.abc).trim(), "D4 z12 |", "the note at beat 12 is outside the window");
}

#[test]
fn onsets_snap_and_the_off_grid_ones_are_counted() {
    // 0.02 beat late (0.08 step): on the grid. 0.5 + 0.09 beat = 0.36 step: off.
    let ev = [note(0.02, 0.98, 0, 60, 80), note(1.09, 0.9, 0, 62, 80)].concat();
    let t = transcribe(&ev, &bar(4));
    assert_eq!(t.notes, 2);
    assert_eq!(t.off_grid, 1);
    assert_eq!(body(&t.abc).trim(), "C4 D4 z8 |");
    assert!(t.feel.contains("1 of 2 notes off-grid"), "{}", t.feel);
}

#[test]
fn simultaneous_onsets_form_a_chord_lasting_as_long_as_the_longest() {
    let ev = [note(0.0, 2.0, 0, 60, 80), note(0.01, 1.9, 0, 64, 80), note(0.0, 2.1, 0, 67, 80)].concat();
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "[CEG]8 z8 |");
}

#[test]
fn an_overlapping_later_onset_cuts_the_earlier_note() {
    let ev = [note(0.0, 4.0, 0, 60, 80), note(1.0, 1.0, 0, 64, 80)].concat();
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "C4 E4 z8 |");
}

#[test]
fn a_note_across_a_bar_line_is_tied_and_bars_wrap_four_to_a_line() {
    let ev = note(2.0, 4.0, 0, 60, 80).to_vec();
    let t = transcribe(&ev, &bar(20));
    assert_eq!(
        body(&t.abc).trim(),
        "z8 C8- | C8 z8 | z16 | z16 |\nz16 |",
    );
}

#[test]
fn black_keys_are_sharp_and_a_natural_after_a_sharp_in_a_bar_gets_its_sign() {
    let ev = [note(0.0, 1.0, 0, 61, 80), note(1.0, 1.0, 0, 60, 80), note(2.0, 1.0, 0, 70, 80), note(3.0, 1.0, 0, 71, 80)].concat();
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "^C4 =C4 ^A4 B4 |");
}

#[test]
fn registers_use_commas_and_apostrophes() {
    let ev = [note(0.0, 1.0, 0, 36, 80), note(1.0, 1.0, 0, 48, 80), note(2.0, 1.0, 0, 72, 80), note(3.0, 1.0, 0, 84, 80)].concat();
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "C,,4 C,4 c4 c'4 |");
}

#[test]
fn each_channel_is_its_own_single_voice_tune_in_channel_order() {
    let ev = [note(0.0, 1.0, 9, 36, 100), note(0.0, 4.0, 0, 60, 70), note(1.0, 1.0, 2, 40, 70)].concat();
    let t = transcribe(&ev, &bar(4));
    assert_eq!(
        t.abc,
        "X:1\nM:4/4\nL:1/16\nK:C\nC16 |\n\nX:2\n%%MIDI channel 3\nM:4/4\nL:1/16\nK:C\nz4 E,,4 z8 |\n\nX:3\n%%MIDI channel 10\nM:4/4\nL:1/16\nK:C\nC,,4 z12 |\n",
    );
    let tunes = parse_strict(&t.abc);
    assert_eq!(tunes.len(), 3);
    assert_eq!(played_from_abc(&t.abc), vec![(0, 60, 0, 16), (2, 40, 4, 8), (9, 36, 0, 4)]);
    assert!(!t.abc.contains("V:"));
}

#[test]
fn one_channel_alone_gets_no_voice_line_and_a_channel_name_unless_it_is_channel_one() {
    let drums = transcribe(&note(0.0, 1.0, 9, 36, 100), &bar(4));
    assert!(drums.abc.contains("%%MIDI channel 10\n") && !drums.abc.contains("V:"), "{}", drums.abc);
    let t = transcribe(&note(0.0, 1.0, 0, 60, 100), &bar(4));
    assert!(!t.abc.contains("%%MIDI") && !t.abc.contains("V:"), "{}", t.abc);
    assert_eq!(parse_strict(&drums.abc)[0].header.midi_channel, Some(9));
    parse_strict(&t.abc);
}

#[test]
fn an_empty_window_is_rest_bars_and_says_nothing_played() {
    let t = transcribe(&[PlayedEvent { beat: 1.0, data: vec![0xF8] }], &bar(8));
    assert_eq!(t.abc, "X:1\nM:4/4\nL:1/16\nK:C\nz16 | z16 |\n");
    assert_eq!(t.feel, "Feel: nothing played.");
    assert_eq!((t.notes, t.off_grid), (0, 0));
    parse_strict(&t.abc);
}

#[test]
fn feel_names_dynamics_accents_timing_swing_and_density() {
    // Backbeat accents, a fifth of a step behind the grid, loud on 2 and 4.
    let mut ev = Vec::new();
    for b in 0..8 {
        let vel = if b % 2 == 1 { 100 } else { 50 };
        ev.extend(note(f64::from(b) + 0.05, 0.5, 0, 60, vel));
    }
    let t = transcribe(&ev, &bar(8));
    assert!(t.feel.starts_with("Feel: mf, "), "{}", t.feel);
    assert!(t.feel.contains("accents on 2"), "{}", t.feel);
    assert!(t.feel.contains("behind the beat"), "{}", t.feel);
    assert!(t.feel.ends_with("all on the grid."), "{}", t.feel);

    // Swung eighths: off-beats a third of a beat after the half.
    let mut ev = Vec::new();
    for b in 0..4 {
        ev.extend(note(f64::from(b), 0.25, 0, 60, 80));
        ev.extend(note(f64::from(b) + 0.66, 0.25, 0, 64, 80));
    }
    let t = transcribe(&ev, &bar(4));
    assert!(t.feel.contains("swing"), "{}", t.feel);
    assert!(t.feel.contains("busy") || t.feel.contains("moderate"), "{}", t.feel);

    let t = transcribe(&[note(0.0, 4.0, 0, 60, 20).to_vec(), vec![]].concat(), &bar(4));
    assert!(t.feel.contains("pp") && t.feel.contains("sparse"), "{}", t.feel);
    let pedal = [vec![PlayedEvent { beat: 0.0, data: vec![0xB0, 64, 127] }], note(0.0, 1.0, 0, 60, 80).to_vec()].concat();
    assert!(transcribe(&pedal, &bar(4)).feel.contains("pedal"));
}

#[test]
fn feel_stays_short() {
    let mut ev = Vec::new();
    for b in 0..16 {
        ev.extend(note(f64::from(b) + 0.07 * f64::from(b % 5), 0.5, 0, 60 + (b % 7) as u8, 40 + (b * 6) as u8));
    }
    let t = transcribe(&ev, &bar(16));
    assert!(t.feel.len() < 200, "{} chars: {}", t.feel.len(), t.feel);
}

#[test]
fn abc_round_trips_through_the_parser_and_midi_generator() {
    let src = "X:1\nM:4/4\nL:1/16\nK:C\nC4 [EG]4 ^F2 =F2 z4 | c8- | c4 B,,4 ^A,4 z4 | z16 |\n";
    let want = played_from_abc(src);
    assert!(want.len() >= 8, "{want:?}");

    let params = MidiParams { channel: 0, ..Default::default() };
    let tune = &parse_strict(src)[0];
    let tpb = f64::from(params.ticks_per_beat);
    let ev: Vec<PlayedEvent> = midi::events(tune, &params)
        .into_iter()
        .filter(|e| e.data[0] & 0xF0 == 0x90 || e.data[0] & 0xF0 == 0x80)
        .map(|e| PlayedEvent { beat: f64::from(e.tick) / tpb, data: e.data })
        .collect();
    let t = transcribe(&ev, &bar(16));
    assert_eq!(t.off_grid, 0);
    assert_eq!(played_from_abc(&t.abc), want, "regenerated notes match: {}", t.abc);
}

#[test]
fn a_keystep_shaped_stream_with_clock_and_loose_timing_transcribes_cleanly() {
    // 24 ppqn clock between everything; notes a little early and late.
    let mut ev: Vec<PlayedEvent> = (0..96).map(|i| PlayedEvent { beat: f64::from(i) / 24.0, data: vec![0xF8] }).collect();
    ev.push(PlayedEvent { beat: 0.0, data: vec![0xFA] });
    let played = [(0.03, 60u8), (1.0 - 0.04, 64), (2.0 + 0.05, 67), (3.0, 72)];
    for (b, p) in played {
        ev.extend(note(b, 1.0, 0, p, 80));
    }
    let t = transcribe(&ev, &bar(4));
    assert_eq!(t.notes, 4);
    assert_eq!(t.off_grid, 0);
    assert_eq!(body(&t.abc).trim().lines().next().unwrap(), "C4 E4 G4 c4 |");
    parse_strict(&t.abc);
}

#[test]
fn a_chord_tied_over_a_bar_line_ties_each_note_and_sustains_without_a_new_attack() {
    let ev = [note(2.0, 4.0, 0, 60, 80), note(2.0, 4.0, 0, 64, 80)].concat();
    let t = transcribe(&ev, &bar(8));
    assert_eq!(body(&t.abc).trim(), "z8 [C-E-]8 | [CE]8 z8 |");
    assert_eq!(played_from_abc(&t.abc), vec![(0, 60, 8, 24), (0, 64, 8, 24)]);
}

#[test]
fn a_natural_after_a_sharp_of_the_same_letter_in_any_octave_is_written_with_an_equals() {
    for (second, text, want) in [(72u8, "^C4 =c4", 72u8), (48, "^C4 =C,4", 48)] {
        let ev = [note(0.0, 1.0, 0, 61, 80), note(1.0, 1.0, 0, second, 80)].concat();
        let t = transcribe(&ev, &bar(4));
        assert_eq!(body(&t.abc).trim(), format!("{text} z8 |"));
        let mut pitches: Vec<u8> = played_from_abc(&t.abc).iter().map(|n| n.1).collect();
        pitches.sort_unstable();
        assert_eq!(pitches, vec![want.min(61), want.max(61)], "{}", t.abc);
    }
}

#[test]
fn onsets_snapping_to_the_real_window_end_are_dropped_not_kept_in_the_padding() {
    // Six beats make two bars of padding, but the window ends at beat 6.
    let t = transcribe(&note(5.99, 0.5, 0, 60, 80), &bar(6));
    assert_eq!(t.notes, 0, "{}", t.abc);
    assert_eq!(t.feel, "Feel: nothing played.");
    let t = transcribe(&note(5.0, 2.0, 0, 60, 80), &bar(6));
    assert_eq!(body(&t.abc).trim(), "z16 | z4 C4 z8 |", "a note running past the end is cut at beat 6");
}

#[test]
fn an_accent_on_an_offbeat_sixteenth_belongs_to_the_beat_it_falls_in() {
    let mut ev = Vec::new();
    for b in 0..4 {
        ev.extend(note(f64::from(b), 0.25, 0, 60, 40));
    }
    ev.extend(note(1.75, 0.25, 0, 62, 110));
    let t = transcribe(&ev, &bar(4));
    assert!(t.feel.contains("accents on beat 2"), "{}", t.feel);
}

#[test]
fn malformed_messages_are_ignored() {
    let base = note(0.0, 4.0, 0, 60, 80).to_vec();
    let junk = [
        vec![0x90, 60],           // note-on cut short
        vec![0x80, 60],           // note-off cut short
        vec![0x90],               // status alone
        vec![0x90, 60, 200],      // velocity byte with the high bit set
        vec![0x80, 200, 0],       // pitch byte with the high bit set
        vec![60, 64, 80],         // running status: no status byte
        vec![0xB0, 64, 255],      // pedal with a bad data byte
        vec![],                   // nothing
    ];
    for data in junk {
        let mut ev = base.clone();
        ev.insert(1, PlayedEvent { beat: 1.0, data: data.clone() });
        ev.insert(1, PlayedEvent { beat: 0.5, data: data.clone() });
        let t = transcribe(&ev, &bar(4));
        assert_eq!(body(&t.abc).trim(), "C16 |", "{data:?} changes nothing: {}", t.abc);
    }
}

#[test]
fn inputs_are_clamped_and_the_title_cannot_inject_lines_or_comments() {
    let t = transcribe(&[], &TranscribeOptions { beats: 1_000_000, beats_per_bar: 0, grid: 1000, ..Default::default() });
    assert!(t.abc.starts_with("X:1\nM:1/4\nL:1/64\nK:C\n"), "{}", t.abc);
    assert_eq!(t.abc.matches("z16").count(), 256);
    assert_eq!(t.abc.matches('|').count(), 256, "256 beats of one-beat bars");
    let t = transcribe(&[], &TranscribeOptions { beats: 0, grid: 0, title: Some("a\nX:2\r%b".into()), ..Default::default() });
    assert!(t.abc.starts_with("X:1\nT:aX:2b\nM:4/4\nL:1/4\nK:C\n"), "{}", t.abc);
    assert_eq!(parse_strict(&t.abc).len(), 1);
}

#[test]
fn a_note_sounding_at_the_window_start_is_written_from_the_start() {
    // On two beats before the window, off two beats into it.
    let ev = note(-2.0, 4.0, 0, 60, 80).to_vec();
    let opts = TranscribeOptions { beats: 4, ..Default::default() };
    let t = transcribe(&ev, &opts);
    assert_eq!(body(&t.abc).trim(), "C8 z8 |");
    assert_eq!(t.notes, 1);
    assert_eq!(t.off_grid, 0);
    assert!(t.feel.contains("1 note held over"), "{}", t.feel);
    assert_eq!(played_from_abc(&t.abc), vec![(0, 60, 0, 8)]);
}

#[test]
fn a_held_over_note_with_no_release_runs_to_the_end_and_is_counted() {
    let ev = [on(-6.0, 0, 60, 80), on(-1.0, 0, 64, 80)].to_vec();
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "[CE]16 |");
    assert!(t.feel.contains("2 notes held over"), "{}", t.feel);
}

#[test]
fn a_late_start_pre_window_note_off_does_not_close_an_in_window_retrigger() {
    let ev = vec![on(-1.0, 0, 60, 80), on(1.0, 0, 60, 90), off(3.0, 0, 60)];
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "C4 C8 z4 |");
    assert_eq!(t.notes, 2);
}

#[test]
fn the_sustain_pedal_keeps_a_released_note_sounding_until_it_comes_up() {
    let pedal = |beat: f64, ch: u8, v: u8| PlayedEvent { beat, data: vec![0xB0 | ch, 64, v] };
    // Pedal down in the lookback, key released at 0.5, pedal up at beat 2.
    let ev = vec![pedal(-2.0, 0, 127), on(-1.0, 0, 60, 80), off(0.5, 0, 60), pedal(2.0, 0, 0)];
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "C8 z8 |");
    assert!(t.feel.contains("pedal"), "{}", t.feel);

    // Striking the same pitch again ends the held one.
    let ev = vec![pedal(-1.0, 0, 127), on(0.0, 0, 60, 80), off(0.5, 0, 60), on(2.0, 0, 60, 80)];
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "C8 C8 |");

    // The pedal is per channel.
    let ev = vec![pedal(-1.0, 1, 127), on(0.0, 0, 60, 80), off(1.0, 0, 60)];
    let t = transcribe(&ev, &bar(4));
    assert_eq!(body(&t.abc).trim(), "C4 z12 |");
    // Down is 64 and up; 63 lifts it.
    let ev = vec![pedal(-1.0, 0, 64), on(0.0, 0, 60, 80), off(1.0, 0, 60), pedal(2.0, 0, 63)];
    assert_eq!(body(&transcribe(&ev, &bar(4)).abc).trim(), "C8 z8 |");
}

#[test]
fn an_onset_just_before_the_window_start_is_a_played_onset_at_step_zero() {
    // Start at beat 4; the downbeat arrives 0.04 beat early (0.16 step).
    let ev = note(3.96, 1.0, 0, 60, 100).to_vec();
    let opts = TranscribeOptions { start_beat: 4.0, beats: 4, ..Default::default() };
    let t = transcribe(&ev, &opts);
    assert_eq!(body(&t.abc).trim(), "C4 z12 |");
    assert!(!t.feel.contains("held over"), "{}", t.feel);
    assert!(t.feel.starts_with("Feel: f"), "counted in dynamics: {}", t.feel);
    assert!(t.feel.contains("ahead of the beat") || t.feel.contains("all on the grid"), "{}", t.feel);
    assert_eq!(t.off_grid, 0);
    parse_strict(&t.abc);
}
