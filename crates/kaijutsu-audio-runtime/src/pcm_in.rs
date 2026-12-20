//! Opt-in named PCM input capture for music.
//!
//! No input is opened unless the operator names one on the daemon command
//! line. The device callback copies raw bytes into a preallocated bounded SPSC
//! queue; all locks, allocation, history mutation and I/O happen on the owner
//! worker thread.

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples};
use kaijutsu_client::KernelClockHandle;

use crate::log_gate::{ErrorTally, RateGate, REPEAT_INTERVAL};
use crate::pcm_history::{
    PcmHistoryStore, PcmSourceState, PcmStampClock, PcmStampState,
};

/// One queued block. 256 slots of 8 KiB bound capture RAM to 2 MiB per input
/// before the history budget, and give the drainer about 1.3 s of slack at 5
/// ms blocks; a larger or late block is dropped and counted as loss rather
/// than growing memory or blocking the reader. A slot holds 1024 frames of
/// f32 stereo or 256 of 8 channels; the reader splits larger reads.
pub(crate) const QUEUE_SLOTS: usize = 256;
pub(crate) const SLOT_BYTES: usize = 8 * 1024;
/// A reported callback-to-capture delay above this is a bogus stamp: a
/// block that old would already be a stale head.
const MAX_CAPTURE_DELAY: Duration = Duration::from_secs(1);


#[derive(Clone, Copy, Debug)]
pub(crate) struct PcmBlockMeta {
    pub len_bytes: usize,
    pub start_frame: u64,
    pub observed_at: Instant,
    pub epoch_ns: u64,
    pub stamp: PcmStampState,
    pub dropped_blocks_before: u64,
    pub dropped_frames_before: u64,
    /// Of `dropped_frames_before`, the frames whose count is an estimate (an
    /// xrun's loss is inferred from timestamps, not counted).
    pub dropped_estimated_before: u64,
}

struct Slot {
    meta: Option<PcmBlockMeta>,
    bytes: Vec<u8>,
}

/// Consistent `(dropped_blocks, dropped_frames)` snapshot without packing
/// limits. The single producer writes with a seqlock (three atomic stores, no
/// loop/allocation); the worker retries if it reads during a write.
struct DropCounters {
    seq: AtomicU64,
    blocks: AtomicU64,
    frames: AtomicU64,
    /// Part of `frames` that is an estimate.
    estimated: AtomicU64,
}

impl DropCounters {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            blocks: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            estimated: AtomicU64::new(0),
        }
    }

    fn record(&self, frames: u64, estimated: bool) {
        let seq = self.seq.load(Ordering::SeqCst);
        self.seq.store(seq.wrapping_add(1), Ordering::SeqCst);
        let blocks = self.blocks.load(Ordering::Relaxed).wrapping_add(1);
        let total = self.frames.load(Ordering::Relaxed).wrapping_add(frames);
        let guessed = self.estimated.load(Ordering::Relaxed).wrapping_add(if estimated { frames } else { 0 });
        self.blocks.store(blocks, Ordering::SeqCst);
        self.frames.store(total, Ordering::SeqCst);
        self.estimated.store(guessed, Ordering::SeqCst);
        self.seq.store(seq.wrapping_add(2), Ordering::SeqCst);
    }

    fn snapshot(&self) -> (u64, u64, u64) {
        loop {
            let before = self.seq.load(Ordering::SeqCst);
            if before & 1 != 0 {
                continue;
            }
            let blocks = self.blocks.load(Ordering::SeqCst);
            let frames = self.frames.load(Ordering::SeqCst);
            let estimated = self.estimated.load(Ordering::SeqCst);
            let after = self.seq.load(Ordering::SeqCst);
            if before == after {
                return (blocks, frames, estimated);
            }
        }
    }
}

struct Inner {
    format: PcmFormat,
    slots: Box<[UnsafeCell<Slot>]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: DropCounters,
    error: AtomicBool,
}

impl Inner {
    #[cfg(test)]
    fn dropped_snapshot(&self) -> (u64, u64) {
        let (blocks, frames, _) = self.dropped.snapshot();
        (blocks, frames)
    }

    fn record_drop(&self, frames: u64, estimated: bool) {
        self.dropped.record(frames, estimated);
    }
}

// Safety: the single producer writes `head`/slot data, the single consumer
// reads `tail`/slot data, and each side only touches the slot it owns. The
// public producer/consumer wrappers require `&mut self` and are not Clone, so
// safe Rust cannot create two producers or consumers racing the same slot.
// Loss counters and the error flag are atomics.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

pub(crate) struct PcmCaptureProducer {
    inner: Arc<Inner>,
    _not_sync: PhantomData<std::cell::Cell<()>>,
}

pub(crate) struct PcmCaptureConsumer {
    inner: Arc<Inner>,
    _not_sync: PhantomData<std::cell::Cell<()>>,
}

#[derive(Clone)]
pub(crate) struct PcmErrorSignal {
    inner: Arc<Inner>,
}

pub(crate) struct PcmCaptureParts {
    pub producer: PcmCaptureProducer,
    pub consumer: PcmCaptureConsumer,
    pub error: PcmErrorSignal,
}

pub(crate) struct PcmCaptureQueue;

impl PcmCaptureQueue {
    pub(crate) fn split(format: PcmFormat) -> Result<PcmCaptureParts, String> {
        format.validate().map_err(|error| error.to_string())?;
        if cfg!(target_endian = "big") {
            return Err("PCM capture requires a little-endian host".into());
        }
        let slots = (0..QUEUE_SLOTS)
            .map(|_| {
                UnsafeCell::new(Slot {
                    meta: None,
                    bytes: vec![0u8; SLOT_BYTES],
                })
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let inner = Arc::new(Inner {
            format,
            slots,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: DropCounters::new(),
            error: AtomicBool::new(false),
        });
        Ok(PcmCaptureParts {
            producer: PcmCaptureProducer {
                inner: inner.clone(),
                _not_sync: PhantomData,
            },
            consumer: PcmCaptureConsumer {
                inner: inner.clone(),
                _not_sync: PhantomData,
            },
            error: PcmErrorSignal { inner },
        })
    }
}

impl PcmCaptureProducer {
    pub(crate) fn record_drop(&mut self, frames: u64) {
        self.inner.record_drop(frames, false);
    }

    /// A loss whose size is inferred, not counted: an xrun's frames are
    /// estimated from timestamps after the restart. A zero count means the
    /// loss happened but no defensible size exists.
    pub(crate) fn record_drop_estimated(&mut self, frames: u64) {
        self.inner.record_drop(frames, true);
    }

    #[cfg(test)]
    fn seed_dropped_for_test(&mut self, blocks: u64, frames: u64) {
        self.inner.dropped.seq.store(0, Ordering::Release);
        self.inner.dropped.blocks.store(blocks, Ordering::Relaxed);
        self.inner.dropped.frames.store(frames, Ordering::Relaxed);
    }

    /// Producer-side enqueue. Returns `true` when the block was copied into a
    /// slot; returns `false` (and counts loss) when misaligned, oversized, or
    /// the queue is full. Never allocates or blocks.
    pub(crate) fn push_block(
        &mut self,
        start_frame: u64,
        observed_at: Instant,
        epoch_ns: u64,
        stamp: PcmStampState,
        bytes: &[u8],
    ) -> bool {
        let frame_bytes = self.inner.format.frame_bytes();
        let frames = (bytes.len() / frame_bytes) as u64;
        if bytes.is_empty()
            || !bytes.len().is_multiple_of(frame_bytes)
            || bytes.len() > SLOT_BYTES
        {
            self.record_drop(frames);
            return false;
        }
        let head = self.inner.head.load(Ordering::Relaxed);
        let tail = self.inner.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= self.inner.slots.len() {
            self.record_drop(frames);
            return false;
        }
        let (dropped_blocks_before, dropped_frames_before, dropped_estimated_before) =
            self.inner.dropped.snapshot();
        let index = head % self.inner.slots.len();
        // Safety: `&mut self` proves this is the sole producer; the slot at
        // `head` is not visible to the consumer until the Release store below.
        unsafe {
            let slot = &mut *self.inner.slots[index].get();
            slot.bytes[..bytes.len()].copy_from_slice(bytes);
            slot.meta = Some(PcmBlockMeta {
                len_bytes: bytes.len(),
                start_frame,
                observed_at,
                epoch_ns,
                stamp,
                dropped_blocks_before,
                dropped_frames_before,
                dropped_estimated_before,
            });
        }
        self.inner.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }
}

impl PcmCaptureConsumer {
    /// Blocks, frames and estimated frames lost, read consistently.
    fn dropped_triple(&self) -> (u64, u64, u64) {
        self.inner.dropped.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn dropped_snapshot(&self) -> (u64, u64) {
        self.inner.dropped_snapshot()
    }

    pub(crate) fn is_empty(&self) -> bool {
        let tail = self.inner.tail.load(Ordering::Acquire);
        let head = self.inner.head.load(Ordering::Acquire);
        head == tail
    }

    pub(crate) fn has_error(&self) -> bool {
        self.inner.error.load(Ordering::Acquire)
    }

    pub(crate) fn pop_with<T>(&mut self, f: impl FnOnce(PcmBlockMeta, &[u8]) -> T) -> Option<T> {
        let tail = self.inner.tail.load(Ordering::Relaxed);
        let head = self.inner.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        let index = tail % self.inner.slots.len();
        // Safety: `&mut self` proves this is the sole consumer; the producer
        // cannot reuse this slot until `tail` is released below.
        let result = unsafe {
            let slot = &mut *self.inner.slots[index].get();
            let meta = slot.meta.take()?;
            let bytes = &slot.bytes[..meta.len_bytes];
            f(meta, bytes)
        };
        self.inner.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(result)
    }
}

impl PcmErrorSignal {
    pub(crate) fn signal_error(&self) {
        self.inner.error.store(true, Ordering::Release);
    }
}

fn decode_samples(format: PcmFormat, bytes: &[u8]) -> Result<PcmSamples, String> {
    if !bytes.len().is_multiple_of(format.frame_bytes()) {
        return Err("PCM callback block is not a whole number of frames".into());
    }
    match format.sample_format {
        PcmSampleFormat::I16 => Ok(PcmSamples::I16(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|chunk| i16::from_ne_bytes(*chunk))
                .collect(),
        )),
        PcmSampleFormat::F32 => Ok(PcmSamples::F32(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| f32::from_ne_bytes(*chunk))
                .collect(),
        )),
    }
}

fn log_stamp_state(address: &str, stamp: PcmStampState) {
    if stamp.unverified {
        tracing::warn!(
            source = %address,
            "PCM stamp clock is ambiguous and its MONOTONIC_RAW and MONOTONIC mappings disagree by over 1 ms; capture timing unverified, keep refused"
        );
        return;
    }
    match stamp.clock {
        PcmStampClock::MonotonicRaw => tracing::info!(
            source = %address,
            "PCM stamps are on MONOTONIC_RAW: hardware path, capture time excludes receipt latency"
        ),
        PcmStampClock::MonotonicOrFallback => tracing::warn!(
            source = %address,
            "PCM stamps are on MONOTONIC: hardware path, or cpal's wakeup fallback whose capture time includes receipt latency; the two cannot be told apart"
        ),
        PcmStampClock::Ambiguous => tracing::warn!(
            source = %address,
            "PCM stamp clock is ambiguous (MONOTONIC_RAW and MONOTONIC not separable); mapping stays on the last clock singled out, else MONOTONIC_RAW; cpal's wakeup fallback not excluded"
        ),
    }
}

/// Drains a capture queue into the history store without holding any lock
/// during device callback work. One drainer belongs to one watched source.
pub(crate) struct QueueDrainer {
    address: String,
    format: PcmFormat,
    last_dropped_blocks: u64,
    last_dropped_frames: u64,
    last_dropped_estimated: u64,
    stamp: Option<PcmStampState>,
    /// A run of bad blocks logs once per interval, not once per block.
    reject_log: RateGate,
    overrun_log: RateGate,
}

impl QueueDrainer {
    pub(crate) fn new(address: String, format: PcmFormat) -> Self {
        Self {
            address,
            format,
            last_dropped_blocks: 0,
            last_dropped_frames: 0,
            last_dropped_estimated: 0,
            stamp: None,
            reject_log: RateGate::new(REPEAT_INTERVAL),
            overrun_log: RateGate::new(REPEAT_INTERVAL),
        }
    }

    /// Process all queued blocks. A drop marker is applied at the exact queue
    /// position before the next surviving block; tail loss is applied after the
    /// drained backlog so a stale pre-loss head is never restored as current.
    pub(crate) fn drain(
        &mut self,
        consumer: &mut PcmCaptureConsumer,
        store: &mut PcmHistoryStore,
        now: Instant,
    ) {
        self.drain_with_hook(consumer, store, now, || {});
    }

    fn drain_with_hook(
        &mut self,
        consumer: &mut PcmCaptureConsumer,
        store: &mut PcmHistoryStore,
        now: Instant,
        after_empty: impl FnOnce(),
    ) {
        let mut last_blocks = self.last_dropped_blocks;
        let mut last_frames = self.last_dropped_frames;
        let mut last_estimated = self.last_dropped_estimated;
        while let Some(result) = consumer.pop_with(|meta, bytes| {
            decode_samples(self.format, bytes).map(|samples| (meta, samples))
        }) {
            store.note_block_received(&self.address, now);
            match result {
                Ok((meta, samples)) => {
                    if meta.dropped_blocks_before != last_blocks
                        || meta.dropped_frames_before != last_frames
                    {
                        let lost = meta.dropped_frames_before.wrapping_sub(last_frames);
                        // The store keeps no estimated flag yet: the log is
                        // the only place the guess is visible.
                        let estimated = meta.dropped_estimated_before.wrapping_sub(last_estimated);
                        store.mark_loss_with_frames(&self.address, now, lost);
                        if let Some(held_back) = self.overrun_log.hit(now) {
                            tracing::warn!(
                                source = %self.address,
                                dropped_blocks = meta.dropped_blocks_before.wrapping_sub(last_blocks),
                                dropped_frames = lost,
                                estimated_frames = estimated,
                                held_back,
                                "PCM capture queue overran; retained coverage invalidated"
                            );
                        }
                        last_blocks = meta.dropped_blocks_before;
                        last_frames = meta.dropped_frames_before;
                        last_estimated = meta.dropped_estimated_before;
                    }
                    if self.stamp != Some(meta.stamp) {
                        self.stamp = Some(meta.stamp);
                        store.note_stamp_state(&self.address, meta.stamp);
                        log_stamp_state(&self.address, meta.stamp);
                    }
                    if let Err(error) = store.ingest_block(
                        &self.address,
                        meta.start_frame,
                        meta.epoch_ns,
                        meta.observed_at,
                        samples,
                    ) && let Some(held_back) = self.reject_log.hit(now)
                    {
                        tracing::warn!(source = %self.address, %error, held_back, "PCM block rejected");
                    }
                }
                Err(error) => {
                    store.mark_loss(&self.address, now);
                    if let Some(held_back) = self.reject_log.hit(now) {
                        tracing::warn!(source = %self.address, %error, held_back, "PCM capture block rejected");
                    }
                }
            }
        }
        after_empty();
        // Snapshot the packed counters before checking emptiness: a producer
        // may refill and drop between drain and tail handling. If blocks are
        // now queued, defer loss to their slot marker/next drain instead of
        // attributing the drop to the tail of this pass.
        let (dropped_blocks, dropped_frames, dropped_estimated) = consumer.dropped_triple();
        if (dropped_blocks != last_blocks || dropped_frames != last_frames)
            && consumer.is_empty()
        {
            let lost = dropped_frames.wrapping_sub(last_frames);
            store.mark_loss_with_frames(&self.address, now, lost);
            if let Some(held_back) = self.overrun_log.hit(now) {
                tracing::warn!(
                    source = %self.address,
                    dropped_blocks = dropped_blocks.wrapping_sub(last_blocks),
                    dropped_frames = lost,
                    held_back,
                    "PCM capture queue overran; retained coverage invalidated"
                );
            }
            last_blocks = dropped_blocks;
            last_frames = dropped_frames;
            last_estimated = dropped_estimated;
        }
        self.last_dropped_blocks = last_blocks;
        self.last_dropped_frames = last_frames;
        self.last_dropped_estimated = last_estimated;
    }
}

/// Owner-side delivery watch for one source: logs each state change once.
/// Runs on the worker thread, never in the device callback.
pub(crate) struct HealthWatch {
    address: String,
    last: PcmSourceState,
}

impl HealthWatch {
    pub(crate) fn new(address: String) -> Self {
        Self { address, last: PcmSourceState::Starting }
    }

    pub(crate) fn observe(&mut self, store: &PcmHistoryStore, now: Instant) {
        let Some(health) = store.source_health(&self.address, now) else {
            return;
        };
        if health.state == self.last {
            return;
        }
        let previous = std::mem::replace(&mut self.last, health.state);
        let source = self.address.as_str();
        match health.state {
            PcmSourceState::NoFirstFrame | PcmSourceState::Stalled => tracing::error!(
                source,
                idle_ms = health.idle.as_millis() as u64,
                "music input {}; reopening it if it does not recover",
                health.error.as_deref().unwrap_or("not delivering")
            ),
            PcmSourceState::Flowing if previous != PcmSourceState::Starting => tracing::info!(
                source,
                idle_ms = health.idle.as_millis() as u64,
                "music input delivering frames again after {previous:?}"
            ),
            PcmSourceState::Flowing | PcmSourceState::Starting | PcmSourceState::Stopped => {}
        }
    }
}

/// Exact device selection by id or description name. No default device and no
/// substring matching; ambiguous matches fail without choosing one.
pub(crate) fn match_device(
    entries: &[(Option<String>, String)],
    requested: &str,
) -> Result<usize, String> {
    let by_id: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, (id, _))| id.as_deref() == Some(requested))
        .map(|(index, _)| index)
        .collect();
    let matches = if by_id.is_empty() {
        entries
            .iter()
            .enumerate()
            .filter(|(_, (_, name))| name == requested)
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
    } else {
        by_id
    };
    match matches.as_slice() {
        [] => Err(format!(
            "music input '{requested}' not found by exact id or name; run --list-music-inputs"
        )),
        [index] => Ok(*index),
        many => {
            let ids: Vec<String> = many
                .iter()
                .filter_map(|&index| entries[index].0.clone())
                .collect();
            Err(format!(
                "music input '{requested}' is ambiguous ({} matches); select one by id via --list-music-inputs: {}",
                many.len(),
                ids.join(", ")
            ))
        }
    }
}

struct OpenedInput {
    device: cpal::Device,
    format: PcmFormat,
    config: cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
}

/// Open the input with cpal id or name `name` at `rate`, the hardware's own
/// rate (see [`crate::devices::native_rate`]).
fn open_named_input(name: &str, rate: u32) -> Result<OpenedInput, String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    if name.trim().is_empty() {
        return Err("--music-input requires a non-empty exact device name or id".into());
    }
    let host = cpal::default_host();
    let devices: Vec<_> = host
        .input_devices()
        .map_err(|error| format!("cannot enumerate music inputs: {error}"))?
        .collect();
    let mut entries = Vec::with_capacity(devices.len());
    for device in &devices {
        let id = device.id().ok().map(|id| id.to_string());
        let name = device
            .description()
            .map(|description| description.name().to_string())
            .map_err(|error| error.to_string())?;
        entries.push((id, name));
    }
    let index = match_device(&entries, name)?;
    let device = devices.into_iter().nth(index).expect("index in bounds");
    let default = device.default_input_config().map_err(|error| {
        format!("music input '{name}' has no default input config: {error}")
    })?;
    let supported = crate::devices::choose_config(
        device.supported_input_configs().map(|ranges| ranges.collect::<Vec<_>>()).unwrap_or_default(),
        default.clone(),
        rate,
    ).ok_or_else(|| format!(
        "music input '{name}' offers no i16 or f32 config at {rate} Hz with at most {} channels (default {default:?})",
        crate::devices::MAX_STREAM_CHANNELS,
    ))?;
    let sample_format = match supported.sample_format() {
        cpal::SampleFormat::I16 => PcmSampleFormat::I16,
        cpal::SampleFormat::F32 => PcmSampleFormat::F32,
        other => unreachable!("choose_config returns only i16 or f32, not {other:?}"),
    };
    let format = PcmFormat {
        sample_rate: supported.sample_rate(),
        channels: supported.channels(),
        sample_format,
    };
    format
        .validate()
        .map_err(|error| format!("music input '{name}': {error}"))?;
    Ok(OpenedInput {
        device,
        format,
        config: supported.config(),
        sample_format: supported.sample_format(),
    })
}

/// One clock's level range must exceed twice the other's plus this before
/// cpal's stamps are taken to be on the steadier one.
const STAMP_CLOCK_MARGIN_NS: i64 = 100_000;
/// A per-second floor change this large on both clocks is a latency step
/// common to both, not slew (500 ppm at most under NTP), and is taken out of
/// the levels.
const LATENCY_STEP_NS: i64 = 250_000;
/// While the clock is ambiguous, candidate mappings further apart than this
/// leave capture timing unverified.
const STAMP_DISAGREEMENT_BOUND_NS: u64 = 1_000_000;
const BUCKET_NS: i64 = 1_000_000_000;

/// Lower envelope of `receipt − callback` read on one clock. On the clock
/// cpal stamps with, each value is the trigger instant plus that block's
/// status-to-receipt latency, which is never negative: the minimum is the
/// trigger estimate, and per-second floors stay level apart from latency
/// steps. On the other clock the floors also drift at the slew between the
/// two. The trigger estimate takes the minimum over pairs of consecutive
/// blocks, so one bogus stamp cannot move it.
#[derive(Clone, Copy, Debug)]
struct Envelope {
    trigger: i64,
    last: i64,
    floor: i64,
    last_floor: Option<i64>,
    /// Latency steps taken out of the floors so far.
    steps: i64,
    /// Lowest and highest step-free floor, not counting the stream's first
    /// (partial) second.
    levels: Option<(i64, i64)>,
}

impl Envelope {
    fn new(value: i64) -> Self {
        Self { trigger: value, last: value, floor: value, last_floor: None, steps: 0, levels: None }
    }

    fn observe(&mut self, value: i64) {
        self.trigger = self.trigger.min(value.max(self.last));
        self.last = value;
        self.floor = self.floor.min(value);
    }

    /// The closing second's floor change.
    fn change(&self) -> Option<i64> {
        self.last_floor.map(|last| self.floor - last)
    }

    fn close_bucket(&mut self, counted: bool, step: bool, next: i64) {
        if step {
            self.steps += self.change().unwrap_or(0);
        }
        if counted {
            let level = self.floor - self.steps;
            self.levels = Some(self.levels.map_or((level, level), |(low, high)| (low.min(level), high.max(level))));
        }
        self.last_floor = Some(self.floor);
        self.floor = next;
    }

    fn range(&self) -> Option<i64> {
        self.levels.map(|(low, high)| high - low)
    }
}

#[derive(Clone, Copy, Debug)]
struct StreamStamps {
    raw: Envelope,
    mono: Envelope,
    bucket: i64,
    buckets: u32,
    last_callback_ns: i64,
}

/// Recovers each block's capture instant on `Instant` (CLOCK_MONOTONIC)
/// from cpal's stamps. cpal reports `callback = htstamp − trigger` and
/// `capture = callback − delay` on its timestamp clock, which is
/// MONOTONIC_RAW or MONOTONIC (cpal does not say) on the hardware path and
/// wakeup time on MONOTONIC on the fallback path. The status read precedes
/// receipt, so `receipt − callback` read on the stamp clock bounds the
/// trigger from above; its minimum is the trigger estimate, and capture is
/// that plus `capture`, whatever the receipt latency. RAW capture instants
/// move to MONOTONIC by the paired reads at receipt. The stamp clock is
/// inferred from which clock's envelope stays level; until one is singled
/// out the mapping uses RAW, which agrees with MONOTONIC to within the
/// margin. Runs in the device callback: no allocation, locks or syscalls.
pub(crate) struct StampMapper {
    origin: Instant,
    stream: Option<StreamStamps>,
    clock: PcmStampClock,
    /// The clock the mapping runs on: the last one singled out, else RAW.
    mapped_on_mono: bool,
    /// Distance between the RAW and MONOTONIC candidate mappings at the
    /// last block.
    disagreement_ns: u64,
}

impl StampMapper {
    pub(crate) fn new(origin: Instant) -> Self {
        Self {
            origin,
            stream: None,
            clock: PcmStampClock::Ambiguous,
            mapped_on_mono: false,
            disagreement_ns: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn clock(&self) -> PcmStampClock {
        self.clock
    }

    /// The inferred stamp clock, and whether timing is unverified: the
    /// clock is ambiguous and its candidate mappings disagree by more than
    /// `STAMP_DISAGREEMENT_BOUND_NS`.
    pub(crate) fn state(&self) -> PcmStampState {
        PcmStampState {
            clock: self.clock,
            unverified: self.clock == PcmStampClock::Ambiguous
                && self.disagreement_ns > STAMP_DISAGREEMENT_BOUND_NS,
        }
    }

    /// The block's capture instant, or `None` (counted as loss) when capture
    /// is after callback, the delay exceeds `MAX_CAPTURE_DELAY`, the stamps
    /// are unrepresentable, `callback` moved backward (cpal re-triggered the
    /// stream, so frames were lost and the trigger estimate restarts), or
    /// the mapping moves to the other clock while the two disagree by more
    /// than `STAMP_DISAGREEMENT_BOUND_NS`.
    /// `receipt_raw_ns` is CLOCK_MONOTONIC_RAW read just before `receipt`.
    pub(crate) fn map(
        &mut self,
        timestamp: cpal::InputStreamTimestamp,
        receipt: Instant,
        receipt_raw_ns: Option<i64>,
    ) -> Option<Instant> {
        let delay = timestamp.callback.duration_since(&timestamp.capture)?;
        if delay > MAX_CAPTURE_DELAY {
            return None;
        }
        let since_zero = timestamp.callback.duration_since(&cpal::StreamInstant::new(0, 0))?;
        let callback_ns = i64::try_from(since_zero.as_nanos()).ok()?;
        let mono_ns = i64::try_from(receipt.checked_duration_since(self.origin)?.as_nanos()).ok()?;
        let raw_ns = receipt_raw_ns.unwrap_or(mono_ns);
        let raw = raw_ns.checked_sub(callback_ns)?;
        let mono = mono_ns - callback_ns;
        let bucket = mono_ns / BUCKET_NS;
        let was_on_mono = self.mapped_on_mono;
        let stream = match &mut self.stream {
            Some(stream) if callback_ns >= stream.last_callback_ns => {
                stream.last_callback_ns = callback_ns;
                if bucket != stream.bucket {
                    let counted = stream.buckets > 0;
                    let step = matches!(
                        (stream.raw.change(), stream.mono.change()),
                        (Some(raw), Some(mono)) if raw.abs().min(mono.abs()) > LATENCY_STEP_NS
                    );
                    stream.raw.close_bucket(counted, step, raw);
                    stream.mono.close_bucket(counted, step, mono);
                    stream.bucket = bucket;
                    stream.buckets += 1;
                    if let (Some(raw_range), Some(mono_range)) = (stream.raw.range(), stream.mono.range()) {
                        self.clock = if mono_range > 2 * raw_range + STAMP_CLOCK_MARGIN_NS {
                            PcmStampClock::MonotonicRaw
                        } else if raw_range > 2 * mono_range + STAMP_CLOCK_MARGIN_NS {
                            PcmStampClock::MonotonicOrFallback
                        } else {
                            PcmStampClock::Ambiguous
                        };
                        match self.clock {
                            PcmStampClock::MonotonicRaw => self.mapped_on_mono = false,
                            PcmStampClock::MonotonicOrFallback => self.mapped_on_mono = true,
                            PcmStampClock::Ambiguous => {}
                        }
                    }
                }
                stream.raw.observe(raw);
                stream.mono.observe(mono);
                stream
            }
            restarted => {
                let fresh = restarted.is_none();
                *restarted = Some(StreamStamps {
                    raw: Envelope::new(raw),
                    mono: Envelope::new(mono),
                    bucket,
                    buckets: 0,
                    last_callback_ns: callback_ns,
                });
                if !fresh {
                    return None;
                }
                restarted.as_mut()?
            }
        };
        let capture_ns = callback_ns - i64::try_from(delay.as_nanos()).ok()?;
        let on_raw = stream.raw.trigger + capture_ns + (mono_ns - raw_ns);
        let on_mono = stream.mono.trigger + capture_ns;
        self.disagreement_ns = on_raw.abs_diff(on_mono);
        if self.mapped_on_mono != was_on_mono && self.disagreement_ns > STAMP_DISAGREEMENT_BOUND_NS {
            return None;
        }
        let at_ns = if self.mapped_on_mono { on_mono } else { on_raw };
        if at_ns >= 0 {
            self.origin.checked_add(Duration::from_nanos(at_ns as u64))
        } else {
            self.origin.checked_sub(Duration::from_nanos(at_ns.unsigned_abs()))
        }
    }
}

/// CLOCK_MONOTONIC_RAW in nanoseconds. Like `Instant::now()` this relies on
/// the libc serving it from the vDSO, with no allocation or syscall.
#[cfg(target_os = "linux")]
#[allow(clippy::useless_conversion)] // `time_t` is 32-bit on some targets
fn monotonic_raw_ns() -> Option<i64> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // Safety: `ts` is a valid out-pointer for the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) } != 0 {
        return None;
    }
    i64::from(ts.tv_sec)
        .checked_mul(1_000_000_000)?
        .checked_add(i64::from(ts.tv_nsec))
}

#[cfg(not(target_os = "linux"))]
fn monotonic_raw_ns() -> Option<i64> {
    None
}

pub(crate) struct PcmInputHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    /// While the open runs: its result channel and when it started.
    opening: Option<(std::sync::mpsc::Receiver<Result<(), String>>, Instant)>,
    /// The open failed; repeated polls keep saying so.
    failed: Option<String>,
    /// Told to stop without being joined: its thread may still be inside an
    /// ALSA open. `finished` reports when it has really exited.
    detached: bool,
}

/// Where an input's open stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenState {
    Opening,
    Open,
    Failed(String),
}

impl PcmInputHandle {
    /// The worker has exited: the stream errored and capture stopped.
    pub(crate) fn finished(&self) -> bool {
        self.join.as_ref().is_none_or(|join| join.is_finished())
    }

    /// Poll the open without blocking. An open still running after
    /// [`OPEN_TIMEOUT`] fails; its thread is told to stop and left to exit
    /// when ALSA returns, releasing the device and the watch.
    pub(crate) fn open_state(&mut self, now: Instant) -> OpenState {
        if let Some(error) = &self.failed { return OpenState::Failed(error.clone()) }
        let Some((rx, started)) = &self.opening else { return OpenState::Open };
        let state = match rx.try_recv() {
            Ok(Ok(())) => OpenState::Open,
            Ok(Err(error)) => OpenState::Failed(error),
            Err(std::sync::mpsc::TryRecvError::Empty) if now.saturating_duration_since(*started) >= OPEN_TIMEOUT => {
                OpenState::Failed(format!("did not open within {} s", OPEN_TIMEOUT.as_secs()))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return OpenState::Opening,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => OpenState::Failed("the input worker exited while opening".into()),
        };
        self.opening = None;
        if let OpenState::Failed(error) = &state {
            self.failed = Some(error.clone());
            self.detach();
        }
        state
    }

    /// Stop without waiting: for a worker that may be blocked in an open.
    fn detach(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.detached = true;
    }

    pub(crate) fn shutdown(&mut self) {
        if self.opening.take().is_some() || self.detached {
            // An open may be blocked in ALSA; joining would block with it.
            // The join handle stays so `finished` can tell when it exits.
            self.detach();
            return;
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for PcmInputHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn finish_stopped_capture(
    store: &mut PcmHistoryStore,
    address: &str,
    now: Instant,
    error: Option<String>,
    record_loss: bool,
) {
    if record_loss {
        store.mark_loss_with_frames(address, now, 0);
    }
    store.watch_stopped(address, now, error);
}

/// How long an open may take before the supervisor gives up on it. A USB
/// device that is half-enumerated can hold ALSA's open for seconds.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Start opening the input with cpal id `name` on its own owner thread,
/// retained under `address`, and return at once; poll
/// [`PcmInputHandle::open_state`]. Readiness is reported only after the watch
/// is registered and the stream is playing.
pub(crate) fn spawn_music_input(
    address: String,
    name: String,
    rate: u32,
    clock: KernelClockHandle,
    pcm: Arc<Mutex<PcmHistoryStore>>,
) -> Result<PcmInputHandle, String> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let join = std::thread::Builder::new()
        .name("kaijutsu-pcm-in".into())
        .spawn(move || {
            let opened = match open_named_input(&name, rate) {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            if worker_stop.load(Ordering::Relaxed) {
                return;
            }
            let format = opened.format;
            let parts = match PcmCaptureQueue::split(format) {
                Ok(parts) => parts,
                Err(error) => {
                    let _ = ready_tx.send(Err(format!("music input '{name}': {error}")));
                    return;
                }
            };
            let PcmCaptureParts { producer, consumer, error } = parts;
            {
                let mut store = pcm.lock().expect("PCM observation lock poisoned");
                if let Err(error) = store.watch_started(&address, format, Instant::now()) {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            }
            let limits = pcm.lock().expect("PCM observation lock poisoned").limits();
            tracing::info!(
                source = %address,
                name = %name,
                format = ?format,
                retention_seconds = limits.retention.as_secs(),
                source_bytes = limits.source_bytes,
                artifact_max_bytes = limits.artifact_bytes,
                "music input opened for bounded RAM capture; published only by explicit kj audio keep, no automatic uploads"
            );
            let local_origin = Instant::now();
            let epoch_origin_ns = clock.now_ns();
            let mut stamps = StampMapper::new(local_origin);
            // The callback holds only copy state and the preallocated queue;
            // locks, allocations, formatting and I/O stay on this worker.
            let mut callback_producer = producer;
            let callback_format = format;
            let mut frame_cursor = 0u64;
            let data_callback = move |data: &cpal::Data, info: &cpal::InputCallbackInfo| {
                let bytes = data.bytes();
                let frame_bytes = callback_format.frame_bytes();
                let frames = (bytes.len() / frame_bytes) as u64;
                // RAW first: a preemption between the reads can only make
                // this block's mapped time late, which the store holds.
                let receipt_raw_ns = monotonic_raw_ns();
                let receipt = Instant::now();
                let Some(observed_at) = stamps.map(info.timestamp(), receipt, receipt_raw_ns) else {
                    callback_producer.record_drop(frames);
                    frame_cursor = frame_cursor.saturating_add(frames);
                    return;
                };
                let elapsed = observed_at.saturating_duration_since(local_origin);
                let epoch_ns = epoch_origin_ns.saturating_add(elapsed.as_nanos() as u64);
                let _ = callback_producer.push_block(
                    frame_cursor,
                    observed_at,
                    epoch_ns,
                    stamps.state(),
                    bytes,
                );
                frame_cursor = frame_cursor.saturating_add(frames);
            };
            // cpal calls this once per failed poll: count, keep the first, and
            // leave formatting and logging to the owner below.
            let stream_errors = Arc::new(ErrorTally::<cpal::StreamError>::new());
            let callback_errors = stream_errors.clone();
            let error_callback = move |error_value: cpal::StreamError| {
                callback_errors.record(error_value);
                error.signal_error();
            };
            let stream = match opened.device.build_input_stream_raw(
                &opened.config,
                opened.sample_format,
                data_callback,
                error_callback,
                None,
            ) {
                Ok(stream) => stream,
                Err(error) => {
                    let message = format!("cannot open music input '{name}': {error}");
                    let mut store = pcm.lock().expect("PCM observation lock poisoned");
                    store.watch_stopped(&address, Instant::now(), Some(message.clone()));
                    let _ = ready_tx.send(Err(message));
                    return;
                }
            };
            if let Err(error) = stream.play() {
                let message = format!("cannot start music input '{name}': {error}");
                let mut store = pcm.lock().expect("PCM observation lock poisoned");
                store.watch_stopped(&address, Instant::now(), Some(message.clone()));
                let _ = ready_tx.send(Err(message));
                return;
            }
            // The open may have outlasted OPEN_TIMEOUT: the caller has gone,
            // so release the device and the watch rather than hold either.
            if worker_stop.load(Ordering::Relaxed) || ready_tx.send(Ok(())).is_err() {
                drop(stream);
                let mut store = pcm.lock().expect("PCM observation lock poisoned");
                store.watch_stopped(&address, Instant::now(), Some("open outlasted its timeout".into()));
                return;
            }
            pcm.lock()
                .expect("PCM observation lock poisoned")
                .note_stream_playing(&address, Instant::now());
            let mut consumer = consumer;
            let mut drainer = QueueDrainer::new(address.clone(), format);
            let mut stop_error: Option<String> = None;
            let mut health = HealthWatch::new(address.clone());
            while !worker_stop.load(Ordering::Relaxed) {
                {
                    let mut store = pcm.lock().expect("PCM observation lock poisoned");
                    let now = Instant::now();
                    drainer.drain(&mut consumer, &mut store, now);
                    health.observe(&store, now);
                }
                if consumer.has_error() {
                    let now = Instant::now();
                    let mut store = pcm.lock().expect("PCM observation lock poisoned");
                    drainer.drain(&mut consumer, &mut store, now);
                    let errors = stream_errors.count();
                    let cause = stream_errors
                        .take_first()
                        .map_or_else(|| "unknown error".to_string(), |first| first.to_string());
                    let error = format!("music input stream reported an error; capture stopped: {cause}");
                    finish_stopped_capture(&mut store, &address, now, Some(error.clone()), true);
                    stop_error = Some(error);
                    tracing::warn!(source = %address, errors, "music input stream error; capture stopped: {cause}");
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(stream);
            let now = Instant::now();
            let mut store = pcm.lock().expect("PCM observation lock poisoned");
            drainer.drain(&mut consumer, &mut store, now);
            finish_stopped_capture(&mut store, &address, now, stop_error, false);
        })
        .map_err(|error| error.to_string())?;
    Ok(PcmInputHandle {
        stop,
        join: Some(join),
        opening: Some((ready_rx, Instant::now())),
        failed: None,
        detached: false,
    })
}

#[cfg(test)]
mod handle_tests {
    use super::*;

    #[test]
    fn a_timed_out_open_stays_failed_and_detached() {
        let (_tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        // A thread stuck in its open until told to stop.
        let join = std::thread::spawn(move || while !worker_stop.load(Ordering::Relaxed) { std::thread::sleep(Duration::from_millis(1)) });
        let started = Instant::now();
        let mut handle = PcmInputHandle { stop: stop.clone(), join: Some(join), opening: Some((rx, started)), failed: None, detached: false };
        assert_eq!(handle.open_state(started), OpenState::Opening);
        let later = started + OPEN_TIMEOUT;
        assert!(matches!(handle.open_state(later), OpenState::Failed(_)));
        assert!(matches!(handle.open_state(later), OpenState::Failed(_)), "a second poll must not read as open");
        assert!(stop.load(Ordering::Relaxed), "the stuck thread is told to stop");
        handle.shutdown(); // never joins a detached thread
        let give_up = Instant::now() + Duration::from_secs(2);
        while !handle.finished() { assert!(Instant::now() < give_up); std::thread::sleep(Duration::from_millis(1)); }
    }
}

#[cfg(target_os = "linux")]
mod alsa_params;
#[cfg(target_os = "linux")]
mod alsa_status;
#[cfg(target_os = "linux")]
mod reader;
#[cfg(all(test, target_os = "linux"))]
mod reader_tests;
#[cfg(all(test, target_os = "linux"))]
mod clock_tests;
#[cfg(test)]
mod health_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pcm_history::PcmHistoryLimits;

    const AMB: PcmStampState = PcmStampState { clock: PcmStampClock::Ambiguous, unverified: false };

    fn f32_format(rate: u32) -> PcmFormat {
        PcmFormat {
            sample_rate: rate,
            channels: 1,
            sample_format: PcmSampleFormat::F32,
        }
    }

    fn f32_bytes(samples: &[f32]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect()
    }

    fn split(format: PcmFormat) -> (PcmCaptureProducer, PcmCaptureConsumer, PcmErrorSignal) {
        let parts = PcmCaptureQueue::split(format).unwrap();
        (parts.producer, parts.consumer, parts.error)
    }

    #[test]
    fn exact_device_match_refuses_missing_ambiguity_and_substrings() {
        let entries = vec![
            (Some("alsa:mic".into()), "USB Mic".into()),
            (Some("alsa:synth".into()), "USB Synth".into()),
            (Some("alsa:other".into()), "USB Mic".into()),
        ];
        assert_eq!(match_device(&entries, "alsa:mic").unwrap(), 0);
        assert_eq!(match_device(&entries, "USB Synth").unwrap(), 1);
        assert!(match_device(&entries, "USB").unwrap_err().contains("not found"));
        assert!(match_device(&entries, "usb synth").unwrap_err().contains("not found"));
        let ambiguous = match_device(&entries, "USB Mic").unwrap_err();
        assert!(ambiguous.contains("ambiguous") && ambiguous.contains("alsa:mic"));
        assert!(match_device(&[], "anything").is_err());
    }

    #[test]
    fn fake_queue_drains_into_history_and_keeps_eight_seconds_across_wrap() {
        let rate = 8_000u32;
        let format = f32_format(rate);
        let (mut producer, mut consumer, _error) = split(format);
        let mut store = PcmHistoryStore::new(PcmHistoryLimits {
            source_bytes: 10 * rate as usize * 4 + 4096,
            ..PcmHistoryLimits::default()
        })
        .unwrap();
        let base = Instant::now() - Duration::from_secs(13);
        let generation = store
            .watch_started("pcm:test", format, base)
            .unwrap();
        let mut drainer = QueueDrainer::new("pcm:test".into(), format);
        let total_seconds = 12u64;
        let total_frames = total_seconds * u64::from(rate);
        let block = 400usize;
        let mut frame = 0u64;
        while frame < total_frames {
            let frames = block.min((total_frames - frame) as usize);
            let mut samples = vec![0.0f32; frames];
            for second in 0..total_seconds {
                let impulse = second * u64::from(rate) + 50;
                if impulse >= frame && impulse < frame + frames as u64 {
                    samples[(impulse - frame) as usize] = (second + 1) as f32 / 16.0;
                }
            }
            let observed = base + Duration::from_nanos(
                (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64,
            );
            let epoch_ns = 1_700_000_000_000_000_000u64
                + (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64;
            assert!(producer.push_block(frame, observed, epoch_ns, AMB, &f32_bytes(&samples)));
            frame += frames as u64;
            if frame.is_multiple_of(3200) {
                drainer.drain(&mut consumer, &mut store, observed);
            }
        }
        drainer.drain(&mut consumer, &mut store, base + Duration::from_secs(total_seconds));
        let head = store.head("pcm:test").unwrap();
        let snapshot = store.keep("pcm:test", generation, 8.0, head.at).unwrap();
        assert_eq!(snapshot.window.frames(), 8 * u64::from(rate));
        let PcmSamples::F32(samples) = &snapshot.window.samples else {
            panic!("expected f32 samples");
        };
        let start = snapshot.window.start_frame;
        for second in 4..total_seconds {
            let relative = (second * u64::from(rate) + 50 - start) as usize;
            assert_eq!(samples[relative], (second + 1) as f32 / 16.0);
        }
        let status = store.inventory(head.at).remove(0);
        assert!(status.covered_seconds >= 8.0);
        assert_eq!(status.lost, 0);
        assert_eq!(status.gaps, 0);
        assert_eq!(consumer.dropped_snapshot(), (0, 0));
    }

    #[test]
    fn queue_overflow_and_errors_are_explicit_loss() {
        let format = f32_format(8_000);
        let (mut producer, mut consumer, error_signal) = split(format);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        let generation = store
            .watch_started("pcm:test", format, base)
            .unwrap();
        let mut drainer = QueueDrainer::new("pcm:test".into(), format);
        let block = f32_bytes(&vec![0.25f32; 100]);
        for index in 0..QUEUE_SLOTS {
            assert!(producer.push_block(index as u64 * 100, base, 1_000 + index as u64, AMB, &block));
        }
        assert!(!producer.push_block(QUEUE_SLOTS as u64 * 100, base, 9_999, AMB, &block));
        assert_eq!(consumer.dropped_snapshot(), (1, 100));
        let dropped_at = base + Duration::from_millis(10);
        drainer.drain(&mut consumer, &mut store, dropped_at);
        assert!(store.head("pcm:test").is_none(), "tail loss must leave the head invalidated");
        let status = store.inventory(dropped_at).remove(0);
        assert!(status.lost >= 1);
        assert!(status.gaps >= 1);
        assert!(status.lost_frames >= 100);
        // A post-loss block advances the live head; the crossing window fails.
        let after = QUEUE_SLOTS as u64 * 100 + 100;
        assert!(producer.push_block(after, dropped_at, 2_000, AMB, &block));
        drainer.drain(&mut consumer, &mut store, dropped_at);
        let error = store
            .keep("pcm:test", generation, 0.2, dropped_at)
            .unwrap_err();
        assert!(error.contains("gap") || error.contains("incomplete coverage"), "{error}");

        // Oversized and misaligned blocks are dropped, never allocated.
        let huge = vec![0u8; SLOT_BYTES + 4];
        assert!(!producer.push_block(after + 100, dropped_at, 3_000, AMB, &huge));
        let odd = vec![0u8; 3];
        assert!(!producer.push_block(after + 100, dropped_at, 3_000, AMB, &odd));
        assert!(consumer.dropped_snapshot().0 >= 3);

        assert!(!consumer.has_error());
        error_signal.signal_error();
        assert!(consumer.has_error());
    }

    #[test]
    fn tail_queue_overflow_invalidates_head_even_without_a_post_loss_block() {
        let rate = 8_000u32;
        let format = f32_format(rate);
        let (mut producer, mut consumer, _error) = split(format);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:tail", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:tail".into(), format);
        let block_frames = 36usize; // QUEUE_SLOTS of them span 1.2 s, inside the store's future bound
        let block = f32_bytes(&vec![0.25f32; block_frames]);
        let mut frame = 0u64;
        for _ in 0..QUEUE_SLOTS {
            let observed = base + Duration::from_nanos(
                (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64
            );
            assert!(producer.push_block(frame, observed, 1_000 + frame, AMB, &block));
            frame += block_frames as u64;
        }
        assert!(!producer.push_block(frame, base + Duration::from_secs(2), 9_999, AMB, &block));
        drainer.drain(&mut consumer, &mut store, base + Duration::from_secs(2));
        let status = store.inventory(base + Duration::from_secs(2))[0].clone();
        assert!(status.lost_frames >= block_frames as u64, "lost frames must be visible: {status:?}");
        assert!(store.head("pcm:tail").is_none(), "tail loss must invalidate the head");
        let error = store
            .keep("pcm:tail", generation, 1.0, base + Duration::from_secs(2))
            .unwrap_err();
        assert!(error.contains("read head") || error.contains("gap") || error.contains("incomplete"), "{error}");
    }

    #[test]
    fn tail_counter_race_after_empty_refill_and_overflow_does_not_resurrect_or_double_count() {
        let rate = 8_000u32;
        let format = f32_format(rate);
        let (mut producer, mut consumer, _error) = split(format);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:race", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:race".into(), format);
        let block_frames = 36usize; // as above: the whole queue stays within 1.2 s
        let block = f32_bytes(&vec![0.25f32; block_frames]);
        let mut frame = 0u64;
        // Drain observes empty; at that exact barrier the producer refills all
        // 16 slots and drops the 17th block.
        drainer.drain_with_hook(&mut consumer, &mut store, base, || {
            for _ in 0..QUEUE_SLOTS {
                let observed = base + Duration::from_nanos(
                    (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64
                );
                assert!(producer.push_block(frame, observed, 1_000 + frame, AMB, &block));
                frame += block_frames as u64;
            }
            assert!(!producer.push_block(frame, base + Duration::from_secs(2), 9_999, AMB, &block));
        });
        // The race drain must not apply a tail drop while refilled blocks are
        // still queued; the next drain consumes them, then applies the drop.
        assert_eq!(store.inventory(base)[0].lost_frames, 0);
        let now = base + Duration::from_secs(2);
        drainer.drain(&mut consumer, &mut store, now);
        assert!(store.head("pcm:race").is_none(), "tail loss must invalidate the head");
        let status = store.inventory(now)[0].clone();
        assert_eq!(status.lost_frames, block_frames as u64);
        assert_eq!(status.lost, 1);
        assert_eq!(status.gaps, 1);
        assert!(store.keep("pcm:race", generation, 1.0, now).is_err());
        // A post-loss block jumps by the known dropped frames; the pending
        // count prevents double-counting while coverage starts after the gap.
        let after = frame + block_frames as u64;
        let observed_after = now + Duration::from_nanos(
            (block_frames as u128 * 1_000_000_000 / u128::from(rate)) as u64
        );
        assert!(producer.push_block(after, observed_after, 2_000, AMB, &block));
        drainer.drain(&mut consumer, &mut store, observed_after);
        let head = store.head("pcm:race").expect("post-loss block advances the head");
        assert_eq!(head.frame, after + block_frames as u64);
        let status = store.inventory(observed_after)[0].clone();
        assert_eq!(status.lost_frames, block_frames as u64, "known lost frames must not double count");
        assert_eq!(status.gaps, 1);
    }

    fn stamp(callback_ms: i64, capture_ms: i64) -> cpal::InputStreamTimestamp {
        let at = |ms: i64| cpal::StreamInstant::new(ms.div_euclid(1_000), (ms.rem_euclid(1_000) * 1_000_000) as u32);
        cpal::InputStreamTimestamp { callback: at(callback_ms), capture: at(capture_ms) }
    }

    #[test]
    fn stamp_mapper_takes_capture_from_the_stamp_not_the_receipt() {
        // Trigger at origin + 1 s; RAW is MONOTONIC plus a constant.
        let origin = Instant::now();
        let trigger = origin + Duration::from_secs(1);
        let raw = |at: Instant| Some(7_000_000_000 + at.duration_since(origin).as_nanos() as i64);
        let mut mapper = StampMapper::new(origin);
        let receipt = trigger + Duration::from_millis(10_500) + Duration::from_micros(200);
        let first = mapper.map(stamp(10_500, 10_480), receipt, raw(receipt)).unwrap();
        assert_eq!(first, trigger + Duration::from_millis(10_480) + Duration::from_micros(200));
        // 3 ms of receipt latency after the status read does not move it.
        let receipt = trigger + Duration::from_millis(10_540 + 3);
        let second = mapper.map(stamp(10_540, 10_520), receipt, raw(receipt)).unwrap();
        assert_eq!(second.duration_since(first), Duration::from_millis(40));
        // Two consecutive blocks received with less latency than any before
        // lower the trigger estimate; one alone does not.
        let receipt = trigger + Duration::from_millis(10_580);
        let third = mapper.map(stamp(10_580, 10_560), receipt, raw(receipt)).unwrap();
        assert_eq!(third, trigger + Duration::from_millis(10_560) + Duration::from_micros(200));
        let receipt = trigger + Duration::from_millis(10_600);
        let fourth = mapper.map(stamp(10_600, 10_580), receipt, raw(receipt)).unwrap();
        assert_eq!(fourth, trigger + Duration::from_millis(10_580));
        assert_eq!(mapper.clock(), PcmStampClock::Ambiguous);
        // Inverted and implausible delays are loss.
        assert!(mapper.map(stamp(10_620, 10_640), receipt, raw(receipt)).is_none());
        assert!(mapper.map(stamp(12_000, 10_500), receipt, raw(receipt)).is_none());
        // `callback` moving backward means cpal re-triggered the stream:
        // loss, and the estimate restarts from the new trigger.
        let retrigger = trigger + Duration::from_millis(20_000);
        let receipt = retrigger + Duration::from_millis(21);
        assert!(mapper.map(stamp(21, 1), receipt, raw(receipt)).is_none());
        let receipt = retrigger + Duration::from_millis(42);
        let after = mapper.map(stamp(42, 22), receipt, raw(receipt)).unwrap();
        assert_eq!(after, retrigger + Duration::from_millis(22));
        // Without a RAW reading the mapping runs on MONOTONIC alone.
        let mut mono_only = StampMapper::new(origin);
        let receipt = trigger + Duration::from_millis(10_500);
        assert_eq!(mono_only.map(stamp(10_500, 10_480), receipt, None), Some(trigger + Duration::from_millis(10_480)));
    }

    #[test]
    fn the_drainer_carries_stamp_state_to_inventory_and_keep() {
        let format = f32_format(8_000);
        let (mut producer, mut consumer, _error) = split(format);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:stamp", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:stamp".into(), format);
        let block = f32_bytes(&vec![0.0f32; 800]);
        let raw = PcmStampState { clock: PcmStampClock::MonotonicRaw, unverified: false };
        for index in 0..10u64 {
            let at = base + Duration::from_millis(100 * index);
            assert!(producer.push_block(index * 800, at, 1_000 + index, raw, &block));
        }
        drainer.drain(&mut consumer, &mut store, base + Duration::from_secs(1));
        let head = store.head("pcm:stamp").unwrap();
        assert_eq!(store.inventory(head.at)[0].stamp_clock, PcmStampClock::MonotonicRaw);
        assert!(store.keep("pcm:stamp", generation, 0.5, head.at).is_ok());
        let unverified = PcmStampState { clock: PcmStampClock::Ambiguous, unverified: true };
        assert!(producer.push_block(8_000, base + Duration::from_secs(1), 2_000, unverified, &block));
        drainer.drain(&mut consumer, &mut store, base + Duration::from_secs(1));
        let head = store.head("pcm:stamp").unwrap();
        let status = store.inventory(head.at)[0].clone();
        assert_eq!(status.stamp_clock, PcmStampClock::Ambiguous);
        assert!(status.error.as_deref().is_some_and(|error| error.contains("ambiguous")), "{status:?}");
        let refused = store.keep("pcm:stamp", generation, 0.5, head.at).unwrap_err();
        assert!(refused.contains("ambiguous"), "{refused}");
        // A stopped watch does not keep reporting the stream's stamp state.
        store.watch_stopped("pcm:stamp", head.at, None);
        let status = store.inventory(head.at)[0].clone();
        assert_eq!(status.stamp_clock, PcmStampClock::Ambiguous);
        assert!(status.error.is_none(), "{status:?}");
    }

    #[test]
    fn zero_frame_drop_and_counter_wrap_still_invalidate_head() {
        let rate = 8_000u32;
        let format = f32_format(rate);
        let (mut producer, mut consumer, _error) = split(format);
        let base = Instant::now() - Duration::from_secs(2);
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:wrap", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:wrap".into(), format);
        let block = f32_bytes(&vec![0.25f32; 800]);
        assert!(producer.push_block(0, base, 1_000, AMB, &block));
        drainer.drain(&mut consumer, &mut store, base);
        assert_eq!(store.head("pcm:wrap").unwrap().frame, 800);

        // Near the old 24-bit block cap, a zero-frame drop must still be seen.
        producer.seed_dropped_for_test((1 << 24) - 1, 100);
        drainer.last_dropped_blocks = (1 << 24) - 1;
        drainer.last_dropped_frames = 100;
        assert!(!producer.push_block(800, base, 2_000, AMB, &[]));
        assert_eq!(consumer.dropped_snapshot(), (1 << 24, 100));
        drainer.drain(&mut consumer, &mut store, base);
        assert!(store.head("pcm:wrap").is_none());
        let status = store.inventory(base)[0].clone();
        assert!(status.lost >= 1);
        assert!(status.gaps >= 1);

        // Restore a valid head, then wrap at u64::MAX with a nonzero-frame drop.
        // Frame 800 was captured when the first block ended.
        assert!(producer.push_block(800, base + Duration::from_millis(100), 3_000, AMB, &block));
        drainer.drain(&mut consumer, &mut store, base);
        assert_eq!(store.head("pcm:wrap").unwrap().frame, 1_600);
        producer.seed_dropped_for_test(u64::MAX, 5_000);
        drainer.last_dropped_blocks = u64::MAX;
        drainer.last_dropped_frames = 5_000;
        assert!(!producer.push_block(0, base, 4_000, AMB, &[]));
        producer.record_drop(600);
        assert_eq!(consumer.dropped_snapshot(), (1, 5_600));
        drainer.drain(&mut consumer, &mut store, base);
        assert!(store.head("pcm:wrap").is_none());
        let status = store.inventory(base)[0].clone();
        assert!(status.lost >= 2);
        assert_eq!(status.lost_frames, 600);
    }

    #[test]
    fn stopped_capture_preserves_error_and_loss_count() {
        let format = f32_format(8_000);
        let base = Instant::now() - Duration::from_secs(1);
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:err", format, base).unwrap();
        store
            .ingest_block("pcm:err", 0, 1_000, base, PcmSamples::F32(vec![0.0; 800]))
            .unwrap();
        let stop_error = Some("stream error".to_string());
        finish_stopped_capture(
            &mut store,
            "pcm:err",
            base + Duration::from_millis(5),
            stop_error.clone(),
            true,
        );
        finish_stopped_capture(
            &mut store,
            "pcm:err",
            base + Duration::from_millis(6),
            stop_error,
            false,
        );
        let status = store.inventory(base + Duration::from_millis(10)).remove(0);
        assert_eq!(status.error.as_deref(), Some("stream error"));
        assert!(!status.listening);
        assert!(status.lost >= 1);
        assert!(status.gaps >= 1);
    }

    #[test]
    fn i16_and_f32_decode_preserve_samples() {
        let i16_format = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: PcmSampleFormat::I16,
        };
        let i16_raw: Vec<u8> = [1i16, -2, 32767, -32768]
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        assert_eq!(
            decode_samples(i16_format, &i16_raw).unwrap(),
            PcmSamples::I16(vec![1, -2, 32767, -32768])
        );
        let f32_format = f32_format(48_000);
        assert_eq!(
            decode_samples(f32_format, &f32_bytes(&[0.5, -0.25])).unwrap(),
            PcmSamples::F32(vec![0.5, -0.25])
        );
        assert!(decode_samples(f32_format, &[0u8; 3]).is_err());
    }
}
