//! FFI-free render + capture seam (`docs/audio-io.md`, `docs/time.md`).
//!
//! Pure data types crossing the client↔kernel media boundary: `RenderCue`
//! (kernel→sink), `CaptureBatch` (ear→kernel), and `timebase` (`LocalBeat`).
//! No hardware/audio FFI, no `tokio`, no kernel-ward crates.

use kaijutsu_cas::ContentHash;
use std::time::Duration;

pub mod capture;
pub use capture::{
    keep_at_ingest, CaptureBatch, CaptureError, CaptureEvent, CaptureLimits, CaptureRing,
    CaptureWindow, HistoryError, Tracker,
    MIDI_CAPTURE_MIME, MIDI_CAPTURE_VERSION, MIDI_HISTORY_MIME,
};

pub mod clock;
pub use clock::{ClockSample, ClockSnapshot, KernelClock, DIALED_IN_UNCERTAINTY, DRIFT_PPM};

pub mod clip;
pub use clip::{Clip, ClipError, CLIP_MIME, CLIP_VERSION};

pub mod clockin;
pub use clockin::{ClockEstimate, ClockEstimator, ClockEvent, PULSES_PER_BEAT};

pub mod cue_sched;
pub use cue_sched::{
    CUE_GRACE, MAX_CLIP_UPLOAD_BYTES, WavClipInfo, backdated_lead, compute_compensated_delay_ms,
    effective_deadline, is_audio_magic, should_fire_at, sniff_audio_mime, validate_wav_clip,
};

pub mod midi_control;
pub mod performance;
pub mod rehearsal;
pub use midi_control::{
    MidiControl, MidiControlError, MidiControlEvent, MIDI_CONTROL_MIME, MIDI_CONTROL_VERSION,
};

pub mod pcm;
pub use pcm::{
    PcmAnchor, PcmError, PcmFormat, PcmRing, PcmSampleFormat, PcmSamples, PcmTimeMap,
    PcmWindow, ParsedPcmWav, encode_pcm_wav, max_frames_for_artifact, max_keep_seconds,
    parse_pcm_wav, wav_header_bytes, wav_total_bytes, MAX_PCM_MANIFEST_BYTES,
    PCM_MANIFEST_CHUNK, PCM_MANIFEST_VERSION, PCM_MAX_CHANNELS, PCM_MAX_RATE,
    PCM_MIN_RATE, PCM_WAV_MIME,
};

pub mod timebase;
pub use timebase::{
    beat_onsets_in, stamp_age, BeatRef, LocalBeat, RefDisposition, Slew, StampAge,
    REF_FOLD_MAX, REF_STALE_MAX, STAMP_FUTURE_TOLERANCE,
};

/// Committed ABC score rendered to MIDI at the sink.
pub const ABC_MIME: &str = "text/vnd.abc";

/// Transport flush directive (`stop`/`pause`): sinks drop scheduled events and silence sounding notes (`lead == 0`).
pub const RENDER_FLUSH_MIME: &str = "application/vnd.kaijutsu.render-flush";

/// Cache-warm prefetch directive (`CuePayload::Cas(media_hash)`, `lead == 0`).
/// Sinks prefetch the CAS object without playing or scheduling anything.
pub const PREPARE_MIME: &str = "application/vnd.kaijutsu.prepare";

/// Mime-keyed render directive crossing the wire to an off-box sink.
///
/// Hand-written `Debug` prints the inline byte count rather than dumping payload buffers.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RenderCue {
    /// MIME dispatch key (e.g. `audio/wav`, `audio/midi`, `text/vnd.abc`, `application/vnd.kaijutsu.clip+json`).
    pub mime: String,
    pub payload: CuePayload,
    /// Relative schedule lead: sink fires at `receipt + lead` (`Duration::ZERO` = play now).
    pub lead: Duration,
    /// Sender wallclock (ns since UNIX_EPOCH) at emission (`0` = unstamped).
    /// Sinks back-date `lead` by the cue's age on receipt.
    #[serde(default)]
    pub epoch_ns: u64,
    /// Committed beat coordinate (`1 tick == 1 beat`), or `None` for immediate directives.
    #[serde(default)]
    pub onset_beat: Option<f64>,
}

/// Inline symbolic/tiny-sample bytes, or a CAS hash resolved by the sink.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CuePayload {
    Inline(Vec<u8>),
    Cas(ContentHash),
}

impl std::fmt::Debug for RenderCue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderCue")
            .field("mime", &self.mime)
            .field("lead", &self.lead)
            .field("epoch_ns", &self.epoch_ns)
            .field("onset_beat", &self.onset_beat)
            .field("payload", &self.payload)
            .finish()
    }
}

impl std::fmt::Debug for CuePayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The count, never the bytes — see the RenderCue type doc.
            CuePayload::Inline(bytes) => {
                write!(f, "Inline([{} bytes])", bytes.len())
            }
            CuePayload::Cas(hash) => f.debug_tuple("Cas").field(hash).finish(),
        }
    }
}

impl RenderCue {
    /// A play-now cue carrying inline bytes (`lead == ZERO`). The slice-5a
    /// shape of the old `kj play` directive.
    pub fn now_inline(mime: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            mime: mime.into(),
            payload: CuePayload::Inline(bytes),
            lead: Duration::ZERO,
            epoch_ns: 0,
            onset_beat: None,
        }
    }
}

/// Aligns with Symphonia's codec set; the wire MIME derives from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AudioFormatHint {
    Wav,
    Flac,
    Mp3,
    Ogg,
    Aac,
}

impl AudioFormatHint {
    /// The canonical MIME for this format — what rides the wire.
    pub fn mime(self) -> &'static str {
        match self {
            AudioFormatHint::Wav => "audio/wav",
            AudioFormatHint::Flac => "audio/flac",
            AudioFormatHint::Mp3 => "audio/mpeg",
            AudioFormatHint::Ogg => "audio/ogg",
            AudioFormatHint::Aac => "audio/aac",
        }
    }

    /// Exact inverse of `mime()`; unknown MIME types return `None`.
    pub fn from_mime(s: &str) -> Option<Self> {
        match s {
            "audio/wav" => Some(AudioFormatHint::Wav),
            "audio/flac" => Some(AudioFormatHint::Flac),
            "audio/mpeg" => Some(AudioFormatHint::Mp3),
            "audio/ogg" => Some(AudioFormatHint::Ogg),
            "audio/aac" => Some(AudioFormatHint::Aac),
            _ => None,
        }
    }

    /// Case-insensitive match on a file extension (`"kick.wav"` -> `Wav`);
    /// unknown / missing extension returns `None`.
    pub fn from_path_extension(path: &str) -> Option<Self> {
        let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
        match ext.as_str() {
            "wav" => Some(AudioFormatHint::Wav),
            "flac" => Some(AudioFormatHint::Flac),
            "mp3" => Some(AudioFormatHint::Mp3),
            "ogg" => Some(AudioFormatHint::Ogg),
            "aac" | "m4a" => Some(AudioFormatHint::Aac),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_FORMATS: [AudioFormatHint; 5] = [
        AudioFormatHint::Wav,
        AudioFormatHint::Flac,
        AudioFormatHint::Mp3,
        AudioFormatHint::Ogg,
        AudioFormatHint::Aac,
    ];

    #[test]
    fn mime_returns_expected_string_for_each_variant() {
        assert_eq!(AudioFormatHint::Wav.mime(), "audio/wav");
        assert_eq!(AudioFormatHint::Flac.mime(), "audio/flac");
        assert_eq!(AudioFormatHint::Mp3.mime(), "audio/mpeg");
        assert_eq!(AudioFormatHint::Ogg.mime(), "audio/ogg");
        assert_eq!(AudioFormatHint::Aac.mime(), "audio/aac");
    }

    #[test]
    fn from_mime_round_trips_every_variant() {
        for format in ALL_FORMATS {
            assert_eq!(AudioFormatHint::from_mime(format.mime()), Some(format));
        }
        assert_eq!(AudioFormatHint::from_mime("application/json"), None);
    }

    #[test]
    fn mp3_mime_is_the_non_obvious_audio_mpeg() {
        assert_eq!(AudioFormatHint::Mp3.mime(), "audio/mpeg");
    }

    #[test]
    fn from_path_extension_matches_case_insensitively() {
        assert_eq!(
            AudioFormatHint::from_path_extension("kick.WAV"),
            Some(AudioFormatHint::Wav)
        );
        assert_eq!(
            AudioFormatHint::from_path_extension("loop.m4a"),
            Some(AudioFormatHint::Aac)
        );
        assert_eq!(AudioFormatHint::from_path_extension("notes.txt"), None);
        assert_eq!(AudioFormatHint::from_path_extension("noext"), None);
    }

    /// The prepare mime is distinct from every other wire mime (flush, ABC,
    /// clip) — a sink dispatching on `cue.mime` must never confuse a
    /// cache-warm directive with a fire directive.
    #[test]
    fn prepare_mime_is_its_own_distinct_directive() {
        assert_ne!(PREPARE_MIME, RENDER_FLUSH_MIME);
        assert_ne!(PREPARE_MIME, ABC_MIME);
        assert_ne!(PREPARE_MIME, CLIP_MIME);
        assert_eq!(PREPARE_MIME, "application/vnd.kaijutsu.prepare");
    }

    #[test]
    fn now_inline_builds_a_zero_lead_inline_cue() {
        let cue = RenderCue::now_inline("audio/wav", vec![1, 2, 3]);
        assert_eq!(cue.mime, "audio/wav");
        assert_eq!(cue.lead, Duration::ZERO, "play-now == zero lead");
        assert_eq!(cue.payload, CuePayload::Inline(vec![1, 2, 3]));
    }

    #[test]
    fn debug_elides_inline_payload_bytes() {
        // A directive's Debug must never dump the raw payload buffer (a stray
        // `debug!(?flow)` would otherwise log MB of int array). Derived Debug
        // would print `[1, 2, 3, 4, 5]`; the hand-written one prints the
        // count. This test fails on the derive.
        let cue = RenderCue {
            mime: "audio/wav".into(),
            payload: CuePayload::Inline(vec![1, 2, 3, 4, 5]),
            lead: Duration::from_millis(250),
            epoch_ns: 0,
            onset_beat: None,
        };
        let s = format!("{cue:?}");
        assert!(s.contains("[5 bytes]"), "debug shows the byte count: {s}");
        assert!(!s.contains("1, 2, 3"), "debug must NOT dump raw bytes: {s}");
        assert!(s.contains("audio/wav"), "debug still shows the mime: {s}");

        // Cas has no bytes to leak — but confirm it still Debugs its hash.
        let cas = RenderCue {
            mime: "audio/flac".into(),
            payload: CuePayload::Cas(ContentHash::from_data(b"x")),
            lead: Duration::ZERO,
            epoch_ns: 0,
            onset_beat: None,
        };
        let cs = format!("{cas:?}");
        assert!(cs.contains("Cas"), "cas debug names the variant: {cs}");
    }

    #[test]
    fn serde_round_trip_for_format_and_render_cue() {
        let format = AudioFormatHint::Wav;
        let json = serde_json::to_string(&format).expect("serialize format");
        let back: AudioFormatHint = serde_json::from_str(&json).expect("deserialize format");
        assert_eq!(back, format);

        // Inline payload + non-zero lead + a stamped epoch round-trips whole.
        let cue = RenderCue {
            mime: "audio/wav".into(),
            payload: CuePayload::Inline(vec![1, 2, 3]),
            lead: Duration::from_millis(500),
            epoch_ns: 123_456_789,
            onset_beat: Some(4.0),
        };
        let json = serde_json::to_string(&cue).expect("serialize RenderCue");
        let back: RenderCue = serde_json::from_str(&json).expect("deserialize RenderCue");
        assert_eq!(back, cue);

        // Cas payload round-trips too.
        let cas = RenderCue {
            mime: "application/vnd.kaijutsu.clip+json".into(),
            payload: CuePayload::Cas(ContentHash::from_data(b"clip")),
            lead: Duration::ZERO,
            epoch_ns: 0,
            onset_beat: None,
        };
        let json = serde_json::to_string(&cas).expect("serialize cas cue");
        let back: RenderCue = serde_json::from_str(&json).expect("deserialize cas cue");
        assert_eq!(back, cas);
    }

    /// Payloads without `epoch_ns` deserialize to `0` (unstamped) via `#[serde(default)]`.
    #[test]
    fn render_cue_without_epoch_ns_field_deserializes_to_zero() {
        let cue = RenderCue {
            mime: "audio/wav".into(),
            payload: CuePayload::Inline(vec![1, 2, 3]),
            lead: Duration::from_millis(500),
            epoch_ns: 999,
            onset_beat: None,
        };
        let mut value: serde_json::Value =
            serde_json::to_value(&cue).expect("serialize to Value");
        value.as_object_mut().expect("cue is a JSON object").remove("epoch_ns");
        let old_payload = serde_json::to_string(&value).expect("re-serialize the stripped value");

        let back: RenderCue = serde_json::from_str(&old_payload).expect("old payload still parses");
        assert_eq!(back.epoch_ns, 0, "missing field defaults to unstamped");
        assert_eq!(back.mime, cue.mime);
        assert_eq!(back.lead, cue.lead);
    }
}
