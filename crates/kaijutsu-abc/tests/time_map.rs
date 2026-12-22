//! The page knows when each spot on it sounds.

use kaijutsu_abc::engrave::{EngravingOptions, layout::{Layout, lay_out}};

const SP: f64 = 10.0;

fn page(abc: &str, width: f64) -> Layout {
    let options = EngravingOptions { staff_spacing: SP, margin: 0.0, ..Default::default() };
    lay_out(&kaijutsu_abc::parse(abc).value[0], &options, width)
}

const DUET: &str = "X:1\nM:4/4\nL:1/4\nV:1\nV:2\nK:C\nV:1\nABcd|e4|ABcd|e4|\nV:2\nC4|CDEF|C4|C/D/E/F/ G2|\n";

fn heads(marks: &[kaijutsu_abc::engrave::EngravingElement]) -> Vec<f64> {
    use kaijutsu_abc::engrave::EngravingElement as E;
    let mut xs: Vec<f64> = marks.iter().filter_map(|m| match m {
        E::Glyph { codepoint: 0xE0A2..=0xE0A4, x, .. } => Some(*x),
        _ => None,
    }).collect();
    xs.sort_by(f64::total_cmp);
    xs.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    xs
}

#[test]
fn every_note_is_at_its_beat() {
    let page = page(DUET, 260.0);
    assert!(page.systems.len() > 1);
    for system in &page.systems {
        for x in heads(&system.marks) {
            let beat = system.beat_at(x);
            assert!((system.x_at(beat).unwrap() - x).abs() < 1e-6);
            assert!((beat * 2.0).fract().abs() < 1e-9, "a note between beats: {beat}");
        }
    }
    assert_eq!(page.systems[0].beat_at(heads(&page.systems[0].marks)[1]), 1.0);
}

/// Each beat is on one system, and the cursor never moves back.
#[test]
fn the_cursor_crosses_the_whole_score_at_any_width() {
    for width in [150.0, 260.0, 700.0, 5000.0] {
        let page = page(DUET, width);
        let mut last = (0, 0.0);
        for step in 0..16 * 8 {
            let beat = f64::from(step) / 8.0;
            let on: Vec<_> = page.systems.iter().enumerate().filter_map(|(i, s)| s.x_at(beat).map(|x| (i, x))).collect();
            assert_eq!(on.len(), 1, "beat {beat} at width {width}");
            assert!(on[0].0 > last.0 || on[0].0 == last.0 && on[0].1 >= last.1, "beat {beat} at width {width}");
            last = on[0];
        }
        assert!(page.systems.iter().all(|s| s.x_at(16.0).is_none() && s.x_at(-1.0).is_none()));
    }
}

#[test]
fn beats_and_printed_bars_convert_both_ways() {
    let page = page("X:1\nM:4/4\nL:1/4\nK:C\nG|ABcd|[M:3/4]ABc|Z2|A3|\n", 5000.0);
    let starts: Vec<_> = page.bars.iter().map(|b| (b.number, b.start, b.length)).collect();
    assert_eq!(starts, [(0, 0.0, 1.0), (1, 1.0, 4.0), (2, 5.0, 3.0), (3, 8.0, 3.0), (4, 11.0, 3.0), (5, 14.0, 3.0)]);
    assert_eq!(page.bar_at(6.5), Some((2, 2.5)));
    assert_eq!(page.bar_at(12.0), Some((4, 2.0)), "inside a rest of several bars");
    assert_eq!(page.bar_at(17.0), None);
}

#[test]
fn staves_are_where_they_are_drawn() {
    use kaijutsu_abc::engrave::EngravingElement as E;
    for system in page(DUET, 260.0).systems {
        assert_eq!(system.staves.len(), 2);
        for top in system.staves {
            for line in 0..5 {
                let y = top + f64::from(line) * SP;
                assert!(system.marks.iter().any(|m| matches!(m, E::Line { x1, y1, y2, .. } if *x1 == 0.0 && y1 == y2 && (y1 - y).abs() < 1e-6)));
            }
        }
    }
}
