//! Shared render-cue deadline math, latency compensation, and audio clip sniffing.
//!
//! Used by `kaijutsu-audio-runtime`, `kaijutsu-android-core`, and XR/desktop
//! clients so staleness rejection, back-dating, and WAV validation stay in one place.

use std::time::{Duration, Instant};

use crate::timebase::{REF_STALE_MAX, StampAge, stamp_age};

/// Hard upper bound on a single mobile/client recorded audio clip upload
/// (4 MiB ≈ 125 s at 16 kHz mono 16-bit PCM).
pub const MAX_CLIP_UPLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Max lateness past a backdated deadline before a stamped CAS cue drops loud
/// (absorbs scheduler wakeup slop, not fetch latency).
pub const CUE_GRACE: Duration = Duration::from_millis(100);

/// Re-anchor `lead` against how old the cue actually is on receipt:
///
/// - `epoch_ns == 0` (unstamped), or a stamp from the future (clock skew):
///   `lead` at face value — `Some(lead)`.
/// - otherwise: `deficit = age.saturating_sub(lead)`; `deficit >
///   REF_STALE_MAX` rejects the whole cue (`None`) rather than firing
///   arbitrarily late; otherwise `lead' = lead.saturating_sub(age)` — the
///   lead absorbs whatever age it can and clamps at zero (play now) once
///   fully spent.
pub fn backdated_lead(lead: Duration, epoch_ns: u64, now_epoch_ns: u64) -> Option<Duration> {
    let StampAge::Age(age) = stamp_age(epoch_ns, now_epoch_ns) else {
        return Some(lead);
    };
    let deficit = age.saturating_sub(lead);
    if deficit > REF_STALE_MAX {
        return None;
    }
    Some(lead.saturating_sub(age))
}

/// Anchor [`backdated_lead`] into the caller's monotonic `Instant` domain.
/// `now` is passed in (never read internally) so callers stay testable.
pub fn effective_deadline(
    now: Instant,
    lead: Duration,
    epoch_ns: u64,
    now_epoch_ns: u64,
) -> Option<Instant> {
    backdated_lead(lead, epoch_ns, now_epoch_ns).map(|d| now + d)
}

/// Stamped (`epoch_ns != 0`) CAS cues drop past `deadline + CUE_GRACE`;
/// unstamped cues (`kj play`) always fire.
pub fn should_fire_at(deadline: Instant, stamped: bool, now: Instant) -> bool {
    if !stamped {
        return true;
    }
    now.saturating_duration_since(deadline) <= CUE_GRACE
}

/// Compute `delay_ms` for a scheduled cue, back-dating by a client's measured
/// hardware output latency (capped at 600 ms) so acoustic playback lands on the
/// kernel beat grid.
pub fn compute_compensated_delay_ms(
    deadline: Instant,
    now: Instant,
    output_latency_ms: u64,
) -> u64 {
    let raw = deadline.saturating_duration_since(now);
    let comp = raw.saturating_sub(Duration::from_millis(output_latency_ms.min(600)));
    comp.as_millis() as u64
}

/// Validated metadata extracted from a RIFF/WAVE clip before upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavClipInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub duration_ms: u64,
    pub byte_len: usize,
}

/// Validate a RIFF/WAVE PCM clip and compute its duration before staging it
/// to the kernel. Refuses empty, non-WAV, or oversized payloads loudly.
pub fn validate_wav_clip(bytes: &[u8]) -> Result<WavClipInfo, String> {
    if bytes.len() < 44 {
        return Err(format!("WAV clip too small ({} bytes)", bytes.len()));
    }
    if bytes.len() > MAX_CLIP_UPLOAD_BYTES {
        return Err(format!(
            "WAV clip exceeds maximum size ({} > {MAX_CLIP_UPLOAD_BYTES} bytes)",
            bytes.len()
        ));
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("payload is not a RIFF/WAVE audio file".into());
    }

    let mut pos = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut bits_per_sample = 0u16;
    let mut data_bytes = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(chunk_len).min(bytes.len());

        if chunk_id == b"fmt " && body_end - body_start >= 16 {
            let audio_fmt = u16::from_le_bytes(bytes[body_start..body_start + 2].try_into().unwrap());
            if audio_fmt != 1 && audio_fmt != 3 {
                return Err(format!("unsupported WAV format tag {audio_fmt} (expected PCM)"));
            }
            channels = u16::from_le_bytes(bytes[body_start + 2..body_start + 4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(bytes[body_start + 4..body_start + 8].try_into().unwrap());
            bits_per_sample =
                u16::from_le_bytes(bytes[body_start + 14..body_start + 16].try_into().unwrap());
        } else if chunk_id == b"data" {
            data_bytes = Some(body_end - body_start);
            break;
        }

        // RIFF chunks are padded to an even byte boundary.
        let padded = chunk_len + (chunk_len & 1);
        pos = match body_start.checked_add(padded) {
            Some(next) if next > pos => next,
            _ => break,
        };
    }

    if sample_rate == 0 || channels == 0 || bits_per_sample == 0 {
        return Err("WAV clip is missing a valid fmt chunk".into());
    }
    let data_len = data_bytes.ok_or_else(|| "WAV clip is missing a data chunk".to_string())?;
    if data_len == 0 {
        return Err("WAV clip has zero audio samples".into());
    }
    let bytes_per_sec =
        (sample_rate as u64) * (channels as u64) * ((bits_per_sample as u64) / 8).max(1);
    let duration_ms = ((data_len as u64) * 1000) / bytes_per_sec.max(1);

    Ok(WavClipInfo {
        sample_rate,
        channels,
        bits_per_sample,
        duration_ms,
        byte_len: bytes.len(),
    })
}

/// Detect audio MIME type from magic bytes so untyped `ContentType::Media`
/// blocks containing audio clips render as playable chips instead of failing
/// raster image decoding.
pub fn is_audio_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some("audio/wav")
    } else if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
        Some("audio/ogg")
    } else if bytes.len() >= 4 && &bytes[0..4] == b"fLaC" {
        Some("audio/flac")
    } else if bytes.len() >= 3 && &bytes[0..3] == b"ID3" {
        Some("audio/mpeg")
    } else if bytes.len() >= 4 && &bytes[0..4] == b"MThd" {
        Some("audio/midi")
    } else {
        None
    }
}

/// Detect WAV/OGG/FLAC/MP3/MIDI MIME from magic bytes for untyped CAS fetches,
/// defaulting to `audio/wav`.
pub fn sniff_audio_mime(bytes: &[u8]) -> &'static str {
    is_audio_magic(bytes).unwrap_or("audio/wav")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backdated_lead_and_grace_enforce_staleness() {
        let now_ns = 10_000_000_000u64;
        assert_eq!(
            backdated_lead(Duration::from_millis(250), 0, now_ns),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            backdated_lead(Duration::from_millis(250), now_ns - 100_000_000, now_ns),
            Some(Duration::from_millis(150))
        );
        let way_old = now_ns.saturating_sub((REF_STALE_MAX + Duration::from_secs(1)).as_nanos() as u64);
        assert_eq!(backdated_lead(Duration::from_millis(50), way_old, now_ns), None);

        let now = Instant::now();
        assert!(should_fire_at(now - Duration::from_millis(50), true, now));
        assert!(!should_fire_at(now - Duration::from_millis(250), true, now));
        assert!(should_fire_at(now - Duration::from_secs(5), false, now));
    }

    #[test]
    fn compensated_delay_backdates_without_underflow() {
        let now = Instant::now();
        assert_eq!(
            compute_compensated_delay_ms(now + Duration::from_millis(250), now, 40),
            210
        );
        assert_eq!(
            compute_compensated_delay_ms(now + Duration::from_millis(120), now, 190),
            0
        );
        // Latency cap at 600 ms prevents wildly early jumps from bogus timestamps.
        assert_eq!(
            compute_compensated_delay_ms(now + Duration::from_millis(800), now, 2_000),
            200
        );
    }

    #[test]
    fn magic_bytes_identify_audio_and_midi() {
        let mut wav = vec![0u8; 16];
        wav[0..4].copy_from_slice(b"RIFF");
        wav[8..12].copy_from_slice(b"WAVE");
        assert_eq!(is_audio_magic(&wav), Some("audio/wav"));
        assert_eq!(is_audio_magic(b"OggS...."), Some("audio/ogg"));
        assert_eq!(is_audio_magic(b"fLaC...."), Some("audio/flac"));
        assert_eq!(is_audio_magic(b"ID3..."), Some("audio/mpeg"));
        assert_eq!(is_audio_magic(b"MThd\0\0\0\x06"), Some("audio/midi"));
        assert_eq!(is_audio_magic(b"\x89PNG\r\n\x1a\n"), None);
    }
}
