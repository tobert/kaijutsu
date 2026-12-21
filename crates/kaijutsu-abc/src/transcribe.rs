//! Turn MIDI a human played into short ABC plus one line of feel.
//!
//! A model musician reads this text in its prompt every phrase, so the output
//! is compact on purpose and follows the header conventions the players
//! already write (`M:`, `L:`, `K:C`; see the musician chairs):
//!
//! - `L:` is one grid step (`L:1/16` for sixteenth-note steps), so a duration
//!   is a bare letter or a small integer. Bars are joined by ` | `, four to a
//!   line. No comments, decorations or lyrics. The key is always `K:C`, with
//!   sharps (`^`) for black keys and `=` where a natural follows a sharp in
//!   the same bar. A note that crosses a bar line is tied (`-`).
//! - One single-voice tune per channel, in channel order. A channel other than
//!   1 is named with `%%MIDI channel N`, as the drum chair does (channel 10 is
//!   General MIDI percussion, where a note letter names a drum). See "Output
//!   shape" below.
//!
//! # Rules
//!
//! - Input: each [`PlayedEvent`] is one complete MIDI message starting with a
//!   status byte (what the ALSA sequencer gives). There is no running status.
//!   A message too short for its status, or with a data byte of 0x80 or more,
//!   is ignored. Note-on with velocity 0 is a note-off. Clock, start/stop/
//!   continue, active sensing and other system bytes, CC (except sustain) and
//!   pitch bend are ignored.
//! - Limits: `grid` is clamped to 1..=16, `beats_per_bar` to 1..=16 and `beats`
//!   to 1..=256. A non-finite `start_beat` is taken as 0. Newlines and `%` are
//!   removed from the title.
//! - Window: `[start_beat, start_beat + beats)`. Events from before the start
//!   (a couple of bars of lookback) are used to pair notes, not written. A note
//!   still sounding at the start is written from the window start for the
//!   duration it has inside the window, and counted as "held over". A note
//!   still sounding at the end is cut there. Only whole bars are written, so
//!   the last bar is padded with rests; an onset that snaps to the window end
//!   (not the padding) is dropped.
//! - Pedal: sustain (CC 64; 64 or more is down) is tracked per channel across
//!   the lookback. A note released while the pedal is down keeps sounding until
//!   the pedal comes up, or until the same pitch is struck again.
//! - Early downbeat: an onset less than half a step before the start counts as
//!   a played onset at step 0, not a held-over note.
//! - Quantizing: onsets and note ends snap to the nearest grid step. A note
//!   lasts at least one step. An onset more than a quarter step from the grid
//!   counts in `off_grid`; held-over notes are not played onsets and do not.
//! - Overlap: within one channel, notes whose onsets snap to the same step form
//!   a chord lasting as long as its longest member (human releases are ragged).
//!   A note still sounding at the next onset is cut there, so a voice never
//!   overlaps itself (no `&` overlays).
//! - Output shape: one single-voice tune per channel, in channel order (`X:1`,
//!   `X:2`, ...), separated by a blank line, because the parser and generator
//!   map voices to channels by order, not by `V:` id. A channel other than 1 is
//!   named with `%%MIDI channel N`, as the musician chairs do (10 is General
//!   MIDI percussion). A tie over a bar line is `C8-`, or `[C-E-]8` inside a
//!   chord. An accidental is written on every black key (`^`); a natural gets
//!   `=` if its letter was sharped earlier in the bar in any octave, which
//!   reads the same whether accidentals are scoped by letter or by octave.
//! - An empty window gives one tune of rest bars and "Feel: nothing played."

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// One raw MIDI message at a position in beats (quarter notes) on the transport's grid.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayedEvent {
    pub beat: f64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranscribeOptions {
    /// Window start (inclusive), normally on a bar line.
    pub start_beat: f64,
    /// Window length in beats.
    pub beats: u32,
    /// Beats per bar; 4 for 4/4.
    pub beats_per_bar: u32,
    /// Grid steps per beat; 4 = sixteenths.
    pub grid: u32,
    /// Optional `T:` line.
    pub title: Option<String>,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        TranscribeOptions { start_beat: 0.0, beats: 16, beats_per_bar: 4, grid: 4, title: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transcription {
    /// Header and body, ready to paste into a prompt.
    pub abc: String,
    /// One line, words not tables.
    pub feel: String,
    /// Notes transcribed.
    pub notes: usize,
    /// Notes whose onset was more than a quarter of a grid step from the grid.
    pub off_grid: usize,
}

/// A played note after window clipping, still in fractional beats.
struct Played {
    channel: u8,
    pitch: u8,
    velocity: u8,
    on: f64,
    off: f64,
}

/// A note snapped to the grid (steps from the window start).
struct Snapped {
    pitch: u8,
    on: u32,
    dur: u32,
}

/// One written step of a voice: a rest (no pitches) or a note/chord.
struct Span {
    on: u32,
    dur: u32,
    pitches: Vec<u8>,
}

/// What the feel line needs to know about a played onset.
struct Onset {
    /// Position in grid steps from the window start, unsnapped.
    x: f64,
    /// The snapped step.
    step: u32,
    /// Unsnapped minus snapped, in steps.
    err: f64,
    velocity: u8,
}

const OFF_GRID_STEPS: f64 = 0.25;

/// Transcribe `events` over the window in `opts`. Events need not be sorted;
/// include some from before `start_beat` so held notes and the pedal are known.
pub fn transcribe(events: &[PlayedEvent], opts: &TranscribeOptions) -> Transcription {
    let grid = opts.grid.clamp(1, 16);
    let bpb = opts.beats_per_bar.clamp(1, 16);
    let beats = opts.beats.clamp(1, 256);
    let start = if opts.start_beat.is_finite() { opts.start_beat } else { 0.0 };
    let bars = beats.div_ceil(bpb);
    let bar_steps = bpb * grid;
    let real_total = beats * grid;
    let end_beat = start + f64::from(beats);
    let g = f64::from(grid);

    let played = collect(events, start, end_beat);

    let mut by_channel: BTreeMap<u8, Vec<Snapped>> = BTreeMap::new();
    let mut onsets = Vec::new();
    let mut held_over = 0usize;
    let mut notes = 0usize;
    for p in &played.notes {
        // An onset within half a step before the start is a played onset at
        // step 0 (an early downbeat), not a held-over note.
        let raw = (p.on - start) * g;
        let held = raw.round() < 0.0;
        let x = if held { 0.0 } else { raw };
        let step = x.round().max(0.0);
        if step >= f64::from(real_total) {
            continue;
        }
        let on = step as u32;
        let off = (((p.off - start) * g).round().max(0.0) as u32).min(real_total);
        if held && off == 0 {
            continue; // released within a half step of the start
        }
        let dur = off.saturating_sub(on).max(1).min(real_total - on);
        if held {
            held_over += 1;
        } else {
            onsets.push(Onset { x, step: on, err: x - step, velocity: p.velocity });
        }
        notes += 1;
        by_channel.entry(p.channel).or_default().push(Snapped { pitch: p.pitch, on, dur });
    }
    let off_grid = onsets.iter().filter(|o| o.err.abs() > OFF_GRID_STEPS).count();

    let title: Option<String> = opts
        .title
        .as_ref()
        .map(|t| t.chars().filter(|c| !matches!(c, '\n' | '\r' | '%')).collect());
    let mut abc = String::new();
    let tune = |channel: Option<u8>, body: &str, abc: &mut String, n: usize| {
        if n > 1 {
            abc.push('\n');
        }
        let _ = writeln!(abc, "X:{n}");
        if let Some(t) = &title {
            let _ = writeln!(abc, "T:{t}");
        }
        if let Some(ch @ 1..) = channel {
            let _ = writeln!(abc, "%%MIDI channel {}", ch + 1);
        }
        let _ = writeln!(abc, "M:{bpb}/4\nL:1/{}\nK:C", 4 * grid);
        abc.push_str(body);
    };
    if by_channel.is_empty() {
        tune(None, &render_body(&[], bars, bar_steps), &mut abc, 1);
    }
    for (i, (&ch, snapped)) in by_channel.iter().enumerate() {
        tune(Some(ch), &render_body(&spans(snapped), bars, bar_steps), &mut abc, i + 1);
    }

    let feel = feel(&onsets, held_over, played.pedal, bpb, grid, beats);
    Transcription { feel, abc, notes, off_grid }
}

/// One MIDI message the transcriber cares about.
enum Msg {
    On { ch: u8, pitch: u8, vel: u8 },
    Off { ch: u8, pitch: u8 },
    Pedal { ch: u8, down: bool },
    Other,
}

fn classify(d: &[u8]) -> Msg {
    let Some(&status) = d.first() else { return Msg::Other };
    if !(0x80..0xF0).contains(&status) || d[1..].iter().any(|b| b & 0x80 != 0) {
        return Msg::Other;
    }
    let ch = status & 0x0F;
    match (status & 0xF0, d) {
        (0x90, &[_, pitch, vel, ..]) if vel > 0 => Msg::On { ch, pitch, vel },
        (0x80 | 0x90, &[_, pitch, _, ..]) => Msg::Off { ch, pitch },
        (0xB0, &[_, 64, value, ..]) => Msg::Pedal { ch, down: value >= 64 },
        _ => Msg::Other,
    }
}

struct Collected {
    notes: Vec<Played>,
    /// The pedal was down at some point in the window.
    pedal: bool,
}

/// A key still sounding: pressed at `on`, and whether the finger is still on it.
struct Sounding {
    on: f64,
    vel: u8,
    key_down: bool,
}

/// Pair note-ons with note-offs across the lookback and window, honouring the
/// sustain pedal, and keep the notes that sound inside the window.
fn collect(events: &[PlayedEvent], start: f64, end: f64) -> Collected {
    let mut evs: Vec<(f64, Msg)> = events
        .iter()
        .filter(|e| e.beat.is_finite() && e.beat < end)
        .map(|e| (e.beat, classify(&e.data)))
        .filter(|(_, m)| !matches!(m, Msg::Other))
        .collect();
    // At one beat: releases first, so a repeated note closes before it
    // restarts; then the pedal; then new notes.
    let rank = |m: &Msg| match m {
        Msg::Off { .. } => 0,
        Msg::Pedal { .. } => 1,
        _ => 2,
    };
    evs.sort_by(|a, b| a.0.total_cmp(&b.0).then(rank(&a.1).cmp(&rank(&b.1))));

    let mut open: BTreeMap<(u8, u8), Sounding> = BTreeMap::new();
    let mut pedal_down = [false; 16];
    let mut out = Vec::new();
    let mut pedal_seen = false;
    let mut crossed = false;
    let mut close = |open: &mut BTreeMap<(u8, u8), Sounding>, key: (u8, u8), at: f64| {
        if let Some(s) = open.remove(&key)
            && at > start
        {
            out.push(Played { channel: key.0, pitch: key.1, velocity: s.vel, on: s.on, off: at });
        }
    };
    for (beat, msg) in evs {
        if !crossed && beat >= start {
            crossed = true;
            pedal_seen |= pedal_down.iter().any(|&d| d);
        }
        match msg {
            Msg::On { ch, pitch, vel } => {
                close(&mut open, (ch, pitch), beat); // struck again while held
                open.insert((ch, pitch), Sounding { on: beat, vel, key_down: true });
            }
            Msg::Off { ch, pitch } => {
                if pedal_down[usize::from(ch)] {
                    if let Some(s) = open.get_mut(&(ch, pitch)) {
                        s.key_down = false;
                    }
                } else {
                    close(&mut open, (ch, pitch), beat);
                }
            }
            Msg::Pedal { ch, down } => {
                pedal_down[usize::from(ch)] = down;
                pedal_seen |= down && beat >= start;
                if !down {
                    let lifted: Vec<_> = open
                        .iter()
                        .filter(|(k, s)| k.0 == ch && !s.key_down)
                        .map(|(k, _)| *k)
                        .collect();
                    for key in lifted {
                        close(&mut open, key, beat);
                    }
                }
            }
            Msg::Other => {}
        }
    }
    if !crossed {
        pedal_seen |= pedal_down.iter().any(|&d| d);
    }
    let keys: Vec<_> = open.keys().copied().collect();
    for key in keys {
        close(&mut open, key, end);
    }
    out.sort_by(|a, b| a.on.total_cmp(&b.on).then(a.pitch.cmp(&b.pitch)));
    Collected { notes: out, pedal: pedal_seen }
}

/// Group simultaneous onsets into chords and cut each at the next onset.
fn spans(snapped: &[Snapped]) -> Vec<Span> {
    let mut groups: BTreeMap<u32, (u32, Vec<u8>)> = BTreeMap::new();
    for s in snapped {
        let g = groups.entry(s.on).or_default();
        g.0 = g.0.max(s.dur);
        if !g.1.contains(&s.pitch) {
            g.1.push(s.pitch);
        }
    }
    let onsets: Vec<u32> = groups.keys().copied().collect();
    let mut out = Vec::new();
    for (i, (on, (dur, mut pitches))) in groups.into_iter().enumerate() {
        pitches.sort_unstable();
        let dur = onsets.get(i + 1).map_or(dur, |&next| dur.min(next - on));
        out.push(Span { on, dur, pitches });
    }
    out
}

/// Notes, rests and ties laid out in bars, four bars to a line.
fn render_body(spans: &[Span], bars: u32, bar_steps: u32) -> String {
    // Fill gaps with rests so the timeline is contiguous.
    let total = bars * bar_steps;
    let mut timeline: Vec<(u32, &[u8])> = Vec::new(); // (dur, pitches)
    let mut at = 0;
    for s in spans {
        if s.on > at {
            timeline.push((s.on - at, &[]));
        }
        timeline.push((s.dur, &s.pitches));
        at = s.on + s.dur;
    }
    if at < total {
        timeline.push((total - at, &[]));
    }

    let mut bar_texts: Vec<String> = vec![String::new(); bars as usize];
    let mut sharped: Vec<BTreeSet<char>> = vec![BTreeSet::new(); bars as usize];
    let mut pos = 0;
    for (mut left, pitches) in timeline {
        while left > 0 {
            let bar = (pos / bar_steps) as usize;
            let take = left.min(bar_steps - pos % bar_steps);
            let tie = take < left && !pitches.is_empty();
            let text = &mut bar_texts[bar];
            if !text.is_empty() {
                text.push(' ');
            }
            match pitches {
                [] => text.push('z'),
                [p] => text.push_str(&pitch_text(*p, &mut sharped[bar])),
                ps => {
                    text.push('[');
                    for p in ps {
                        text.push_str(&pitch_text(*p, &mut sharped[bar]));
                        if tie {
                            text.push('-');
                        }
                    }
                    text.push(']');
                }
            }
            if take > 1 {
                let _ = write!(text, "{take}");
            }
            if tie && pitches.len() == 1 {
                text.push('-');
            }
            pos += take;
            left -= take;
        }
    }

    let mut out = String::new();
    for (i, text) in bar_texts.iter().enumerate() {
        if i % 4 == 0 && i > 0 {
            out.push('\n');
        } else if i > 0 {
            out.push(' ');
        }
        out.push_str(text);
        out.push_str(" |");
    }
    out.push('\n');
    out
}

/// ABC spelling of a MIDI pitch (60 is `C`). `sharped` holds the letters
/// sharped so far this bar: a later natural of that letter, in any octave,
/// gets an `=`.
fn pitch_text(p: u8, sharped: &mut BTreeSet<char>) -> String {
    const NAMES: [(char, bool); 12] = [
        ('C', false), ('C', true), ('D', false), ('D', true), ('E', false), ('F', false),
        ('F', true), ('G', false), ('G', true), ('A', false), ('A', true), ('B', false),
    ];
    let (letter, sharp) = NAMES[usize::from(p % 12)];
    let octave = (p / 12) as i8 - 5;
    let mut s = String::new();
    if sharp {
        sharped.insert(letter);
        s.push('^');
    } else if sharped.contains(&letter) {
        s.push('=');
    }
    if octave >= 1 {
        s.push(letter.to_ascii_lowercase());
        s.extend(std::iter::repeat_n('\'', (octave - 1) as usize));
    } else {
        s.push(letter);
        s.extend(std::iter::repeat_n(',', (-octave) as usize));
    }
    s
}

/// The one-line summary of how it was played.
fn feel(onsets: &[Onset], held_over: usize, pedal: bool, bpb: u32, grid: u32, beats: u32) -> String {
    if onsets.is_empty() && held_over == 0 {
        return "Feel: nothing played.".into();
    }
    let mut parts = Vec::new();
    let n = onsets.len() as f64;
    if !onsets.is_empty() {
        let mean_vel = onsets.iter().map(|o| f64::from(o.velocity)).sum::<f64>() / n;
        parts.push(dynamic(mean_vel).to_string());

        // Louder or softer from the first half of the window to the second.
        let mid = f64::from(beats * grid) / 2.0;
        let half = |late: bool| {
            let v: Vec<f64> =
                onsets.iter().filter(|o| (o.x >= mid) == late).map(|o| f64::from(o.velocity)).collect();
            (v.len() >= 2).then(|| v.iter().sum::<f64>() / v.len() as f64)
        };
        if let (Some(a), Some(b)) = (half(false), half(true)) {
            if b - a >= 15.0 {
                parts.push("growing".into());
            } else if a - b >= 15.0 {
                parts.push("fading".into());
            }
        }

        // Accents: beats of the bar whose onsets are clearly louder than the rest.
        let mut per_beat: BTreeMap<u32, Vec<f64>> = BTreeMap::new();
        for o in onsets {
            per_beat.entry(o.step / grid % bpb + 1).or_default().push(f64::from(o.velocity));
        }
        if per_beat.len() >= 2 {
            let accents: Vec<String> = per_beat
                .iter()
                .filter(|(_, v)| v.iter().sum::<f64>() / v.len() as f64 >= mean_vel + 12.0)
                .map(|(b, _)| b.to_string())
                .collect();
            if !accents.is_empty() && accents.len() < per_beat.len() {
                parts.push(format!("accents on {}", join_and(&accents)));
            }
        }

        let mean_err = onsets.iter().map(|o| o.err).sum::<f64>() / n;
        if mean_err.abs() >= 0.06 {
            let side = if mean_err > 0.0 { "behind" } else { "ahead of" };
            let adv = if mean_err.abs() < 0.2 { "slightly " } else { "" };
            parts.push(format!("{adv}{side} the beat"));
        }

        // Swing: off-beat eighths landing late in the beat.
        let late: Vec<f64> = onsets
            .iter()
            .map(|o| (o.x / f64::from(grid)).rem_euclid(1.0))
            .filter(|f| (0.4..0.7).contains(f))
            .collect();
        if grid >= 2 && late.len() >= 2 {
            let m = late.iter().sum::<f64>() / late.len() as f64;
            if m >= 0.62 {
                parts.push("swing".into());
            } else if m >= 0.56 {
                parts.push("light swing".into());
            }
        }

        let per = n / f64::from(beats);
        parts.push(if per < 0.75 { "sparse" } else if per < 2.5 { "moderate density" } else { "busy" }.into());
    }
    match held_over {
        0 => {}
        1 => parts.push("1 note held over".into()),
        k => parts.push(format!("{k} notes held over")),
    }
    if pedal {
        parts.push("pedal".into());
    }
    if !onsets.is_empty() {
        let off = onsets.iter().filter(|o| o.err.abs() > OFF_GRID_STEPS).count();
        parts.push(if off == 0 {
            "all on the grid".into()
        } else {
            format!("{off} of {} notes off-grid", onsets.len())
        });
    }
    format!("Feel: {}.", parts.join(", "))
}

fn dynamic(v: f64) -> &'static str {
    match v {
        v if v < 30.0 => "pp",
        v if v < 46.0 => "p",
        v if v < 62.0 => "mp",
        v if v < 78.0 => "mf",
        v if v < 96.0 => "f",
        _ => "ff",
    }
}

fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [a] => format!("beat {a}"),
        [a, b] => format!("{a} and {b}"),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}
