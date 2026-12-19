//! Bounded frame-oriented PCM history, kernel time mapping, and WAV export.
//!
//! Positions are absolute frames within one stream generation. Segments keep
//! contiguous frames; a lost block or known discontinuity starts a new segment
//! so complete windows never silently bridge a gap. The portable crate owns no
//! device I/O: the daemon copies callback data into a bounded queue and feeds
//! this history from an ordinary worker.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// MIME of the PCM keep artifact. The artifact is a WAV at the source rate and
/// channel count, with a trailing `KJPC` chunk carrying the JSON manifest.
pub const PCM_WAV_MIME: &str = "audio/wav";
/// Trailing RIFF chunk ID carrying the JSON keep manifest.
pub const PCM_MANIFEST_CHUNK: [u8; 4] = *b"KJPC";
/// Manifest record version written and accepted by this build.
pub const PCM_MANIFEST_VERSION: u32 = 2;
/// Manifest chunk budget reserved when reporting supported durations.
pub const MAX_PCM_MANIFEST_BYTES: usize = 4096;
pub const PCM_MIN_RATE: u32 = 8_000;
pub const PCM_MAX_RATE: u32 = 192_000;
pub const PCM_MAX_CHANNELS: u16 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PcmSampleFormat {
    I16,
    F32,
}

impl PcmSampleFormat {
    pub fn bytes_per_sample(self) -> usize {
        match self {
            PcmSampleFormat::I16 => 2,
            PcmSampleFormat::F32 => 4,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PcmSampleFormat::I16 => "i16",
            PcmSampleFormat::F32 => "f32",
        }
    }
}

/// Source format. Export preserves the sample rate, channels and sample
/// encoding; no resampling or bit-depth conversion is implicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: PcmSampleFormat,
}

impl PcmFormat {
    pub fn validate(&self) -> Result<(), PcmError> {
        if !(PCM_MIN_RATE..=PCM_MAX_RATE).contains(&self.sample_rate) {
            return Err(PcmError::InvalidFormat(format!(
                "sample rate {} Hz is outside {}..={} Hz",
                self.sample_rate, PCM_MIN_RATE, PCM_MAX_RATE
            )));
        }
        if self.channels == 0 || self.channels > PCM_MAX_CHANNELS {
            return Err(PcmError::InvalidFormat(format!(
                "channel count {} is outside 1..={}",
                self.channels, PCM_MAX_CHANNELS
            )));
        }
        Ok(())
    }

    pub fn frame_bytes(&self) -> usize {
        usize::from(self.channels) * self.sample_format.bytes_per_sample()
    }

    pub fn bytes_per_second(&self) -> u64 {
        u64::from(self.sample_rate) * self.frame_bytes() as u64
    }
}

/// Kernel-domain time anchor for one sample frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PcmAnchor {
    pub frame: u64,
    pub epoch_ns: u64,
}

/// Largest device drift a time map accepts: 1000 ppm, far outside any
/// crystal, so a larger value is a wrong nominal rate rather than drift.
pub const PCM_MAX_DRIFT_PPB: i64 = 1_000_000;

/// Maps sample frames to kernel wallclock nanoseconds at the measured rate,
/// `sample_rate × (1 + drift_ppb·1e-9)`. The integer formula is
/// floor-rounded; a round trip may differ by one nanosecond.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PcmTimeMapFields")]
pub struct PcmTimeMap {
    pub sample_rate: u32,
    pub anchor: PcmAnchor,
    /// Measured device rate error against the capturing host's clock, in
    /// parts per billion; positive means the device runs fast. Manifest
    /// version 1 maps carry none and read as nominal.
    #[serde(default)]
    pub drift_ppb: i64,
}

/// Unchecked wire form; deserializing validates through [`PcmTimeMap::new`].
#[derive(Deserialize)]
struct PcmTimeMapFields {
    sample_rate: u32,
    anchor: PcmAnchor,
    #[serde(default)]
    drift_ppb: i64,
}

impl TryFrom<PcmTimeMapFields> for PcmTimeMap {
    type Error = PcmError;

    fn try_from(fields: PcmTimeMapFields) -> Result<Self, PcmError> {
        PcmTimeMap::new(fields.sample_rate, fields.anchor.frame, fields.anchor.epoch_ns)?
            .with_drift_ppb(fields.drift_ppb)
    }
}

impl PcmTimeMap {
    pub fn new(sample_rate: u32, frame: u64, epoch_ns: u64) -> Result<Self, PcmError> {
        if !(PCM_MIN_RATE..=PCM_MAX_RATE).contains(&sample_rate) {
            return Err(PcmError::InvalidFormat(format!(
                "sample rate {sample_rate} Hz is outside {PCM_MIN_RATE}..={PCM_MAX_RATE} Hz"
            )));
        }
        Ok(Self {
            sample_rate,
            anchor: PcmAnchor { frame, epoch_ns },
            drift_ppb: 0,
        })
    }

    pub fn with_drift_ppb(mut self, drift_ppb: i64) -> Result<Self, PcmError> {
        if drift_ppb.abs() > PCM_MAX_DRIFT_PPB {
            return Err(PcmError::InvalidFormat(format!(
                "PCM drift {drift_ppb} ppb is outside ±{PCM_MAX_DRIFT_PPB} ppb"
            )));
        }
        self.drift_ppb = drift_ppb;
        Ok(self)
    }

    /// Measured frames per second times 1e9.
    fn rate_nano_hz(&self) -> u128 {
        u128::from(self.sample_rate) * (1_000_000_000i64 + self.drift_ppb) as u128
    }

    pub fn epoch_ns_at_frame(&self, frame: u64) -> u64 {
        let scale = 1_000_000_000_000_000_000u128;
        if frame >= self.anchor.frame {
            let delta = u128::from(frame - self.anchor.frame);
            let ns = delta * scale / self.rate_nano_hz();
            self.anchor
                .epoch_ns
                .saturating_add(u64::try_from(ns).unwrap_or(u64::MAX))
        } else {
            let delta = u128::from(self.anchor.frame - frame);
            let ns = delta * scale / self.rate_nano_hz();
            self.anchor
                .epoch_ns
                .saturating_sub(u64::try_from(ns).unwrap_or(u64::MAX))
        }
    }

    /// Frame containing `epoch_ns` when it is at or after this anchor. Returns
    /// `None` for times before the anchor instead of guessing an earlier frame.
    pub fn frame_at_epoch_ns(&self, epoch_ns: u64) -> Option<u64> {
        if epoch_ns < self.anchor.epoch_ns {
            return None;
        }
        let delta_ns = u128::from(epoch_ns - self.anchor.epoch_ns);
        let frames = delta_ns * self.rate_nano_hz() / 1_000_000_000_000_000_000;
        Some(self.anchor.frame.saturating_add(frames as u64))
    }

    pub fn rebase(&self, frame: u64) -> Self {
        Self {
            sample_rate: self.sample_rate,
            anchor: PcmAnchor {
                frame,
                epoch_ns: self.epoch_ns_at_frame(frame),
            },
            drift_ppb: self.drift_ppb,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PcmError {
    #[error("invalid PCM format: {0}")]
    InvalidFormat(String),
    #[error("invalid PCM buffer: {0}")]
    InvalidBuffer(String),
    #[error("PCM frame start {requested} precedes expected {expected}; coverage invalidated")]
    NonMonotonic { requested: u64, expected: u64 },
    #[error("PCM block needs {bytes} bytes; limit is {limit}")]
    BlockTooLarge { bytes: usize, limit: usize },
    #[error("PCM window is inverted: start {start} > end {end}")]
    InvertedWindow { start: u64, end: u64 },
    #[error("PCM window [{start}, {end}) expired; oldest retained frame is {retained_start}")]
    Expired { start: u64, end: u64, retained_start: u64 },
    #[error("PCM window [{start}, {end}) crosses a gap or discontinuity")]
    GapInWindow { start: u64, end: u64 },
    #[error("PCM window [{start}, {end}) is beyond the captured head {head}")]
    BeyondHead { start: u64, end: u64, head: u64 },
    #[error("PCM snapshot requires {bytes} bytes; limit is {limit}")]
    SnapshotTooLarge { bytes: usize, limit: usize },
    #[error("PCM manifest is {bytes} bytes; limit is {limit}")]
    ManifestTooLarge { bytes: usize, limit: usize },
    #[error("PCM WAV artifact would be {bytes} bytes; limit is {limit}")]
    ArtifactTooLarge { bytes: u64, limit: u64 },
    #[error("PCM samples do not match format or frame count")]
    FormatMismatch,
    #[error("invalid PCM WAV: {0}")]
    InvalidWav(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum PcmSamples {
    I16(Vec<i16>),
    F32(Vec<f32>),
}

impl PcmSamples {
    pub fn len(&self) -> usize {
        match self {
            PcmSamples::I16(samples) => samples.len(),
            PcmSamples::F32(samples) => samples.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn sample_format(&self) -> PcmSampleFormat {
        match self {
            PcmSamples::I16(_) => PcmSampleFormat::I16,
            PcmSamples::F32(_) => PcmSampleFormat::F32,
        }
    }

    pub fn byte_len(&self) -> usize {
        self.len() * self.sample_format().bytes_per_sample()
    }
}

/// Owned half-open window of contiguous frames. `end_epoch_ns` is the epoch
/// of the frame boundary after the last sample.
#[derive(Clone, Debug, PartialEq)]
pub struct PcmWindow {
    pub format: PcmFormat,
    pub start_frame: u64,
    pub end_frame: u64,
    pub time_map: PcmTimeMap,
    pub samples: PcmSamples,
}

impl PcmWindow {
    pub fn frames(&self) -> u64 {
        self.end_frame - self.start_frame
    }

    pub fn start_epoch_ns(&self) -> u64 {
        self.time_map.epoch_ns_at_frame(self.start_frame)
    }

    pub fn end_epoch_ns(&self) -> u64 {
        self.time_map.epoch_ns_at_frame(self.end_frame)
    }
}

const CHUNK_FRAMES: u64 = 1024;

struct Chunk<T> {
    data: Vec<T>,
    offset: usize,
}

impl<T> Chunk<T> {
    fn new(piece: &[T]) -> Self
    where
        T: Copy,
    {
        let mut data = Vec::with_capacity(piece.len());
        data.extend_from_slice(piece);
        Self { data, offset: 0 }
    }

    fn len(&self) -> usize {
        self.data.len() - self.offset
    }

}

struct Chunked<T> {
    chunks: VecDeque<Chunk<T>>,
    len: usize,
}

impl<T: Copy> Chunked<T> {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
        }
    }

    fn from_slice(samples: &[T], channels: usize) -> Self {
        let mut chunked = Self::new();
        chunked.append(samples, channels);
        chunked
    }

    fn append(&mut self, samples: &[T], channels: usize) {
        let chunk_samples = CHUNK_FRAMES as usize * channels;
        let mut rest = samples;
        while !rest.is_empty() {
            let take = rest.len().min(chunk_samples);
            self.chunks.push_back(Chunk::new(&rest[..take]));
            rest = &rest[take..];
        }
        self.len += samples.len();
    }

    fn len(&self) -> usize {
        self.len
    }

    /// Allocated bytes: the deque slot array (including spare slots) plus
    /// each sample Vec's allocated capacity.
    fn allocated_bytes(&self) -> usize {
        self.chunks.capacity() * std::mem::size_of::<Chunk<T>>()
            + self
                .chunks
                .iter()
                .map(|chunk| chunk.data.capacity() * std::mem::size_of::<T>())
                .sum::<usize>()
    }

    fn compact(&mut self) {
        if self.chunks.capacity() > self.chunks.len() {
            self.chunks.shrink_to_fit();
        }
    }

    fn front_chunk_samples(&self) -> usize {
        self.chunks.front().map_or(0, Chunk::len)
    }

    fn trim_front(&mut self, mut samples: usize) {
        while samples > 0 {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            let available = front.len();
            if samples >= available {
                samples -= available;
                self.len -= available;
                self.chunks.pop_front();
            } else {
                front.offset += samples;
                self.len -= samples;
                samples = 0;
            }
        }
    }

    fn copy_range(&self, start: usize, end: usize) -> Vec<T> {
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        let mut position = 0usize;
        for chunk in &self.chunks {
            let available = chunk.len();
            let chunk_end = position + available;
            if chunk_end > start && position < end {
                let begin = start.saturating_sub(position);
                let finish = (end - position).min(available);
                out.extend_from_slice(&chunk.data[chunk.offset + begin..chunk.offset + finish]);
            }
            position = chunk_end;
            if position >= end {
                break;
            }
        }
        out
    }
}

enum Storage {
    I16(Chunked<i16>),
    F32(Chunked<f32>),
}

impl Storage {
    fn format(&self) -> PcmSampleFormat {
        match self {
            Storage::I16(_) => PcmSampleFormat::I16,
            Storage::F32(_) => PcmSampleFormat::F32,
        }
    }

    fn len(&self) -> usize {
        match self {
            Storage::I16(samples) => samples.len(),
            Storage::F32(samples) => samples.len(),
        }
    }

    fn allocated_bytes(&self) -> usize {
        match self {
            Storage::I16(samples) => samples.allocated_bytes(),
            Storage::F32(samples) => samples.allocated_bytes(),
        }
    }

    fn compact(&mut self) {
        match self {
            Storage::I16(samples) => samples.compact(),
            Storage::F32(samples) => samples.compact(),
        }
    }

    fn from_i16(samples: &[i16], channels: usize) -> Self {
        Storage::I16(Chunked::from_slice(samples, channels))
    }

    fn from_f32(samples: &[f32], channels: usize) -> Self {
        Storage::F32(Chunked::from_slice(samples, channels))
    }

    fn append(&mut self, other: Storage, channels: usize) -> Result<(), PcmError> {
        match (self, other) {
            (Storage::I16(dst), Storage::I16(src)) => {
                for chunk in src.chunks {
                    dst.len += chunk.len();
                    dst.chunks.push_back(chunk);
                }
                let _ = channels;
                Ok(())
            }
            (Storage::F32(dst), Storage::F32(src)) => {
                for chunk in src.chunks {
                    dst.len += chunk.len();
                    dst.chunks.push_back(chunk);
                }
                let _ = channels;
                Ok(())
            }
            _ => Err(PcmError::FormatMismatch),
        }
    }

    fn front_chunk_samples(&self) -> usize {
        match self {
            Storage::I16(samples) => samples.front_chunk_samples(),
            Storage::F32(samples) => samples.front_chunk_samples(),
        }
    }

    fn trim_front(&mut self, samples: usize) {
        match self {
            Storage::I16(samples_buf) => samples_buf.trim_front(samples),
            Storage::F32(samples_buf) => samples_buf.trim_front(samples),
        }
    }

    fn copy_range(&self, start: usize, end: usize) -> PcmSamples {
        match self {
            Storage::I16(samples) => PcmSamples::I16(samples.copy_range(start, end)),
            Storage::F32(samples) => PcmSamples::F32(samples.copy_range(start, end)),
        }
    }
}

struct Segment {
    start_frame: u64,
    anchor: PcmAnchor,
    storage: Storage,
}

impl Segment {
    const OVERHEAD: usize = std::mem::size_of::<Self>();

    fn frames(&self, channels: usize) -> u64 {
        (self.storage.len() / channels) as u64
    }

    fn end_frame(&self, channels: usize) -> u64 {
        self.start_frame.saturating_add(self.frames(channels))
    }

    fn time_map(&self, sample_rate: u32) -> PcmTimeMap {
        PcmTimeMap {
            sample_rate,
            anchor: self.anchor,
            drift_ppb: 0,
        }
    }
}

/// Byte-bounded rolling frame history for one stream generation.
pub struct PcmRing {
    format: PcmFormat,
    max_bytes: usize,
    segments: VecDeque<Segment>,
    next_frame: u64,
    retained_bytes: usize,
    gap_pending: bool,
    pending_lost_frames: u64,
    gaps: u64,
    lost_frames: u64,
}

impl PcmRing {
    pub fn new(format: PcmFormat, max_bytes: usize) -> Result<Self, PcmError> {
        format.validate()?;
        let chunk_struct = match format.sample_format {
            PcmSampleFormat::I16 => std::mem::size_of::<Chunk<i16>>(),
            PcmSampleFormat::F32 => std::mem::size_of::<Chunk<f32>>(),
        };
        let minimum = format
            .frame_bytes()
            .saturating_add(Segment::OVERHEAD)
            .saturating_add(chunk_struct);
        if max_bytes < minimum {
            return Err(PcmError::InvalidFormat(format!(
                "PCM history byte limit {max_bytes} cannot hold one frame with metadata ({minimum} bytes)"
            )));
        }
        Ok(Self {
            format,
            max_bytes,
            segments: VecDeque::new(),
            next_frame: 0,
            retained_bytes: 0,
            gap_pending: false,
            pending_lost_frames: 0,
            gaps: 0,
            lost_frames: 0,
        })
    }

    pub fn format(&self) -> PcmFormat {
        self.format
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Change the byte budget in place. A larger one keeps everything held
    /// and grows from here; a smaller one evicts the oldest frames to fit.
    pub fn set_max_bytes(&mut self, max_bytes: usize) -> Result<(), PcmError> {
        let probe = Self::new(self.format, max_bytes)?;
        drop(probe);
        self.max_bytes = max_bytes;
        self.evict_to_bytes(max_bytes)
    }

    pub fn segment_overhead() -> usize {
        Segment::OVERHEAD
    }

    pub fn retained_bytes(&self) -> usize {
        self.allocated_bytes()
    }

    /// Exact allocated bytes for both container layers: segment deque slots
    /// (including spare capacity), each storage chunk deque's slots, and each
    /// sample Vec's allocated capacity.
    fn allocated_bytes(&self) -> usize {
        self.segments.capacity() * std::mem::size_of::<Segment>()
            + self
                .segments
                .iter()
                .map(|segment| segment.storage.allocated_bytes())
                .sum::<usize>()
    }

    fn refresh_accounting(&mut self) {
        self.retained_bytes = self.allocated_bytes();
    }

    fn compact_containers(&mut self) {
        if self.segments.capacity() > self.segments.len() {
            self.segments.shrink_to_fit();
        }
        for segment in &mut self.segments {
            segment.storage.compact();
        }
    }

    pub fn retained_frames(&self) -> u64 {
        self.segments
            .iter()
            .map(|segment| segment.frames(usize::from(self.format.channels)))
            .sum()
    }

    pub fn latest_contiguous_frames(&self) -> u64 {
        self.segments
            .back()
            .map_or(0, |segment| segment.frames(usize::from(self.format.channels)))
    }

    pub fn head_frame(&self) -> u64 {
        self.next_frame
    }

    pub fn oldest_frame(&self) -> u64 {
        self.segments
            .front()
            .map_or(self.next_frame, |segment| segment.start_frame)
    }

    pub fn gaps(&self) -> u64 {
        self.gaps
    }

    pub fn lost_frames(&self) -> u64 {
        self.lost_frames
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// Record an externally observed discontinuity (callback overflow, device
    /// error, or a stale observation). No frames are invented; the next block
    /// starts a new segment even if its frame numbers look contiguous.
    pub fn mark_gap(&mut self) {
        self.mark_gap_with_frames(0);
    }

    /// Record a discontinuity with a known count of missing frames. The count
    /// is visible immediately; a later frame-position jump does not double it.
    pub fn mark_gap_with_frames(&mut self, frames: u64) {
        if !self.gap_pending {
            self.gap_pending = true;
            self.gaps = self.gaps.saturating_add(1);
        }
        self.lost_frames = self.lost_frames.saturating_add(frames);
        self.pending_lost_frames = self.pending_lost_frames.saturating_add(frames);
    }

    pub fn push_i16(
        &mut self,
        start_frame: u64,
        epoch_ns: u64,
        samples: &[i16],
    ) -> Result<(), PcmError> {
        let limit = self.max_bytes;
        self.push_i16_bounded(start_frame, epoch_ns, samples, limit)
    }

    pub fn push_f32(
        &mut self,
        start_frame: u64,
        epoch_ns: u64,
        samples: &[f32],
    ) -> Result<(), PcmError> {
        let limit = self.max_bytes;
        self.push_f32_bounded(start_frame, epoch_ns, samples, limit)
    }

    /// Append while keeping retained bytes within `limit` as well as the ring's
    /// own configured source budget. Used for a node-wide history budget.
    pub fn push_i16_bounded(
        &mut self,
        start_frame: u64,
        epoch_ns: u64,
        samples: &[i16],
        limit: usize,
    ) -> Result<(), PcmError> {
        if self.format.sample_format != PcmSampleFormat::I16 {
            return Err(PcmError::FormatMismatch);
        }
        let channels = usize::from(self.format.channels);
        self.push_checked(start_frame, epoch_ns, samples.len(), limit, |len| {
            Storage::from_i16(&samples[..len], channels)
        })
    }

    pub fn push_f32_bounded(
        &mut self,
        start_frame: u64,
        epoch_ns: u64,
        samples: &[f32],
        limit: usize,
    ) -> Result<(), PcmError> {
        if self.format.sample_format != PcmSampleFormat::F32 {
            return Err(PcmError::FormatMismatch);
        }
        let channels = usize::from(self.format.channels);
        self.push_checked(start_frame, epoch_ns, samples.len(), limit, |len| {
            Storage::from_f32(&samples[..len], channels)
        })
    }

    fn push_checked(
        &mut self,
        start_frame: u64,
        epoch_ns: u64,
        sample_count: usize,
        limit: usize,
        build: impl FnOnce(usize) -> Storage,
    ) -> Result<(), PcmError> {
        let effective_limit = limit.min(self.max_bytes);
        let channels = usize::from(self.format.channels);
        if sample_count == 0 || !sample_count.is_multiple_of(channels) {
            return Err(PcmError::InvalidBuffer(format!(
                "PCM block has {sample_count} samples; expected a nonempty multiple of {channels} channels"
            )));
        }
        let frames = (sample_count / channels) as u64;
        let end_frame = start_frame
            .checked_add(frames)
            .ok_or_else(|| PcmError::InvalidBuffer("PCM frame position exhausted".into()))?;
        if start_frame < self.next_frame {
            return Err(PcmError::NonMonotonic {
                requested: start_frame,
                expected: self.next_frame,
            });
        }
        let gap = self.gap_pending || start_frame > self.next_frame;
        let contiguous_before = !gap
            && self.segments.back().is_some_and(|segment| {
                segment.end_frame(channels) == start_frame
                    && segment.storage.format() == self.format.sample_format
            });
        let mut new_segment = !contiguous_before;
        let storage = build(sample_count);
        let block_alloc = storage.allocated_bytes();
        let segment_growth = if new_segment && self.segments.len() == self.segments.capacity() {
            self.segments.capacity().max(1) * std::mem::size_of::<Segment>()
        } else {
            0
        };
        let mut estimate = block_alloc
            .saturating_add(if new_segment { Segment::OVERHEAD } else { 0 })
            .saturating_add(segment_growth);
        if estimate > effective_limit {
            return Err(PcmError::BlockTooLarge {
                bytes: estimate,
                limit: effective_limit,
            });
        }
        self.evict_to_bytes(effective_limit.saturating_sub(estimate))?;
        if !new_segment && self.segments.back().is_none() {
            new_segment = true;
            let growth = if self.segments.len() == self.segments.capacity() {
                self.segments.capacity().max(1) * std::mem::size_of::<Segment>()
            } else {
                0
            };
            estimate = block_alloc
                .saturating_add(Segment::OVERHEAD)
                .saturating_add(growth);
            if estimate > effective_limit {
                return Err(PcmError::BlockTooLarge {
                    bytes: estimate,
                    limit: effective_limit,
                });
            }
            self.evict_to_bytes(effective_limit.saturating_sub(estimate))?;
        }

        if start_frame > self.next_frame {
            let jump = start_frame - self.next_frame;
            let extra = jump.saturating_sub(self.pending_lost_frames);
            self.lost_frames = self.lost_frames.saturating_add(extra);
            self.pending_lost_frames = self.pending_lost_frames.saturating_sub(jump);
            if !self.gap_pending {
                self.gaps = self.gaps.saturating_add(1);
            }
            new_segment = true;
        }
        if new_segment {
            self.segments.push_back(Segment {
                start_frame,
                anchor: PcmAnchor {
                    frame: start_frame,
                    epoch_ns,
                },
                storage,
            });
        } else {
            let segment = self
                .segments
                .back_mut()
                .expect("contiguous push requires a retained segment");
            segment.storage.append(storage, channels)?;
        }
        self.next_frame = end_frame;
        self.gap_pending = false;
        self.pending_lost_frames = 0;
        self.refresh_accounting();
        if self.retained_bytes > effective_limit {
            self.evict_to_bytes(effective_limit)?;
        }
        Ok(())
    }

    /// Drop the oldest frames until retained bytes fit `limit`.
    pub fn trim_to_bytes(&mut self, limit: usize) -> Result<(), PcmError> {
        self.evict_to_bytes(limit.min(self.max_bytes))
    }

    fn evict_to_bytes(&mut self, limit: usize) -> Result<(), PcmError> {
        let channels = usize::from(self.format.channels);
        loop {
            self.refresh_accounting();
            if self.retained_bytes <= limit {
                break;
            }
            self.compact_containers();
            self.refresh_accounting();
            if self.retained_bytes <= limit {
                break;
            }
            let Some(front) = self.segments.front_mut() else {
                break;
            };
            if front.frames(channels) == 0 {
                self.segments.pop_front();
                continue;
            }
            let chunk_samples = front.storage.front_chunk_samples().max(channels);
            let remove_frames = ((chunk_samples / channels) as u64).min(front.frames(channels));
            let remove_samples = (remove_frames as usize).saturating_mul(channels);
            front.storage.trim_front(remove_samples);
            front.start_frame = front.start_frame.saturating_add(remove_frames);
            if front.frames(channels) == 0 {
                self.segments.pop_front();
            }
        }
        self.compact_containers();
        self.refresh_accounting();
        Ok(())
    }

    /// Remove frames whose start position precedes `cutoff`. Frames at or after
    /// `cutoff` remain so a window beginning exactly there stays complete.
    pub fn trim_before_frame(&mut self, cutoff: u64) {
        let channels = usize::from(self.format.channels);
        let mut changed = false;
        while let Some(front) = self.segments.front_mut() {
            if front.start_frame >= cutoff {
                break;
            }
            changed = true;
            let end = front.end_frame(channels);
            if end <= cutoff {
                self.segments.pop_front();
            } else {
                let drop_frames = cutoff - front.start_frame;
                let drop_samples = (drop_frames as usize).saturating_mul(channels);
                front.storage.trim_front(drop_samples);
                front.start_frame = cutoff;
                if front.frames(channels) == 0 {
                    self.segments.pop_front();
                }
                break;
            }
        }
        if changed {
            self.compact_containers();
            self.refresh_accounting();
        }
    }

    /// Copy a complete half-open frame window. A window that crosses any gap or
    /// segment boundary fails; partial coverage is never padded or shortened.
    pub fn read_frames(
        &self,
        start_frame: u64,
        end_frame: u64,
        max_bytes: usize,
    ) -> Result<PcmWindow, PcmError> {
        if start_frame > end_frame {
            return Err(PcmError::InvertedWindow {
                start: start_frame,
                end: end_frame,
            });
        }
        if start_frame == end_frame {
            return Err(PcmError::InvalidBuffer("PCM window is empty".into()));
        }
        let oldest = self.oldest_frame();
        if start_frame < oldest {
            return Err(PcmError::Expired {
                start: start_frame,
                end: end_frame,
                retained_start: oldest,
            });
        }
        if start_frame >= self.next_frame {
            return Err(PcmError::BeyondHead {
                start: start_frame,
                end: end_frame,
                head: self.next_frame,
            });
        }
        let channels = usize::from(self.format.channels);
        let segment = self
            .segments
            .iter()
            .find(|segment| start_frame >= segment.start_frame && start_frame < segment.end_frame(channels))
            .ok_or(PcmError::GapInWindow {
                start: start_frame,
                end: end_frame,
            })?;
        if end_frame > segment.end_frame(channels) {
            if end_frame > self.next_frame {
                return Err(PcmError::BeyondHead {
                    start: start_frame,
                    end: end_frame,
                    head: self.next_frame,
                });
            }
            return Err(PcmError::GapInWindow {
                start: start_frame,
                end: end_frame,
            });
        }
        let frames = end_frame - start_frame;
        let bytes = (frames as usize)
            .checked_mul(self.format.frame_bytes())
            .ok_or(PcmError::SnapshotTooLarge {
                bytes: usize::MAX,
                limit: max_bytes,
            })?;
        if bytes > max_bytes {
            return Err(PcmError::SnapshotTooLarge {
                bytes,
                limit: max_bytes,
            });
        }
        let offset_frames = (start_frame - segment.start_frame) as usize;
        let sample_start = offset_frames * channels;
        let sample_end = sample_start + (frames as usize) * channels;
        Ok(PcmWindow {
            format: self.format,
            start_frame,
            end_frame,
            time_map: segment.time_map(self.format.sample_rate).rebase(start_frame),
            samples: segment.storage.copy_range(sample_start, sample_end),
        })
    }

    pub fn epoch_ns_at_frame(&self, frame: u64) -> Option<u64> {
        let channels = usize::from(self.format.channels);
        let segment = self
            .segments
            .iter()
            .rev()
            .find(|segment| frame >= segment.start_frame && frame <= segment.end_frame(channels))?;
        Some(segment.time_map(self.format.sample_rate).epoch_ns_at_frame(frame))
    }
}

/// WAV header bytes before the data payload, including the `fact` chunk for
/// IEEE float output.
pub fn wav_header_bytes(format: PcmFormat) -> usize {
    match format.sample_format {
        PcmSampleFormat::I16 => 44,
        PcmSampleFormat::F32 => 56,
    }
}

/// Total artifact size including the trailing manifest chunk and its pad byte.
pub fn wav_total_bytes(
    format: PcmFormat,
    frames: u64,
    manifest_bytes: usize,
) -> Result<u64, PcmError> {
    format.validate()?;
    let data = frames
        .checked_mul(format.frame_bytes() as u64)
        .ok_or(PcmError::ArtifactTooLarge {
            bytes: u64::MAX,
            limit: u64::MAX,
        })?;
    let manifest_chunk = 8u64
        .checked_add(manifest_bytes as u64)
        .and_then(|size| size.checked_add((manifest_bytes & 1) as u64))
        .ok_or(PcmError::ArtifactTooLarge {
            bytes: u64::MAX,
            limit: u64::MAX,
        })?;
    wav_header_bytes(format)
        .checked_add(data as usize)
        .and_then(|bytes| (bytes as u64).checked_add(manifest_chunk))
        .ok_or(PcmError::ArtifactTooLarge {
            bytes: u64::MAX,
            limit: u64::MAX,
        })
}

/// Frames that fit within `max_bytes`, reserving the worst-case manifest chunk.
pub fn max_frames_for_artifact(format: PcmFormat, max_bytes: u64) -> Result<u64, PcmError> {
    format.validate()?;
    let manifest = 8u64 + MAX_PCM_MANIFEST_BYTES as u64 + (MAX_PCM_MANIFEST_BYTES as u64 & 1);
    let overhead = wav_header_bytes(format) as u64 + manifest;
    if max_bytes <= overhead {
        return Ok(0);
    }
    Ok((max_bytes - overhead) / format.frame_bytes() as u64)
}

/// Longest whole-second keep supported by retention and the artifact byte cap.
pub fn max_keep_seconds(
    format: PcmFormat,
    retention_seconds: u32,
    max_bytes: u64,
) -> Result<u32, PcmError> {
    let frames = max_frames_for_artifact(format, max_bytes)?;
    let seconds = frames / u64::from(format.sample_rate);
    Ok(seconds.min(u64::from(retention_seconds)) as u32)
}

/// Encode the window as WAV at its original rate, channels and sample format,
/// followed by a `KJPC` chunk containing `manifest_json`.
pub fn encode_pcm_wav(
    window: &PcmWindow,
    manifest_json: &[u8],
    max_bytes: u64,
) -> Result<Vec<u8>, PcmError> {
    window.format.validate()?;
    if window.samples.sample_format() != window.format.sample_format {
        return Err(PcmError::FormatMismatch);
    }
    let channels = usize::from(window.format.channels);
    let frames = window.frames();
    let expected_samples = frames as usize * channels;
    if window.samples.len() != expected_samples {
        return Err(PcmError::FormatMismatch);
    }
    if manifest_json.len() > MAX_PCM_MANIFEST_BYTES {
        return Err(PcmError::ManifestTooLarge {
            bytes: manifest_json.len(),
            limit: MAX_PCM_MANIFEST_BYTES,
        });
    }
    let total = wav_total_bytes(window.format, frames, manifest_json.len())?;
    if total > max_bytes {
        return Err(PcmError::ArtifactTooLarge {
            bytes: total,
            limit: max_bytes,
        });
    }
    if total > u64::from(u32::MAX) {
        return Err(PcmError::ArtifactTooLarge {
            bytes: total,
            limit: u64::from(u32::MAX),
        });
    }
    let data_bytes = frames * window.format.frame_bytes() as u64;
    let mut wav = Vec::with_capacity(total as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((total - 8) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    let format_tag: u16 = match window.format.sample_format {
        PcmSampleFormat::I16 => 1,
        PcmSampleFormat::F32 => 3,
    };
    wav.extend_from_slice(&format_tag.to_le_bytes());
    wav.extend_from_slice(&window.format.channels.to_le_bytes());
    wav.extend_from_slice(&window.format.sample_rate.to_le_bytes());
    wav.extend_from_slice(&(window.format.bytes_per_second() as u32).to_le_bytes());
    wav.extend_from_slice(&(window.format.frame_bytes() as u16).to_le_bytes());
    let bits = (window.format.sample_format.bytes_per_sample() * 8) as u16;
    wav.extend_from_slice(&bits.to_le_bytes());
    if window.format.sample_format == PcmSampleFormat::F32 {
        wav.extend_from_slice(b"fact");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&(frames as u32).to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    match &window.samples {
        PcmSamples::I16(samples) => {
            for sample in samples {
                wav.extend_from_slice(&sample.to_le_bytes());
            }
        }
        PcmSamples::F32(samples) => {
            for sample in samples {
                wav.extend_from_slice(&sample.to_le_bytes());
            }
        }
    }
    wav.extend_from_slice(&PCM_MANIFEST_CHUNK);
    wav.extend_from_slice(&(manifest_json.len() as u32).to_le_bytes());
    wav.extend_from_slice(manifest_json);
    if manifest_json.len() & 1 == 1 {
        wav.push(0);
    }
    debug_assert_eq!(wav.len() as u64, total);
    Ok(wav)
}

/// Parsed WAV artifact. `data` is the raw little-endian PCM payload.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedPcmWav {
    pub format: PcmFormat,
    pub frames: u64,
    pub data: Vec<u8>,
    pub manifest: Option<Vec<u8>>,
}

pub fn parse_pcm_wav(wav: &[u8]) -> Result<ParsedPcmWav, PcmError> {
    if wav.len() < 12 {
        return Err(PcmError::InvalidWav("file is shorter than a RIFF header".into()));
    }
    if &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(PcmError::InvalidWav("missing RIFF/WAVE marker".into()));
    }
    let riff_size = u32::from_le_bytes(wav[4..8].try_into().expect("four bytes")) as usize;
    if riff_size.checked_add(8) != Some(wav.len()) {
        return Err(PcmError::InvalidWav(
            "RIFF length does not match file length".into(),
        ));
    }
    let mut cursor = 12usize;
    let mut format: Option<PcmFormat> = None;
    let mut data: Option<Vec<u8>> = None;
    let mut manifest: Option<Vec<u8>> = None;
    while cursor < wav.len() {
        if cursor + 8 > wav.len() {
            return Err(PcmError::InvalidWav("truncated chunk header".into()));
        }
        let id = &wav[cursor..cursor + 4];
        let size = u32::from_le_bytes(
            wav[cursor + 4..cursor + 8]
                .try_into()
                .expect("four bytes"),
        ) as usize;
        cursor += 8;
        let end = cursor
            .checked_add(size)
            .ok_or_else(|| PcmError::InvalidWav("chunk length overflow".into()))?;
        if end > wav.len() {
            return Err(PcmError::InvalidWav("truncated chunk payload".into()));
        }
        let payload = &wav[cursor..end];
        match id {
            b"fmt " => {
                if payload.len() < 16 {
                    return Err(PcmError::InvalidWav("fmt chunk is too short".into()));
                }
                let tag = u16::from_le_bytes(payload[0..2].try_into().expect("two bytes"));
                let channels = u16::from_le_bytes(payload[2..4].try_into().expect("two bytes"));
                let sample_rate = u32::from_le_bytes(payload[4..8].try_into().expect("four bytes"));
                let block_align = u16::from_le_bytes(payload[12..14].try_into().expect("two bytes"));
                let bits = u16::from_le_bytes(payload[14..16].try_into().expect("two bytes"));
                let sample_format = match (tag, bits) {
                    (1, 16) => PcmSampleFormat::I16,
                    (3, 32) => PcmSampleFormat::F32,
                    _ => {
                        return Err(PcmError::InvalidWav(format!(
                            "unsupported WAV encoding tag {tag} with {bits} bits"
                        )));
                    }
                };
                let parsed = PcmFormat {
                    sample_rate,
                    channels,
                    sample_format,
                };
                parsed.validate()?;
                if usize::from(block_align) != parsed.frame_bytes() {
                    return Err(PcmError::InvalidWav(
                        "fmt block alignment does not match channels and bits".into(),
                    ));
                }
                format = Some(parsed);
            }
            b"data" => {
                if data.is_some() {
                    return Err(PcmError::InvalidWav("duplicate data chunk".into()));
                }
                data = Some(payload.to_vec());
            }
            id if id == PCM_MANIFEST_CHUNK => {
                manifest = Some(payload.to_vec());
            }
            _ => {}
        }
        cursor = end + (size & 1);
        if cursor > wav.len() {
            return Err(PcmError::InvalidWav("missing chunk pad byte".into()));
        }
    }
    let format = format.ok_or_else(|| PcmError::InvalidWav("missing fmt chunk".into()))?;
    let data = data.ok_or_else(|| PcmError::InvalidWav("missing data chunk".into()))?;
    if data.len() % format.frame_bytes() != 0 {
        return Err(PcmError::InvalidWav(
            "data length is not a whole number of frames".into(),
        ));
    }
    let frames = (data.len() / format.frame_bytes()) as u64;
    Ok(ParsedPcmWav {
        format,
        frames,
        data,
        manifest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn fmt_f32(channels: u16) -> PcmFormat {
        PcmFormat {
            sample_rate: RATE,
            channels,
            sample_format: PcmSampleFormat::F32,
        }
    }

    #[test]
    fn time_map_maps_frames_and_epochs_at_nominal_rate() {
        let map = PcmTimeMap::new(48_000, 0, 1_000_000_000).unwrap();
        assert_eq!(map.epoch_ns_at_frame(0), 1_000_000_000);
        assert_eq!(map.epoch_ns_at_frame(48_000), 2_000_000_000);
        assert_eq!(map.frame_at_epoch_ns(2_000_000_000), Some(48_000));
        assert_eq!(map.frame_at_epoch_ns(999_999_999), None);
        let rebased = map.rebase(48_000);
        assert_eq!(rebased.anchor.frame, 48_000);
        assert_eq!(rebased.anchor.epoch_ns, 2_000_000_000);
        assert_eq!(rebased.epoch_ns_at_frame(96_000), 3_000_000_000);
    }

    #[test]
    fn time_map_applies_a_measured_device_drift() {
        // A device 100 ppm fast delivers 48 000 frames in 1 s / 1.0001.
        let map = PcmTimeMap::new(48_000, 0, 1_000_000_000)
            .unwrap()
            .with_drift_ppb(100_000)
            .unwrap();
        assert_eq!(map.epoch_ns_at_frame(48_000), 1_000_000_000 + 999_900_009);
        assert_eq!(map.epoch_ns_at_frame(4_800_000), 1_000_000_000 + 99_990_000_999);
        assert_eq!(map.frame_at_epoch_ns(1_000_000_000 + 999_900_010), Some(48_000));
        let rebased = map.rebase(48_000);
        assert_eq!(rebased.drift_ppb, 100_000);
        assert_eq!(rebased.epoch_ns_at_frame(0), 1_000_000_000);
        let slow = PcmTimeMap::new(48_000, 48_000, 2_000_000_000)
            .unwrap()
            .with_drift_ppb(-100_000)
            .unwrap();
        assert_eq!(slow.epoch_ns_at_frame(0), 2_000_000_000 - 1_000_100_010);
        assert!(PcmTimeMap::new(48_000, 0, 0).unwrap().with_drift_ppb(2_000_000).is_err());
        // Version 1 manifests carry no drift and read as nominal.
        let old: PcmTimeMap = serde_json::from_str(
            r#"{"sample_rate":48000,"anchor":{"frame":0,"epoch_ns":0}}"#,
        )
        .unwrap();
        assert_eq!(old.drift_ppb, 0);
        // A drift no crystal has is refused on the way in, not divided by.
        for bad in [-1_000_000_000i64, 2_000_000] {
            let json = format!(
                r#"{{"sample_rate":48000,"anchor":{{"frame":0,"epoch_ns":0}},"drift_ppb":{bad}}}"#
            );
            assert!(serde_json::from_str::<PcmTimeMap>(&json).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<PcmTimeMap>(
            r#"{"sample_rate":4,"anchor":{"frame":0,"epoch_ns":0}}"#
        )
        .is_err());
    }

    #[test]
    fn ring_wrap_keeps_last_eight_seconds_with_impulses_and_offset() {
        let format = fmt_f32(1);
        let capacity_seconds = 10u64;
        let max_bytes = (capacity_seconds * u64::from(RATE) * 4) as usize + 4096;
        let mut ring = PcmRing::new(format, max_bytes).unwrap();
        let base_epoch = 1_700_000_000_000_000_000u64;
        let total_seconds = 12u64;
        let block = 1024usize;
        let mut frame = 0u64;
        while frame < total_seconds * u64::from(RATE) {
            let frames = block.min((total_seconds * u64::from(RATE) - frame) as usize);
            let mut samples = vec![0.0f32; frames];
            for second in 0..total_seconds {
                let impulse = second * u64::from(RATE) + 1000;
                if impulse >= frame && impulse < frame + frames as u64 {
                    samples[(impulse - frame) as usize] = (second + 1) as f32 / 16.0;
                }
            }
            let epoch_ns = base_epoch + (frame as u128 * 1_000_000_000 / u128::from(RATE)) as u64;
            ring.push_f32(frame, epoch_ns, &samples).unwrap();
            frame += frames as u64;
        }
        assert!(ring.oldest_frame() > 0, "ring must have wrapped by eviction");
        assert!(ring.retained_bytes() <= max_bytes);
        assert!(ring.retained_frames() >= 8 * u64::from(RATE));
        assert_eq!(ring.gaps(), 0);

        let end = total_seconds * u64::from(RATE);
        let start = end - 8 * u64::from(RATE);
        let window = ring.read_frames(start, end, 16 * 1024 * 1024).unwrap();
        assert_eq!(window.format, format);
        assert_eq!(window.frames(), 8 * u64::from(RATE));
        assert_eq!(window.start_epoch_ns(), base_epoch + (start as u128 * 1_000_000_000 / u128::from(RATE)) as u64);
        let PcmSamples::F32(samples) = &window.samples else {
            panic!("expected f32 samples");
        };
        assert_eq!(samples.len(), 8 * RATE as usize);
        for second in 0..total_seconds {
            let absolute = second * u64::from(RATE) + 1000;
            let relative = absolute.saturating_sub(start) as usize;
            let expected = (second + 1) as f32 / 16.0;
            if second >= 4 {
                assert_eq!(samples[relative], expected, "impulse at second {second}");
                let mapped = window.time_map.epoch_ns_at_frame(absolute);
                let direct = base_epoch + (absolute as u128 * 1_000_000_000 / u128::from(RATE)) as u64;
                assert!(mapped.abs_diff(direct) <= 1, "time offset drift {} ns", mapped.abs_diff(direct));
            } else if relative < samples.len() {
                assert_eq!(samples[relative], 0.0);
            }
        }

        let manifest = br#"{"v":1,"kind":"pcm-wav","note":"synthetic impulses"}"#;
        let wav = encode_pcm_wav(&window, manifest, 16 * 1024 * 1024).unwrap();
        assert!(wav.len() <= 16 * 1024 * 1024);
        let parsed = parse_pcm_wav(&wav).unwrap();
        assert_eq!(parsed.format, format);
        assert_eq!(parsed.frames, 8 * u64::from(RATE));
        assert_eq!(parsed.manifest.as_deref(), Some(&manifest[..]));
        let impulse_byte = 1000usize * 4;
        let sample = f32::from_le_bytes(parsed.data[impulse_byte..impulse_byte + 4].try_into().unwrap());
        assert_eq!(sample, 5.0 / 16.0, "impulse preserved in WAV at original rate");
    }

    #[test]
    fn gap_jump_and_barrier_refuse_crossing_windows() {
        let format = fmt_f32(1);
        let mut ring = PcmRing::new(format, 1024 * 1024).unwrap();
        ring.push_f32(0, 1_000, &vec![0.0; 1000]).unwrap();
        ring.push_f32(2000, 2_000, &vec![0.25; 1000]).unwrap();
        assert_eq!(ring.gaps(), 1);
        assert_eq!(ring.lost_frames(), 1000);
        assert!(matches!(
            ring.read_frames(500, 1500, 1024 * 1024),
            Err(PcmError::GapInWindow { .. })
        ));
        assert!(matches!(
            ring.read_frames(1000, 1200, 1024 * 1024),
            Err(PcmError::GapInWindow { .. })
        ));
        assert!(ring.read_frames(500, 1000, 1024 * 1024).is_ok());
        assert!(ring.read_frames(2000, 3000, 1024 * 1024).is_ok());

        ring.mark_gap();
        ring.push_f32(3000, 3_000, &vec![0.5; 500]).unwrap();
        assert_eq!(ring.gaps(), 2);
        assert!(matches!(
            ring.read_frames(2900, 3100, 1024 * 1024),
            Err(PcmError::GapInWindow { .. })
        ));
        assert!(ring.read_frames(3000, 3500, 1024 * 1024).is_ok());
    }

    #[test]
    fn byte_budget_evicts_and_oversize_or_backward_blocks_leave_history_intact() {
        let format = fmt_f32(2);
        let frame_bytes = format.frame_bytes();
        let max_bytes = Segment::OVERHEAD + frame_bytes * 100;
        let mut ring = PcmRing::new(format, max_bytes).unwrap();
        let block = vec![0.5f32; 2 * 60];
        ring.push_f32(0, 100, &block).unwrap();
        ring.push_f32(60, 200, &block).unwrap();
        assert!(ring.oldest_frame() > 0);
        assert!(ring.retained_bytes() <= max_bytes);
        let before = ring.retained_bytes();
        let before_oldest = ring.oldest_frame();
        assert!(matches!(
            ring.push_f32(120, 300, &[0.0; 2 * 200]),
            Err(PcmError::BlockTooLarge { .. })
        ));
        assert_eq!(ring.retained_bytes(), before);
        assert_eq!(ring.oldest_frame(), before_oldest);
        assert!(matches!(
            ring.push_f32(60, 400, &[0.0; 2 * 10]),
            Err(PcmError::NonMonotonic { .. })
        ));
        assert_eq!(ring.retained_bytes(), before);
    }

    #[test]
    fn artifact_limit_reports_supported_formats_and_durations() {
        let limit = 16 * 1024 * 1024u64;
        let stereo_f32 = fmt_f32(2);
        assert_eq!(max_keep_seconds(stereo_f32, 60, limit).unwrap(), 43);
        let stereo_i16 = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: PcmSampleFormat::I16,
        };
        assert_eq!(max_keep_seconds(stereo_i16, 60, limit).unwrap(), 60);
        let hi_rate_f32 = PcmFormat {
            sample_rate: 96_000,
            channels: 2,
            sample_format: PcmSampleFormat::F32,
        };
        assert_eq!(max_keep_seconds(hi_rate_f32, 60, limit).unwrap(), 21);

        let max_frames = max_frames_for_artifact(stereo_f32, limit).unwrap();
        let huge_frames = max_frames + 1024;
        let huge = PcmWindow {
            format: stereo_f32,
            start_frame: 0,
            end_frame: huge_frames,
            time_map: PcmTimeMap::new(48_000, 0, 0).unwrap(),
            samples: PcmSamples::F32(vec![0.0; (huge_frames as usize) * 2]),
        };
        let Err(err) = encode_pcm_wav(&huge, b"{}", limit) else {
            panic!("oversized PCM window was accepted");
        };
        assert!(matches!(err, PcmError::ArtifactTooLarge { .. }), "{err}");
        assert!(err.to_string().contains(&limit.to_string()));

        let window = PcmWindow {
            format: stereo_f32,
            start_frame: 0,
            end_frame: 1,
            time_map: PcmTimeMap::new(48_000, 0, 0).unwrap(),
            samples: PcmSamples::F32(vec![0.0; 2]),
        };
        let oversized_manifest = vec![b' '; MAX_PCM_MANIFEST_BYTES + 1];
        assert!(matches!(
            encode_pcm_wav(&window, &oversized_manifest, limit),
            Err(PcmError::ManifestTooLarge { .. })
        ));
    }

    #[test]
    fn i16_round_trip_and_wav_rejects_bad_shapes() {
        let format = PcmFormat {
            sample_rate: 44_100,
            channels: 2,
            sample_format: PcmSampleFormat::I16,
        };
        let mut ring = PcmRing::new(format, 64 * 1024).unwrap();
        let samples: Vec<i16> = (0..200).map(|i| (i as i16 - 100) * 13).collect();
        ring.push_i16(0, 5_000_000_000, &samples).unwrap();
        let window = ring.read_frames(0, 100, 64 * 1024).unwrap();
        let manifest = br#"{"v":1}"#;
        let wav = encode_pcm_wav(&window, manifest, 16 * 1024 * 1024).unwrap();
        let parsed = parse_pcm_wav(&wav).unwrap();
        assert_eq!(parsed.format, format);
        assert_eq!(parsed.frames, 100);
        assert_eq!(parsed.data.len(), 400);
        let first = i16::from_le_bytes(parsed.data[0..2].try_into().unwrap());
        assert_eq!(first, samples[0]);
        assert_eq!(parsed.manifest.as_deref(), Some(&manifest[..]));
        assert!(parse_pcm_wav(&wav[..20]).is_err());
    }
    fn exact_allocated_bytes(ring: &PcmRing) -> usize {
        let segments = ring.segments.capacity() * std::mem::size_of::<Segment>();
        let segment_storage: usize = ring
            .segments
            .iter()
            .map(|segment| match &segment.storage {
                Storage::I16(chunked) => {
                    chunked.chunks.capacity() * std::mem::size_of::<Chunk<i16>>()
                        + chunked
                            .chunks
                            .iter()
                            .map(|chunk| chunk.data.capacity() * 2)
                            .sum::<usize>()
                }
                Storage::F32(chunked) => {
                    chunked.chunks.capacity() * std::mem::size_of::<Chunk<f32>>()
                        + chunked
                            .chunks
                            .iter()
                            .map(|chunk| chunk.data.capacity() * 4)
                            .sum::<usize>()
                }
            })
            .sum();
        segments + segment_storage
    }

    #[test]
    fn retained_bytes_charge_allocated_capacity_not_logical_len() {
        let format = fmt_f32(2);
        let max_bytes = 1_000_000usize;
        let mut ring = PcmRing::new(format, max_bytes).unwrap();
        let block = vec![0.25f32; 480 * 2];
        let mut frame = 0u64;
        for _ in 0..400 {
            ring.push_f32(frame, 1_000 + frame, &block).unwrap();
            frame += 480;
            let logical = ring.retained_frames() as usize * format.frame_bytes();
            let allocated = exact_allocated_bytes(&ring);
            assert_eq!(ring.retained_bytes(), allocated, "accounting must match both deque capacities independently");
            assert!(
                allocated <= max_bytes,
                "allocated {allocated} exceeds budget {max_bytes} (logical {logical})"
            );
            assert!(ring.segments.capacity() * std::mem::size_of::<Segment>() > 0);
        }
        // Trim/retention releases container capacity as well, and the sum stays exact.
        ring.trim_before_frame(frame / 2);
        assert_eq!(ring.retained_bytes(), exact_allocated_bytes(&ring));
        assert!(ring.retained_bytes() <= max_bytes);
        ring.trim_before_frame(frame);
        assert_eq!(ring.retained_bytes(), 0);
        assert_eq!(exact_allocated_bytes(&ring), 0);
    }

}
