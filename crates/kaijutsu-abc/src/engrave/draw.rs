//! Places the marks of one system. Lengths are in staff spaces, with y
//! counting down from the top line of the staff being drawn.

use std::ops::Range;

use kurbo::{Affine, BezPath, Circle, Rect, Shape};

use super::font::font_cache;
use super::ir::{EngravingElement, text_width};
use super::layout::BarTime;
use super::plan::{
    self, BAR_GAP, BarPart, Change, Curve, Direction, Value, GRACE_SCALE, Head, Item, LYRIC_SIZE, Mark, Opening,
    Place, REPEAT_DOT, SYMBOL_SIZE, Sound, VoicePlan, bar_before_break, bar_parts, bar_width, changes_width,
    clef_glyph, digits, direction_of, dots_width, grace_offsets, digits_width, symbol_text,
};
use super::space::{Prefix, System, repeats_into};
use super::smufl;
use crate::ast::{Bar, Decoration, Dynamic, Meter, Tempo};

const STAFF_LINE: f64 = 0.05;
const STEM: f64 = 0.08;
const STEM_LENGTH: f64 = 3.5;
const BEAM: f64 = 0.5;
/// Distance between the centers of stacked beams.
const BEAM_STEP: f64 = 0.75;
const BEAM_STUB: f64 = 1.1;
/// Steepest beam, as rise over run.
const BEAM_SLOPE: f64 = 0.25;
const TITLE_SIZE: f64 = 1.8;
/// Bar numbers, voice names and the composer.
const LABEL_SIZE: f64 = 1.1;
/// Distance between the top lines of two staves with nothing between them.
const STAFF_STEP: f64 = 8.0;

/// Collects marks in staff spaces and remembers the box of each.
pub(super) struct Pen {
    spacing: f64,
    marks: Vec<EngravingElement>,
    boxes: Vec<Rect>,
}

impl Pen {
    pub fn new(spacing: f64) -> Self {
        Pen { spacing, marks: Vec::new(), boxes: Vec::new() }
    }

    fn push(&mut self, mark: EngravingElement) {
        self.boxes.push(mark.bounds());
        self.marks.push(mark);
    }

    fn scaled_glyph(&mut self, codepoint: u32, x: f64, y: f64, size: f64) {
        self.push(EngravingElement::Glyph { codepoint, x, y, scale: size * 4.0 / font_cache().upem() });
    }

    fn glyph(&mut self, codepoint: u32, x: f64, y: f64) {
        self.scaled_glyph(codepoint, x, y, 1.0);
    }

    fn line(&mut self, (x1, y1): (f64, f64), (x2, y2): (f64, f64), width: f64) {
        self.push(EngravingElement::Line { x1, y1, x2, y2, width });
    }

    fn text(&mut self, content: &str, x: f64, y: f64, size: f64) {
        if !content.trim().is_empty() {
            self.push(EngravingElement::Text { content: content.to_string(), x, y, size });
        }
    }

    fn path(&mut self, path: BezPath) {
        self.push(EngravingElement::Path { path });
    }

    /// Top and bottom of the ink between two x positions, or `empty`.
    fn extent(&self, x0: f64, x1: f64, empty: (f64, f64)) -> (f64, f64) {
        self.boxes.iter().filter(|b| b.x1 > x0 && b.x0 < x1)
            .fold(empty, |(top, bottom), b| (top.min(b.y0), bottom.max(b.y1)))
    }

    /// Put a glyph above everything between its sides.
    fn stack_glyph(&mut self, codepoint: u32, center: f64) {
        let ink = ink(codepoint);
        let x = center - ink.center().x;
        let (top, _) = self.extent(x + ink.x0, x + ink.x1, (0.0, 4.0));
        self.glyph(codepoint, x, top - 0.4 - ink.y1);
    }

    fn append(&mut self, other: Pen, down: f64) {
        for (mut mark, ink) in other.marks.into_iter().zip(other.boxes) {
            mark.move_down(down);
            self.marks.push(mark);
            self.boxes.push(ink + kurbo::Vec2::new(0.0, down));
        }
    }

    /// The marks in scene units.
    pub fn finish(mut self) -> Vec<EngravingElement> {
        let s = self.spacing;
        for mark in &mut self.marks {
            match mark {
                EngravingElement::Glyph { x, y, scale, .. } => { *x *= s; *y *= s; *scale *= s; }
                EngravingElement::Line { x1, y1, x2, y2, width } =>
                    for v in [x1, y1, x2, y2, width] { *v *= s; },
                EngravingElement::Path { path } => path.apply_affine(Affine::scale(s)),
                EngravingElement::Text { x, y, size, .. } => { *x *= s; *y *= s; *size *= s; }
            }
        }
        self.marks
    }
}

/// The box around a glyph's ink.
fn ink(codepoint: u32) -> Rect {
    let scale = 4.0 / font_cache().upem();
    font_cache().glyph_ink(codepoint).unwrap_or(Rect::ZERO).scale_from_origin(scale)
}

// --- Pages and staves -------------------------------------------------------

/// Text around the staves.
pub(super) struct Page<'a> {
    pub title: &'a str,
    pub composer: &'a str,
    /// One per voice.
    pub names: Vec<&'a str>,
    pub bars: &'a [BarTime],
    /// Page width in scene units, where the title wraps.
    pub width: Option<f64>,
}

/// Draw every staff of a system. The first system carries the title, the
/// composer and the voice names, and later ones their bar number. Also returns
/// the y of each staff's top line.
pub(super) fn draw_page(
    text: &Page<'_>, plans: &[VoicePlan<'_>], system: &System, spacing: f64,
) -> (Vec<EngravingElement>, Vec<f64>) {
    let mut page = Pen::new(spacing);
    let mut top = 0.0;
    let mut below = f64::NEG_INFINITY;
    let mut staves = Vec::with_capacity(plans.len());
    for (index, plan) in plans.iter().enumerate() {
        let mut staff = Pen::new(spacing);
        for line in 0..5 {
            staff.line((0.0, f64::from(line)), (system.end, f64::from(line)), STAFF_LINE);
        }
        draw_opening(&mut staff, plan, system.measures.start, system.prefix);
        let first = plan.items.partition_point(|i| (i.key.measure as usize) < system.measures.start);
        let last = plan.items.partition_point(|i| (i.key.measure as usize) < system.measures.end);
        let xs: Vec<f64> = plan.items[first..last].iter().map(|item| system.x(item.key)).collect();
        draw_voice(&mut staff, plan, first..last, &xs, system.prefix.end, system.end, last < plan.items.len());
        let label = match system.measures.start {
            0 => text.names[index].to_string(),
            start if index == 0 => text.bars[start].number.to_string(),
            _ => String::new(),
        };
        // A lower staff's name stands clear of the line that joins the staves.
        let x = if index == 0 { 0.0 } else { 0.5 };
        let (label_top, _) = staff.extent(x, x + text_width(&label, LABEL_SIZE), (0.0, 0.0));
        staff.text(&label, x, label_top - 0.5, LABEL_SIZE);
        let (staff_top, staff_bottom) = staff.extent(f64::NEG_INFINITY, f64::INFINITY, (0.0, 4.0));
        if index > 0 { top = f64::max(top + STAFF_STEP, below + 1.2 - staff_top); }
        below = top + staff_bottom;
        page.append(staff, top);
        staves.push(top * spacing);
    }
    if plans.len() > 1 {
        page.line((plan::BAR_THIN / 2.0, 0.0), (plan::BAR_THIN / 2.0, top + 4.0), plan::BAR_THIN);
    }
    if system.measures.start == 0 {
        let lines = wrap(text.title, text.width.map_or(f64::INFINITY, |w| w / spacing));
        let (composer_top, _) = page.extent(f64::NEG_INFINITY, f64::INFINITY, (0.0, 0.0));
        let composer_x = system.end - text_width(text.composer, LABEL_SIZE);
        page.text(text.composer, composer_x.max(0.0), composer_top - 0.8, LABEL_SIZE);
        let (ink_top, _) = page.extent(f64::NEG_INFINITY, f64::INFINITY, (0.0, 0.0));
        for (i, line) in lines.iter().rev().enumerate() {
            page.text(line, 0.0, ink_top - 1.0 - i as f64 * TITLE_SIZE * 1.2, TITLE_SIZE);
        }
    }
    (page.finish(), staves)
}

/// Break a title into lines at most `width` long, at spaces where it can.
fn wrap(title: &str, width: f64) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in title.split_whitespace() {
        match lines.last_mut() {
            Some(line) if text_width(line, TITLE_SIZE) + text_width(word, TITLE_SIZE) + TITLE_SIZE <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => {
                let mut line = String::new();
                for c in word.chars() {
                    line.push(c);
                    if text_width(&line, TITLE_SIZE) > width && line.chars().count() > 1 {
                        line.pop();
                        lines.push(std::mem::replace(&mut line, c.to_string()));
                    }
                }
                lines.push(line);
            }
        }
    }
    lines
}

/// Draw the clef, key, meter and opening repeat of a system.
pub(super) fn draw_opening(pen: &mut Pen, plan: &VoicePlan<'_>, measure: usize, prefix: Prefix) {
    // A voice that ended earlier keeps its last clef and key.
    let Some(Opening { clef, key, meter }) = plan.openings.get(measure).or(plan.openings.last()) else { return };
    let (codepoint, line) = clef_glyph(*clef);
    pen.glyph(codepoint, 0.4, line);
    draw_key(pen, key, prefix.key);
    if let Some(meter) = meter.as_ref().filter(|_| measure < plan.openings.len()) {
        draw_meter(pen, meter, prefix.meter);
    }
    if repeats_into(plan, measure) {
        draw_bar(pen, &Bar::RepeatStart, prefix.repeat);
    }
}

fn draw_key(pen: &mut Pen, marks: &[(u32, f64)], x: f64) {
    for (i, (codepoint, pos)) in marks.iter().enumerate() {
        pen.glyph(*codepoint, x + i as f64, *pos);
    }
}

fn draw_meter(pen: &mut Pen, meter: &Meter, x: f64) {
    match meter {
        Meter::None => {}
        Meter::Common => pen.glyph(smufl::TIME_COMMON, x, 2.0),
        Meter::Cut => pen.glyph(smufl::TIME_CUT, x, 2.0),
        Meter::Simple { numerator, denominator } => {
            let center = x + plan::meter_width(meter) / 2.0;
            draw_number(pen, *numerator, center, 1.0);
            draw_number(pen, *denominator, center, 3.0);
        }
    }
}

fn draw_number(pen: &mut Pen, number: u8, center: f64, y: f64) {
    let mut x = center - digits_width(number) / 2.0;
    for codepoint in digits(number) {
        pen.glyph(codepoint, x, y);
        x += font_cache().width(codepoint);
    }
}

fn draw_bar(pen: &mut Pen, bar: &Bar, mut x: f64) {
    for part in bar_parts(bar) {
        let center = x + part.width() / 2.0;
        match part {
            BarPart::Thin | BarPart::Thick => pen.line((center, 0.0), (center, 4.0), part.width()),
            BarPart::Dots => for y in [1.5, 2.5] {
                pen.path(Circle::new((center, y), REPEAT_DOT).to_path(0.01));
            },
        }
        x += part.width() + BAR_GAP;
    }
}

// --- Voices -----------------------------------------------------------------

struct Voice<'p, 'a> {
    plan: &'p VoicePlan<'a>,
    range: Range<usize>,
    xs: &'p [f64],
    /// Where curves and brackets enter and leave the system.
    left: f64,
    right: f64,
    /// End of each stem, or the head at that side when there is none.
    tips: Vec<f64>,
}

/// Draw items `range` of a voice at `xs`. `left` and `right` bound curves and
/// brackets that go on in another system. `breaks` says the voice goes on.
pub(super) fn draw_voice(
    pen: &mut Pen, plan: &VoicePlan<'_>, range: Range<usize>, xs: &[f64], left: f64, right: f64, breaks: bool,
) {
    if range.is_empty() { return; }
    let first_measure = plan.items[range.start].key.measure;
    let tips = vec![0.0; range.len()];
    let mut voice = Voice { plan, range: range.clone(), xs, left, right, tips };

    for i in range.clone() {
        let item = &plan.items[i];
        let x = voice.x(i);
        let opening = item.opens_measure && item.key.measure == first_measure;
        draw_lead_in(pen, item, x, !opening);
        match &item.mark {
            Mark::Sound(sound) => {
                draw_heads(pen, &sound.heads, x);
                draw_dots(pen, sound.heads.iter().map(|h| h.pos), dots_x(sound, x), sound.value.dots);
                voice.tips[i - range.start] = if sound.stem_up { sound.top() } else { sound.bottom() };
                if !sound.beamed && sound.value.has_stem() {
                    voice.tips[i - range.start] = draw_stem(pen, sound, x);
                }
            }
            Mark::Rest { codepoint, pos, dots } => {
                pen.glyph(*codepoint, x, *pos);
                draw_dots(pen, std::iter::once(2.0), x + font_cache().width(*codepoint), *dots);
            }
            Mark::Silence | Mark::Measures { visible: false, .. } => {}
            Mark::Measures { count, .. } => voice.draw_measures_rest(pen, i, *count),
            Mark::Bar(bar) => {
                let last = breaks && i + 1 == range.end;
                let bar = if last { bar_before_break(bar) } else { bar.clone() };
                let redundant = matches!((&bar, item.key.place), (Bar::Single, Place::Lead)) && opening;
                if !redundant { draw_bar(pen, &bar, x); }
            }
        }
    }
    for beam in &plan.beams {
        if range.contains(&beam[0]) { voice.draw_beam(pen, beam); }
    }
    // A tuplet that crosses a barline is marked where it starts.
    for tuplet in &plan.tuplets {
        if range.contains(&tuplet.first) { voice.draw_tuplet(pen, tuplet); }
    }
    for i in range.clone() {
        if let Mark::Sound(sound) = &plan.items[i].mark { draw_articulations(pen, sound, voice.x(i)); }
    }
    for curve in &plan.curves {
        if curve.from < range.end && curve.to >= range.start { voice.draw_curve(pen, curve); }
    }
    for &(from, to) in &plan.slides {
        if from < range.end && to >= range.start { voice.draw_slide(pen, from, to); }
    }
    for i in range {
        if let Mark::Sound(sound) = &plan.items[i].mark { draw_ornaments(pen, sound, voice.x(i), right); }
    }
    voice.draw_dynamics(pen);
    voice.draw_symbols(pen);
    voice.draw_endings(pen);
    voice.draw_directions(pen);
    voice.draw_lyrics(pen);
}

fn dots_x(sound: &Sound, x: f64) -> f64 {
    let flag = if sound.value.flags() > 0 && !sound.beamed && sound.stem_up { 0.3 } else { 0.0 };
    x + sound.heads.iter().map(|h| h.dx).fold(0.0, f64::max) + sound.head_width() + flag
}

/// Clef, key and meter changes, then grace notes.
fn draw_lead_in(pen: &mut Pen, item: &Item<'_>, x: f64, changes: bool) {
    let mut at = x - item.room.ink.0;
    if changes {
        for change in &item.changes {
            match change {
                Change::Clef(clef) => {
                    let (codepoint, line) = clef_glyph(*clef);
                    pen.glyph(codepoint, at, line);
                }
                Change::Key(marks) => draw_key(pen, marks, at),
                Change::Meter(meter) => draw_meter(pen, meter, at),
            }
            at += change.width();
        }
    }
    if let Some((slashed, heads)) = &item.grace {
        draw_grace(pen, heads, *slashed, x - item.room.ink.0 + changes_width(item));
    }
}

fn draw_ledgers(pen: &mut Pen, pos: f64, x: f64, width: f64) {
    let (x0, x1) = (x - 0.28, x + width + 0.28);
    let mut ledger = |line: i32| pen.line((x0, f64::from(line)), (x1, f64::from(line)), STAFF_LINE);
    ((pos.ceil() as i32)..0).for_each(&mut ledger);
    (5..=(pos.floor() as i32)).for_each(&mut ledger);
}

fn draw_heads(pen: &mut Pen, heads: &[Head], x: f64) {
    for head in heads {
        if let Some((codepoint, dx)) = head.accidental { pen.glyph(codepoint, x + dx, head.pos); }
        pen.glyph(head.codepoint, x + head.dx, head.pos);
        draw_ledgers(pen, head.pos, x + head.dx, font_cache().width(head.codepoint));
    }
}

/// Dots go in the space above when the note is on a line.
fn draw_dots(pen: &mut Pen, positions: impl Iterator<Item = f64>, x: f64, dots: usize) {
    if dots == 0 { return; }
    let mut used: Vec<f64> = Vec::new();
    for pos in positions {
        let y = pos.ceil() - 0.5;
        if used.contains(&y) { continue; }
        used.push(y);
        for i in 0..dots { pen.glyph(smufl::AUGMENTATION_DOT, x + 0.3 + i as f64 * 0.55, y); }
    }
}

fn stem_x(sound: &Sound, x: f64) -> f64 {
    if sound.stem_up { x + sound.head_width() - STEM / 2.0 } else { x + STEM / 2.0 }
}

/// Stem and flag of an unbeamed note. Returns the end of the stem. The stem
/// of a note on ledger lines reaches the middle line.
fn draw_stem(pen: &mut Pen, sound: &Sound, x: f64) -> f64 {
    let flags = sound.value.flags();
    let length = STEM_LENGTH + flags.saturating_sub(2) as f64 * BEAM_STEP;
    let (start, end) = if sound.stem_up {
        (sound.bottom(), (sound.top() - length).min(2.0))
    } else {
        (sound.top(), (sound.bottom() + length).max(2.0))
    };
    let stem = stem_x(sound, x);
    pen.line((stem, start), (stem, end), STEM);
    let flag = match (flags, sound.stem_up) {
        (0, _) => return end,
        (1, true) => smufl::FLAG_8_UP,
        (1, false) => smufl::FLAG_8_DOWN,
        (2, true) => smufl::FLAG_16_UP,
        (2, false) => smufl::FLAG_16_DOWN,
        (3, true) => smufl::FLAG_32_UP,
        (3, false) => smufl::FLAG_32_DOWN,
        (_, true) => smufl::FLAG_64_UP,
        (_, false) => smufl::FLAG_64_DOWN,
    };
    pen.glyph(flag, stem - STEM / 2.0, end);
    end
}

/// A filled band between two points, with vertical ends.
fn band(pen: &mut Pen, (x0, y0): (f64, f64), (x1, y1): (f64, f64), thickness: f64) {
    let half = thickness / 2.0;
    let mut path = BezPath::new();
    path.move_to((x0, y0 - half));
    path.line_to((x1, y1 - half));
    path.line_to((x1, y1 + half));
    path.line_to((x0, y0 + half));
    path.close_path();
    pen.path(path);
}

fn draw_grace(pen: &mut Pen, heads: &[Head], slashed: bool, left: f64) {
    if heads.is_empty() { return; }
    let end = heads.iter().map(|h| h.pos).fold(f64::INFINITY, f64::min) - 2.2;
    let mut stems = Vec::with_capacity(heads.len());
    for (head, offset) in heads.iter().zip(grace_offsets(heads)) {
        let x = left + offset;
        let width = font_cache().width(head.codepoint) * GRACE_SCALE;
        if let Some((codepoint, _)) = head.accidental { pen.scaled_glyph(codepoint, x - 0.7, head.pos, GRACE_SCALE); }
        pen.scaled_glyph(head.codepoint, x, head.pos, GRACE_SCALE);
        draw_ledgers(pen, head.pos, x, width);
        let stem = x + width - 0.03;
        pen.line((stem, head.pos), (stem, end), 0.06);
        stems.push(stem);
    }
    let (first_stem, last_stem) = (stems[0], stems[stems.len() - 1]);
    if heads.len() > 1 {
        band(pen, (first_stem - 0.03, end), (last_stem + 0.03, end), 0.3);
    } else {
        pen.scaled_glyph(smufl::FLAG_8_UP, last_stem - 0.03, end, GRACE_SCALE);
    }
    if slashed {
        pen.line((first_stem - 0.5, end + 1.6), (first_stem + 0.6, end + 0.5), 0.07);
    }
}

impl Voice<'_, '_> {
    fn x(&self, i: usize) -> f64 {
        self.xs[i - self.range.start]
    }

    fn sound(&self, i: usize) -> &Sound {
        match &self.plan.items[i].mark {
            Mark::Sound(sound) => sound,
            other => unreachable!("beams and curves join notes, not {other:?}"),
        }
    }

    /// A thick bar up to the closing barline, with the count above it.
    fn draw_measures_rest(&self, pen: &mut Pen, i: usize, count: u16) {
        let end = (i + 1..self.range.end)
            .find(|&j| matches!(self.plan.items[j].mark, Mark::Bar(_))).map_or(self.right, |j| self.x(j));
        let (x0, x1) = (self.x(i) + 0.5, (end - 0.5).max(self.x(i) + 1.5));
        pen.line((x0, 2.0), (x1, 2.0), 0.7);
        for x in [x0, x1] { pen.line((x, 1.0), (x, 3.0), STEM); }
        let digits: Vec<u32> = count.to_string().bytes().map(|d| smufl::TIME_0 + u32::from(d - b'0')).collect();
        let mut x = (x0 + x1 - digits.iter().map(|d| font_cache().width(*d)).sum::<f64>()) / 2.0;
        for digit in digits {
            pen.glyph(digit, x, -1.5);
            x += font_cache().width(digit);
        }
    }

    /// Stems and beams of a group. The beam follows the outer notes up to
    /// `BEAM_SLOPE` and leaves the nearest head a full stem.
    fn draw_beam(&mut self, pen: &mut Pen, beam: &[usize]) {
        let up = self.sound(beam[0]).stem_up;
        // Work with y growing from the heads toward the beam.
        let toward = if up { -1.0 } else { 1.0 };
        let near = |s: &Sound| if up { s.top() } else { s.bottom() };
        let far = |s: &Sound| if up { s.bottom() } else { s.top() };
        let stems: Vec<f64> = beam.iter().map(|&i| stem_x(self.sound(i), self.x(i))).collect();
        let heads: Vec<f64> = beam.iter().map(|&i| near(self.sound(i))).collect();
        let levels: Vec<usize> = beam.iter().map(|&i| self.sound(i).value.flags()).collect();
        let most = levels.iter().copied().max().unwrap_or(1);
        let last = beam.len() - 1;
        let run = (stems[last] - stems[0]).max(1e-6);
        let slope = ((heads[last] - heads[0]) / run).clamp(-BEAM_SLOPE, BEAM_SLOPE);
        let rise = |x: f64| slope * (x - stems[0]);
        let length = 3.0 + most.saturating_sub(2) as f64 * BEAM_STEP;
        let start = stems.iter().zip(&heads)
            .map(|(x, head)| (head - rise(*x)) * toward + length)
            // Notes on ledger lines still reach the middle line.
            .chain(stems.iter().map(|x| (2.0 - rise(*x)) * toward))
            .fold(f64::NEG_INFINITY, f64::max) * toward;
        let y = |x: f64| start + rise(x);

        for ((&i, &x), &head) in beam.iter().zip(&stems).zip(&heads) {
            let from = far(self.sound(i));
            debug_assert!((y(x) - head) * toward > 0.0);
            pen.line((x, from), (x, y(x)), STEM);
            self.tips[i - self.range.start] = y(x) + toward * BEAM / 2.0;
        }
        for level in 0..most {
            let offset = -toward * level as f64 * BEAM_STEP;
            let mut draw = |x0: f64, x1: f64| {
                let (x0, x1) = (x0 - STEM / 2.0, x1 + STEM / 2.0);
                band(pen, (x0, y(x0) + offset), (x1, y(x1) + offset), BEAM);
            };
            let mut n = 0;
            while n <= last {
                let end = (n..=last).take_while(|&m| levels[m] > level).last();
                match end {
                    None => { n += 1; continue; }
                    // A lone short note gets a stub on the side of its group.
                    Some(end) if end == n && n == 0 => draw(stems[n], stems[n] + BEAM_STUB),
                    Some(end) if end == n => draw(stems[n] - BEAM_STUB, stems[n]),
                    Some(end) => draw(stems[n], stems[end]),
                }
                n = end.unwrap_or(n) + 1;
            }
        }
    }

    /// The number of a tuplet, with a bracket unless one beam already joins it.
    fn draw_tuplet(&self, pen: &mut Pen, tuplet: &plan::Tuplet) {
        let (first, last) = (tuplet.first, tuplet.last.min(self.range.end - 1));
        let sounds = || (first..=last).filter_map(|i| match &self.plan.items[i].mark {
            Mark::Sound(sound) => Some(sound),
            _ => None,
        });
        let above = sounds().filter(|s| s.stem_up).count() * 2 >= sounds().count();
        let joined = self.plan.beams.iter().any(|b| b.first() == Some(&first) && b.last() == Some(&last));
        let (x0, x1) = (self.x(first), self.x(last) + plan_right(&self.plan.items[last]));
        let (top, bottom) = pen.extent(x0, x1, (0.0, 4.0));
        let y = if above { top - 0.7 } else { bottom + 0.7 };
        let number = tuplet.number.to_string();
        let (width, center) = (text_width(&number, 1.4), (x0 + x1) / 2.0);
        if !joined {
            let hook = if above { 0.6 } else { -0.6 };
            for (outer, inner) in [(x0, center - width / 2.0 - 0.25), (x1, center + width / 2.0 + 0.25)] {
                pen.line((outer, y), (inner, y), STEM);
                pen.line((outer, y), (outer, y + hook), STEM);
            }
        }
        pen.text(&number, center - width / 2.0, y + 0.5, 1.4);
    }

    fn draw_curve(&self, pen: &mut Pen, curve: &Curve) {
        let from = self.range.contains(&curve.from).then_some(curve.from);
        let to = self.range.contains(&curve.to).then_some(curve.to);
        let sounds = (curve.from..=curve.to).filter_map(|i| match &self.plan.items[i].mark {
            Mark::Sound(sound) => Some(sound),
            _ => None,
        });
        let above = match curve.tie {
            // Ties leave a chord outward from its middle.
            Some((pos, _)) => {
                let start = self.sound(curve.from);
                let middle = (start.top() + start.bottom()) / 2.0;
                if start.heads.len() > 1 && pos != middle { pos < middle } else { !start.stem_up }
            }
            None => sounds.clone().any(|s| !s.stem_up),
        };
        let side = if above { -1.0 } else { 1.0 };
        let end_y = |i: usize| match curve.tie {
            Some((start, end)) => (if i == curve.from { start } else { end }) + side * 0.5,
            None => {
                let sound = self.sound(i);
                if above == sound.stem_up {
                    self.tips[i - self.range.start] + side * 0.4
                } else {
                    (if above { sound.top() } else { sound.bottom() }) + side * 0.9
                }
            }
        };
        let width = self.sound(curve.from).head_width();
        let (inset_a, inset_b) = if curve.tie.is_some() { (width + 0.1, -0.1) } else { (width / 2.0, width / 2.0) };
        let x1 = to.map_or(self.right - 0.3, |i| self.x(i) + inset_b);
        // A curve from the last system needs room to be seen before its note.
        let x0 = from.map_or(self.left.min(x1 - 2.0), |i| self.x(i) + inset_a);
        let x1 = x1.max(x0 + 0.5);
        let far = if above { -1.5 } else { 5.5 };
        let mut y0 = from.or(to).map_or(far, end_y);
        let mut y1 = to.or(from).map_or(far, end_y);

        let mut height = if curve.tie.is_some() { 0.45 } else { (0.6 + (x1 - x0) * 0.04).min(1.4) };
        if curve.tie.is_none() {
            // Rise over what the slur passes. An end beside a much taller note
            // is lifted, so the curve need not start steeply.
            let passed: Vec<Rect> = pen.boxes.iter().copied()
                .filter(|b| b.width() < x1 - x0 && b.height() > 0.2 && b.x0 > x0 + 0.7 && b.x1 < x1 - 0.7).collect();
            let edge = |ink: &Rect| if above { ink.y0 - 0.3 } else { ink.y1 + 0.3 };
            for ink in &passed {
                for (y, distance) in [(&mut y0, ink.x0 - x0), (&mut y1, x1 - ink.x1)] {
                    let limit = edge(ink) - side * distance * 0.8;
                    *y = if above { y.min(limit) } else { y.max(limit) };
                }
            }
            for ink in &passed {
                for x in [ink.x0, ink.x1] {
                    let along = (x - x0) / (x1 - x0);
                    let reach = side * (edge(ink) - (y0 + (y1 - y0) * along));
                    height = height.max(reach / (4.0 * along * (1.0 - along)) + 0.1);
                }
            }
        }
        // A quadratic curve rises half way to its control point.
        let control = |height: f64| ((x0 + x1) / 2.0, (y0 + y1) / 2.0 + side * height * 2.0);
        let mut path = BezPath::new();
        path.move_to((x0, y0));
        path.quad_to(control(height + 0.1), (x1, y1));
        path.quad_to(control(height - 0.1), (x0, y0));
        path.close_path();
        pen.path(path);
    }

    /// Chord symbols share one line above the staff.
    fn draw_symbols(&self, pen: &mut Pen) {
        let mut above: Vec<(f64, &str)> = Vec::new();
        for i in self.range.clone() {
            for symbol in &self.plan.items[i].symbols {
                let (text, below) = symbol_text(symbol);
                let x = self.x(i);
                if below {
                    let (_, bottom) = pen.extent(x, x + text_width(text, SYMBOL_SIZE), (0.0, 4.0));
                    pen.text(text, x, bottom + 0.4 + SYMBOL_SIZE * 0.8, SYMBOL_SIZE);
                } else {
                    above.push((x, text));
                }
            }
        }
        let y = above.iter().map(|(x, text)| pen.extent(*x, x + text_width(text, SYMBOL_SIZE), (0.0, 0.0)).0)
            .fold(0.0, f64::min) - 0.6;
        // Several on one note stack upward.
        for n in 0..above.len() {
            let (x, text) = above[n];
            let under = above[..n].iter().filter(|(other, _)| *other == x).count();
            pen.text(text, x, y - under as f64 * SYMBOL_SIZE * 1.2, SYMBOL_SIZE);
        }
    }

    fn draw_endings(&self, pen: &mut Pen) {
        for ending in &self.plan.endings {
            let end = ending.to.unwrap_or(usize::MAX);
            // The barline that opens an ending may close the system before it.
            if ending.from + 1 >= self.range.end || end < self.range.start { continue; }
            let starts = ending.from + 1 >= self.range.start;
            let edge = |i: usize| match &self.plan.items[i].mark {
                Mark::Bar(bar) => self.x(i) + bar_width(bar),
                _ => self.x(i),
            };
            let x0 = if self.range.contains(&ending.from) { edge(ending.from) } else { self.left };
            let x1 = if self.range.contains(&end) { edge(end) } else { self.right };
            let (top, _) = pen.extent(x0, x1, (0.0, 0.0));
            let y = (top - 1.7).min(-2.5);
            pen.line((x0, y), (x1, y), STEM);
            if starts {
                pen.line((x0, y), (x0, y + 1.4), STEM);
                pen.text(&ending.label, x0 + 0.4, y + 1.2, 1.1);
            }
            if self.range.contains(&end) { pen.line((x1, y), (x1, y + 1.4), STEM); }
        }
    }

    /// A line from one head to another, clear of both.
    fn draw_slide(&self, pen: &mut Pen, from: usize, to: usize) {
        let (a, b) = (self.sound(from), self.sound(to));
        let tilt = 0.3 * (b.top() - a.top()).signum();
        let (mut start, mut end) = ((self.left, a.top() + tilt), (self.right - 0.3, b.top() - tilt));
        // A break cuts the line half way.
        let middle = (start.1 + end.1) / 2.0;
        if self.range.contains(&from) {
            start.0 = self.x(from) + dots_x(a, 0.0) + dots_width(a.value.dots) + 0.25;
        } else {
            start.1 = middle;
        }
        if self.range.contains(&to) {
            end.0 = self.x(to) - self.plan.items[to].room.ink.0 - 0.25;
        } else {
            end.1 = middle;
        }
        // The first note of a system leaves little room before it.
        if !self.range.contains(&from) { start.0 = start.0.min(end.0 - 1.0); }
        if end.0 > start.0 { pen.line(start, end, 0.12); }
    }

    /// Dynamics and hairpins on one line below the notes they cover.
    fn draw_dynamics(&self, pen: &mut Pen) {
        let mut glyphs: Vec<(f64, u32)> = Vec::new();
        for i in self.range.clone() {
            let Mark::Sound(sound) = &self.plan.items[i].mark else { continue };
            for codepoint in sound.decorations.iter().filter_map(dynamic_glyph) {
                glyphs.push((self.x(i) + sound.head_width() / 2.0 - ink(codepoint).center().x, codepoint));
            }
        }
        // Left, right, and the opening at each end from 0 to 1.
        let mut wedges: Vec<(f64, f64, f64, f64)> = Vec::new();
        for hairpin in &self.plan.hairpins {
            if hairpin.from >= self.range.end || hairpin.to < self.range.start { continue; }
            let (starts, ends) = (self.range.contains(&hairpin.from), self.range.contains(&hairpin.to));
            let x0 = if starts { self.x(hairpin.from) } else { self.left };
            let x1 = if ends { self.x(hairpin.to) + self.sound(hairpin.to).head_width() } else { self.right - 0.3 };
            // A dynamic on the way interrupts the wedge.
            let mut pieces: Vec<(f64, f64)> = Vec::new();
            let mut from = x0;
            for &(x, codepoint) in &glyphs {
                let (left, right) = (x + ink(codepoint).x0 - 0.3, x + ink(codepoint).x1 + 0.3);
                if right <= from || left >= x1 { continue; }
                if left > from { pieces.push((from, left)); }
                from = right;
            }
            if from < x1 { pieces.push((from, x1)); }
            match pieces.as_mut_slice() {
                [] => pieces.push((from, from + 1.5)),
                [only] => only.1 = only.1.max(only.0 + 1.5),
                _ => {}
            }
            let (x0, x1) = (pieces[0].0, pieces[pieces.len() - 1].1);
            let (a, b) = (if starts { 0.0 } else { 0.3 }, if ends { 1.0 } else { 0.7 });
            let (a, b) = if hairpin.grows { (a, b) } else { (1.0 - a, 1.0 - b) };
            let open = |x: f64| a + (b - a) * (x - x0) / (x1 - x0);
            wedges.extend(pieces.iter().map(|&(l, r)| (l, r, open(l), open(r))));
        }
        let spans = glyphs.iter().map(|(x, cp)| (x + ink(*cp).x0, x + ink(*cp).x1))
            .chain(wedges.iter().map(|w| (w.0, w.1)));
        let bottom = spans.map(|(x0, x1)| pen.extent(x0, x1, (0.0, 4.0)).1).fold(4.0, f64::max);
        let rise = glyphs.iter().map(|(_, cp)| -ink(*cp).y0).fold(1.2, f64::max);
        let baseline = bottom + 0.4 + rise;
        for (x, codepoint) in glyphs { pen.glyph(codepoint, x, baseline); }
        for (x0, x1, a, b) in wedges {
            for side in [-0.6, 0.6] {
                pen.line((x0, baseline - 0.6 + side * a), (x1, baseline - 0.6 + side * b), STEM);
            }
        }
    }

    /// Tempo, section letters and signs, above everything else on the staff.
    fn draw_directions(&self, pen: &mut Pen) {
        // A sign on a repeat that opens this system was written on the
        // barline before the break.
        if let Some(Item { mark: Mark::Bar(bar @ Bar::RepeatStart), directions, .. }) =
            self.range.start.checked_sub(1).map(|i| &self.plan.items[i])
        {
            for direction in directions {
                if let Direction::Sign(codepoint) = direction {
                    pen.stack_glyph(*codepoint, self.left - 0.4 - bar_width(bar) / 2.0);
                }
            }
        }
        for i in self.range.clone() {
            let item = &self.plan.items[i];
            let at_break = i + 1 == self.range.end && self.range.end < self.plan.items.len();
            let (x, bar) = (self.x(i), match &item.mark {
                Mark::Bar(bar) if at_break => Some(bar_width(&bar_before_break(bar))),
                Mark::Bar(bar) => Some(bar_width(bar)),
                _ => None,
            });
            let moves = at_break && matches!(item.mark, Mark::Bar(Bar::RepeatStart));
            for direction in &item.directions {
                match direction {
                    Direction::Sign(_) if moves => {}
                    Direction::Sign(codepoint) => {
                        let half = bar.unwrap_or(if matches!(item.mark, Mark::Rest { .. }) { item.room.ink.1 } else { 0.0 }) / 2.0;
                        pen.stack_glyph(*codepoint, x + half);
                    }
                    Direction::Words(text) => {
                        let width = text_width(text, SYMBOL_SIZE);
                        // Words on a barline end at it.
                        let x = bar.map_or(x, |bar| x + bar - width).min(self.right - width);
                        let (top, _) = pen.extent(x, x + width, (0.0, 0.0));
                        pen.text(text, x, top - 0.6, SYMBOL_SIZE);
                    }
                    Direction::Rehearsal(text) => {
                        let width = text_width(text, SYMBOL_SIZE) + 0.8;
                        let x = x.min(self.right - width).max(0.0);
                        let (top, _) = pen.extent(x, x + width, (0.0, 0.0));
                        let (y0, y1) = (top - 0.6 - 1.8, top - 0.6);
                        for (a, b) in [((x, y0), (x + width, y0)), ((x, y1), (x + width, y1)), ((x, y0), (x, y1)), ((x + width, y0), (x + width, y1))] {
                            pen.line(a, b, 0.1);
                        }
                        pen.text(text, x + 0.4, y1 - 0.5, SYMBOL_SIZE);
                    }
                    Direction::Tempo(tempo) => self.draw_tempo(pen, tempo, x),
                }
            }
        }
    }

    fn draw_tempo(&self, pen: &mut Pen, tempo: &Tempo, x: f64) {
        let words = tempo.text.as_deref().unwrap_or_default().trim();
        let words_width = if words.is_empty() { 0.0 } else { text_width(words, SYMBOL_SIZE) + 0.6 };
        let (numerator, denominator) = tempo.beat_unit;
        let beat = Value::of(f64::from(numerator) / f64::from(denominator.max(1)));
        let glyph = match beat.log2 {
            0.. => smufl::BEAT_WHOLE,
            -1 => smufl::BEAT_HALF,
            -2 => smufl::BEAT_QUARTER,
            -3 => smufl::BEAT_8,
            _ => smufl::BEAT_16,
        };
        const SIZE: f64 = 0.55;
        let note_width = ink(glyph).x1 * SIZE;
        let count = format!("= {}", tempo.bpm);
        let mut width = words_width;
        if !tempo.assumed {
            width += note_width + 0.4 + beat.dots as f64 * 0.4 + text_width(&count, SYMBOL_SIZE);
        }
        let x = x.min(self.right - width).max(0.0);
        let (top, _) = pen.extent(x, x + width, (0.0, 0.0));
        let y = top - 0.8;
        pen.text(words, x, y, SYMBOL_SIZE);
        if tempo.assumed { return; }
        let mut x = x + words_width;
        pen.scaled_glyph(glyph, x, y, SIZE);
        x += note_width;
        for _ in 0..beat.dots {
            pen.scaled_glyph(smufl::BEAT_DOT, x + 0.1, y, SIZE);
            x += 0.4;
        }
        pen.text(&count, x + 0.4, y, SYMBOL_SIZE);
    }

    /// Verses share baselines below everything else on the staff.
    fn draw_lyrics(&self, pen: &mut Pen) {
        let (_, bottom) = pen.extent(f64::NEG_INFINITY, f64::INFINITY, (0.0, 4.0));
        for i in self.range.clone() {
            let Mark::Sound(sound) = &self.plan.items[i].mark else { continue };
            for (verse, text) in &sound.syllables {
                pen.text(text, self.x(i), bottom + 0.4 + LYRIC_SIZE * (0.8 + 1.2 * *verse as f64), LYRIC_SIZE);
            }
        }
    }
}

fn plan_right(item: &Item<'_>) -> f64 {
    item.room.ink.1
}

// --- Decorations ------------------------------------------------------------

/// Marks that sit against the head, away from the stem.
fn draw_articulations(pen: &mut Pen, sound: &Sound, x: f64) {
    let side = if sound.stem_up { 1.0 } else { -1.0 };
    let head = if sound.stem_up { sound.bottom() } else { sound.top() };
    let mut y = head + side;
    for decoration in &sound.decorations {
        let codepoint = match decoration {
            Decoration::Staccato => smufl::STACCATO,
            Decoration::Accent => smufl::ACCENT,
            Decoration::Other(name) if name == "tenuto" => smufl::TENUTO,
            _ => continue,
        };
        if codepoint == smufl::ACCENT {
            y = if sound.stem_up { y.max(4.8) } else { y.min(-0.8) };
        } else if (0.0..=4.0).contains(&y) && y.fract() == 0.0 {
            y += side * 0.5;
        }
        let center = ink(codepoint).center();
        pen.glyph(codepoint, x + sound.head_width() / 2.0 - center.x, y - center.y);
        y += side;
    }
}

fn dynamic_glyph(decoration: &Decoration) -> Option<u32> {
    Some(match decoration {
        Decoration::Dynamic(dynamic) => match dynamic {
            Dynamic::PPP => smufl::DYNAMIC_PPP,
            Dynamic::PP => smufl::DYNAMIC_PP,
            Dynamic::P => smufl::DYNAMIC_P,
            Dynamic::MP => smufl::DYNAMIC_MP,
            Dynamic::MF => smufl::DYNAMIC_MF,
            Dynamic::F => smufl::DYNAMIC_F,
            Dynamic::FF => smufl::DYNAMIC_FF,
            Dynamic::FFF => smufl::DYNAMIC_FFF,
        },
        Decoration::Other(name) => match name.as_str() {
            "pppp" => smufl::DYNAMIC_PPPP,
            "ffff" => smufl::DYNAMIC_FFFF,
            "sfz" => smufl::DYNAMIC_SFZ,
            "sf" => smufl::DYNAMIC_SF,
            "fp" => smufl::DYNAMIC_FP,
            _ => return None,
        },
        _ => return None,
    })
}

/// Ornaments, fingerings and directions above the staff.
fn draw_ornaments(pen: &mut Pen, sound: &Sound, x: f64, right: f64) {
    let center = x + sound.head_width() / 2.0;
    for decoration in &sound.decorations {
        let codepoint = match decoration {
            // The Irish roll has no glyph of its own.
            Decoration::Trill | Decoration::Roll => smufl::TRILL,
            Decoration::Mordent { upper: true } => smufl::SHORT_TRILL,
            Decoration::Mordent { upper: false } => smufl::MORDENT,
            Decoration::Turn => smufl::TURN,
            Decoration::UpBow => smufl::UP_BOW,
            Decoration::DownBow => smufl::DOWN_BOW,
            Decoration::Other(name) if name == "marcato" || name == "^" => smufl::MARCATO,
            // A finger, valve or slide position.
            Decoration::Other(name) if name == "+" || name == "plus" || name.parse::<u8>().is_ok_and(|n| n < 10) => {
                let text = if name == "plus" { "+" } else { name };
                let width = text_width(text, LYRIC_SIZE);
                let (top, _) = pen.extent(center - width / 2.0, center + width / 2.0, (0.0, 0.0));
                pen.text(text, center - width / 2.0, top - 0.4, LYRIC_SIZE);
                continue;
            }
            other => match direction_of(other) {
                Some(Direction::Sign(codepoint)) => codepoint,
                Some(Direction::Words(text)) => {
                    let width = text_width(&text, SYMBOL_SIZE);
                    let x = x.min(right - width);
                    let (top, _) = pen.extent(x, x + width, (0.0, 0.0));
                    pen.text(&text, x, top - 0.6, SYMBOL_SIZE);
                    continue;
                }
                _ => continue,
            },
        };
        pen.stack_glyph(codepoint, center);
    }
}
