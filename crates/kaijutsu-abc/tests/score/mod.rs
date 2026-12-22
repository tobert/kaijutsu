//! Reads notation back from engraved marks, the way a musician would: by
//! where each mark sits on its staff. Tests can then say what a score must
//! show, and stay quiet when only its spacing changes.

use kaijutsu_abc::engrave::{EngravingElement as E, EngravingOptions, layout};
use kaijutsu_abc::{Tune, parse};
use kurbo::{PathEl, Rect};

pub const SP: f64 = 10.0;

pub fn tune(abc: &str) -> Tune {
    let mut parsed = parse(abc);
    assert!(!parsed.has_errors(), "{:?}\n{abc}", parsed.errors().collect::<Vec<_>>());
    parsed.value.remove(0)
}

/// Engrave a body in 4/4 with quarter notes as the unit.
pub fn body(key: &str, body: &str) -> Score {
    Score::of(&tune(&format!("X:1\nM:4/4\nL:1/4\nK:{key}\n{body}\n")))
}

pub fn systems(tune: &Tune, width: f64) -> Vec<Score> {
    layout::engrave_systems(tune, &options(), width).into_iter().map(Score).collect()
}

pub fn options() -> EngravingOptions {
    EngravingOptions { staff_spacing: SP, margin: 0.0, ..Default::default() }
}

pub struct Score(pub Vec<E>);

/// A notehead with everything that gives it pitch and rhythm.
#[derive(Debug, Clone)]
pub struct Head {
    pub x: f64,
    /// Staff spaces below the top line of its staff.
    pub pos: f64,
    pub staff: usize,
    pub glyph: u32,
    pub accidental: Option<u32>,
    pub dots: usize,
    /// Flags or beams at the end of the stem.
    pub beams: usize,
    pub stem: Option<Stem>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stem { Up, Down }

const HEADS: [u32; 7] = [0xE0A0, 0xE0A2, 0xE0A3, 0xE0A4, 0xE0A7, 0xE0A8, 0xE0A9];

fn is_bar_number((text, x, _): &(&str, f64, f64)) -> bool {
    *x == 0.0 && text.parse::<u32>().is_ok()
}

impl Score {
    pub fn of(tune: &Tune) -> Self {
        Score(layout::engrave(tune, &options()))
    }

    /// Top line of each staff.
    pub fn staves(&self) -> Vec<f64> {
        let lines: Vec<f64> = self.0.iter().filter_map(|e| match e {
            E::Line { x1, y1, x2, y2, .. } if *x1 == 0.0 && y1 == y2 && *x2 > SP => Some(*y1),
            _ => None,
        }).collect();
        assert_eq!(lines.len() % 5, 0, "staves have five lines");
        lines.chunks(5).map(|c| c[0]).collect()
    }

    /// Glyphs at full size as `(codepoint, x, staff, position)`, by x.
    pub fn glyphs(&self) -> Vec<(u32, f64, usize, f64)> {
        let staves = self.staves();
        let mut out: Vec<_> = self.0.iter().filter_map(|e| match e {
            E::Glyph { codepoint, x, y, scale } if *scale > SP * 0.0039 => {
                let near = |top: &f64| (y - (top + 2.0 * SP)).abs();
                let staff = (0..staves.len()).min_by(|a, b| near(&staves[*a]).total_cmp(&near(&staves[*b])))?;
                Some((*codepoint, *x, staff, (y - staves[staff]) / SP))
            }
            _ => None,
        }).collect();
        out.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.3.total_cmp(&b.3)));
        out
    }

    pub fn count(&self, codepoint: u32) -> usize {
        self.glyphs().iter().filter(|g| g.0 == codepoint).count()
    }

    pub fn text(&self) -> Vec<(&str, f64, f64)> {
        self.0.iter().filter_map(|e| match e {
            E::Text { content, x, y, .. } => Some((content.as_str(), *x, *y)),
            _ => None,
        }).collect()
    }

    /// All text but the bar number.
    pub fn words(&self) -> Vec<&str> {
        self.text().into_iter().filter(|t| !is_bar_number(t)).map(|t| t.0).collect()
    }

    /// The number over the clef.
    pub fn bar_number(&self) -> Option<u32> {
        self.text().iter().find(|t| is_bar_number(t)).map(|t| t.0.parse().unwrap())
    }

    /// Ties and slurs, as boxes.
    pub fn curves(&self) -> Vec<Rect> {
        self.0.iter().filter(|e| matches!(e, E::Path { path }
            if path.elements().iter().any(|el| matches!(el, PathEl::QuadTo(..))))).map(E::bounds).collect()
    }

    /// Beams, as `(left, right, y at x)`.
    fn beams(&self) -> Vec<(f64, f64, Rect)> {
        self.0.iter().filter(|e| matches!(e, E::Path { path }
            if path.elements().iter().all(|el| matches!(el, PathEl::MoveTo(_) | PathEl::LineTo(_) | PathEl::ClosePath))))
            .map(|e| { let b = e.bounds(); (b.x0, b.x1, b) }).collect()
    }

    /// Barlines as `(x, width)`, of the first staff.
    pub fn barlines(&self) -> Vec<(f64, f64)> {
        self.0.iter().filter_map(|e| match e {
            E::Line { x1, y1, x2, y2, width } if x1 == x2 && *y1 == 0.0 && *y2 == 4.0 * SP => Some((*x1, *width)),
            _ => None,
        }).collect()
    }

    pub fn heads(&self) -> Vec<Head> {
        let (glyphs, staves, beams) = (self.glyphs(), self.staves(), self.beams());
        let stems: Vec<(f64, f64, f64)> = self.0.iter().filter_map(|e| match e {
            E::Line { x1, y1, x2, y2, width } if x1 == x2 && (*width - 0.08 * SP).abs() < 1e-9 => Some((*x1, *y1, *y2)),
            _ => None,
        }).collect();
        glyphs.iter().filter(|g| HEADS.contains(&g.0)).map(|&(glyph, x, staff, pos)| {
            let y = staves[staff] + pos * SP;
            let width = 1.2 * SP;
            let stem = stems.iter().find(|(sx, y0, y1)| *sx > x - 0.1 && *sx < x + width
                && y >= y0.min(*y1) - 0.1 && y <= y0.max(*y1) + 0.1);
            let beams = stem.map_or(0, |(sx, _, end)| {
                let flags = glyphs.iter().filter(|g| (0xE240..=0xE247).contains(&g.0) && (g.1 - sx).abs() < 1.0)
                    .map(|g| ((g.0 - 0xE240) / 2 + 1) as usize).sum::<usize>();
                flags + beams.iter().filter(|(x0, x1, b)| *sx > x0 - 0.1 && *sx < x1 + 0.1
                    && b.y0 < end + 3.0 * SP && b.y1 > end - 3.0 * SP).count()
            });
            Head {
                x, pos, staff, glyph, beams,
                accidental: glyphs.iter().filter(|g| (0xE260..=0xE264).contains(&g.0) && g.2 == staff
                    && g.3 == pos && g.1 < x && g.1 > x - 4.0 * SP)
                    .max_by(|a, b| a.1.total_cmp(&b.1)).map(|g| g.0),
                dots: glyphs.iter().filter(|g| g.0 == 0xE1E7 && g.2 == staff && (g.3 - pos).abs() <= 0.5
                    && g.1 > x && g.1 < x + 4.0 * SP).count(),
                stem: stem.map(|(_, start, end)| if end < start { Stem::Up } else { Stem::Down }),
            }
        }).collect()
    }

    /// Written length of each head, in whole notes.
    pub fn lengths(&self) -> Vec<f64> {
        self.heads().iter().map(|h| {
            let plain = match h.glyph {
                0xE0A0 => 2.0,
                0xE0A2 | 0xE0A7 => 1.0,
                0xE0A3 | 0xE0A8 => 0.5,
                _ => 0.25 / f64::from(1u32 << h.beams),
            };
            assert_eq!(h.stem.is_some(), plain < 1.0, "a note shorter than a whole has a stem: {h:?}");
            plain * (2.0 - 0.5f64.powi(h.dots as i32))
        }).collect()
    }

    pub fn positions(&self) -> Vec<f64> {
        self.heads().iter().map(|h| h.pos).collect()
    }
}
