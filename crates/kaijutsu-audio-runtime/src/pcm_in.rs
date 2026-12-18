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

use crate::pcm_history::{PcmHistoryLimits, PcmHistoryStore};

/// One queued callback block. 16 slots of 64 KiB bound capture RAM to 1 MiB
/// per input before the history budget; a larger or late block is dropped and
/// counted as loss rather than growing memory or blocking the callback.
pub(crate) const QUEUE_SLOTS: usize = 16;
pub(crate) const SLOT_BYTES: usize = 64 * 1024;
/// A reported callback-to-capture delay above this is a bogus stamp: a
/// block that old would already be a stale head.
const MAX_CAPTURE_DELAY: Duration = Duration::from_secs(1);


#[derive(Clone, Copy, Debug)]
pub(crate) struct PcmBlockMeta {
    pub len_bytes: usize,
    pub start_frame: u64,
    pub observed_at: Instant,
    pub epoch_ns: u64,
    pub dropped_blocks_before: u64,
    pub dropped_frames_before: u64,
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
}

impl DropCounters {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            blocks: AtomicU64::new(0),
            frames: AtomicU64::new(0),
        }
    }

    fn record(&self, frames: u64) {
        let seq = self.seq.load(Ordering::SeqCst);
        self.seq.store(seq.wrapping_add(1), Ordering::SeqCst);
        let blocks = self.blocks.load(Ordering::Relaxed).wrapping_add(1);
        let total = self.frames.load(Ordering::Relaxed).wrapping_add(frames);
        self.blocks.store(blocks, Ordering::SeqCst);
        self.frames.store(total, Ordering::SeqCst);
        self.seq.store(seq.wrapping_add(2), Ordering::SeqCst);
    }

    fn snapshot(&self) -> (u64, u64) {
        loop {
            let before = self.seq.load(Ordering::SeqCst);
            if before & 1 != 0 {
                continue;
            }
            let blocks = self.blocks.load(Ordering::SeqCst);
            let frames = self.frames.load(Ordering::SeqCst);
            let after = self.seq.load(Ordering::SeqCst);
            if before == after {
                return (blocks, frames);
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
    fn dropped_snapshot(&self) -> (u64, u64) {
        self.dropped.snapshot()
    }

    fn record_drop(&self, frames: u64) {
        self.dropped.record(frames);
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
        self.inner.record_drop(frames);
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
        let (dropped_blocks_before, dropped_frames_before) = self.inner.dropped_snapshot();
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
                dropped_blocks_before,
                dropped_frames_before,
            });
        }
        self.inner.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }
}

impl PcmCaptureConsumer {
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

/// Drains a capture queue into the history store without holding any lock
/// during device callback work. One drainer belongs to one watched source.
pub(crate) struct QueueDrainer {
    address: String,
    format: PcmFormat,
    last_dropped_blocks: u64,
    last_dropped_frames: u64,
}

impl QueueDrainer {
    pub(crate) fn new(address: String, format: PcmFormat) -> Self {
        Self {
            address,
            format,
            last_dropped_blocks: 0,
            last_dropped_frames: 0,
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
        while let Some(result) = consumer.pop_with(|meta, bytes| {
            decode_samples(self.format, bytes).map(|samples| (meta, samples))
        }) {
            match result {
                Ok((meta, samples)) => {
                    if meta.dropped_blocks_before != last_blocks
                        || meta.dropped_frames_before != last_frames
                    {
                        let lost = meta.dropped_frames_before.wrapping_sub(last_frames);
                        store.mark_loss_with_frames(&self.address, now, lost);
                        tracing::warn!(
                            source = %self.address,
                            dropped_blocks = meta.dropped_blocks_before.wrapping_sub(last_blocks),
                            dropped_frames = lost,
                            "PCM capture queue overran; retained coverage invalidated"
                        );
                        last_blocks = meta.dropped_blocks_before;
                        last_frames = meta.dropped_frames_before;
                    }
                    if let Err(error) = store.ingest_block(
                        &self.address,
                        meta.start_frame,
                        meta.epoch_ns,
                        meta.observed_at,
                        samples,
                    ) {
                        tracing::warn!(source = %self.address, %error, "PCM block rejected");
                    }
                }
                Err(error) => {
                    store.mark_loss(&self.address, now);
                    tracing::warn!(source = %self.address, %error, "PCM capture block rejected");
                }
            }
        }
        after_empty();
        // Snapshot the packed counters before checking emptiness: a producer
        // may refill and drop between drain and tail handling. If blocks are
        // now queued, defer loss to their slot marker/next drain instead of
        // attributing the drop to the tail of this pass.
        let (dropped_blocks, dropped_frames) = consumer.dropped_snapshot();
        if (dropped_blocks != last_blocks || dropped_frames != last_frames)
            && consumer.is_empty()
        {
            let lost = dropped_frames.wrapping_sub(last_frames);
            store.mark_loss_with_frames(&self.address, now, lost);
            tracing::warn!(
                source = %self.address,
                dropped_blocks = dropped_blocks.wrapping_sub(last_blocks),
                dropped_frames = lost,
                "PCM capture queue overran; retained coverage invalidated"
            );
            last_blocks = dropped_blocks;
            last_frames = dropped_frames;
        }
        self.last_dropped_blocks = last_blocks;
        self.last_dropped_frames = last_frames;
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

pub fn list_music_inputs() -> Result<Vec<String>, String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    cpal::default_host()
        .input_devices()
        .map_err(|error| error.to_string())?
        .map(|device| {
            let name = device
                .description()
                .map(|description| description.name().to_string())
                .map_err(|error| error.to_string())?;
            match device.id() {
                Ok(id) => Ok(format!("{id}\t{name}")),
                Err(_) => Ok(name),
            }
        })
        .collect()
}

struct OpenedInput {
    device: cpal::Device,
    format: PcmFormat,
    config: cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
}

fn open_named_input(name: &str) -> Result<OpenedInput, String> {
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
    let supported = device.default_input_config().map_err(|error| {
        format!("music input '{name}' has no default input config: {error}")
    })?;
    let sample_format = match supported.sample_format() {
        cpal::SampleFormat::I16 => PcmSampleFormat::I16,
        cpal::SampleFormat::F32 => PcmSampleFormat::F32,
        other => {
            return Err(format!(
                "music input '{name}' default sample format {other:?} is not supported; supported formats are i16 and f32 (no automatic fallback)"
            ));
        }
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

/// Local monotonic capture time of a callback's first frame: receipt minus
/// the callback-to-capture delay cpal reports. That delay is the only value
/// taken from cpal's clock (MONOTONIC_RAW on the hardware path, `Instant` on
/// the fallback path), and it is short, so no other clock's rate accumulates
/// into `Instant` time. Wakeup delay before cpal's status read is inside the
/// delay; time from the status read to `receipt` is observation error.
/// Returns `None`, which the caller counts as loss, when capture is after
/// callback, the delay exceeds `MAX_CAPTURE_DELAY`, or the result would
/// precede the local clock's origin.
fn capture_local_time(timestamp: cpal::InputStreamTimestamp, receipt: Instant) -> Option<Instant> {
    let delay = timestamp.callback.duration_since(&timestamp.capture)?;
    if delay > MAX_CAPTURE_DELAY {
        return None;
    }
    receipt.checked_sub(delay)
}

pub(crate) struct PcmInputHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl PcmInputHandle {
    pub(crate) fn shutdown(&mut self) {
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

/// Open one explicitly named input on its own owner thread. Readiness is sent
/// only after the watch is registered and the stream is playing.
pub(crate) fn spawn_music_input(
    name: String,
    clock: KernelClockHandle,
    pcm: Arc<Mutex<PcmHistoryStore>>,
) -> Result<PcmInputHandle, String> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let address = format!("pcm:{name}");
    let join = std::thread::Builder::new()
        .name("kaijutsu-pcm-in".into())
        .spawn(move || {
            let opened = match open_named_input(&name) {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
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
            let limits = PcmHistoryLimits::default();
            tracing::info!(
                source = %address,
                name = %name,
                format = ?format,
                retention_seconds = limits.retention.as_secs(),
                source_bytes = limits.source_bytes,
                artifact_max_bytes = limits.artifact_bytes,
                "music input opened for bounded RAM capture; PCM publication held closed pending verified peer authorization, no automatic uploads"
            );
            let local_origin = Instant::now();
            let epoch_origin_ns = clock.now_ns();
            // The callback holds only copy state and the preallocated queue;
            // locks, allocations, formatting and I/O stay on this worker.
            let mut callback_producer = producer;
            let callback_format = format;
            let mut frame_cursor = 0u64;
            let data_callback = move |data: &cpal::Data, info: &cpal::InputCallbackInfo| {
                let bytes = data.bytes();
                let frame_bytes = callback_format.frame_bytes();
                let frames = (bytes.len() / frame_bytes) as u64;
                let Some(observed_at) = capture_local_time(info.timestamp(), Instant::now()) else {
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
                    bytes,
                );
                frame_cursor = frame_cursor.saturating_add(frames);
            };
            let error_callback = move |_error: cpal::StreamError| {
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
            if ready_tx.send(Ok(())).is_err() {
                return;
            }
            let mut consumer = consumer;
            let mut drainer = QueueDrainer::new(address.clone(), format);
            let mut stop_error: Option<String> = None;
            while !worker_stop.load(Ordering::Relaxed) {
                {
                    let mut store = pcm.lock().expect("PCM observation lock poisoned");
                    drainer.drain(&mut consumer, &mut store, Instant::now());
                }
                if consumer.has_error() {
                    let now = Instant::now();
                    let mut store = pcm.lock().expect("PCM observation lock poisoned");
                    drainer.drain(&mut consumer, &mut store, now);
                    let error = "music input stream reported an error; capture stopped".to_string();
                    finish_stopped_capture(&mut store, &address, now, Some(error.clone()), true);
                    stop_error = Some(error);
                    tracing::warn!(source = %address, "music input stream error; capture stopped");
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
    ready_rx
        .recv()
        .map_err(|error| format!("music input worker stopped before ready: {error}"))??;
    Ok(PcmInputHandle {
        stop,
        join: Some(join),
    })
}

#[cfg(test)]
mod clock_tests;

#[cfg(test)]
mod tests {
    use super::*;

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
        let block_frames = 600usize; // 16 slots = 9600 frames > 1 second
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
        let (mut producer, mut consumer, _error) = split(format);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:race", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:race".into(), format);
        let block_frames = 600usize;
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
    fn capture_time_uses_device_capture_and_known_callback_latency() {
        let receipt = Instant::now();
        let first = cpal::InputStreamTimestamp {
            callback: cpal::StreamInstant::new(10, 500_000_000),
            capture: cpal::StreamInstant::new(10, 480_000_000),
        };
        let first_local = capture_local_time(first, receipt).unwrap();
        assert_eq!(receipt.saturating_duration_since(first_local), Duration::from_millis(20));
        // A late wakeup shows up as a longer reported delay (more frames
        // pending at the status read), so it does not move capture time.
        let second = cpal::InputStreamTimestamp {
            callback: cpal::StreamInstant::new(10, 540_000_000),
            capture: cpal::StreamInstant::new(10, 500_000_000),
        };
        let second_receipt = receipt + Duration::from_millis(40);
        let second_local = capture_local_time(second, second_receipt).unwrap();
        assert_eq!(second_local.saturating_duration_since(first_local), Duration::from_millis(20));
        // cpal's stamp origin is irrelevant: only callback - capture is used.
        let rebased = cpal::InputStreamTimestamp {
            callback: cpal::StreamInstant::new(900, 40_000_000),
            capture: cpal::StreamInstant::new(900, 0),
        };
        assert_eq!(capture_local_time(rebased, second_receipt), Some(second_local));
        let inverted = cpal::InputStreamTimestamp {
            callback: cpal::StreamInstant::new(10, 470_000_000),
            capture: cpal::StreamInstant::new(10, 500_000_000),
        };
        assert!(capture_local_time(inverted, receipt).is_none());
        let before_origin = cpal::InputStreamTimestamp {
            callback: cpal::StreamInstant::new(i64::MAX / 2, 0),
            capture: cpal::StreamInstant::new(0, 0),
        };
        assert!(capture_local_time(before_origin, receipt).is_none());
        // A delay longer than a stale head is a bogus stamp, not an
        // observation, even when the subtraction is representable.
        let implausible = cpal::InputStreamTimestamp {
            callback: cpal::StreamInstant::new(12, 0),
            capture: cpal::StreamInstant::new(10, 500_000_000),
        };
        assert!(capture_local_time(implausible, receipt + Duration::from_secs(5)).is_none());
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
        assert!(producer.push_block(0, base, 1_000, &block));
        drainer.drain(&mut consumer, &mut store, base);
        assert_eq!(store.head("pcm:wrap").unwrap().frame, 800);

        // Near the old 24-bit block cap, a zero-frame drop must still be seen.
        producer.seed_dropped_for_test((1 << 24) - 1, 100);
        drainer.last_dropped_blocks = (1 << 24) - 1;
        drainer.last_dropped_frames = 100;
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
        drainer.last_dropped_blocks = u64::MAX;
        drainer.last_dropped_frames = 5_000;
        assert!(!producer.push_block(0, base, 4_000, &[]));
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
