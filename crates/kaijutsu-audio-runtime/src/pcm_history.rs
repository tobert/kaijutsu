//! Per-source PCM history with local monotonic coverage, generations and
//! byte budgets. Device callbacks never touch this store: an owner worker
//! copies blocks into a bounded queue and feeds it off the timing thread.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kaijutsu_audio::{
    max_keep_seconds, PcmError, PcmFormat, PcmRing, PcmSamples, PcmWindow,
    PCM_MIN_RATE, PCM_WAV_MIME,
};
use serde::Serialize;
use uuid::Uuid;

const STALE_HEAD: Duration = Duration::from_secs(1);
const MAX_CAPTURE_TIME_SKEW: Duration = Duration::from_millis(5);
const MAX_FUTURE_SKEW: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug)]
pub struct PcmHistoryLimits {
    pub retention: Duration,
    pub source_bytes: usize,
    pub node_bytes: usize,
    pub max_sources: usize,
    pub artifact_bytes: usize,
}

impl Default for PcmHistoryLimits {
    fn default() -> Self {
        Self {
            retention: Duration::from_secs(60),
            source_bytes: 16 * 1024 * 1024,
            node_bytes: 32 * 1024 * 1024,
            max_sources: 4,
            artifact_bytes: 16 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmHead {
    /// Local capture time of the frame boundary at `frame` (the next frame).
    pub at: Instant,
    pub frame: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct PcmSourceStatus {
    pub kind: &'static str,
    pub address: String,
    pub generation: Uuid,
    pub listening: bool,
    pub format: PcmFormat,
    pub retained_frames: u64,
    pub retained_bytes: usize,
    pub covered_seconds: f64,
    pub max_keep_seconds: u32,
    pub head_frame: u64,
    pub head_epoch_ns: Option<u64>,
    pub head_age_ms: Option<u64>,
    pub lost: u64,
    pub lost_frames: u64,
    pub gaps: u64,
    pub error: Option<String>,
}

/// Owned window plus stream-wide loss counters for the manifest.
#[derive(Debug)]
pub struct PcmSnapshot {
    pub window: PcmWindow,
    pub stream_gaps: u64,
    pub stream_lost_frames: u64,
}

struct PcmSource {
    address: String,
    format: PcmFormat,
    generation: Uuid,
    listening: bool,
    ring: PcmRing,
    head: Option<PcmHead>,
    capture_origin: Option<(u64, Instant)>,
    last_observed: Instant,
    lost: u64,
    error: Option<String>,
}

pub struct PcmHistoryStore {
    limits: PcmHistoryLimits,
    sources: BTreeMap<String, PcmSource>,
}

impl Default for PcmHistoryStore {
    fn default() -> Self {
        Self::new(PcmHistoryLimits::default()).expect("valid PCM history defaults")
    }
}

impl PcmHistoryStore {
    pub fn new(limits: PcmHistoryLimits) -> Result<Self, String> {
        if limits.retention.is_zero()
            || limits.source_bytes == 0
            || limits.node_bytes == 0
            || limits.max_sources == 0
            || limits.artifact_bytes == 0
        {
            return Err("PCM history limits must all be greater than zero".into());
        }
        if limits.retention.as_secs() == 0 {
            return Err("PCM history retention must be at least one second".into());
        }
        Ok(Self {
            limits,
            sources: BTreeMap::new(),
        })
    }

    pub fn limits(&self) -> PcmHistoryLimits {
        self.limits
    }

    /// Start a watch and return its new stream generation. Restarting an
    /// address replaces the old generation; retained history cannot be joined
    /// across generations.
    pub fn watch_started(
        &mut self,
        address: &str,
        format: PcmFormat,
        now: Instant,
    ) -> Result<Uuid, String> {
        validate_address(address)?;
        format.validate().map_err(|error| error.to_string())?;
        self.prune(now);
        if self.sources.get(address).is_some_and(|source| source.listening) {
            return Err(format!("PCM source '{address}' is already being watched"));
        }
        if !self.sources.contains_key(address) && self.sources.len() >= self.limits.max_sources {
            return Err(format!(
                "PCM history source limit {} reached; {address} is not retained",
                self.limits.max_sources
            ));
        }
        let ring = PcmRing::new(format, self.limits.source_bytes).map_err(|error| error.to_string())?;
        let generation = Uuid::new_v4();
        self.sources.insert(
            address.to_string(),
            PcmSource {
                address: address.to_string(),
                format,
                generation,
                listening: true,
                ring,
                head: None,
                capture_origin: None,
                last_observed: now,
                lost: 0,
                error: None,
            },
        );
        Ok(generation)
    }

    pub fn watch_stopped(&mut self, address: &str, now: Instant, error: Option<String>) {
        if let Some(source) = self.sources.get_mut(address) {
            source.listening = false;
            source.head = None;
            source.capture_origin = None;
            source.last_observed = now;
            source.error = error;
        }
    }

    /// Explicit loss (callback overflow, device error, stale observation).
    /// Coverage is invalidated and the input head is dropped until new frames
    /// arrive; no silence is invented for the gap. `lost_frames` is the known
    /// frame count at the queue boundary, visible even before a later block.
    pub fn mark_loss_with_frames(&mut self, address: &str, _now: Instant, lost_frames: u64) {
        if let Some(source) = self.sources.get_mut(address) {
            source.lost = source.lost.saturating_add(1);
            source.head = None;
            source.capture_origin = None;
            source.ring.mark_gap_with_frames(lost_frames);
        }
    }

    pub fn mark_loss(&mut self, address: &str, now: Instant) {
        self.mark_loss_with_frames(address, now, 0);
    }

    pub fn head(&self, address: &str) -> Option<PcmHead> {
        self.sources.get(address).and_then(|source| source.head)
    }

    pub fn format(&self, address: &str) -> Option<PcmFormat> {
        self.sources.get(address).map(|source| source.format)
    }

    pub fn generation(&self, address: &str) -> Option<Uuid> {
        self.sources.get(address).map(|source| source.generation)
    }

    pub fn ingest_block(
        &mut self,
        address: &str,
        start_frame: u64,
        epoch_ns: u64,
        observed_at: Instant,
        samples: PcmSamples,
    ) -> Result<(), String> {
        self.ingest_block_at(address, start_frame, epoch_ns, observed_at, samples, Instant::now())
    }

    /// `ingest_block` with the receipt clock reading supplied by the caller.
    pub(crate) fn ingest_block_at(
        &mut self,
        address: &str,
        start_frame: u64,
        epoch_ns: u64,
        observed_at: Instant,
        samples: PcmSamples,
        wall_now: Instant,
    ) -> Result<(), String> {
        // Validate the timestamp before global pruning: a future callback must
        // not evict unrelated sources' valid coverage.
        if observed_at > wall_now + MAX_FUTURE_SKEW {
            if let Some(source) = self.sources.get_mut(address) {
                source.lost = source.lost.saturating_add(1);
                source.head = None;
                source.capture_origin = None;
                source.ring.mark_gap();
            }
            return Err("PCM capture time is in the future; coverage invalidated".into());
        }
        self.prune(observed_at);
        let other_bytes: usize = self
            .sources
            .iter()
            .filter(|(key, _)| key.as_str() != address)
            .map(|(_, source)| source.ring.retained_bytes())
            .sum();
        let source = self
            .sources
            .get_mut(address)
            .ok_or_else(|| format!("PCM history has no observed source {address}"))?;
        if !source.listening {
            return Err("PCM history source is not listening".into());
        }
        if observed_at < source.last_observed {
            source.lost = source.lost.saturating_add(1);
            source.head = None;
            source.ring.mark_gap();
            return Err("PCM observation time moved backward; coverage invalidated".into());
        }
        let channels = usize::from(source.format.channels);
        if samples.sample_format() != source.format.sample_format
            || samples.is_empty()
            || !samples.len().is_multiple_of(channels)
        {
            source.lost = source.lost.saturating_add(1);
            source.head = None;
            source.capture_origin = None;
            source.ring.mark_gap();
            return Err("PCM block samples do not match the watched format; coverage invalidated".into());
        }
        let allowed = source
            .ring
            .max_bytes()
            .min(self.limits.source_bytes)
            .min(self.limits.node_bytes.saturating_sub(other_bytes));
        if samples.byte_len() + PcmRing::segment_overhead() > allowed {
            source.lost = source.lost.saturating_add(1);
            source.head = None;
            source.ring.mark_gap();
            return Err("PCM history byte limit exceeded; coverage invalidated".into());
        }
        let frames = (samples.len() / channels) as u64;
        let frame_gap = source
            .head
            .is_some_and(|head| start_frame > head.frame);
        let mut time_discontinuity = false;
        if let Some((origin_frame, origin_at)) = source.capture_origin
            && start_frame >= origin_frame
        {
            let delta_frames = start_frame - origin_frame;
            let delta_ns = (u128::from(delta_frames) * 1_000_000_000)
                / u128::from(source.format.sample_rate);
            let expected = origin_at
                .checked_add(Duration::from_nanos(delta_ns as u64))
                .unwrap_or(origin_at);
            if expected.saturating_duration_since(observed_at) > MAX_CAPTURE_TIME_SKEW {
                source.lost = source.lost.saturating_add(1);
                source.head = None;
                source.capture_origin = None;
                source.ring.mark_gap();
                return Err("PCM capture time moved backward relative to sample position; coverage invalidated".into());
            }
            if observed_at.saturating_duration_since(expected) > MAX_CAPTURE_TIME_SKEW {
                time_discontinuity = true;
            }
        }
        if time_discontinuity {
            source.lost = source.lost.saturating_add(1);
            source.capture_origin = None;
            source.ring.mark_gap();
        }
        let push = match &samples {
            PcmSamples::I16(data) => source.ring.push_i16_bounded(start_frame, epoch_ns, data, allowed),
            PcmSamples::F32(data) => source.ring.push_f32_bounded(start_frame, epoch_ns, data, allowed),
        };
        if let Err(error) = push {
            source.lost = source.lost.saturating_add(1);
            source.head = None;
            source.ring.mark_gap();
            if matches!(error, PcmError::FormatMismatch | PcmError::InvalidBuffer(_)) {
                source.error = Some(error.to_string());
            }
            return Err(format!("PCM block rejected: {error}; coverage invalidated"));
        }
        let duration_ns = (u128::from(frames) * 1_000_000_000)
            / u128::from(source.format.sample_rate);
        let end_at = observed_at
            .checked_add(Duration::from_nanos(duration_ns as u64))
            .unwrap_or(observed_at);
        source.last_observed = observed_at;
        source.head = Some(PcmHead {
            at: end_at,
            frame: start_frame + frames,
        });
        if source.capture_origin.is_none() || time_discontinuity || frame_gap {
            source.capture_origin = Some((start_frame, observed_at));
        }
        source.error = None;
        Ok(())
    }

    pub fn head_is_stale(&self, address: &str, now: Instant) -> bool {
        self.sources
            .get(address)
            .and_then(|source| source.head)
            .is_none_or(|head| now.saturating_duration_since(head.at) > STALE_HEAD)
    }

    /// Resolve a relative window ending at the sampled local head. Coverage,
    /// generation, format and artifact limits fail explicitly; no partial
    /// window is returned.
    pub fn keep(
        &mut self,
        address: &str,
        generation: Uuid,
        seconds: f64,
        now: Instant,
    ) -> Result<PcmSnapshot, String> {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err("PCM window seconds must be greater than zero".into());
        }
        if seconds > self.limits.retention.as_secs_f64() {
            return Err(format!(
                "PCM window seconds must be greater than zero and at most {}",
                self.limits.retention.as_secs_f64()
            ));
        }
        self.prune(now);
        let source = self
            .sources
            .get(address)
            .ok_or("unknown PCM history source")?;
        if source.generation != generation {
            return Err("PCM history generation changed; inspect inventory again".into());
        }
        if !source.listening {
            return Err("PCM history source stopped; relative live windows are unavailable".into());
        }
        let head = source
            .head
            .ok_or("PCM input has not reported a complete read head")?;
        let retention_secs = self
            .limits
            .retention
            .as_secs()
            .min(u64::from(u32::MAX)) as u32;
        let max_seconds = max_keep_seconds(
            source.format,
            retention_secs,
            self.limits.artifact_bytes as u64,
        )
        .map_err(|error| error.to_string())?;
        if seconds > f64::from(max_seconds) {
            return Err(format!(
                "PCM window of {seconds}s exceeds supported maximum {max_seconds}s for {} Hz, {} channel(s), {} at {} bytes; request a shorter window",
                source.format.sample_rate,
                source.format.channels,
                source.format.sample_format.as_str(),
                self.limits.artifact_bytes
            ));
        }
        let frames = (seconds * f64::from(source.format.sample_rate)).round() as u64;
        if frames == 0 {
            return Err("PCM window rounds to zero frames".into());
        }
        let max_frames = kaijutsu_audio::max_frames_for_artifact(
            source.format,
            self.limits.artifact_bytes as u64,
        )
        .map_err(|error| error.to_string())?;
        if frames > max_frames {
            return Err(format!(
                "PCM window needs {frames} frames; the {} byte artifact limit supports at most {max_frames} frames at {} Hz",
                self.limits.artifact_bytes, source.format.sample_rate
            ));
        }
        let end_frame = head.frame;
        let start_frame = end_frame
            .checked_sub(frames)
            .ok_or("PCM window starts before the captured stream")?;
        let window = source
            .ring
            .read_frames(start_frame, end_frame, self.limits.artifact_bytes)
            .map_err(|error| match error {
                PcmError::Expired { .. } => format!(
                    "PCM window has incomplete coverage: expired, not yet watched, or evicted ({error})"
                ),
                PcmError::GapInWindow { .. } => format!(
                    "PCM window has incomplete coverage: gap or input loss ({error})"
                ),
                other => other.to_string(),
            })?;
        Ok(PcmSnapshot {
            window,
            stream_gaps: source.ring.gaps(),
            stream_lost_frames: source.ring.lost_frames(),
        })
    }

    pub fn inventory(&mut self, now: Instant) -> Vec<PcmSourceStatus> {
        self.prune(now);
        self.sources
            .values()
            .map(|source| {
                let head = source.head;
                let head_frame = head.map_or(source.ring.head_frame(), |head| head.frame);
                let head_epoch_ns = head
                    .and_then(|head| source.ring.epoch_ns_at_frame(head.frame));
                let max_keep_seconds = max_keep_seconds(
                    source.format,
                    self.limits.retention.as_secs().min(u64::from(u32::MAX)) as u32,
                    self.limits.artifact_bytes as u64,
                )
                .unwrap_or(0);
                PcmSourceStatus {
                    kind: "pcm",
                    address: source.address.clone(),
                    generation: source.generation,
                    listening: source.listening,
                    format: source.format,
                    retained_frames: source.ring.retained_frames(),
                    retained_bytes: source.ring.retained_bytes(),
                    covered_seconds: source.ring.latest_contiguous_frames() as f64
                        / f64::from(source.format.sample_rate),
                    max_keep_seconds,
                    head_frame,
                    head_epoch_ns,
                    head_age_ms: head.map(|head| {
                        now.saturating_duration_since(head.at).as_millis().min(u128::from(u64::MAX)) as u64
                    }),
                    lost: source.lost,
                    lost_frames: source.ring.lost_frames(),
                    gaps: source.ring.gaps(),
                    error: source.error.clone(),
                }
            })
            .collect()
    }

    pub fn inventory_json(&mut self, now: Instant) -> serde_json::Value {
        let sources = self.inventory(now);
        let state = if sources.iter().any(|source| source.listening) {
            "watching"
        } else if sources.is_empty() {
            "disabled"
        } else {
            "stopped"
        };
        let error = sources.iter().find_map(|source| source.error.clone());
        serde_json::json!({
            "state": state,
            "mime": PCM_WAV_MIME,
            "export_scope": "explicit kj audio keep only; PCM publication is held closed pending verified peer authorization; no automatic uploads or disk recording",
            "supported_sample_formats": ["i16", "f32"],
            "supported_sample_rates_hz": [PCM_MIN_RATE, kaijutsu_audio::PCM_MAX_RATE],
            "supported_channels": [1, kaijutsu_audio::PCM_MAX_CHANNELS],
            "retention_seconds": self.limits.retention.as_secs_f64(),
            "source_bytes": self.limits.source_bytes,
            "node_bytes": self.limits.node_bytes,
            "max_sources": self.limits.max_sources,
            "artifact_max_bytes": self.limits.artifact_bytes,
            "sources": sources,
            "error": error,
        })
    }

    fn prune(&mut self, now: Instant) {
        let retention = self.limits.retention;
        let Some(cutoff_time) = now.checked_sub(retention) else {
            return;
        };
        for source in self.sources.values_mut() {
            let reference = source.head.map_or(source.last_observed, |head| head.at);
            if reference <= cutoff_time {
                source.ring.trim_before_frame(source.ring.head_frame());
                continue;
            }
            if let Some(head) = source.head {
                let kept = head.at.saturating_duration_since(cutoff_time);
                let keep_frames = (kept.as_nanos()
                    * u128::from(source.format.sample_rate)
                    / 1_000_000_000) as u64;
                let cutoff_frame = head.frame.saturating_sub(keep_frames);
                source.ring.trim_before_frame(cutoff_frame);
            }
        }
        self.sources.retain(|_, source| {
            source.listening || now.saturating_duration_since(source.last_observed) <= retention
        });
    }
}

fn validate_address(address: &str) -> Result<(), String> {
    if !address.starts_with("pcm:") || address.len() <= 4 || address.len() > 256 {
        return Err(format!(
            "PCM source address '{address}' must be 'pcm:' followed by a name of at most 251 bytes"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_audio::PcmSampleFormat;

    fn format(rate: u32) -> PcmFormat {
        PcmFormat {
            sample_rate: rate,
            channels: 1,
            sample_format: PcmSampleFormat::F32,
        }
    }

    #[test]
    fn generation_lifecycle_rejects_stale_and_stopped_sources() {
        let now = Instant::now();
        let mut store = PcmHistoryStore::default();
        let old = store
            .watch_started("pcm:music", format(48_000), now)
            .unwrap();
        store
            .ingest_block(
                "pcm:music",
                0,
                1_000,
                now + Duration::from_millis(10),
                PcmSamples::F32(vec![0.0; 48]),
            )
            .unwrap();
        assert!(store.head_is_stale("pcm:music", now + Duration::from_secs(2)));
        let head = store.head("pcm:music").unwrap();
        assert!(store.keep("pcm:music", old, 0.001, head.at).is_ok());
        store.watch_stopped("pcm:music", now + Duration::from_millis(200), None);
        assert!(store
            .keep("pcm:music", old, 0.001, now + Duration::from_millis(300))
            .unwrap_err()
            .contains("stopped"));
        let new = store
            .watch_started("pcm:music", format(48_000), now + Duration::from_millis(400))
            .unwrap();
        assert_ne!(new, old);
        assert!(store
            .keep("pcm:music", old, 0.001, now + Duration::from_millis(500))
            .unwrap_err()
            .contains("generation changed"));
        assert!(store
            .keep("pcm:music", new, 0.001, now + Duration::from_millis(500))
            .unwrap_err()
            .contains("read head"));
    }

    #[test]
    fn keep_resolves_last_eight_seconds_across_wrap_and_refuses_gap() {
        let rate = 8_000u32;
        let fmt = format(rate);
        let mut store = PcmHistoryStore::new(PcmHistoryLimits {
            source_bytes: 10 * rate as usize * 4 + 4096,
            ..PcmHistoryLimits::default()
        })
        .unwrap();
        let base = Instant::now() - Duration::from_secs(13);
        let generation = store.watch_started("pcm:music", fmt, base).unwrap();
        let total = 12u64;
        let mut frame = 0u64;
        let block = 400usize;
        while frame < total * u64::from(rate) {
            let frames = block.min((total * u64::from(rate) - frame) as usize);
            let mut samples = vec![0.0f32; frames];
            for second in 0..total {
                let impulse = second * u64::from(rate) + 100;
                if impulse >= frame && impulse < frame + frames as u64 {
                    samples[(impulse - frame) as usize] = (second + 1) as f32 / 16.0;
                }
            }
            let observed = base + Duration::from_nanos(
                (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64,
            );
            store
                .ingest_block(
                    "pcm:music",
                    frame,
                    1_000_000_000 + frame * 1_000_000_000 / u64::from(rate),
                    observed,
                    PcmSamples::F32(samples),
                )
                .unwrap();
            frame += frames as u64;
        }
        let head = store.head("pcm:music").unwrap();
        let snapshot = store.keep("pcm:music", generation, 8.0, head.at).unwrap();
        assert_eq!(snapshot.window.frames(), 8 * u64::from(rate));
        assert_eq!(snapshot.stream_gaps, 0);
        let status = store.inventory(head.at).remove(0);
        assert!(status.retained_frames >= 8 * u64::from(rate));
        assert!(status.covered_seconds >= 8.0);
        assert!(status.retained_bytes <= store.limits.source_bytes);

        // A lost block invalidates the head and a gap crossing rejects the window.
        store.mark_loss("pcm:music", head.at + Duration::from_millis(10));
        assert!(store.keep("pcm:music", generation, 8.0, head.at + Duration::from_millis(10)).is_err());
        let after_gap = head.frame + 100;
        let observed = head.at + Duration::from_millis(100);
        store
            .ingest_block(
                "pcm:music",
                after_gap,
                1_000_000_000 + after_gap * 1_000_000_000 / u64::from(rate),
                observed,
                PcmSamples::F32(vec![0.0; 400]),
            )
            .unwrap();
        let new_head = store.head("pcm:music").unwrap();
        let error = store
            .keep("pcm:music", generation, 8.0, new_head.at)
            .unwrap_err();
        assert!(error.contains("gap") || error.contains("incomplete coverage"), "{error}");
    }

    #[test]
    fn supported_durations_and_format_limits_are_explicit() {
        let now = Instant::now() - Duration::from_secs(1);
        let fmt = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: PcmSampleFormat::F32,
        };
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:music", fmt, now).unwrap();
        let observed = now + Duration::from_millis(10);
        store
            .ingest_block(
                "pcm:music",
                0,
                1,
                observed,
                PcmSamples::F32(vec![0.0; 2 * 480]),
            )
            .unwrap();
        let status = store.inventory(observed).remove(0);
        assert_eq!(status.max_keep_seconds, 43);
        let error = store
            .keep("pcm:music", generation, 44.0, observed)
            .unwrap_err();
        assert!(error.contains("maximum 43s"), "{error}");
        assert!(error.contains("48000 Hz") && error.contains("f32"), "{error}");
        assert!(store
            .keep("pcm:music", generation, 61.0, observed)
            .unwrap_err()
            .contains("at most 60"));
        assert!(PcmHistoryStore::new(PcmHistoryLimits {
            source_bytes: 3,
            ..PcmHistoryLimits::default()
        })
        .unwrap()
        .watch_started("pcm:music", fmt, now)
        .is_err());
    }

    #[test]
    fn node_budget_rejects_without_corrupting_other_sources() {
        let now = Instant::now() - Duration::from_secs(1);
        let mut store = PcmHistoryStore::new(PcmHistoryLimits {
            node_bytes: 4096,
            source_bytes: 4096,
            ..PcmHistoryLimits::default()
        })
        .unwrap();
        let a = store
            .watch_started("pcm:a", format(8_000), now)
            .unwrap();
        let b = store
            .watch_started("pcm:b", format(8_000), now)
            .unwrap();
        store
            .ingest_block(
                "pcm:a",
                0,
                1,
                now + Duration::from_millis(1),
                PcmSamples::F32(vec![0.25; 400]),
            )
            .unwrap();
        let before = store.inventory(now + Duration::from_millis(2));
        let error = store
            .ingest_block(
                "pcm:b",
                0,
                1,
                now + Duration::from_millis(2),
                PcmSamples::F32(vec![0.5; 800]),
            )
            .unwrap_err();
        assert!(error.contains("byte limit"), "{error}");
        let after = store.inventory(now + Duration::from_millis(2));
        let a_before = before.iter().find(|s| s.address == "pcm:a").unwrap();
        let a_after = after.iter().find(|s| s.address == "pcm:a").unwrap();
        assert_eq!(a_before.retained_bytes, a_after.retained_bytes);
        assert_eq!(a_after.lost, 0);
        let b_after = after.iter().find(|s| s.address == "pcm:b").unwrap();
        assert_eq!(b_after.lost, 1);
        assert_eq!(b_after.gaps, 1);
        assert!(store.head("pcm:b").is_none());
        assert!(store.keep("pcm:b", b, 0.01, now).unwrap_err().contains("read head"));
        let _ = a;
    }

    #[test]
    fn inventory_reports_formats_retention_and_loss_counters() {
        let now = Instant::now() - Duration::from_secs(1);
        let mut store = PcmHistoryStore::default();
        store
            .watch_started("pcm:music", format(48_000), now)
            .unwrap();
        store
            .ingest_block(
                "pcm:music",
                0,
                5_000_000_000,
                now + Duration::from_millis(10),
                PcmSamples::F32(vec![0.0; 480]),
            )
            .unwrap();
        let json = store.inventory_json(now + Duration::from_millis(20));
        assert_eq!(json["state"], "watching");
        assert_eq!(json["mime"], "audio/wav");
        assert_eq!(json["supported_sample_formats"][0], "i16");
        assert_eq!(json["sources"][0]["kind"], "pcm");
        assert_eq!(json["sources"][0]["format"]["sample_rate"], 48_000);
        assert_eq!(json["sources"][0]["covered_seconds"], 0.01);
        assert_eq!(json["sources"][0]["max_keep_seconds"], 60);
        assert_eq!(json["sources"][0]["head_epoch_ns"], 5_010_000_000u64);
    }
    #[test]
    fn adjacent_frames_with_a_capture_time_jump_are_refused_as_a_gap() {
        let rate = 8_000u32;
        let format = format(rate);
        let base = Instant::now() - Duration::from_secs(11);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:jump", format, base).unwrap();
        store
            .ingest_block(
                "pcm:jump",
                0,
                1_000_000_000,
                base,
                PcmSamples::F32(vec![0.0; 4000]),
            )
            .unwrap();
        store
            .ingest_block(
                "pcm:jump",
                4000,
                11_000_000_000,
                base + Duration::from_secs(10),
                PcmSamples::F32(vec![0.0; 4000]),
            )
            .unwrap();
        let head = store.head("pcm:jump").unwrap();
        assert_eq!(head.frame, 8000);
        let status = store.inventory(base + Duration::from_secs(10))[0].clone();
        assert!(status.gaps >= 1, "time jump must be recorded as a gap: {status:?}");
        let error = store
            .keep("pcm:jump", generation, 1.0, head.at)
            .unwrap_err();
        assert!(error.contains("gap") || error.contains("incomplete coverage"), "{error}");
    }

    #[test]
    fn cumulative_capture_skew_and_future_heads_are_rejected() {
        let rate = 8_000u32;
        let format = format(rate);
        let base = Instant::now() - Duration::from_secs(1);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:skew", format, base).unwrap();
        // 10 ms blocks delivered every 12 ms: local tolerance accepts the first
        // two small offsets but cumulative skew must eventually split coverage.
        for index in 0..20u64 {
            let observed = base + Duration::from_millis(index * 12);
            store
                .ingest_block(
                    "pcm:skew",
                    index * 80,
                    1_000_000_000 + index * 10_000_000,
                    observed,
                    PcmSamples::F32(vec![0.0; 80]),
                )
                .unwrap();
        }
        let head = store.head("pcm:skew").unwrap();
        let status = store.inventory(head.at).remove(0);
        assert!(status.gaps >= 4, "cumulative skew must keep splitting coverage: {status:?}");
        assert!(store.keep("pcm:skew", generation, 0.1, head.at).is_err());

        let future = Instant::now() + Duration::from_secs(120);
        let error = store
            .ingest_block(
                "pcm:skew",
                20 * 80,
                9_000_000_000,
                future,
                PcmSamples::F32(vec![0.0; 80]),
            )
            .unwrap_err();
        assert!(error.contains("future"), "{error}");
        assert!(store.head("pcm:skew").is_none());
    }

    #[test]
    fn future_timestamp_rejection_does_not_prune_unrelated_sources() {
        let rate = 8_000u32;
        let format = format(rate);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:a", format, base).unwrap();
        store.watch_started("pcm:b", format, base).unwrap();
        for address in ["pcm:a", "pcm:b"] {
            store
                .ingest_block(
                    address,
                    0,
                    1_000_000_000,
                    base,
                    PcmSamples::F32(vec![0.1; 800]),
                )
                .unwrap();
        }
        let before_b = store.inventory(base + Duration::from_millis(100))
            .into_iter()
            .find(|source| source.address == "pcm:b")
            .unwrap();
        assert_eq!(before_b.retained_frames, 800);
        assert!(before_b.head_epoch_ns.is_some());
        let future = Instant::now() + Duration::from_secs(120);
        let error = store
            .ingest_block(
                "pcm:a",
                800,
                9_000_000_000,
                future,
                PcmSamples::F32(vec![0.2; 800]),
            )
            .unwrap_err();
        assert!(error.contains("future"), "{error}");
        let after_b = store.inventory(base + Duration::from_millis(100))
            .into_iter()
            .find(|source| source.address == "pcm:b")
            .unwrap();
        assert_eq!(after_b.retained_frames, 800, "unrelated source must keep its retained ring");
        assert_eq!(after_b.lost, 0);
        assert_eq!(after_b.gaps, 0);
        assert!(after_b.head_epoch_ns.is_some());
        let a = store.inventory(base + Duration::from_millis(100))
            .into_iter()
            .find(|source| source.address == "pcm:a")
            .unwrap();
        assert!(a.lost >= 1);
        assert!(a.gaps >= 1);
    }

}
