//! Horizontal spacing: shared time columns, system breaks, justification.
//!
//! Notes that sound together share an x in every voice. Longer notes get more
//! room, but less than proportionally, so a page of long notes stays compact.
//! Lengths are in staff spaces.

use std::ops::Range;

use super::plan::{
    self, Key, Mark, Opening, Place, Room, VoicePlan, bar_before_break, bar_width, repeats_after_break,
};
use crate::ast::Bar;

/// Room given to a quarter note.
const QUARTER: f64 = 3.6;
/// A crowded system is squeezed this far before it overflows the page.
const TIGHTEST: f64 = 0.4;
/// A last system filled less than this keeps its natural spacing.
const RAGGED: f64 = 0.7;

const INK_GAP: f64 = 0.35;
const TEXT_GAP: f64 = 0.6;
const AFTER_BAR: f64 = 0.8;
const BEFORE_BAR: f64 = 0.6;

struct Column {
    key: Key,
    /// Distance from the previous note column at normal spacing.
    natural: f64,
    cells: Vec<(usize, Room)>,
    /// Width of the barline here, and its width when it ends a system.
    bar: Option<(f64, f64)>,
}

/// Where the clef, key, meter and opening repeat of a system go.
#[derive(Clone, Copy)]
pub(super) struct Prefix {
    pub key: f64,
    pub meter: f64,
    pub repeat: f64,
    pub end: f64,
}

pub(super) struct Spacing {
    columns: Vec<Column>,
    /// Index of the first column of each measure, and one past the last.
    starts: Vec<usize>,
    prefixes: Vec<Prefix>,
    /// Natural width of each measure.
    widths: Vec<f64>,
    voices: usize,
    /// Measures that may start a system, and one past the last.
    breaks: Vec<usize>,
}

/// One system: its measures and the x of each column.
pub(super) struct System {
    pub measures: Range<usize>,
    pub prefix: Prefix,
    xs: Vec<(Key, f64)>,
    /// Right end of the staff lines.
    pub end: f64,
}

impl System {
    pub fn x(&self, key: Key) -> f64 {
        let i = self.xs.binary_search_by_key(&key, |(k, _)| *k).expect("every item has a column");
        self.xs[i].1
    }

    /// Measure, onset in whole notes, and x of every moment something starts.
    pub fn onsets(&self) -> impl Iterator<Item = (usize, f64, f64)> + '_ {
        self.xs.iter().filter_map(|(key, x)| match key.place {
            Place::At(onset) => Some((key.measure as usize, onset as f64 / 1e6, *x)),
            _ => None,
        })
    }
}

/// Room for a note of `length` when `sounding` is the shortest note heard.
fn natural(length: f64, sounding: f64) -> f64 {
    if length <= 0.0 { return 0.0; }
    let shortest = if sounding > 0.0 { sounding } else { length };
    QUARTER * (4.0 * shortest.min(1.0)).sqrt() * (length / shortest).min(4.0)
}

impl Spacing {
    pub fn new(plans: &[VoicePlan<'_>]) -> Self {
        let measures = plans.iter().map(|p| p.openings.len()).max().unwrap_or(0).max(1);
        let mut entries: Vec<_> = plans.iter().enumerate()
            .flat_map(|(voice, plan)| plan.items.iter().map(move |item| (item.key, voice, item))).collect();
        entries.sort_by_key(|(key, voice, _)| (*key, *voice));

        let mut columns: Vec<Column> = Vec::new();
        // End and length of each note still sounding in this measure, and the
        // latest end.
        let mut sounding: Vec<(f64, f64)> = Vec::new();
        let mut latest: f64 = 0.0;
        let mut previous: Option<(u32, f64)> = None;
        for group in entries.chunk_by(|a, b| a.0 == b.0) {
            let key = group[0].0;
            if previous.is_none_or(|(measure, _)| measure != key.measure) {
                sounding.clear();
                latest = 0.0;
                previous = None;
            }
            let onset = match key.place {
                Place::At(t) => t as f64 / 1e6,
                Place::Close => latest,
                Place::Lead => 0.0,
            };
            let natural = previous.map_or(0.0, |(_, from)| {
                sounding.retain(|(end, _)| *end > from + 1e-6);
                let shortest = sounding.iter()
                    .map(|(_, length)| *length).fold(f64::INFINITY, f64::min);
                natural(onset - from, if shortest.is_finite() { shortest } else { 0.0 })
            });
            if matches!(key.place, Place::At(_)) {
                previous = Some((key.measure, onset));
                sounding.extend(group.iter().filter(|(_, _, item)| item.length > 0.0)
                    .map(|(_, _, item)| (onset + item.length, item.length)));
                latest = sounding.iter().map(|(end, _)| *end).fold(latest, f64::max);
            }
            let mut cells: Vec<(usize, Room)> = Vec::new();
            let mut bar: Option<(f64, f64)> = None;
            for (_, voice, item) in group {
                match cells.last_mut() {
                    Some((last, room)) if last == voice => {
                        room.ink = (room.ink.0.max(item.room.ink.0), room.ink.1.max(item.room.ink.1));
                        room.opening = room.opening.max(item.room.opening);
                        room.lyric = room.lyric.max_with(item.room.lyric);
                        room.symbol = room.symbol.max_with(item.room.symbol);
                    }
                    _ => cells.push((*voice, item.room)),
                }
                if let Mark::Bar(line) = &item.mark {
                    let (full, last) = bar.unwrap_or_default();
                    bar = Some((full.max(bar_width(line)), last.max(bar_width(&bar_before_break(line)))));
                }
            }
            columns.push(Column { key, natural, cells, bar });
        }

        let starts: Vec<usize> = (0..=measures)
            .map(|m| columns.partition_point(|c| (c.key.measure as usize) < m)).collect();
        let mut breaks: Vec<usize> = (0..=measures).collect();
        let inside: std::collections::HashSet<usize> =
            plans.iter().flat_map(|p| p.inside_rest.iter().map(|m| *m as usize)).collect();
        breaks.retain(|m| *m == 0 || *m == measures || !inside.contains(m));

        let prefixes = (0..measures).map(|m| prefix(plans, m)).collect();
        let mut spacing = Spacing { columns, starts, prefixes, widths: Vec::new(), voices: plans.len(), breaks };
        spacing.widths = (0..measures).map(|m| spacing.place(m..m + 1, 0.0, 1.0, false).1).collect();
        spacing
    }

    /// The opening of the first system.
    pub fn opening(&self) -> Prefix {
        self.prefixes[0]
    }

    pub fn measures(&self) -> usize {
        self.widths.len()
    }

    /// Place the columns of `measures` after `from`. Returns each x and the
    /// right edge.
    fn place(&self, measures: Range<usize>, from: f64, stretch: f64, ends_system: bool) -> (Vec<(Key, f64)>, f64) {
        let columns = &self.columns[self.starts[measures.start]..self.starts[measures.end]];
        let mut xs = Vec::with_capacity(columns.len());
        // Right edges so far of each voice: ink, lyrics, symbols.
        let mut edges = vec![[f64::NEG_INFINITY; 3]; self.voices];
        let mut barline = from;
        let mut previous: Option<f64> = None;
        for (i, column) in columns.iter().enumerate() {
            // The changes that open a system are part of its prefix.
            let opens = ends_system && measures.start == column.key.measure as usize;
            let left = |room: &Room| room.ink.0 - if opens { room.opening } else { 0.0 };
            let mut x = previous.map_or(barline, |p| p + column.natural * stretch);
            let width = if let Some((full, last)) = column.bar {
                let edge = edges.iter().flatten().copied().fold(f64::NEG_INFINITY, f64::max);
                let changes = column.cells.iter().map(|(_, room)| left(room)).fold(0.0, f64::max);
                x = x.max(edge + BEFORE_BAR + changes)
                    .max(barline + changes + if i == 0 { 0.0 } else { plan::BAR_GAP });
                if ends_system && i + 1 == columns.len() { last } else { full }
            } else {
                for (voice, room) in &column.cells {
                    let edges = &edges[*voice];
                    let gap = if i == 0 && ends_system { 0.0 } else { AFTER_BAR };
                    x = x.max(edges[0] + INK_GAP + left(room)).max(barline + gap + left(room));
                    if room.lyric.is_some() { x = x.max(edges[1] + TEXT_GAP); }
                    if room.symbol.is_some() { x = x.max(edges[2] + TEXT_GAP); }
                }
                0.0
            };
            xs.push((column.key, x));
            if column.bar.is_some() {
                barline = x + width;
                previous = None;
                edges.fill([f64::NEG_INFINITY; 3]);
                for (voice, room) in &column.cells {
                    if let Some(width) = room.symbol { edges[*voice][2] = x + width; }
                }
            } else {
                previous = Some(x);
                for (voice, room) in &column.cells {
                    edges[*voice][0] = x + room.ink.1;
                    if let Some(width) = room.lyric { edges[*voice][1] = x + width; }
                    if let Some(width) = room.symbol { edges[*voice][2] = x + width; }
                }
            }
        }
        let edge = edges.iter().flatten().copied().fold(barline, f64::max);
        (xs, edge)
    }

    fn system(&self, measures: Range<usize>, stretch: f64) -> System {
        let prefix = self.prefixes[measures.start];
        let (xs, end) = self.place(measures.clone(), prefix.end, stretch, true);
        System { measures, prefix, xs, end }
    }

    /// Everything on one line at normal spacing.
    pub fn one_system(&self) -> System {
        self.system(0..self.measures(), 1.0)
    }

    /// Fill systems from the left, so adding music at the end leaves the
    /// earlier systems alone. `width` excludes the margins.
    pub fn systems(&self, width: f64) -> Vec<System> {
        let mut systems = Vec::new();
        let mut next = 0;
        while next + 1 < self.breaks.len() {
            let from = self.breaks[next];
            let mut used = self.prefixes[from].end;
            let mut to = next;
            while to + 1 < self.breaks.len() {
                used += self.widths[self.breaks[to]..self.breaks[to + 1]].iter().sum::<f64>();
                if to > next && used > width { break; }
                to += 1;
            }
            let measures = from..self.breaks[to];
            next = to;
            systems.push(self.justify(measures, width));
        }
        systems
    }

    /// Stretch or squeeze a system until it ends at `width`.
    fn justify(&self, measures: Range<usize>, width: f64) -> System {
        let last = measures.end == self.measures();
        let normal = self.system(measures.clone(), 1.0);
        if normal.end <= width && last && normal.end < width * RAGGED {
            return normal;
        }
        let end = |stretch: f64| self.place(measures.clone(), normal.prefix.end, stretch, true).1;
        let (mut low, mut high) = (TIGHTEST, 1.0);
        if normal.end < width {
            (low, high) = (1.0, 2.0);
            while end(high) < width && high < 64.0 { (low, high) = (high, high * 2.0); }
        }
        // The right edge never moves left as the stretch grows.
        for _ in 0..24 {
            let middle = (low + high) / 2.0;
            if end(middle) > width { high = middle; } else { low = middle; }
        }
        self.system(measures, low)
    }
}

trait MaxWith {
    fn max_with(self, other: Self) -> Self;
}

impl MaxWith for Option<f64> {
    fn max_with(self, other: Self) -> Self {
        self.into_iter().chain(other).reduce(f64::max)
    }
}

/// Lay out the opening of a system that starts at `measure`.
fn prefix(plans: &[VoicePlan<'_>], measure: usize) -> Prefix {
    let openings: Vec<&Opening> = plans.iter().filter_map(|p| p.openings.get(measure)).collect();
    let widest = |f: &dyn Fn(&Opening) -> f64| openings.iter().map(|o| f(o)).fold(0.0, f64::max);
    let key = 3.9;
    let signature = widest(&|o| o.key.len() as f64);
    let meter = key + if signature > 0.0 { signature + 0.5 } else { 0.0 };
    let meter_width = widest(&|o| o.meter.as_ref().map_or(0.0, plan::meter_width));
    let repeat = meter + if meter_width > 0.0 { meter_width + 0.8 } else { 0.0 };
    let repeats = plans.iter().any(|plan| repeats_into(plan, measure));
    let end = repeat + if repeats { bar_width(&Bar::RepeatStart) + 0.4 } else { 0.3 };
    Prefix { key, meter, repeat, end }
}

/// Whether the barline before `measure` opens a repeat.
pub(super) fn repeats_into(plan: &VoicePlan<'_>, measure: usize) -> bool {
    let Some(before) = measure.checked_sub(1) else { return false };
    let key = Key { measure: before as u32, place: Place::Close };
    let from = plan.items.partition_point(|item| item.key.measure < key.measure);
    plan.items[from..].iter().take_while(|item| item.key.measure == key.measure)
        .any(|item| item.key == key && matches!(&item.mark, Mark::Bar(bar) if repeats_after_break(bar)))
}
