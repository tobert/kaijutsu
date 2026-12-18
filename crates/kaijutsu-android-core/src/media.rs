//! Inline media rasterization (SVG + ABC sheet music → PNG) and CAS binary
//! framing for Android.
//!
//! Uses `kaijutsu-abc` (pure-Rust parser + Bravura/SMuFL vector engraver) and
//! `resvg` + `usvg` + `tiny-skia` (pure-Rust SVG rasterizer + PNG encoder) so
//! Android renders inline SVGs and sheet music cleanly via `BitmapFactory` with
//! zero extra Android dependencies.

use std::sync::{Arc, OnceLock};

use kaijutsu_abc::engrave::{
    EngravingOptions,
    ir::engraving_bounds,
    layout::engrave_systems,
    svg::write_elements,
};

/// Binary frame tag for an error reply over `jbyteArray`.
pub const MEDIA_FRAME_ERROR: u8 = 0;
/// Binary frame tag for raw encoded image bytes (PNG/JPEG/WebP/GIF).
pub const MEDIA_FRAME_BYTES: u8 = 1;

/// Safety clamp on rasterized output width/height in pixels.
const MAX_RASTER_WIDTH: u32 = 2400;
const MAX_RASTER_HEIGHT: u32 = 4096;

/// Soft warm-paper background for engraved sheet music (readable in both light
/// and dark Android themes, especially on a tablet sitting on a piano stand).
const SCORE_PAPER_BG: [u8; 4] = [0xFA, 0xF8, 0xF4, 0xFF];
const SCORE_INK_HEX: &str = "#1A1A1A";

/// Encode image bytes with tag `1` for JNI `jbyteArray` transfer.
pub fn encode_media_bytes_frame(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + bytes.len());
    out.push(MEDIA_FRAME_BYTES);
    out.extend_from_slice(bytes);
    out
}

/// Encode an error string with tag `0` for JNI `jbyteArray` transfer.
pub fn encode_media_error_frame(msg: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + msg.len());
    out.push(MEDIA_FRAME_ERROR);
    out.extend_from_slice(msg.as_bytes());
    out
}

/// Lazily loaded font database for `usvg` `<text>` elements (score titles,
/// tempo markings, chord symbols, SVG diagrams). Explicitly scans Android's
/// `/system/fonts` directory when present.
fn svg_fontdb() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        if db.is_empty() {
            let android_fonts = std::path::Path::new("/system/fonts");
            if android_fonts.is_dir() {
                db.load_fonts_dir(android_fonts);
            }
        }
        // Provide sensible serif/sans defaults for Android Noto/Roboto fonts.
        if db.faces().next().is_some() {
            for candidate in ["Noto Serif", "Droid Serif", "Roboto", "DejaVu Serif"] {
                if db
                    .faces()
                    .any(|f| f.families.iter().any(|(name, _)| name == candidate))
                {
                    db.set_serif_family(candidate);
                    break;
                }
            }
            for candidate in ["Roboto", "Noto Sans", "DejaVu Sans"] {
                if db
                    .faces()
                    .any(|f| f.families.iter().any(|(name, _)| name == candidate))
                {
                    db.set_sans_serif_family(candidate);
                    break;
                }
            }
        }
        Arc::new(db)
    })
    .clone()
}

/// Rasterize an SVG document into PNG bytes scaled cleanly to fit within
/// `max_width_px` (aspect ratio preserved). Optional `bg_rgba` fills an opaque
/// background before drawing.
pub fn render_svg_to_png(
    svg: &str,
    max_width_px: u32,
    bg_rgba: Option<[u8; 4]>,
) -> Result<Vec<u8>, String> {
    if svg.trim().is_empty() {
        return Err("empty SVG document".into());
    }
    let opts = usvg::Options {
        fontdb: svg_fontdb(),
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(svg, &opts).map_err(|e| format!("SVG parse failed: {e}"))?;
    let size = tree.size();
    let svg_w = size.width();
    let svg_h = size.height();
    if svg_w <= 0.0 || svg_h <= 0.0 {
        return Err("SVG has zero intrinsic dimensions".into());
    }

    let target_w = max_width_px.clamp(120, MAX_RASTER_WIDTH) as f32;
    let mut scale = target_w / svg_w;
    if svg_h * scale > MAX_RASTER_HEIGHT as f32 {
        scale = MAX_RASTER_HEIGHT as f32 / svg_h;
    }
    let px_w = ((svg_w * scale).round() as u32).clamp(1, MAX_RASTER_WIDTH);
    let px_h = ((svg_h * scale).round() as u32).clamp(1, MAX_RASTER_HEIGHT);

    let mut pixmap =
        tiny_skia::Pixmap::new(px_w, px_h).ok_or_else(|| "failed to allocate PNG pixmap".to_string())?;
    if let Some([r, g, b, a]) = bg_rgba {
        pixmap.fill(tiny_skia::Color::from_rgba8(r, g, b, a));
    }
    let transform = tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap
        .encode_png()
        .map_err(|e| format!("PNG encode failed: {e}"))
}

/// Engrave an ABC notation string into a stacked multi-system SVG sized for
/// `target_width_px` (at ~2 px per SVG user unit for crisp retina staves).
pub fn engrave_abc_to_svg(abc_source: &str, target_width_px: u32) -> Result<String, String> {
    let parsed = kaijutsu_abc::parse(abc_source);
    if parsed.value.is_empty() {
        let reason = parsed
            .feedback
            .first()
            .map(|f| f.message.clone())
            .unwrap_or_else(|| "no ABC tune found".into());
        return Err(reason);
    }

    // ~2.0 px per SVG unit gives crisp noteheads & staff lines on phone and tablet displays.
    let svg_width = (target_width_px.clamp(320, MAX_RASTER_WIDTH) as f64 / 2.0).clamp(320.0, 960.0);
    let opts = EngravingOptions {
        staff_spacing: 10.0,
        margin: 14.0,
        color: SCORE_INK_HEX.to_string(),
    };

    let mut system_blocks: Vec<(f64, f64, f64, f64, String)> = Vec::new();
    let mut max_w: f64 = 0.0;
    let mut total_h: f64 = 0.0;
    let system_gap: f64 = 12.0;

    for tune in &parsed.value {
        let systems = engrave_systems(tune, &opts, svg_width);
        for elems in &systems {
            if elems.is_empty() {
                continue;
            }
            let bounds = engraving_bounds(elems, opts.margin);
            if bounds.width <= 0.0 || bounds.height <= 0.0 {
                continue;
            }
            let mut inner = String::with_capacity(2048);
            write_elements(&mut inner, elems, &opts.color);
            if !system_blocks.is_empty() {
                total_h += system_gap;
            }
            let y_offset = total_h;
            total_h += bounds.height;
            max_w = max_w.max(bounds.width);
            system_blocks.push((bounds.origin_x, bounds.origin_y, y_offset, bounds.height, inner));
        }
    }

    if system_blocks.is_empty() {
        return Err("ABC tune engraved 0 visible systems".into());
    }

    let mut svg = String::with_capacity(system_blocks.len() * 2048 + 256);
    svg.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {:.1} {:.1}\" width=\"{:.0}\" height=\"{:.0}\">\n",
        max_w, total_h, max_w, total_h
    ));
    for (ox, oy, y_offset, _, inner) in system_blocks {
        svg.push_str(&format!(
            "  <g transform=\"translate({:.1},{:.1})\">\n{inner}  </g>\n",
            -ox,
            y_offset - oy
        ));
    }
    svg.push_str("</svg>\n");
    Ok(svg)
}

/// Engrave an ABC score and rasterize it into crisp paper-backed PNG bytes.
pub fn render_abc_to_png(abc_source: &str, target_width_px: u32) -> Result<Vec<u8>, String> {
    let svg = engrave_abc_to_svg(abc_source, target_width_px)?;
    render_svg_to_png(&svg, target_width_px, Some(SCORE_PAPER_BG))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_ABC: &str = "\
X:1
T:Test Melody
M:4/4
L:1/8
Q:1/4=120
K:G
GABc dedB|cBAG D2D2|
";

    #[test]
    fn engraves_and_rasterizes_abc_to_valid_png() {
        let png = render_abc_to_png(SAMPLE_ABC, 960).expect("render ABC to PNG");
        // PNG magic header
        assert!(png.len() > 256, "expected non-trivial PNG, got {} bytes", png.len());
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn rasterizes_plain_svg_to_valid_png() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120 60" width="120" height="60"><rect x="4" y="4" width="112" height="52" rx="8" fill="#4f46e5"/></svg>"##;
        let png = render_svg_to_png(svg, 480, None).expect("render SVG to PNG");
        assert!(png.len() > 64);
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn media_frames_encode_bytes_and_error_tags() {
        let ok = encode_media_bytes_frame(b"PNG");
        assert_eq!(ok, vec![MEDIA_FRAME_BYTES, b'P', b'N', b'G']);
        let err = encode_media_error_frame("missing");
        assert_eq!(err[0], MEDIA_FRAME_ERROR);
        assert_eq!(&err[1..], b"missing");
    }
}
