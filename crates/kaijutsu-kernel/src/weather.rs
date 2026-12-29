//! Off-clock operational weather aggregator (`SystemWeather`).
//!
//! Periodically samples existing kernel sensors off the `beat-scheduler` thread
//! (zero locks, zero I/O, and zero allocations on the beat path), normalizes and
//! EMA-smooths channels into `[0.0, 1.0]`, publishes snapshots into a brief-read
//! [`WeatherStore`] exposed read-only at `/run/pulse/weather.json`, and
//! broadcasts lightweight updates on the `FlowBus` `Timing` lane
//! (`weather.updated`).
//!
//! ## Privacy boundary and honest physical-layer scope
//!
//! Logical per-context sensors (HUD telemetry, active turns, pending asks,
//! conversation commits, and context rotations) strictly exclude `isolated-*`
//! contexts (explicitly isolated or prefix-matched), `private-*` labeled
//! contexts, and private `console_assist` contexts (including their
//! internal-actor forks and rotations). Unfiltered process-wide `RuntimePool`
//! counts are omitted from public weather snapshots so hidden-context work
//! cannot be inferred by subtracting visible turns from total pool reservations.
//! Any database error while reading visibility tables fails closed: the tick is
//! skipped without publishing, letting `stale` advance naturally.
//!
//! Host-level physical telemetry (`local_cgroup` cgroup v2 `service/`/`exec/`
//! counters and `db_contention`, which samples the off-clock probe's own
//! shared SQLite mutex acquisition wait plus any callers using
//! [`Kernel::lock_db`]) necessarily reflects host/process-wide physical state
//! rather than per-context logical attribution.
//!
//! ## Provenance invariant
//!
//! Local host cgroup v2 (`service/` and `exec/`) telemetry (`local_cgroup`) is
//! kept structurally distinct from remote `kaijutsu-kaishd` provider heartbeats
//! (`remote_nodes`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kaijutsu_confinement::{BackendKind, CgroupStats, ConfinementTelemetry};
use kaijutsu_types::ContextId;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::execution::RemoteNodeHeartbeat;
use crate::flows::WeatherFlow;
use crate::hud::HudAggregate;
use crate::kernel::Kernel;
use crate::kernel_db::KernelDb;

/// Current JSON schema version for `/run/pulse/weather.json`.
pub const WEATHER_SCHEMA_VERSION: u32 = 1;

/// Default off-clock sampling cadence (1.5 s).
pub const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_millis(1500);

/// Default staleness horizon: a snapshot older than this reports `stale: true`.
pub const DEFAULT_STALE_AFTER_MS: u64 = 5_000;

/// Default exponential moving average smoothing factor (`alpha` in `(0.0, 1.0]`).
pub const DEFAULT_EMA_ALPHA: f64 = 0.35;

/// Remote node heartbeat age beyond which health begins to decay (15 s = 3x 5s keepalive).
const REMOTE_HEARTBEAT_FRESH_MS: u64 = 15_000;

/// Remote node heartbeat age at which health decays to 0.0 (45 s).
const REMOTE_HEARTBEAT_EXPIRED_MS: u64 = 45_000;

// ============================================================================
// Lock-free KernelDb lock-wait histogram
// ============================================================================

/// Upper bounds in microseconds for the 16 log-spaced lock-wait buckets.
///
/// Bucket 0 (`< 100 us`) represents uncontended mutex acquisition and maps to
/// `0.0 ms` contention so idle acquisitions do not inject scheduling jitter
/// into `db_contention`.
const LOCK_WAIT_BUCKET_BOUNDS_US: [u64; 16] = [
    100,
    250,
    500,
    1_000,
    2_000,
    5_000,
    10_000,
    25_000,
    50_000,
    100_000,
    250_000,
    500_000,
    1_000_000,
    2_000_000,
    5_000_000,
    u64::MAX,
];

/// Representative millisecond value for each bucket when computing p95.
const LOCK_WAIT_BUCKET_REP_MS: [f64; 16] = [
    0.0,
    0.175,
    0.375,
    0.75,
    1.5,
    3.5,
    7.5,
    17.5,
    37.5,
    75.0,
    175.0,
    375.0,
    750.0,
    1500.0,
    3500.0,
    5000.0,
];

/// Tiny lock-free atomic histogram tracking `KernelDb` mutex acquisition wait times.
///
/// Populated by the off-clock weather sampler's own timed `KernelDb` probe
/// (`Kernel::lock_db`) and any other callers opting into [`Self::lock_timed`].
/// Reflects host-wide SQLite mutex contention without wrapping every call site.
#[derive(Debug)]
pub struct LockWaitHistogram {
    buckets: [AtomicU64; 16],
}

impl Default for LockWaitHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LockWaitHistogram {
    pub const fn new() -> Self {
        Self {
            buckets: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }

    /// Record one lock acquisition wait in microseconds (lock-free, `Relaxed`).
    pub fn record_wait_us(&self, wait_us: u64) {
        let idx = LOCK_WAIT_BUCKET_BOUNDS_US
            .iter()
            .position(|&bound| wait_us < bound)
            .unwrap_or(15);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
    }

    /// Record one lock acquisition wait duration.
    pub fn record_duration(&self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        self.record_wait_us(us);
    }

    /// Snapshot all 16 monotonic bucket counts.
    pub fn snapshot(&self) -> [u64; 16] {
        let mut out = [0u64; 16];
        for (dst, src) in out.iter_mut().zip(self.buckets.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        out
    }

    /// Compute the 95th-percentile lock wait in milliseconds over the delta
    /// between `prev` and `curr` bucket snapshots. Returns `0.0` when no samples
    /// were recorded in the window.
    pub fn p95_ms_from_delta(prev: &[u64; 16], curr: &[u64; 16]) -> f64 {
        let mut delta = [0u64; 16];
        let mut total = 0u64;
        for i in 0..16 {
            let d = curr[i].saturating_sub(prev[i]);
            delta[i] = d;
            total = total.saturating_add(d);
        }
        if total == 0 {
            return 0.0;
        }
        let target = ((total as f64) * 0.95).ceil() as u64;
        let mut seen = 0u64;
        for (i, &count) in delta.iter().enumerate() {
            seen = seen.saturating_add(count);
            if seen >= target {
                return LOCK_WAIT_BUCKET_REP_MS[i];
            }
        }
        LOCK_WAIT_BUCKET_REP_MS[15]
    }

    /// Cumulative p95 wait in milliseconds across all recorded samples.
    pub fn p95_ms(&self) -> f64 {
        let curr = self.snapshot();
        Self::p95_ms_from_delta(&[0u64; 16], &curr)
    }

    /// Acquire `db` while recording the mutex wait time into this histogram.
    pub fn lock_timed<'a>(
        &self,
        db: &'a parking_lot::Mutex<KernelDb>,
    ) -> parking_lot::MutexGuard<'a, KernelDb> {
        let start = Instant::now();
        let guard = db.lock();
        self.record_duration(start.elapsed());
        guard
    }
}

// ============================================================================
// Weather data model (JSON contract for /run/pulse/weather.json & FlowBus)
// ============================================================================

/// Configuration for the off-clock [`WeatherSampler`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatherConfig {
    pub sample_interval: Duration,
    pub stale_after_ms: u64,
    pub ema_alpha: f64,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            sample_interval: DEFAULT_SAMPLE_INTERVAL,
            stale_after_ms: DEFAULT_STALE_AFTER_MS,
            ema_alpha: DEFAULT_EMA_ALPHA,
        }
    }
}

/// Normalized, EMA-smoothed `[0.0, 1.0]` operational weather channels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeatherChannels {
    /// Local compute/cgroup load (`service/` + `exec/` CPU and PSI).
    pub load: f64,
    /// Public model inference pressure (excluding hidden contexts).
    pub turn_pressure: f64,
    /// Public burst pressure (`0.0` when no context-attributed public burst signal is present).
    pub burst_pressure: f64,
    /// Host-wide `KernelDb` mutex probe lock-wait p95 contention.
    pub db_contention: f64,
    /// Public pending approval asks awaiting a decision.
    pub pending_asks: f64,
    /// Public conversation block commit and context rotation cadence.
    pub cadence: f64,
    /// Connected remote `kaijutsu-kaishd` rig health (`1.0` when healthy or none connected).
    pub remote_rig_health: f64,
}

impl Default for WeatherChannels {
    fn default() -> Self {
        Self {
            load: 0.0,
            turn_pressure: 0.0,
            burst_pressure: 0.0,
            db_contention: 0.0,
            pending_asks: 0.0,
            cadence: 0.0,
            remote_rig_health: 1.0,
        }
    }
}

impl WeatherChannels {
    /// Clamp every channel strictly into `[0.0, 1.0]`, replacing non-finite values with `0.0`.
    pub fn clamped(self) -> Self {
        Self {
            load: clamp01(self.load),
            turn_pressure: clamp01(self.turn_pressure),
            burst_pressure: clamp01(self.burst_pressure),
            db_contention: clamp01(self.db_contention),
            pending_asks: clamp01(self.pending_asks),
            cadence: clamp01(self.cadence),
            remote_rig_health: clamp01(self.remote_rig_health),
        }
    }

    fn ema_toward(self, target: Self, alpha: f64) -> Self {
        Self {
            load: ema(self.load, target.load, alpha),
            turn_pressure: ema(self.turn_pressure, target.turn_pressure, alpha),
            burst_pressure: ema(self.burst_pressure, target.burst_pressure, alpha),
            db_contention: ema(self.db_contention, target.db_contention, alpha),
            pending_asks: ema(self.pending_asks, target.pending_asks, alpha),
            cadence: ema(self.cadence, target.cadence, alpha),
            remote_rig_health: ema(self.remote_rig_health, target.remote_rig_health, alpha),
        }
    }
}

/// Privacy-filtered aggregate raw sensor values (zero private/isolated context
/// metadata and no unfiltered `RuntimePool` counts).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WeatherSensors {
    pub active_turns: usize,
    pub judging_in_flight: usize,
    pub aggregate_tps: f64,
    pub median_ttft_ms: Option<u32>,
    pub p95_ttft_ms: Option<u32>,
    pub db_lock_wait_p95_ms: f64,
    pub pending_asks_count: usize,
    pub commits_delta: u64,
    pub rotations_delta: u64,
}

/// Local cgroup v2 leaf telemetry (`service/` or `exec/`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalCgroupSlice {
    pub cpu_usage_usec: Option<u64>,
    pub cpu_delta_usec: Option<u64>,
    pub cpu_util: Option<f64>,
    pub cpu_throttled_usec: Option<u64>,
    pub memory_current_bytes: Option<u64>,
    pub memory_peak_bytes: Option<u64>,
    pub pids_current: Option<u64>,
    pub psi_cpu_some_avg10: Option<f64>,
    pub psi_memory_some_avg10: Option<f64>,
    pub psi_io_some_avg10: Option<f64>,
}

/// Local confinement cgroup telemetry, kept strictly distinct from remote `kaishd` nodes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalCgroupWeather {
    pub backend: String,
    pub available: bool,
    pub service: Option<LocalCgroupSlice>,
    pub exec: Option<LocalCgroupSlice>,
}

/// One connected remote `kaijutsu-kaishd` node heartbeat projection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteNodeWeather {
    pub provider: String,
    pub label: Option<String>,
    pub workspace: String,
    pub confinement_backend: String,
    pub max_concurrent_ops: u32,
    pub last_heartbeat_ms: u64,
    pub heartbeat_age_ms: u64,
    pub last_rtt_ms: Option<u64>,
    pub healthy: bool,
}

/// Connected remote `kaijutsu-kaishd` execution nodes, kept strictly distinct from `local_cgroup`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteNodesWeather {
    pub connected: usize,
    pub healthy: usize,
    pub nodes: Vec<RemoteNodeWeather>,
}

/// Point-in-time operational weather snapshot served at `/run/pulse/weather.json`
/// and emitted on `FlowBus` (`weather.updated`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SystemWeather {
    pub version: u32,
    pub sample_seq: u64,
    pub sampled_at_ms: u64,
    pub stale_after_ms: u64,
    pub stale: bool,
    #[serde(flatten)]
    pub channels: WeatherChannels,
    pub sensors: WeatherSensors,
    pub local_cgroup: LocalCgroupWeather,
    pub remote_nodes: RemoteNodesWeather,
}

impl SystemWeather {
    /// Pre-first-sample cold state: `sampled_at_ms = 0`, `stale = true`.
    pub fn cold(stale_after_ms: u64) -> Self {
        Self {
            version: WEATHER_SCHEMA_VERSION,
            sample_seq: 0,
            sampled_at_ms: 0,
            stale_after_ms,
            stale: true,
            channels: WeatherChannels::default(),
            sensors: WeatherSensors::default(),
            local_cgroup: LocalCgroupWeather {
                backend: "unknown".to_string(),
                available: false,
                service: None,
                exec: None,
            },
            remote_nodes: RemoteNodesWeather::default(),
        }
    }

    /// Re-evaluate `stale` against `now_ms` without mutating the stored sample.
    pub fn with_staleness_at(&self, now_ms: u64) -> Self {
        let mut out = self.clone();
        out.stale = out.is_stale_at(now_ms);
        out
    }

    /// Whether this snapshot is stale as of `now_ms`.
    pub fn is_stale_at(&self, now_ms: u64) -> bool {
        self.sampled_at_ms == 0 || now_ms.saturating_sub(self.sampled_at_ms) > self.stale_after_ms
    }
}

// ============================================================================
// WeatherStore (instant snapshot reader shared by Kernel & PulseFs)
// ============================================================================

/// Thread-safe holder of the latest [`SystemWeather`] snapshot.
///
/// Writers swap in a newly constructed `Arc<SystemWeather>` once per sampling
/// interval; readers clone the `Arc` under a nanosecond read lock with zero I/O
/// and zero `KernelDb` contention.
#[derive(Debug)]
pub struct WeatherStore {
    latest: RwLock<Arc<SystemWeather>>,
}

impl Default for WeatherStore {
    fn default() -> Self {
        Self::new(DEFAULT_STALE_AFTER_MS)
    }
}

impl WeatherStore {
    pub fn new(stale_after_ms: u64) -> Self {
        Self {
            latest: RwLock::new(Arc::new(SystemWeather::cold(stale_after_ms))),
        }
    }

    /// Swap in a freshly sampled snapshot.
    pub fn publish(&self, snapshot: Arc<SystemWeather>) {
        *self.latest.write() = snapshot;
    }

    /// Return the raw stored `Arc<SystemWeather>` without recomputing staleness.
    pub fn latest_raw(&self) -> Arc<SystemWeather> {
        Arc::clone(&self.latest.read())
    }

    /// Project the latest snapshot with `stale` evaluated against `now_ms`.
    pub fn snapshot_at(&self, now_ms: u64) -> SystemWeather {
        self.latest.read().with_staleness_at(now_ms)
    }

    /// Project the latest snapshot with `stale` evaluated against current wallclock.
    pub fn snapshot_now(&self) -> SystemWeather {
        self.snapshot_at(kaijutsu_types::now_millis())
    }
}

// ============================================================================
// Normalization, EMA smoothing, and off-clock WeatherSampler
// ============================================================================

/// Pure sensor inputs for one sampling tick (used directly by unit tests and
/// populated from [`Kernel`] by [`WeatherSampler::sample_kernel`]).
#[derive(Clone, Debug)]
pub struct RawWeatherInputs {
    pub hud: HudAggregate,
    pub active_turns: usize,
    /// Public-only burst pressure signal in `[0.0, 1.0]` (`0.0` when no
    /// context-attributed burst signal is available).
    pub public_burst_pressure: f64,
    pub db_lock_wait_p95_ms: f64,
    pub pending_asks_count: usize,
    pub commits_delta: u64,
    pub rotations_delta: u64,
    pub confinement: ConfinementTelemetry,
    pub remote_heartbeats: Vec<RemoteNodeHeartbeat>,
}

/// Stateful off-clock sampler that computes deltas, normalizes channels into
/// `[0.0, 1.0]`, and applies exponential moving average smoothing.
pub struct WeatherSampler {
    config: WeatherConfig,
    sample_seq: u64,
    last_sampled_at_ms: Option<u64>,
    last_sampled_instant: Option<Instant>,
    smoothed: WeatherChannels,
    /// Paired `(cpu_usage_usec, monotonic_ms)` so a missing reading resets the
    /// pair and never inflates utilization across multi-interval gaps.
    prev_service_cpu: Option<(u64, u64)>,
    prev_exec_cpu: Option<(u64, u64)>,
    monotonic_ms: u64,
    prev_db_buckets: [u64; 16],
    prev_commits_by_ctx: HashMap<ContextId, u64>,
    last_rotation_seq: u64,
}

impl Default for WeatherSampler {
    fn default() -> Self {
        Self::new(WeatherConfig::default())
    }
}

impl WeatherSampler {
    pub fn new(config: WeatherConfig) -> Self {
        Self {
            config,
            sample_seq: 0,
            last_sampled_at_ms: None,
            last_sampled_instant: None,
            smoothed: WeatherChannels::default(),
            prev_service_cpu: None,
            prev_exec_cpu: None,
            monotonic_ms: 0,
            prev_db_buckets: [0u64; 16],
            prev_commits_by_ctx: HashMap::new(),
            last_rotation_seq: 0,
        }
    }

    /// Compute one normalized and smoothed [`SystemWeather`] snapshot from explicit inputs.
    pub fn sample_from_inputs(&mut self, inputs: RawWeatherInputs, now_ms: u64) -> SystemWeather {
        let fallback_ms = self.config.sample_interval.as_millis().max(1) as u64;
        // Guard against wallclock rollback: only use wallclock delta when it moves forward.
        let elapsed_ms = match self.last_sampled_at_ms {
            Some(prev) if now_ms > prev => now_ms - prev,
            _ => fallback_ms,
        };
        self.sample_from_inputs_with_elapsed(inputs, now_ms, elapsed_ms)
    }

    fn sample_from_inputs_with_elapsed(
        &mut self,
        inputs: RawWeatherInputs,
        now_ms: u64,
        elapsed_ms: u64,
    ) -> SystemWeather {
        let elapsed_ms = elapsed_ms.max(1);
        self.monotonic_ms = self.monotonic_ms.saturating_add(elapsed_ms);
        let mono_ms = self.monotonic_ms;
        let elapsed_secs = (elapsed_ms as f64) / 1000.0;

        let (local_cgroup, raw_load) = self.project_local_cgroup(&inputs.confinement, mono_ms);
        let (remote_nodes, raw_remote_health) =
            project_remote_nodes(&inputs.remote_heartbeats, now_ms);

        // Strictly privacy-filtered turn pressure: no unfiltered RuntimePool counts,
        // and TTFT only contributes while a visible turn or council stream is active
        // so idle systems settle cleanly back to 0.0.
        let raw_turn_pressure = {
            let active_work = inputs
                .active_turns
                .max(inputs.hud.streaming_council)
                .saturating_add(inputs.hud.judging_in_flight);
            let visible_signal = sat_hill(active_work as f64, 4.0);
            let ttft_signal = if inputs.active_turns > 0 || inputs.hud.streaming_council > 0 {
                inputs
                    .hud
                    .p95_ttft_ms
                    .map(|ms| sat_hill(ms as f64, 2_500.0))
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            clamp01(visible_signal * 0.8 + ttft_signal * 0.2)
        };

        let raw_burst_pressure = clamp01(inputs.public_burst_pressure);
        let raw_db_contention = sat_hill(inputs.db_lock_wait_p95_ms.max(0.0), 5.0);
        let raw_pending_asks = sat_hill(inputs.pending_asks_count as f64, 3.0);

        let cadence_rate = (inputs.commits_delta as f64 + inputs.rotations_delta as f64 * 4.0)
            / elapsed_secs.max(0.1);
        let raw_cadence = sat_hill(cadence_rate, 4.0);

        let raw_channels = WeatherChannels {
            load: raw_load,
            turn_pressure: raw_turn_pressure,
            burst_pressure: raw_burst_pressure,
            db_contention: raw_db_contention,
            pending_asks: raw_pending_asks,
            cadence: raw_cadence,
            remote_rig_health: raw_remote_health,
        }
        .clamped();

        self.sample_seq = self.sample_seq.saturating_add(1);
        if self.sample_seq == 1 {
            self.smoothed = raw_channels;
        } else {
            self.smoothed = self.smoothed.ema_toward(raw_channels, self.config.ema_alpha);
        }
        self.last_sampled_at_ms = Some(now_ms);

        let stale = now_ms == 0;
        SystemWeather {
            version: WEATHER_SCHEMA_VERSION,
            sample_seq: self.sample_seq,
            sampled_at_ms: now_ms,
            stale_after_ms: self.config.stale_after_ms,
            stale,
            channels: self.smoothed,
            sensors: WeatherSensors {
                active_turns: inputs.active_turns,
                judging_in_flight: inputs.hud.judging_in_flight,
                aggregate_tps: inputs.hud.total_tps,
                median_ttft_ms: inputs.hud.median_ttft_ms,
                p95_ttft_ms: inputs.hud.p95_ttft_ms,
                db_lock_wait_p95_ms: inputs.db_lock_wait_p95_ms,
                pending_asks_count: inputs.pending_asks_count,
                commits_delta: inputs.commits_delta,
                rotations_delta: inputs.rotations_delta,
            },
            local_cgroup,
            remote_nodes,
        }
    }

    fn project_local_cgroup(
        &mut self,
        telemetry: &ConfinementTelemetry,
        mono_ms: u64,
    ) -> (LocalCgroupWeather, f64) {
        let backend = match telemetry.status.kind {
            BackendKind::CgroupV2 => "cgroup_v2",
            BackendKind::ProcessPriority => "process_priority",
        }
        .to_string();
        let available = telemetry.status.kind == BackendKind::CgroupV2
            && (telemetry.service.is_some() || telemetry.exec.is_some());

        let service = match telemetry.service.as_ref() {
            Some(s) => Some(project_cgroup_slice(s, &mut self.prev_service_cpu, mono_ms)),
            None => {
                self.prev_service_cpu = None;
                None
            }
        };
        let exec = match telemetry.exec.as_ref() {
            Some(s) => Some(project_cgroup_slice(s, &mut self.prev_exec_cpu, mono_ms)),
            None => {
                self.prev_exec_cpu = None;
                None
            }
        };

        let mut load = 0.0f64;
        for slice in [service.as_ref(), exec.as_ref()].into_iter().flatten() {
            if let Some(util) = slice.cpu_util {
                load = load.max(sat_hill(util, 1.0));
            }
            if let Some(psi_cpu) = slice.psi_cpu_some_avg10 {
                load = load.max(clamp01(psi_cpu / 100.0));
            }
            if let Some(psi_io) = slice.psi_io_some_avg10 {
                load = load.max(clamp01((psi_io / 100.0) * 0.7));
            }
            if let Some(psi_mem) = slice.psi_memory_some_avg10 {
                load = load.max(clamp01((psi_mem / 100.0) * 0.8));
            }
        }

        (
            LocalCgroupWeather {
                backend,
                available,
                service,
                exec,
            },
            clamp01(load),
        )
    }

    /// Sample live telemetry from `kernel`, update `kernel.weather_store()`, and
    /// publish a [`WeatherFlow::Updated`] event on `kernel.weather_flows()`.
    ///
    /// Returns `None` without publishing if `KernelDb` fails to read visibility
    /// state (fail-closed) or if `cancel` fires before publish. Strictly
    /// off-clock: never touches the `beat-scheduler` thread or timelines.
    pub fn sample_kernel(&mut self, kernel: &Kernel, now_ms: u64) -> Option<Arc<SystemWeather>> {
        self.sample_kernel_inner(kernel, now_ms, false, None)
    }

    fn sample_kernel_live(
        &mut self,
        kernel: &Kernel,
        cancel: &CancellationToken,
    ) -> Option<Arc<SystemWeather>> {
        let now_ms = kaijutsu_types::now_millis();
        self.sample_kernel_inner(kernel, now_ms, true, Some(cancel))
    }

    fn sample_kernel_inner(
        &mut self,
        kernel: &Kernel,
        now_ms: u64,
        live_clock: bool,
        cancel: Option<&CancellationToken>,
    ) -> Option<Arc<SystemWeather>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        let private_prefixes = kernel.private_label_prefixes();

        // Single lightweight pass over KernelDb (ID-only hidden set + pending ask
        // context_ids). Any SQL error fails closed: log loudly and skip publishing
        // so staleness advances rather than emitting unfiltered or fabricated data.
        let (hidden_contexts, pending_asks_count, rotations_delta) = {
            let db = kernel.lock_db();
            let vis = match db.weather_visibility_snapshot(&private_prefixes) {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        "weather: failed to read visibility snapshot; skipping sample (fail-closed)"
                    );
                    return None;
                }
            };

            let pending_asks = vis
                .pending_ask_contexts
                .iter()
                .filter(|bytes| {
                    ContextId::try_from_slice(bytes).is_some_and(|ctx| !vis.hidden.contains(&ctx))
                })
                .count();

            let (latest_rot_seq, rot_pairs) = db.rotation_events_since(self.last_rotation_seq);
            self.last_rotation_seq = latest_rot_seq;
            let public_rotations = rot_pairs
                .into_iter()
                .filter(|(pred, succ)| !vis.hidden.contains(pred) && !vis.hidden.contains(succ))
                .count() as u64;

            (vis.hidden, pending_asks, public_rotations)
        };

        let is_visible = |ctx: ContextId| !hidden_contexts.contains(&ctx);

        let hud = kernel.hud().aggregate_visible(is_visible);

        let active_turns = kernel
            .turns()
            .in_flight()
            .into_iter()
            .filter(|(ctx, _)| is_visible(*ctx))
            .count();

        // Public conversation commits delta from BlockStore's per-context counters.
        // Retain only currently present visible keys every tick; if a context was
        // absent from the previous visible baseline (newly created or newly
        // un-hidden), seed its baseline without counting accumulated commits.
        let mut commits_delta = 0u64;
        let mut next_commits_by_ctx = HashMap::new();
        for (ctx, total) in kernel.blocks().commit_counts_snapshot() {
            if !is_visible(ctx) {
                continue;
            }
            if let Some(&prev) = self.prev_commits_by_ctx.get(&ctx) {
                commits_delta = commits_delta.saturating_add(total.saturating_sub(prev));
            }
            next_commits_by_ctx.insert(ctx, total);
        }
        self.prev_commits_by_ctx = next_commits_by_ctx;

        let curr_db_buckets = kernel.db_lock_wait().snapshot();
        let db_lock_wait_p95_ms =
            LockWaitHistogram::p95_ms_from_delta(&self.prev_db_buckets, &curr_db_buckets);
        self.prev_db_buckets = curr_db_buckets;

        let confinement = kernel.confinement().snapshot_telemetry();
        let remote_heartbeats = kernel.execution().snapshot_heartbeats();

        // Monotonic elapsed time on the live sampler; deterministic wallclock
        // delta with rollback guard when tests pass an explicit `now_ms`.
        let fallback_ms = self.config.sample_interval.as_millis().max(1) as u64;
        let elapsed_ms = if live_clock {
            let now_inst = Instant::now();
            let elapsed = self
                .last_sampled_instant
                .map(|prev| now_inst.saturating_duration_since(prev).as_millis() as u64)
                .unwrap_or(fallback_ms)
                .max(1);
            self.last_sampled_instant = Some(now_inst);
            elapsed
        } else {
            match self.last_sampled_at_ms {
                Some(prev) if now_ms > prev => now_ms - prev,
                _ => fallback_ms,
            }
        };

        let mut weather = self.sample_from_inputs_with_elapsed(
            RawWeatherInputs {
                hud,
                active_turns,
                public_burst_pressure: 0.0,
                db_lock_wait_p95_ms,
                pending_asks_count,
                commits_delta,
                rotations_delta,
                confinement,
                remote_heartbeats,
            },
            now_ms,
            elapsed_ms,
        );

        // Recompute staleness at publish time on the live clock so a slow
        // blocking sample never emits `stale: false` past its horizon.
        if live_clock {
            let publish_ms = kaijutsu_types::now_millis();
            weather.stale = weather.is_stale_at(publish_ms);
        }

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }

        let snapshot = Arc::new(weather);
        kernel.weather_store().publish(Arc::clone(&snapshot));
        kernel
            .weather_flows()
            .publish(WeatherFlow::Updated { weather: Arc::clone(&snapshot) });
        Some(snapshot)
    }
}

/// Spawn the dedicated off-clock operational weather sampler task.
///
/// Runs independently of `beat-scheduler` and executes each blocking SQLite +
/// sysfs sample via `tokio::task::spawn_blocking` so Tokio async worker threads
/// are never stalled. Exits cleanly when `shutdown` is cancelled.
pub fn spawn_weather_sampler(
    kernel: Arc<Kernel>,
    config: WeatherConfig,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let clamped_interval = config.sample_interval.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut sampler = Some(WeatherSampler::new(WeatherConfig {
            sample_interval: clamped_interval,
            ..config
        }));
        let mut interval = tokio::time::interval(clamped_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    let Some(mut owned_sampler) = sampler.take() else {
                        break;
                    };
                    let kernel_clone = Arc::clone(&kernel);
                    let cancel_clone = shutdown.clone();
                    match tokio::task::spawn_blocking(move || {
                        owned_sampler.sample_kernel_live(&kernel_clone, &cancel_clone);
                        owned_sampler
                    })
                    .await
                    {
                        Ok(returned) => sampler = Some(returned),
                        Err(e) => {
                            tracing::error!(error = %e, "weather: blocking sampler task panicked");
                            break;
                        }
                    }
                }
            }
        }
    })
}

fn project_cgroup_slice(
    stats: &CgroupStats,
    prev_cpu: &mut Option<(u64, u64)>,
    mono_ms: u64,
) -> LocalCgroupSlice {
    let (cpu_delta_usec, cpu_util) = match stats.cpu_usage_usec {
        Some(curr) => {
            let result = match *prev_cpu {
                Some((prev_val, prev_ms)) if mono_ms > prev_ms => {
                    let delta = curr.saturating_sub(prev_val);
                    let elapsed_usec = (mono_ms - prev_ms).saturating_mul(1_000).max(1);
                    (Some(delta), Some((delta as f64) / (elapsed_usec as f64)))
                }
                _ => (None, None),
            };
            *prev_cpu = Some((curr, mono_ms));
            result
        }
        None => {
            // Clear the previous pair so a reading gap never inflates utilization on resume.
            *prev_cpu = None;
            (None, None)
        }
    };
    LocalCgroupSlice {
        cpu_usage_usec: stats.cpu_usage_usec,
        cpu_delta_usec,
        cpu_util,
        cpu_throttled_usec: stats.cpu_throttled_usec,
        memory_current_bytes: stats.memory_current,
        memory_peak_bytes: stats.memory_peak,
        pids_current: stats.pids_current,
        psi_cpu_some_avg10: stats.psi_cpu_some_avg10,
        psi_memory_some_avg10: stats.psi_memory_some_avg10,
        psi_io_some_avg10: stats.psi_io_some_avg10,
    }
}

fn project_remote_nodes(
    heartbeats: &[RemoteNodeHeartbeat],
    now_ms: u64,
) -> (RemoteNodesWeather, f64) {
    if heartbeats.is_empty() {
        return (RemoteNodesWeather::default(), 1.0);
    }

    let mut nodes = Vec::with_capacity(heartbeats.len());
    let mut healthy_count = 0usize;
    let mut score_sum = 0.0f64;

    for hb in heartbeats {
        let age_ms = now_ms.saturating_sub(hb.last_heartbeat_ms);
        let node_healthy = hb.healthy && age_ms < REMOTE_HEARTBEAT_EXPIRED_MS;
        if node_healthy {
            healthy_count += 1;
        }
        let score = if !hb.healthy || age_ms >= REMOTE_HEARTBEAT_EXPIRED_MS {
            0.0
        } else {
            let age_factor = if age_ms <= REMOTE_HEARTBEAT_FRESH_MS {
                1.0
            } else {
                let span = (REMOTE_HEARTBEAT_EXPIRED_MS - REMOTE_HEARTBEAT_FRESH_MS) as f64;
                clamp01(1.0 - (age_ms - REMOTE_HEARTBEAT_FRESH_MS) as f64 / span)
            };
            let rtt_factor = hb
                .last_rtt_ms
                .map(|rtt| 1.0 / (1.0 + (rtt as f64) / 500.0))
                .unwrap_or(1.0);
            clamp01(age_factor * rtt_factor)
        };
        score_sum += score;

        nodes.push(RemoteNodeWeather {
            provider: hb.provider.clone(),
            label: hb.label.clone(),
            workspace: hb.workspace.clone(),
            confinement_backend: hb.confinement_backend.clone(),
            max_concurrent_ops: hb.max_concurrent_ops,
            last_heartbeat_ms: hb.last_heartbeat_ms,
            heartbeat_age_ms: age_ms,
            last_rtt_ms: hb.last_rtt_ms,
            healthy: node_healthy,
        });
    }

    let health = clamp01(score_sum / (heartbeats.len() as f64));
    (
        RemoteNodesWeather {
            connected: nodes.len(),
            healthy: healthy_count,
            nodes,
        },
        health,
    )
}

fn clamp01(v: f64) -> f64 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
}

/// Smooth saturating curve mapping `[0, inf) -> [0, 1)` with `f(half_point) = 0.5`.
fn sat_hill(val: f64, half_point: f64) -> f64 {
    if !val.is_finite() || val <= 0.0 || !half_point.is_finite() || half_point <= 0.0 {
        return 0.0;
    }
    clamp01(val / (val + half_point))
}

fn ema(prev: f64, raw: f64, alpha: f64) -> f64 {
    let a = clamp01(alpha);
    clamp01(prev + a * (clamp01(raw) - prev))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use approval_ledger::types::{NewAsk, NewOption, Origin};
    use kaijutsu_confinement::{BackendKind, BackendStatus};
    use kaijutsu_types::{
        BlockId, BlockSnapshot, ContextState, PrincipalId, Role, WorkspaceId,
    };

    use crate::kernel_db::{CharacterRow, ContextRow, KernelDb};
    use crate::llm::stream::{CouncilUsageExtra, LiveCouncilStats};
    use crate::vfs::{MemoryBackend, PulseFs, VfsError, VfsOps};

    async fn test_kernel() -> Arc<Kernel> {
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let ws = WorkspaceId::new();
        let owner = PrincipalId::system();
        db.lock()
            .insert_workspace(&crate::kernel_db::WorkspaceRow {
                workspace_id: ws,
                label: "weather-ws".into(),
                description: None,
                created_at: 1,
                created_by: owner,
                archived_at: None,
            })
            .unwrap();
        let blocks = Arc::new(crate::BlockStore::with_db(db.clone(), ws, owner));
        let kernel = Kernel::new("weather-test", Path::new("/tmp"), blocks, db).await;
        kernel
            .mount(
                kaijutsu_types::paths::PULSE_RUN_ROOT,
                PulseFs::new(kernel.weather_store().clone()),
            )
            .await;
        Arc::new(kernel)
    }

    fn insert_character(db: &KernelDb, principal_id: PrincipalId, name: &str, root: bool) {
        db.insert_character(&CharacterRow {
            principal_id,
            name: name.to_string(),
            created_at: 1,
            retired_at: None,
            handoff_ctx: None,
            root,
            root_ctx: None,
            rc_dir: None,
            console_ctx: None,
            mcp_hub_ctx: None,
        })
        .unwrap();
    }

    fn insert_context_row(
        db: &KernelDb,
        ctx: ContextId,
        label: Option<&str>,
        performer: PrincipalId,
        created_by: PrincipalId,
    ) {
        let ws = db.list_workspaces().unwrap()[0].workspace_id;
        let row = ContextRow {
            context_id: ctx,
            label: label.map(str::to_string),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: 1,
            created_by,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: Some(ws),
            preset_id: None,
            concluded_at: None,
            last_activity_at: Some(1),
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: Some(performer),
            supervisor_ctx: None,
            persona: None,
            board_id: None,
        };
        db.insert_context_with_document(&row, ws).unwrap();
    }

    fn insert_pending_ask(db: &KernelDb, ctx: ContextId, actor: PrincipalId, reviewer: PrincipalId) {
        insert_pending_ask_raw(db, ctx.as_bytes().to_vec(), actor, reviewer);
    }

    fn insert_pending_ask_raw(
        db: &KernelDb,
        context_id_bytes: Vec<u8>,
        actor: PrincipalId,
        reviewer: PrincipalId,
    ) {
        let ask = NewAsk {
            context_id: context_id_bytes,
            actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(),
            principal_id: actor.as_bytes().to_vec(),
            origin: Origin::ShellGate,
            instance: None,
            tool: Some("shell".into()),
            hook_id: None,
            description: "allow test".into(),
            statements: vec![],
            authorized_label: None,
            rc_run_id: None,
            expires_at: None,
            options: vec![NewOption {
                option_id: "allow".into(),
                label: "Allow".into(),
                kind: "allow_once".into(),
            }],
            signals: vec![],
            cwd: None,
            exec_source: None,
            exec_stdin: None,
            env: vec![],
            continuation_epoch: None,
        };
        db.create_approval_ask(&ask, false).unwrap();
    }

    #[test]
    fn lock_wait_histogram_treats_uncontended_as_zero_and_measures_p95() {
        let hist = LockWaitHistogram::new();
        for _ in 0..100 {
            hist.record_wait_us(15);
        }
        assert_eq!(hist.p95_ms(), 0.0);

        let before = hist.snapshot();
        for _ in 0..18 {
            hist.record_wait_us(40);
        }
        hist.record_wait_us(12_000); // 12ms -> bucket [10ms, 25ms) -> rep 17.5ms
        hist.record_wait_us(15_000);
        let after = hist.snapshot();
        let p95 = LockWaitHistogram::p95_ms_from_delta(&before, &after);
        assert!(p95 >= 10.0 && p95 <= 25.0, "expected p95 in 10..25ms, got {p95}");

        // Next idle window with no new samples returns 0.0.
        assert_eq!(LockWaitHistogram::p95_ms_from_delta(&after, &after), 0.0);
    }

    #[test]
    fn normalization_clamps_to_unit_interval_smooths_monotonically_and_tracks_staleness() {
        let mut sampler = WeatherSampler::new(WeatherConfig {
            sample_interval: Duration::from_millis(1000),
            stale_after_ms: 5_000,
            ema_alpha: 0.4,
        });

        let base_inputs = RawWeatherInputs {
            hud: HudAggregate::default(),
            active_turns: 0,
            public_burst_pressure: 0.0,
            db_lock_wait_p95_ms: 0.0,
            pending_asks_count: 0,
            commits_delta: 0,
            rotations_delta: 0,
            confinement: ConfinementTelemetry {
                status: BackendStatus {
                    kind: BackendKind::ProcessPriority,
                    degraded_reason: None,
                    anchor_path: None,
                    controllers: vec![],
                },
                service: None,
                exec: None,
            },
            remote_heartbeats: vec![],
        };

        // Cold store reports stale=true.
        let store = WeatherStore::new(5_000);
        assert!(store.snapshot_at(10_000).stale);

        // First sample at rest seeds EMA cleanly at 0 (remote_rig_health = 1.0).
        let s1 = sampler.sample_from_inputs(base_inputs.clone(), 10_000);
        assert!(!s1.stale);
        assert_eq!(s1.channels.pending_asks, 0.0);
        assert_eq!(s1.channels.db_contention, 0.0);
        assert_eq!(s1.channels.cadence, 0.0);
        assert_eq!(s1.channels.remote_rig_health, 1.0);

        // Step input: sustained extreme pressure should climb monotonically and stay <= 1.0.
        let hot_inputs = RawWeatherInputs {
            hud: HudAggregate {
                visible_entries: 10,
                judging_in_flight: 8,
                streaming_council: 4,
                total_tps: 400.0,
                median_ttft_ms: Some(12_000),
                p95_ttft_ms: Some(90_000),
            },
            active_turns: 64,
            public_burst_pressure: 5.0, // deliberately > 1.0 to verify clamping
            db_lock_wait_p95_ms: 500.0,
            pending_asks_count: 100,
            commits_delta: 500,
            rotations_delta: 20,
            confinement: ConfinementTelemetry {
                status: BackendStatus {
                    kind: BackendKind::CgroupV2,
                    degraded_reason: None,
                    anchor_path: Some("/sys/fs/cgroup/test".into()),
                    controllers: vec!["cpu".into(), "io".into()],
                },
                service: Some(CgroupStats {
                    psi_cpu_some_avg10: Some(95.0),
                    ..Default::default()
                }),
                exec: Some(CgroupStats {
                    psi_cpu_some_avg10: Some(250.0), // deliberately > 100 to verify clamping
                    ..Default::default()
                }),
            },
            remote_heartbeats: vec![],
        };

        let mut prev = s1.channels;
        let mut last_snap = s1;
        for step in 1..=6u64 {
            let snap = sampler.sample_from_inputs(hot_inputs.clone(), 10_000 + step * 1_000);
            let c = snap.channels;
            for (name, val) in [
                ("load", c.load),
                ("turn_pressure", c.turn_pressure),
                ("burst_pressure", c.burst_pressure),
                ("db_contention", c.db_contention),
                ("pending_asks", c.pending_asks),
                ("cadence", c.cadence),
                ("remote_rig_health", c.remote_rig_health),
            ] {
                assert!(
                    val.is_finite() && (0.0..=1.0).contains(&val),
                    "channel {name} out of [0,1]: {val}"
                );
            }
            assert!(c.load >= prev.load, "load must climb monotonically");
            assert!(c.turn_pressure >= prev.turn_pressure, "turn_pressure must climb");
            assert!(c.burst_pressure >= prev.burst_pressure, "burst_pressure must climb");
            assert!(c.db_contention >= prev.db_contention, "db_contention must climb");
            assert!(c.pending_asks >= prev.pending_asks, "pending_asks must climb");
            assert!(c.cadence >= prev.cadence, "cadence must climb");
            prev = c;
            last_snap = snap;
        }
        assert!(prev.load > 0.9);
        assert!(prev.db_contention > 0.9);
        assert!(prev.pending_asks > 0.9);

        // Staleness: fresh right after sample, stale once past stale_after_ms.
        store.publish(Arc::new(last_snap.clone()));
        assert!(!store.snapshot_at(last_snap.sampled_at_ms + 4_999).stale);
        assert!(!store.snapshot_at(last_snap.sampled_at_ms + 5_000).stale);
        assert!(store.snapshot_at(last_snap.sampled_at_ms + 5_001).stale);

        // Non-finite inputs clamp safely to 0.0.
        let clamped = WeatherChannels {
            load: f64::NAN,
            turn_pressure: f64::INFINITY,
            burst_pressure: f64::NEG_INFINITY,
            db_contention: -5.0,
            pending_asks: 99.0,
            cadence: 0.5,
            remote_rig_health: 1.5,
        }
        .clamped();
        assert_eq!(clamped.load, 0.0);
        assert_eq!(clamped.turn_pressure, 0.0);
        assert_eq!(clamped.burst_pressure, 0.0);
        assert_eq!(clamped.db_contention, 0.0);
        assert_eq!(clamped.pending_asks, 1.0);
        assert_eq!(clamped.cadence, 0.5);
        assert_eq!(clamped.remote_rig_health, 1.0);
    }

    #[test]
    fn idle_hud_history_does_not_hold_turn_pressure_elevated_and_cpu_gap_resets_cleanly() {
        let store = crate::hud::KernelHudStore::new();
        let ctx = ContextId::new();
        store.record_council_done(
            ctx,
            &CouncilUsageExtra {
                tps_tenths: Some(420),
                first_token_ms: 8_000,
                ..Default::default()
            },
        );
        // Completed turn with no live stream must aggregate to 0 TPS and None TTFT.
        let agg = store.aggregate_visible(|_| true);
        assert_eq!(agg.streaming_council, 0);
        assert_eq!(agg.total_tps, 0.0);
        assert_eq!(agg.p95_ttft_ms, None);

        // Even if a caller passed a residual p95_ttft_ms with 0 active turns,
        // turn_pressure stays 0.0.
        let mut sampler = WeatherSampler::new(WeatherConfig {
            sample_interval: Duration::from_millis(1000),
            stale_after_ms: 5_000,
            ema_alpha: 1.0,
        });
        let make = |exec_cpu: Option<u64>, p95_ttft: Option<u32>| RawWeatherInputs {
            hud: HudAggregate {
                p95_ttft_ms: p95_ttft,
                ..Default::default()
            },
            active_turns: 0,
            public_burst_pressure: 0.0,
            db_lock_wait_p95_ms: 0.0,
            pending_asks_count: 0,
            commits_delta: 0,
            rotations_delta: 0,
            confinement: ConfinementTelemetry {
                status: BackendStatus {
                    kind: BackendKind::CgroupV2,
                    degraded_reason: None,
                    anchor_path: Some("/sys/fs/cgroup/test".into()),
                    controllers: vec!["cpu".into()],
                },
                service: None,
                exec: exec_cpu.map(|u| CgroupStats {
                    cpu_usage_usec: Some(u),
                    ..Default::default()
                }),
            },
            remote_heartbeats: vec![],
        };
        let idle = sampler.sample_from_inputs(make(Some(100_000), Some(10_000)), 1_000);
        assert_eq!(idle.channels.turn_pressure, 0.0);

        // Missing CPU sample clears baseline; resuming 10s later with +9_000_000us
        // must NOT fabricate a spike on the first resumed tick.
        let _gap = sampler.sample_from_inputs(make(None, None), 2_000);
        let resumed = sampler.sample_from_inputs(make(Some(9_100_000), None), 3_000);
        assert_eq!(resumed.local_cgroup.exec.as_ref().unwrap().cpu_delta_usec, None);
        assert_eq!(resumed.local_cgroup.exec.as_ref().unwrap().cpu_util, None);
    }

    #[test]
    fn local_cgroup_and_remote_kaishd_nodes_stay_distinct() {
        let mut sampler = WeatherSampler::new(WeatherConfig {
            sample_interval: Duration::from_millis(1000),
            stale_after_ms: 5_000,
            ema_alpha: 1.0,
        });

        let make_inputs = |service_cpu: u64, exec_cpu: u64, nodes: Vec<RemoteNodeHeartbeat>| RawWeatherInputs {
            hud: HudAggregate::default(),
            active_turns: 0,
            public_burst_pressure: 0.0,
            db_lock_wait_p95_ms: 0.0,
            pending_asks_count: 0,
            commits_delta: 0,
            rotations_delta: 0,
            confinement: ConfinementTelemetry {
                status: BackendStatus {
                    kind: BackendKind::CgroupV2,
                    degraded_reason: None,
                    anchor_path: Some("/sys/fs/cgroup/kaijutsu.scope".into()),
                    controllers: vec!["cpu".into(), "memory".into(), "io".into()],
                },
                service: Some(CgroupStats {
                    cpu_usage_usec: Some(service_cpu),
                    memory_current: Some(64 * 1024 * 1024),
                    pids_current: Some(4),
                    psi_cpu_some_avg10: Some(2.5),
                    ..Default::default()
                }),
                exec: Some(CgroupStats {
                    cpu_usage_usec: Some(exec_cpu),
                    memory_current: Some(256 * 1024 * 1024),
                    pids_current: Some(12),
                    psi_cpu_some_avg10: Some(40.0),
                    psi_io_some_avg10: Some(15.0),
                    ..Default::default()
                }),
            },
            remote_heartbeats: nodes,
        };

        let remote_nodes = vec![
            RemoteNodeHeartbeat {
                provider: "SHA256:rig-alpha".into(),
                label: Some("build/linux".into()),
                workspace: "main".into(),
                confinement_backend: "cgroup_v2".into(),
                max_concurrent_ops: 8,
                connected_at_ms: 1_000,
                last_heartbeat_ms: 11_500,
                last_rtt_ms: Some(10),
                healthy: true,
            },
            RemoteNodeHeartbeat {
                provider: "SHA256:rig-beta".into(),
                label: Some("gpu/bench".into()),
                workspace: "bench".into(),
                confinement_backend: "process_priority".into(),
                max_concurrent_ops: 4,
                connected_at_ms: 1_000,
                last_heartbeat_ms: 11_000,
                last_rtt_ms: None,
                healthy: false,
            },
        ];

        let _s1 = sampler.sample_from_inputs(make_inputs(100_000, 200_000, remote_nodes.clone()), 10_000);
        let s2 = sampler.sample_from_inputs(make_inputs(150_000, 900_000, remote_nodes), 11_000);

        // Verify local_cgroup and remote_nodes are distinct JSON sub-objects.
        let json: serde_json::Value = serde_json::to_value(&s2).unwrap();
        assert_eq!(json["local_cgroup"]["backend"], "cgroup_v2");
        assert_eq!(json["local_cgroup"]["available"], true);
        assert_eq!(json["local_cgroup"]["service"]["cpu_delta_usec"], 50_000);
        assert_eq!(json["local_cgroup"]["exec"]["cpu_delta_usec"], 700_000);
        assert_eq!(json["local_cgroup"]["exec"]["memory_current_bytes"], 256 * 1024 * 1024);

        assert_eq!(json["remote_nodes"]["connected"], 2);
        assert_eq!(json["remote_nodes"]["healthy"], 1);
        assert_eq!(json["remote_nodes"]["nodes"].as_array().unwrap().len(), 2);
        assert_eq!(json["remote_nodes"]["nodes"][0]["label"], "build/linux");
        assert_eq!(json["remote_nodes"]["nodes"][0]["healthy"], true);
        assert_eq!(json["remote_nodes"]["nodes"][1]["healthy"], false);

        // No unfiltered RuntimePool object in public JSON.
        assert!(json["sensors"].get("pool").is_none());

        // One healthy (~0.98) + one unhealthy (0.0) averages around ~0.49; local load > 0.
        assert!(s2.channels.load > 0.35, "local cgroup load should reflect exec CPU/PSI");
        assert!(
            s2.channels.remote_rig_health > 0.4 && s2.channels.remote_rig_health < 0.55,
            "remote_rig_health should reflect 1/2 healthy remote rigs, got {}",
            s2.channels.remote_rig_health
        );
    }

    #[tokio::test]
    async fn privacy_isolation_zero_delta_for_isolated_private_and_console_assist_contexts() {
        let kernel = test_kernel().await;
        let owner = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let root_console = ContextId::new();

        // Set up owner + internal actor + root console + hidden contexts.
        let isolated_prefixed = ContextId::new();
        let isolated_explicit = ContextId::new();
        let isolated_explicit_succ = ContextId::new();
        let private_prefixed = ContextId::new();
        let private_prefixed_succ = ContextId::new();
        let assist_ctx = ContextId::new();
        let public_ctx = ContextId::new();
        let public_succ = ContextId::new();
        let file_doc = ContextId::new();

        let assist_actor = {
            let db = kernel.kernel_db().lock();
            insert_character(&db, owner, "owner-person", true);
            insert_character(&db, reviewer, "reviewer", false);
            let assist_actor = db.ensure_internal_actor(owner).unwrap();

            insert_context_row(&db, root_console, Some("console"), owner, owner);
            insert_context_row(&db, isolated_prefixed, Some("isolated-secret"), owner, owner);
            insert_context_row(&db, isolated_explicit, Some("secret-explicit"), owner, owner);
            insert_context_row(&db, isolated_explicit_succ, Some("secret-explicit-next"), owner, owner);
            db.set_context_isolated(isolated_explicit, owner).unwrap();
            insert_context_row(&db, private_prefixed, Some("private-notes"), owner, owner);
            insert_context_row(&db, private_prefixed_succ, Some("private-notes-next"), owner, owner);
            insert_context_row(&db, assist_ctx, Some("assist-room"), assist_actor, owner);
            db.register_console_assist(assist_ctx, owner, root_console, assist_actor)
                .unwrap();
            insert_context_row(&db, public_ctx, Some("public-work"), owner, owner);
            insert_context_row(&db, public_succ, Some("public-work-next"), owner, owner);
            assist_actor
        };

        // Pre-create conversation documents (including public_ctx so its baseline
        // is seeded at 0 before the baseline sample).
        kernel
            .blocks()
            .create_document(public_ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        kernel
            .blocks()
            .create_document(file_doc, crate::DocumentKind::File, None)
            .unwrap();

        let mut weather_sub = kernel.weather_flows().subscribe("weather.updated");
        let mut sampler = WeatherSampler::new(WeatherConfig {
            sample_interval: Duration::from_millis(1000),
            stale_after_ms: 5_000,
            ema_alpha: 1.0,
        });

        // Baseline sample before any private activity.
        let s1 = sampler.sample_kernel(&kernel, 100_000).expect("baseline sample");
        let ev1 = weather_sub.try_recv().expect("baseline WeatherFlow event");
        assert_eq!(ev1.payload.weather().channels, s1.channels);

        // Generate commits, rotations, pending asks, malformed ask context_id,
        // File document edits, active turns, HUD activity, AND real RuntimePool
        // slot reservations across ALL hidden context classes.
        for hidden_ctx in [isolated_prefixed, isolated_explicit, private_prefixed, assist_ctx] {
            kernel
                .blocks()
                .create_document(hidden_ctx, crate::DocumentKind::Conversation, None)
                .unwrap();
            for seq in 1..=3u64 {
                let block = BlockSnapshot::text(
                    BlockId::new(hidden_ctx, owner, seq),
                    None,
                    Role::User,
                    "classified payload",
                );
                kernel
                    .blocks()
                    .insert_from_snapshot(hidden_ctx, block, None)
                    .unwrap();
            }
        }
        // Internal DocKind::File buffer commit must not pollute conversation cadence.
        let file_block = BlockSnapshot::text(
            BlockId::new(file_doc, owner, 1),
            None,
            Role::User,
            "private file buffer",
        );
        kernel
            .blocks()
            .insert_from_snapshot(file_doc, file_block, None)
            .unwrap();
        {
            let db = kernel.kernel_db().lock();
            insert_pending_ask(&db, isolated_prefixed, owner, reviewer);
            insert_pending_ask(&db, isolated_explicit, owner, reviewer);
            insert_pending_ask(&db, private_prefixed, owner, reviewer);
            insert_pending_ask(&db, assist_ctx, assist_actor, reviewer);
            // Malformed context_id bytes must also be excluded (fail closed).
            insert_pending_ask_raw(&db, vec![0xDE, 0xAD], owner, reviewer);
            db.commit_rotation(isolated_explicit, isolated_explicit_succ).unwrap();
            db.commit_rotation(private_prefixed, private_prefixed_succ).unwrap();
            // Explicit isolation must carry over to the successor after rotation.
            assert_eq!(
                db.isolated_context_owner(isolated_explicit_succ).unwrap(),
                Some(owner),
                "rotating an explicitly isolated context must preserve isolation on successor"
            );
        }
        // Commit inside the rotated isolated successor too — still hidden!
        kernel
            .blocks()
            .create_document(isolated_explicit_succ, crate::DocumentKind::Conversation, None)
            .unwrap();
        let succ_block = BlockSnapshot::text(
            BlockId::new(isolated_explicit_succ, owner, 1),
            None,
            Role::User,
            "classified successor payload",
        );
        kernel
            .blocks()
            .insert_from_snapshot(isolated_explicit_succ, succ_block, None)
            .unwrap();

        let _j1 = kernel.hud().begin_judging(isolated_prefixed, "shell");
        let _j2 = kernel.hud().begin_judging(private_prefixed, "shell");
        let _j3 = kernel.hud().begin_judging(assist_ctx, "shell");
        let stats = Arc::new(LiveCouncilStats::default());
        stats.tps_tenths.store(450, Ordering::Relaxed);
        stats.ttft_ms.store(3200, Ordering::Relaxed);
        let _c1 = kernel.hud().begin_council_stream(assist_ctx, stats);
        let _turn1 = kernel.turns().begin(isolated_prefixed);
        let _turn2 = kernel.turns().begin(private_prefixed);
        let _turn3 = kernel.turns().begin(assist_ctx);
        // Reserve real RuntimePool slots across all three classes to prove zero
        // subtraction oracle in SystemWeather.
        let _pool_turn = kernel.reserve_turn_slot().unwrap();
        let _pool_burst = kernel.reserve_burst_slot().unwrap();
        let _pool_bg = kernel.reserve_background_slot().unwrap();

        assert!(
            kernel.kernel_db().lock().list_pending_asks().unwrap().len() >= 3,
            "hidden/malformed rows should exist in KernelDb before sampling"
        );

        // Sample AFTER hidden activity: MUST produce ZERO delta everywhere!
        let s2 = sampler.sample_kernel(&kernel, 101_000).expect("post-private sample");
        let ev2 = weather_sub.try_recv().expect("post-private WeatherFlow event");

        assert_eq!(s2.channels, s1.channels, "hidden activity must produce zero channel delta");
        assert_eq!(s2.sensors, s1.sensors, "hidden activity must produce zero sensor delta");
        assert_eq!(ev2.payload.weather().channels, s1.channels);
        assert_eq!(ev2.payload.weather().sensors, s1.sensors);

        // Read back through /run/pulse/weather.json and confirm zero private leakage.
        let vfs_bytes = kernel
            .vfs()
            .read_all(Path::new("/run/pulse/weather.json"))
            .await
            .unwrap();
        let vfs_text = String::from_utf8(vfs_bytes).unwrap();
        for forbidden in ["isolated-secret", "private-notes", "assist-room", "secret-explicit"] {
            assert!(!vfs_text.contains(forbidden), "leaked hidden label {forbidden}: {vfs_text}");
        }
        let parsed: SystemWeather = serde_json::from_str(&vfs_text).unwrap();
        assert_eq!(parsed.channels, s1.channels);
        assert_eq!(parsed.sensors, s1.sensors);

        // Drop private_prefixed's in-flight guards before un-hiding it so only
        // its historical commits are tested for baseline-jump suppression.
        drop(_j2);
        drop(_turn2);

        // Removing the `private-` label from a context that accumulated commits
        // while hidden must seed its baseline with ZERO commits_delta jump!
        {
            let db = kernel.kernel_db().lock();
            db.conn_for_ledger()
                .execute(
                    "UPDATE contexts SET label = 'unhidden-later' WHERE context_id = ?1",
                    rusqlite::params![private_prefixed.as_bytes().as_slice()],
                )
                .unwrap();
        }
        let s_unhidden = sampler
            .sample_kernel(&kernel, 101_500)
            .expect("unhidden baseline seed sample");
        let _ = weather_sub.try_recv();
        assert_eq!(
            s_unhidden.sensors.commits_delta, 0,
            "un-hiding a previously private context must not dump its hidden commits into cadence"
        );

        // Archiving / forgetting cleans its entry out of commits_by_context,
        // and deleting a non-context document does the same.
        kernel.blocks().forget_commit_counter(private_prefixed);
        assert!(
            !kernel
                .blocks()
                .commit_counts_snapshot()
                .iter()
                .any(|(ctx, _)| *ctx == private_prefixed)
        );
        let mem_blocks = crate::BlockStore::new(owner);
        let ephemeral_ctx = ContextId::new();
        mem_blocks
            .create_document(ephemeral_ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        assert!(mem_blocks.commit_counts_snapshot().iter().any(|(c, _)| *c == ephemeral_ctx));
        mem_blocks.delete_document(ephemeral_ctx).unwrap();
        assert!(!mem_blocks.commit_counts_snapshot().iter().any(|(c, _)| *c == ephemeral_ctx));

        // Now generate activity in a PUBLIC context and confirm metrics DO move.
        let pub_block = BlockSnapshot::text(
            BlockId::new(public_ctx, owner, 1),
            None,
            Role::User,
            "public work",
        );
        kernel
            .blocks()
            .insert_from_snapshot(public_ctx, pub_block, None)
            .unwrap();
        {
            let db = kernel.kernel_db().lock();
            db.commit_rotation(public_ctx, public_succ).unwrap();
            // Raise the public ask on the live successor (rotating archives
            // the predecessor and sweeps its unresolved asks).
            insert_pending_ask(&db, public_succ, owner, reviewer);
        }
        let _pub_judge = kernel.hud().begin_judging(public_succ, "shell");
        let _pub_turn = kernel.turns().begin(public_succ);

        let s3 = sampler.sample_kernel(&kernel, 102_000).expect("post-public sample");
        let ev3 = weather_sub.try_recv().expect("post-public WeatherFlow event");
        assert_eq!(ev3.payload.weather().channels, s3.channels);
        assert_eq!(s3.sensors.commits_delta, 1, "public commit counted");
        assert_eq!(s3.sensors.rotations_delta, 1, "public rotation counted");
        assert_eq!(s3.sensors.pending_asks_count, 1, "public pending ask counted");
        assert_eq!(s3.sensors.active_turns, 1, "public active turn counted");
        assert_eq!(s3.sensors.judging_in_flight, 1, "public judging counted");
        assert!(s3.channels.cadence > 0.0);
        assert!(s3.channels.pending_asks > 0.0);
        assert!(s3.channels.turn_pressure > 0.0);
    }

    #[tokio::test]
    async fn database_fault_fails_closed_without_publishing_or_resetting_staleness() {
        for table in ["isolated_contexts", "console_assists", "approvals"] {
            let kernel = test_kernel().await;
            let mut sub = kernel.weather_flows().subscribe("weather.updated");
            let mut sampler = WeatherSampler::default();

            // Take one valid sample first so we can verify a fault leaves it untouched.
            let initial = sampler
                .sample_kernel(&kernel, 50_000)
                .expect("healthy sample succeeds");
            assert!(sub.try_recv().is_some());
            assert_eq!(initial.sample_seq, 1);

            // Inject DB fault by dropping a visibility/approvals table.
            kernel
                .kernel_db()
                .lock()
                .conn_for_ledger()
                .execute_batch(&format!("DROP TABLE {table}"))
                .unwrap();

            assert!(
                sampler.sample_kernel(&kernel, 52_000).is_none(),
                "dropping {table} must fail closed and return None"
            );
            assert!(
                sub.try_recv().is_none(),
                "dropping {table} must publish zero FlowBus weather events"
            );
            // Stored snapshot stays at sample_seq 1, so past stale_after_ms it flips stale.
            assert_eq!(kernel.weather_store().latest_raw().sample_seq, 1);
            assert!(kernel.weather_store().snapshot_at(56_000).stale);
        }
    }

    #[tokio::test]
    async fn off_clock_sampler_publishes_to_vfs_and_timing_bus_and_vfs_refuses_writes() {
        let kernel = test_kernel().await;

        // Cold state before sampler runs: /run/pulse/weather.json exists with stale=true.
        let cold_raw = kernel
            .vfs()
            .read_all(Path::new("/run/pulse/weather.json"))
            .await
            .unwrap();
        let cold: SystemWeather = serde_json::from_slice(&cold_raw).unwrap();
        assert!(cold.stale, "pre-first-sample snapshot must report stale=true");
        assert_eq!(cold.sample_seq, 0);

        // Writes to /run/pulse/weather.json are refused.
        let err = kernel
            .vfs()
            .write_all(Path::new("/run/pulse/weather.json"), b"{}")
            .await
            .unwrap_err();
        assert!(
            matches!(err, VfsError::ReadOnly | VfsError::ReadOnlyMount(_)),
            "expected ReadOnly refusal, got {err:?}"
        );

        // Subscribe to Timing lane and start the off-clock sampler (also verify
        // Duration::ZERO is safely clamped instead of panicking).
        let mut sub = kernel.weather_flows().subscribe("weather.updated");
        let shutdown = CancellationToken::new();
        let handle = spawn_weather_sampler(
            Arc::clone(&kernel),
            WeatherConfig {
                sample_interval: Duration::ZERO,
                stale_after_ms: 5_000,
                ema_alpha: 0.35,
            },
            shutdown.clone(),
        );

        let msg = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("sampler publishes off-clock without beat-scheduler")
            .expect("weather subscription open");
        assert_eq!(msg.topic, "weather.updated");
        assert!(!msg.payload.weather().stale);
        assert!(msg.payload.weather().sample_seq >= 1);

        // VFS reflects the fresh sample.
        let fresh_raw = kernel
            .vfs()
            .read_all(Path::new("/run/pulse/weather.json"))
            .await
            .unwrap();
        let fresh: SystemWeather = serde_json::from_slice(&fresh_raw).unwrap();
        assert!(!fresh.stale);
        assert!(fresh.sample_seq >= 1);

        shutdown.cancel();
        handle.await.unwrap();
    }

    #[test]
    fn musician_tick_weather_script_respects_opt_in_and_handles_stale_malformed_or_missing() {
        crate::run_test_on_kaish_thread(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let kernel = test_kernel().await;
                    let kaish = crate::runtime::embedded_kaish::EmbeddedKaish::new(
                        "weather-musician-test",
                        kernel.blocks().clone(),
                        Arc::clone(&kernel),
                        None,
                    )
                    .unwrap();

                    // Extract the exact KJ_LISTEN_SYSTEM stanza from the shipped S10-drive.kai.
                    let script = crate::seed_scripts::seed_body("/config/rc/musician/tick/S10-drive.kai")
                        .expect("musician tick script seeded");
                    let start = script
                        .find("if [[ \"${KJ_LISTEN_SYSTEM:-}\" = \"1\" ]]; then")
                        .expect("S10-drive.kai must guard system weather behind KJ_LISTEN_SYSTEM=1");
                    let end = script[start..]
                        .find("\nkj drive ")
                        .map(|i| start + i)
                        .expect("stanza sits before kj drive");
                    let stanza = &script[start..end];

                    let run_stanza = |env_decl: &str| {
                        let program = format!("set -e\nextra=\"\"\n{env_decl}\n{stanza}\nprintf '%s' \"$extra\"");
                        let kaish = &kaish;
                        async move {
                            kaish
                                .execute_with_options(&program, kaish_kernel::ExecuteOptions::default())
                                .await
                                .unwrap()
                        }
                    };

                    // 1. Fresh snapshot available; test genuinely unset, empty, and "0".
                    let mut sampler = WeatherSampler::default();
                    let now_ms = kaijutsu_types::now_millis();
                    let snap = sampler.sample_from_inputs(
                        RawWeatherInputs {
                            hud: HudAggregate::default(),
                            active_turns: 2,
                            public_burst_pressure: 0.0,
                            db_lock_wait_p95_ms: 4.0,
                            pending_asks_count: 3,
                            commits_delta: 8,
                            rotations_delta: 0,
                            confinement: ConfinementTelemetry {
                                status: BackendStatus {
                                    kind: BackendKind::ProcessPriority,
                                    degraded_reason: None,
                                    anchor_path: None,
                                    controllers: vec![],
                                },
                                service: None,
                                exec: None,
                            },
                            remote_heartbeats: vec![],
                        },
                        now_ms,
                    );
                    kernel.weather_store().publish(Arc::new(snap));

                    // Genuinely unset (variable never defined in the shell).
                    let truly_unset = run_stanza("").await;
                    assert_eq!(truly_unset.code, 0, "stderr: {}", truly_unset.err);
                    assert_eq!(truly_unset.text_out(), "", "unset KJ_LISTEN_SYSTEM must not inject weather");

                    let empty = run_stanza("KJ_LISTEN_SYSTEM=\"\"").await;
                    assert_eq!(empty.code, 0, "stderr: {}", empty.err);
                    assert_eq!(empty.text_out(), "", "empty KJ_LISTEN_SYSTEM must not inject weather");

                    let disabled = run_stanza("KJ_LISTEN_SYSTEM=\"0\"").await;
                    assert_eq!(disabled.code, 0, "stderr: {}", disabled.err);
                    assert_eq!(disabled.text_out(), "", "KJ_LISTEN_SYSTEM=0 must not inject weather");

                    // 2. KJ_LISTEN_SYSTEM=1 with fresh snapshot -> compact summary with rig_health & polarity.
                    let enabled = run_stanza("KJ_LISTEN_SYSTEM=\"1\"").await;
                    assert_eq!(enabled.code, 0, "stderr: {}", enabled.err);
                    let enabled_out = enabled.text_out();
                    assert!(
                        enabled_out.contains("System weather (0..1; load..cadence 0=idle..1=high, rig_health 1=healthy):")
                            && enabled_out.contains("load=")
                            && enabled_out.contains("turn=")
                            && enabled_out.contains("asks=")
                            && enabled_out.contains("rig_health="),
                        "expected weather summary with polarity & rig_health, got: {:?}",
                        enabled_out
                    );

                    // 3. KJ_LISTEN_SYSTEM=1 with stale snapshot -> gracefully skipped, exit 0.
                    kernel
                        .weather_store()
                        .publish(Arc::new(SystemWeather::cold(5_000)));
                    let stale = run_stanza("KJ_LISTEN_SYSTEM=\"1\"").await;
                    assert_eq!(stale.code, 0, "stderr: {}", stale.err);
                    assert_eq!(stale.text_out(), "", "stale snapshot must be skipped quietly");

                    // 4. KJ_LISTEN_SYSTEM=1 when /run/pulse/weather.json is absent -> gracefully skipped.
                    let db2 = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
                    let blocks2 = crate::shared_block_store(PrincipalId::system());
                    let no_pulse_kernel =
                        Arc::new(Kernel::new("no-pulse", Path::new("/tmp"), blocks2.clone(), db2).await);
                    let kaish2 = crate::runtime::embedded_kaish::EmbeddedKaish::new(
                        "weather-no-pulse",
                        blocks2,
                        no_pulse_kernel,
                        None,
                    )
                    .unwrap();
                    let program = format!(
                        "set -e\nextra=\"\"\nKJ_LISTEN_SYSTEM=\"1\"\n{stanza}\nprintf '%s' \"$extra\""
                    );
                    let missing = kaish2
                        .execute_with_options(&program, kaish_kernel::ExecuteOptions::default())
                        .await
                        .unwrap();
                    assert_eq!(missing.code, 0, "missing weather.json must not fail tick: {}", missing.err);
                    assert_eq!(missing.text_out(), "");

                    // 5. Malformed JSON, missing fields, and wrong field types must all be
                    //    rejected cleanly (never fabricating default 0/1 values).
                    let db3 = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
                    let blocks3 = crate::shared_block_store(PrincipalId::system());
                    let mem_kernel =
                        Arc::new(Kernel::new("bad-weather", Path::new("/tmp"), blocks3.clone(), db3).await);
                    let mem = MemoryBackend::new();
                    mem_kernel.mount(kaijutsu_types::paths::PULSE_RUN_ROOT, mem).await;
                    let kaish3 = crate::runtime::embedded_kaish::EmbeddedKaish::new(
                        "weather-bad-json",
                        blocks3,
                        Arc::clone(&mem_kernel),
                        None,
                    )
                    .unwrap();

                    for (label, payload) in [
                        ("malformed json", "{invalid"),
                        ("missing fields", r#"{"stale":false}"#),
                        (
                            "wrong field type",
                            r#"{"stale":false,"load":"bad","turn_pressure":0,"burst_pressure":0,"db_contention":0,"pending_asks":0,"cadence":0,"remote_rig_health":1}"#,
                        ),
                    ] {
                        mem_kernel
                            .vfs()
                            .write_all(Path::new("/run/pulse/weather.json"), payload.as_bytes())
                            .await
                            .unwrap();
                        let res = kaish3
                            .execute_with_options(&program, kaish_kernel::ExecuteOptions::default())
                            .await
                            .unwrap();
                        assert_eq!(res.code, 0, "{label} must not fail tick: {}", res.err);
                        assert_eq!(
                            res.text_out(),
                            "",
                            "{label} must be skipped quietly instead of fabricating values"
                        );
                    }
                });
        });
    }
}
