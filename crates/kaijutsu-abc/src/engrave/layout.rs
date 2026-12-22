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

fn page<'a>(tune: &'a Tune, plans: &[VoicePlan<'_>], width: Option<f64>) -> Page<'a> {
    let names = tune.voices.iter().map(|voice| {
        let defined = tune.header.voice_defs.iter().find(|def| Some(&def.id) == voice.id.as_ref());
        voice.name.as_deref().or_else(|| defined?.name.as_deref()).unwrap_or_default()
    }).collect();
    let first = plans.iter().map(VoicePlan::first_measure).fold(0.0, f64::max);
    // Free time has no length to fall short of.
    let bar = plans.iter().filter_map(|plan| plan.openings.first()?.meter.as_ref()).find_map(|meter| match meter {
        Meter::None => None,
        meter => Some(f64::from(meter.to_fraction().0) / f64::from(meter.to_fraction().1.max(1))),
    }).unwrap_or(0.0);
    Page {
        title: &tune.header.title,
        composer: tune.header.composer.as_deref().unwrap_or_default(),
        names,
        pickup: usize::from(first < bar - 1e-6),
        width,
    }
}

/// Lay out a tune on one system, as long as it needs to be.
pub fn engrave(tune: &Tune, options: &EngravingOptions) -> Vec<EngravingElement> {
    let plans = read(tune);
    let system = Spacing::new(&plans).one_system();
    draw_page(&page(tune, &plans, None), &plans, &system, options.staff_spacing)
}

/// Lay out a tune in systems `width` wide, margins included.
///
/// Each system fills the width, except a short last one. A system whose
/// single measure cannot be squeezed into the width comes out wider. Use
/// [`super::ir::system_bounds`] to draw every system at one staff size.
pub fn engrave_systems(tune: &Tune, options: &EngravingOptions, width: f64) -> Vec<Vec<EngravingElement>> {
    let plans = read(tune);
    let inner = (width - options.margin * 2.0).max(options.staff_spacing);
    let page = page(tune, &plans, Some(inner));
    Spacing::new(&plans).systems(inner / options.staff_spacing).iter()
        .map(|system| draw_page(&page, &plans, system, options.staff_spacing))
        .collect()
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
