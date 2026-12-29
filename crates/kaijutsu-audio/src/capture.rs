//! FFI-free MIDI capture ring and per-consumer [`Tracker`] cursors.
//!
//! One producer stamps incoming MIDI events into [`CaptureRing`]; N independent
//! [`Tracker`] cursors cut phrase-aligned [`CaptureBatch`] windows. Overwrites
//! are reported via [`CaptureBatch::lost`].

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ops::Range;

/// The capture batch MIME. JSON, not SMF (`audio/midi` implies a standard
/// MIDI file; this is a stamped event log) — per the clip-record precedent a
/// score-riding record is readable text: `serde` round-trips it, kaish `jq`s
/// it, a model can read it raw.
pub const MIDI_CAPTURE_MIME: &str = "application/vnd.kaijutsu.midi-capture+json";

/// MIME of a retained MIDI history keep artifact (JSON with window metadata).
pub const MIDI_HISTORY_MIME: &str = "application/vnd.kaijutsu.midi-history+json";

/// The batch record version this build writes and accepts (per-record,
/// OTIO-style, same policy as [`crate::CLIP_VERSION`]). Breaking field
/// changes bump it; compatible growth goes in [`CaptureBatch::ext`].
pub const MIDI_CAPTURE_VERSION: u32 = 1;

/// One captured MIDI event, stamped at receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureEvent {
    /// Wall-clock receipt time, nanoseconds since the UNIX epoch. The kernel
    /// maps this onto the track grid at commit (thin client — a client never
    /// computes ticks), keeping the residual as micro-timing metadata.
    pub epoch_ns: u64,
    /// Source lane key, ALSA-address-shaped for ALSA sources (`"24:0"`,
    /// aconnect-readable) but free-form so non-ALSA ears (RTP-MIDI, the
    /// audio2midi mic) ride the same record. Becomes `played_by` at commit.
    pub source: String,
    /// Raw MIDI message bytes (status + data; sysex allowed, realtime spam
    /// filtered at ingest — see [`keep_at_ingest`]).
    pub bytes: Vec<u8>,
}

/// Ingest filter: should this MIDI message enter the ring at all?
///
/// Drops the high-rate realtime spam that would flood every batch — `F8`
/// timing clock (24 PPQN — the M3 drift model observes pulses *locally* at
/// the capture edge, they never ride batches), `F9` tick, `FE` active
/// sensing. Keeps transport intent (`FA` start / `FB` continue / `FC` stop —
/// musically meaningful) and everything with a note in it. Empty messages
/// are dropped (nothing to keep).
pub fn keep_at_ingest(bytes: &[u8]) -> bool {
    match bytes.first() {
        None => false,
        Some(0xF8) | Some(0xF9) | Some(0xFE) => false,
        Some(_) => true,
    }
}

/// A window of captured events cut from the ring — the record that rides a
/// `commitCapture` cell (mime [`MIDI_CAPTURE_MIME`]).
///
/// `Debug` is hand-written to print event/byte *counts*, never the event
/// list — same lesson as `RenderCue`: a stray `debug!(?batch)` on a dense
/// phrase must not dump hundreds of events into a log line.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureBatch {
    /// Record version. Must equal [`MIDI_CAPTURE_VERSION`].
    pub v: u32,
    /// Window start, epoch ns (half-open `[start, end)`); chains from the
    /// previous cut on the same tracker.
    pub window_start_ns: u64,
    /// Window end, epoch ns (exclusive).
    pub window_end_ns: u64,
    /// The events, in capture (sequence) order.
    pub events: Vec<CaptureEvent>,
    /// Events the ring overwrote before this tracker consumed them. `0` in
    /// healthy operation; nonzero means the ring is undersized or the cutter
    /// stalled — surface it, never swallow it.
    #[serde(default)]
    pub lost: u64,
    /// Extension bag: unknown keys survive round-trips (the OTIO lesson).
    #[serde(default)]
    pub ext: serde_json::Map<String, serde_json::Value>,
}

impl std::fmt::Debug for CaptureBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes: usize = self.events.iter().map(|e| e.bytes.len()).sum();
        f.debug_struct("CaptureBatch")
            .field("v", &self.v)
            .field("window_start_ns", &self.window_start_ns)
            .field("window_end_ns", &self.window_end_ns)
            .field("events", &format_args!("[{} events, {} midi bytes]", self.events.len(), bytes))
            .field("lost", &self.lost)
            .finish()
    }
}

/// A capture batch failed to parse or validate. Fail-loud, same stance as
/// `ClipError`: a bad batch is an error at commit time, never silently
/// dropped telemetry.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// Not valid JSON, or the wrong shape.
    #[error("capture batch is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// `v` names a version this build does not understand.
    #[error("unknown capture batch version {0} (this build supports v{MIDI_CAPTURE_VERSION})")]
    UnknownVersion(u32),
    /// Window bounds are inverted.
    #[error("capture window is inverted: start {start} > end {end}")]
    InvertedWindow { start: u64, end: u64 },
    /// A nanosecond timestamp exceeds signed 64-bit range and cannot be
    /// converted safely into timeline deltas.
    #[error("capture timestamp '{field}' ({value} ns) exceeds i64::MAX")]
    TimestampOutOfRange { field: &'static str, value: u64 },
}

impl CaptureBatch {
    /// Serialize for the wire / the cell payload.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, CaptureError> {
        Ok(serde_json::to_vec(self)?)
    }

    /// Parse + validate a batch record (the kernel-side entry point).
    pub fn parse(bytes: &[u8]) -> Result<Self, CaptureError> {
        let batch: CaptureBatch = serde_json::from_slice(bytes)?;
        if batch.v != MIDI_CAPTURE_VERSION {
            return Err(CaptureError::UnknownVersion(batch.v));
        }
        if i64::try_from(batch.window_start_ns).is_err() {
            return Err(CaptureError::TimestampOutOfRange {
                field: "window_start_ns",
                value: batch.window_start_ns,
            });
        }
        if i64::try_from(batch.window_end_ns).is_err() {
            return Err(CaptureError::TimestampOutOfRange {
                field: "window_end_ns",
                value: batch.window_end_ns,
            });
        }
        for ev in &batch.events {
            if i64::try_from(ev.epoch_ns).is_err() {
                return Err(CaptureError::TimestampOutOfRange {
                    field: "event.epoch_ns",
                    value: ev.epoch_ns,
                });
            }
        }
        if batch.window_start_ns > batch.window_end_ns {
            return Err(CaptureError::InvertedWindow {
                start: batch.window_start_ns,
                end: batch.window_end_ns,
            });
        }
        Ok(batch)
    }

    /// True when the window held no events (callers usually skip shipping
    /// these; the window chain stays continuous either way).
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// An independent read cursor over a [`CaptureRing`]. Create one per
/// consumer via [`CaptureRing::tracker_at`]; pass it back to
/// [`CaptureRing::cut`] to take the next window.
#[derive(Debug, Clone)]
pub struct Tracker {
    /// Absolute sequence number of the next unconsumed event.
    cursor: u64,
    /// Start of the next window (the previous cut's `until`, or the creation
    /// epoch for a fresh tracker).
    window_start_ns: u64,
}

/// Explicit retention limits. Byte accounting includes each live event's
/// metadata and allocated source/payload capacity, not allocator overhead or
/// unused ring slots (separately bounded by `max_events`).
#[derive(Clone, Copy, Debug)]
pub struct CaptureLimits {
    pub max_events: usize,
    pub max_bytes: usize,
    pub max_message_bytes: usize,
}

/// An owned, non-destructive snapshot. Positions belong only to this ring's
/// accepted events, not kernel mutation sequences. The stream owner must
/// validate its generation before reading and attach it to exported material.
#[derive(Clone, PartialEq, Eq)]
pub struct CaptureWindow {
    pub positions: Range<u64>,
    pub events: Vec<CaptureEvent>,
}

impl std::fmt::Debug for CaptureWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureWindow")
            .field("positions", &self.positions)
            .field("event_count", &self.events.len())
            .finish()
    }
}

/// Retention or snapshot admission failed without changing existing history.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HistoryError {
    #[error("capture limits must all be greater than zero")]
    InvalidLimits,
    #[error("MIDI message has {bytes} bytes; limit is {limit}")]
    MessageTooLarge { bytes: usize, limit: usize },
    #[error("capture event requires {bytes} retained bytes; limit is {limit}")]
    EventTooLarge { bytes: usize, limit: usize },
    #[error("capture window is inverted: {requested:?}")]
    Inverted { requested: Range<u64> },
    #[error("capture window {requested:?} is unavailable; retained positions are {available:?}")]
    Unavailable { requested: Range<u64>, available: Range<u64> },
    #[error("capture snapshot requires {bytes} bytes; limit is {limit}")]
    SnapshotTooLarge { bytes: usize, limit: usize },
    #[error("capture position exhausted; start a new stream generation")]
    PositionExhausted,
}

fn event_bytes(event: &CaptureEvent) -> usize {
    std::mem::size_of::<CaptureEvent>()
        .saturating_add(event.source.capacity())
        .saturating_add(event.bytes.capacity())
}

/// Fixed-capacity ring of captured events. Push-side is the capture thread's
/// drain; cut-side is each consumer's tracker. Overwrites oldest when full
/// and *counts* what each tracker missed (loud, per-tracker `lost`).
#[derive(Debug)]
pub struct CaptureRing {
    buf: VecDeque<CaptureEvent>,
    capacity: usize,
    max_bytes: usize,
    max_message_bytes: usize,
    retained_bytes: usize,
    /// Total events ever pushed; sequence number of the next push. The
    /// oldest event still buffered has sequence `pushed - buf.len()`.
    pushed: u64,
}

impl CaptureRing {
    /// Bound event count only. Variable-size messages require `with_limits`
    /// for byte-bounded retention.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "a zero-capacity ring can only lose events");
        Self {
            buf: VecDeque::with_capacity(capacity),
            capacity,
            max_bytes: usize::MAX,
            max_message_bytes: usize::MAX,
            retained_bytes: 0,
            pushed: 0,
        }
    }

    /// Construct a byte- and count-bounded ring without selecting policy
    /// defaults. Use `try_push` to handle admission errors explicitly.
    pub fn with_limits(limits: CaptureLimits) -> Result<Self, HistoryError> {
        if limits.max_events == 0 || limits.max_bytes == 0 || limits.max_message_bytes == 0 {
            return Err(HistoryError::InvalidLimits);
        }
        Ok(Self {
            buf: VecDeque::with_capacity(limits.max_events.min(limits.max_bytes / std::mem::size_of::<CaptureEvent>())),
            capacity: limits.max_events,
            max_bytes: limits.max_bytes,
            max_message_bytes: limits.max_message_bytes,
            retained_bytes: 0,
            pushed: 0,
        })
    }

    /// Append one stamped event, overwriting the oldest when full. Events
    /// are expected in receipt order (one capture thread stamps at receipt);
    /// sequence order is authoritative, `epoch_ns` is assumed monotone
    /// modulo clock adjustments.
    pub fn push(&mut self, ev: CaptureEvent) {
        self.try_push(ev).expect("capture push failed; bounded callers must use try_push");
    }

    /// Admit one event, evicting oldest events as needed. A rejected event
    /// does not receive a position or evict history. The ingress owner must
    /// count rejected messages as loss; positions alone cannot express it.
    pub fn try_push(&mut self, ev: CaptureEvent) -> Result<(), HistoryError> {
        if ev.bytes.len() > self.max_message_bytes {
            return Err(HistoryError::MessageTooLarge {
                bytes: ev.bytes.len(), limit: self.max_message_bytes,
            });
        }
        let bytes = event_bytes(&ev);
        if bytes > self.max_bytes {
            return Err(HistoryError::EventTooLarge { bytes, limit: self.max_bytes });
        }
        let next = self.pushed.checked_add(1).ok_or(HistoryError::PositionExhausted)?;
        while self.buf.len() == self.capacity || self.retained_bytes > self.max_bytes - bytes {
            let oldest = self.buf.pop_front().expect("retention accounting requires a buffered event");
            self.retained_bytes -= event_bytes(&oldest);
        }
        self.buf.push_back(ev);
        self.retained_bytes += bytes;
        self.pushed = next;
        Ok(())
    }

    /// The half-open interval of retained local event positions.
    pub fn positions(&self) -> Range<u64> {
        self.pushed - self.buf.len() as u64..self.pushed
    }

    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Copy a complete position window without touching any tracker. Both
    /// expired and future positions fail; partial reads are not implicit.
    /// Budget admission happens before cloning, counting event metadata and
    /// source/payload bytes. The caller owns aggregate concurrent-export limits.
    pub fn read_positions(&self, requested: Range<u64>, max_bytes: usize) -> Result<CaptureWindow, HistoryError> {
        if requested.start > requested.end {
            return Err(HistoryError::Inverted { requested });
        }
        let available = self.positions();
        if requested.start < available.start || requested.end > available.end {
            return Err(HistoryError::Unavailable { requested, available });
        }
        let start = (requested.start - available.start) as usize;
        let end = (requested.end - available.start) as usize;
        let bytes = self.buf.range(start..end).fold(0usize, |total, event| {
            total.saturating_add(std::mem::size_of::<CaptureEvent>())
                .saturating_add(event.source.len()).saturating_add(event.bytes.len())
        });
        if bytes > max_bytes {
            return Err(HistoryError::SnapshotTooLarge { bytes, limit: max_bytes });
        }
        let mut events = Vec::with_capacity(end - start);
        events.extend(self.buf.range(start..end).cloned());
        Ok(CaptureWindow { positions: requested, events })
    }

    /// A new consumer cursor starting at the current head (it will see only
    /// events pushed after this call), with its first window opening at
    /// `now_ns`.
    pub fn tracker_at(&self, now_ns: u64) -> Tracker {
        Tracker {
            cursor: self.pushed,
            window_start_ns: now_ns,
        }
    }

    /// Cut the tracker's next window: every unconsumed event with
    /// `epoch_ns < until_ns`, in sequence order. Advances the tracker's
    /// cursor and window chain; reports (and skips past) anything the ring
    /// overwrote before the tracker got to it.
    ///
    /// The scan stops at the first event at-or-after `until_ns`: sequence
    /// order is authoritative, so an out-of-order stamp (clock step) defers
    /// to the next cut rather than reordering the log.
    pub fn cut(&self, tracker: &mut Tracker, until_ns: u64) -> CaptureBatch {
        let oldest = self.pushed - self.buf.len() as u64;
        let lost = oldest.saturating_sub(tracker.cursor);
        tracker.cursor = tracker.cursor.max(oldest);

        let mut events = Vec::new();
        while let Some(ev) = self.buf.get((tracker.cursor - oldest) as usize) {
            if ev.epoch_ns >= until_ns {
                break;
            }
            events.push(ev.clone());
            tracker.cursor += 1;
        }

        let batch = CaptureBatch {
            v: MIDI_CAPTURE_VERSION,
            window_start_ns: tracker.window_start_ns,
            window_end_ns: until_ns,
            events,
            lost,
            ext: serde_json::Map::new(),
        };
        tracker.window_start_ns = until_ns;
        batch
    }

    /// Events currently buffered (bounded by capacity).
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True when nothing is buffered.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Total events ever pushed (monotonic; drop math for observability).
    pub fn total_pushed(&self) -> u64 {
        self.pushed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(epoch_ns: u64, bytes: &[u8]) -> CaptureEvent {
        CaptureEvent {
            epoch_ns,
            source: "24:0".into(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn retrospective_windows_are_independent_and_ignore_wallclock_rollback() {
        let mut ring = CaptureRing::new(4);
        let mut tracker = ring.tracker_at(0);
        ring.push(ev(20, &[0x90, 60, 100]));
        ring.push(ev(10, &[0x80, 60, 0]));
        let first = ring.read_positions(0..2, usize::MAX).unwrap();
        assert_eq!(first.events.iter().map(|e| e.epoch_ns).collect::<Vec<_>>(), vec![20, 10]);
        assert_eq!(ring.read_positions(1..2, usize::MAX).unwrap().events, first.events[1..]);
        assert_eq!(ring.read_positions(0..2, usize::MAX).unwrap(), first);
        assert_eq!(ring.cut(&mut tracker, 100).events, first.events);
    }

    #[test]
    fn retrospective_coverage_and_snapshot_budget_fail_explicitly() {
        let mut ring = CaptureRing::new(2);
        for n in 0..3 { ring.push(ev(n, &[0xFA])); }
        assert_eq!(ring.positions(), 1..3);
        assert!(matches!(ring.read_positions(0..2, usize::MAX), Err(HistoryError::Unavailable { .. })));
        assert!(matches!(ring.read_positions(1..4, usize::MAX), Err(HistoryError::Unavailable { .. })));
        let inverted = std::ops::Range { start: 3, end: 2 };
        assert!(matches!(ring.read_positions(inverted, usize::MAX), Err(HistoryError::Inverted { .. })));
        assert!(matches!(ring.read_positions(1..3, 1), Err(HistoryError::SnapshotTooLarge { .. })));
        assert!(ring.read_positions(3..3, 0).unwrap().events.is_empty());
        assert_eq!(ring.positions(), 1..3);
    }

    #[test]
    fn byte_bounds_evict_and_rejections_preserve_retained_history() {
        let event = ev(1, &[0xFA]);
        let bytes = event_bytes(&event);
        let mut ring = CaptureRing::with_limits(CaptureLimits {
            max_events: 8, max_bytes: bytes * 2, max_message_bytes: 3,
        }).unwrap();
        let mut tracker = ring.tracker_at(0);
        for _ in 0..3 { ring.try_push(event.clone()).unwrap(); }
        assert_eq!(ring.positions(), 1..3);
        assert_eq!(ring.retained_bytes(), bytes * 2);
        assert_eq!(ring.cut(&mut tracker, 10).lost, 1);
        assert!(matches!(ring.try_push(ev(2, &[0xF0, 1, 2, 0xF7])), Err(HistoryError::MessageTooLarge { .. })));
        let mut oversized_source = event.clone();
        oversized_source.source = "x".repeat(bytes * 3);
        assert!(matches!(ring.try_push(oversized_source), Err(HistoryError::EventTooLarge { .. })));
        assert_eq!(ring.positions(), 1..3);
        assert_eq!(ring.retained_bytes(), bytes * 2);
    }

    #[test]
    fn retained_byte_budget_counts_spare_payload_capacity() {
        let mut event = ev(1, &[0xFA]);
        event.bytes.reserve(1024);
        let mut ring = CaptureRing::with_limits(CaptureLimits {
            max_events: 4, max_bytes: 512, max_message_bytes: 3,
        }).unwrap();
        assert!(matches!(ring.try_push(event), Err(HistoryError::EventTooLarge { .. })));
        assert!(ring.is_empty());
        assert_eq!(ring.total_pushed(), 0);
    }

    #[test]
    fn admitted_snapshot_survives_overwrite_without_pinning_ring() {
        let event = ev(1, &[0xFA]);
        let bytes = event_bytes(&event);
        let mut ring = CaptureRing::with_limits(CaptureLimits {
            max_events: 1, max_bytes: bytes * 10, max_message_bytes: 1,
        }).unwrap();
        ring.try_push(event.clone()).unwrap();
        let snapshot = ring.read_positions(0..1, bytes).unwrap();
        for n in 2..10 { ring.try_push(ev(n, &[0xFC])).unwrap(); }
        assert_eq!(snapshot.events, vec![event]);
        assert_eq!(ring.positions(), 8..9);
        assert_eq!(ring.retained_bytes(), bytes);
    }

    #[test]
    fn zero_limits_and_position_exhaustion_are_explicit() {
        for limits in [
            CaptureLimits { max_events: 0, max_bytes: 100, max_message_bytes: 3 },
            CaptureLimits { max_events: 1, max_bytes: 0, max_message_bytes: 3 },
            CaptureLimits { max_events: 1, max_bytes: 100, max_message_bytes: 0 },
        ] {
            assert!(matches!(CaptureRing::with_limits(limits), Err(HistoryError::InvalidLimits)));
        }
        let mut ring = CaptureRing::new(1);
        ring.pushed = u64::MAX;
        assert_eq!(ring.try_push(ev(1, &[0xFA])), Err(HistoryError::PositionExhausted));
        assert!(ring.is_empty());
    }

    #[test]
    fn ingest_filter_drops_realtime_spam_keeps_transport_and_notes() {
        // Dropped: clock, tick, active sensing, empty.
        assert!(!keep_at_ingest(&[0xF8]));
        assert!(!keep_at_ingest(&[0xF9]));
        assert!(!keep_at_ingest(&[0xFE]));
        assert!(!keep_at_ingest(&[]));
        // Kept: transport intent is musically meaningful.
        assert!(keep_at_ingest(&[0xFA]));
        assert!(keep_at_ingest(&[0xFB]));
        assert!(keep_at_ingest(&[0xFC]));
        // Kept: notes, CC, sysex.
        assert!(keep_at_ingest(&[0x90, 60, 100]));
        assert!(keep_at_ingest(&[0xB0, 1, 64]));
        assert!(keep_at_ingest(&[0xF0, 0x7E, 0xF7]));
    }

    #[test]
    fn cut_takes_events_before_until_and_chains_windows() {
        let mut ring = CaptureRing::new(16);
        let mut t = ring.tracker_at(5);
        ring.push(ev(10, &[0x90, 60, 100]));
        ring.push(ev(20, &[0x80, 60, 0]));
        ring.push(ev(30, &[0x90, 62, 90]));

        let first = ring.cut(&mut t, 25);
        assert_eq!(first.window_start_ns, 5, "first window opens at tracker birth");
        assert_eq!(first.window_end_ns, 25);
        assert_eq!(first.events.len(), 2);
        assert_eq!(first.lost, 0);

        let second = ring.cut(&mut t, 100);
        assert_eq!(second.window_start_ns, 25, "windows chain half-open");
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].epoch_ns, 30);

        let third = ring.cut(&mut t, 200);
        assert!(third.is_empty(), "nothing new -> empty batch, window still advances");
        assert_eq!(third.window_start_ns, 100);
    }

    #[test]
    fn trackers_are_independent_cursors() {
        let mut ring = CaptureRing::new(16);
        let mut a = ring.tracker_at(0);
        let mut b = ring.tracker_at(0);
        ring.push(ev(10, &[0x90, 60, 100]));
        ring.push(ev(20, &[0x80, 60, 0]));

        assert_eq!(ring.cut(&mut a, 100).events.len(), 2);
        // a consumed everything; b still sees it all.
        assert_eq!(ring.cut(&mut b, 100).events.len(), 2);
        // and both are drained now.
        assert!(ring.cut(&mut a, 200).is_empty());
        assert!(ring.cut(&mut b, 200).is_empty());
    }

    #[test]
    fn overwrite_is_counted_loudly_then_recovers() {
        let mut ring = CaptureRing::new(4);
        let mut t = ring.tracker_at(0);
        for i in 0..6 {
            ring.push(ev(10 * (i + 1), &[0x90, 60 + i as u8, 100]));
        }
        // Capacity 4, pushed 6: the tracker missed the first 2.
        let batch = ring.cut(&mut t, 1_000);
        assert_eq!(batch.lost, 2, "overwritten events are counted, not swallowed");
        assert_eq!(batch.events.len(), 4);
        assert_eq!(batch.events[0].epoch_ns, 30, "oldest surviving event");

        // Caught up: the next cut is clean.
        ring.push(ev(100, &[0x90, 70, 100]));
        let clean = ring.cut(&mut t, 1_000);
        assert_eq!(clean.lost, 0);
        assert_eq!(clean.events.len(), 1);
    }

    #[test]
    fn late_stamp_defers_to_next_cut_never_reorders() {
        let mut ring = CaptureRing::new(16);
        let mut t = ring.tracker_at(0);
        ring.push(ev(10, &[0x90, 60, 100]));
        ring.push(ev(50, &[0x90, 61, 100])); // stamped ahead (clock step)
        ring.push(ev(20, &[0x90, 62, 100])); // behind its predecessor

        let batch = ring.cut(&mut t, 30);
        // Scan stops at the 50-stamp; the 20-stamp behind it waits (sequence
        // order is authoritative).
        assert_eq!(batch.events.len(), 1);
        let rest = ring.cut(&mut t, 100);
        assert_eq!(rest.events.len(), 2);
        assert_eq!(rest.events[0].epoch_ns, 50);
        assert_eq!(rest.events[1].epoch_ns, 20);
    }

    #[test]
    fn batch_json_round_trips_and_version_gates() {
        let mut ring = CaptureRing::new(4);
        let mut t = ring.tracker_at(0);
        ring.push(ev(10, &[0x90, 60, 100]));
        let batch = ring.cut(&mut t, 100);

        let bytes = batch.to_json_bytes().expect("serialize");
        let back = CaptureBatch::parse(&bytes).expect("parse");
        assert_eq!(back, batch);

        // Unknown version is a loud error, not a guess.
        let mut wrong = batch.clone();
        wrong.v = 99;
        let bytes = wrong.to_json_bytes().expect("serialize");
        assert!(matches!(
            CaptureBatch::parse(&bytes),
            Err(CaptureError::UnknownVersion(99))
        ));

        // Inverted window is rejected at parse.
        let mut inverted = batch.clone();
        inverted.window_start_ns = 200;
        inverted.window_end_ns = 100;
        let bytes = inverted.to_json_bytes().expect("serialize");
        assert!(matches!(
            CaptureBatch::parse(&bytes),
            Err(CaptureError::InvertedWindow { .. })
        ));

        // Timestamps exceeding i64::MAX are rejected so signed delta math cannot overflow.
        let mut huge_start = batch.clone();
        huge_start.window_start_ns = (i64::MAX as u64) + 1;
        huge_start.window_end_ns = (i64::MAX as u64) + 2;
        let bytes = huge_start.to_json_bytes().expect("serialize");
        assert!(matches!(
            CaptureBatch::parse(&bytes),
            Err(CaptureError::TimestampOutOfRange {
                field: "window_start_ns",
                ..
            })
        ));

        let mut huge_end = batch.clone();
        huge_end.window_end_ns = (i64::MAX as u64) + 1;
        let bytes = huge_end.to_json_bytes().expect("serialize");
        assert!(matches!(
            CaptureBatch::parse(&bytes),
            Err(CaptureError::TimestampOutOfRange {
                field: "window_end_ns",
                ..
            })
        ));

        let mut huge_event = batch.clone();
        huge_event.events[0].epoch_ns = u64::MAX;
        let bytes = huge_event.to_json_bytes().expect("serialize");
        assert!(matches!(
            CaptureBatch::parse(&bytes),
            Err(CaptureError::TimestampOutOfRange {
                field: "event.epoch_ns",
                ..
            })
        ));
    }

    #[test]
    fn batch_ext_bag_survives_round_trip() {
        let json = format!(
            r#"{{"v":{MIDI_CAPTURE_VERSION},"window_start_ns":0,"window_end_ns":10,
                "events":[],"future_field":{{"x":1}}}}"#
        );
        // Unknown top-level keys outside ext are dropped by serde (no
        // deny_unknown_fields — forward-readable); keys *inside* ext survive.
        let batch = CaptureBatch::parse(json.as_bytes()).expect("parse");
        assert!(batch.is_empty());

        let mut with_ext = batch.clone();
        with_ext
            .ext
            .insert("groove".into(), serde_json::json!({"swing": 0.12}));
        let bytes = with_ext.to_json_bytes().expect("serialize");
        let back = CaptureBatch::parse(&bytes).expect("parse");
        assert_eq!(back.ext["groove"]["swing"], serde_json::json!(0.12));
    }

    #[test]
    fn debug_elides_the_event_list() {
        let mut ring = CaptureRing::new(8);
        let mut t = ring.tracker_at(0);
        for i in 0..5 {
            ring.push(ev(i + 1, &[0x90, 60, 100]));
        }
        let batch = ring.cut(&mut t, 100);
        let s = format!("{batch:?}");
        assert!(s.contains("[5 events, 15 midi bytes]"), "counts, not contents: {s}");
        assert!(!s.contains("144"), "no raw byte dump: {s}");
    }
}
