//! Audio input on the Responses API: which models hear, which formats they
//! take, and how much audio one request holds.
//!
//! The provider decodes every clip in a request to 24 kHz mono 16-bit
//! samples and refuses more than 64 MiB of them. Each request carries the
//! whole history, so a context past that limit would fail on every turn;
//! [`Heard::plan`] leaves out the oldest clips instead.

use std::collections::HashMap;

use base64::Engine;

use crate::llm::{ContentBlock, Message, MessageContent};

/// Decoded audio in one request: 64 MiB at 48,000 bytes a second.
const REQUEST_SECONDS: f64 = (64 * 1024 * 1024) as f64 / 48_000.0;
/// The longest single recording.
const CLIP_SECONDS: f64 = 20.0 * 60.0;
/// The largest inline data URL, less room for its prefix.
const CLIP_BASE64_BYTES: usize = 50 * 1024 * 1024 - 64;
/// Bytes a second assumed of a compressed clip, whose length is not read.
/// Low for music, so the estimate errs toward long.
const COMPRESSED_BYTES_PER_SECOND: f64 = 4_000.0;

/// Whether `model` takes `input_audio`.
pub(crate) fn hears(model: &str) -> bool {
    model == "gpt-6.3-astra"
}

/// The name the API takes for `media_type`, or `None` for audio it cannot
/// read, such as FLAC and MIDI.
pub(crate) fn wire_type(media_type: &str) -> Option<&'static str> {
    Some(match media_type.to_ascii_lowercase().as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => "audio/wav",
        "audio/mpeg" | "audio/mp3" => "audio/mpeg",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "audio/mp4",
        "audio/webm" => "audio/webm",
        "audio/ogg" => "audio/ogg",
        _ => return None,
    })
}

/// Why `model` cannot be sent `media_type`, or `None` when it can.
pub(crate) fn refusal(model: &str, media_type: &str) -> Option<&'static str> {
    if !hears(model) {
        Some("this model reads images only")
    } else if wire_type(media_type).is_none() {
        Some("this model reads images, and audio as WAV, MP3, M4A, WebM or OGG")
    } else {
        None
    }
}

/// The clips of a request that stay out of it, by message and block.
#[derive(Debug, Default)]
pub(crate) struct Heard {
    omitted: HashMap<(usize, usize), &'static str>,
}

impl Heard {
    /// Choose which clips of `messages` go to `model`: the newest first, up
    /// to what one request holds. The newest always goes if it can be sent
    /// on its own.
    pub(crate) fn plan(model: &str, messages: &[Message]) -> Self {
        let mut plan = Self::default();
        let mut left = REQUEST_SECONDS;
        let mut newest = true;
        for (m, message) in messages.iter().enumerate().rev() {
            let MessageContent::Blocks(blocks) = &message.content else { continue };
            for (b, block) in blocks.iter().enumerate().rev() {
                let ContentBlock::Media { media_type, data_base64: Some(data), .. } = block else { continue };
                if !media_type.starts_with("audio/") || data.is_empty() {
                    continue;
                }
                if let Some(why) = refusal(model, media_type) {
                    plan.omitted.insert((m, b), why);
                    continue;
                }
                let measured = wav_seconds(data);
                if data.len() > CLIP_BASE64_BYTES {
                    plan.omitted.insert((m, b), "this clip is over the 50 MiB limit");
                } else if measured.is_some_and(|s| s > CLIP_SECONDS) {
                    plan.omitted.insert((m, b), "this clip is over the 20 minute limit");
                } else {
                    let seconds = measured
                        .unwrap_or(data.len() as f64 * 0.75 / COMPRESSED_BYTES_PER_SECOND)
                        .min(CLIP_SECONDS);
                    if newest || seconds <= left {
                        left -= seconds;
                    } else {
                        plan.omitted.insert((m, b), "newer clips fill the audio one request can hold; attach it again to hear it");
                    }
                    newest = false;
                }
            }
        }
        plan
    }

    /// Why the clip at `message`, `block` stays out, if it does.
    pub(crate) fn omitted(&self, message: usize, block: usize) -> Option<&'static str> {
        self.omitted.get(&(message, block)).copied()
    }
}

/// The length of a WAV clip, read from the start of its base64. `None` when
/// the bytes are not a WAV whose sample data starts near the front. A data
/// length of zero or past the end, as a streamed WAV has, counts to the end.
fn wav_seconds(data: &str) -> Option<f64> {
    let front = data.len().min(16 * 1024) / 4 * 4;
    let head = base64::engine::general_purpose::STANDARD.decode(data.get(..front)?).ok()?;
    if head.get(..4)? != b"RIFF" || head.get(8..12)? != b"WAVE" {
        return None;
    }
    let total = data.len() / 4 * 3;
    let word = |at: usize| Some(u32::from_le_bytes(head.get(at..at + 4)?.try_into().ok()?));
    let mut at = 12;
    let mut byte_rate = None;
    loop {
        let size = word(at + 4)? as usize;
        match head.get(at..at + 4)? {
            b"fmt " => byte_rate = Some(word(at + 16)?).filter(|rate| *rate > 0),
            b"data" => {
                let rest = total.saturating_sub(at + 8);
                let bytes = if size == 0 { rest } else { size.min(rest) };
                return Some(bytes as f64 / f64::from(byte_rate?));
            }
            _ => {}
        }
        at = at.checked_add(8)?.checked_add(size)?.checked_add(size % 2)?;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::llm::Role;

    /// A silent mono 16-bit WAV at `rate`, base64, with a declared data
    /// length of `declared` when given.
    pub(crate) fn wav(rate: u32, seconds: u32, declared: Option<u32>) -> String {
        let bytes = rate * 2 * seconds;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&declared.unwrap_or(bytes).to_le_bytes());
        out.resize(out.len() + bytes as usize, 0);
        base64::engine::general_purpose::STANDARD.encode(out)
    }

    /// `count` half-second 440 Hz tones with half a second of silence after
    /// each, as a mono 16-bit 16 kHz WAV, base64.
    pub(crate) fn tones(count: u32) -> String {
        let mut out = base64::engine::general_purpose::STANDARD.decode(wav(16_000, count, None)).unwrap();
        for i in (0..count as usize * 16_000).filter(|i| i % 16_000 < 8_000) {
            let sample = ((i as f64 / 16_000.0 * 440.0 * std::f64::consts::TAU).sin() * 12_000.0) as i16;
            out[44 + i * 2..46 + i * 2].copy_from_slice(&sample.to_le_bytes());
        }
        base64::engine::general_purpose::STANDARD.encode(out)
    }

    pub(crate) fn clip(hash: &str, media_type: &str, data: &str) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::Media {
                hash: hash.into(),
                media_type: media_type.into(),
                data_base64: Some(data.into()),
            }]),
            turn_scoped: false,
        }
    }

    #[test]
    fn a_wav_is_measured_and_a_streamed_length_counts_to_the_end() {
        for declared in [None, Some(0), Some(u32::MAX)] {
            let seconds = wav_seconds(&wav(8_000, 3, declared)).unwrap();
            assert!((seconds - 3.0).abs() < 0.01, "{seconds}");
        }
        assert_eq!(wav_seconds("AAAA"), None);
    }

    /// Falsified by dropping the newest clip, or by keeping more than one
    /// request holds.
    #[test]
    fn the_newest_clips_stay_and_older_ones_past_the_limit_go() {
        let ten = wav(1_000, 600, None);
        let history = [clip("a", "audio/wav", &ten), clip("b", "audio/wav", &ten), Message::user("and?"), clip("c", "audio/wav", &ten)];
        let plan = Heard::plan("gpt-6.3-astra", &history);
        assert!(plan.omitted(0, 0).unwrap().contains("newer clips"), "{plan:?}");
        assert_eq!((plan.omitted(1, 0), plan.omitted(3, 0)), (None, None));
    }

    #[test]
    fn a_clip_the_api_would_refuse_goes_and_leaves_room_for_the_rest() {
        let long = wav(1_000, 1_201, None);
        let short = wav(1_000, 60, None);
        let history = [clip("a", "audio/wav", &short), clip("b", "audio/flac", "AAAA"), clip("c", "audio/wav", &long)];
        let plan = Heard::plan("gpt-6.3-astra", &history);
        assert!(plan.omitted(2, 0).unwrap().contains("20 minute"), "{plan:?}");
        assert!(plan.omitted(1, 0).unwrap().contains("WAV, MP3"), "{plan:?}");
        assert_eq!(plan.omitted(0, 0), None);
        for deaf in ["gpt-6.2-astra", "gpt-6.2-sol", "gpt-6-luna"] {
            assert!(Heard::plan(deaf, &history[..1]).omitted(0, 0).unwrap().contains("images only"), "{deaf}");
        }
    }
}
