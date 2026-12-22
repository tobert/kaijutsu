//! What a score must show for given ABC, read back by `score`.

use crate::score::{SP, Score, Stem, body, systems, tune};
use kaijutsu_abc::engrave::{EngravingElement as E, engrave_to_svg, layout::engrave_timed_staff, svg};

const FLAT: u32 = 0xE260;
const NATURAL: u32 = 0xE261;
const SHARP: u32 = 0xE262;

fn signature(key: &str) -> Vec<(u32, f64)> {
    body(key, "z4|").glyphs().iter().filter(|g| (FLAT..=SHARP).contains(&g.0)).map(|g| (g.0, g.3)).collect()
}

// --- Pitch ------------------------------------------------------------------

/// Positions read off printed music: spaces below the top line.
#[test]
fn key_signatures_sit_where_each_clef_puts_them() {
    let at = |glyph, pos: &[f64]| pos.iter().map(|p| (glyph, *p)).collect::<Vec<_>>();
    // B flat on the second line of the bass staff, E flat in its third space.
    assert_eq!(signature("Bb clef=bass"), at(FLAT, &[3.0, 1.5]));
    for (clef, flats, sharps) in [
        ("treble", [2.0, 0.5, 2.5, 1.0, 3.0, 1.5, 3.5], [0.0, 1.5, -0.5, 1.0, 2.5, 0.5, 2.0]),
        ("bass", [3.0, 1.5, 3.5, 2.0, 4.0, 2.5, 4.5], [1.0, 2.5, 0.5, 2.0, 3.5, 1.5, 3.0]),
        ("alto", [2.5, 1.0, 3.0, 1.5, 3.5, 2.0, 4.0], [0.5, 2.0, 0.0, 1.5, 3.0, 1.0, 2.5]),
        ("tenor", [1.5, 0.0, 2.0, 0.5, 2.5, 1.0, 3.0], [3.0, 1.0, 2.5, 0.5, 2.0, 0.0, 1.5]),
    ] {
        assert_eq!(signature(&format!("Cb clef={clef}")), at(FLAT, &flats), "{clef}");
        assert_eq!(signature(&format!("C# clef={clef}")), at(SHARP, &sharps), "{clef}");
    }
    assert_eq!(signature("G#m").len(), 5, "relative major B has five sharps");
    assert_eq!(signature("C"), []);
}

/// Every accidental of a signature marks the line or space of its own note,
/// checked against where that note's head goes.
#[test]
fn a_key_signature_names_the_notes_it_alters() {
    for clef in ["treble", "bass", "alto", "tenor"] {
        for (key, letters) in [("Cb", "BEADGCF"), ("C#", "FCGDAEB")] {
            let marks = signature(&format!("{key} clef={clef}"));
            for (mark, letter) in marks.iter().zip(letters.chars()) {
                let head = body(&format!("none clef={clef}"), &format!("{letter}4|")).positions()[0];
                assert_eq!((mark.1 - head).rem_euclid(3.5), 0.0, "{key} {clef} {letter}");
            }
        }
    }
}

#[test]
fn clefs_place_the_notes_they_name() {
    // The reference note of each clef, on the line its clef marks.
    for (key, glyph, line, note) in [
        ("C", 0xE050, 3.0, "G"),
        ("C clef=bass", 0xE062, 1.0, "F,"),
        ("C clef=alto", 0xE05C, 2.0, "C"),
        ("C clef=tenor", 0xE05C, 1.0, "C"),
    ] {
        let score = body(key, &format!("{note}4|"));
        assert_eq!((score.glyphs()[0].0, score.glyphs()[0].3), (glyph, line), "{key}");
        assert_eq!(score.positions(), [line], "{key}");
    }
}

#[test]
fn every_accidental_is_drawn_beside_its_note() {
    let marks: Vec<_> = body("C", "^F _F =F ^^F|__F F2 z|").heads().iter().map(|h| h.accidental).collect();
    assert_eq!(marks, [Some(SHARP), Some(FLAT), Some(NATURAL), Some(0xE263), Some(0xE264), None]);
}

#[test]
fn chords_keep_heads_and_accidentals_apart() {
    for chord in ["[CD]", "[CDE]", "[^C^E^G]", "[_B^cde]", "[^F^G]"] {
        let score = body("C", &format!("{chord}4|"));
        let ink: Vec<_> = score.0.iter().filter(|e| matches!(e, E::Glyph { codepoint, .. }
            if matches!(*codepoint, 0xE0A2 | FLAT | SHARP))).map(E::bounds).collect();
        for (i, a) in ink.iter().enumerate() {
            for b in &ink[i + 1..] {
                let both = a.intersect(*b);
                // Heads a third apart meet along one edge.
                assert!(both.width() <= 0.5 || both.height() <= 0.5, "{chord}: {a:?} {b:?}");
            }
        }
    }
}

#[test]
fn mid_tune_clef_and_key_changes_take_effect() {
    let score = body("G", "C4|[K:bass]C4|[K:C]C4|");
    assert_eq!(score.positions(), [5.0, -1.0, -1.0]);
    assert_eq!(score.count(0xE062), 1);
    // Leaving G for C cancels the F sharp on the bass staff.
    assert_eq!(score.glyphs().iter().filter(|g| g.0 == NATURAL).map(|g| g.3).collect::<Vec<_>>(), [1.0]);
}

// --- Rhythm -----------------------------------------------------------------

#[test]
fn every_note_shows_its_length() {
    for (notes, expected) in [
        ("A8", &[2.0][..]),
        ("A4", &[1.0]),
        ("A3 A", &[0.75, 0.25]),
        ("A7/2 A/", &[0.875, 0.125]),
        ("A3/2A/ A3/4A/4 A", &[0.375, 0.125, 0.1875, 0.0625, 0.25]),
        ("A/ A/4 A/8 A/16", &[0.125, 0.0625, 0.03125, 0.015625]),
        ("[Ac]/[Ac]/ [Ac]/ [Ac]3/4", &[0.125, 0.125, 0.125, 0.125, 0.125, 0.125, 0.1875, 0.1875]),
        ("(3A/B/c/ (3ABc", &[0.125, 0.125, 0.125, 0.25, 0.25, 0.25]),
        ("(3[Ac]/z/[Ac]/", &[0.125; 4]),
        ("A [L:1/16]A A2 A3", &[0.25, 0.0625, 0.125, 0.1875]),
    ] {
        assert_eq!(body("C", &format!("{notes}|")).lengths(), expected, "{notes}");
    }
}

#[test]
fn beams_join_notes_written_together() {
    let flags = |notes: &str| body("C", &format!("{notes}|")).glyphs().iter()
        .filter(|g| (0xE240..=0xE247).contains(&g.0)).count();
    assert_eq!(flags("A/B/c/d/"), 0);
    assert_eq!(flags("A/ B/"), 2);
    assert_eq!(flags("A/B"), 1);
    // §4.7: back quotes are ignored.
    assert_eq!(flags("A/`B/``c/"), 0);
    assert_eq!(flags("A/(B/c/)d/"), 0);
}

/// In a dotted pair only the short note has the second beam.
#[test]
fn a_dotted_pair_shows_which_note_is_short() {
    let beams = |notes: &str| body("C", &format!("{notes}|")).heads().iter().map(|h| h.beams).collect::<Vec<_>>();
    assert_eq!(beams("A3/4A/4"), [1, 2]);
    assert_eq!(beams("A/4A3/4"), [2, 1]);
    assert_eq!(beams("A/A/4A/4"), [1, 2, 2]);
    // The short beam points into its group.
    for notes in ["A/4A3/4", "A3/4A/4"] {
        let score = body("C", &format!("{notes}|"));
        let edges: Vec<_> = score.0.iter().filter(|e| matches!(e, E::Path { .. })).map(E::bounds).collect();
        assert_eq!(edges.len(), 2, "{notes}");
        assert!(edges[1].x0 >= edges[0].x0 && edges[1].x1 <= edges[0].x1, "{notes}: {edges:?}");
    }
}

#[test]
fn stems_point_toward_the_middle_line_and_reach_it() {
    let heads = body("C", "C B c' [Cc']|A/c/ C/c/").heads();
    let stems: Vec<_> = heads.iter().map(|h| h.stem.unwrap()).collect();
    assert_eq!(stems[..3], [Stem::Up, Stem::Down, Stem::Down]);
    assert_eq!(stems[5..], [Stem::Down, Stem::Down, Stem::Up, Stem::Up]);
    let score = body("C", "C,,|");
    assert!(score.0.iter().any(|e| matches!(e, E::Line { x1, x2, y2, .. } if x1 == x2 && *y2 == 2.0 * SP)));
}

#[test]
fn rests_show_their_length() {
    let rests = |notes: &str| body("C", &format!("{notes}|")).glyphs().iter()
        .filter(|g| (0xE4E2..=0xE4E9).contains(&g.0)).map(|g| (g.0, g.3)).collect::<Vec<_>>();
    assert_eq!(rests("z4"), [(0xE4E3, 1.0)], "hangs from the fourth line");
    assert_eq!(rests("z2 z z/ z/4 z/8"), [(0xE4E4, 2.0), (0xE4E5, 2.0), (0xE4E6, 2.0), (0xE4E7, 2.0), (0xE4E8, 2.0)]);
    assert_eq!(rests("x4"), []);
    assert_eq!(body("C", "z3 z|").count(0xE1E7), 1);
    let many = body("C", "Z12|");
    assert_eq!(rests("Z12"), []);
    assert_eq!((many.count(0xE081), many.count(0xE082)), (1, 1), "the count reads 12");
}

/// Beside a part that plays, a long rest is written bar by bar, so either
/// bar may start a system.
#[test]
fn a_resting_part_keeps_its_barlines() {
    let tune = tune("X:1\nM:4/4\nL:1/4\nV:1\nV:2\nK:C\nV:1\nABcd|ABcd|A4|\nV:2\nZ2|A4|\n");
    let score = Score::of(&tune);
    let rests: Vec<_> = score.glyphs().iter().filter(|g| g.0 == 0xE4E3).map(|g| (g.1, g.2, g.3)).collect();
    let heads = score.heads();
    let bars: Vec<f64> = heads.iter().filter(|h| h.staff == 0 && h.pos == 2.5).map(|h| h.x).collect();
    assert_eq!(rests, [(bars[0], 1, 1.0), (bars[1], 1, 1.0)]);
    assert_eq!(systems(&tune, 200.0).len(), 3);
}

#[test]
fn tuplets_carry_their_number() {
    assert_eq!(body("C", "(3ABc|").words(), ["3"]);
    assert_eq!(body("C", "(5A/B/c/d/e/|").words(), ["5"]);
}

#[test]
fn meters_are_drawn_when_there_is_one() {
    let digits = |meter: &str| Score::of(&tune(&format!("X:1\nM:{meter}\nK:C\nA|"))).glyphs().iter()
        .filter(|g| (0xE080..=0xE08B).contains(&g.0)).map(|g| (g.0 - 0xE080, g.3)).collect::<Vec<_>>();
    let sorted = |meter: &str| {
        let mut digits = digits(meter);
        digits.sort_by(|a, b| a.partial_cmp(b).unwrap());
        digits
    };
    assert_eq!(sorted("3/4"), [(3, 1.0), (4, 3.0)]);
    assert_eq!(sorted("12/8"), [(1, 1.0), (2, 1.0), (8, 3.0)]);
    assert_eq!(digits("C"), [(10, 2.0)]);
    assert_eq!(digits("none"), []);
    assert_eq!(body("C", "A4|[M:3/4]A3|").count(0xE083), 1, "a change is announced");
}

// --- Marks ------------------------------------------------------------------

#[test]
fn decorations_draw_their_glyphs() {
    for (mark, glyph) in [
        (".", 0xE4A2), ("H", 0xE4C0), ("T", 0xE566), ("u", 0xE612), ("v", 0xE610), ("M", 0xE56D), ("P", 0xE56C),
        ("L", 0xE4A0), ("O", 0xE048), ("S", 0xE047),
        ("!>!", 0xE4A0), ("!accent!", 0xE4A0), ("!tenuto!", 0xE4A4), ("!fermata!", 0xE4C0), ("!turn!", 0xE567),
        ("!mordent!", 0xE56D), ("!uppermordent!", 0xE56C), ("!segno!", 0xE047), ("!coda!", 0xE048),
        ("!p!", 0xE520), ("!mf!", 0xE52D), ("!fff!", 0xE530),
    ] {
        assert_eq!(body("C", &format!("{mark}A4|")).count(glyph), 1, "{mark}");
    }
}

#[test]
fn marks_go_on_their_own_side_of_the_staff() {
    let pos = |mark: &str, note: &str, glyph: u32| body("C", &format!("{mark}{note}|")).glyphs().iter()
        .find(|g| g.0 == glyph).unwrap().3;
    for note in ["C,", "A", "c''"] {
        let head = body("C", &format!("{note}|")).positions()[0];
        assert!(pos("!f!", note, 0xE522) > head.max(4.0), "dynamics below {note}");
        assert!(pos("H", note, 0xE4C0) < head.min(0.0), "fermatas above {note}");
    }
    assert!(pos(".", "A", 0xE4A2) > 2.5, "staccato opposite an up stem");
    assert!(pos(".", "d", 0xE4A2) < 1.0, "staccato opposite a down stem");
}

#[test]
fn grace_notes_are_small_and_come_first() {
    let grace = |notes: &str| {
        let score = body("C", &format!("{notes}c4|"));
        let main = score.heads()[0].x;
        let small: Vec<_> = score.0.iter().filter_map(|e| match e {
            E::Glyph { codepoint: 0xE0A4, x, .. } => Some(*x),
            _ => None,
        }).collect();
        assert!(small.iter().all(|x| x + 7.0 < main), "{notes}: {small:?} before {main}");
        let slashes = score.0.iter().filter(|e| matches!(e, E::Line { x1, y1, x2, y2, .. } if x1 != x2 && y1 != y2)).count();
        (small.len(), slashes)
    };
    assert_eq!(grace("{AB}"), (2, 0));
    assert_eq!(grace("{/^A}"), (1, 1));
}

#[test]
fn ties_join_equal_pitches_and_slurs_join_groups() {
    for (notes, curves) in [
        ("A-A", 1), ("A-|A", 1), ("A-B", 0), ("A2-A2-|A4", 2), ("[Ac]-[Ac]", 2), ("[A-c]A", 1),
        ("(ABcd)", 1), ("(A(Bc)d)", 2), ("(A)", 0),
    ] {
        assert_eq!(body("C", &format!("{notes}|")).curves().len(), curves, "{notes}");
    }
    assert!(body("C", "C-C|").curves()[0].y0 > 5.0 * SP, "below low notes");
    assert!(body("C", "g-g|").curves()[0].y1 < 0.0, "above high notes");
}

#[test]
fn barlines_and_repeats_have_their_own_shapes() {
    let widths = |bar: &str| body("C", &format!("A4{bar}A4|]")).barlines().iter()
        .map(|b| b.1).collect::<Vec<_>>();
    let end = [1.0, 3.0];
    assert_eq!(widths("|"), [&[1.0][..], &end].concat());
    assert_eq!(widths("||"), [&[1.0, 1.0][..], &end].concat());
    assert_eq!(widths("|:"), [&[3.0, 1.0][..], &end].concat());
    assert_eq!(widths(":|"), [&[1.0, 3.0][..], &end].concat());
    assert_eq!(widths("::"), [&[1.0, 3.0, 1.0][..], &end].concat());
    let dots = |bar: &str| body("C", &format!("A4{bar}A4|]")).0.iter().filter(|e| matches!(e, E::Path { .. })).count();
    assert_eq!((dots("|"), dots("|:"), dots(":|"), dots("::")), (0, 2, 2, 4));
}

#[test]
fn a_tune_ends_on_one_final_bar() {
    for ending in ["", "|", "|]", "|\n"] {
        assert_eq!(body("C", &format!("A4{ending}")).barlines().iter().map(|b| b.1).collect::<Vec<_>>(), [1.0, 3.0]);
    }
    assert_eq!(body("C", "A4||").barlines().len(), 2);
}

/// §4.9: an ending lasts until the next bar that is more than a plain line.
#[test]
fn ending_brackets_cover_every_bar_of_the_ending() {
    let score = body("C", "|:A4|1 B4|c4:|2 d4|]");
    assert_eq!(score.words(), ["1", "2"]);
    let brackets: Vec<_> = score.0.iter().filter_map(|e| match e {
        E::Line { x1, y1, x2, y2, .. } if y1 == y2 && *y1 < -SP && x2 - x1 > 2.0 * SP => Some((*x1, *x2)),
        _ => None,
    }).collect();
    let heads: Vec<f64> = score.heads().iter().map(|h| h.x).collect();
    assert_eq!(brackets.len(), 2);
    assert!(brackets[0].0 < heads[1] && heads[2] < brackets[0].1 && brackets[0].1 < heads[3]);
    assert_eq!(body("C", "|:A4|[1,3-5 B4:|[2 c4|]").words(), ["1,3-5", "2"]);
}

// --- Text -------------------------------------------------------------------

fn sung(source: &str) -> Vec<(String, usize)> {
    let score = body("C", source);
    let heads = score.heads();
    score.text().iter().filter(|t| t.2 > 4.0 * SP).map(|(text, x, _)| {
        let note = heads.iter().position(|h| h.x == *x).expect("a syllable starts under a note");
        (text.to_string(), note)
    }).collect()
}

#[test]
fn lyrics_follow_the_notes_of_their_line() {
    let of = |pairs: &[(&str, usize)]| pairs.iter().map(|(t, n)| (t.to_string(), *n)).collect::<Vec<_>>();
    assert_eq!(sung("ABc|\nw:do re mi"), of(&[("do", 0), ("re", 1), ("mi", 2)]));
    assert_eq!(sung("ABcd|\nw:hel-lo * you"), of(&[("hel-", 0), ("lo", 1), ("you", 3)]));
    assert_eq!(sung("ABcd|\nw:time__ out"), of(&[("time", 0), ("out", 3)]));
    assert_eq!(sung("AB|cd|\nw:one | two of~the"), of(&[("one", 0), ("two", 2), ("of the", 3)]));
    assert_eq!(sung("AB|\ncd|\nw:se cond"), of(&[("se", 2), ("cond", 3)]), "only the line above");
    assert_eq!(sung("AB|\nW:after the tune"), []);
}

#[test]
fn verses_stack_under_the_same_notes() {
    assert_eq!(sung("AB|\nw:one two\nw:un deux").len(), 4);
    let score = body("C", "AB|\nw:one two\nw:un deux");
    let y = |word: &str| score.text().iter().find(|t| t.0 == word).unwrap().2;
    assert_eq!(y("one"), y("two"));
    assert!(y("un") > y("one") + SP);
}

#[test]
fn annotations_drop_their_placement_mark() {
    let score = body("C", "\"^rit.\"A\"_low\"A\"Am7\"A|");
    let y = |word: &str| score.text().iter().find(|t| t.0 == word).unwrap().2;
    assert!(y("rit.") < 0.0 && y("Am7") < 0.0);
    assert!(y("low") > 4.0 * SP);
}

// --- Voices -----------------------------------------------------------------

/// Models often write a hymn this way, with voices declared in the body.
#[test]
fn voices_declared_in_the_body_get_their_own_staff_and_clef() {
    let score = Score::of(&tune("X:1\nM:4/4\nL:1/4\n%%score (S A T B)\n\
        V:S clef=treble name=\"Soprano\"\n| G A B c |\nV:A clef=treble\n| E F G A |\n\
        V:T clef=bass name=\"Tenor\"\n| C D E F |\nV:B clef=bass\n| C, D, E, F, |\n"));
    assert_eq!(score.staves().len(), 4);
    let clefs: Vec<_> = (0..4).map(|s| score.glyphs().iter().find(|g| g.2 == s).unwrap().0).collect();
    assert_eq!(clefs, [0xE050, 0xE050, 0xE062, 0xE062]);
    let first: Vec<_> = (0..4).map(|s| score.heads().iter().find(|h| h.staff == s).unwrap().pos).collect();
    assert_eq!(first, [3.0, 4.0, -1.0, 2.5]);
}

#[test]
fn overlaid_voices_share_the_bar() {
    let heads = body("C", "cdef & A4|g4|").heads();
    assert_eq!(heads.iter().filter(|h| h.x == heads[0].x).count(), 2, "both layers start together");
    assert_eq!(heads.iter().find(|h| h.glyph == 0xE0A3 || h.pos == 2.5).unwrap().x, heads[0].x);
    assert_eq!(heads[1].stem.or(heads[0].stem), Some(Stem::Up));
}

// --- Playback staff ---------------------------------------------------------

#[test]
fn a_timed_staff_places_notes_where_midi_plays_them() {
    for source in [
        "X:1\nM:4/4\nL:1/4\nK:C clef=bass\nC,2 z2 | D,4 |",
        "X:1\nM:4/4\nL:1/8\nK:D\nCD EF GA Bc | {ga}d8 |",
        "X:1\nM:4/4\nL:1/4\nK:C\n|:CD:|",
        "X:1\nM:4/4\nL:1/4\nK:C\n|:CD|1E:|2F|",
        "X:1\nM:3/4\nL:1/4\nK:C\nC3|Z2|[L:1/8](3CDE F4|[K:G]G6|",
    ] {
        let tune = tune(source);
        let midi = kaijutsu_abc::MidiParams::default();
        let events = kaijutsu_abc::midi::events(&tune, &midi);
        let beat = |e: &kaijutsu_abc::midi::MidiEvent| f64::from(e.tick) / f64::from(midi.ticks_per_beat);
        let staff = engrave_timed_staff(&tune, &tune.voices[0], SP, 100.0);
        let drawn: Vec<_> = staff.music.iter().filter_map(|e| match e {
            E::Glyph { codepoint: 0xE0A2..=0xE0A4, x, scale, .. } if *scale > 0.039 => Some(x / 100.0),
            _ => None,
        }).collect();
        for x in &drawn {
            assert!(events.iter().any(|e| (beat(e) - x).abs() < 0.26), "{source}: nothing plays at {x}");
        }
        assert!((staff.duration_beats - events.iter().map(beat).fold(0.0, f64::max)).abs() < 0.01, "{source}");
        assert!(staff.signature.iter().any(|e| matches!(e, E::Glyph { codepoint: 0xE050 | 0xE062, .. })));
    }
}

// --- SVG --------------------------------------------------------------------

#[test]
fn svg_text_and_color_cannot_break_the_document() {
    let mut tune = tune("X:1\nT:A<B & \"C\"\nK:C\nA|");
    tune.header.title.push('\u{1}');
    let options = kaijutsu_abc::engrave::EngravingOptions { color: "\"/><x".into(), ..Default::default() };
    let document = engrave_to_svg(&tune, &options);
    assert!(document.contains("A&lt;B &amp; &quot;C&quot;</text>"));
    assert!(!document.contains("<x"));
}

#[test]
fn svg_draws_one_shape_for_each_mark() {
    let score = body("Bb", "\"Bb\"^^F3/2(A/|_B2-)B2|");
    let document = svg::to_svg(&score.0, 5.0, "#123456");
    let shapes = ["<path", "<line", "<text"].iter().map(|s| document.matches(s).count()).sum::<usize>();
    assert_eq!(shapes, score.0.len());
    assert_eq!(document.matches("#123456").count(), score.0.len());
}

// --- Systems ----------------------------------------------------------------

/// Repeats, ties, slurs and endings may all cross a system break.
#[test]
fn marks_that_cross_a_break_are_drawn_on_both_sides() {
    let tune = tune("X:1\nM:4/4\nL:1/4\nK:C\n(ABcd|ABcd)|:ABcA-|ABcd|1ABcd|ABcd:|2ABcd|]\n");
    let systems = systems(&tune, 200.0);
    assert_eq!(systems.len(), 7, "one bar on each");
    let curves: Vec<_> = systems.iter().map(|s| s.curves().len()).collect();
    assert_eq!(curves, [1, 1, 1, 1, 0, 0, 0]);
    // The repeat opens the third system, and the second ends on a plain bar.
    assert_eq!(systems[1].barlines().iter().map(|b| b.1).collect::<Vec<_>>(), [1.0]);
    assert_eq!(systems[2].barlines().iter().map(|b| b.1).collect::<Vec<_>>(), [3.0, 1.0, 1.0]);
    assert_eq!(systems.iter().map(|s| s.words().join("")).collect::<Vec<_>>(), ["", "", "", "", "1", "", "2"]);
    let bracket = |s: &Score| s.0.iter().any(|e| matches!(e, E::Line { y1, y2, x1, x2, .. } if y1 == y2 && *y1 < -SP && x2 - x1 > 50.0));
    assert_eq!(systems.iter().map(bracket).collect::<Vec<_>>(), [false, false, false, false, true, true, true]);
}

#[test]
fn a_new_system_repeats_the_current_clef_and_key() {
    let tune = tune("X:1\nM:4/4\nL:1/4\nK:C\nABcd|[K:F clef=bass][M:3/4]A,B,C|A,B,C|\n");
    let systems = systems(&tune, 200.0);
    assert_eq!(systems.len(), 3);
    for system in &systems[1..] {
        let glyphs: Vec<_> = system.glyphs().iter().take(2).map(|g| (g.0, g.3)).collect();
        assert_eq!(glyphs, [(0xE062, 1.0), (FLAT, 3.0)]);
    }
    let threes: Vec<_> = systems.iter().map(|s| s.count(0xE083)).collect();
    assert_eq!(threes, [0, 1, 0], "the meter is announced once");
}

#[test]
fn a_long_title_wraps_to_the_page() {
    let tune = tune("X:1\nT:A very long title for such a very small page to show\nK:C\nA|\n");
    let systems = systems(&tune, 250.0);
    assert!(systems[0].words().len() > 1);
    assert_eq!(systems[0].words().iter().rev().copied().collect::<Vec<_>>().join(" "),
        "A very long title for such a very small page to show");
}

// --- Shapes that models write -----------------------------------------------

fn bar_widths(score: &Score) -> Vec<f64> {
    score.barlines().iter().map(|b| b.1).collect()
}

/// A source line may open with a barline that repeats the last one.
#[test]
fn neighbouring_barlines_merge_into_one() {
    assert_eq!(bar_widths(&body("C", "A4|\n|B4|")), [1.0, 1.0, 3.0]);
    assert_eq!(bar_widths(&body("C", "A4|\n|:B4:|")), [3.0, 1.0, 1.0, 3.0]);
    assert_eq!(bar_widths(&body("C", "|:A4:|\n|:B4:|")), bar_widths(&body("C", "|:A4::B4:|")));
    assert_eq!(bar_widths(&body("C", "A4|\n|]")), [1.0, 3.0]);
    assert_eq!(bar_widths(&body("C", "A4|\n||")), [1.0, 1.0]);
}

#[test]
fn a_repeat_sign_stands_only_where_a_repeat_ends() {
    // Thick strokes: the opening repeat, one per `:|`, and the final bar.
    let thick = |abc: &str| bar_widths(&body("C", abc)).iter().filter(|w| **w == 3.0).count();
    assert_eq!(thick("|:A4|1 B4:|2 c4|]"), 3);
    assert_eq!(thick("|:A4|[1 B4:|[2 c4|]"), 3);
    assert_eq!(thick("|:A4|1 B4:|2 c4:|3 d4|]"), 4);
    assert_eq!(body("C", "|:A4|[1 B4:|[2 c4|]").words(), ["1", "2"]);
}

#[test]
fn a_closing_rest_still_ends_the_tune() {
    assert_eq!(bar_widths(&body("C", "A4|Z12|")), [1.0, 1.0, 3.0]);
}

/// A change written before a barline belongs to the note after it.
#[test]
fn changes_wait_for_the_next_note() {
    let threes = |abc: &str| body("C", abc).glyphs().iter().filter(|g| g.0 == 0xE083).count();
    assert_eq!(threes("[M:3/4]|:A3|"), 1);
    assert_eq!(body("C", "[M:3/4]|:A3|").count(0xE084), 1, "no 4/4 beside the 3/4");
    let tune = tune("X:1\nM:4/4\nL:1/4\nK:C\nA4[K:G][M:3/4]|B3|\n");
    let systems = systems(&tune, 200.0);
    let shown: Vec<_> = systems.iter().map(|s| (s.count(SHARP), s.count(0xE083))).collect();
    assert_eq!(shown, [(0, 0), (1, 1)]);
}

#[test]
fn tuplets_may_nest_and_cross_a_barline() {
    let score = body("C", "(3A(3BcdE F|");
    let heads = score.heads();
    assert_eq!(heads.len(), 6);
    let tune = tune("X:1\nM:4/4\nL:1/4\nV:1\nV:2\nK:C\nV:1\n(3A(3:2:3B/c/d/e f|\nV:2\n(3ABc f|\n");
    let score = Score::of(&tune);
    let xs = |staff: usize| score.heads().iter().filter(|h| h.staff == staff).map(|h| h.x).collect::<Vec<_>>();
    // e is the third part of the triplet and f follows it in both voices.
    assert_eq!(xs(0)[4..], xs(1)[2..]);
    for width in [30.0, 200.0] {
        systems(&crate::score::tune("X:1\nM:4/4\nL:1/4\nK:C\n(3A|BCDEFGAB|\n"), width);
    }
}

/// `(3(ABc)` is as common as `((3ABc)`.
#[test]
fn a_slur_may_open_inside_a_tuplet() {
    for notes in ["((3ABc)d", "(3(ABc)d", "(3(ABc)", "(3:2:3(ABc)"] {
        let score = body("C", &format!("{notes}|"));
        assert_eq!((score.words(), score.curves().len()), (vec!["3"], 1), "{notes}");
    }
    let end = |notes: &str| kaijutsu_abc::midi::events(&tune(&format!("X:1\nL:1/4\nK:C\n{notes}|\n")), &Default::default())
        .iter().map(|e| e.tick).max();
    assert_eq!(end("(3(ABc)d"), end("(3ABcd"));
}

#[test]
fn a_slur_keeps_its_side_across_a_break() {
    let tune = tune("X:1\nM:4/4\nL:1/4\nK:C\n(c'd'e'f'|C,D,E,F,)|\n");
    let systems = systems(&tune, 200.0);
    assert_eq!(systems.len(), 2);
    for system in &systems {
        let curve = system.curves()[0];
        let heads = system.heads();
        let top = heads.iter().map(|h| h.pos * SP).fold(f64::INFINITY, f64::min);
        assert!(curve.y0 < top, "{curve:?} starts above {top}");
        assert!(curve.width() > 1.5 * SP, "{curve:?} is wide enough to see");
    }
}

#[test]
fn a_tie_over_a_clef_change_joins_both_heads() {
    let curve = body("C", "C4-|[K:bass]C4|").curves()[0];
    assert!(curve.y0 < 0.0 && curve.y1 > 4.0 * SP, "{curve:?}");
}

#[test]
fn explicit_key_accidentals_are_drawn() {
    assert_eq!(signature("C exp ^f"), [(SHARP, 0.0)]);
    assert_eq!(signature("D =c"), [(SHARP, 0.0)]);
    assert_eq!(signature("Hp").len(), 2);
    assert_eq!(signature("G _b clef=bass"), [(SHARP, 1.0), (FLAT, 3.0)]);
}

/// The page and playback agree on which fields change the key.
#[test]
fn an_inline_key_field_means_the_same_on_the_page_and_in_playback() {
    for (field, sharp) in [("K:none", false), ("K:g", true), ("K:Bass", true), ("K:clef=bass", true), ("K:C", false)] {
        let source = format!("X:1\nM:4/4\nL:1/4\nK:G\nG4|[{field}]F4|\n");
        let tune = tune(&source);
        let systems = systems(&tune, 200.0);
        assert_eq!(systems[1].count(SHARP), usize::from(sharp), "{field} on the page");
        let played = kaijutsu_abc::midi::events(&tune, &Default::default()).iter()
            .filter(|e| e.data[0] & 0xF0 == 0x90).last().unwrap().data[1];
        assert_eq!(played, if sharp { 66 } else { 65 }, "{field} in playback");
    }
}

#[test]
fn an_empty_chord_draws_nothing() {
    let score = body("C", "[]A3|");
    assert!(!score.0.iter().any(|e| matches!(e, E::Line { x1, x2, width, .. } if x1 == x2 && *width == 0.8 && *x1 < score.heads()[0].x)));
}

#[test]
fn grace_notes_keep_their_accidentals_apart() {
    let score = body("C", "{A^B}{^c}c4|");
    let small: Vec<_> = score.0.iter().filter(|e| matches!(e, E::Glyph { codepoint: 0xE0A4 | SHARP, .. })).map(E::bounds).collect();
    assert_eq!(small.len(), 5);
    for (i, a) in small.iter().enumerate() {
        for b in &small[i + 1..] {
            assert!(a.intersect(*b).area() < 1.0, "{a:?} {b:?}");
        }
    }
}

// --- What a player needs besides the notes ----------------------------------

#[test]
fn tempo_is_shown_where_it_applies() {
    let score = Score::of(&tune("X:1\nQ:\"Slow swing\" 1/4=72\nM:4/4\nL:1/4\nK:C\nABcd|\nQ:3/8=100\nABcd|\n"));
    assert_eq!(score.words(), ["Slow swing", "= 72", "= 100"]);
    let (quarter, dot) = (0xECA5, 0xECB7);
    let mark = |glyph: u32| score.0.iter().filter(|e| matches!(e, E::Glyph { codepoint, .. } if *codepoint == glyph)).count();
    assert_eq!((mark(quarter), mark(dot)), (2, 1), "the second beat is a dotted quarter");
    let x = |word: &str| score.text().iter().find(|t| t.0 == word).unwrap().1;
    let heads = score.heads();
    assert!(x("= 72") < heads[3].x && x("= 100") > heads[3].x);
    assert_eq!(Score::of(&tune("X:1\nQ:\"Freely\"\nK:C\nA|\n")).words(), ["Freely"], "no number was written");
}

#[test]
fn systems_after_the_first_are_numbered_by_bar() {
    let numbers = |abc: &str| systems(&tune(abc), 200.0).iter().map(|s| s.bar_number()).collect::<Vec<_>>();
    let full = "X:1\nM:4/4\nL:1/4\nK:C\n";
    assert_eq!(numbers(&format!("{full}ABcd|ABcd|ABcd|\n")), [None, Some(2), Some(3)]);
    // A pickup is not bar 1.
    assert_eq!(numbers(&format!("{full}A|ABcd|ABcd|\n")), [None, Some(1), Some(2)]);
}

#[test]
fn rehearsal_marks_stand_over_their_bar_once() {
    let score = Score::of(&tune("X:1\nM:4/4\nL:1/4\nV:1\nV:2\nK:C\nV:1\nP:A\nABcd|\nP:B\nABcd|\nV:2\nP:A\nABcd|\nP:B\nABcd|\n"));
    let marks: Vec<_> = score.text().into_iter().filter(|t| ["A", "B"].contains(&t.0)).collect();
    assert_eq!(marks.iter().map(|m| m.0).collect::<Vec<_>>(), ["A", "B"]);
    assert!(marks[0].1 < marks[1].1 && marks.iter().all(|m| m.2 < 0.0));
}

#[test]
fn hairpins_open_and_close_below_the_staff() {
    // Each hairpin is two lines that meet at one end.
    let wedges = |score: &Score| -> Vec<bool> {
        let slants: Vec<_> = score.0.iter().filter_map(|e| match e {
            E::Line { x1, y1, x2, y2, .. } if x1 != x2 && y1 != y2 => Some((*x1, *y1, *x2, *y2)),
            _ => None,
        }).collect();
        assert!(slants.iter().all(|s| s.1 > 4.0 * SP), "below the staff");
        slants.chunks(2).map(|pair| (pair[0].1 - pair[1].1).abs() < (pair[0].3 - pair[1].3).abs()).collect()
    };
    assert_eq!(wedges(&body("C", "!p!!<(!ABcd!<)!|!f!!>(!dcBA!>)!|")), [true, false]);
    assert_eq!(wedges(&body("C", "!crescendo(!ABcd!crescendo)!|")), [true]);
    // One that is never closed is not drawn, and one over a break is drawn on both sides.
    assert_eq!(wedges(&body("C", "!<(!ABcd|")), []);
    let long = tune("X:1\nM:4/4\nL:1/4\nK:C\n!<(!ABcd|ABcd!<)!|\n");
    assert_eq!(systems(&long, 200.0).iter().map(|s| wedges(s).len()).collect::<Vec<_>>(), [1, 1]);
}

#[test]
fn dynamics_and_hairpins_share_a_line() {
    let score = body("C", "!p!C,,2 !f!c2|");
    let y: Vec<_> = score.glyphs().iter().filter(|g| [0xE520, 0xE522].contains(&g.0)).map(|g| g.3).collect();
    assert_eq!(y.len(), 2);
    assert_eq!(y[0], y[1]);
    for (mark, glyph) in [("sfz", 0xE539), ("pppp", 0xE529), ("ffff", 0xE531)] {
        assert_eq!(body("C", &format!("!{mark}!A4|")).count(glyph), 1, "{mark}");
    }
}

#[test]
fn directions_on_a_barline_stay_on_it() {
    let score = body("C", "ABcd!segno!|:ABcd!D.C.alfine!|]");
    let bars = score.barlines();
    let segno = score.glyphs().iter().find(|g| g.0 == 0xE047).unwrap().1;
    assert!((segno - bars[0].0).abs() < 2.0 * SP);
    let words = score.text();
    assert_eq!(words.iter().map(|t| t.0).collect::<Vec<_>>(), ["D.C. al Fine"]);
    let end = score.0.iter().filter(|e| matches!(e, E::Text { .. })).map(|e| e.bounds().x1).fold(0.0, f64::max);
    assert!(words[0].1 > score.heads()[4].x && end <= bars.last().unwrap().0 + 3.0, "right-aligned to the bar");
}

/// Trombone positions and brass or string fingerings.
#[test]
fn fingerings_stand_over_their_notes() {
    let score = body("Bb clef=bass", "!1!B, !4!D !6!F, !+!B,|");
    let heads = score.heads();
    for (i, text) in ["1", "4", "6", "+"].iter().enumerate() {
        let (_, x, y) = *score.text().iter().find(|t| t.0 == *text).unwrap();
        assert!((x - heads[i].x).abs() < SP && y < 0.0, "{text}");
    }
}

#[test]
fn a_glissando_joins_two_heads() {
    let score = body("C", "!~(!C2 !~)!c2|");
    let heads = score.heads();
    let line = score.0.iter().find_map(|e| match e {
        E::Line { x1, y1, x2, y2, .. } if x1 != x2 && y1 != y2 => Some((*x1, *y1, *x2, *y2)),
        _ => None,
    }).unwrap();
    assert!(line.0 > heads[0].x && line.2 < heads[1].x);
    assert!(line.1 > line.3, "it rises");
}

#[test]
fn parts_and_composer_are_named_once() {
    let source = "X:1\nT:Duo\nC:A. Composer\nM:4/4\nL:1/4\nV:1 name=\"Trombone 1\"\nV:2 name=\"Trombone 2\"\nK:C\nV:1\nABcd|ABcd|\nV:2\nABcd|ABcd|\n";
    let systems = systems(&tune(source), 260.0);
    assert_eq!(systems.len(), 2);
    let mut first = systems[0].words();
    first.sort();
    assert_eq!(first, ["A. Composer", "Duo", "Trombone 1", "Trombone 2"]);
    assert_eq!(systems[1].words(), Vec::<&str>::new());
}

#[test]
fn a_glissando_over_a_break_shows_on_both_systems() {
    let long = tune("X:1\nM:4/4\nL:1/4\nK:C\nCDE!~(!F|!~)!cdef|\n");
    let slanted = |s: &Score| s.0.iter().filter(|e| matches!(e, E::Line { x1, y1, x2, y2, .. } if x1 != x2 && y1 != y2)).count();
    assert_eq!(systems(&long, 200.0).iter().map(slanted).collect::<Vec<_>>(), [1, 1]);
}

#[test]
fn a_dynamic_inside_a_hairpin_interrupts_it() {
    let score = body("C", "!<(!A!mf!BcB!<)!|");
    let heads = score.heads();
    let slants: Vec<_> = score.0.iter().filter_map(|e| match e {
        E::Line { x1, y1, x2, y2, .. } if x1 != x2 && y1 != y2 => Some((*x1, *x2)),
        _ => None,
    }).collect();
    assert!(slants.iter().any(|s| s.0 < heads[1].x && s.1 < heads[1].x + SP), "before the mf");
    assert!(slants.iter().any(|s| s.0 > heads[1].x && s.1 >= heads[3].x), "and on to the last note");
}

#[test]
fn tempo_words_may_follow_the_number() {
    for (field, words) in [("3/8=50 \"Slowly\"", ["Slowly", "= 50"]), ("120 \"Fast\"", ["Fast", "= 120"])] {
        assert_eq!(Score::of(&tune(&format!("X:1\nQ:{field}\nK:C\nA|\n"))).words(), words);
    }
}

#[test]
fn a_pickup_is_judged_by_the_meter_in_force() {
    let second = |abc: &str| systems(&tune(abc), 200.0)[1].bar_number();
    let head = "X:1\nM:4/4\nL:1/4\nK:C\n";
    assert_eq!(second(&format!("{head}M:3/4\nABc|def|ABc|def|\n")), Some(2), "a full bar of 3/4");
    assert_eq!(second("X:1\nM:none\nL:1/4\nK:C\nABc|defg|ABcd|\n"), Some(2), "free time has no pickup");
    assert_eq!(second(&format!("{head}A2&c2|ABcd|ABcd|\n")), Some(1), "layers sound together");
}

#[test]
fn a_sign_moves_with_its_repeat_to_the_next_system() {
    let long = tune("X:1\nM:4/4\nL:1/4\nK:C\nABcd|!segno!|:EFGA|\n");
    assert_eq!(systems(&long, 200.0).iter().map(|s| s.count(0xE047)).collect::<Vec<_>>(), [0, 1]);
    assert_eq!(Score::of(&long).count(0xE047), 1);
}

#[test]
fn directions_stay_on_the_page_and_survive_a_missing_barline() {
    let score = body("C", "ABc!D.C.alfine!d|]");
    let right = |wanted: bool| score.0.iter().filter(|e| matches!(e, E::Text { .. }) == wanted).map(|e| e.bounds().x1).fold(0.0, f64::max);
    assert!(right(true) <= right(false) + 0.1);
    assert_eq!(body("C", "ABcd!fermata!").count(0xE4C0), 1);
    assert_eq!(body("C", "ABcd!D.C.!").words(), ["D.C."]);
}
