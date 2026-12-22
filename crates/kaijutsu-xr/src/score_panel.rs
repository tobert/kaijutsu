//! Live `kaijutsu-abc` score panel backed directly by `lay_out` (no PNG hop).
//!
//! Keeps vector engraving marks, staff geometry, bar timing, and beat-to-x
//! conversion together so an XR renderer can draw staves straight to GPU
//! geometry, drive a beat cursor from `BeatSync`, and map gaze/tap hits back
//! to `(bar, beat)` for looping or `frames.md` reactions.

use std::fmt::Write;

use kaijutsu_abc::ast::Tune;
use kaijutsu_abc::engrave::{
    EngravingOptions,
    ir::{EngravingBounds, system_bounds},
    layout::{BarTime, Layout, lay_out},
    svg::write_elements,
};
use serde::{Deserialize, Serialize};

/// Beat cursor position within an engraved score panel (SVG coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScoreCursor {
    pub system_index: usize,
    pub x: f64,
    pub top_y: f64,
    pub bottom_y: f64,
    pub bar_number: usize,
    pub beat_in_bar: f64,
}

/// Normalized `[0, 1]` UV coordinates for drawing a live GPU beat cursor directly
/// over a rasterized score texture without re-rasterizing per frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreCursorUv {
    pub u: f32,
    pub v_top: f32,
    pub v_bottom: f32,
}

/// Summary of one selectable voice in a tune.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceSummary {
    pub id: String,
    pub name: String,
}

/// Prepared score panel with exact `lay_out` timing data and cached bounds
/// so per-frame cursor queries stay O(1) with zero glyph/Bezier re-walks.
pub struct ScorePanel {
    pub title: String,
    pub width: f64,
    pub staff_spacing: f64,
    pub margin: f64,
    pub color: String,
    pub voices: Vec<VoiceSummary>,
    pub selected_voice: Option<String>,
    pub layout: Layout,
    system_offsets: Vec<(f64, EngravingBounds)>,
    page_w: f64,
    total_height: f64,
}

impl ScorePanel {
    /// Parse and lay out the first tune in `abc`, optionally restricting to an
    /// exact voice id or name. Refuses a missing voice loudly instead of
    /// silently substituting another part or the full score.
    pub fn from_abc(
        abc: &str,
        width: f64,
        options: &EngravingOptions,
        voice_filter: Option<&str>,
    ) -> Result<Self, String> {
        let parsed = kaijutsu_abc::parse(abc);
        let tune = parsed
            .value
            .first()
            .ok_or_else(|| "ABC input contains no tunes".to_string())?;
        let voices = list_voices(tune);
        let filtered = match voice_filter {
            Some(wanted) => Some(filter_tune_voice(tune, wanted)?),
            None => None,
        };
        let target = filtered.as_ref().unwrap_or(tune);
        let layout = lay_out(target, options, width);
        let mut system_offsets = Vec::with_capacity(layout.systems.len());
        let mut total_height = 0.0_f64;
        // `lay_out` expects `width` margins-included; widen only if a dense bar exceeds it.
        let mut page_w = width;
        for system in &layout.systems {
            let bounds = system_bounds(&system.marks, options.margin, width);
            page_w = page_w.max(bounds.width);
            system_offsets.push((total_height, bounds));
            total_height += bounds.height;
        }
        Ok(Self {
            title: target.header.title.clone(),
            width,
            staff_spacing: options.staff_spacing,
            margin: options.margin,
            color: options.color.clone(),
            voices,
            selected_voice: voice_filter.map(str::to_string),
            layout,
            system_offsets,
            page_w,
            total_height,
        })
    }

    /// Bar timing entries (quarter-note beats as written).
    pub fn bars(&self) -> &[BarTime] {
        &self.layout.bars
    }

    /// Locate the playhead cursor at `beat`, or `None` if outside the tune.
    pub fn cursor_at(&self, beat: f64) -> Option<ScoreCursor> {
        let (bar_number, beat_in_bar) = self.layout.bar_at(beat)?;
        for (system_index, system) in self.layout.systems.iter().enumerate() {
            if let Some(x) = system.x_at(beat) {
                let top_y = system.staves.first().copied().unwrap_or(0.0);
                let bottom_y = system
                    .staves
                    .last()
                    .copied()
                    .unwrap_or(top_y)
                    + self.staff_spacing * 4.0;
                return Some(ScoreCursor {
                    system_index,
                    x,
                    top_y,
                    bottom_y,
                    bar_number,
                    beat_in_bar,
                });
            }
        }
        None
    }

    /// Convert a tap/gaze x-coordinate inside `system_index` into `(bar, beat_in_bar)`.
    pub fn bar_at_x(&self, system_index: usize, x: f64) -> Option<(usize, f64)> {
        let system = self.layout.systems.get(system_index)?;
        let beat = system.beat_at(x);
        self.layout.bar_at(beat)
    }

    /// Total written length in quarter-note beats (0 for an empty score).
    pub fn total_beats(&self) -> f64 {
        self.layout
            .bars
            .last()
            .map(|b| b.start + b.length)
            .unwrap_or(0.0)
    }

    /// Locate the GPU beat cursor in normalized `[0, 1]` texture UVs (matching
    /// [`Self::to_svg`]'s stacked multi-system layout). O(1) via cached bounds.
    pub fn cursor_uv(&self, beat: f64) -> Option<ScoreCursorUv> {
        let cursor = self.cursor_at(beat)?;
        let (sys_y, bounds) = self.system_offsets.get(cursor.system_index)?;
        if self.page_w <= 0.0 || self.total_height <= 0.0 {
            return None;
        }
        let pad = self.staff_spacing * 0.6;
        let u = ((cursor.x - bounds.origin_x) / self.page_w).clamp(0.0, 1.0) as f32;
        let v_top = ((sys_y + (cursor.top_y - pad) - bounds.origin_y) / self.total_height)
            .clamp(0.0, 1.0) as f32;
        let v_bottom = ((sys_y + (cursor.bottom_y + pad) - bounds.origin_y) / self.total_height)
            .clamp(0.0, 1.0) as f32;
        Some(ScoreCursorUv { u, v_top, v_bottom })
    }

    /// Render a stacked multi-system SVG with the given background color and
    /// optional beat cursor line.
    pub fn to_svg(&self, bg_hex: &str, cursor: Option<(f64, &str)>) -> String {
        let cursor_pos = cursor.and_then(|(b, color)| self.cursor_at(b).map(|c| (c, color)));
        let page_w = self.page_w;
        let total_height = self.total_height;
        let mut out = String::with_capacity(4096);
        let _ = writeln!(
            out,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {page_w:.2} {total_height:.2}" width="{page_w:.0}" height="{total_height:.0}">"#,
        );
        let _ = writeln!(
            out,
            r#"<rect x="0" y="0" width="{page_w:.2}" height="{total_height:.2}" fill="{bg_hex}"/>"#,
        );
        for (idx, system) in self.layout.systems.iter().enumerate() {
            let (offset_y, bounds) = &self.system_offsets[idx];
            let mut inner = String::with_capacity(2048);
            write_elements(&mut inner, &system.marks, &self.color);
            if let Some((c, cursor_color)) = cursor_pos.filter(|(c, _)| c.system_index == idx) {
                let _ = writeln!(
                    inner,
                    r#"<line x1="{:.2}" y1="{:.2}" x2="{:.2}" y2="{:.2}" stroke="{cursor_color}" stroke-width="2.5" stroke-linecap="round"/>"#,
                    c.x,
                    c.top_y - self.staff_spacing * 0.6,
                    c.x,
                    c.bottom_y + self.staff_spacing * 0.6,
                );
            }
            let _ = writeln!(
                out,
                r#"<g transform="translate({:.2}, {:.2})">{inner}</g>"#,
                -bounds.origin_x,
                offset_y - bounds.origin_y,
            );
        }
        out.push_str("</svg>\n");
        out
    }

    /// Render a stacked multi-system SVG preview on warm paper with an optional
    /// beat cursor line.
    pub fn to_preview_svg(&self, beat: Option<f64>, cursor_color: &str) -> String {
        self.to_svg("#f6f1e7", beat.map(|b| (b, cursor_color)))
    }
}

fn list_voices(tune: &Tune) -> Vec<VoiceSummary> {
    tune.voices
        .iter()
        .enumerate()
        .map(|(i, voice)| {
            let id = voice
                .id
                .clone()
                .unwrap_or_else(|| (i + 1).to_string());
            let name = voice
                .name
                .clone()
                .or_else(|| {
                    tune.header
                        .voice_defs
                        .iter()
                        .find(|d| Some(&d.id) == voice.id.as_ref())
                        .and_then(|d| d.name.clone())
                })
                .unwrap_or_else(|| id.clone());
            VoiceSummary { id, name }
        })
        .collect()
}

fn filter_tune_voice(tune: &Tune, wanted: &str) -> Result<Tune, String> {
    let wanted_lower = wanted.trim().to_ascii_lowercase();
    let matched: Vec<_> = tune
        .voices
        .iter()
        .enumerate()
        .filter(|(idx, v)| {
            let synth_id = (idx + 1).to_string();
            let id_match = v
                .id
                .as_ref()
                .map(|id| id.to_ascii_lowercase() == wanted_lower)
                .unwrap_or_else(|| synth_id == wanted_lower);
            let name_match = v
                .name
                .as_ref()
                .is_some_and(|n| n.to_ascii_lowercase() == wanted_lower);
            let def_name_match = tune.header.voice_defs.iter().any(|d| {
                Some(&d.id) == v.id.as_ref()
                    && d.name
                        .as_ref()
                        .is_some_and(|n| n.to_ascii_lowercase() == wanted_lower)
            });
            id_match || name_match || def_name_match
        })
        .map(|(_, v)| v.clone())
        .collect();
    if matched.is_empty() {
        let available: Vec<_> = list_voices(tune)
            .into_iter()
            .map(|v| format!("{} ({})", v.id, v.name))
            .collect();
        return Err(format!(
            "voice '{wanted}' not found in tune (available: {})",
            available.join(", ")
        ));
    }
    let mut out = tune.clone();
    out.voices = matched;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUET: &str = "X:1\nT:Trombone Check\nM:4/4\nL:1/4\nV:1 name=\"Trombone 1\"\nV:2 name=\"Trombone 2\"\nK:Bb clef=bass\nV:1\nB,,C,D,E,|F,4|G,A,B,C|D4|\nV:2\nF,,4|B,,4|E,,4|F,,4|\n";

    #[test]
    fn cursor_and_tap_round_trip_across_systems() {
        let opts = EngravingOptions::default();
        let panel = ScorePanel::from_abc(DUET, 320.0, &opts, None).unwrap();
        assert!(panel.layout.systems.len() >= 2);
        let cursor = panel.cursor_at(5.5).expect("beat 5.5 on page");
        assert_eq!(cursor.bar_number, 2);
        assert!((cursor.beat_in_bar - 2.5).abs() < 1e-6);
        let hit = panel.bar_at_x(cursor.system_index, cursor.x).unwrap();
        assert_eq!(hit.0, 2);
        assert!((hit.1 - 2.5).abs() < 1e-6);
    }

    #[test]
    fn missing_voice_refuses_loudly_instead_of_substituting() {
        let opts = EngravingOptions::default();
        let err = match ScorePanel::from_abc(DUET, 640.0, &opts, Some("Tuba")) {
            Ok(_) => panic!("expected missing voice error"),
            Err(e) => e,
        };
        assert!(err.contains("Tuba") && err.contains("Trombone 1"), "{err}");
        let only_two = ScorePanel::from_abc(DUET, 640.0, &opts, Some("2")).unwrap();
        assert_eq!(only_two.layout.systems[0].staves.len(), 1);
    }

    #[test]
    fn preview_svg_includes_cursor_line_when_beat_is_in_range() {
        let opts = EngravingOptions::default();
        let panel = ScorePanel::from_abc(DUET, 420.0, &opts, Some("1")).unwrap();
        let svg = panel.to_preview_svg(Some(2.0), "#d9480f");
        assert!(svg.contains("<svg") && svg.contains("#d9480f"));
    }

    #[test]
    fn cursor_uv_stays_inside_texture_and_advances() {
        let opts = EngravingOptions::default();
        let panel = ScorePanel::from_abc(DUET, 320.0, &opts, None).unwrap();
        assert_eq!(panel.page_w, 320.0, "margins are already included in layout width");
        let a = panel.cursor_uv(1.0).unwrap();
        let b = panel.cursor_uv(2.0).unwrap();
        assert!((0.0..=1.0).contains(&a.u) && (0.0..=1.0).contains(&a.v_top));
        assert!(a.v_top < a.v_bottom && a.v_bottom <= 1.0);
        assert!(b.u > a.u, "beat 2 should sit right of beat 1 on the same system");
    }

    #[test]
    fn single_voice_without_v_header_selects_as_part_one() {
        let opts = EngravingOptions::default();
        let single = "X:1\nT:Solo\nM:4/4\nL:1/4\nK:C\nCDEF|G4|\n";
        let panel = ScorePanel::from_abc(single, 640.0, &opts, Some("1")).unwrap();
        assert_eq!(panel.layout.systems[0].staves.len(), 1);
    }
}
