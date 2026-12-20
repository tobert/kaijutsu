//! Opt-in named PCM input capture for music.
//!
//! No input is opened unless the operator names one on the daemon command
//! line. The RT reader thread (`reader`) copies raw bytes from ALSA into a
//! preallocated bounded SPSC queue; all locks, allocation, history mutation
//! and I/O happen on the owner worker thread (`capture`).

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples};
use kaijutsu_client::KernelClockHandle;

use crate::log_gate::{RateGate, REPEAT_INTERVAL};
use crate::pcm_history::{PcmHistoryStore, PcmSourceState};

/// One queued block. 256 slots of 8 KiB bound capture RAM to 2 MiB per input
/// before the history budget, and give the drainer about 1.3 s of slack at 5
/// ms blocks; a larger or late block is dropped and counted as loss rather
/// than growing memory or blocking the reader. A slot holds 1024 frames of
/// f32 stereo or 256 of 8 channels; the reader splits larger reads.
pub(crate) const QUEUE_SLOTS: usize = 256;
pub(crate) const SLOT_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct PcmBlockMeta {
    pub len_bytes: usize,
    pub start_frame: u64,
    pub observed_at: Instant,
    pub epoch_ns: u64,
    /// The producer's loss counters when this block was queued: losses
    /// between the previous block and this one are the difference.
    pub dropped_before: DropSnapshot,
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
    /// Losses whose size could not be estimated at all.
    unknown: AtomicU64,
}

/// One consistent read of the producer's loss counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DropSnapshot {
    pub blocks: u64,
    pub frames: u64,
    /// Of `frames`, the part inferred from timestamps after a restart.
    pub estimated: u64,
    /// Losses with no defensible size (a restart no status ever sized).
    pub unknown: u64,
}

impl DropCounters {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            blocks: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            estimated: AtomicU64::new(0),
            unknown: AtomicU64::new(0),
        }
    }

    fn record(&self, frames: u64, estimated: bool) {
        let seq = self.seq.load(Ordering::SeqCst);
        self.seq.store(seq.wrapping_add(1), Ordering::SeqCst);
        let blocks = self.blocks.load(Ordering::Relaxed).wrapping_add(1);
        let total = self.frames.load(Ordering::Relaxed).wrapping_add(frames);
        let guessed = self.estimated.load(Ordering::Relaxed).wrapping_add(if estimated { frames } else { 0 });
        let unsized_loss = self.unknown.load(Ordering::Relaxed).wrapping_add(u64::from(estimated && frames == 0));
        self.blocks.store(blocks, Ordering::SeqCst);
        self.frames.store(total, Ordering::SeqCst);
        self.estimated.store(guessed, Ordering::SeqCst);
        self.unknown.store(unsized_loss, Ordering::SeqCst);
        self.seq.store(seq.wrapping_add(2), Ordering::SeqCst);
    }

    fn snapshot(&self) -> DropSnapshot {
        loop {
            let before = self.seq.load(Ordering::SeqCst);
            if before & 1 != 0 {
                continue;
            }
            let blocks = self.blocks.load(Ordering::SeqCst);
            let frames = self.frames.load(Ordering::SeqCst);
            let estimated = self.estimated.load(Ordering::SeqCst);
            let unknown = self.unknown.load(Ordering::SeqCst);
            let after = self.seq.load(Ordering::SeqCst);
            if before == after {
                return DropSnapshot { blocks, frames, estimated, unknown };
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
}

impl Inner {
    #[cfg(test)]
    fn dropped_snapshot(&self) -> (u64, u64) {
        let seen = self.dropped.snapshot();
        (seen.blocks, seen.frames)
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

pub(crate) struct PcmCaptureParts {
    pub producer: PcmCaptureProducer,
    pub consumer: PcmCaptureConsumer,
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
        });
        Ok(PcmCaptureParts {
            producer: PcmCaptureProducer {
                inner: inner.clone(),
                _not_sync: PhantomData,
            },
            consumer: PcmCaptureConsumer {
                inner,
                _not_sync: PhantomData,
            },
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
        let dropped_before = self.inner.dropped.snapshot();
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
                dropped_before,
            });
        }
        self.inner.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }
}

impl PcmCaptureConsumer {
    /// Blocks, frames and estimated frames lost, read consistently.
    fn dropped_now(&self) -> DropSnapshot {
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

/// Drains a capture queue into the history store without holding any lock
/// during device callback work. One drainer belongs to one watched source.
pub(crate) struct QueueDrainer {
    address: String,
    format: PcmFormat,
    last_dropped: DropSnapshot,
    /// A run of bad blocks logs once per interval, not once per block.
    reject_log: RateGate,
    overrun_log: RateGate,
}

impl QueueDrainer {
    pub(crate) fn new(address: String, format: PcmFormat) -> Self {
        Self {
            address,
            format,
            last_dropped: DropSnapshot::default(),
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
        let mut last = self.last_dropped;
        while let Some(result) = consumer.pop_with(|meta, bytes| {
            decode_samples(self.format, bytes).map(|samples| (meta, samples))
        }) {
            store.note_block_received(&self.address, now);
            match result {
                Ok((meta, samples)) => {
                    if meta.dropped_before.blocks != last.blocks || meta.dropped_before.frames != last.frames {
                        self.apply_loss(store, now, meta.dropped_before, &mut last);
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
        let seen = consumer.dropped_now();
        if (seen.blocks != last.blocks || seen.frames != last.frames) && consumer.is_empty() {
            self.apply_loss(store, now, seen, &mut last);
        }
        self.last_dropped = last;
    }

    /// Mark the loss between `last` and `seen` in the store and say what it
    /// was. Frames the reader counted dropping (a full queue, a refused
    /// block) are a loss; frames it inferred after a restart from the
    /// timestamps are an estimate, and a restart no status could size is
    /// unknown. They are reported apart so a device xrun is never called a
    /// queue overrun.
    fn apply_loss(&mut self, store: &mut PcmHistoryStore, now: Instant, seen: DropSnapshot, last: &mut DropSnapshot) {
        let lost = seen.frames.wrapping_sub(last.frames);
        let estimated = seen.estimated.wrapping_sub(last.estimated);
        let unknown = seen.unknown.wrapping_sub(last.unknown);
        let counted = lost.saturating_sub(estimated);
        let blocks = seen.blocks.wrapping_sub(last.blocks);
        store.mark_loss_counted(&self.address, now, lost, estimated, unknown);
        if let Some(held_back) = self.overrun_log.hit(now) {
            if counted > 0 || (estimated == 0 && unknown == 0) {
                tracing::warn!(
                    source = %self.address,
                    dropped_blocks = blocks,
                    dropped_frames = counted,
                    estimated_frames = estimated,
                    unsized_losses = unknown,
                    held_back,
                    "PCM capture queue overran; retained coverage invalidated"
                );
            } else {
                tracing::warn!(
                    source = %self.address,
                    estimated_frames = estimated,
                    unsized_losses = unknown,
                    held_back,
                    "PCM capture restarted after an xrun or suspend; the frames lost are an estimate from timestamps (unknown if unsized), not a queue overrun; retained coverage invalidated"
                );
            }
        }
        *last = seen;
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
    /// How long `shutdown` waits for the owner to exit before giving up.
    join_deadline: Duration,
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
        let deadline = Instant::now() + self.join_deadline;
        while self.join.as_ref().is_some_and(|join| !join.is_finished()) {
            if Instant::now() >= deadline {
                tracing::error!(
                    "music input worker did not stop within {} ms; it may be stuck in a wedged device. Leaving it running, its card stays busy",
                    self.join_deadline.as_millis()
                );
                self.detached = true;
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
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

/// How long `shutdown` waits for an open input's owner, and so its reader, to
/// exit. A reader blocked inside an ioctl on a wedged device would otherwise
/// block the supervisor forever. After this the worker is left running and
/// reported by `finished() == false`, so the supervisor keeps its card busy
/// until it really exits.
const SHUTDOWN_JOIN_DEADLINE: Duration = Duration::from_secs(2);

/// Start opening the input `endpoint_pcm` (an ALSA PCM name such as
/// `plughw:CARD=1,DEV=0`) at its native `rate` on its own owner thread,
/// retained under `address`, and return at once; poll
/// [`PcmInputHandle::open_state`]. Readiness is reported only after the watch
/// is registered and the RT reader has started the stream. `rt_priority` is
/// the SCHED_RR priority of the reader thread alone (0 leaves it normal).
#[cfg(target_os = "linux")]
pub(crate) fn spawn_music_input(
    address: String,
    pcm_name: String,
    rate: u32,
    clock: KernelClockHandle,
    pcm: Arc<Mutex<PcmHistoryStore>>,
    rt_priority: u8,
) -> Result<PcmInputHandle, String> {
    capture::spawn_capture(address, pcm_name.clone(), clock, pcm, rt_priority, move || {
        alsa_pcm::open_capture(&pcm_name, rate)
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn spawn_music_input(
    _address: String,
    _pcm_name: String,
    _rate: u32,
    _clock: KernelClockHandle,
    _pcm: Arc<Mutex<PcmHistoryStore>>,
    _rt_priority: u8,
) -> Result<PcmInputHandle, String> {
    Err("PCM capture requires Linux".into())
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
        let mut handle = PcmInputHandle { stop: stop.clone(), join: Some(join), opening: Some((rx, started)), failed: None, detached: false, join_deadline: SHUTDOWN_JOIN_DEADLINE };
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
mod alsa_pcm;
#[cfg(target_os = "linux")]
mod alsa_status;
#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod reader;
#[cfg(all(test, target_os = "linux"))]
mod hardware_tests;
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

    fn split(format: PcmFormat) -> (PcmCaptureProducer, PcmCaptureConsumer) {
        let parts = PcmCaptureQueue::split(format).unwrap();
        (parts.producer, parts.consumer)
    }

    #[test]
    fn fake_queue_drains_into_history_and_keeps_eight_seconds_across_wrap() {
        let rate = 8_000u32;
        let format = f32_format(rate);
        let (mut producer, mut consumer) = split(format);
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
            assert!(producer.push_block(frame, observed, epoch_ns, &f32_bytes(&samples)));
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
    fn queue_overflow_is_explicit_loss() {
        let format = f32_format(8_000);
        let (mut producer, mut consumer) = split(format);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        let generation = store
            .watch_started("pcm:test", format, base)
            .unwrap();
        let mut drainer = QueueDrainer::new("pcm:test".into(), format);
        let block = f32_bytes(&vec![0.25f32; 100]);
        for index in 0..QUEUE_SLOTS {
            assert!(producer.push_block(index as u64 * 100, base, 1_000 + index as u64, &block));
        }
        assert!(!producer.push_block(QUEUE_SLOTS as u64 * 100, base, 9_999, &block));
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
        assert!(producer.push_block(after, dropped_at, 2_000, &block));
        drainer.drain(&mut consumer, &mut store, dropped_at);
        let error = store
            .keep("pcm:test", generation, 0.2, dropped_at)
            .unwrap_err();
        assert!(error.contains("gap") || error.contains("incomplete coverage"), "{error}");

        // Oversized and misaligned blocks are dropped, never allocated.
        let huge = vec![0u8; SLOT_BYTES + 4];
        assert!(!producer.push_block(after + 100, dropped_at, 3_000, &huge));
        let odd = vec![0u8; 3];
        assert!(!producer.push_block(after + 100, dropped_at, 3_000, &odd));
        assert!(consumer.dropped_snapshot().0 >= 3);

    }

    #[test]
    fn tail_queue_overflow_invalidates_head_even_without_a_post_loss_block() {
        let rate = 8_000u32;
        let format = f32_format(rate);
        let (mut producer, mut consumer) = split(format);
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
            assert!(producer.push_block(frame, observed, 1_000 + frame, &block));
            frame += block_frames as u64;
        }
        assert!(!producer.push_block(frame, base + Duration::from_secs(2), 9_999, &block));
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
        let (mut producer, mut consumer) = split(format);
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
                assert!(producer.push_block(frame, observed, 1_000 + frame, &block));
                frame += block_frames as u64;
            }
            assert!(!producer.push_block(frame, base + Duration::from_secs(2), 9_999, &block));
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
        assert!(producer.push_block(after, observed_after, 2_000, &block));
        drainer.drain(&mut consumer, &mut store, observed_after);
        let head = store.head("pcm:race").expect("post-loss block advances the head");
        assert_eq!(head.frame, after + block_frames as u64);
        let status = store.inventory(observed_after)[0].clone();
        assert_eq!(status.lost_frames, block_frames as u64, "known lost frames must not double count");
        assert_eq!(status.gaps, 1);
    }

    #[test]
    fn zero_frame_drop_and_counter_wrap_still_invalidate_head() {
        let rate = 8_000u32;
        let format = f32_format(rate);
        let (mut producer, mut consumer) = split(format);
        let base = Instant::now() - Duration::from_secs(2);
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:wrap", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:wrap".into(), format);
        let block = f32_bytes(&vec![0.25f32; 800]);
        assert!(producer.push_block(0, base, 1_000, &block));
        drainer.drain(&mut consumer, &mut store, base);
        assert_eq!(store.head("pcm:wrap").unwrap().frame, 800);

        // Near the old 24-bit block cap, a zero-frame drop must still be seen.
        producer.seed_dropped_for_test((1 << 24) - 1, 100);
        drainer.last_dropped = DropSnapshot { blocks: (1 << 24) - 1, frames: 100, ..Default::default() };
        assert!(!producer.push_block(800, base, 2_000, &[]));
        assert_eq!(consumer.dropped_snapshot(), (1 << 24, 100));
        drainer.drain(&mut consumer, &mut store, base);
        assert!(store.head("pcm:wrap").is_none());
        let status = store.inventory(base)[0].clone();
        assert!(status.lost >= 1);
        assert!(status.gaps >= 1);

        // Restore a valid head, then wrap at u64::MAX with a nonzero-frame drop.
        // Frame 800 was captured when the first block ended.
        assert!(producer.push_block(800, base + Duration::from_millis(100), 3_000, &block));
        drainer.drain(&mut consumer, &mut store, base);
        assert_eq!(store.head("pcm:wrap").unwrap().frame, 1_600);
        producer.seed_dropped_for_test(u64::MAX, 5_000);
        drainer.last_dropped = DropSnapshot { blocks: u64::MAX, frames: 5_000, ..Default::default() };
        assert!(!producer.push_block(0, base, 4_000, &[]));
        producer.record_drop(600);
        assert_eq!(consumer.dropped_snapshot(), (1, 5_600));
        drainer.drain(&mut consumer, &mut store, base);
        assert!(store.head("pcm:wrap").is_none());
        let status = store.inventory(base)[0].clone();
        assert!(status.lost >= 2);
        assert_eq!(status.lost_frames, 600);
    }

    /// A drainer over a started source, a block already committed.
    fn lossy_rig() -> (PcmCaptureProducer, PcmCaptureConsumer, PcmHistoryStore, QueueDrainer, Instant) {
        let format = f32_format(8_000);
        let (mut producer, consumer) = split(format);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:loss", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:loss".into(), format);
        let mut consumer = consumer;
        assert!(producer.push_block(0, base, 1_000, &f32_bytes(&vec![0.0f32; 800])));
        drainer.drain(&mut consumer, &mut store, base);
        (producer, consumer, store, drainer, base)
    }

    #[test]
    fn a_device_restart_is_not_called_a_queue_overrun() {
        use crate::log_gate::test_support::captured_lines;
        let (mut producer, mut consumer, mut store, mut drainer, base) = lossy_rig();
        producer.record_drop_estimated(46_462);
        assert!(producer.push_block(47_262, base + Duration::from_millis(100), 2_000, &f32_bytes(&vec![0.0f32; 800])));
        let lines = captured_lines(|| drainer.drain(&mut consumer, &mut store, base + Duration::from_millis(100)));
        let line = lines.iter().find(|l| l.contains("WARN")).unwrap_or_else(|| panic!("{lines:#?}"));
        assert!(!line.contains("overran"), "{line}");
        assert!(line.contains("estimate") && line.contains("estimated_frames=46462"), "{line}");
        let status = store.inventory(base + Duration::from_millis(100)).remove(0);
        assert_eq!((status.lost_frames, status.lost_frames_estimated, status.loss_unknown), (46_462, 46_462, 0));
    }

    #[test]
    fn a_real_overflow_and_an_estimate_are_counted_apart() {
        use crate::log_gate::test_support::captured_lines;
        let (mut producer, mut consumer, mut store, mut drainer, base) = lossy_rig();
        producer.record_drop(300); // a full queue
        producer.record_drop_estimated(1_000); // a restart
        producer.record_drop_estimated(0); // a restart no status sized
        assert!(producer.push_block(2_100, base + Duration::from_millis(100), 2_000, &f32_bytes(&vec![0.0f32; 800])));
        let lines = captured_lines(|| drainer.drain(&mut consumer, &mut store, base + Duration::from_millis(100)));
        let line = lines.iter().find(|l| l.contains("WARN")).unwrap_or_else(|| panic!("{lines:#?}"));
        assert!(line.contains("overran") && line.contains("dropped_frames=300") && line.contains("estimated_frames=1000") && line.contains("unsized_losses=1"), "{line}");
        let status = store.inventory(base + Duration::from_millis(100)).remove(0);
        assert_eq!((status.lost_frames, status.lost_frames_estimated, status.loss_unknown), (1_300, 1_000, 1));
    }

    #[test]
    fn stamp_clock_reads_unverified_until_the_open_verified_monotonic_and_xruns_are_reported() {
        let format = f32_format(8_000);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:stamp", format, base).unwrap();
        assert_eq!(store.inventory(base).remove(0).stamp_clock, "unverified");
        store.note_stamp_verified("pcm:stamp");
        store.note_reader("pcm:stamp", false, 0, 2);
        let status = store.inventory(base).remove(0);
        assert_eq!((status.stamp_clock, status.xruns), ("monotonic", 2));
        let json = store.inventory_json(base);
        let source = &json["sources"][0];
        assert_eq!((source["stamp_clock"].as_str(), source["xruns"].as_u64()), (Some("monotonic"), Some(2)), "{json}");
        // A new watch starts unverified again.
        store.watch_stopped("pcm:stamp", base, None);
        store.watch_started("pcm:stamp", format, base).unwrap();
        assert_eq!(store.inventory(base).remove(0).stamp_clock, "unverified");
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
