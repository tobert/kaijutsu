//! Properties a score must keep on any page width, from a phone to a wall.

use std::collections::BTreeMap;

use crate::score::{SP, Score, systems, tune};
use kaijutsu_abc::engrave::{EngravingElement as E, font::font_cache, layout::engrave_systems};
use kaijutsu_abc::{Tune, parse};

const WIDTHS: [f64; 5] = [260.0, 360.0, 540.0, 900.0, 2000.0];

/// Two voices with most things that make spacing hard.
fn busy(bars: usize) -> Tune {
    let upper = ["\"Bbmaj7\"d/e/f/g/ (3a/g/f/ ^e2|", "{ga}b3 .a|", "[Bdf]2- [Bdf]2|", "(^c_d=e f)|"];
    let lower = ["B,,4|", "B,2 F,2|", "z2 D,/4E,/4F,/4G,/4 A,|", "x4|"];
    let line = |parts: &[&str]| (0..bars).map(|i| parts[i % 4]).collect::<String>();
    tune(&format!("X:1\nT:Busy\nM:4/4\nL:1/4\nV:1\nV:2 clef=bass\nK:Bb\nV:1\n{}\nV:2\n{}\n", line(&upper), line(&lower)))
}

fn right_edge(score: &Score) -> f64 {
    score.0.iter().map(|e| e.bounds().x1).fold(0.0, f64::max)
}

/// Marks that belong to the music, not to the start or end of a system.
fn music(systems: &[Score]) -> BTreeMap<(u32, i64, usize), usize> {
    let mut count = BTreeMap::new();
    for system in systems {
        for head in system.heads() {
            *count.entry((head.glyph, (head.pos * 2.0) as i64, head.staff)).or_default() += 1;
        }
        for (glyph, _, staff, _) in system.glyphs() {
            if (0xE4E0..=0xE4EF).contains(&glyph) || glyph == 0xE1E7 || (0xE4A0..=0xE4AF).contains(&glyph) {
                *count.entry((glyph, i64::MAX, staff)).or_default() += 1;
            }
        }
    }
    count
}

#[test]
fn every_width_shows_the_same_music() {
    let tune = busy(16);
    let expected = music(&[Score::of(&tune)]);
    assert!(expected.values().sum::<usize>() > 80);
    for width in WIDTHS {
        assert_eq!(music(&systems(&tune, width)), expected, "{width}");
    }
}

#[test]
fn narrower_pages_take_more_systems() {
    let counts: Vec<_> = WIDTHS.iter().map(|w| systems(&busy(16), *w).len()).collect();
    assert!(counts.windows(2).all(|w| w[0] >= w[1]), "{counts:?}");
    assert_eq!(counts[0], 16, "a phone fits one busy bar on a line");
    assert!(counts[4] <= 3, "{counts:?}");
}

#[test]
fn full_systems_end_at_the_margin() {
    for width in &WIDTHS[1..] {
        let systems = systems(&busy(16), *width);
        for (i, system) in systems.iter().enumerate() {
            let edge = right_edge(system);
            assert!(edge <= width + 0.5, "system {i} at {width} runs to {edge}");
            if i + 1 < systems.len() { assert!(edge > width - 1.0, "system {i} at {width} stops at {edge}"); }
        }
    }
}

/// A model writes a tune a bar at a time. The bars already on screen must
/// not jump, apart from the last system, which is still filling.
#[test]
fn appended_music_leaves_earlier_systems_alone() {
    for width in WIDTHS {
        let (before, after) = (systems(&busy(8), width), systems(&busy(12), width));
        for i in 0..before.len() - 1 {
            assert_eq!(format!("{:?}", before[i].0), format!("{:?}", after[i].0), "system {i} at {width}");
        }
    }
}

#[test]
fn simultaneous_notes_line_up_across_staves() {
    let tune = tune("X:1\nM:4/4\nL:1/4\nV:1\nV:2 clef=bass\nK:C\nV:1\nA/B/c d e|f4|\nV:2\nA, B, C2|F,2 F,2|\n");
    for system in systems(&tune, 500.0) {
        let heads = system.heads();
        let on = |staff: usize| heads.iter().filter(|h| h.staff == staff).map(|h| h.x).collect::<Vec<_>>();
        let (upper, lower) = (on(0), on(1));
        assert_eq!([upper[0], upper[2], upper[3], upper[5]], lower[..4]);
    }
}

#[test]
fn later_notes_stand_further_right() {
    let tune = tune("X:1\nM:4/4\nL:1/4\nK:C\n^A/4^B/4^c/4^d/4 {abc}^e2 ^f|z a/8b/8 c'2|\n");
    for width in WIDTHS {
        for system in systems(&tune, width) {
            let mut ink: Vec<_> = system.0.iter().filter(|e| matches!(e, E::Glyph { codepoint, .. }
                if (0xE0A2..=0xE0A4).contains(codepoint) || (0xE260..=0xE264).contains(codepoint))).map(E::bounds).collect();
            ink.sort_by(|a, b| a.x0.total_cmp(&b.x0));
            for pair in ink.windows(2) {
                assert!(pair[0].x1 <= pair[1].x0 + 0.5, "{width}: {pair:?}");
            }
        }
    }
}

/// A slur passes over the notes it covers instead of through them.
#[test]
fn slurs_clear_the_notes_between_their_ends() {
    for notes in ["(f/g/a/b/ c'/d'/e'/ f/)", "(G/F/E/D/ C/B,/A,/ G/)", "(e c' c' e)", "(A/c/e/a/ c'/a/e/c/)"] {
        let score = crate::score::body("C", &format!("{notes}|"));
        let slur = score.0.iter().find_map(|e| match e {
            E::Path { path } if path.elements().iter().any(|e| matches!(e, kurbo::PathEl::QuadTo(..))) => Some(path),
            _ => None,
        }).unwrap();
        let points: Vec<_> = slur.segments().flat_map(|s| {
            (0..=50).map(move |t| kurbo::ParamCurve::eval(&s, f64::from(t) / 50.0))
        }).collect();
        for head in score.0.iter().filter(|e| matches!(e, E::Glyph { codepoint: 0xE0A4, .. })) {
            assert!(!points.iter().any(|p| head.bounds().contains(*p)), "{notes}: {head:?}");
        }
    }
}

#[test]
fn words_do_not_run_into_each_other() {
    let tune = tune("X:1\nT:A title\nM:4/4\nL:1/4\nK:C\n\
        \"Cmaj7#11\"c/\"F#m7b5\"c/c'''c\"B7\"c|cccc|\nw:tremendously long syllables here now and then again\n");
    for width in WIDTHS {
        for system in systems(&tune, width) {
            let boxes: Vec<_> = system.0.iter().filter(|e| matches!(e, E::Text { .. })).collect();
            for (i, a) in boxes.iter().enumerate() {
                for b in &boxes[i + 1..] {
                    assert_eq!(a.bounds().intersect(b.bounds()).area(), 0.0, "{width}: {a:?} {b:?}");
                }
                for head in system.0.iter().filter(|e| matches!(e, E::Glyph { codepoint: 0xE0A4, .. })) {
                    assert_eq!(a.bounds().intersect(head.bounds()).area(), 0.0, "{width}: {a:?} {head:?}");
                }
            }
        }
    }
}

/// Anything the parser returns can be engraved: at any width, with finite
/// marks, using only glyphs a renderer can draw.
#[test]
fn any_tune_engraves_to_drawable_marks() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut sources: Vec<String> = Vec::new();
    let mut dirs = vec![root];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "abc") {
                sources.push(std::fs::read_to_string(path).unwrap());
            }
        }
    }
    assert!(sources.len() > 50, "read only {} fixtures", sources.len());
    for body in [
        "", "|", "||||", ":|:|:", "|1|2|3", "(", ")", "((((A", "A-", "-A", "{A", "{}", "{/}", "[]", "[A", "(3", "(3A", "(3(3ABc",
        "(9A", "(0ABC", "Z", "Z0|", "Z65535|", "z0", "A0", "A/0", "A999999", "A/999999", "x", "&", "A&B&C", "&&&|", "\"\"A", "\"^\"A",
        "[K:]", "[K:C clef=nope]A", "[M:0/0]A|", "[M:4/0]A|", "[L:0]A|", "[L:1/0]A", "[V:2]A", "C,,,,,,,,,,", "c''''''''''''",
        "!nope!A", "!crescendo(!A B!crescendo)!", "A>", "A<<<<B", ">A", "A\nw:", "A\nw:a b c d e", "\nw:a", "A\nw:\u{65e5}\u{672c}|-_*~",
        "!<(!", "!<)!A", "!<(!A!<)!", "!<(!A|!>(!B|c!>)!|", "!~(!A", "!~)!A", "!~(!A|B|!~)!c", "!~(!d!~)!d", "!fermata!|", "!D.C.!", "|!fine!|",
        "[Q:0/0=0]A", "[Q:]A", "[Q:\"x\"]A", "[P:]A", "A[P:B]", "!f!z!p!|", "!f!!p!!mf!A", "!<(!z!<)!|A",
        "[M:255/255]A|[K:C#]B|[K:Cb clef=tenor]c", "|:A|1B:|2", "[1A[2B[3C", "A-|:A", "(A|[K:G]B)", "Z3|]A-|", "{ABC}|{A}z",
    ] {
        sources.push(format!("X:1\nT:t\nM:4/4\nL:1/8\nK:C\n{body}\n"));
        sources.push(format!("X:1\nM:none\nV:1\nV:2 clef=bass\nK:C\nV:1\n{body}\nV:2\nA,|{body}\n"));
    }
    for source in &sources {
        for tune in parse(source).value {
            let options = crate::score::options();
            for width in [f64::NAN, 0.0, 30.0, 360.0, 4000.0] {
                for mark in engrave_systems(&tune, &options, width).iter().flatten() {
                    let b = mark.bounds();
                    assert!([b.x0, b.y0, b.x1, b.y1].iter().all(|v| v.is_finite() && v.abs() < 1e7), "{mark:?}\n{source}");
                    if let E::Glyph { codepoint, .. } = mark {
                        assert!(font_cache().glyph_path(*codepoint).is_some(), "{codepoint:X}\n{source}");
                    }
                }
            }
            for voice in &tune.voices {
                kaijutsu_abc::engrave::layout::engrave_timed_staff(&tune, voice, SP, 40.0);
            }
        }
    }
}
