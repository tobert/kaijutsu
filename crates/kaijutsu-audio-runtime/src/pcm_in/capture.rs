//! The capture owner: opens the PCM, hands it to the RT reader thread, and
//! drains what the reader queues into the history store.
//!
//! Two threads, so the RT one never waits on anything the other does:
//!
//! - `kaijutsu-pcm-in` (the owner, normal priority) opens and configures the
//!   device, registers the watch, takes the clock origin, then spawns the
//!   reader and moves the PCM to it for good. It takes the store lock, logs,
//!   and joins the reader on the way out, so `PcmInputHandle::finished` still
//!   means the device is closed.
//! - `kaijutsu-pcm-rd` (the reader) sets its own SCHED_RR priority, starts the
//!   stream and loops `Reader::pump`. It allocates, locks and logs nothing: it
//!   reports through the startup channel once, then through `ReaderCounters`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alsa::pcm::Frames;
use kaijutsu_audio::PcmFormat;
use kaijutsu_client::KernelClockHandle;

use super::alsa_status::{MonotonicNs, Origin};
use super::reader::{self, CapturePcm, Reader, ReaderConfig, ReaderCounters, StopReason};
use super::{
    finish_stopped_capture, HealthWatch, PcmCaptureParts, PcmCaptureQueue, PcmInputHandle,
    QueueDrainer, REPEAT_INTERVAL,
};
use crate::log_gate::RateGate;
use crate::pcm_history::PcmHistoryStore;

/// A configured, prepared PCM and what it was configured to.
pub(super) struct OpenedCapture<P> {
    pub pcm: P,
    pub format: PcmFormat,
    /// Hardware buffer in frames, as read back.
    pub buffer: Frames,
    /// The open read the timestamp clock back as MONOTONIC (it fails
    /// otherwise); inventory reports "monotonic" only when this is true.
    pub stamp_verified: bool,
}

/// What the reader says before it loops, in order.
enum Startup {
    /// The result of setting the thread's priority. A failure is a warning:
    /// the reader carries on at the priority it has.
    Priority(Result<(), String>),
    /// The result of starting the stream.
    Started(Result<(), String>),
}

/// Spawn the owner thread and return at once. `open` runs on it, so a stall
/// there is covered by the handle's open timeout.
pub(super) fn spawn_capture<P, O>(
    address: String,
    name: String,
    clock: KernelClockHandle,
    store: Arc<Mutex<PcmHistoryStore>>,
    rt_priority: u8,
    open: O,
) -> Result<PcmInputHandle, String>
where
    P: CapturePcm + Send + 'static,
    O: FnOnce() -> Result<OpenedCapture<P>, String> + Send + 'static,
{
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let owner_stop = stop.clone();
    let join = std::thread::Builder::new()
        .name("kaijutsu-pcm-in".into())
        .spawn(move || run_owner(Owner { address, name, clock, store, rt_priority, stop: owner_stop, ready: ready_tx }, open))
        .map_err(|error| error.to_string())?;
    Ok(PcmInputHandle { stop, join: Some(join), opening: Some((ready_rx, Instant::now())), failed: None, detached: false, join_deadline: super::SHUTDOWN_JOIN_DEADLINE })
}

struct Owner {
    address: String,
    name: String,
    clock: KernelClockHandle,
    store: Arc<Mutex<PcmHistoryStore>>,
    rt_priority: u8,
    stop: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<(), String>>,
}

/// CLOCK_MONOTONIC and `Instant` read together: the clock before and after
/// bracket the `Instant`, and the midpoint is the pairing. They are the same
/// clock, so this fixes an offset to within the cost of a read.
pub(super) fn take_origin() -> Result<Origin, String> {
    let unreadable = || "cannot read CLOCK_MONOTONIC".to_string();
    let before = MonotonicNs::now().ok_or_else(unreadable)?;
    let instant = Instant::now();
    let after = MonotonicNs::now().ok_or_else(unreadable)?;
    let mid = before.plus_ns(after.as_nanos().saturating_sub(before.as_nanos()) / 2);
    Ok(Origin::new(instant, mid))
}

/// Logs reader counters when they change, at most once per interval.
struct CounterLog {
    gate: RateGate,
    last: (u64, u64, u64),
    /// Warm-ups already reported as finished.
    warm_logged: u64,
}

impl CounterLog {
    fn new() -> Self {
        Self { gate: RateGate::new(REPEAT_INTERVAL), last: (0, 0, 0), warm_logged: 0 }
    }

    fn poll(&mut self, address: &str, counters: &ReaderCounters, now: Instant) {
        if !counters.warming() && counters.warmups() > self.warm_logged {
            self.warm_logged = counters.warmups();
            tracing::info!(
                source = %address,
                warmups = counters.warmups(),
                took_ms = counters.warmup_last_ns() / 1_000_000,
                skipped_frames = counters.warmup_skipped_frames(),
                skipped_audio_ms = counters.warmup_skipped_ns() / 1_000_000,
                "music input warm-up finished; skipped frames were not committed"
            );
        }
        let seen = (counters.xruns(), counters.suspends(), counters.refused_blocks());
        if seen == self.last {
            return;
        }
        if let Some(held_back) = self.gate.hit(now) {
            self.last = seen;
            tracing::warn!(
                source = %address,
                xruns = seen.0,
                suspends = seen.1,
                refused_blocks = seen.2,
                quarantined_frames = counters.quarantined_frames(),
                xruns_in_warmup = counters.xruns_in_warmup(),
                avail_max = counters.avail_max(),
                status_gap_max_ms = counters.status_gap_max_ns() / 1_000_000,
                estimated_lost_frames = counters.estimated_lost_frames(),
                held_back,
                "music input capture recovered in place; each is one gap in the same generation"
            );
        }
    }
}

fn run_owner<P, O>(owner: Owner, open: O)
where
    P: CapturePcm + Send + 'static,
    O: FnOnce() -> Result<OpenedCapture<P>, String>,
{
    let Owner { address, name, clock, store, rt_priority, stop, ready } = owner;
    // A thread spawned from a real-time thread inherits its policy; this one
    // must not run real-time, only the reader does.
    crate::scheduling::normal_priority();
    let opened = match open() {
        Ok(opened) => opened,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let OpenedCapture { pcm, format, buffer, stamp_verified } = opened;
    let PcmCaptureParts { producer, consumer } = match PcmCaptureQueue::split(format) {
        Ok(parts) => parts,
        Err(error) => {
            let _ = ready.send(Err(format!("music input '{name}': {error}")));
            return;
        }
    };
    let fail_open = |message: String| {
        store.lock().expect("PCM observation lock poisoned").watch_stopped(&address, Instant::now(), Some(message.clone()));
        let _ = ready.send(Err(message));
    };
    if let Err(error) = store.lock().expect("PCM observation lock poisoned").watch_started(&address, format, Instant::now()) {
        let _ = ready.send(Err(error));
        return;
    }
    if stamp_verified {
        store.lock().expect("PCM observation lock poisoned").note_stamp_verified(&address);
    }
    let limits = store.lock().expect("PCM observation lock poisoned").limits();
    tracing::info!(
        source = %address,
        name = %name,
        format = ?format,
        buffer_frames = buffer,
        retention_seconds = limits.retention.as_secs(),
        source_bytes = limits.source_bytes,
        artifact_max_bytes = limits.artifact_bytes,
        "music input opened for bounded RAM capture; published only by explicit kj audio keep, no automatic uploads"
    );
    let origin = match take_origin() {
        Ok(origin) => origin,
        Err(error) => return fail_open(format!("music input '{name}': {error}")),
    };
    let epoch_origin_ns = clock.now_ns();
    let counters = Arc::new(ReaderCounters::default());
    let mut reader = Reader::new(producer, ReaderConfig { format, buffer, origin, epoch_origin_ns, warmup: true }, counters.clone(), stop.clone());
    let (startup_tx, startup_rx) = mpsc::channel();
    let mut pcm = pcm;
    let spawned = std::thread::Builder::new().name("kaijutsu-pcm-rd".into()).spawn(move || {
        let _ = startup_tx.send(Startup::Priority(crate::scheduling::set_priority(rt_priority)));
        if let Err(errno) = pcm.start() {
            let _ = startup_tx.send(Startup::Started(Err(format!("cannot start capture: errno {}", errno.0))));
            return StopReason::Io { op: "start", errno };
        }
        let _ = startup_tx.send(Startup::Started(Ok(())));
        reader::run(&mut reader, &mut pcm)
        // `pcm` drops here: the device is closed before the join returns.
    });
    let reader_join = match spawned {
        Ok(join) => join,
        Err(error) => return fail_open(format!("cannot start the capture reader for '{name}': {error}")),
    };
    // Both messages come before the reader loops; a closed channel means it
    // died first.
    let startup = |expected: &str| {
        startup_rx.recv().map_err(|_| format!("the capture reader for '{name}' exited before {expected}"))
    };
    let started = startup("setting its priority").and_then(|first| {
        match first {
            Startup::Priority(Ok(())) if rt_priority == 0 => tracing::warn!(
                source = %address,
                "music input reader runs without real-time priority (--rt-priority 0); a scheduling stall longer than the buffer (about 200 ms) would lose audio"
            ),
            Startup::Priority(Ok(())) => {}
            Startup::Priority(Err(error)) => {
                tracing::warn!(source = %address, "{error}; continuing at the current scheduling priority");
            }
            Startup::Started(_) => return Err("the capture reader skipped its priority report".to_string()),
        }
        match startup("starting the stream")? {
            Startup::Started(Ok(())) => Ok(()),
            Startup::Started(Err(error)) => Err(format!("music input '{name}': {error}")),
            Startup::Priority(_) => Err("the capture reader reported its priority twice".to_string()),
        }
    });
    if let Err(message) = started {
        stop.store(true, Ordering::Relaxed);
        let _ = reader_join.join();
        return fail_open(message);
    }
    // The open may have outlasted the caller's timeout: it has gone, so
    // release the device and the watch rather than hold either.
    if stop.load(Ordering::Relaxed) || ready.send(Ok(())).is_err() {
        stop.store(true, Ordering::Relaxed);
        let _ = reader_join.join();
        store.lock().expect("PCM observation lock poisoned").watch_stopped(&address, Instant::now(), Some("open outlasted its timeout".into()));
        return;
    }
    store.lock().expect("PCM observation lock poisoned").note_stream_playing(&address, Instant::now());
    let mut consumer = consumer;
    let mut drainer = QueueDrainer::new(address.clone(), format);
    let mut health = HealthWatch::new(address.clone());
    let mut counter_log = CounterLog::new();
    let mut skipped_seen = 0u64;
    while !stop.load(Ordering::Relaxed) && !reader_join.is_finished() {
        let now = Instant::now();
        {
            let mut store = store.lock().expect("PCM observation lock poisoned");
            drainer.drain(&mut consumer, &mut store, now);
            // Frames read and discarded in a warm-up are delivery: only the
            // commit is withheld, so the no-frames check must not fire.
            let skipped = counters.warmup_skipped_frames();
            if skipped != skipped_seen {
                skipped_seen = skipped;
                store.note_block_received(&address, now);
            }
            store.note_reader(&address, counters.warming(), counters.warmup_skipped_frames(), counters.xruns());
            health.observe(&store, now);
        }
        counter_log.poll(&address, &counters, now);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Whether we are stopping or the reader died, it must be gone, and its
    // PCM closed, before the watch is finished.
    stop.store(true, Ordering::Relaxed);
    let reason = reader_join.join();
    let stop_error = match reason {
        Ok(StopReason::Requested) => None,
        Ok(reason) => Some(format!("music input capture stopped: {reason:?}")),
        Err(_) => Some("music input capture reader panicked".to_string()),
    };
    let now = Instant::now();
    let mut store = store.lock().expect("PCM observation lock poisoned");
    drainer.drain(&mut consumer, &mut store, now);
    if let Some(error) = &stop_error {
        finish_stopped_capture(&mut store, &address, now, Some(error.clone()), true);
        tracing::warn!(
            source = %address,
            xruns = counters.xruns(),
            suspends = counters.suspends(),
            refused_blocks = counters.refused_blocks(),
            stop_code = counters.stop_code(),
            errno = counters.stop_errno(),
            "{error}"
        );
    } else {
        finish_stopped_capture(&mut store, &address, now, None, false);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;
    use std::sync::Condvar;

    use alsa::pcm::State;
    use kaijutsu_audio::PcmSampleFormat;

    use super::super::alsa_status::StatusSnapshot;
    use super::super::reader::Errno;
    use super::super::OpenState;
    use super::*;
    use crate::log_gate::test_support::captured_lines;

    const RATE: u32 = 48_000;
    const BUFFER: Frames = 9_600;
    const ADDRESS: &str = "pcm:owner";

    fn format() -> PcmFormat {
        PcmFormat { sample_rate: RATE, channels: 1, sample_format: PcmSampleFormat::F32 }
    }

    /// A latch a test opens to let a fake call through.
    #[derive(Clone, Default)]
    struct Gate(Arc<(Mutex<bool>, Condvar)>);

    impl Gate {
        fn open(&self) {
            *self.0 .0.lock().unwrap() = true;
            self.0 .1.notify_all();
        }

        fn pass(&self) {
            let mut open = self.0 .0.lock().unwrap();
            while !*open {
                open = self.0 .1.wait(open).unwrap();
            }
        }
    }

    /// Opens its gate when dropped, so a failed assertion cannot leave the
    /// reader blocked and the handle's drop joining it forever.
    struct OpenOnDrop(Gate);

    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    /// A running stream on the real clock that can be made to block in
    /// `start` or `wait`, and says when it is closed.
    struct ThreadFake {
        started_ns: Option<u64>,
        consumed: AtomicI64,
        closed: Arc<AtomicBool>,
        start_gate: Option<Gate>,
        wait_gate: Option<Gate>,
    }

    impl ThreadFake {
        fn new(closed: Arc<AtomicBool>) -> Self {
            Self { started_ns: None, consumed: AtomicI64::new(0), closed, start_gate: None, wait_gate: None }
        }

        fn avail(&self, now: u64) -> i64 {
            let Some(t) = self.started_ns else { return 0 };
            let produced = ((now - t) as u128 * u128::from(RATE) / 1_000_000_000) as i64;
            (produced - self.consumed.load(Ordering::Relaxed)).clamp(0, BUFFER)
        }
    }

    impl Drop for ThreadFake {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    impl CapturePcm for ThreadFake {
        fn wait(&mut self, _timeout_ms: i32) -> Result<bool, Errno> {
            if let Some(gate) = &self.wait_gate {
                gate.pass();
            }
            std::thread::sleep(Duration::from_millis(1));
            Ok(self.avail(MonotonicNs::now().unwrap().as_nanos()) >= 240)
        }

        fn status(&mut self) -> Result<StatusSnapshot, Errno> {
            let now = MonotonicNs::now().unwrap();
            let avail = self.avail(now.as_nanos());
            Ok(StatusSnapshot { state: State::Running, htstamp: now, trigger: now, avail, delay: avail })
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
            let n = (buf.len() / 4).min(self.avail(MonotonicNs::now().unwrap().as_nanos()) as usize);
            buf[..n * 4].fill(0);
            self.consumed.fetch_add(n as i64, Ordering::Relaxed);
            Ok(n)
        }

        fn prepare(&mut self) -> Result<(), Errno> {
            Ok(())
        }

        fn start(&mut self) -> Result<(), Errno> {
            if let Some(gate) = &self.start_gate {
                gate.pass();
            }
            self.started_ns = MonotonicNs::now().map(MonotonicNs::as_nanos);
            Ok(())
        }

        fn resume(&mut self) -> Result<(), Errno> {
            Ok(())
        }
    }

    fn opener(fake: ThreadFake) -> impl FnOnce() -> Result<OpenedCapture<ThreadFake>, String> + Send + 'static {
        move || Ok(OpenedCapture { pcm: fake, format: format(), buffer: BUFFER, stamp_verified: true })
    }

    fn spawn(fake: ThreadFake, rt_priority: u8) -> PcmInputHandle {
        let store = Arc::new(Mutex::new(PcmHistoryStore::default()));
        spawn_capture(ADDRESS.into(), "fake".into(), KernelClockHandle::new(), store, rt_priority, opener(fake)).unwrap()
    }

    /// Poll the open until it leaves `Opening`, for at most `limit`.
    fn settle(handle: &mut PcmInputHandle, limit: Duration) -> OpenState {
        let end = Instant::now() + limit;
        loop {
            let state = handle.open_state(Instant::now());
            if state != OpenState::Opening || Instant::now() >= end {
                return state;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(3);
        while !done() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn open_is_reported_only_after_the_reader_has_started_the_stream() {
        let start_gate = Gate::default();
        let mut fake = ThreadFake::new(Arc::new(AtomicBool::new(false)));
        fake.start_gate = Some(start_gate.clone());
        let mut handle = spawn(fake, 0);
        // Declared after the handle, so it drops first and frees the reader.
        let _release = OpenOnDrop(start_gate.clone());
        // The owner has opened and registered; the reader is inside start().
        let early = settle(&mut handle, Duration::from_millis(300));
        assert_eq!(early, OpenState::Opening, "ready before the stream started");
        start_gate.open();
        assert_eq!(settle(&mut handle, Duration::from_secs(3)), OpenState::Open);
        handle.shutdown();
        assert!(handle.finished());
    }

    #[test]
    fn a_priority_failure_is_a_warning_and_the_input_still_opens() {
        // 100 is not a priority `set_priority` accepts, and it fails before
        // any syscall, so this needs no privilege either way.
        let closed = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let owner = Owner {
            address: ADDRESS.into(),
            name: "fake".into(),
            clock: KernelClockHandle::new(),
            store: Arc::new(Mutex::new(PcmHistoryStore::default())),
            rt_priority: 100,
            stop: stop.clone(),
            ready: ready_tx,
        };
        let ready = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let result = ready_rx.recv_timeout(Duration::from_secs(3));
                stop.store(true, Ordering::Relaxed);
                result
            }
        });
        // `captured_lines` sees this thread's logs, so the owner runs here.
        let lines = captured_lines(|| run_owner(owner, opener(ThreadFake::new(closed.clone()))));
        assert_eq!(ready.join().unwrap(), Ok(Ok(())), "a priority failure must not fail the open");
        let warning = lines.iter().find(|line| line.contains("WARN") && line.contains("RT priority")).unwrap_or_else(|| panic!("no warning: {lines:#?}"));
        assert!(warning.contains("continuing at the current scheduling priority"), "{warning}");
        assert!(closed.load(Ordering::SeqCst), "the PCM is closed when the owner returns");
    }

    #[test]
    fn inventory_carries_the_warm_up_state_and_skipped_frames() {
        let store = Arc::new(Mutex::new(PcmHistoryStore::default()));
        let mut handle = spawn_capture(
            ADDRESS.into(), "fake".into(), KernelClockHandle::new(), store.clone(), 0,
            opener(ThreadFake::new(Arc::new(AtomicBool::new(false)))),
        )
        .unwrap();
        assert_eq!(settle(&mut handle, Duration::from_secs(3)), OpenState::Open);
        let status = || store.lock().unwrap().inventory(Instant::now()).remove(0);
        wait_until("skipped frames to reach the inventory", || status().warmup_skipped_frames > 0);
        assert!(status().warming || status().warmup_skipped_frames > 0);
        // A nominal-rate stream settles after the 200 ms span plus the run.
        wait_until("warm-up to finish", || !status().warming);
        assert!(status().warmup_skipped_frames > 0, "the skipped frames stay reported");
        handle.shutdown();
    }

    #[test]
    fn frames_read_during_a_warm_up_count_as_delivery_for_the_health_check() {
        // Deploy 2026-12-19: a warm-up after an xrun withheld committed blocks
        // for over a second and HealthWatch logged "no frames ... reopening".
        // The device is delivering during a warm-up; only commits are withheld.
        let store = Arc::new(Mutex::new(PcmHistoryStore::default()));
        let mut handle = spawn_capture(
            ADDRESS.into(), "fake".into(), KernelClockHandle::new(), store.clone(), 0,
            opener(ThreadFake::new(Arc::new(AtomicBool::new(false)))),
        )
        .unwrap();
        assert_eq!(settle(&mut handle, Duration::from_secs(3)), OpenState::Open);
        let status = || store.lock().unwrap().inventory(Instant::now()).remove(0);
        wait_until("a warm-up read", || status().warmup_skipped_frames > 0);
        assert!(status().warming, "still warming: nothing committed yet");
        let health = store.lock().unwrap().source_health(ADDRESS, Instant::now()).unwrap();
        assert_eq!(health.state, crate::pcm_history::PcmSourceState::Flowing, "{health:?}");
        handle.shutdown();
    }

    #[test]
    fn a_reader_without_rt_priority_says_so_once_at_open() {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let owner = Owner {
            address: ADDRESS.into(),
            name: "fake".into(),
            clock: KernelClockHandle::new(),
            store: Arc::new(Mutex::new(PcmHistoryStore::default())),
            rt_priority: 0,
            stop: stop.clone(),
            ready: ready_tx,
        };
        let stopper = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let _ = ready_rx.recv_timeout(Duration::from_secs(3));
                stop.store(true, Ordering::Relaxed);
            }
        });
        let lines = captured_lines(|| run_owner(owner, opener(ThreadFake::new(Arc::new(AtomicBool::new(false))))));
        stopper.join().unwrap();
        let warnings: Vec<_> = lines.iter().filter(|line| line.contains("without real-time priority")).collect();
        assert_eq!(warnings.len(), 1, "{lines:#?}");
        assert!(warnings[0].contains("WARN"));
    }

    #[test]
    fn finished_means_the_reader_has_exited_and_the_pcm_is_closed() {
        let wait_gate = Gate::default();
        let closed = Arc::new(AtomicBool::new(false));
        let mut fake = ThreadFake::new(closed.clone());
        fake.wait_gate = Some(wait_gate.clone());
        let mut handle = spawn(fake, 0);
        let _release = OpenOnDrop(wait_gate.clone());
        assert_eq!(settle(&mut handle, Duration::from_secs(3)), OpenState::Open);
        // Stop with the reader stuck in a wait: the owner must wait for it.
        handle.stop.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(150));
        assert!(!handle.finished(), "finished before the reader exited");
        assert!(!closed.load(Ordering::SeqCst));
        wait_gate.open();
        wait_until("the owner to finish", || handle.finished());
        assert!(closed.load(Ordering::SeqCst), "finished() was true with the PCM still open");
    }

    #[test]
    fn shutdown_gives_up_on_a_reader_stuck_in_the_device_and_keeps_it_unfinished() {
        let wait_gate = Gate::default();
        let closed = Arc::new(AtomicBool::new(false));
        let mut fake = ThreadFake::new(closed.clone());
        fake.wait_gate = Some(wait_gate.clone());
        let mut handle = spawn(fake, 0);
        let _release = OpenOnDrop(wait_gate.clone());
        assert_eq!(settle(&mut handle, Duration::from_secs(3)), OpenState::Open);
        handle.join_deadline = Duration::from_millis(100);
        // The reader is blocked inside the device; shutdown must come back.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            handle.shutdown();
            let _ = tx.send(handle);
        });
        let handle = rx.recv_timeout(Duration::from_secs(1)).expect("shutdown blocked on a stuck reader");
        assert!(!handle.finished(), "still running: the card stays busy");
        assert!(!closed.load(Ordering::SeqCst));
        wait_gate.open();
        wait_until("the stuck reader to exit", || handle.finished());
        assert!(closed.load(Ordering::SeqCst));
    }
}
