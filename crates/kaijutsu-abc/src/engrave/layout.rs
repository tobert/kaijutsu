//! Entry points of the layout.

use super::draw::{Page, Pen, draw_opening, draw_page, draw_voice};
use super::ir::{EngravingElement, EngravingOptions};
use super::plan::{Direction, Mark, Reading, VoicePlan, read_voice};
use super::space::Spacing;
use crate::ast::{Meter, Tune, Voice};

fn read(tune: &Tune) -> Vec<VoicePlan<'_>> {
    let reading = if tune.voices.len() > 1 { Reading::Part } else { Reading::Page };
    let mut plans: Vec<_> = tune.voices.iter()
        .map(|voice| read_voice(&tune.header, voice, &voice.elements, reading)).collect();
    // A tempo or section letter written in several voices is shown once.
    let mut seen = Vec::new();
    for item in plans.iter_mut().flat_map(|plan| &mut plan.items) {
        item.directions.retain(|direction| {
            if !matches!(direction, Direction::Tempo(_) | Direction::Rehearsal(_)) { return true; }
            let mark = (item.key.measure, direction.clone());
            let new = !seen.contains(&mark);
            if new { seen.push(mark); }
            new
        });
    }
    plans
}

/// A score laid out in systems.
pub struct Layout {
    pub systems: Vec<EngravedSystem>,
    pub bars: Vec<BarTime>,
}

/// One system, and where its music is.
pub struct EngravedSystem {
    pub marks: Vec<EngravingElement>,
    /// The y of each staff's top line. Its other lines follow at the staff
    /// spacing.
    pub staves: Vec<f64>,
    /// Beat and x of each moment something starts, then of the system's end.
    points: Vec<(f64, f64)>,
}

/// When a bar sounds. Beats are quarter notes from the start of the tune as
/// written, so a repeated bar has one time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarTime {
    /// The number printed on the page. A pickup is bar 0.
    pub number: usize,
    pub start: f64,
    pub length: f64,
}

impl Layout {
    /// The bar number that sounds at `beat`, and the beat within it from 1.
    pub fn bar_at(&self, beat: f64) -> Option<(usize, f64)> {
        let bar = self.bars.iter().rev().find(|bar| bar.start <= beat)?;
        (beat < bar.start + bar.length).then_some((bar.number, beat - bar.start + 1.0))
    }
}

impl EngravedSystem {
    /// Where a cursor stands at `beat`, or `None` when another system has it.
    pub fn x_at(&self, beat: f64) -> Option<f64> {
        let next = self.points.partition_point(|point| point.0 <= beat);
        let (from, to) = (self.points.get(next.checked_sub(1)?)?, self.points.get(next)?);
        Some(from.1 + (to.1 - from.1) * (beat - from.0) / (to.0 - from.0))
    }

    /// The beat at `x`. Outside the music it is the nearer end.
    pub fn beat_at(&self, x: f64) -> f64 {
        let next = self.points.partition_point(|point| point.1 <= x);
        match (next.checked_sub(1).and_then(|i| self.points.get(i)), self.points.get(next)) {
            (Some(from), Some(to)) => from.0 + (to.0 - from.0) * (x - from.1) / (to.1 - from.1),
            (Some(only), None) | (None, Some(only)) => only.0,
            (None, None) => 0.0,
        }
    }
}

/// The time of each measure.
fn bar_times(plans: &[VoicePlan<'_>], measures: usize) -> Vec<BarTime> {
    let mut lengths = vec![0.0; measures];
    for plan in plans { plan.measure(&mut lengths); }
    // Free time has no length to fall short of.
    let full = plans.iter().filter_map(|plan| plan.openings.first()?.meter.as_ref()).find_map(|meter| match meter {
        Meter::None => None,
        meter => Some(f64::from(meter.to_fraction().0) / f64::from(meter.to_fraction().1.max(1))),
    }).unwrap_or(0.0);
    let first = usize::from(lengths.first().is_none_or(|length| *length >= full - 1e-6));
    let mut start = 0.0;
    lengths.iter().enumerate().map(|(i, length)| {
        let bar = BarTime { number: i + first, start, length: length * 4.0 };
        start += bar.length;
        bar
    }).collect()
}

fn page<'a>(tune: &'a Tune, bars: &'a [BarTime], width: Option<f64>) -> Page<'a> {
    let names = tune.voices.iter().map(|voice| {
        let defined = tune.header.voice_defs.iter().find(|def| Some(&def.id) == voice.id.as_ref());
        voice.name.as_deref().or_else(|| defined?.name.as_deref()).unwrap_or_default()
    }).collect();
    Page {
        title: &tune.header.title,
        composer: tune.header.composer.as_deref().unwrap_or_default(),
        names,
        bars,
        width,
    }
}

/// Lay out a tune on one system, as long as it needs to be.
pub fn engrave(tune: &Tune, options: &EngravingOptions) -> Vec<EngravingElement> {
    let plans = read(tune);
    let spacing = Spacing::new(&plans);
    let bars = bar_times(&plans, spacing.measures());
    draw_page(&page(tune, &bars, None), &plans, &spacing.one_system(), options.staff_spacing).0
}

/// Lay out a tune in systems `width` wide, margins included.
///
/// Each system fills the width, except a short last one. A system whose
/// single measure cannot be squeezed into the width comes out wider. Use
/// [`super::ir::system_bounds`] to draw every system at one staff size.
pub fn lay_out(tune: &Tune, options: &EngravingOptions, width: f64) -> Layout {
    let plans = read(tune);
    let scale = options.staff_spacing;
    let inner = (width - options.margin * 2.0).max(scale);
    let spacing = Spacing::new(&plans);
    let bars = bar_times(&plans, spacing.measures());
    let page = page(tune, &bars, Some(inner));
    let systems = spacing.systems(inner / scale).iter().map(|system| {
        let (marks, staves) = draw_page(&page, &plans, system, scale);
        let mut points: Vec<(f64, f64)> = system.onsets()
            .map(|(measure, onset, x)| (bars[measure].start + onset * 4.0, x * scale)).collect();
        if let Some(last) = system.measures.end.checked_sub(1) {
            points.push((bars[last].start + bars[last].length, system.end * scale));
        }
        EngravedSystem { marks, staves, points }
    }).collect();
    Layout { systems, bars }
}

/// The marks of [`lay_out`], one list per system.
pub fn engrave_systems(tune: &Tune, options: &EngravingOptions, width: f64) -> Vec<Vec<EngravingElement>> {
    lay_out(tune, options, width).systems.into_iter().map(|system| system.marks).collect()
}

/// A voice laid out on a quarter-note grid. The music starts at x = 0.
pub struct TimedStaff {
    pub signature: Vec<EngravingElement>,
    pub music: Vec<EngravingElement>,
    pub duration_beats: f64,
}

/// Space successive quarter notes `beat_width` units apart, with repeats
/// written out as they play. `signature` holds the clef, key and meter at the
/// start of the voice.
pub fn engrave_timed_staff(tune: &Tune, voice: &Voice, spacing: f64, beat_width: f64) -> TimedStaff {
    let played = crate::midi::expand_repeats(&voice.elements);
    let plan = read_voice(&tune.header, voice, &played, Reading::Playback);
    // The pen works in staff spaces.
    let beat = beat_width / spacing;
    let xs: Vec<f64> = plan.items.iter().map(|item| {
        item.time * 4.0 * beat - if matches!(item.mark, Mark::Bar(_)) { 0.5 } else { 0.0 }
    }).collect();

    let mut signature = Pen::new(spacing);
    draw_opening(&mut signature, &plan, 0, Spacing::new(std::slice::from_ref(&plan)).opening());
    let mut music = Pen::new(spacing);
    let end = plan.length * 4.0 * beat;
    draw_voice(&mut music, &plan, 0..plan.items.len(), &xs, 0.0, end, false);
    TimedStaff { signature: signature.finish(), music: music.finish(), duration_beats: plan.length * 4.0 }
}
