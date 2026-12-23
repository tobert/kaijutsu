//! Inline media rasterization (SVG + ABC sheet music → PNG) and CAS binary
//! framing for Android.
//!
//! Uses `kaijutsu-abc` (pure-Rust parser + Bravura/SMuFL vector engraver) and
//! `resvg` + `usvg` + `tiny-skia` (pure-Rust SVG rasterizer + PNG encoder) so
//! Android renders inline SVGs and sheet music cleanly via `BitmapFactory` with
//! zero extra Android dependencies.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Instant;

use kaijutsu_abc::engrave::{
    EngravingOptions,
    ir::system_bounds,
    layout::engrave_systems,
    svg::{to_svg_in, write_elements},
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Safety clamp on uploaded image payloads (downscaled JPEGs are typically < 1 MiB).
pub const MAX_IMAGE_UPLOAD_BYTES: usize = 8 * 1024 * 1024;

/// Validate raster image magic bytes and size cap, returning `(mime, file_ext)`.
pub fn detect_image_format(bytes: &[u8]) -> Result<(&'static str, &'static str), String> {
    if bytes.is_empty() {
        return Err("image payload is empty".into());
    }
    if bytes.len() > MAX_IMAGE_UPLOAD_BYTES {
        return Err(format!(
            "image too large ({} bytes; max {MAX_IMAGE_UPLOAD_BYTES})",
            bytes.len()
        ));
    }
    if bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF] {
        return Ok(("image/jpeg", "jpg"));
    }
    if bytes.len() >= 8 && bytes[0..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Ok(("image/png", "png"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok(("image/webp", "webp"));
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Ok(("image/gif", "gif"));
    }
    Err("unsupported image format (expected JPEG, PNG, WebP, or GIF)".into())
}

/// Binary frame tag for an error reply over `jbyteArray`.
pub const MEDIA_FRAME_ERROR: u8 = 0;
/// Binary frame tag for raw encoded image bytes (PNG/JPEG/WebP/GIF).
pub const MEDIA_FRAME_BYTES: u8 = 1;
/// Binary frame tag indicating a CAS media object is audio (payload is UTF-8 MIME, e.g. `audio/wav`).
pub const MEDIA_FRAME_AUDIO: u8 = 2;

/// Safety clamp on rasterized output width/height in pixels.
const MAX_RASTER_WIDTH: u32 = 2400;
const MAX_RASTER_HEIGHT: u32 = 4096;

/// Soft warm-paper background for engraved sheet music (readable in both light
/// and dark Android themes, especially on a tablet sitting on a piano stand).
const SCORE_PAPER_BG: [u8; 4] = [0xFA, 0xF8, 0xF4, 0xFF];
const SCORE_INK_HEX: &str = "#1A1A1A";

/// Duration (ms) of the most recent ABC engraving/rasterization pass, exposed
/// in `MobileStandTelemetry`.
static LAST_ABC_ENGRAVE_MS: AtomicU64 = AtomicU64::new(0);

pub fn last_abc_engrave_ms() -> u64 {
    LAST_ABC_ENGRAVE_MS.load(Ordering::Relaxed)
}

/// Measured dimensions of one engraved staff system at the requested width & scale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbcSystemMeta {
    pub index: usize,
    pub width: u32,
    pub height: u32,
    pub tune_index: usize,
}

/// One selectable musical voice/part extracted from a multi-voice ABC score
/// (e.g. `V:1 name="Trombone 1"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbcVoiceMeta {
    pub id: String,
    pub label: String,
}

/// Layout manifest for per-system ABC rendering & whole-system page turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbcLayoutManifest {
    pub title: String,
    pub tune_count: usize,
    pub system_count: usize,
    pub systems: Vec<AbcSystemMeta>,
    /// Available voices in the score (empty or length 1 for single-voice scores).
    #[serde(default)]
    pub voices: Vec<AbcVoiceMeta>,
    /// Active voice ID when filtered to one part; `None` for full score or when
    /// the requested voice is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_voice: Option<String>,
    /// Set when the caller requested a specific voice ID that is absent from
    /// this chart. In that case `systems` is empty — the stand must warn the
    /// musician and let them choose explicitly rather than silently
    /// substituting a different part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_voice: Option<String>,
}

struct CachedSystemSvg {
    meta: AbcSystemMeta,
    svg: String,
}

struct CachedAbcLayout {
    manifest: AbcLayoutManifest,
    systems: Vec<CachedSystemSvg>,
}

const LAYOUT_CACHE_CAP: usize = 8;

static ABC_LAYOUT_CACHE: LazyLock<Mutex<VecDeque<(u64, Arc<CachedAbcLayout>)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(LAYOUT_CACHE_CAP)));

fn layout_cache_key(
    abc_source: &str,
    target_width_px: u32,
    staff_scale_pct: u32,
    voice_filter: Option<&str>,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    abc_source.hash(&mut h);
    target_width_px.hash(&mut h);
    staff_scale_pct.hash(&mut h);
    voice_filter.unwrap_or("").hash(&mut h);
    h.finish()
}

fn extract_tune_voices(tune: &kaijutsu_abc::Tune) -> Vec<AbcVoiceMeta> {
    let mut out = Vec::new();
    for (idx, v) in tune.voices.iter().enumerate() {
        let id = v
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| (idx + 1).to_string());
        let header_name = tune
            .header
            .voice_defs
            .iter()
            .find(|vd| vd.id.eq_ignore_ascii_case(&id))
            .and_then(|vd| vd.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = v
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(header_name)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("Voice {id}"));
        if !out.iter().any(|existing: &AbcVoiceMeta| existing.id.eq_ignore_ascii_case(&id)) {
            out.push(AbcVoiceMeta { id, label });
        }
    }
    out
}

enum VoiceFilterResult {
    /// No voice filter requested — engrave the full score.
    FullScore(kaijutsu_abc::Tune),
    /// Requested voice matched — engrave only that voice.
    Matched(kaijutsu_abc::Tune, String),
    /// Requested voice is absent from this tune — never substitute silently.
    Missing(String),
}

fn filter_tune_to_voice(
    tune: &kaijutsu_abc::Tune,
    voice_filter: Option<&str>,
) -> VoiceFilterResult {
    let Some(req) = voice_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return VoiceFilterResult::FullScore(tune.clone());
    };
    let matched = tune.voices.iter().enumerate().find(|(idx, v)| {
        let vid = v
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| (idx + 1).to_string());
        if vid.eq_ignore_ascii_case(req) {
            return true;
        }
        if v.name
            .as_deref()
            .is_some_and(|n| n.trim().eq_ignore_ascii_case(req))
        {
            return true;
        }
        tune.header
            .voice_defs
            .iter()
            .find(|vd| vd.id.eq_ignore_ascii_case(&vid))
            .and_then(|vd| vd.name.as_deref())
            .is_some_and(|n| n.trim().eq_ignore_ascii_case(req))
    });
    let Some((idx, voice)) = matched else {
        return VoiceFilterResult::Missing(req.to_string());
    };
    let resolved_id = voice
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| (idx + 1).to_string());
    let mut filtered = tune.clone();
    // Keep `header.voice_defs` intact so clef=bass / transpose= attributes stay honored.
    filtered.voices = vec![voice.clone()];
    VoiceFilterResult::Matched(filtered, resolved_id)
}

fn get_or_build_abc_layout(
    abc_source: &str,
    target_width_px: u32,
    staff_scale_pct: u32,
    voice_filter: Option<&str>,
) -> Result<Arc<CachedAbcLayout>, String> {
    let width_clamped = target_width_px.clamp(320, MAX_RASTER_WIDTH);
    let scale_clamped = staff_scale_pct.clamp(70, 160);
    let norm_filter = voice_filter.map(str::trim).filter(|s| !s.is_empty());
    let key = layout_cache_key(abc_source, width_clamped, scale_clamped, norm_filter);
    {
        let cache = ABC_LAYOUT_CACHE.lock();
        if let Some((_, existing)) = cache.iter().find(|(k, _)| *k == key) {
            return Ok(existing.clone());
        }
    }

    let started = Instant::now();
    let parsed = kaijutsu_abc::parse(abc_source);
    if parsed.value.is_empty() {
        let reason = parsed
            .feedback
            .first()
            .map(|f| f.message.clone())
            .unwrap_or_else(|| "no ABC tune found".into());
        return Err(reason);
    }

    let voices = parsed
        .value
        .first()
        .map(extract_tune_voices)
        .unwrap_or_default();

    let title = parsed
        .value
        .first()
        .and_then(|t| t.header.titles.first())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            abc_source
                .lines()
                .map(str::trim)
                .find_map(|l| l.strip_prefix("T:").map(|v| v.trim().to_string()))
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| "Score".to_string());

    // Higher staff_scale_pct narrows SVG user-space width so `engrave_systems`
    // reflows fewer, larger bars per line (true vector reflow, not blurry zoom).
    let scale_factor = scale_clamped as f64 / 100.0;
    let svg_width = ((width_clamped as f64 / 2.0) / scale_factor).clamp(240.0, 1100.0);
    let opts = EngravingOptions {
        staff_spacing: 10.0,
        margin: 14.0,
        color: SCORE_INK_HEX.to_string(),
    };

    let mut systems = Vec::new();
    let mut active_voice: Option<String> = None;
    let mut missing_voice: Option<String> = None;
    for (tune_index, tune) in parsed.value.iter().enumerate() {
        let engraved_tune = match filter_tune_to_voice(tune, norm_filter) {
            VoiceFilterResult::FullScore(t) => t,
            VoiceFilterResult::Matched(t, resolved) => {
                if active_voice.is_none() {
                    active_voice = Some(resolved);
                }
                t
            }
            VoiceFilterResult::Missing(req) => {
                if missing_voice.is_none() {
                    missing_voice = Some(req);
                }
                continue;
            }
        };
        for elems in engrave_systems(&engraved_tune, &opts, svg_width) {
            // One page width for every system keeps the staff size constant.
            let bounds = system_bounds(&elems, opts.margin, svg_width);
            let svg = to_svg_in(&elems, &bounds, &opts.color);
            let px_scale = (width_clamped as f64 / bounds.width).min(MAX_RASTER_HEIGHT as f64 / bounds.height);
            let px_w = ((bounds.width * px_scale).round() as u32).clamp(1, MAX_RASTER_WIDTH);
            let px_h = ((bounds.height * px_scale).round() as u32).clamp(1, MAX_RASTER_HEIGHT);
            let index = systems.len();
            systems.push(CachedSystemSvg {
                meta: AbcSystemMeta {
                    index,
                    width: px_w,
                    height: px_h,
                    tune_index,
                },
                svg,
            });
        }
    }

    if active_voice.is_some() {
        // At least one tune matched the requested voice.
        missing_voice = None;
    }

    if systems.is_empty() && missing_voice.is_none() {
        return Err("ABC tune engraved 0 visible systems".into());
    }

    let manifest = AbcLayoutManifest {
        title,
        tune_count: parsed.value.len(),
        system_count: systems.len(),
        systems: systems.iter().map(|s| s.meta.clone()).collect(),
        voices,
        active_voice,
        missing_voice,
    };
    let built = Arc::new(CachedAbcLayout { manifest, systems });
    LAST_ABC_ENGRAVE_MS.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);

    let mut cache = ABC_LAYOUT_CACHE.lock();
    if cache.len() >= LAYOUT_CACHE_CAP {
        cache.pop_front();
    }
    cache.push_back((key, built.clone()));
    Ok(built)
}

/// Measure and cache per-system ABC layout at the given pixel width and scale %.
pub fn measure_abc_systems(
    abc_source: &str,
    target_width_px: u32,
    staff_scale_pct: u32,
) -> Result<AbcLayoutManifest, String> {
    measure_abc_systems_for_voice(abc_source, target_width_px, staff_scale_pct, None)
}

/// Measure per-system ABC layout optionally filtered to a single `V:` part.
pub fn measure_abc_systems_for_voice(
    abc_source: &str,
    target_width_px: u32,
    staff_scale_pct: u32,
    voice_filter: Option<&str>,
) -> Result<AbcLayoutManifest, String> {
    let layout = get_or_build_abc_layout(abc_source, target_width_px, staff_scale_pct, voice_filter)?;
    Ok(layout.manifest.clone())
}

/// Render one engraved ABC staff system (`0..system_count`) to a crisp warm-paper PNG.
pub fn render_abc_system_png(
    abc_source: &str,
    system_index: usize,
    target_width_px: u32,
    staff_scale_pct: u32,
) -> Result<Vec<u8>, String> {
    render_abc_system_png_for_voice(abc_source, system_index, target_width_px, staff_scale_pct, None)
}

/// Render one engraved ABC staff system optionally filtered to a single `V:` part.
pub fn render_abc_system_png_for_voice(
    abc_source: &str,
    system_index: usize,
    target_width_px: u32,
    staff_scale_pct: u32,
    voice_filter: Option<&str>,
) -> Result<Vec<u8>, String> {
    let started = Instant::now();
    let layout = get_or_build_abc_layout(abc_source, target_width_px, staff_scale_pct, voice_filter)?;
    let sys = layout
        .systems
        .get(system_index)
        .ok_or_else(|| format!("system index {system_index} out of range ({})", layout.systems.len()))?;
    let png = render_svg_to_png(&sys.svg, sys.meta.width, Some(SCORE_PAPER_BG))?;
    LAST_ABC_ENGRAVE_MS.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
    Ok(png)
}

/// Encode image bytes with tag `1` for JNI `jbyteArray` transfer.
pub fn encode_media_bytes_frame(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + bytes.len());
    out.push(MEDIA_FRAME_BYTES);
    out.extend_from_slice(bytes);
    out
}

pub fn encode_media_audio_frame(mime: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + mime.len());
    out.push(MEDIA_FRAME_AUDIO);
    out.extend_from_slice(mime.as_bytes());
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
    encode_png(&pixmap)
}

/// Encode a pixmap as PNG. Encoding takes most of the time to show a score,
/// so this trades file size for speed: the bytes only cross JNI to be decoded
/// again. An opaque picture drops its alpha channel.
fn encode_png(pixmap: &tiny_skia::Pixmap) -> Result<Vec<u8>, String> {
    let opaque = pixmap.pixels().iter().all(|p| p.alpha() == u8::MAX);
    let mut data = Vec::with_capacity(pixmap.data().len());
    for pixel in pixmap.pixels() {
        let c = pixel.demultiply();
        data.extend_from_slice(&[c.red(), c.green(), c.blue()]);
        if !opaque {
            data.push(c.alpha());
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, pixmap.width(), pixmap.height());
    encoder.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&data))
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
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
            let bounds = system_bounds(elems, opts.margin, svg_width);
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

    /// Decode a PNG to its size and RGB pixels.
    fn decode(png: &[u8]) -> (usize, usize, Vec<[u8; 3]>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().expect("PNG header");
        let mut data = vec![0; reader.output_buffer_size().expect("PNG size")];
        let info = reader.next_frame(&mut data).expect("PNG pixels");
        let step = info.color_type.samples();
        let pixels = data[..info.buffer_size()].chunks_exact(step).map(|p| [p[0], p[1], p[2]]).collect();
        (info.width as usize, info.height as usize, pixels)
    }

    /// Rows of the staff lines, read just right of the margin, where nothing
    /// else is drawn on a single staff.
    fn staff_rows(png: &[u8], margin: usize) -> Vec<usize> {
        let (width, height, pixels) = decode(png);
        let dark = |y: usize| pixels[y * width + margin + 3][0] < 200;
        (1..height).filter(|&y| dark(y) && !dark(y - 1)).collect()
    }

    #[test]
    fn a_whole_tune_renders_at_the_requested_width() {
        let (width, height, pixels) = decode(&render_abc_to_png(SAMPLE_ABC, 960).expect("render ABC to PNG"));
        assert_eq!(width, 960);
        assert!(height > 100, "{height}");
        let dark = pixels.iter().filter(|p| p[0] < 100).count();
        assert!(dark > 1000 && dark < pixels.len() / 4, "{dark} dark pixels");
    }

    /// A view narrower than the smallest layout still gets the size it was told.
    #[test]
    fn a_narrow_view_gets_the_measured_size() {
        let page = measure_abc_systems(SAMPLE_ABC, 200, 100).expect("measure");
        let (width, height, _) = decode(&render_abc_system_png(SAMPLE_ABC, 0, 200, 100).expect("render"));
        assert_eq!((width, height), (page.systems[0].width as usize, page.systems[0].height as usize));
    }

    /// Every system of a page is drawn at one scale, including a last one
    /// that does not fill its line.
    #[test]
    fn all_systems_share_one_staff_size() {
        let abc = "X:1\nT:A title that is a good deal wider than the page it goes on\nM:4/4\nL:1/8\nK:Bb clef=bass\nB,CDE FGAB|c,d,e,f, g,4|B,8|]\n";
        let page = measure_abc_systems(abc, 500, 100).expect("measure");
        assert!(page.system_count >= 2);
        let mut gaps = Vec::new();
        for i in 0..page.system_count {
            let png = render_abc_system_png(abc, i, 500, 100).expect("render");
            let (width, height, _) = decode(&png);
            assert_eq!((width, height), (page.systems[i as usize].width as usize, page.systems[i as usize].height as usize));
            assert_eq!(width, 500);
            let rows = staff_rows(&png, 14 * 500 / 250);
            let lines = &rows[rows.len() - 5..];
            gaps.push(lines[4] - lines[0]);
        }
        assert!(gaps.iter().max().unwrap() - gaps.iter().min().unwrap() <= 1, "{gaps:?}");
    }

    #[test]
    fn per_system_abc_layout_measures_reflows_and_renders_each_system() {
        let longer_abc = "\
X:1
T:Anime OST Jam
M:4/4
L:1/8
Q:1/4=128
K:F#m
\"F#m9\"FGA2 B2c2|\"Dmaj7\"d2cB A4|\"E6\"B2AG F2E2|\"C#m7\"G2FE C4|
\"Bm9\"DEF2 G2A2|\"C#m7\"B2AG F4|\"Dmaj9\"A2GF E2D2|\"E7\"E8|
";
        let compact = measure_abc_systems(longer_abc, 960, 80).expect("measure 80%");
        let large = measure_abc_systems(longer_abc, 960, 140).expect("measure 140%");
        assert_eq!(compact.title, "Anime OST Jam");
        assert!(
            large.system_count > compact.system_count,
            "larger staff scale ({}) should take more systems than smaller ({})",
            large.system_count,
            compact.system_count
        );
        let sys0_png = render_abc_system_png(longer_abc, 0, 960, 110).expect("render system 0");
        assert_eq!(decode(&sys0_png).0, 960);
    }

    #[test]
    fn rasterizes_plain_svg_to_valid_png() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120 60" width="120" height="60"><rect x="4" y="4" width="112" height="52" rx="8" fill="#4f46e5"/></svg>"##;
        let png = render_svg_to_png(svg, 480, None).expect("render SVG to PNG");
        let (width, height, pixels) = decode(&png);
        assert_eq!((width, height), (480, 240));
        assert_eq!(pixels[120 * width + 240], [0x4f, 0x46, 0xe5]);
    }

    #[test]
    fn detect_image_format_recognizes_supported_magic_bytes() {
        assert_eq!(detect_image_format(&[0xFF, 0xD8, 0xFF, 0xE0]), Ok(("image/jpeg", "jpg")));
        assert_eq!(
            detect_image_format(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Ok(("image/png", "png"))
        );
        assert_eq!(
            detect_image_format(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Ok(("image/webp", "webp"))
        );
        assert_eq!(detect_image_format(b"GIF89a\x01\x00"), Ok(("image/gif", "gif")));
        assert!(detect_image_format(b"").is_err());
        assert!(detect_image_format(b"not an image").is_err());
        let mut oversized = vec![0xFF, 0xD8, 0xFF];
        oversized.resize(MAX_IMAGE_UPLOAD_BYTES + 1, 0);
        assert!(detect_image_format(&oversized).is_err());
    }

    #[test]
    fn media_frames_encode_bytes_and_error_tags() {
        let ok = encode_media_bytes_frame(b"PNG");
        assert_eq!(ok, vec![MEDIA_FRAME_BYTES, b'P', b'N', b'G']);
        let err = encode_media_error_frame("missing");
        assert_eq!(err[0], MEDIA_FRAME_ERROR);
        assert_eq!(&err[1..], b"missing");
    }

    #[test]
    fn multi_voice_abc_extracts_parts_and_filters_each_trombone_independently() {
        let duet = "\
X:1
T:Trombone Duet
M:4/4
L:1/4
V:1 name=\"Trombone 1\" clef=bass
V:2 name=\"Trombone 2\" clef=bass
K:Bb
[V:1] B,2 D2 | F2 B2 | A2 G2 | F4 |
[V:2] B,,2 F,2 | D,2 B,,2 | C,2 E,2 | F,4 |
";
        let full = measure_abc_systems_for_voice(duet, 960, 105, None).expect("measure full");
        assert_eq!(full.voices.len(), 2);
        assert_eq!(full.voices[0].id, "1");
        assert_eq!(full.voices[0].label, "Trombone 1");
        assert_eq!(full.voices[1].id, "2");
        assert_eq!(full.voices[1].label, "Trombone 2");
        assert_eq!(full.active_voice, None);

        let part1 = measure_abc_systems_for_voice(duet, 960, 105, Some("1")).expect("measure part 1");
        assert_eq!(part1.active_voice.as_deref(), Some("1"));
        assert!(part1.system_count >= 1);
        assert!(
            part1.systems[0].height < full.systems[0].height,
            "single trombone part ({}px) should be shorter vertically than 2-staff score ({}px)",
            part1.systems[0].height,
            full.systems[0].height
        );

        let png2 = render_abc_system_png_for_voice(duet, 0, 960, 105, Some("2")).expect("render part 2");
        let rows = staff_rows(&png2, 28);
        assert!((5..10).contains(&rows.len()), "one staff under a title: {rows:?}");

        // Missing requested voice must NOT silently substitute another part or full score.
        let missing = measure_abc_systems_for_voice(duet, 960, 105, Some("Tuba")).expect("missing voice manifest");
        assert_eq!(missing.active_voice, None);
        assert_eq!(missing.missing_voice.as_deref(), Some("Tuba"));
        assert_eq!(missing.system_count, 0);
        assert!(missing.systems.is_empty());
        assert_eq!(missing.voices.len(), 2);
    }
}
