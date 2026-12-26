//! Music body parsing for ABC notation.

use std::collections::HashMap;

use winnow::prelude::*;

use crate::ast::{Bar, Element, InfoField, LinebreakMode, Tuplet, VoiceDef};
use crate::feedback::FeedbackCollector;
use crate::ParseMode;

/// Cap on nested U:-expansion to keep pathological definitions
/// (e.g. `U:A = A`) from blowing the stack. Real expansions are at
/// most a single decoration deep.
const MAX_U_EXPANSION_DEPTH: u8 = 8;

use super::note::{parse_chord, parse_chord_symbol, parse_note, parse_rest};

/// Characters reserved by ABC v2.1 §8.1 for future extensions. Current
/// software is instructed to ignore them with (at most) a warning.
const RESERVED_CHARS: &[char] = &['#', '*', ';', '?', '@'];

/// Skip whitespace (spaces and tabs) at the start of input, returning count
fn skip_spaces(input: &mut &str) -> usize {
    let start_len = input.len();
    *input = input.trim_start_matches([' ', '\t']);
    start_len - input.len()
}

/// Parse the body section of an ABC tune. Test-only thin wrapper over
/// [`parse_body_with_voices`] that discards the inline voice defs — the
/// production path always wants the voices, so only the unit tests below
/// use this shape.
#[cfg(test)]
pub fn parse_body(
    input: &str,
    collector: &mut FeedbackCollector,
    mode: ParseMode,
    linebreak: LinebreakMode,
    user_symbols: &mut HashMap<char, String>,
) -> Vec<Element> {
    parse_body_with_voices(input, collector, mode, linebreak, user_symbols).0
}

/// Like [`parse_body`], but also returns any voice definitions discovered
/// inline in the body — `V:T clef=bass name="Tenor"` switch lines that
/// carry attributes. The caller merges these into the header's voice
/// defs so the layout can resolve each voice's clef even when the tune
/// declares its voices in the body rather than the header.
pub fn parse_body_with_voices(
    input: &str,
    collector: &mut FeedbackCollector,
    mode: ParseMode,
    linebreak: LinebreakMode,
    user_symbols: &mut HashMap<char, String>,
) -> (Vec<Element>, Vec<VoiceDef>) {
    let mut voice_defs = Vec::new();
    let elements =
        parse_body_inner(input, collector, mode, linebreak, user_symbols, 0, &mut voice_defs);
    (elements, voice_defs)
}

// Recursive-descent state threaded across recursive calls: input cursor,
// diagnostics collector, parse config, mutable symbol/voice tables shared
// across the whole parse, and the recursion-depth guard — every one is
// read or mutated independently, not bundled incidentally.
#[allow(clippy::too_many_arguments)]
fn parse_body_inner(
    input: &str,
    collector: &mut FeedbackCollector,
    mode: ParseMode,
    linebreak: LinebreakMode,
    user_symbols: &mut HashMap<char, String>,
    expansion_depth: u8,
    voice_defs: &mut Vec<VoiceDef>,
) -> Vec<Element> {
    let mut elements: Vec<Element> = Vec::new();
    let mut remaining = input;
    let mut line_num = 1;
    let mut linebreak = linebreak;
    // Outer scopes paused while we accumulate a slur's inner elements.
    // On `(` the current `elements` is pushed here and a fresh inner
    // vec takes its place; on `)` we pop, wrap the inner as
    // `Element::SlurGroup`, and resume the outer.
    let mut slur_stack: Vec<Vec<Element>> = Vec::new();
    // Open slurs past `DEEPEST_NESTING`, whose `)` must be dropped too.
    let mut dropped_slurs = 0usize;
    // Tracks whether `remaining` is positioned at the start of a body
    // line. Field-style markers like `w:` are only valid at line start,
    // so this flag is what distinguishes the lyric line `w: doh re mi`
    // from a stray `w` mid-music (which would still hit the fallback).
    let mut at_line_start = true;

    while !remaining.is_empty() {
        collector.set_position(line_num, 1);

        // Line-start info fields (w:, W:, s:) and +: continuations must
        // be checked before the generic element parser, otherwise their
        // content gets shredded by the body fallback.
        if at_line_start {
            if remaining.starts_with("+:") {
                let after = &remaining[2..];
                let line_end = after.find('\n').unwrap_or(after.len());
                let content = after[..line_end].trim();
                if !append_continuation(&mut elements, content) {
                    collector.warning(
                        "'+:' continuation has no preceding w:/W:/s: line to extend",
                    );
                }
                remaining = &after[line_end..];
                at_line_start = false;
                continue;
            }
            if let Some(elem) = try_parse_line_start_field(&mut remaining) {
                elements.push(elem);
                at_line_start = false;
                continue;
            }
            // Generic info field line (`M:3/4`, `K:G`, `P:A`, …) per
            // spec §3.2. w:/W:/s: are handled above; V: is handled by
            // try_parse_element as VoiceSwitch so multi-voice routing
            // keeps working.
            if let Some(field) = try_parse_line_start_info_field(&mut remaining) {
                // An inline `I:linebreak …` field updates the active
                // linebreak mode mid-body so `$` recognition can be
                // toggled per spec §6.1.
                if field.field_type == 'I'
                    && let Some(rest) = field.value.trim().strip_prefix("linebreak")
                {
                    linebreak = match rest.trim() {
                        "$" => LinebreakMode::Dollar,
                        "!" => LinebreakMode::Bang,
                        "<none>" | "none" => LinebreakMode::None,
                        _ => LinebreakMode::Eol,
                    };
                }
                // Inline `U:` assignments (re)bind a redefinable
                // symbol mid-body per spec §4.16.
                if field.field_type == 'U'
                    && let Some((k, v)) = super::parse_u_assignment(&field.value)
                {
                    user_symbols.insert(k, v);
                }
                elements.push(Element::InlineField(field));
                at_line_start = false;
                continue;
            }
        }

        // Skip leading whitespace (but not newlines)
        let space_count = skip_spaces(&mut remaining);

        if space_count > 0 {
            elements.push(Element::Space);
            at_line_start = false;
        }

        // Trailing-backslash line continuation per §6.1.1: `\<newline>`
        // is a typesetting hint that suppresses the visual line break.
        // The next physical line is still a new line for field-marker
        // detection (the §6.1 spec example shows w:/M: on the line
        // after a `\` being treated as field lines), so at_line_start
        // stays true.
        if remaining.starts_with("\\\n") {
            remaining = &remaining[2..];
            line_num += 1;
            at_line_start = true;
            continue;
        }
        if remaining.starts_with("\\\r\n") {
            remaining = &remaining[3..];
            line_num += 1;
            at_line_start = true;
            continue;
        }

        // Check for newline
        if remaining.starts_with('\n') {
            remaining = &remaining[1..];
            line_num += 1;
            elements.push(Element::LineBreak);
            at_line_start = true;
            continue;
        }
        if remaining.starts_with("\r\n") {
            remaining = &remaining[2..];
            line_num += 1;
            elements.push(Element::LineBreak);
            at_line_start = true;
            continue;
        }

        // Back quotes only make the source easier to read (§4.7).
        if remaining.starts_with('`') {
            remaining = remaining.trim_start_matches('`');
            at_line_start = false;
            continue;
        }

        // `$` line-break marker per §6.1 (`I:linebreak $`). Only acts
        // when the directive has put us in Dollar mode; otherwise falls
        // through to the unknown-character path.
        if remaining.starts_with('$') && linebreak == LinebreakMode::Dollar {
            remaining = &remaining[1..];
            elements.push(Element::LineBreak);
            at_line_start = false;
            continue;
        }

        // Invisible-space engraver hint `y` per §6.1. Pure typesetting
        // marker — silently consume so it doesn't hit the unknown-char
        // fallback. Followed-by-digit form (`y2`) is also a spec hint;
        // we drop the count too.
        if remaining.starts_with('y') {
            remaining = &remaining[1..];
            while let Some(c) = remaining.chars().next() {
                if c.is_ascii_digit() {
                    remaining = &remaining[c.len_utf8()..];
                } else {
                    break;
                }
            }
            at_line_start = false;
            continue;
        }

        // Voice overlay marker (`&` per §7.4). Consume any run of `&`
        // chars and emit a single Overlay element with the count. The
        // AST does not yet route overlay music into separate tracks.
        if remaining.starts_with('&') {
            let layers = remaining.chars().take_while(|c| *c == '&').count();
            let clamped = layers.min(u8::MAX as usize) as u8;
            remaining = &remaining[layers..];
            elements.push(Element::Overlay { layers: clamped });
            at_line_start = false;
            continue;
        }

        // Broken rhythm operators per §4.4. Looks back at the previous
        // note to apply the lengthening half; consumes the operator and
        // the following note for the shortening half. If no previous
        // note or no follow-up note, leaves `remaining` alone so the
        // chars hit the unknown-character fallback below.
        if (remaining.starts_with('>') || remaining.starts_with('<'))
            && try_broken_rhythm(&mut remaining, &mut elements)
        {
            at_line_start = false;
            continue;
        }

        // Check for comment or directive
        if remaining.starts_with('%') {
            // Check for %%MIDI directive in body - warn that it's ignored
            if remaining.starts_with("%%MIDI") {
                collector.warning(
                    "%%MIDI directive found after K: field - move it before K: to take effect",
                );
            }
            // Skip to end of line
            if let Some(newline_pos) = remaining.find('\n') {
                remaining = &remaining[newline_pos..];
            } else {
                break;
            }
            at_line_start = false;
            continue;
        }

        // `(3(abc)` opens a slur at the first note of a tuplet. Read it as
        // `((3abc)`, which marks the same notes.
        if remaining.starts_with('(') && slur_stack.len() < DEEPEST_NESTING {
            let mut ahead = remaining;
            if let Some(ratio) = try_parse_tuplet_ratio(&mut ahead, &mut FeedbackCollector::new())
                && ahead.starts_with('(')
                && !ahead[1..].starts_with(|c: char| c.is_ascii_digit())
            {
                remaining = &ahead[1..];
                slur_stack.push(std::mem::take(&mut elements));
                elements.push(Element::Tuplet(parse_tuplet_elements(&mut remaining, collector, ratio, 0)));
                at_line_start = false;
                continue;
            }
        }

        // Slur open: `(` not followed by a digit (tuplets `(3…` are
        // matched later by `try_parse_element`). Push the current
        // scope and accumulate inner elements into a fresh vec.
        if remaining.starts_with('(')
            && !remaining.chars().nth(1).is_some_and(|c| c.is_ascii_digit())
        {
            remaining = &remaining[1..];
            if slur_stack.len() < DEEPEST_NESTING {
                slur_stack.push(std::mem::take(&mut elements));
            } else {
                if dropped_slurs == 0 { collector.warning("Slurs nested too deeply — ignoring the inner ones"); }
                dropped_slurs += 1;
            }
            at_line_start = false;
            continue;
        }

        // Slur close: `)`. Wrap the inner scope as `SlurGroup` and
        // append it to the resumed outer scope. An unmatched `)` warns
        // and is silently dropped.
        if remaining.starts_with(')') {
            remaining = &remaining[1..];
            if dropped_slurs > 0 {
                dropped_slurs -= 1;
            } else if let Some(outer) = slur_stack.pop() {
                let inner = std::mem::replace(&mut elements, outer);
                elements.push(Element::SlurGroup { elements: inner });
            } else {
                collector.warning("Unmatched `)` — no open slur");
            }
            at_line_start = false;
            continue;
        }

        // U:-defined redefinable symbol per spec §4.16. If the lead
        // char has been bound (in header or via inline `U:`), splice
        // the expansion in via a recursive body parse. Recursion is
        // depth-capped so a self-referential definition can't blow
        // the stack.
        if let Some(c) = remaining.chars().next()
            && c.is_ascii_alphabetic()
            && let Some(expansion) = user_symbols.get(&c).cloned()
        {
            remaining = &remaining[c.len_utf8()..];
            if expansion_depth < MAX_U_EXPANSION_DEPTH {
                let expanded = parse_body_inner(
                    &expansion,
                    collector,
                    mode,
                    linebreak,
                    user_symbols,
                    expansion_depth + 1,
                    voice_defs,
                );
                elements.extend(expanded);
            } else {
                collector.warning(format!(
                    "U:{} expansion exceeded depth {} — dropped",
                    c, MAX_U_EXPANSION_DEPTH
                ));
            }
            at_line_start = false;
            continue;
        }

        // Try to parse an element
        if let Some(element) = try_parse_element(&mut remaining, collector, voice_defs) {
            elements.push(element);
            at_line_start = false;
        } else if !remaining.is_empty() {
            let c = remaining.chars().next().unwrap();
            if !c.is_whitespace() {
                if RESERVED_CHARS.contains(&c) {
                    // Reserved-for-future-use char per §8.1. Always a
                    // warning regardless of mode — it's spec-legal input
                    // we just don't have a meaning for.
                    collector.warning(format!(
                        "Reserved character '{}' ignored (ABC v2.1 §8.1)",
                        c
                    ));
                } else {
                    // The parser doesn't recognise this character as the
                    // start of any construct. In Strict mode that's a
                    // hard error — the input is either invalid ABC or
                    // uses a feature the parser doesn't yet support, and
                    // both cases want to surface loudly. In Generous and
                    // Fragment modes we keep the historical warning so
                    // existing callers aren't broken.
                    let msg = format!("Unrecognized construct '{}'", c);
                    match mode {
                        ParseMode::Strict => collector.error(msg),
                        ParseMode::Generous | ParseMode::Fragment => {
                            collector.warning(format!(
                                "Skipping unknown character '{}'",
                                c
                            ))
                        }
                    }
                }
            }
            remaining = &remaining[c.len_utf8()..];
            at_line_start = false;
        }
    }

    // Unclosed slurs at end of body: warn and flatten the inner
    // elements into the outer so notes aren't lost.
    while let Some(outer) = slur_stack.pop() {
        let inner = std::mem::replace(&mut elements, outer);
        collector.warning("Unclosed slur — `(` without matching `)`");
        elements.extend(inner);
    }

    elements
}

/// Attempt to consume a broken-rhythm group: looks back at `elements` for
/// the most recent Note, peeks ahead through `remaining` for the operator
/// chars + a following note. On a complete match, scales both durations
/// per §4.4 and appends the second note. Returns true if consumed.
fn try_broken_rhythm(remaining: &mut &str, elements: &mut Vec<Element>) -> bool {
    let op = remaining.chars().next();
    let op_char = match op {
        Some('>') => '>',
        Some('<') => '<',
        _ => return false,
    };
    let chevrons = remaining.chars().take_while(|c| *c == op_char).count();
    if chevrons == 0 || chevrons > 3 {
        return false;
    }
    // Peek past operator + optional whitespace. Gracenotes are transparent to
    // broken rhythm (§4.12), so a leading grace group on the second beat is
    // captured and re-emitted before the scaled note. The second beat may be a
    // note or a chord (§4.17).
    let after_op = &remaining[chevrons..];
    let mut peek = after_op;
    let _ = skip_spaces(&mut peek);
    let next_grace = try_parse_grace_notes(&mut peek);
    if next_grace.is_some() {
        let _ = skip_spaces(&mut peek);
    }
    let mut next_elem = if let Ok(n) = super::note::parse_note.parse_next(&mut peek) {
        Element::Note(n)
    } else if let Ok(c) = parse_chord.parse_next(&mut peek) {
        Element::Chord(c)
    } else {
        return false;
    };

    // Find the previous beat in the element stream — a note or a chord. Skip
    // Spaces / LineBreaks / ornamental elements and gracenotes (transparent).
    // If the intervening element is a Bar / Rest / etc., bail.
    let prev_idx = elements.iter().enumerate().rev().find_map(|(i, e)| match e {
        Element::Note(_) | Element::Chord(_) => Some(Ok(i)),
        Element::Space
        | Element::LineBreak
        | Element::ChordSymbol(_)
        | Element::Decoration(_)
        | Element::GraceNotes { .. } => None,
        _ => Some(Err(())),
    });
    let prev_idx = match prev_idx {
        Some(Ok(i)) => i,
        _ => return false,
    };

    // Ratios per §4.4. Signed chevron count: positive = lengthen left,
    // negative = lengthen right.
    let signed: i32 = chevrons as i32 * if op_char == '>' { 1 } else { -1 };
    let (a_num, a_den, b_num, b_den) = broken_rhythm_ratios(signed);

    let scale = |d: &mut crate::ast::Duration, num: u16, den: u16| {
        d.numerator = d.numerator.saturating_mul(num);
        d.denominator = d.denominator.saturating_mul(den);
    };
    match &mut elements[prev_idx] {
        Element::Note(prev) => scale(&mut prev.duration, a_num, a_den),
        Element::Chord(prev) => scale(&mut prev.duration, a_num, a_den),
        _ => {}
    }
    match &mut next_elem {
        Element::Note(n) => scale(&mut n.duration, b_num, b_den),
        Element::Chord(c) => scale(&mut c.duration, b_num, b_den),
        _ => {}
    }

    if let Some(grace) = next_grace {
        elements.push(grace);
    }
    elements.push(next_elem);
    *remaining = peek;
    true
}

/// Returns (left_num, left_den, right_num, right_den) — the per-side
/// numerator/denominator multipliers for broken rhythm. `signed` is
/// chevron count with sign: +N for `>`*N, -N for `<`*N.
fn broken_rhythm_ratios(signed: i32) -> (u16, u16, u16, u16) {
    // |n| determines magnitude: 1 → 3/2 & 1/2, 2 → 7/4 & 1/4, 3 → 15/8 & 1/8.
    let (long_num, long_den, short_num, short_den) = match signed.unsigned_abs() {
        1 => (3, 2, 1, 2),
        2 => (7, 4, 1, 4),
        3 => (15, 8, 1, 8),
        _ => (1, 1, 1, 1),
    };
    if signed > 0 {
        (long_num, long_den, short_num, short_den)
    } else {
        (short_num, short_den, long_num, long_den)
    }
}

/// Try to consume a body-position info-field line (`M:3/4`, `K:G`,
/// `P:A`, etc.) per §3.2. Letters that have dedicated handling
/// (w:, W:, s:, +:, V:) are left for their specific paths so this
/// generic helper never preempts them.
fn try_parse_line_start_info_field(remaining: &mut &str) -> Option<InfoField> {
    let bytes = remaining.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' {
        return None;
    }
    let letter = bytes[0] as char;
    // Special cases handled elsewhere.
    if matches!(letter, 'w' | 'W' | 's' | 'V' | '+') {
        return None;
    }
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let after = &remaining[2..];
    let line_end = after.find('\n').unwrap_or(after.len());
    // Strip inline `% comment` tail per spec §3.1.
    let value = super::strip_inline_comment(after[..line_end].trim()).to_string();
    *remaining = &after[line_end..];
    Some(InfoField {
        field_type: letter,
        value,
    })
}

/// Append `+:` continuation content to the most recent field-line
/// element (skipping any trailing LineBreaks/Spaces). Returns true on
/// success. Returns false if no compatible field-line is found earlier
/// in the stream — caller should warn.
fn append_continuation(elements: &mut [Element], content: &str) -> bool {
    for elem in elements.iter_mut().rev() {
        match elem {
            Element::LineBreak | Element::Space => continue,
            Element::Lyrics { text, .. } | Element::SymbolLine(text) => {
                text.push('\n');
                text.push_str(content);
                return true;
            }
            _ => return false,
        }
    }
    false
}

/// Try to consume a line-start info field. Currently handles:
///   `w:` — aligned lyrics (§5)
///   `W:` — words after the tune (§5)
///   `s:` — symbol line (§4.15)
/// Advances `remaining` past the line content (up to but not including the
/// terminating newline). Returns None if the input doesn't begin with one
/// of these markers.
fn try_parse_line_start_field(remaining: &mut &str) -> Option<Element> {
    let (constructor, prefix_len): (fn(String) -> Element, usize) =
        if remaining.starts_with("w:") {
            (|t| Element::Lyrics { aligned: true, text: t }, 2)
        } else if remaining.starts_with("W:") {
            (|t| Element::Lyrics { aligned: false, text: t }, 2)
        } else if remaining.starts_with("s:") {
            (Element::SymbolLine, 2)
        } else {
            return None;
        };
    let after_prefix = &remaining[prefix_len..];
    let line_end = after_prefix.find('\n').unwrap_or(after_prefix.len());
    let text = after_prefix[..line_end].trim().to_string();
    *remaining = &after_prefix[line_end..];
    Some(constructor(text))
}

/// Try to parse a single element from the input
fn try_parse_element(
    input: &mut &str,
    collector: &mut FeedbackCollector,
    voice_defs: &mut Vec<VoiceDef>,
) -> Option<Element> {
    // Try standalone voice switch V:id (at start of line typically). The
    // id may be followed by voice attributes (`V:T clef=bass name="…"`);
    // those are consumed here — not left to be lexed as music — and any
    // clef/name recorded so the layout can resolve this voice's clef.
    if input.starts_with("V:") {
        let rest = &input[2..];
        // Get voice ID (up to whitespace or end of line)
        let id_end = rest
            .find(|c: char| c.is_whitespace() || c == '|')
            .unwrap_or(rest.len());
        let voice_id = rest[..id_end].trim().to_string();
        *input = &rest[id_end..];
        let attrs = consume_voice_attributes(input);
        if !attrs.is_empty() {
            record_voice_def(voice_defs, &voice_id, &attrs, collector);
        }
        return Some(Element::VoiceSwitch(voice_id));
    }

    // Try bar lines first (they can be multi-character)
    if let Some(bar) = try_parse_bar(input) {
        return Some(Element::Bar(bar));
    }

    // Try tuplet
    if let Some(tuplet) = try_parse_tuplet(input, collector) {
        return Some(Element::Tuplet(tuplet));
    }

    // Try chord symbol "G"
    if input.starts_with('"')
        && let Ok(symbol) = parse_chord_symbol.parse_next(input)
    {
        return Some(Element::ChordSymbol(symbol));
    }

    // Try chord [CEG]
    if input.starts_with('[') {
        // Could be chord or inline field
        if input.len() >= 3 && input.chars().nth(2) == Some(':') {
            // Check for voice switch [V:id]. The bracketed form can also
            // carry attributes (`[V:T clef=bass]`); split the id from them
            // so the switch target stays a bare id and the clef is recorded.
            if input.starts_with("[V:")
                && let Some(field) = try_parse_inline_field(input)
            {
                let value = field.value.trim();
                let (voice_id, attrs) = match value.find(char::is_whitespace) {
                    Some(sp) => (value[..sp].to_string(), value[sp..].trim()),
                    None => (value.to_string(), ""),
                };
                if !attrs.is_empty() {
                    record_voice_def(voice_defs, &voice_id, attrs, collector);
                }
                return Some(Element::VoiceSwitch(voice_id));
            }
            // Other inline field [M:3/4]
            if let Some(field) = try_parse_inline_field(input) {
                return Some(Element::InlineField(field));
            }
        }
        if let Ok(chord) = parse_chord.parse_next(input) {
            return Some(Element::Chord(chord));
        }
    }

    // Try rest (z/x visible/invisible; Z/X multi-measure visible/invisible, §4.5)
    if input.starts_with(['z', 'x', 'Z', 'X'])
        && let Ok(rest) = parse_rest.parse_next(input)
    {
        return Some(Element::Rest(rest));
    }

    // Try grace notes
    if input.starts_with('{')
        && let Some(grace) = try_parse_grace_notes(input)
    {
        return Some(grace);
    }

    // Try decoration
    if let Some(dec) = try_parse_decoration(input) {
        return Some(Element::Decoration(dec));
    }

    // Try note (must be last as it's most general for single chars)
    if let Ok(note) = parse_note.parse_next(input) {
        return Some(Element::Note(note));
    }

    None
}

/// Try to parse a bar line
fn try_parse_bar(input: &mut &str) -> Option<Bar> {
    // Order matters - try longer patterns first
    if input.starts_with("|]") {
        *input = &input[2..];
        return Some(Bar::End);
    }
    if input.starts_with("[|") {
        *input = &input[2..];
        return Some(Bar::Start);
    }
    // Variant ending bracket form: [1, [2, [1-3, [1,3,5-7 (§4.10)
    if input.starts_with('[') && input.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) {
        let (nums, consumed) = parse_ending_list(&input[1..]);
        if !nums.is_empty() {
            *input = &input[1 + consumed..];
            return Some(match nums.as_slice() {
                [1] => Bar::FirstEnding,
                [2] => Bar::SecondEnding,
                _ => Bar::NthEnding(nums),
            });
        }
    }
    if input.starts_with("||") {
        *input = &input[2..];
        return Some(Bar::Double);
    }
    if input.starts_with("|:") {
        *input = &input[2..];
        return Some(Bar::RepeatStart);
    }
    if input.starts_with(":|") {
        // `:|N` is a repeat-end that also opens variant ending N (§4.9-4.10).
        if input.chars().nth(2).is_some_and(|c| c.is_ascii_digit()) {
            let (nums, consumed) = parse_ending_list(&input[2..]);
            if !nums.is_empty() {
                *input = &input[2 + consumed..];
                return Some(match nums.as_slice() {
                    [1] => Bar::FirstEnding,
                    [2] => Bar::SecondEnding,
                    _ => Bar::NthEnding(nums),
                });
            }
        }
        *input = &input[2..];
        return Some(Bar::RepeatEnd);
    }
    if input.starts_with("::") {
        *input = &input[2..];
        return Some(Bar::RepeatBoth);
    }
    // Variant ending bar form: `|1`, `|2`, `|3`, `|1-3`, `|1,3` (§4.9-4.10).
    if input.starts_with('|') && input.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) {
        let (nums, consumed) = parse_ending_list(&input[1..]);
        if !nums.is_empty() {
            *input = &input[1 + consumed..];
            return Some(match nums.as_slice() {
                [1] => Bar::FirstEnding,
                [2] => Bar::SecondEnding,
                _ => Bar::NthEnding(nums),
            });
        }
    }
    if input.starts_with('|') {
        *input = &input[1..];
        return Some(Bar::Single);
    }

    None
}

/// Parse a comma/range list of ending numbers like `1`, `1-3`, or
/// `1,3,5-7`. Returns the expanded number list plus the byte count
/// consumed from the start of `input`. Stops at the first non-digit,
/// non-`,`, non-`-` character.
fn parse_ending_list(input: &str) -> (Vec<u8>, usize) {
    let mut nums = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut current: Option<u8> = None;
    let mut range_start: Option<u8> = None;
    loop {
        match bytes.get(i) {
            Some(b) if b.is_ascii_digit() => {
                let digit = b - b'0';
                current = Some(current.unwrap_or(0).saturating_mul(10).saturating_add(digit));
                i += 1;
            }
            Some(b',') => {
                if let Some(end) = current.take() {
                    if let Some(start) = range_start.take() {
                        for n in start..=end {
                            nums.push(n);
                        }
                    } else {
                        nums.push(end);
                    }
                }
                i += 1;
            }
            Some(b'-') => {
                range_start = current.take();
                i += 1;
            }
            _ => break,
        }
    }
    if let Some(end) = current {
        if let Some(start) = range_start {
            for n in start..=end {
                nums.push(n);
            }
        } else {
            nums.push(end);
        }
    }
    (nums, i)
}

/// Slurs and tuplets nest this deep at most. Readers of the tree recurse, so
/// a run of open parentheses must not decide how deep.
const DEEPEST_NESTING: usize = 32;

/// Try to parse a tuplet (3abc
fn try_parse_tuplet(input: &mut &str, collector: &mut FeedbackCollector) -> Option<Tuplet> {
    try_parse_nested_tuplet(input, collector, 0)
}

fn try_parse_nested_tuplet(input: &mut &str, collector: &mut FeedbackCollector, depth: usize) -> Option<Tuplet> {
    let ratio = try_parse_tuplet_ratio(input, collector)?;
    Some(parse_tuplet_elements(input, collector, ratio, depth))
}

/// Parse `(p:q:r` into its three numbers.
fn try_parse_tuplet_ratio(input: &mut &str, collector: &mut FeedbackCollector) -> Option<(u8, u8, u8)> {
    if !input.starts_with('(') {
        return None;
    }

    // Check if followed by a digit
    if input.len() < 2 || !input.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }

    *input = &input[1..]; // consume '('

    // Parse p (number of notes)
    let p_str: String = input.chars().take_while(|c| c.is_ascii_digit()).collect();
    *input = &input[p_str.len()..];
    let p: u8 = p_str.parse().unwrap_or(3);

    // Default q based on p per ABC standard
    let default_q = match p {
        2 => 3,
        3 => 2,
        4 => 3,
        5 => 2, // or 3 depending on meter
        6 => 2,
        7 => 2, // or 3
        8 => 3,
        9 => 2, // or 3
        _ => 2,
    };

    // Check for explicit :q:r
    let (q, r) = if input.starts_with(':') {
        *input = &input[1..];
        let q_str: String = input.chars().take_while(|c| c.is_ascii_digit()).collect();
        *input = &input[q_str.len()..];
        let q: u8 = if q_str.is_empty() {
            default_q
        } else {
            // `(3:0` parses as a perfectly valid `u8` zero — not a parse
            // failure — and `q` is the numerator of the tuplet's time
            // compression (`engrave::layout` takes
            // `scale_factor = q / p.max(1)`), so a zero collapses every note
            // in the tuplet onto one x position rather than erroring. Same
            // silent-zero class as the `C/0` / `M:4/0` denominators, one site
            // further along; reject it at the parse boundary and say so
            // instead of defaulting quietly.
            match q_str.parse() {
                Ok(0) | Err(_) => {
                    collector.warning(format!(
                        "Tuplet time ratio `:{q_str}` is invalid — assuming {default_q}"
                    ));
                    default_q
                }
                Ok(v) => v,
            }
        };

        let r = if input.starts_with(':') {
            *input = &input[1..];
            let r_str: String = input.chars().take_while(|c| c.is_ascii_digit()).collect();
            *input = &input[r_str.len()..];
            if r_str.is_empty() {
                p
            } else {
                r_str.parse().unwrap_or(p)
            }
        } else {
            p
        };

        (q, r)
    } else {
        (default_q, p)
    };
    Some((p, q, r))
}

fn parse_tuplet_elements(
    input: &mut &str, collector: &mut FeedbackCollector, (p, q, r): (u8, u8, u8), depth: usize,
) -> Tuplet {
    // Parse up to r members: notes, rests, chords and nested tuplets. Marks
    // between them (decorations, grace notes, chord symbols, barlines) are
    // kept but not counted. A voice switch can't appear inside a tuplet, so
    // discovered voice defs are routed to a throwaway sink here.
    let mut elements = Vec::new();
    let mut tuplet_voice_defs = Vec::new();
    let mut members = 0;
    while members < r {
        // Skip spaces
        skip_spaces(input);

        if input.starts_with('(') {
            if depth >= DEEPEST_NESTING { break; }
            let Some(inner) = try_parse_nested_tuplet(input, collector, depth + 1) else { break };
            elements.push(Element::Tuplet(inner));
            members += 1;
        } else if let Some(elem) = try_parse_element(input, collector, &mut tuplet_voice_defs) {
            if matches!(elem, Element::Note(_) | Element::Chord(_) | Element::Rest(_)) {
                members += 1;
            }
            elements.push(elem);
        } else {
            break;
        }
    }

    Tuplet { p, q, elements }
}

/// Try to parse grace notes {g} or {/g}
fn try_parse_grace_notes(input: &mut &str) -> Option<Element> {
    if !input.starts_with('{') {
        return None;
    }

    *input = &input[1..]; // consume '{'

    let acciaccatura = if input.starts_with('/') {
        *input = &input[1..];
        true
    } else {
        false
    };

    let mut notes = Vec::new();
    while !input.starts_with('}') && !input.is_empty() {
        if let Ok(note) = parse_note.parse_next(input) {
            notes.push(note);
        } else {
            // Skip unknown char
            if let Some(c) = input.chars().next() {
                *input = &input[c.len_utf8()..];
            } else {
                break;
            }
        }
    }

    if input.starts_with('}') {
        *input = &input[1..];
    }

    if notes.is_empty() {
        None
    } else {
        Some(Element::GraceNotes {
            acciaccatura,
            notes,
        })
    }
}

/// Try to parse an inline field [M:3/4]
/// Voice-attribute keys recognized on a body `V:` switch, mirroring the
/// header's `parse_voice_def`. Each is a `key=value` pair; `name=` may be
/// quoted. Anything not on this list ends the attribute run (so music
/// following a switch on the same line — `V:1 abc` — is left untouched).
const VOICE_ATTR_KEYS: &[&str] = &[
    "name",
    "subname",
    "sname",
    "snm",
    "clef",
    "octave",
    "transpose",
    "stem",
];

/// Consume a leading run of `key=value` voice attributes from `input`,
/// quote-aware so `name="Lead Melody"` survives the embedded space.
/// Advances `input` past the consumed attributes (leaving any trailing
/// newline / music in place) and returns the consumed attribute text.
fn consume_voice_attributes(input: &mut &str) -> String {
    let original: &str = input;
    let mut cur: &str = input;
    let mut committed: &str = input;
    loop {
        let trimmed = cur.trim_start_matches([' ', '\t']);
        let Some(key) = VOICE_ATTR_KEYS
            .iter()
            .find(|k| trimmed.starts_with(**k) && trimmed[k.len()..].starts_with('='))
        else {
            break;
        };
        let after_eq = &trimmed[key.len() + 1..];
        let val_len = if let Some(rest) = after_eq.strip_prefix('"') {
            // Through the closing quote (or to end if unterminated).
            rest.find('"').map(|q| q + 2).unwrap_or(after_eq.len())
        } else {
            after_eq
                .find(|c: char| c.is_whitespace() || c == '|')
                .unwrap_or(after_eq.len())
        };
        cur = &after_eq[val_len..];
        committed = cur;
    }
    let consumed_len = original.len() - committed.len();
    *input = committed;
    original[..consumed_len].trim().to_string()
}

/// Record a voice definition discovered on a body `V:` switch. The header
/// parser already knows how to turn `id name="…" clef=… …` into a
/// `VoiceDef`, so reuse it. Later body lines may repeat the same id with
/// fewer attributes; keep the first definition that carried each id.
fn record_voice_def(
    voice_defs: &mut Vec<VoiceDef>,
    voice_id: &str,
    attrs: &str,
    collector: &mut FeedbackCollector,
) {
    if voice_defs.iter().any(|d| d.id == voice_id) {
        return;
    }
    let def = super::header::parse_voice_def(&format!("{voice_id} {attrs}"), collector);
    voice_defs.push(def);
}

fn try_parse_inline_field(input: &mut &str) -> Option<InfoField> {
    if !input.starts_with('[') {
        return None;
    }

    if let Some(end) = input.find(']') {
        let content = &input[1..end];
        if content.len() >= 2 && content.chars().nth(1) == Some(':') {
            let field_type = content.chars().next().unwrap();
            let value = content[2..].to_string();
            *input = &input[end + 1..];
            return Some(InfoField { field_type, value });
        }
    }

    None
}

/// Try to parse a decoration
/// True for a character that can begin an element a decoration attaches to:
/// a note, accidental, rest, chord, grace group, or another stacked decoration.
fn is_decoration_target(c: char) -> bool {
    matches!(c,
        'A'..='G' | 'a'..='g'          // note letters
        | '^' | '_' | '='              // accidentals
        | 'z' | 'x' | 'Z' | 'X'        // rests
        | '[' | '{'                    // chord, grace group
        | '.' | '~' | '!' | '+'        // stacked symbol decorations
        | 'H' | 'L' | 'M' | 'O' | 'P' | 'S' | 'T' | 'u' | 'v' // stacked letter decorations
    )
}

fn try_parse_decoration(input: &mut &str) -> Option<crate::ast::Decoration> {
    use crate::ast::Decoration;

    // Short form decorations
    if input.starts_with('.') {
        *input = &input[1..];
        return Some(Decoration::Staccato);
    }
    if input.starts_with('~') {
        *input = &input[1..];
        return Some(Decoration::Roll);
    }
    // Letter decorations (§4.14). They are never note names, so they fire
    // whenever followed by something they can decorate.
    let mut chars = input.chars();
    let name = match chars.next() {
        Some('H') => "fermata",
        Some('L') => "accent",
        Some('M') => "lowermordent",
        Some('O') => "coda",
        Some('P') => "uppermordent",
        Some('S') => "segno",
        Some('T') => "trill",
        Some('u') => "upbow",
        Some('v') => "downbow",
        _ => "",
    };
    if !name.is_empty() && chars.next().is_some_and(is_decoration_target) {
        *input = &input[1..];
        return Some(decoration_from_name(name));
    }

    // Long form decorations !trill!, !fermata!, etc. — and the
    // equivalent +trill+, +fermata+ form per §4.14 (older syntax used
    // when `!` collided with line-break markers in some dialects).
    if let Some(name_end) = matched_long_form_decoration(input) {
        let name = &input[1..name_end];
        *input = &input[name_end + 1..];
        return Some(decoration_from_name(name));
    }

    None
}

/// If `input` starts with `!…!` or `+…+`, returns the index of the
/// closing delimiter (i.e. the index of the second `!` / `+`). Returns
/// None otherwise.
fn matched_long_form_decoration(input: &str) -> Option<usize> {
    let delim = match input.chars().next()? {
        '!' => '!',
        '+' => '+',
        _ => return None,
    };
    // Find the closing delimiter. Restrict the search to the current
    // line — if there's no close before end-of-line, this isn't a
    // decoration, just a stray `+` (e.g. an inline math char) and we
    // bail so it can hit other handlers.
    let after = &input[1..];
    let end = after.find([delim, '\n'])?;
    if after.as_bytes()[end] != delim as u8 {
        return None;
    }
    Some(end + 1)
}

fn decoration_from_name(name: &str) -> crate::ast::Decoration {
    use crate::ast::Decoration;
    match name {
        "trill" => Decoration::Trill,
        "fermata" => Decoration::Fermata,
        "accent" | "emphasis" | ">" => Decoration::Accent,
        "staccato" => Decoration::Staccato,
        "roll" => Decoration::Roll,
        "upbow" => Decoration::UpBow,
        "downbow" => Decoration::DownBow,
        "turn" => Decoration::Turn,
        "mordent" | "lowermordent" => Decoration::Mordent { upper: false },
        "uppermordent" | "pralltriller" => Decoration::Mordent { upper: true },
        "p" => Decoration::Dynamic(crate::ast::Dynamic::P),
        "pp" => Decoration::Dynamic(crate::ast::Dynamic::PP),
        "ppp" => Decoration::Dynamic(crate::ast::Dynamic::PPP),
        "mp" => Decoration::Dynamic(crate::ast::Dynamic::MP),
        "mf" => Decoration::Dynamic(crate::ast::Dynamic::MF),
        "f" => Decoration::Dynamic(crate::ast::Dynamic::F),
        "ff" => Decoration::Dynamic(crate::ast::Dynamic::FF),
        "fff" => Decoration::Dynamic(crate::ast::Dynamic::FFF),
        "crescendo(" | "<(" => Decoration::Crescendo { start: true },
        "crescendo)" | "<)" => Decoration::Crescendo { start: false },
        "diminuendo(" | ">(" => Decoration::Diminuendo { start: true },
        "diminuendo)" | ">)" => Decoration::Diminuendo { start: false },
        other => Decoration::Other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::NoteName;

    #[test]
    fn test_parse_simple_body() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("CDEF|", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let notes: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::Note(n) => Some(n),
                _ => None,
            })
            .collect();

        assert_eq!(notes.len(), 4);
        assert_eq!(notes[0].pitch, NoteName::C);
    }

    #[test]
    fn test_parse_bar_types() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("|:C:|D||E|]", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let bars: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::Bar(b) => Some(b),
                _ => None,
            })
            .collect();

        assert!(bars.contains(&&Bar::RepeatStart));
        assert!(bars.contains(&&Bar::RepeatEnd));
        assert!(bars.contains(&&Bar::Double));
        assert!(bars.contains(&&Bar::End));
    }

    #[test]
    fn test_parse_triplet() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("(3CDE", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let tuplets: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::Tuplet(t) => Some(t),
                _ => None,
            })
            .collect();

        assert_eq!(tuplets.len(), 1);
        assert_eq!(tuplets[0].p, 3);
        assert_eq!(tuplets[0].q, 2);
        assert_eq!(tuplets[0].elements.len(), 3);
    }

    #[test]
    fn tuplet_rejects_a_zero_time_ratio() {
        // `(3:0` is a valid `u8` parse of a literal zero, not a parse
        // failure. `q` is the numerator of the tuplet's time compression
        // (`engrave::layout` takes `scale_factor = q / p.max(1)`), so a zero
        // here collapses every note in the tuplet onto one x position
        // instead of erroring — the same silent-zero class as the
        // `C/0` / `M:4/0` denominators, one site further along.
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("(3:0cde", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let tuplets: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::Tuplet(t) => Some(t),
                _ => None,
            })
            .collect();

        assert_eq!(tuplets.len(), 1);
        assert_ne!(tuplets[0].q, 0, "a zero tuplet ratio must never reach engraving");
        // Falls back to the ABC-standard default for this `p`, and says so.
        assert_eq!(tuplets[0].q, 2);
        assert!(
            !collector.feedback().is_empty(),
            "a rejected tuplet ratio must be reported, not silently defaulted"
        );
    }

    #[test]
    fn test_parse_grace_notes() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("{g}A", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let graces: Vec<_> = elements
            .iter()
            .filter(|e| matches!(e, Element::GraceNotes { .. }))
            .collect();

        assert_eq!(graces.len(), 1);
    }

    #[test]
    fn test_parse_acciaccatura() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("{/g}A", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let graces: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::GraceNotes { acciaccatura, .. } => Some(*acciaccatura),
                _ => None,
            })
            .collect();

        assert_eq!(graces.len(), 1);
        assert!(graces[0]);
    }

    #[test]
    fn test_parse_decorations() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body(".C~D!trill!E", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let decorations: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::Decoration(d) => Some(d),
                _ => None,
            })
            .collect();

        assert!(decorations.len() >= 2);
    }

    #[test]
    fn test_parse_inline_field() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("CD[M:3/4]EF", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let fields: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::InlineField(f) => Some(f),
                _ => None,
            })
            .collect();

        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_type, 'M');
        assert_eq!(fields[0].value, "3/4");
    }

    #[test]
    fn test_parse_comments() {
        let mut collector = FeedbackCollector::new();
        let elements = parse_body("CD % comment\nEF", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        let notes: Vec<_> = elements
            .iter()
            .filter_map(|e| match e {
                Element::Note(n) => Some(n),
                _ => None,
            })
            .collect();

        assert_eq!(notes.len(), 4);
    }

    #[test]
    fn test_midi_directive_in_body_warns() {
        use crate::feedback::FeedbackLevel;

        let mut collector = FeedbackCollector::new();
        let _elements = parse_body("CD\n%%MIDI program 56\nEF", &mut collector, ParseMode::Generous, LinebreakMode::Eol, &mut HashMap::new());

        // Should have a warning about %%MIDI in body
        let warnings: Vec<_> = collector
            .feedback()
            .iter()
            .filter(|f| f.level == FeedbackLevel::Warning)
            .collect();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].message.contains("%%MIDI"),
            "Warning should mention %%MIDI"
        );
        assert!(
            warnings[0].message.contains("before K:"),
            "Warning should suggest moving before K:"
        );
    }
}
