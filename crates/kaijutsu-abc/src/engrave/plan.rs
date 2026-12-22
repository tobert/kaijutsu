//! Reads a voice into timed items, settling everything that does not depend
//! on the width of the page.
//!
//! Lengths are in staff spaces. Staff positions count staff spaces down from
//! the top line. Times are in whole notes.

use super::font::font_cache;
use super::ir::text_width;
use super::kit::KitPitches;
use super::smufl;
use crate::ast::{
    Accidental, Bar, Clef, Decoration, Duration, Element, Header, InfoField, Meter, Note, NoteName, Rest, Tempo, UnitLength, Voice,
};

pub(super) const LYRIC_SIZE: f64 = 1.1;
pub(super) const SYMBOL_SIZE: f64 = 1.2;
pub(super) const GRACE_SCALE: f64 = 0.6;
/// Gap between an accidental and what it precedes.
const ACCIDENTAL_GAP: f64 = 0.2;

/// Where an item sits: its measure, then its place in that measure.
/// Items of different voices with equal keys share a column.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) struct Key {
    pub measure: u32,
    pub place: Place,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum Place {
    /// A barline before the measure's first note, counted from the left.
    Lead,
    /// Millionths of a whole note after the start of the measure, so sums of
    /// tuplet lengths meet the straight notes they line up with.
    At(i64),
    /// The barline that ends the measure.
    Close,
}

pub(super) fn at(onset: f64) -> Place {
    Place::At((onset * 1e6).round() as i64)
}

/// A written length: the plain note value and its dots.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Value {
    /// Base two logarithm of the plain value: 0 whole, -2 quarter, -3 eighth.
    pub log2: i32,
    pub dots: usize,
}

impl Value {
    /// Lengths with no single written value round down to a plain one.
    pub fn of(length: f64) -> Self {
        if length <= 0.0 || !length.is_finite() {
            return Value { log2: -2, dots: 0 };
        }
        let log2 = (length.log2() + 1e-9).floor() as i32;
        let ratio = length / 2f64.powi(log2);
        let dots = [1.0, 1.5, 1.75, 1.875].iter().position(|r| (ratio - r).abs() < 1e-6).unwrap_or(0);
        Value { log2, dots }
    }

    /// Flags on a single note, or beams on a beamed one.
    pub fn flags(self) -> usize {
        (-2 - self.log2).clamp(0, 4) as usize
    }

    pub fn has_stem(self) -> bool {
        self.log2 < 0
    }

    fn head(self) -> u32 {
        match self.log2 {
            1.. => smufl::HEAD_BREVE,
            0 => smufl::HEAD_WHOLE,
            -1 => smufl::HEAD_HALF,
            _ => smufl::HEAD_FILLED,
        }
    }

    fn rest(self) -> u32 {
        match self.log2 {
            1.. => smufl::REST_BREVE,
            0 => smufl::REST_WHOLE,
            -1 => smufl::REST_HALF,
            -2 => smufl::REST_QUARTER,
            -3 => smufl::REST_8,
            -4 => smufl::REST_16,
            -5 => smufl::REST_32,
            _ => smufl::REST_64,
        }
    }
}

/// A notehead with its accidental.
#[derive(Clone, Copy, Debug)]
pub(super) struct Head {
    pub pos: f64,
    pub codepoint: u32,
    /// Offset from the note's x when a second pushes the head aside.
    pub dx: f64,
    /// The accidental and its offset from the note's x.
    pub accidental: Option<(u32, f64)>,
}

#[derive(Debug)]
pub(super) struct Sound {
    /// Top to bottom.
    pub heads: Vec<Head>,
    pub value: Value,
    pub stem_up: bool,
    pub beamed: bool,
    pub decorations: Vec<Decoration>,
    /// Verse number and text.
    pub syllables: Vec<(usize, String)>,
}

impl Sound {
    pub fn top(&self) -> f64 {
        self.heads.first().map_or(2.0, |h| h.pos)
    }

    pub fn bottom(&self) -> f64 {
        self.heads.last().map_or(2.0, |h| h.pos)
    }

    pub fn head_width(&self) -> f64 {
        self.heads.first().map_or(0.0, |h| font_cache().width(h.codepoint))
    }

    /// How far the staff's middle line is exceeded below versus above.
    fn lean(&self) -> (f64, f64) {
        (self.bottom() - 2.0, 2.0 - self.top())
    }

    /// Move heads a second apart to opposite sides of the stem, and stack
    /// accidentals leftward where they would touch.
    fn arrange(&mut self) {
        let width = self.head_width();
        let count = self.heads.len();
        let mut previous: Option<(f64, bool)> = None;
        for i in 0..count {
            // Start from the head at the free end of the stem's note side.
            let head = &mut self.heads[if self.stem_up { count - 1 - i } else { i }];
            let aside = previous.is_some_and(|(pos, aside)| !aside && (head.pos - pos).abs() < 0.75);
            head.dx = match (aside, self.stem_up) {
                (false, _) => 0.0,
                (true, true) => width,
                (true, false) => -width,
            };
            previous = Some((head.pos, aside));
        }
        let left = self.heads.iter().map(|h| h.dx).fold(0.0, f64::min);
        // Lowest staff position used so far, for each accidental column.
        let mut columns: Vec<f64> = Vec::new();
        let widest = self.heads.iter().filter_map(|h| h.accidental)
            .map(|(cp, _)| font_cache().width(cp)).fold(0.0, f64::max);
        for head in &mut self.heads {
            let Some((codepoint, dx)) = &mut head.accidental else { continue };
            let column = columns.iter().position(|low| head.pos - low >= 3.0).unwrap_or_else(|| {
                columns.push(f64::NEG_INFINITY);
                columns.len() - 1
            });
            columns[column] = head.pos;
            *dx = left - ACCIDENTAL_GAP - font_cache().width(*codepoint) - column as f64 * (widest + 0.1);
        }
    }
}

/// A clef, key or meter change ahead of an item.
#[derive(Clone, Debug)]
pub(super) enum Change {
    Clef(Clef),
    /// Accidentals to draw: glyph and staff position.
    Key(Vec<(u32, f64)>),
    Meter(Meter),
}

impl Change {
    pub fn width(&self) -> f64 {
        match self {
            Change::Clef(_) => 3.0,
            Change::Key(marks) if marks.is_empty() => 0.0,
            Change::Key(marks) => marks.len() as f64 + 0.5,
            Change::Meter(Meter::None) => 0.0,
            Change::Meter(meter) => meter_width(meter) + 0.8,
        }
    }
}

#[derive(Debug)]
pub(super) enum Mark {
    Sound(Sound),
    Rest { codepoint: u32, pos: f64, dots: usize },
    /// An invisible rest.
    Silence,
    /// Whole measures of rest, drawn as one bar up to the closing barline.
    Measures { count: u16, visible: bool },
    Bar(Bar),
}

/// A mark above the staff that speaks for the whole score, or for a barline.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Direction {
    Tempo(Tempo),
    /// A boxed section letter.
    Rehearsal(String),
    /// A glyph centered on its item, such as a segno on a barline.
    Sign(u32),
    Words(String),
}

/// Horizontal room an item needs on each side of its x, by layer. Marks in
/// different layers pass over each other.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Room {
    pub ink: (f64, f64),
    /// Part of the left room taken by changes that open a measure.
    pub opening: f64,
    pub lyric: Option<f64>,
    pub symbol: Option<f64>,
}

#[derive(Debug)]
pub(super) struct Item<'a> {
    pub key: Key,
    /// Whole notes since the start of the voice.
    pub time: f64,
    /// Sounding length.
    pub length: f64,
    pub mark: Mark,
    pub changes: Vec<Change>,
    /// Slashed or not, and the grace notes themselves.
    pub grace: Option<(bool, Vec<Head>)>,
    pub symbols: Vec<&'a str>,
    pub directions: Vec<Direction>,
    /// No note of this measure comes earlier. When the measure starts a
    /// system, the changes here belong to the system's own clef and key.
    pub opens_measure: bool,
    pub room: Room,
}

/// A tie or slur between two items.
pub(super) struct Curve {
    pub from: usize,
    pub to: usize,
    /// Staff positions of the tied heads. `None` for a slur.
    pub tie: Option<(f64, f64)>,
}

/// A crescendo or diminuendo wedge under a run of notes.
pub(super) struct Hairpin {
    pub from: usize,
    pub to: usize,
    pub grows: bool,
}

pub(super) struct Tuplet {
    pub number: u8,
    pub first: usize,
    pub last: usize,
}

/// An ending bracket between two barline items.
pub(super) struct Ending {
    pub label: String,
    pub from: usize,
    pub to: Option<usize>,
}

/// What a system starting at a measure shows ahead of its first note.
#[derive(Clone)]
pub(super) struct Opening {
    pub clef: Clef,
    pub key: Vec<(u32, f64)>,
    /// Set when the meter is announced here.
    pub meter: Option<Meter>,
}

pub(super) struct VoicePlan<'a> {
    pub items: Vec<Item<'a>>,
    pub beams: Vec<Vec<usize>>,
    pub curves: Vec<Curve>,
    pub tuplets: Vec<Tuplet>,
    pub hairpins: Vec<Hairpin>,
    /// First and last note of each glissando.
    pub slides: Vec<(usize, usize)>,
    pub endings: Vec<Ending>,
    /// One per measure.
    pub openings: Vec<Opening>,
    /// Measures that start inside a multi-measure rest.
    pub inside_rest: Vec<u32>,
    /// Length of the voice.
    pub length: f64,
}

impl VoicePlan<'_> {
    /// Grow `lengths` to hold this voice: the length of each measure in whole
    /// notes.
    pub fn measure(&self, lengths: &mut [f64]) {
        for item in &self.items {
            let Place::At(onset) = item.key.place else { continue };
            let bars = match item.mark { Mark::Measures { count, .. } => count.max(1) as usize, _ => 1 };
            let end = onset as f64 / 1e6 + item.length / bars as f64;
            for length in lengths.iter_mut().skip(item.key.measure as usize).take(bars) { *length = length.max(end); }
        }
    }
}

// --- Clefs, keys and meters -------------------------------------------------

/// The clef's glyph and the staff position of its reference line.
pub(super) fn clef_glyph(clef: Clef) -> (u32, f64) {
    match clef {
        Clef::Treble => (smufl::G_CLEF, 3.0),
        Clef::Bass => (smufl::F_CLEF, 1.0),
        Clef::Alto => (smufl::C_CLEF, 2.0),
        Clef::Tenor => (smufl::C_CLEF, 1.0),
        Clef::Percussion => (smufl::PERCUSSION_CLEF, 2.0),
    }
}

/// Staff position of a pitch. ABC octave 0 is the octave of middle C.
fn staff_position(pitch: NoteName, octave: i8, clef: Clef) -> f64 {
    let step = i32::from(octave) * 7 + pitch as i32;
    // The step on the middle line: B4, D3, C4, A3.
    let middle = match clef {
        Clef::Treble => 6,
        Clef::Bass => -6,
        Clef::Alto => 0,
        Clef::Tenor => -2,
        Clef::Percussion => unreachable!("a kit note takes its position from its drum"),
    };
    f64::from(middle - step) * 0.5 + 2.0
}

/// Glyphs and staff positions of a key signature.
fn key_signature(key: &crate::ast::Key, clef: Clef) -> Vec<(u32, f64)> {
    use NoteName::*;
    if clef == Clef::Percussion { return Vec::new(); }
    let (count, sharp) = key.signature();
    let (order, accidental) = if sharp {
        ([F, C, G, D, A, E, B], Accidental::Sharp)
    } else {
        ([B, E, A, D, G, C, F], Accidental::Flat)
    };
    let mut marks: Vec<_> = order.into_iter().take(count.max(0) as usize).map(|letter| (letter, accidental)).collect();
    // `K:D =c` and `K:C exp ^f` change the signature note by note.
    for (accidental, letter) in &key.explicit_accidentals {
        marks.retain(|(marked, _)| marked != letter);
        if *accidental != Accidental::Natural { marks.push((*letter, *accidental)); }
    }
    marks.into_iter()
        .map(|(letter, accidental)| (accidental_glyph(accidental), signature_position(letter, accidental, clef)))
        .collect()
}

/// Where a signature marks a letter. The pattern is the treble one moved to
/// the clef, except tenor sharps, which would leave the staff.
fn signature_position(letter: NoteName, accidental: Accidental, clef: Clef) -> f64 {
    // C D E F G A B
    const SHARPS: [f64; 7] = [1.5, 1.0, 0.5, 0.0, -0.5, 2.5, 2.0];
    const FLATS: [f64; 7] = [1.5, 1.0, 0.5, 3.5, 3.0, 2.5, 2.0];
    const TENOR_SHARPS: [f64; 7] = [1.0, 0.5, 0.0, 3.0, 2.5, 2.0, 1.5];
    let sharp = matches!(accidental, Accidental::Sharp | Accidental::DoubleSharp);
    let shift = match clef {
        Clef::Bass => 1.0,
        Clef::Alto => 0.5,
        Clef::Tenor if sharp => return TENOR_SHARPS[letter as usize],
        Clef::Tenor => -0.5,
        Clef::Treble | Clef::Percussion => 0.0,
    };
    shift + if sharp { SHARPS } else { FLATS }[letter as usize]
}

/// The numerals of a meter row, as glyphs.
pub(super) fn digits(number: u8) -> impl Iterator<Item = u32> {
    number.to_string().into_bytes().into_iter().map(|d| smufl::TIME_0 + u32::from(d - b'0'))
}

pub(super) fn digits_width(number: u8) -> f64 {
    digits(number).map(|cp| font_cache().width(cp)).sum()
}

pub(super) fn meter_width(meter: &Meter) -> f64 {
    match meter {
        Meter::None => 0.0,
        Meter::Common | Meter::Cut => font_cache().width(smufl::TIME_COMMON),
        Meter::Simple { numerator, denominator } => digits_width(*numerator).max(digits_width(*denominator)),
    }
}

fn accidental_glyph(accidental: Accidental) -> u32 {
    match accidental {
        Accidental::Sharp => smufl::SHARP,
        Accidental::Flat => smufl::FLAT,
        Accidental::Natural => smufl::NATURAL,
        Accidental::DoubleSharp => smufl::DOUBLE_SHARP,
        Accidental::DoubleFlat => smufl::DOUBLE_FLAT,
    }
}

/// Staff position of a General MIDI drum, and whether its head is a cross.
fn drum_position(pitch: u8) -> (f64, bool) {
    match pitch {
        35 | 36 => (3.5, false),           // bass drums
        38 | 40 => (1.5, false),           // snares
        37 | 39 => (1.5, true),            // side stick, hand clap
        41 => (3.0, false),                // toms, low to high
        43 => (2.5, false),
        45 => (2.0, false),
        47 => (1.0, false),
        48 => (0.5, false),
        50 => (0.0, false),
        42 | 46 => (-0.5, true),           // closed and open hi-hat
        44 => (4.5, true),                 // pedal hi-hat
        49 | 52 | 55 | 57 => (-1.0, true), // crash, china, splash
        51 | 53 | 59 => (0.0, true),       // ride and bell
        _ => (2.0, false),                 // other percussion on the middle line
    }
}

/// Clef of a voice: its own, then the key field's, then percussion on General
/// MIDI channel 10, then treble.
fn voice_clef(header: &Header, voice: &Voice) -> Clef {
    header.voice_defs.iter()
        .find(|def| voice.id.as_ref() == Some(&def.id))
        .and_then(|def| def.clef)
        .or(header.key.clef)
        .or_else(|| (header.midi_channel == Some(9)).then_some(Clef::Percussion))
        .unwrap_or(Clef::Treble)
}

fn length_of(duration: &Duration, unit: &UnitLength) -> f64 {
    f64::from(duration.numerator) * f64::from(unit.numerator)
        / (f64::from(duration.denominator.max(1)) * f64::from(unit.denominator.max(1)))
}

/// Text of an ending bracket: `1,3,5-7`. `None` for bars that open no ending.
fn ending_label(bar: &Bar) -> Option<String> {
    let numbers = match bar {
        Bar::FirstEnding => &[1][..],
        Bar::SecondEnding => &[2],
        Bar::NthEnding(numbers) => numbers,
        _ => return None,
    };
    let mut runs: Vec<(u8, u8)> = Vec::new();
    for &n in numbers {
        match runs.last_mut() {
            Some(last) if last.1.checked_add(1) == Some(n) => last.1 = n,
            _ => runs.push((n, n)),
        }
    }
    let runs: Vec<_> = runs.iter()
        .map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect();
    Some(runs.join(","))
}

/// An annotation or chord symbol: its text, and whether it goes below.
pub(super) fn symbol_text(symbol: &str) -> (&str, bool) {
    match symbol.as_bytes().first() {
        Some(b'_') => (&symbol[1..], true),
        Some(b'^' | b'<' | b'>' | b'@') => (&symbol[1..], false),
        _ => (symbol, false),
    }
}

// --- Lyrics -----------------------------------------------------------------

enum Lyric {
    Syllable(String),
    /// `*` or `_`: a note without text of its own.
    Skip,
    /// `|`: go on at the next measure.
    NextMeasure,
}

/// Split a `w:` line. `~` joins words under one note and `\-` is a hyphen
/// inside a syllable.
fn lyrics(text: &str) -> Vec<Lyric> {
    let mut out = Vec::new();
    let mut syllable = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let after = match c {
            '~' => { if !syllable.is_empty() { syllable.push(' '); } continue; }
            '\\' if chars.peek() == Some(&'-') => { chars.next(); syllable.push('-'); continue; }
            '-' if syllable.is_empty() => Some(Lyric::Skip),
            '-' => { syllable.push('-'); None }
            '*' | '_' => Some(Lyric::Skip),
            '|' => Some(Lyric::NextMeasure),
            c if c.is_whitespace() => None,
            c => { syllable.push(c); continue; }
        };
        if !syllable.is_empty() { out.push(Lyric::Syllable(std::mem::take(&mut syllable))); }
        out.extend(after);
    }
    if !syllable.is_empty() { out.push(Lyric::Syllable(syllable)); }
    out
}

// --- Reading a voice --------------------------------------------------------

/// A longer rest stays one mark, so a mistyped count cannot fill the page.
const LONGEST_WRITTEN_REST: u16 = 64;

/// How the notation will be read.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Reading {
    /// On a page: overlays sound together and the last bar is a final bar.
    Page,
    /// On a page with other staves, where a long rest is written bar by bar
    /// so it lines up with the parts that play.
    Part,
    /// Against a clock: the same order and timing as MIDI playback.
    Playback,
}

struct Reader<'a> {
    plan: VoicePlan<'a>,
    header: &'a Header,
    reading: Reading,
    clef: Clef,
    key: crate::ast::Key,
    unit: UnitLength,
    meter: Meter,
    kit: KitPitches,
    measure: u32,
    onset: f64,
    /// The measure has a note or rest.
    sounding: bool,
    /// Sounding over written length inside a tuplet.
    ratio: f64,
    changes: Vec<Change>,
    grace: Option<(bool, Vec<Head>)>,
    symbols: Vec<&'a str>,
    directions: Vec<Direction>,
    decorations: Vec<Decoration>,
    /// Open hairpin: its first note, once read, and whether it grows.
    hairpin: Option<(Option<usize>, bool)>,
    slide: Option<usize>,
    beam: Vec<usize>,
    ties: Vec<(NoteName, i8, usize, f64)>,
    /// Item range and measure of each overlay layer after the first.
    overlays: Vec<(usize, u32)>,
    /// First item of the current source line.
    line: usize,
    /// Items of the last line with notes, and the verses it has so far.
    sung: (std::ops::Range<usize>, usize),
}

pub(super) fn read_voice<'a>(
    header: &'a Header, voice: &Voice, elements: &'a [Element], reading: Reading,
) -> VoicePlan<'a> {
    let clef = voice_clef(header, voice);
    let mut reader = Reader {
        plan: VoicePlan {
            items: Vec::new(), beams: Vec::new(), curves: Vec::new(), tuplets: Vec::new(),
            hairpins: Vec::new(), slides: Vec::new(),
            endings: Vec::new(), openings: Vec::new(), inside_rest: Vec::new(), length: 0.0,
        },
        header,
        reading,
        clef,
        key: header.key.clone(),
        unit: header.unit_length.unwrap_or_default(),
        meter: header.meter.clone().unwrap_or(Meter::Common),
        kit: KitPitches::new(&header.key, crate::midi::pitch_offset(header, voice)),
        measure: 0,
        onset: 0.0,
        sounding: false,
        ratio: 1.0,
        changes: Vec::new(),
        grace: None,
        symbols: Vec::new(),
        directions: header.tempo.iter().filter(|_| reading != Reading::Playback).cloned().map(Direction::Tempo).collect(),
        decorations: Vec::new(),
        hairpin: None,
        slide: None,
        beam: Vec::new(),
        ties: Vec::new(),
        overlays: Vec::new(),
        line: 0,
        sung: (0..0, 0),
    };
    reader.open_measure();
    reader.read(elements);
    reader.finish()
}

impl<'a> Reader<'a> {
    fn read(&mut self, elements: &'a [Element]) {
        for element in elements {
            match element {
                Element::Note(note) =>
                    self.sound(std::slice::from_ref(note), &note.duration),
                Element::Chord(chord) => self.sound(&chord.notes, &chord.duration),
                Element::Rest(rest) => self.rest(rest),
                Element::Bar(bar) => self.bar(bar),
                Element::Tuplet(tuplet) => {
                    self.end_beam();
                    let first = self.plan.items.len();
                    let outside = self.ratio;
                    self.ratio *= f64::from(tuplet.q) / f64::from(tuplet.p.max(1));
                    self.read(&tuplet.elements);
                    self.ratio = outside;
                    self.end_beam();
                    if self.plan.items.len() > first {
                        let last = self.plan.items.len() - 1;
                        self.plan.tuplets.push(Tuplet { number: tuplet.p, first, last });
                    }
                }
                Element::SlurGroup { elements } => {
                    let before = self.plan.items.len();
                    self.read(elements);
                    let is_sound = |i: &usize| matches!(self.plan.items[*i].mark, Mark::Sound(_));
                    let mut notes = (before..self.plan.items.len()).filter(is_sound);
                    if let (Some(from), Some(to)) = (notes.next(), notes.next_back()) {
                        self.plan.curves.push(Curve { from, to, tie: None });
                    }
                }
                Element::GraceNotes { acciaccatura, notes } => {
                    let heads: Vec<Head> = notes.iter().map(|note| {
                        let drum = (self.clef == Clef::Percussion).then(|| self.kit.grace(note));
                        self.head(note, smufl::HEAD_FILLED, drum)
                    }).collect();
                    match &mut self.grace {
                        Some((_, before)) => before.extend(heads),
                        None => self.grace = Some((*acciaccatura, heads)),
                    }
                }
                Element::ChordSymbol(text) => self.symbols.push(text),
                Element::Decoration(decoration) => self.decoration(decoration),
                Element::InlineField(field) => self.field(field),
                Element::Lyrics { aligned: true, text } => self.lyrics(text),
                Element::Overlay { .. } if self.reading != Reading::Playback => {
                    self.end_beam();
                    self.ties.clear();
                    self.onset = 0.0;
                    self.overlays.push((self.plan.items.len(), self.measure));
                }
                Element::LineBreak => {
                    self.end_beam();
                    if self.plan.items.len() > self.line {
                        self.sung = (self.line..self.plan.items.len(), 0);
                        self.line = self.plan.items.len();
                    }
                }
                Element::Space | Element::VoiceSwitch(_) | Element::Overlay { .. } => self.end_beam(),
                Element::Lyrics { aligned: false, .. } | Element::SymbolLine(_) => {}
            }
        }
    }

    fn decoration(&mut self, decoration: &Decoration) {
        match decoration {
            Decoration::Crescendo { start: true } => self.hairpin = Some((None, true)),
            Decoration::Diminuendo { start: true } => self.hairpin = Some((None, false)),
            // The end is written after the last note (§4.14).
            Decoration::Crescendo { start: false } | Decoration::Diminuendo { start: false } => {
                let last = self.plan.items.iter().rposition(|item| matches!(item.mark, Mark::Sound(_)));
                if let (Some((Some(from), grows)), Some(to)) = (self.hairpin.take(), last) {
                    self.plan.hairpins.push(Hairpin { from, to, grows });
                }
            }
            other => self.decorations.push(other.clone()),
        }
    }

    /// Marks among the pending decorations that a rest or barline can carry.
    fn take_signs(&mut self) -> Vec<Direction> {
        let mut signs = Vec::new();
        self.decorations.retain(|decoration| {
            let sign = direction_of(decoration);
            let keep = sign.is_none();
            signs.extend(sign);
            keep
        });
        signs
    }

    fn open_measure(&mut self) {
        let index = self.measure as usize;
        let opening = Opening {
            clef: self.clef,
            key: key_signature(&self.key, self.clef),
            meter: if index == 0 && self.changes.is_empty() {
                self.header.meter.clone()
            } else {
                self.changes.iter().rev().find_map(|change| match change {
                    Change::Meter(meter) => Some(meter.clone()),
                    _ => None,
                }).or_else(|| (index == 0).then(|| self.header.meter.clone()).flatten())
            },
        };
        self.plan.openings.truncate(index);
        while self.plan.openings.len() <= index {
            self.plan.openings.push(opening.clone());
        }
    }

    fn push(&mut self, place: Place, length: f64, mark: Mark) -> usize {
        let opens_measure = !self.sounding;
        if opens_measure && matches!(place, Place::At(_)) {
            self.open_measure();
        }
        // Changes and grace notes ahead of a barline wait for the next note.
        let bar = matches!(mark, Mark::Bar(_));
        self.plan.items.push(Item {
            key: Key { measure: self.measure, place },
            time: self.plan.length,
            length,
            mark,
            changes: if bar { Vec::new() } else { std::mem::take(&mut self.changes) },
            grace: if bar { None } else { self.grace.take() },
            symbols: std::mem::take(&mut self.symbols),
            directions: if bar { Vec::new() } else { std::mem::take(&mut self.directions) },
            opens_measure,
            room: Room::default(),
        });
        self.plan.items.len() - 1
    }

    fn advance(&mut self, length: f64) {
        self.sounding = true;
        self.onset += length;
        self.plan.length += length;
    }

    fn head(&self, note: &Note, plain: u32, drum: Option<u8>) -> Head {
        let (pos, codepoint, accidental) = match drum {
            Some(pitch) => {
                let (pos, cross) = drum_position(pitch);
                let codepoint = match plain {
                    head if !cross => head,
                    smufl::HEAD_WHOLE | smufl::HEAD_BREVE => smufl::CROSS_WHOLE,
                    smufl::HEAD_HALF => smufl::CROSS_HALF,
                    _ => smufl::CROSS_FILLED,
                };
                (pos, codepoint, None)
            }
            None => (staff_position(note.pitch, note.octave, self.clef), plain, note.accidental),
        };
        Head { pos, codepoint, dx: 0.0, accidental: accidental.map(|a| (accidental_glyph(a), 0.0)) }
    }

    fn sound(&mut self, notes: &[Note], duration: &Duration) {
        let written = length_of(duration, &self.unit);
        if notes.is_empty() {
            self.end_beam();
            self.push(at(self.onset), written * self.ratio, Mark::Silence);
            self.advance(written * self.ratio);
            return;
        }
        let value = Value::of(written);
        // Kit accidentals carry through the bar in source order, so read the
        // heads before sorting them.
        let mut heads = Vec::with_capacity(notes.len());
        for note in notes {
            let drum = (self.clef == Clef::Percussion).then(|| self.kit.note(note));
            heads.push(self.head(note, value.head(), drum));
        }
        let positions: Vec<f64> = heads.iter().map(|h| h.pos).collect();
        heads.sort_by(|a, b| a.pos.total_cmp(&b.pos));
        let mut decorations = std::mem::take(&mut self.decorations);
        decorations.extend(notes.iter().flat_map(|n| n.decorations.iter().cloned()));
        let named = |names: [&str; 3]| decorations.iter()
            .any(|d| matches!(d, Decoration::Other(name) if names.contains(&name.as_str())));
        let (slide_starts, slide_ends) = (named(["~(", "-(", "glissando("]), named(["~)", "-)", "glissando)"]));
        let length = written * self.ratio;
        let index = self.push(at(self.onset), length, Mark::Sound(Sound {
            heads, value, stem_up: false, beamed: false, decorations, syllables: Vec::new(),
        }));
        if slide_ends && let Some(from) = self.slide.take() { self.plan.slides.push((from, index)); }
        if slide_starts { self.slide = Some(index); }
        if let Some((from @ None, _)) = &mut self.hairpin { *from = Some(index); }

        let open = std::mem::take(&mut self.ties);
        for (note, &pos) in notes.iter().zip(&positions) {
            if let Some((_, _, from, start)) = open.iter().find(|(p, o, ..)| (*p, *o) == (note.pitch, note.octave)) {
                self.plan.curves.push(Curve { from: *from, to: index, tie: Some((*start, pos)) });
            }
            if note.tie { self.ties.push((note.pitch, note.octave, index, pos)); }
        }

        if value.flags() > 0 { self.beam.push(index); } else { self.end_beam(); }
        self.advance(length);
    }

    fn rest(&mut self, rest: &Rest) {
        let signs = self.take_signs();
        self.directions.extend(signs);
        self.end_beam();
        self.ties.clear();
        if let Some(count) = rest.multi_measure {
            let (n, d) = self.meter.to_fraction();
            let bar = f64::from(n) / f64::from(d.max(1));
            if self.reading == Reading::Part && (1..=LONGEST_WRITTEN_REST).contains(&count) {
                for i in 0..count {
                    if i > 0 { self.bar(&Bar::Single); }
                    let whole = Mark::Rest { codepoint: Value { log2: 0, dots: 0 }.rest(), pos: 1.0, dots: 0 };
                    self.push(at(self.onset), bar, if rest.visible { whole } else { Mark::Silence });
                    self.advance(bar);
                }
                return;
            }
            let length = f64::from(count) * bar;
            self.push(at(self.onset), length, Mark::Measures { count, visible: rest.visible });
            self.advance(length);
            for _ in 1..count {
                self.measure += 1;
                self.plan.inside_rest.push(self.measure);
            }
            return;
        }
        let written = length_of(&rest.duration, &self.unit);
        let value = Value::of(written);
        let mark = if rest.visible {
            // A whole rest hangs from the line above the middle one.
            let pos = if value.log2 == 0 { 1.0 } else { 2.0 };
            Mark::Rest { codepoint: value.rest(), pos, dots: value.dots }
        } else {
            Mark::Silence
        };
        self.push(at(self.onset), written * self.ratio, mark);
        self.advance(written * self.ratio);
    }

    fn bar(&mut self, bar: &Bar) {
        self.end_beam();
        self.kit.bar();
        let label = ending_label(bar);
        // The parser reads `:|2`, `|2` and `[2` alike. After music, a later
        // ending comes back from a repeat.
        let shape = match bar {
            Bar::SecondEnding | Bar::NthEnding(_) if self.sounding => Bar::RepeatEnd,
            Bar::FirstEnding | Bar::SecondEnding | Bar::NthEnding(_) => Bar::Single,
            other => other.clone(),
        };
        let index = match self.plan.items.last_mut() {
            // Barlines with nothing between them are drawn as one.
            Some(Item { mark: Mark::Bar(last), .. }) if !self.sounding => {
                merge_bars(last, shape);
                self.plan.items.len() - 1
            }
            _ => {
                let place = if self.sounding { Place::Close } else { Place::Lead };
                self.push(place, 0.0, Mark::Bar(shape))
            }
        };
        let signs = self.take_signs();
        self.plan.items[index].directions.extend(signs);
        if self.sounding {
            self.sounding = false;
            self.onset = 0.0;
            self.measure += 1;
        }
        // An ending runs to the next bar that is more than a plain line (§4.9).
        if !matches!(bar, Bar::Single)
            && let Some(ending) = self.plan.endings.last_mut().filter(|e| e.from < index)
        {
            ending.to.get_or_insert(index);
        }
        if let Some(label) = label {
            self.plan.endings.push(Ending { label, from: index, to: None });
        }
    }

    fn field(&mut self, field: &InfoField) {
        let value = field.value.trim();
        match field.field_type {
            'L' => if let Some(unit) = crate::midi::inline_unit_length(value) { self.unit = unit; },
            'M' => {
                self.meter = crate::midi::inline_meter(value);
                self.changes.push(Change::Meter(self.meter.clone()));
            }
            'Q' if self.reading != Reading::Playback => {
                let tempo = crate::parser::header::parse_tempo(value, &mut crate::feedback::FeedbackCollector::new());
                self.directions.push(Direction::Tempo(tempo));
            }
            'P' if self.reading != Reading::Playback && !value.is_empty() =>
                self.directions.push(Direction::Rehearsal(value.to_string())),
            'K' => {
                let mut feedback = crate::feedback::FeedbackCollector::new();
                let key = crate::parser::key::parse_key_field(value, &mut feedback);
                if let Some(clef) = key.clef.filter(|clef| *clef != self.clef) {
                    self.clef = clef;
                    self.changes.push(Change::Clef(clef));
                }
                // `[K:bass]` names a clef and leaves the key alone.
                if crate::parser::key::names_key(value) {
                    let mut marks = key_signature(&key, self.clef);
                    if marks.is_empty() {
                        marks = key_signature(&self.key, self.clef).into_iter()
                            .map(|(_, pos)| (smufl::NATURAL, pos)).collect();
                    }
                    self.kit.key(&key);
                    self.key = key;
                    self.changes.push(Change::Key(marks));
                }
            }
            _ => {}
        }
    }

    fn lyrics(&mut self, text: &str) {
        if self.plan.items.len() > self.line {
            self.sung = (self.line..self.plan.items.len(), 0);
            self.line = self.plan.items.len();
        }
        let (range, verse) = self.sung.clone();
        let mut notes = self.plan.items[range].iter_mut()
            .filter(|item| matches!(item.mark, Mark::Sound(_))).peekable();
        let mut measure = notes.peek().map_or(0, |item| item.key.measure);
        for lyric in lyrics(text) {
            match lyric {
                Lyric::NextMeasure => {
                    measure += 1;
                    while notes.next_if(|item| item.key.measure < measure).is_some() {}
                }
                Lyric::Skip => measure = notes.next().map_or(measure, |item| item.key.measure),
                Lyric::Syllable(text) => {
                    let Some(item) = notes.next() else { break };
                    measure = item.key.measure;
                    if let Mark::Sound(sound) = &mut item.mark { sound.syllables.push((verse, text)); }
                }
            }
        }
        self.sung.1 += 1;
    }

    fn end_beam(&mut self) {
        let beam = std::mem::take(&mut self.beam);
        if beam.len() > 1 { self.plan.beams.push(beam); }
    }

    fn finish(mut self) -> VoicePlan<'a> {
        self.end_beam();
        if self.reading != Reading::Playback { self.final_bar(); }
        let VoicePlan { items, beams, openings, .. } = &mut self.plan;
        let measures = items.last().map_or(1, |item| item.key.measure as usize + 1);
        openings.truncate(measures);
        // A closing rest covers measures that nothing opened.
        if let Some(last) = openings.last().cloned() {
            openings.resize(measures, Opening { meter: None, ..last });
        }

        let sound = |item: &mut Item<'a>, f: &mut dyn FnMut(&mut Sound)| {
            if let Mark::Sound(sound) = &mut item.mark { f(sound); }
        };
        for item in items.iter_mut() {
            sound(item, &mut |s| { let (down, up) = s.lean(); s.stem_up = down > up; });
        }
        for beam in beams.iter() {
            let (mut down, mut up) = (f64::MIN, f64::MIN);
            for &i in beam {
                sound(&mut items[i], &mut |s| { let l = s.lean(); down = down.max(l.0); up = up.max(l.1); });
            }
            for &i in beam {
                sound(&mut items[i], &mut |s| { s.stem_up = down > up; s.beamed = true; });
            }
        }
        // Overlaid layers point their stems apart.
        for &(split, measure) in &self.overlays {
            for (i, item) in items.iter_mut().enumerate().filter(|(_, item)| item.key.measure == measure) {
                sound(item, &mut |s| s.stem_up = i < split);
            }
        }
        for item in items.iter_mut() {
            sound(item, &mut Sound::arrange);
            item.room = room(item);
        }
        self.plan
    }

    /// End the tune on a thin and a thick line unless it chose its own ending.
    fn final_bar(&mut self) {
        if self.sounding {
            self.push(Place::Close, 0.0, Mark::Bar(Bar::End));
        } else if let Some(Item { key: Key { place: Place::Close, .. }, mark: Mark::Bar(bar @ Bar::Single), .. }) =
            self.plan.items.last_mut()
        {
            *bar = Bar::End;
        }
        let signs = self.take_signs();
        if let Some(Item { mark: Mark::Bar(_), directions, .. }) = self.plan.items.last_mut() { directions.extend(signs); }
    }
}

/// The mark above the staff for a decoration that directs the reader.
pub(super) fn direction_of(decoration: &Decoration) -> Option<Direction> {
    let name = match decoration {
        Decoration::Fermata => return Some(Direction::Sign(smufl::FERMATA)),
        Decoration::Other(name) => name.as_str(),
        _ => return None,
    };
    Some(match name {
        "segno" => Direction::Sign(smufl::SEGNO),
        "coda" => Direction::Sign(smufl::CODA),
        "breath" => Direction::Sign(smufl::BREATH),
        "D.C." | "D.S." => Direction::Words(name.to_string()),
        "fine" => Direction::Words("Fine".into()),
        "dacapo" => Direction::Words("Da Capo".into()),
        "dacoda" => Direction::Words("To Coda".into()),
        "D.C.alfine" => Direction::Words("D.C. al Fine".into()),
        "D.C.alcoda" => Direction::Words("D.C. al Coda".into()),
        "D.S.alfine" => Direction::Words("D.S. al Fine".into()),
        "D.S.alcoda" => Direction::Words("D.S. al Coda".into()),
        _ => return None,
    })
}

/// Room for one grace note.
pub(super) const GRACE_STEP: f64 = 1.0;

fn room(item: &Item<'_>) -> Room {
    let font = font_cache();
    let mut left: f64 = 0.0;
    let mut right: f64 = 0.0;
    let mut lyric = None;
    match &item.mark {
        Mark::Sound(sound) => {
            let width = sound.head_width();
            for head in &sound.heads {
                left = left.max(-head.dx);
                right = right.max(head.dx + width);
                if let Some((_, dx)) = head.accidental { left = left.max(-dx); }
            }
            if sound.value.dots > 0 { right += dots_width(sound.value.dots); }
            if sound.value.flags() > 0 && !sound.beamed && sound.stem_up { right = right.max(width + 1.0); }
            lyric = sound.syllables.iter().map(|(_, s)| text_width(s, LYRIC_SIZE)).reduce(f64::max);
        }
        Mark::Rest { codepoint, dots, .. } => right = font.width(*codepoint) + dots_width(*dots),
        Mark::Silence => {}
        Mark::Measures { .. } => right = 7.0,
        Mark::Bar(bar) => right = bar_width(bar),
    }
    left += grace_width(item) + changes_width(item);
    let symbol = item.symbols.iter().map(|s| text_width(symbol_text(s).0, SYMBOL_SIZE)).reduce(f64::max);
    let opening = if item.opens_measure { changes_width(item) } else { 0.0 };
    Room { ink: (left, right), opening, lyric, symbol }
}

pub(super) fn dots_width(dots: usize) -> f64 {
    if dots == 0 { 0.0 } else { 0.3 + dots as f64 * 0.55 }
}

/// Offset of each grace head from the left of its group.
pub(super) fn grace_offsets(heads: &[Head]) -> Vec<f64> {
    let mut next = 0.0;
    heads.iter().map(|head| {
        let x = next + if head.accidental.is_some() { 0.8 } else { 0.0 };
        next = x + GRACE_STEP;
        x
    }).collect()
}

pub(super) fn grace_width(item: &Item<'_>) -> f64 {
    item.grace.as_ref().map_or(0.0, |(_, heads)| grace_offsets(heads).last().map_or(0.0, |x| x + GRACE_STEP + 0.3))
}

pub(super) fn changes_width(item: &Item<'_>) -> f64 {
    let width: f64 = item.changes.iter().map(Change::width).sum();
    if width > 0.0 { width + 0.3 } else { 0.0 }
}

pub(super) const BAR_THIN: f64 = 0.1;
pub(super) const BAR_THICK: f64 = 0.3;
/// Gap between the lines and dots of one barline.
pub(super) const BAR_GAP: f64 = 0.3;
pub(super) const REPEAT_DOT: f64 = 0.18;

/// A stroke of a barline, left to right.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum BarPart { Thin, Thick, Dots }

impl BarPart {
    pub fn width(self) -> f64 {
        match self {
            BarPart::Thin => BAR_THIN,
            BarPart::Thick => BAR_THICK,
            BarPart::Dots => REPEAT_DOT * 2.0,
        }
    }
}

pub(super) fn bar_parts(bar: &Bar) -> &'static [BarPart] {
    use BarPart::*;
    match bar {
        Bar::Single | Bar::FirstEnding | Bar::SecondEnding | Bar::NthEnding(_) => &[Thin],
        Bar::Double => &[Thin, Thin],
        Bar::End => &[Thin, Thick],
        Bar::Start => &[Thick, Thin],
        Bar::RepeatStart => &[Thick, Thin, Dots],
        Bar::RepeatEnd => &[Dots, Thin, Thick],
        Bar::RepeatBoth => &[Dots, Thin, Thick, Thin, Dots],
    }
}

pub(super) fn bar_width(bar: &Bar) -> f64 {
    let parts = bar_parts(bar);
    parts.iter().map(|p| p.width()).sum::<f64>() + (parts.len() as f64 - 1.0) * BAR_GAP
}

/// Draw `next` into the barline just before it.
fn merge_bars(last: &mut Bar, next: Bar) {
    *last = match (&*last, next) {
        (_, Bar::Single) | (Bar::RepeatStart | Bar::RepeatBoth, _) => return,
        (Bar::RepeatEnd, Bar::RepeatStart | Bar::RepeatBoth) => Bar::RepeatBoth,
        (Bar::RepeatEnd, _) => return,
        (_, next) => next,
    };
}

/// The part of a barline that stays at the end of a system.
pub(super) fn bar_before_break(bar: &Bar) -> Bar {
    match bar {
        Bar::RepeatStart | Bar::Start => Bar::Single,
        Bar::RepeatBoth => Bar::RepeatEnd,
        other => other.clone(),
    }
}

/// Whether the system after a break at this barline starts with a repeat.
pub(super) fn repeats_after_break(bar: &Bar) -> bool {
    matches!(bar, Bar::RepeatStart | Bar::RepeatBoth)
}
