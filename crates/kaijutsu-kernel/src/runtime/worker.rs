//! Kernel-owned executor for commands, model turns, background work, and
//! lifecycle bursts. It outlives submitting transports and supports reentrant
//! calls on the kaish stack.
//!
//! Admission is partitioned into three classes ([`PoolClass`]) with independent
//! bounded counters, separate supervisor queues, and a reserved `Burst` thread
//! lane (when `threads >= 2`) so long-lived `Turn` leases and sheddable
//! `Background` tasks can never starve latency-critical `Burst` work (`tick`,
//! `rotate`, `done`, hooks, rc lifecycles, and foreground `kj` verbs).
//!
//! Each worker thread is a current-thread runtime with a `LocalSet`, so task
//! futures stay on the thread that started them; a supervisor thread receives
//! submitted work and dispatches by class priority (`Burst`, `Turn`,
//! `Background`). See `docs/time.md` and `docs/runtime-and-metabolism.md`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use futures::FutureExt;
use tokio_util::sync::CancellationToken;

type Work = Box<dyn FnOnce(CancellationToken) -> Pin<Box<dyn Future<Output = ()>>> + Send>;

/// Threads in a pool whose size no caller states. Four threads spread the work
/// a kernel runs at once without reserving a core per thread on a large host.
pub(crate) fn default_pool_threads() -> usize {
    std::thread::available_parallelism().map(|count| count.get()).unwrap_or(1).min(4)
}

/// Top-level reservations the `Turn` class holds at once, running or queued.
pub(crate) const TURN_ADMISSION_CAPACITY: usize = 32;

/// Top-level reservations the `Burst` class holds at once, running or queued.
/// Bounds accepted burst work (`tick`, `rotate`, `done`, hooks, rc lifecycles,
/// foreground `kj`/shell), independent of thread count.
pub(crate) const BURST_ADMISSION_CAPACITY: usize = 64;

/// Top-level reservations the `Background` class holds at once, running or
/// queued. Sheddable best-effort work (`summarizer`, `reviewer_wake`, glosses,
/// indexing/GC passes).
pub(crate) const BACKGROUND_ADMISSION_CAPACITY: usize = 32;

/// Default burst admission capacity (kept under the historical constant name for
/// existing in-crate tests).
#[cfg(test)]
pub(crate) const ADMISSION_CAPACITY: usize = BURST_ADMISSION_CAPACITY;

/// Independent admission class in [`RuntimePool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolClass {
    /// Long-lived autonomous or interactive inference leases.
    Turn,
    /// Latency-critical short bursts: `tick`, `rotate`, `done`, hooks,
    /// nested RC trampoline hops, and foreground `kj` / shell verbs.
    Burst,
    /// Best-effort, sheddable background work: `summarizer`, `reviewer_wake`,
    /// glossing, and indexing/GC passes.
    Background,
}

impl PoolClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Burst => "burst",
            Self::Background => "background",
        }
    }

    const fn capacity(self) -> usize {
        match self {
            Self::Turn => TURN_ADMISSION_CAPACITY,
            Self::Burst => BURST_ADMISSION_CAPACITY,
            Self::Background => BACKGROUND_ADMISSION_CAPACITY,
        }
    }
}

/// Zero-lock snapshot of one [`PoolClass`]'s load and counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolClassStats {
    pub capacity: usize,
    /// Top-level reservations currently held (queued + running + unspent slots).
    pub reserved: usize,
    /// Tasks currently waiting in the supervisor queue before thread dispatch.
    pub queued: usize,
    /// Tasks currently running on worker threads (includes local re-entry).
    pub active: usize,
    /// Total tasks spawned onto this class since pool start (includes local re-entry).
    pub dispatched_total: u64,
    /// Total admission refusals due to capacity since pool start.
    pub refused_total: u64,
}

/// Zero-lock snapshot of all three [`PoolClass`] lanes for telemetry
/// (`SystemWeather`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolQueueDepths {
    pub turn: PoolClassStats,
    pub burst: PoolClassStats,
    pub background: PoolClassStats,
}

struct ClassMetrics {
    capacity: usize,
    reserved: AtomicUsize,
    queued: AtomicUsize,
    active: AtomicUsize,
    dispatched_total: AtomicU64,
    refused_total: AtomicU64,
}

impl ClassMetrics {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            reserved: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            dispatched_total: AtomicU64::new(0),
            refused_total: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> PoolClassStats {
        PoolClassStats {
            capacity: self.capacity,
            reserved: self.reserved.load(Ordering::Relaxed),
            queued: self.queued.load(Ordering::Relaxed),
            active: self.active.load(Ordering::Relaxed),
            dispatched_total: self.dispatched_total.load(Ordering::Relaxed),
            refused_total: self.refused_total.load(Ordering::Relaxed),
        }
    }
}

/// Keeps `metrics.reserved` and the bounded admission permit paired until the
/// unspent [`RuntimeSlot`] is dropped or the admitted task completes (even on
/// factory panic).
struct ReservationGuard {
    _permit: tokio::sync::mpsc::OwnedPermit<()>,
    metrics: Arc<ClassMetrics>,
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        self.metrics.reserved.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Owned handle to a top-level pool reservation permit. Dropping it releases
/// the class admission permit and decrements `reserved`. Tasks normally let
/// [`RuntimeSlot::spawn`] hold it until task completion; tasks that spawn a
/// successor in their own class right before exiting (such as a finishing
/// `Turn` handing off to `wake_undelivered_input`) can take ownership via
/// [`RuntimeSlot::spawn_with_permit`] and call [`Self::release`] before the
/// handoff so a full class does not refuse its own successor.
pub(crate) struct SlotPermit(Option<ReservationGuard>);

impl SlotPermit {
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self(None)
    }

    pub(crate) fn release(&mut self) {
        self.0.take();
    }
}

/// Tracks active task execution on a worker thread and decrements on drop so
/// panics and cancellations never leak the count.
struct ActiveGuard(Arc<ClassMetrics>);

impl ActiveGuard {
    fn enter(metrics: Arc<ClassMetrics>) -> Self {
        metrics.active.fetch_add(1, Ordering::Relaxed);
        Self(metrics)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One pool thread's work channel and the count of work assigned to it.
/// The count rises when work is sent and falls when the task finishes, so
/// [`pick_thread`] reads assigned work rather than only started work.
struct ThreadHandle {
    work: tokio::sync::mpsc::UnboundedSender<Work>,
    assigned: Arc<AtomicUsize>,
}

impl ThreadHandle {
    /// Count the work against its thread before sending it, so a burst of
    /// dispatches spreads instead of piling onto one unread queue.
    fn send(&self, work: Work) -> Result<(), String> {
        self.assigned.fetch_add(1, Ordering::SeqCst);
        if self.work.send(work).is_err() {
            self.assigned.fetch_sub(1, Ordering::SeqCst);
            return Err("runtime worker stopped before accepting work".into());
        }
        Ok(())
    }
}

/// A pool thread's own work channel, held weakly. The supervisor owns the one
/// strong sender per thread, so dropping it still closes the channel and ends
/// the thread's drain.
#[derive(Clone)]
struct WeakThreadHandle {
    work: tokio::sync::mpsc::WeakUnboundedSender<Work>,
    assigned: Arc<AtomicUsize>,
}

impl WeakThreadHandle {
    fn upgrade(&self) -> Result<ThreadHandle, String> {
        self.work
            .upgrade()
            .map(|work| ThreadHandle { work, assigned: self.assigned.clone() })
            .ok_or_else(|| "runtime worker stopped before accepting work".into())
    }
}

thread_local! {
    /// The work channel of the pool thread running this code, set before the
    /// thread's runtime starts. Reentrant submission reads it and sends to its
    /// own thread, so a task waiting for nested work never waits for a slot
    /// the pool gave to another caller.
    ///
    /// A thread-local, not a task-local: `tokio::spawn`ed tasks such as broker
    /// pump loops and flush timers run on a pool thread's runtime but outside
    /// its `LocalSet`, and the free `tokio::task::spawn_local` panics there.
    /// This is the crate's only production thread-local; nothing else may read
    /// or write it, because a value left on a thread that is not a pool thread
    /// would send work to a thread that is not draining it.
    static POOL_THREAD: std::cell::OnceCell<WeakThreadHandle> = const { std::cell::OnceCell::new() };
}

/// The pool thread this code runs on (held weakly so an unspent local
/// [`RuntimeSlot`] cannot keep the worker channel open past shutdown), or
/// `None` off the pool and once the supervisor has dropped this thread's
/// channel.
fn current_pool_thread() -> Option<WeakThreadHandle> {
    POOL_THREAD
        .try_with(|cell| {
            cell.get().and_then(|handle| {
                handle.work.upgrade().map(|_| handle.clone())
            })
        })
        .ok()
        .flatten()
}

enum ThreadEvent {
    Completed(Result<(), tokio::task::JoinError>),
    Work(Option<Work>),
}

// Reap completed tasks before admitting more queued work so a busy producer
// cannot postpone failure detection and retain finished tasks indefinitely.
async fn next_thread_event(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<Work>,
    tasks: &mut tokio::task::JoinSet<()>,
) -> ThreadEvent {
    tokio::select! {
        biased;
        result = tasks.join_next(), if !tasks.is_empty() => {
            ThreadEvent::Completed(result.expect("a nonempty JoinSet has a next task"))
        }
        work = receiver.recv() => ThreadEvent::Work(work),
    }
}

/// One pool thread. Its loop ends when the supervisor drops its channel, so
/// nothing the supervisor dispatched can arrive after the thread has stopped
/// reading. Failures are returned for the supervisor to aggregate.
fn run_pool_thread(
    stopped: CancellationToken,
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<Work>,
    assigned: Arc<AtomicUsize>,
    own: tokio::sync::mpsc::WeakUnboundedSender<Work>,
    started: std::sync::mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => { let _ = started.send(Err(error.to_string())); return Err(error.to_string()); }
    };
    let _entered = runtime.enter();
    let local = tokio::task::LocalSet::new();
    let _ = POOL_THREAD.with(|cell| cell.set(WeakThreadHandle { work: own, assigned: assigned.clone() }));
    if started.send(Ok(())).is_err() { return Err("runtime worker startup receiver disappeared".into()); }
    local.block_on(&runtime, async move {
        let mut tasks = tokio::task::JoinSet::new();
        let mut failures = Vec::new();
        loop {
            match next_thread_event(&mut receiver, &mut tasks).await {
                ThreadEvent::Work(Some(work)) => { tasks.spawn_local(work(stopped.child_token())); }
                ThreadEvent::Work(None) => break,
                ThreadEvent::Completed(result) => {
                    assigned.fetch_sub(1, Ordering::SeqCst);
                    if let Err(error) = result {
                        tracing::error!("runtime task failed: {error}");
                        failures.push(error.to_string());
                        // The pool shares one token, so a failed task stops
                        // admission on every thread rather than only this one.
                        stopped.cancel();
                    }
                }
            }
        }
        // Keep the runtime alive through command settlement and turn
        // finalization; the supervisor has already stopped sending.
        while let Some(result) = tasks.join_next().await {
            assigned.fetch_sub(1, Ordering::SeqCst);
            if let Err(error) = result {
                tracing::error!("runtime task failed during shutdown: {error}");
                failures.push(error.to_string());
            }
        }
        if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
    })
}

struct PoolThread {
    handle: ThreadHandle,
    thread: std::thread::JoinHandle<Result<(), String>>,
}

fn start_pool_thread(name: String, shutdown: &CancellationToken) -> Result<PoolThread, String> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<Work>();
    let assigned = Arc::new(AtomicUsize::new(0));
    let (started, ready) = std::sync::mpsc::sync_channel(1);
    let (stopped, own, counter) = (shutdown.clone(), sender.downgrade(), assigned.clone());
    let thread = crate::spawn_kaish_thread(name, move || {
        run_pool_thread(stopped, receiver, counter, own, started)
    }).map_err(|error| error.to_string())?;
    ready.recv().map_err(|_| "runtime worker stopped during startup".to_string())??;
    Ok(PoolThread { handle: ThreadHandle { work: sender, assigned }, thread })
}

/// Choose the thread for one piece of top-level work within `range`:
/// fewest pieces already assigned, ties to the lowest index.
fn pick_thread(threads: &[PoolThread], range: std::ops::Range<usize>) -> usize {
    let start = range.start.min(threads.len().saturating_sub(1));
    let end = range.end.clamp(start + 1, threads.len());
    threads[start..end].iter().enumerate()
        .min_by_key(|(_, thread)| thread.handle.assigned.load(Ordering::SeqCst))
        .map(|(offset, _)| start + offset)
        .expect("a runtime pool has at least one thread")
}

fn dispatch_class(threads: &[PoolThread], burst_reserved: usize, class: PoolClass, metrics: &ClassMetrics, work: Work) {
    metrics.queued.fetch_sub(1, Ordering::Relaxed);
    // When `burst_reserved > 0` (`threads >= 2`), `Burst` is confined strictly
    // to `0..burst_reserved` so a blocked general `Turn`/`Background` thread can
    // never receive a `Burst` task, while `Turn` and `Background` stay strictly
    // on `burst_reserved..threads.len()`.
    let range = match class {
        PoolClass::Burst if burst_reserved > 0 => 0..burst_reserved,
        PoolClass::Burst => 0..threads.len(),
        PoolClass::Turn | PoolClass::Background => burst_reserved..threads.len(),
    };
    let index = pick_thread(threads, range);
    match threads[index].handle.send(work) {
        Ok(()) => { metrics.dispatched_total.fetch_add(1, Ordering::Relaxed); }
        Err(error) => {
            tracing::error!("runtime worker thread {index} refused dispatched {class:?} work: {error}");
        }
    }
}

/// One reservation, taken before a caller writes anything durable
/// (`docs/time.md`, rule 1). Local re-entry (rule 3) needs no reservation and
/// carries a weak handle to the parent thread instead (so an unspent local slot
/// never keeps a worker channel open past shutdown), spawning a fresh top-level
/// task on the parent's `LocalSet` so parent-awaiting-child never deadlocks and
/// nested RC trampolines stay flat on the call stack. A top-level caller
/// carries a [`ReservationGuard`] whose permit stays alive for the admitted
/// task's whole run.
enum RuntimeSlotInner {
    Local {
        thread: WeakThreadHandle,
        metrics: Arc<ClassMetrics>,
    },
    Reserved {
        reservation: ReservationGuard,
        queue: tokio::sync::mpsc::UnboundedSender<Work>,
    },
}

/// A held place in the runtime pool, reserved before its caller's durable
/// write and spent afterward with [`RuntimeSlot::spawn`]. The type is public
/// so a caller in another crate (the beat scheduler) can hold one across its
/// own write and hand it to the kaijutsu-kernel call that spends it; its
/// construction and spending stay crate-private.
pub struct RuntimeSlot(RuntimeSlotInner);

impl RuntimeSlot {
    /// Spend the reservation on `work`. Local re-entry sends directly to the
    /// owning thread; a top-level reservation moves its permit into the task
    /// so it drops — releasing capacity — only when the task finishes.
    pub(crate) fn spawn<F, W>(self, work: W) -> Result<(), String>
    where F: Future<Output = ()> + 'static, W: FnOnce(CancellationToken) -> F + Send + 'static {
        self.spawn_with_permit(move |stop, _permit| async move {
            let _permit = _permit;
            work(stop).await;
        })
    }

    /// Like [`Self::spawn`], passing the owned [`SlotPermit`] to `work` so a
    /// finishing task can release its own reservation right before spawning a
    /// successor in the same class.
    pub(crate) fn spawn_with_permit<F, W>(self, work: W) -> Result<(), String>
    where F: Future<Output = ()> + 'static, W: FnOnce(CancellationToken, SlotPermit) -> F + Send + 'static {
        match self.0 {
            RuntimeSlotInner::Local { thread, metrics } => {
                let thread = thread.upgrade()?;
                let send_metrics = metrics.clone();
                let work: Work = Box::new(move |stop| {
                    Box::pin(async move {
                        let _active = ActiveGuard::enter(metrics);
                        work(stop, SlotPermit(None)).await;
                    })
                });
                thread.send(work)?;
                send_metrics.dispatched_total.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            RuntimeSlotInner::Reserved { reservation, queue } => {
                let metrics = reservation.metrics.clone();
                metrics.queued.fetch_add(1, Ordering::Relaxed);
                let send_metrics = metrics.clone();
                let work: Work = Box::new(move |stop| {
                    Box::pin(async move {
                        let _active = ActiveGuard::enter(metrics);
                        work(stop, SlotPermit(Some(reservation))).await;
                    })
                });
                if queue.send(work).is_err() {
                    send_metrics.queued.fetch_sub(1, Ordering::Relaxed);
                    return Err("runtime worker stopped before accepting work".to_string());
                }
                Ok(())
            }
        }
    }
}

struct ClassReceivers {
    turn: tokio::sync::mpsc::UnboundedReceiver<Work>,
    burst: tokio::sync::mpsc::UnboundedReceiver<Work>,
    background: tokio::sync::mpsc::UnboundedReceiver<Work>,
}

struct ClassMetricsSet {
    turn: Arc<ClassMetrics>,
    burst: Arc<ClassMetrics>,
    background: Arc<ClassMetrics>,
}

/// Receive submitted work across the three class queues and hand each piece to
/// a thread in biased priority order (`Burst`, `Turn`, `Background`). The
/// supervisor runs on its own thread so a task that blocks its thread cannot
/// stall dispatch for the rest of the pool.
fn run_supervisor(
    stopped: CancellationToken,
    mut queues: ClassReceivers,
    metrics: ClassMetricsSet,
    burst_reserved: usize,
    threads: Vec<PoolThread>,
    started: std::sync::mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => {
            if started.send(Ok(())).is_err() {
                stopped.cancel();
                failures.push("runtime supervisor startup receiver disappeared".into());
            } else {
                runtime.block_on(async {
                    loop {
                        tokio::select! {
                            biased;
                            _ = stopped.cancelled() => break,
                            work = queues.burst.recv() => match work {
                                Some(work) => dispatch_class(&threads, burst_reserved, PoolClass::Burst, &metrics.burst, work),
                                None => break,
                            },
                            work = queues.turn.recv() => match work {
                                Some(work) => dispatch_class(&threads, burst_reserved, PoolClass::Turn, &metrics.turn, work),
                                None => break,
                            },
                            work = queues.background.recv() => match work {
                                Some(work) => dispatch_class(&threads, burst_reserved, PoolClass::Background, &metrics.background, work),
                                None => break,
                            },
                        }
                    }
                    // Refuse further submissions, hand the accepted ones to their
                    // threads in priority order, then let each thread drain by dropping
                    // its channel.
                    queues.burst.close();
                    queues.turn.close();
                    queues.background.close();
                    stopped.cancel();
                    while let Some(work) = queues.burst.recv().await {
                        dispatch_class(&threads, burst_reserved, PoolClass::Burst, &metrics.burst, work);
                    }
                    while let Some(work) = queues.turn.recv().await {
                        dispatch_class(&threads, burst_reserved, PoolClass::Turn, &metrics.turn, work);
                    }
                    while let Some(work) = queues.background.recv().await {
                        dispatch_class(&threads, burst_reserved, PoolClass::Background, &metrics.background, work);
                    }
                });
            }
        }
        Err(error) => {
            let _ = started.send(Err(error.to_string()));
            stopped.cancel();
            failures.push(error.to_string());
        }
    }
    let (handles, joins): (Vec<_>, Vec<_>) =
        threads.into_iter().map(|thread| (thread.handle, thread.thread)).unzip();
    drop(handles);
    for (index, join) in joins.into_iter().enumerate() {
        match join.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(error),
            Err(_) => failures.push(format!("runtime worker thread {index} panicked")),
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(format!("runtime worker failed: {}", failures.join("; "))) }
}

struct ClassLane {
    queue: tokio::sync::mpsc::UnboundedSender<Work>,
    /// Bounded admission channel; never sent through, used strictly as an owned
    /// semaphore via `try_reserve_owned()`.
    admission: tokio::sync::mpsc::Sender<()>,
    _admission_receiver: tokio::sync::mpsc::Receiver<()>,
    metrics: Arc<ClassMetrics>,
}

impl ClassLane {
    fn new(class: PoolClass) -> (Self, tokio::sync::mpsc::UnboundedReceiver<Work>) {
        let capacity = class.capacity();
        let (queue, receiver) = tokio::sync::mpsc::unbounded_channel::<Work>();
        let (admission, admission_receiver) = tokio::sync::mpsc::channel::<()>(capacity);
        let metrics = Arc::new(ClassMetrics::new(capacity));
        (
            Self { queue, admission, _admission_receiver: admission_receiver, metrics },
            receiver,
        )
    }
}

pub(crate) struct RuntimePool {
    turn: ClassLane,
    burst: ClassLane,
    background: ClassLane,
    shutdown: CancellationToken,
    worker_threads: usize,
    /// Every thread the pool owns, the supervisor included, so [`Self::join`]
    /// refuses a caller that would be waiting for itself.
    threads: Vec<std::thread::ThreadId>,
    joined: futures::future::Shared<futures::future::BoxFuture<'static, Result<(), String>>>,
}

impl RuntimePool {
    /// Start `threads` worker threads and the supervisor that feeds them.
    /// When `threads >= 2`, one thread is reserved exclusively for top-level
    /// `Burst` work so blocked `Turn` / `Background` threads cannot stall
    /// `tick`, `rotate`, `done`, hooks, or foreground `kj`.
    pub(crate) fn start(threads: usize, shutdown: CancellationToken) -> Result<Self, String> {
        let threads = threads.max(1);
        let burst_reserved = usize::from(threads >= 2);
        let (turn, turn_rx) = ClassLane::new(PoolClass::Turn);
        let (burst, burst_rx) = ClassLane::new(PoolClass::Burst);
        let (background, background_rx) = ClassLane::new(PoolClass::Background);
        let mut pool: Vec<PoolThread> = Vec::with_capacity(threads);
        let mut ids = Vec::with_capacity(threads + 1);
        for index in 0..threads {
            let name = if index < burst_reserved {
                format!("kernel-runtime-burst-{index}")
            } else {
                format!("kernel-runtime-{}", index - burst_reserved)
            };
            match start_pool_thread(name, &shutdown) {
                Ok(thread) => { ids.push(thread.thread.thread().id()); pool.push(thread); }
                Err(error) => {
                    shutdown.cancel();
                    let (handles, joins): (Vec<_>, Vec<_>) =
                        pool.into_iter().map(|thread| (thread.handle, thread.thread)).unzip();
                    drop(handles);
                    for join in joins { let _ = join.join(); }
                    return Err(error);
                }
            }
        }
        let stopped = shutdown.clone();
        let metrics = ClassMetricsSet {
            turn: turn.metrics.clone(),
            burst: burst.metrics.clone(),
            background: background.metrics.clone(),
        };
        let queues = ClassReceivers { turn: turn_rx, burst: burst_rx, background: background_rx };
        let (sup_started, sup_ready) = std::sync::mpsc::sync_channel(1);
        let supervisor = crate::spawn_kaish_thread("kernel-runtime-pool", move || {
            run_supervisor(stopped, queues, metrics, burst_reserved, pool, sup_started)
        }).map_err(|error| { shutdown.cancel(); error.to_string() })?;
        if let Err(error) = sup_ready
            .recv()
            .map_err(|_| "runtime supervisor stopped during startup".to_string())
            .and_then(|res| res)
        {
            shutdown.cancel();
            let _ = supervisor.join();
            return Err(error);
        }
        ids.push(supervisor.thread().id());
        let joined = async move {
            tokio::task::spawn_blocking(move || supervisor.join().map_err(|_| "runtime worker supervisor panicked".to_string())?)
                .await.map_err(|error| format!("runtime worker join failed: {error}"))?
        }.boxed().shared();
        Ok(Self {
            turn,
            burst,
            background,
            shutdown,
            worker_threads: threads,
            threads: ids,
            joined,
        })
    }

    pub(crate) fn worker_threads(&self) -> usize { self.worker_threads }

    fn lane(&self, class: PoolClass) -> &ClassLane {
        match class {
            PoolClass::Turn => &self.turn,
            PoolClass::Burst => &self.burst,
            PoolClass::Background => &self.background,
        }
    }

    /// Zero-lock snapshot of per-class reservations, queue depths, active
    /// counts, total dispatches, and refusals.
    pub(crate) fn queue_depths(&self) -> PoolQueueDepths {
        PoolQueueDepths {
            turn: self.turn.metrics.snapshot(),
            burst: self.burst.metrics.snapshot(),
            background: self.background.metrics.snapshot(),
        }
    }

    /// Take one reservation in `class`, before the caller writes anything
    /// durable (`docs/time.md`, rule 1). Local re-entry (rule 3) needs none:
    /// work submitted from a pool thread runs as a fresh top-level task on
    /// that same thread, so a task waiting for its child never waits on a
    /// permit the pool gave to someone else. A refusal here is immediate —
    /// never a wait (rule 2).
    pub(crate) fn reserve_class(&self, class: PoolClass) -> Result<RuntimeSlot, String> {
        if self.shutdown.is_cancelled() { return Err("runtime worker is shut down".into()); }
        let lane = self.lane(class);
        match current_pool_thread() {
            Some(thread) => Ok(RuntimeSlot(RuntimeSlotInner::Local {
                thread,
                metrics: lane.metrics.clone(),
            })),
            None => self.reserve_admitted(class),
        }
    }

    /// Take a top-level admission reservation in `class` even when called from
    /// a pool thread, for detached work (such as optional UI glosses) that no
    /// parent task awaits and that must count against the class capacity.
    pub(crate) fn reserve_admitted(&self, class: PoolClass) -> Result<RuntimeSlot, String> {
        if self.shutdown.is_cancelled() { return Err("runtime worker is shut down".into()); }
        let lane = self.lane(class);
        let permit = lane.admission.clone().try_reserve_owned().map_err(|_| {
            lane.metrics.refused_total.fetch_add(1, Ordering::Relaxed);
            format!(
                "kernel runtime worker {} pool is at capacity ({} admitted reservations already \
                 running or queued); refused — see docs/runtime-and-metabolism.md",
                class.as_str(),
                lane.metrics.capacity,
            )
        })?;
        lane.metrics.reserved.fetch_add(1, Ordering::Relaxed);
        Ok(RuntimeSlot(RuntimeSlotInner::Reserved {
            reservation: ReservationGuard { _permit: permit, metrics: lane.metrics.clone() },
            queue: lane.queue.clone(),
        }))
    }

    /// Reserve a top-level `Turn` permit even when called from a pool thread:
    /// turns are detached (no pool task synchronously awaits a turn it starts),
    /// must always count against [`TURN_ADMISSION_CAPACITY`], and must dispatch
    /// onto general threads (`>= burst_reserved`) rather than locally
    /// re-entering `kernel-runtime-burst-0`.
    pub(crate) fn reserve_turn(&self) -> Result<RuntimeSlot, String> {
        self.reserve_admitted(PoolClass::Turn)
    }

    pub(crate) fn reserve_burst(&self) -> Result<RuntimeSlot, String> {
        self.reserve_class(PoolClass::Burst)
    }

    pub(crate) fn reserve_background(&self) -> Result<RuntimeSlot, String> {
        self.reserve_class(PoolClass::Background)
    }

    /// Reserve and spend a `Burst` slot in one call.
    pub(crate) fn submit<F, W>(&self, work: W) -> Result<(), String>
    where F: Future<Output = ()> + 'static, W: FnOnce(CancellationToken) -> F + Send + 'static {
        self.reserve_burst()?.spawn(work)
    }

    /// Reserve and spend a slot in `class` in one call.
    #[allow(dead_code)]
    pub(crate) fn submit_class<F, W>(&self, class: PoolClass, work: W) -> Result<(), String>
    where F: Future<Output = ()> + 'static, W: FnOnce(CancellationToken) -> F + Send + 'static {
        match class {
            PoolClass::Turn => self.reserve_turn(),
            PoolClass::Burst => self.reserve_burst(),
            PoolClass::Background => self.reserve_background(),
        }?.spawn(work)
    }

    /// Reserve and spend a `Background` slot in one call.
    pub(crate) fn spawn_background<F, W>(&self, work: W) -> Result<(), String>
    where F: Future<Output = ()> + 'static, W: FnOnce(CancellationToken) -> F + Send + 'static {
        self.reserve_background()?.spawn(work)
    }

    pub(crate) fn stop(&self) { self.shutdown.cancel(); }

    pub(crate) async fn join(&self) -> Result<(), String> {
        if self.threads.contains(&std::thread::current().id()) {
            return Err("runtime worker cannot wait for its own shutdown".into());
        }
        self.joined.clone().await
    }
}

impl Drop for RuntimePool {
    fn drop(&mut self) { self.stop(); }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::ThreadId;
    use tokio::sync::oneshot;

    /// Every wait a pool test makes is bounded, so a pool that never dispatches
    /// fails the test instead of hanging the suite.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

    /// Occupy one task slot on some pool thread: the task reports the thread it
    /// runs on and then waits for its release, holding the slot without
    /// blocking the thread.
    async fn occupy(kernel: &crate::Kernel) -> (ThreadId, oneshot::Sender<()>) {
        let (entered, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        kernel.spawn_runtime_task(move |_| async move {
            entered.send(std::thread::current().id()).unwrap();
            let _ = held.await;
        }).unwrap();
        let thread = tokio::time::timeout(WAIT, running).await.expect("the pool must run submitted work").unwrap();
        (thread, release)
    }

    /// Occupy one `Turn` task slot on a general pool thread.
    async fn occupy_turn(kernel: &crate::Kernel) -> (ThreadId, oneshot::Sender<()>) {
        let (entered, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        kernel.spawn_turn_task(move |_| async move {
            entered.send(std::thread::current().id()).unwrap();
            let _ = held.await;
        }).unwrap();
        let thread = tokio::time::timeout(WAIT, running).await.expect("the pool must run submitted work").unwrap();
        (thread, release)
    }

    /// Occupy a whole thread: the task blocks the thread until released, so
    /// work dispatched to it stays queued.
    async fn block_thread(kernel: &crate::Kernel) -> (ThreadId, std::sync::mpsc::Sender<()>) {
        let (entered, running) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        kernel.spawn_runtime_task(move |_| async move {
            entered.send(std::thread::current().id()).unwrap();
            held.recv().unwrap();
        }).unwrap();
        let thread = tokio::time::timeout(WAIT, running).await.expect("the pool must run submitted work").unwrap();
        (thread, release)
    }

    /// Occupy a whole general (`Turn`) thread until released.
    async fn block_turn_thread(kernel: &crate::Kernel) -> (ThreadId, std::sync::mpsc::Sender<()>) {
        let (entered, running) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        kernel.spawn_turn_task(move |_| async move {
            entered.send(std::thread::current().id()).unwrap();
            held.recv().unwrap();
        }).unwrap();
        let thread = tokio::time::timeout(WAIT, running).await.expect("the pool must run submitted work").unwrap();
        (thread, release)
    }

    /// Admission bounds accepted work, not parallelism: a one-thread pool
    /// still admits [`super::ADMISSION_CAPACITY`] held reservations, and
    /// refuses the next one immediately.
    #[tokio::test]
    async fn admission_capacity_does_not_follow_the_thread_count() {
        let kernel = crate::Kernel::new_ephemeral_with_threads("pool-admission", 1).await;
        let held: Vec<_> = (0..super::ADMISSION_CAPACITY)
            .map(|index| kernel.reserve_runtime_slot().unwrap_or_else(|error| panic!("reservation {index}: {error}")))
            .collect();
        let refused = kernel.reserve_runtime_slot().err().expect("one past capacity must be refused");
        assert!(refused.contains("at capacity (64 "), "{refused}");
        assert_eq!(kernel.runtime_queue_depths().burst.reserved, super::BURST_ADMISSION_CAPACITY);
        assert_eq!(kernel.runtime_queue_depths().burst.refused_total, 1);
        drop(held);
        assert_eq!(kernel.runtime_queue_depths().burst.reserved, 0);
        assert!(kernel.reserve_runtime_slot().is_ok(), "dropped reservations must free admission");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Submit a chain of `depth` nested tasks, each from inside the task above
    /// it and each awaiting its child, and report the threads they ran on from
    /// the innermost outward.
    fn nested_chain(
        kernel: Arc<crate::Kernel>, depth: usize, report: oneshot::Sender<Vec<ThreadId>>,
    ) -> Result<(), String> {
        let owner = kernel.clone();
        kernel.spawn_runtime_task(move |_| async move {
            let here = std::thread::current().id();
            if depth == 0 { report.send(vec![here]).unwrap(); return; }
            let (child_report, child) = oneshot::channel();
            nested_chain(owner, depth - 1, child_report).expect("nested work must be accepted");
            let mut threads = child.await.expect("nested work must complete");
            threads.push(here);
            report.send(threads).unwrap();
        })
    }

    #[tokio::test]
    async fn a_ready_task_failure_preempts_the_ready_admission_queue() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<super::Work>();
        sender.send(Box::new(|_| Box::pin(async {}))).unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        let (finished, ready) = tokio::sync::oneshot::channel();
        tasks.spawn(async move {
            let _ = finished.send(());
            panic!("ready supervisor failure sentinel");
        });
        ready.await.unwrap();
        tokio::task::yield_now().await;

        match super::next_thread_event(&mut receiver, &mut tasks).await {
            super::ThreadEvent::Completed(Err(error)) => assert!(error.is_panic()),
            _ => panic!("a ready admission queue must not starve a ready task failure"),
        }
    }

    #[tokio::test]
    async fn two_occupied_tasks_run_on_different_pool_threads() {
        let kernel = crate::Kernel::new_ephemeral_with_threads("pool-spread", 3).await;
        let (burst, release_burst) = occupy(&kernel).await;
        let (first, release_first) = occupy_turn(&kernel).await;
        let (second, release_second) = occupy_turn(&kernel).await;
        assert_ne!(first, second, "the pool must spread general work across its general threads");
        assert_ne!(burst, first, "burst lane stays separate from general threads");
        assert_ne!(burst, second, "burst lane stays separate from general threads");
        drop((release_burst, release_first, release_second));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn nested_work_runs_on_its_parent_thread_with_every_thread_occupied() {
        const THREADS: usize = 3;
        let kernel = Arc::new(crate::Kernel::new_ephemeral_with_threads("pool-nested", THREADS).await);
        let mut releases = Vec::new();
        let (_, release_burst) = occupy(&kernel).await;
        releases.push(release_burst);
        for _ in 1..THREADS {
            let (_, release) = occupy_turn(&kernel).await;
            releases.push(release);
        }
        let (report, chain) = oneshot::channel();
        nested_chain(kernel.clone(), 4, report).unwrap();
        let threads = tokio::time::timeout(WAIT, chain).await
            .expect("nested work must not wait for a thread the pool gave to someone else").unwrap();
        assert_eq!(threads.len(), 5, "a chain of depth four reports five threads");
        assert!(threads.windows(2).all(|pair| pair[0] == pair[1]), "nested work runs on its parent's thread: {threads:?}");
        for release in &releases {
            assert!(!release.is_closed(), "the occupying tasks must still be parked when nested work completes");
        }
        drop(releases);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn reentry_from_a_spawned_task_outside_the_localset_is_accepted() {
        let kernel = Arc::new(crate::Kernel::new_ephemeral_with_threads("pool-reentry-spawn", 2).await);
        let (report, ran) = oneshot::channel();
        let owner = kernel.clone();
        kernel.spawn_runtime_task(move |_| async move {
            let parent = std::thread::current().id();
            // `tokio::spawn` runs on this thread's runtime but outside its
            // LocalSet, where the free `spawn_local` panics.
            tokio::spawn(async move {
                owner.spawn_runtime_task(move |_| async move {
                    report.send((parent, std::thread::current().id())).unwrap();
                }).expect("a spawned task on a pool thread must reach the funnel");
            }).await.unwrap();
        }).unwrap();
        let (parent, nested) = tokio::time::timeout(WAIT, ran).await
            .expect("work submitted outside the LocalSet must run").unwrap();
        assert_eq!(parent, nested, "reentry outside the LocalSet stays on its own thread");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn a_panicked_task_makes_worker_shutdown_fail() {
        let kernel = crate::Kernel::new_ephemeral_with_threads("panic-worker", 3).await;
        let (cancelled, observed) = oneshot::channel();
        kernel.spawn_runtime_task(move |stop| async move {
            stop.cancelled().await;
            cancelled.send(std::thread::current().id()).unwrap();
        }).unwrap();
        let settled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release, held) = oneshot::channel();
        let (entered, parked) = oneshot::channel();
        let flag = settled.clone();
        kernel.spawn_turn_task(move |_| async move {
            entered.send(std::thread::current().id()).unwrap();
            let _ = held.await;
            flag.store(true, Ordering::SeqCst);
        }).unwrap();
        let parked = tokio::time::timeout(WAIT, parked).await.expect("the pool must run submitted work").unwrap();
        let (panicked, running) = oneshot::channel();
        kernel.spawn_turn_task(move |_| async {
            panicked.send(std::thread::current().id()).unwrap();
            panic!("runtime task panic sentinel");
        }).unwrap();
        let panicked = tokio::time::timeout(WAIT, running).await.expect("the pool must run submitted work").unwrap();
        let watcher = tokio::time::timeout(WAIT, observed).await
            .expect("a failed task must stop admission on every thread").unwrap();
        assert_ne!(watcher, panicked, "the watching task must run on another thread");
        assert_ne!(parked, panicked, "the settling task must run on another thread");
        assert!(kernel.spawn_runtime_task(|_| async {}).is_err(), "a failed task must stop new admission");
        release.send(()).unwrap();
        let result = tokio::time::timeout(WAIT, kernel.shutdown_runtime_worker()).await.unwrap();
        assert!(settled.load(Ordering::SeqCst), "a task on another thread must still settle");
        let error = result.expect_err("worker must not report a clean shutdown after a task panic");
        assert!(error.contains("runtime task panic sentinel"), "{error}");
    }

    #[tokio::test]
    async fn shutdown_drains_work_queued_for_every_thread() {
        const THREADS: usize = 3;
        let kernel = crate::Kernel::new_ephemeral_with_threads("pool-drain", THREADS).await;
        let mut releases = Vec::new();
        let (_, release_burst) = block_thread(&kernel).await;
        releases.push(release_burst);
        for _ in 1..THREADS {
            let (_, release) = block_turn_thread(&kernel).await;
            releases.push(release);
        }
        let drained = Arc::new(AtomicUsize::new(0));
        let counter = drained.clone();
        kernel.spawn_runtime_task(move |_| async move { counter.fetch_add(1, Ordering::SeqCst); }).unwrap();
        for _ in 1..THREADS {
            let counter = drained.clone();
            kernel.spawn_turn_task(move |_| async move { counter.fetch_add(1, Ordering::SeqCst); }).unwrap();
        }
        kernel.stop_runtime_worker();
        for release in &releases { release.send(()).unwrap(); }
        tokio::time::timeout(WAIT, kernel.shutdown_runtime_worker()).await.unwrap().unwrap();
        assert_eq!(drained.load(Ordering::SeqCst), THREADS, "shutdown must drain the work queued for every thread");
    }

    /// The queued work must wait behind the blocked task, so it cannot run
    /// before the stop. One thread makes that true; a wider pool would place
    /// it on an idle thread, where it could run first.
    #[tokio::test]
    async fn a_factory_panic_during_shutdown_still_drains_accepted_work() {
        let kernel = crate::Kernel::new_ephemeral_with_threads("factory-panic-drain", 1).await;
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        kernel.spawn_runtime_task(move |_| async move {
            entered.send(std::thread::current().id()).unwrap();
            blocked.recv().unwrap();
        }).unwrap();
        let blocked_thread = tokio::time::timeout(std::time::Duration::from_secs(3), ready).await.unwrap().unwrap();
        kernel.spawn_runtime_task(|_| -> std::future::Ready<()> { panic!("queued factory panic sentinel"); }).unwrap();
        let (finished, settled) = tokio::sync::oneshot::channel();
        let caller = std::thread::current().id();
        kernel.spawn_runtime_task(move |stop| {
            assert_ne!(std::thread::current().id(), caller, "construction stays on the kaish thread");
            let local = std::rc::Rc::new("settled");
            let queued_on = std::thread::current().id();
            async move {
                assert_eq!(queued_on, blocked_thread, "queued work must wait behind the blocked task");
                assert!(stop.is_cancelled(), "queued work must receive the stopped token");
                tokio::task::yield_now().await;
                finished.send(*local).unwrap();
            }
        }).unwrap();
        kernel.stop_runtime_worker();
        release.send(()).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), kernel.shutdown_runtime_worker()).await.unwrap();
        assert_eq!(settled.await.expect("factory failure must not discard queued settlement"), "settled");
        assert!(result.unwrap_err().contains("queued factory panic sentinel"));
        assert!(kernel.spawn_runtime_task(|_| async {}).is_err());
    }

    #[tokio::test]
    async fn shutdown_waits_for_work_even_when_a_waiter_is_dropped() {
        let kernel = crate::Kernel::new_ephemeral("worker-drain").await;
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (task_entered, task_release, task_finished) = (entered.clone(), release.clone(), finished.clone());
        kernel.spawn_runtime_task(move |stop| async move {
            stop.cancelled().await;
            task_entered.notify_one();
            task_release.notified().await;
            task_finished.store(true, std::sync::atomic::Ordering::SeqCst);
        }).unwrap();
        let mut shutdown = Box::pin(kernel.shutdown_runtime_worker());
        tokio::select! {
            result = &mut shutdown => panic!("shutdown returned before settlement: {result:?}"),
            _ = entered.notified() => {}
        }
        drop(shutdown);
        release.notify_one();
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(kernel.shutdown_runtime_worker(), kernel.shutdown_runtime_worker())
        }).await.unwrap();
        first.unwrap();
        second.unwrap();
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(kernel.spawn_runtime_task(|_| async {}).is_err());
    }

    #[tokio::test]
    async fn stopping_before_first_use_prevents_late_worker_startup() {
        let kernel = crate::Kernel::new_ephemeral("stopped-worker").await;
        kernel.stop_runtime_worker();
        assert!(kernel.spawn_runtime_task(|_| async {}).is_err(), "shutdown must forbid new admission");
    }

    /// Wave 4A: saturating ALL `Turn` reservations (and blocking the general
    /// `Turn` worker thread) must NOT refuse or stall `Burst` tasks, and a
    /// parent awaiting a child on the same saturated `Burst` class must not
    /// deadlock.
    #[tokio::test]
    async fn saturating_turn_leases_must_not_starve_burst_tasks() {
        let kernel = Arc::new(crate::Kernel::new_ephemeral_with_threads("turn-vs-burst", 2).await);
        // Block the single general thread with a `Turn` task.
        let (turn_entered, turn_ready) = oneshot::channel();
        let (turn_release, turn_held) = std::sync::mpsc::channel::<()>();
        kernel.spawn_turn_task(move |_| async move {
            let _ = turn_entered.send(std::thread::current().name().unwrap_or("").to_string());
            let _ = turn_held.recv();
        }).unwrap();
        let turn_thread_name = tokio::time::timeout(WAIT, turn_ready).await.unwrap().unwrap();
        assert!(
            !turn_thread_name.starts_with("kernel-runtime-burst-"),
            "Turn tasks must never occupy a reserved Burst thread lane, got {turn_thread_name}"
        );

        // Saturate the remaining Turn permits.
        let held_turns: Vec<_> = (0..super::TURN_ADMISSION_CAPACITY - 1)
            .map(|index| kernel.reserve_turn_slot().unwrap_or_else(|error| panic!("turn lease {index}: {error}")))
            .collect();
        assert!(kernel.reserve_turn_slot().is_err(), "turn pool must now be saturated");
        let depths = kernel.runtime_queue_depths();
        assert_eq!(depths.turn.reserved, super::TURN_ADMISSION_CAPACITY);
        assert_eq!(depths.burst.reserved, 0);

        // Burst task still admits and runs promptly on the reserved Burst lane,
        // even when the reserved Burst lane already has more assigned async
        // tasks than the blocked Turn thread!
        let (_b1, release_b1) = occupy(&kernel).await;
        let (_b2, release_b2) = occupy(&kernel).await;
        let (done_tx, done_rx) = oneshot::channel();
        let burst = kernel.spawn_runtime_task(move |_| async move {
            let _ = done_tx.send(std::thread::current().name().unwrap_or("").to_string());
        });
        assert!(
            burst.is_ok(),
            "burst task must still be admitted while turn leases saturate the turn pool: {burst:?}"
        );
        let burst_thread_name = tokio::time::timeout(std::time::Duration::from_secs(2), done_rx)
            .await
            .expect("burst task must run promptly even while turn thread is blocked and burst lane already has async tasks")
            .unwrap();
        assert!(
            burst_thread_name.starts_with("kernel-runtime-burst-"),
            "burst task must stay confined to reserved Burst lane while Turn thread is blocked, got {burst_thread_name}"
        );
        drop((release_b1, release_b2));

        // Saturate ALL Burst permits, while a parent Burst task spawns and awaits
        // a child Burst task via local re-entry: must not deadlock!
        let (child_done_tx, child_done_rx) = oneshot::channel();
        let (parent_entered, parent_ready) = oneshot::channel();
        let (parent_go, parent_wait) = oneshot::channel();
        let k_parent = kernel.clone();
        kernel.spawn_runtime_task(move |_| async move {
            let _ = parent_entered.send(());
            let _ = parent_wait.await;
            k_parent.reserve_burst_slot().unwrap().spawn(move |_| async move {
                let _ = child_done_tx.send(());
            }).unwrap();
        }).unwrap();
        parent_ready.await.unwrap();
        let held_bursts: Vec<_> = (0..super::BURST_ADMISSION_CAPACITY - 1)
            .map(|i| kernel.reserve_burst_slot().unwrap_or_else(|e| panic!("burst slot {i}: {e}")))
            .collect();
        assert!(kernel.reserve_burst_slot().is_err(), "burst pool must now be saturated");
        let _ = parent_go.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), child_done_rx)
            .await
            .expect("parent awaiting child on saturated Burst class must not deadlock")
            .unwrap();

        drop(held_bursts);
        drop(held_turns);
        drop(turn_release);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn background_saturation_does_not_block_turn_or_burst_and_reports_depths() {
        let kernel = crate::Kernel::new_ephemeral_with_threads("bg-isolation", 2).await;
        let held_bg: Vec<_> = (0..super::BACKGROUND_ADMISSION_CAPACITY)
            .map(|i| kernel.reserve_background_slot().unwrap_or_else(|e| panic!("bg {i}: {e}")))
            .collect();
        assert!(kernel.reserve_background_slot().is_err());
        let depths = kernel.runtime_queue_depths();
        assert_eq!(depths.background.reserved, super::BACKGROUND_ADMISSION_CAPACITY);
        assert_eq!(depths.background.refused_total, 1);
        assert_eq!(depths.turn.reserved, 0);
        assert_eq!(depths.burst.reserved, 0);

        // Turn and Burst remain completely available.
        let turn_slot = kernel.reserve_turn_slot().unwrap();
        let burst_slot = kernel.reserve_burst_slot().unwrap();
        assert_eq!(kernel.runtime_queue_depths().turn.reserved, 1);
        assert_eq!(kernel.runtime_queue_depths().burst.reserved, 1);
        drop((turn_slot, burst_slot, held_bg));
        let depths = kernel.runtime_queue_depths();
        assert_eq!(depths.turn.reserved, 0);
        assert_eq!(depths.burst.reserved, 0);
        assert_eq!(depths.background.reserved, 0);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Starting a `Turn` from inside a `Burst` task must still charge
    /// `turn.reserved` (enforcing `TURN_ADMISSION_CAPACITY`) and dispatch onto a
    /// general thread (`>= burst_reserved`), never locally onto `kernel-runtime-burst-0`.
    #[tokio::test]
    async fn turn_reserved_from_burst_task_runs_on_general_thread_and_enforces_capacity() {
        let kernel = Arc::new(crate::Kernel::new_ephemeral_with_threads("burst-to-turn", 2).await);
        let (done_tx, done_rx) = oneshot::channel::<(String, String, usize, String)>();
        let k_burst = kernel.clone();
        kernel.spawn_runtime_task(move |_| async move {
            let burst_thread = std::thread::current().name().unwrap_or("").to_string();
            let (turn_entered, turn_ready) = oneshot::channel::<String>();
            let (turn_release, turn_held) = oneshot::channel::<()>();
            let first = k_burst.reserve_turn_slot().expect("first turn slot from burst task");
            first.spawn(move |_| async move {
                let _ = turn_entered.send(std::thread::current().name().unwrap_or("").to_string());
                let _ = turn_held.await;
            }).unwrap();
            let turn_thread = tokio::time::timeout(WAIT, turn_ready)
                .await
                .expect("turn started from burst task must run")
                .unwrap();
            let reserved_with_one = k_burst.runtime_queue_depths().turn.reserved;

            // Fill remaining Turn permits from inside the Burst task; next must refuse.
            let held: Vec<_> = (0..super::TURN_ADMISSION_CAPACITY - 1)
                .map(|i| k_burst.reserve_turn_slot().unwrap_or_else(|e| panic!("turn {i}: {e}")))
                .collect();
            let refused = k_burst
                .reserve_turn_slot()
                .err()
                .expect("turn pool at capacity 32 must refuse even from a Burst task");
            assert_eq!(k_burst.runtime_queue_depths().turn.reserved, super::TURN_ADMISSION_CAPACITY);
            assert_eq!(k_burst.runtime_queue_depths().turn.refused_total, 1);

            drop(held);
            let _ = turn_release.send(());
            let _ = done_tx.send((burst_thread, turn_thread, reserved_with_one, refused));
        }).unwrap();

        let (burst_thread, turn_thread, reserved_with_one, refused) =
            tokio::time::timeout(WAIT, done_rx).await.unwrap().unwrap();
        assert!(
            burst_thread.starts_with("kernel-runtime-burst-"),
            "Burst task should run on reserved burst lane, got {burst_thread}"
        );
        assert!(
            !turn_thread.starts_with("kernel-runtime-burst-"),
            "Turn reserved from Burst task must run on a general thread, got {turn_thread}"
        );
        assert_eq!(reserved_with_one, 1, "Turn reserved from Burst task must charge turn.reserved");
        assert!(refused.contains("at capacity (32 "), "{refused}");

        tokio::time::timeout(WAIT, async {
            loop {
                if kernel.runtime_queue_depths().turn.reserved == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("Turn reservations must release after task completion");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// An unspent local re-entry `RuntimeSlot` must hold only a weak handle so
    /// it never pins the worker channel open past shutdown, and spending it
    /// afterward returns an honest shutdown error without incrementing
    /// `dispatched_total`.
    #[tokio::test]
    async fn unspent_local_slot_does_not_block_shutdown_and_refuses_late_spawn() {
        let kernel = Arc::new(crate::Kernel::new_ephemeral_with_threads("weak-local-slot", 2).await);
        let (slot_tx, slot_rx) = oneshot::channel();
        let k = kernel.clone();
        kernel.spawn_runtime_task(move |_| async move {
            let local_slot = k.reserve_burst_slot().expect("local burst slot");
            let _ = slot_tx.send(local_slot);
        }).unwrap();
        let unspent_local = tokio::time::timeout(WAIT, slot_rx).await.unwrap().unwrap();
        // Shutdown must complete even while `unspent_local` is still alive.
        tokio::time::timeout(WAIT, kernel.shutdown_runtime_worker()).await.unwrap().unwrap();
        let before = kernel.runtime_queue_depths().burst.dispatched_total;
        let err = unspent_local.spawn(|_| async {}).expect_err("spending a local slot after shutdown must fail");
        assert!(err.contains("stopped"), "{err}");
        assert_eq!(kernel.runtime_queue_depths().burst.dispatched_total, before);
    }
}
