//! Domain metric instruments for kaijutsu.
//!
//! Metrics record through the **global meter provider** installed by
//! [`crate::try_otel_layer`] — there is no tracing-subscriber layer for metrics.
//! Before OTel is initialized the global meter is a no-op, so calling these
//! recorders without an endpoint configured is harmless.
//!
//! Naming follows the OpenTelemetry GenAI semantic conventions
//! (`gen_ai.client.*`, attributes `gen_ai.system` / `gen_ai.request.model`)
//! so the metrics line up with standard dashboards and the collector's
//! spanmetrics output. Spans and metrics use separate namespaces (`llm.*` vs
//! `gen_ai.client.*`). The conventions renamed `gen_ai.system` to
//! `gen_ai.provider.name`; both are sent, so a query over either finds these.
//! `kaijutsu.role` says what a call was for (`turn`, `guardian`, ...). It is a
//! small fixed set: context ids stay on spans, where they add no time series.

use std::sync::LazyLock;

use opentelemetry::KeyValue;
use opentelemetry::global;
use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter};

/// LLM token-usage and operation-count instruments.
pub struct LlmMetrics {
    /// `gen_ai.client.token.usage` — tokens per operation, split by
    /// `gen_ai.token.type` (input / output / cache_read / cache_creation / reasoning).
    token_usage: Histogram<u64>,
    /// `gen_ai.client.prompt_cache.hit_ratio` — fraction (`0.0..=1.0`) of total
    /// prompt tokens satisfied from prompt cache per operation (recorded even
    /// when `cache_read == 0`, whenever `input > 0`).
    cache_hit_ratio: Histogram<f64>,
    /// `gen_ai.client.operation.count` — completed LLM operations.
    operation_count: Counter<u64>,
    /// `kaijutsu.llm.reported_cost` — dollars, for the replies that state their
    /// own cost. It is not a total: most providers report none.
    reported_cost: Counter<f64>,
}

/// The attributes every LLM measurement carries.
fn llm_attributes(provider: &str, model: &str, role: &'static str) -> Vec<KeyValue> {
    vec![
        KeyValue::new("gen_ai.system", provider.to_owned()),
        KeyValue::new("gen_ai.provider.name", provider.to_owned()),
        KeyValue::new("gen_ai.request.model", model.to_owned()),
        KeyValue::new("kaijutsu.role", role),
    ]
}

impl LlmMetrics {
    /// Build the instruments from a meter. Public so tests can bind a meter
    /// backed by an in-memory reader.
    pub fn new(meter: &Meter) -> Self {
        let token_usage = meter
            .u64_histogram("gen_ai.client.token.usage")
            .with_unit("{token}")
            .with_description("Tokens used in an LLM operation, by token type")
            .build();
        let cache_hit_ratio = meter
            .f64_histogram("gen_ai.client.prompt_cache.hit_ratio")
            .with_unit("1")
            .with_description("Fraction of total prompt tokens satisfied from prompt cache (0.0..=1.0)")
            .build();
        let operation_count = meter
            .u64_counter("gen_ai.client.operation.count")
            .with_unit("{operation}")
            .with_description("Completed LLM operations")
            .build();
        let reported_cost = meter
            .f64_counter("kaijutsu.llm.reported_cost")
            .with_unit("{USD}")
            .with_description("Cost of LLM operations as the provider reported it; replies that report none are absent")
            .build();
        Self {
            token_usage,
            cache_hit_ratio,
            operation_count,
            reported_cost,
        }
    }

    /// Record one completed LLM operation and its token usage.
    ///
    /// `tokens.input` is the normalized total prompt size (cache hits and
    /// writes included across providers). Token types are recorded as separate
    /// measurements keyed by `gen_ai.token.type`; zero-valued types are skipped
    /// to avoid empty time series, while `gen_ai.client.prompt_cache.hit_ratio`
    /// records every prompt (`tokens.input > 0`) including `0.0` cold misses.
    pub fn record(&self, provider: &str, model: &str, role: &'static str, tokens: TokenCounts) {
        let op_attrs = llm_attributes(provider, model, role);
        self.operation_count.add(1, &op_attrs);
        if tokens.input > 0 {
            let ratio = (tokens.cache_read as f64 / tokens.input as f64).clamp(0.0, 1.0);
            self.cache_hit_ratio.record(ratio, &op_attrs);
        }

        for (kind, n) in [
            ("input", tokens.input),
            ("output", tokens.output),
            ("cache_read", tokens.cache_read),
            ("cache_creation", tokens.cache_creation),
            ("reasoning", tokens.reasoning),
        ] {
            if n == 0 {
                continue;
            }
            let mut attrs = op_attrs.clone();
            attrs.push(KeyValue::new("gen_ai.token.type", kind));
            self.token_usage.record(n, &attrs);
        }
    }

    /// Record the cost a provider reported for one operation, in dollars.
    pub fn record_reported_cost(&self, provider: &str, model: &str, role: &'static str, usd: f64) {
        self.reported_cost.add(usd, &llm_attributes(provider, model, role));
    }
}

/// Token counts for a single LLM operation.
///
/// Decouples the recorder from any provider's usage struct: callers map their
/// own usage type into this and the kernel's LLM types stay out of telemetry.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    /// Chain-of-thought tokens (DeepSeek reasoner / thinking modes),
    /// billed as output but reported separately so dashboards can split
    /// reasoning spend from answer spend.
    pub reasoning: u64,
}

/// Context-shell instruments, lazily bound to the global meter provider.
pub struct ContextShellMetrics {
    /// `kaijutsu.context_shell.cwd_restore_failed` — a context cwd that no
    /// longer resolves to a directory in the shell's backend: either dropped on
    /// restore (fell back to the default landing dir) or skipped on a
    /// switch-time save (last good value preserved).
    cwd_restore_failed: Counter<u64>,
}

impl ContextShellMetrics {
    /// Build the instruments from a meter. Public so tests can bind a meter
    /// backed by an in-memory reader.
    pub fn new(meter: &Meter) -> Self {
        let cwd_restore_failed = meter
            .u64_counter("kaijutsu.context_shell.cwd_restore_failed")
            .with_unit("{restore}")
            .with_description(
                "Persisted context cwd that no longer resolves in the backend on restore",
            )
            .build();
        Self { cwd_restore_failed }
    }

    /// Record one persisted-cwd restore that failed to resolve.
    pub fn record_cwd_restore_failed(&self) {
        self.cwd_restore_failed.add(1, &[]);
    }
}

static CONTEXT_SHELL_METRICS: LazyLock<ContextShellMetrics> =
    LazyLock::new(|| ContextShellMetrics::new(&global::meter("kaijutsu")));

/// Record one failed context-cwd restore to the global meter provider. Cheap
/// and safe before OTel is initialized (no-op meter), like [`record_llm_usage`].
pub fn record_cwd_restore_failed() {
    CONTEXT_SHELL_METRICS.record_cwd_restore_failed();
}

/// Beat-timing instruments (`docs/time.md`, `docs/audio-io.md`) for tuning
/// the grid/deadband/fold-window knobs (`beat.rs::GRID_RESEED_AFTER_PERIODS`,
/// `timebase.rs::DEFAULT_PHASE_DEADBAND`, `timebase.rs::REF_FOLD_MAX`).
/// Lazily bound to the global meter provider.
pub struct BeatMetrics {
    /// `kaijutsu.beat.fired` — beats fired, by `track` (the server-side
    /// scheduler's `fire_due`/`process_track`).
    beats_fired: Counter<u64>,
    /// `kaijutsu.beat.grid_reseed` — grid re-seeds, by `track`: `fire_due` gave
    /// up on bounded catch-up and re-anchored the grid at the actual wakeup
    /// instead. Sustained nonzero means the beat thread is falling behind.
    grid_reseeds: Counter<u64>,
    /// `kaijutsu.beat.failure_feedback_lost`, by `track`: resolver-failure
    /// feedback that could not reach its producer within the pulse budget and
    /// moved to lost+found.
    failure_feedback_lost: Counter<u64>,
    /// `kaijutsu.beat.sync_published` — `BeatSync` references published
    /// (server-side, low-rate — see `BEAT_SYNC_EVERY`).
    beat_sync_published: Counter<u64>,
    /// `kaijutsu.metronome.click` — metronome clicks scheduled into the ALSA
    /// queue (app-side).
    metronome_clicks: Counter<u64>,
    /// `kaijutsu.phasor.slew_beats` — the phasor's per-observe raw phase
    /// error magnitude, by `consumer` (`metronome` | `time_well`) and
    /// `outcome` (`stepped` | `deadband`).
    phasor_slew: Histogram<f64>,
    /// `kaijutsu.render_cue.stale_dropped` — render cues rejected outright by
    /// `midi.rs::backdate_events` as too stale to salvage.
    stale_cues_dropped: Counter<u64>,
    /// `kaijutsu.dj.clock_transition` — DJ-thread `ClockMode` transitions
    /// (`dj::core::DjCore`), by `to` (`wallclock`|`beat_grid`) and `reason`
    /// (`fold`|`stale`|`flush`|`disconnect`).
    dj_clock_transitions: Counter<u64>,
    /// `kaijutsu.dj.cue_dropped` — beat-grid-buffered `RenderCue`s dropped
    /// when a clock fallback orphaned them before their onset beat arrived, by
    /// `reason` (`stale`|`flush`|`disconnect`|`free_run_cap`). `count` is the
    /// number of cues dropped in that fallback.
    dj_cue_dropped: Counter<u64>,
    /// `kaijutsu.beat.ingress_drops` — `BeatRequest`s shed when the bounded
    /// beat ingress queue was full.
    beat_ingress_drops: Counter<u64>,
    /// `kaijutsu.beat.materializer_drops` — worker jobs shed when the bounded
    /// beat-materializer queue was full, by `track`.
    beat_materializer_drops: Counter<u64>,
    /// `kaijutsu.beat.render_cue_ring_drops` — unsent pre-staged `RenderCue`s
    /// evicted when a track's warm cue ring reached capacity, by `track`.
    render_cue_ring_drops: Counter<u64>,
}

impl BeatMetrics {
    /// Build the instruments from a meter. Public so tests can bind a meter
    /// backed by an in-memory reader.
    pub fn new(meter: &Meter) -> Self {
        let beats_fired = meter
            .u64_counter("kaijutsu.beat.fired")
            .with_unit("{beat}")
            .with_description("Beats fired by the server-side scheduler, by track")
            .build();
        let grid_reseeds = meter
            .u64_counter("kaijutsu.beat.grid_reseed")
            .with_unit("{reseed}")
            .with_description(
                "Grid re-seeds — fire_due gave up on bounded catch-up and re-anchored at the \
                 actual wakeup, by track",
            )
            .build();
        let failure_feedback_lost = meter
            .u64_counter("kaijutsu.beat.failure_feedback_lost")
            .with_unit("{failure}")
            .with_description(
                "Resolver-failure feedback moved to lost+found after its producer could not \
                 be reached within the pulse budget, by track",
            )
            .build();
        let beat_sync_published = meter
            .u64_counter("kaijutsu.beat.sync_published")
            .with_unit("{reference}")
            .with_description("BeatSync references published by the server-side scheduler")
            .build();
        let metronome_clicks = meter
            .u64_counter("kaijutsu.metronome.click")
            .with_unit("{click}")
            .with_description("Metronome clicks scheduled into the ALSA queue")
            .build();
        let phasor_slew = meter
            .f64_histogram("kaijutsu.phasor.slew_beats")
            .with_unit("{beat}")
            .with_description(
                "Phasor per-observe raw phase error magnitude, by consumer and outcome",
            )
            .build();
        let stale_cues_dropped = meter
            .u64_counter("kaijutsu.render_cue.stale_dropped")
            .with_unit("{cue}")
            .with_description("Render cues rejected outright as too stale to back-date")
            .build();
        let dj_clock_transitions = meter
            .u64_counter("kaijutsu.dj.clock_transition")
            .with_unit("{transition}")
            .with_description("DJ-thread clock-mode transitions, by target mode and reason")
            .build();
        let dj_cue_dropped = meter
            .u64_counter("kaijutsu.dj.cue_dropped")
            .with_unit("{cue}")
            .with_description(
                "Beat-grid-buffered render cues dropped by a clock fallback before their onset \
                 beat arrived, by reason",
            )
            .build();
        let beat_ingress_drops = meter
            .u64_counter("kaijutsu.beat.ingress_drops")
            .with_unit("{request}")
            .with_description("BeatRequests shed because the bounded beat ingress queue was full")
            .build();
        let beat_materializer_drops = meter
            .u64_counter("kaijutsu.beat.materializer_drops")
            .with_unit("{job}")
            .with_description(
                "Beat-materializer jobs shed because the bounded worker queue was full, by track",
            )
            .build();
        let render_cue_ring_drops = meter
            .u64_counter("kaijutsu.beat.render_cue_ring_drops")
            .with_unit("{cue}")
            .with_description(
                "Unsent pre-staged render cues evicted when a track's warm cue ring was full, by track",
            )
            .build();
        Self {
            beats_fired,
            grid_reseeds,
            failure_feedback_lost,
            beat_sync_published,
            metronome_clicks,
            phasor_slew,
            stale_cues_dropped,
            dj_clock_transitions,
            dj_cue_dropped,
            beat_ingress_drops,
            beat_materializer_drops,
            render_cue_ring_drops,
        }
    }

    /// Record one beat fired for `track`.
    pub fn record_beat_fired(&self, track: &str) {
        self.beats_fired.add(1, &[KeyValue::new("track", track.to_owned())]);
    }

    /// Record one grid re-seed for `track`.
    pub fn record_grid_reseed(&self, track: &str) {
        self.grid_reseeds.add(1, &[KeyValue::new("track", track.to_owned())]);
    }

    /// Record one failure report moved to lost+found for `track`.
    pub fn record_failure_feedback_lost(&self, track: &str) {
        self.failure_feedback_lost.add(1, &[KeyValue::new("track", track.to_owned())]);
    }

    /// Record one published `BeatSync` reference.
    pub fn record_beat_sync_published(&self) {
        self.beat_sync_published.add(1, &[]);
    }

    /// Record one metronome click scheduled.
    pub fn record_metronome_click(&self) {
        self.metronome_clicks.add(1, &[]);
    }

    /// Record one phasor observation's raw phase-error magnitude. `consumer`
    /// is `"metronome"` or `"time_well"`; `deadbanded` picks the `outcome`
    /// attribute (`"deadband"` when the error was too small to act on,
    /// `"stepped"` otherwise). Callers unpack a [`kaijutsu_audio::timebase::Slew`]-
    /// shaped report into these primitives rather than this crate depending on
    /// `kaijutsu-audio` — the `Slew` return value is the hand-off, not a new
    /// telemetry dependency for the audio crate.
    pub fn record_phasor_slew(&self, consumer: &str, error_beats: f64, deadbanded: bool) {
        let outcome = if deadbanded { "deadband" } else { "stepped" };
        self.phasor_slew.record(
            error_beats.abs(),
            &[
                KeyValue::new("consumer", consumer.to_owned()),
                KeyValue::new("outcome", outcome),
            ],
        );
    }

    /// Record one render cue dropped for being too stale to back-date.
    pub fn record_stale_cue_dropped(&self) {
        self.stale_cues_dropped.add(1, &[]);
    }

    /// Record one DJ-thread `ClockMode` transition. `to` is `"wallclock"` or
    /// `"beat_grid"`; `reason` is `"fold"` | `"stale"` | `"flush"` |
    /// `"disconnect"` — callers pass `ClockTransition::to.as_str()` /
    /// `reason.as_str()` (`dj::core`) rather than this crate depending on
    /// a sink, same hand-off stance as [`Self::record_phasor_slew`].
    pub fn record_dj_clock_transition(&self, to: &str, reason: &str) {
        self.dj_clock_transitions.add(
            1,
            &[KeyValue::new("to", to.to_owned()), KeyValue::new("reason", reason.to_owned())],
        );
    }

    /// Record `count` beat-grid-buffered cues dropped at once by a single
    /// clock fallback. `reason` is `ClockTransition::reason.as_str()`
    /// (`dj::core`) — the same fallback that dropped the cues also reports
    /// this transition, so the two counters share one `reason` vocabulary.
    pub fn record_dj_cue_dropped(&self, reason: &str, count: usize) {
        self.dj_cue_dropped.add(count as u64, &[KeyValue::new("reason", reason.to_owned())]);
    }

    /// Record `count` `BeatRequest`s shed due to a full beat ingress queue.
    pub fn record_beat_ingress_drops(&self, count: u64) {
        if count > 0 {
            self.beat_ingress_drops.add(count, &[]);
        }
    }

    /// Record one beat-materializer job shed due to a full worker queue for `track`.
    pub fn record_beat_materializer_drop(&self, track: &str) {
        self.beat_materializer_drops.add(1, &[KeyValue::new("track", track.to_owned())]);
    }

    /// Record one unsent render cue evicted from a track's warm cue ring.
    pub fn record_render_cue_ring_drop(&self, track: &str) {
        self.render_cue_ring_drops.add(1, &[KeyValue::new("track", track.to_owned())]);
    }
}

static BEAT_METRICS: LazyLock<BeatMetrics> =
    LazyLock::new(|| BeatMetrics::new(&global::meter("kaijutsu")));

/// Record one beat fired for `track` to the global meter provider. Cheap and
/// safe before OTel is initialized (no-op meter).
pub fn record_beat_fired(track: &str) {
    BEAT_METRICS.record_beat_fired(track);
}

/// Record one grid re-seed for `track` to the global meter provider.
pub fn record_grid_reseed(track: &str) {
    BEAT_METRICS.record_grid_reseed(track);
}

/// Record one failure report moved to lost+found for `track` to the global
/// meter provider.
pub fn record_failure_feedback_lost(track: &str) {
    BEAT_METRICS.record_failure_feedback_lost(track);
}

/// Record one published `BeatSync` reference to the global meter provider.
pub fn record_beat_sync_published() {
    BEAT_METRICS.record_beat_sync_published();
}

/// Record one metronome click scheduled to the global meter provider.
pub fn record_metronome_click() {
    BEAT_METRICS.record_metronome_click();
}

/// Record one phasor observation's slew to the global meter provider — see
/// [`BeatMetrics::record_phasor_slew`].
pub fn record_phasor_slew(consumer: &str, error_beats: f64, deadbanded: bool) {
    BEAT_METRICS.record_phasor_slew(consumer, error_beats, deadbanded);
}

/// Record one stale render cue dropped to the global meter provider.
pub fn record_stale_cue_dropped() {
    BEAT_METRICS.record_stale_cue_dropped();
}

/// Record one DJ-thread clock-mode transition to the global meter provider —
/// see [`BeatMetrics::record_dj_clock_transition`].
pub fn record_dj_clock_transition(to: &str, reason: &str) {
    BEAT_METRICS.record_dj_clock_transition(to, reason);
}

/// Record `count` beat-grid-buffered cues dropped by one clock fallback to
/// the global meter provider — see [`BeatMetrics::record_dj_cue_dropped`].
pub fn record_dj_cue_dropped(reason: &str, count: usize) {
    BEAT_METRICS.record_dj_cue_dropped(reason, count);
}

/// Record `count` `BeatRequest`s dropped due to beat ingress backpressure.
pub fn record_beat_ingress_drops(count: u64) {
    BEAT_METRICS.record_beat_ingress_drops(count);
}

/// Record one beat-materializer job dropped due to a full worker queue for `track`.
pub fn record_beat_materializer_drop(track: &str) {
    BEAT_METRICS.record_beat_materializer_drop(track);
}

/// Record one unsent render cue evicted from `track`'s warm cue ring.
pub fn record_render_cue_ring_drop(track: &str) {
    BEAT_METRICS.record_render_cue_ring_drop(track);
}

/// A node's model of the kernel clock and exposed skew (`docs/time.md`).
pub struct ClockMetrics {
    /// `kaijutsu.clock.offset_ms` — the applied kernel−local offset this node
    /// stamps and ages with. Zero on a node whose clock already agrees with
    /// the kernel's; a large steady value is a host without NTP, which is
    /// supported, not a fault.
    offset_ms: Gauge<f64>,
    /// `kaijutsu.clock.uncertainty_ms` — how well the node knows that offset:
    /// half the best round trip plus the drift allowance since that sample.
    /// It grows on its own while pings are not landing.
    uncertainty_ms: Gauge<f64>,
    /// `kaijutsu.clock.future_stamps` — wire timing artifacts whose emission
    /// stamp was ahead of the receiver's clock past the tolerance, by
    /// `consumer`. Nonzero means this node is aging stamps against a clock
    /// that disagrees with the sender's; the artifacts still play.
    future_stamps: Counter<u64>,
}

impl ClockMetrics {
    /// Build the instruments from a meter. Public so tests can bind a meter
    /// backed by an in-memory reader.
    pub fn new(meter: &Meter) -> Self {
        let offset_ms = meter
            .f64_gauge("kaijutsu.clock.offset_ms")
            .with_unit("ms")
            .with_description("Applied kernel-minus-local clock offset, by node")
            .build();
        let uncertainty_ms = meter
            .f64_gauge("kaijutsu.clock.uncertainty_ms")
            .with_unit("ms")
            .with_description("Uncertainty in the applied kernel clock offset, by node")
            .build();
        let future_stamps = meter
            .u64_counter("kaijutsu.clock.future_stamps")
            .with_unit("{artifact}")
            .with_description(
                "Wire timing artifacts stamped ahead of the receiver's clock past the tolerance, \
                 by consumer",
            )
            .build();
        Self { offset_ms, uncertainty_ms, future_stamps }
    }

    /// Record one clock sample's applied offset and uncertainty.
    pub fn record_clock_offset(&self, offset_ms: f64, uncertainty_ms: f64) {
        self.offset_ms.record(offset_ms, &[]);
        self.uncertainty_ms.record(uncertainty_ms, &[]);
    }

    /// Record one future-stamped artifact seen by `consumer` (`"dj"`).
    pub fn record_future_stamp(&self, consumer: &str) {
        self.future_stamps.add(1, &[KeyValue::new("consumer", consumer.to_owned())]);
    }
}

static CLOCK_METRICS: LazyLock<ClockMetrics> =
    LazyLock::new(|| ClockMetrics::new(&global::meter("kaijutsu")));

/// Record one clock sample's applied offset and uncertainty to the global
/// meter provider — see [`ClockMetrics::record_clock_offset`].
pub fn record_clock_offset(offset_ms: f64, uncertainty_ms: f64) {
    CLOCK_METRICS.record_clock_offset(offset_ms, uncertainty_ms);
}

/// Record one future-stamped artifact to the global meter provider — see
/// [`ClockMetrics::record_future_stamp`].
pub fn record_future_stamp(consumer: &str) {
    CLOCK_METRICS.record_future_stamp(consumer);
}

/// Process-confinement cgroup v2 gauges split by `cgroup=service|exec`.
pub struct ConfinementMetrics {
    cpu_usage_usec: Gauge<u64>,
    cpu_throttled_usec: Gauge<u64>,
    cpu_nr_throttled: Gauge<u64>,
    memory_current_bytes: Gauge<u64>,
    memory_peak_bytes: Gauge<u64>,
    memory_oom_kills: Gauge<u64>,
    io_read_bytes: Gauge<u64>,
    io_write_bytes: Gauge<u64>,
    pids_current: Gauge<u64>,
    pids_peak: Gauge<u64>,
    psi_cpu_some_avg10: Gauge<f64>,
    psi_memory_some_avg10: Gauge<f64>,
    psi_io_some_avg10: Gauge<f64>,
}

impl ConfinementMetrics {
    /// Build the instruments from a meter. Public so tests can bind a meter
    /// backed by an in-memory reader.
    pub fn new(meter: &Meter) -> Self {
        Self {
            cpu_usage_usec: meter
                .u64_gauge("kaijutsu.confinement.cpu.usage_usec")
                .with_unit("us")
                .with_description("Total CPU time consumed in the cgroup leaf")
                .build(),
            cpu_throttled_usec: meter
                .u64_gauge("kaijutsu.confinement.cpu.throttled_usec")
                .with_unit("us")
                .with_description("Cumulative CPU throttling time in the cgroup leaf")
                .build(),
            cpu_nr_throttled: meter
                .u64_gauge("kaijutsu.confinement.cpu.nr_throttled")
                .with_unit("{period}")
                .with_description("Number of throttled CPU enforcement periods in the cgroup leaf")
                .build(),
            memory_current_bytes: meter
                .u64_gauge("kaijutsu.confinement.memory.current_bytes")
                .with_unit("By")
                .with_description("Current memory usage of the cgroup leaf")
                .build(),
            memory_peak_bytes: meter
                .u64_gauge("kaijutsu.confinement.memory.peak_bytes")
                .with_unit("By")
                .with_description("Peak memory usage of the cgroup leaf")
                .build(),
            memory_oom_kills: meter
                .u64_gauge("kaijutsu.confinement.memory.oom_kills")
                .with_unit("{kill}")
                .with_description("Cumulative cgroup-scoped OOM kill count (`memory.events:oom_kill`)")
                .build(),
            io_read_bytes: meter
                .u64_gauge("kaijutsu.confinement.io.read_bytes")
                .with_unit("By")
                .with_description("Cumulative bytes read across devices in the cgroup leaf")
                .build(),
            io_write_bytes: meter
                .u64_gauge("kaijutsu.confinement.io.write_bytes")
                .with_unit("By")
                .with_description("Cumulative bytes written across devices in the cgroup leaf")
                .build(),
            pids_current: meter
                .u64_gauge("kaijutsu.confinement.pids.current")
                .with_unit("{process}")
                .with_description("Current process/thread count in the cgroup leaf")
                .build(),
            pids_peak: meter
                .u64_gauge("kaijutsu.confinement.pids.peak")
                .with_unit("{process}")
                .with_description("Peak process/thread count in the cgroup leaf")
                .build(),
            psi_cpu_some_avg10: meter
                .f64_gauge("kaijutsu.confinement.psi.cpu_some_avg10")
                .with_unit("%")
                .with_description("10-second average CPU PSI `some` stall percentage")
                .build(),
            psi_memory_some_avg10: meter
                .f64_gauge("kaijutsu.confinement.psi.memory_some_avg10")
                .with_unit("%")
                .with_description("10-second average memory PSI `some` stall percentage")
                .build(),
            psi_io_some_avg10: meter
                .f64_gauge("kaijutsu.confinement.psi.io_some_avg10")
                .with_unit("%")
                .with_description("10-second average I/O PSI `some` stall percentage")
                .build(),
        }
    }

    /// Record a point-in-time confinement snapshot for `service/` and `exec/`.
    pub fn record_telemetry(&self, telemetry: &kaijutsu_confinement::ConfinementTelemetry) {
        for (cgroup, stats) in [("service", &telemetry.service), ("exec", &telemetry.exec)] {
            let Some(stats) = stats else { continue };
            let attrs = [KeyValue::new("cgroup", cgroup)];
            if let Some(v) = stats.cpu_usage_usec {
                self.cpu_usage_usec.record(v, &attrs);
            }
            if let Some(v) = stats.cpu_throttled_usec {
                self.cpu_throttled_usec.record(v, &attrs);
            }
            if let Some(v) = stats.cpu_nr_throttled {
                self.cpu_nr_throttled.record(v, &attrs);
            }
            if let Some(v) = stats.memory_current {
                self.memory_current_bytes.record(v, &attrs);
            }
            if let Some(v) = stats.memory_peak {
                self.memory_peak_bytes.record(v, &attrs);
            }
            if let Some(v) = stats.memory_oom_kills {
                self.memory_oom_kills.record(v, &attrs);
            }
            if let Some(v) = stats.io_rbytes {
                self.io_read_bytes.record(v, &attrs);
            }
            if let Some(v) = stats.io_wbytes {
                self.io_write_bytes.record(v, &attrs);
            }
            if let Some(v) = stats.pids_current {
                self.pids_current.record(v, &attrs);
            }
            if let Some(v) = stats.pids_peak {
                self.pids_peak.record(v, &attrs);
            }
            if let Some(v) = stats.psi_cpu_some_avg10 {
                self.psi_cpu_some_avg10.record(v, &attrs);
            }
            if let Some(v) = stats.psi_memory_some_avg10 {
                self.psi_memory_some_avg10.record(v, &attrs);
            }
            if let Some(v) = stats.psi_io_some_avg10 {
                self.psi_io_some_avg10.record(v, &attrs);
            }
        }
    }
}

static CONFINEMENT_METRICS: LazyLock<ConfinementMetrics> =
    LazyLock::new(|| ConfinementMetrics::new(&global::meter("kaijutsu")));

/// Record one confinement telemetry snapshot to the global meter provider.
pub fn record_confinement_telemetry(telemetry: &kaijutsu_confinement::ConfinementTelemetry) {
    CONFINEMENT_METRICS.record_telemetry(telemetry);
}

/// Process-wide LLM instruments, lazily bound to the global meter provider.
///
/// Initialized on first use — which in practice is the first LLM call, well
/// after `try_otel_layer` has installed the real provider, so the instruments bind
/// to the exporting meter rather than the startup no-op.
static LLM_METRICS: LazyLock<LlmMetrics> =
    LazyLock::new(|| LlmMetrics::new(&global::meter("kaijutsu")));

/// Record a completed LLM operation's token usage to the global meter provider.
/// `role` is what the call was for.
pub fn record_llm_usage(provider: &str, model: &str, role: &'static str, tokens: TokenCounts) {
    LLM_METRICS.record(provider, model, role, tokens);
}

/// Record a provider-reported cost to the global meter provider — see
/// [`LlmMetrics::record_reported_cost`].
pub fn record_llm_reported_cost(provider: &str, model: &str, role: &'static str, usd: f64) {
    LLM_METRICS.record_reported_cost(provider, model, role, usd);
}

/// The live roster's transition counter (`kaijutsu-kernel/src/roster.rs`).
/// Transitions are recorded in OTel rather than accumulating rows in `kernel.db`.
pub struct RosterMetrics {
    /// `kaijutsu.roster.transition` — one add per observed transition, by
    /// `kind` (`appeared` | `gone` | `status_changed` | `availability_changed`)
    /// and `liveness_kind` (`bound` | `recent` | `attested`; empty string for
    /// the two status-only kinds, which aren't tied to one presence source).
    transitions: Counter<u64>,
}

impl RosterMetrics {
    /// Build the instrument from a meter. Public so tests can bind a meter
    /// backed by an in-memory reader.
    pub fn new(meter: &Meter) -> Self {
        let transitions = meter
            .u64_counter("kaijutsu.roster.transition")
            .with_unit("{transition}")
            .with_description(
                "Roster presence transitions (appeared/gone/status_changed/availability_changed), \
                 by kind and liveness_kind",
            )
            .build();
        Self { transitions }
    }

    /// Record one transition. `liveness_kind` is `""` for `status_changed`/
    /// `availability_changed` (a status write is not tied to one presence
    /// source).
    pub fn record_transition(&self, kind: &str, liveness_kind: &str) {
        self.transitions.add(
            1,
            &[
                KeyValue::new("kind", kind.to_owned()),
                KeyValue::new("liveness_kind", liveness_kind.to_owned()),
            ],
        );
    }
}

static ROSTER_METRICS: LazyLock<RosterMetrics> =
    LazyLock::new(|| RosterMetrics::new(&global::meter("kaijutsu")));

/// Record one roster presence/status transition to the global meter provider
/// — see [`RosterMetrics::record_transition`].
pub fn record_roster_transition(kind: &str, liveness_kind: &str) {
    ROSTER_METRICS.record_transition(kind, liveness_kind);
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

    /// Sum the `gen_ai.token.type` values recorded to the token-usage histogram
    /// for a given token type, across all exported data points.
    fn token_sum(rm: &[opentelemetry_sdk::metrics::data::ResourceMetrics], kind: &str) -> u64 {
        let mut total = 0;
        for r in rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() != "gen_ai.client.token.usage" {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Histogram(h)) = m.data() else {
                        continue;
                    };
                    for dp in h.data_points() {
                        let is_kind = dp
                            .attributes()
                            .any(|kv| kv.key.as_str() == "gen_ai.token.type" && kv.value.as_str() == kind);
                        if is_kind {
                            total += dp.sum();
                        }
                    }
                }
            }
        }
        total
    }

    fn operation_count(rm: &[opentelemetry_sdk::metrics::data::ResourceMetrics]) -> u64 {
        let mut total = 0;
        for r in rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() != "gen_ai.client.operation.count" {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Sum(s)) = m.data() else {
                        continue;
                    };
                    for dp in s.data_points() {
                        total += dp.value();
                    }
                }
            }
        }
        total
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn records_token_usage_and_operation_count() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let metrics = LlmMetrics::new(&provider.meter("test"));

        metrics.record(
            "anthropic",
            "claude-opus-4-8",
            "turn",
            TokenCounts { input: 100, output: 50, cache_read: 20, cache_creation: 10, reasoning: 0 },
        );
        metrics.record(
            "deepseek",
            "deepseek-v4-pro",
            "guardian",
            TokenCounts { input: 200, output: 60, cache_read: 0, cache_creation: 0, reasoning: 40 },
        );

        provider.force_flush().expect("flush");
        let rm = exporter.get_finished_metrics().expect("metrics exported");

        // Two operations recorded.
        assert_eq!(operation_count(&rm), 2, "operation count");
        // Token sums per type — distinct totals catch input/output swaps.
        assert_eq!(token_sum(&rm, "input"), 300, "input tokens");
        assert_eq!(token_sum(&rm, "output"), 110, "output tokens");
        assert_eq!(token_sum(&rm, "cache_read"), 20, "cache_read tokens");
        assert_eq!(token_sum(&rm, "cache_creation"), 10, "cache_creation tokens");
        assert_eq!(token_sum(&rm, "reasoning"), 40, "reasoning tokens");

        // Cache hit ratio records both the 20/100 hit (0.2) and the 0/200 cold miss (0.0).
        let mut ratio_count = 0u64;
        let mut ratio_sum = 0.0f64;
        for r in &rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() == "gen_ai.client.prompt_cache.hit_ratio"
                        && let AggregatedMetrics::F64(MetricData::Histogram(h)) = m.data()
                    {
                        for dp in h.data_points() {
                            ratio_count += dp.count();
                            ratio_sum += dp.sum();
                        }
                    }
                }
            }
        }
        assert_eq!(ratio_count, 2, "cold misses with input > 0 still record a 0.0 ratio");
        assert!((ratio_sum - 0.2).abs() < 1e-9, "got ratio_sum={ratio_sum}");
    }

    /// A guardian's calls can be told from the turns they judged, by either
    /// provider attribute, and a reported cost carries the same attributes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn llm_metrics_say_what_a_call_was_for() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder().with_periodic_exporter(exporter.clone()).build();
        let metrics = LlmMetrics::new(&provider.meter("test"));
        let tokens = TokenCounts { input: 10, output: 1, ..Default::default() };
        metrics.record("jev", "m", "turn", tokens);
        metrics.record("jev", "m", "judge", tokens);
        metrics.record("jev", "m", "judge", tokens);
        metrics.record_reported_cost("jev", "m", "judge", 0.25);
        metrics.record_reported_cost("jev", "m", "judge", 0.5);
        provider.force_flush().expect("flush");
        let rm = exporter.get_finished_metrics().expect("metrics exported");
        let count = "gen_ai.client.operation.count";
        assert_eq!(counter_sum(&rm, count, "kaijutsu.role", "turn"), 1);
        assert_eq!(counter_sum(&rm, count, "kaijutsu.role", "judge"), 2);
        for name in ["gen_ai.system", "gen_ai.provider.name"] {
            assert_eq!(counter_sum(&rm, count, name, "jev"), 3, "{name}");
        }
        let costs: Vec<(f64, bool)> = rm
            .iter()
            .flat_map(|r| r.scope_metrics())
            .flat_map(|sm| sm.metrics())
            .filter(|m| m.name() == "kaijutsu.llm.reported_cost")
            .filter_map(|m| match m.data() {
                AggregatedMetrics::F64(MetricData::Sum(s)) => Some(s.data_points().map(|dp| {
                    (dp.value(), dp.attributes().any(|kv| kv.key.as_str() == "kaijutsu.role" && kv.value.as_str() == "judge"))
                }).collect::<Vec<_>>()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(costs, vec![(0.75, true)]);
    }

    // BeatMetrics tests

    /// Sum of a `u64` counter's data points whose `attr_key` attribute equals
    /// `attr_val`, across all exported metrics named `metric`.
    fn counter_sum(
        rm: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        metric: &str,
        attr_key: &str,
        attr_val: &str,
    ) -> u64 {
        let mut total = 0;
        for r in rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() != metric {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Sum(s)) = m.data() else {
                        continue;
                    };
                    for dp in s.data_points() {
                        let matches = dp
                            .attributes()
                            .any(|kv| kv.key.as_str() == attr_key && kv.value.as_str() == attr_val);
                        if matches {
                            total += dp.value();
                        }
                    }
                }
            }
        }
        total
    }

    /// Total count of a `u64` counter's data points (no attribute filter) —
    /// for the attribute-free instruments (`beat_sync_published`,
    /// `metronome_clicks`, `stale_cues_dropped`).
    fn counter_total(rm: &[opentelemetry_sdk::metrics::data::ResourceMetrics], metric: &str) -> u64 {
        let mut total = 0;
        for r in rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() != metric {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Sum(s)) = m.data() else {
                        continue;
                    };
                    for dp in s.data_points() {
                        total += dp.value();
                    }
                }
            }
        }
        total
    }

    /// Number of `f64` histogram data points recorded under `metric` whose
    /// `attr_key` attribute equals `attr_val` — one row per distinct
    /// `(consumer, outcome)` attribute set, so this is "did the right bucket
    /// get a row" rather than a sum (a sum of phase errors isn't meaningful).
    fn histogram_row_count(
        rm: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        metric: &str,
        attr_key: &str,
        attr_val: &str,
    ) -> u64 {
        let mut count = 0;
        for r in rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() != metric {
                        continue;
                    }
                    let AggregatedMetrics::F64(MetricData::Histogram(h)) = m.data() else {
                        continue;
                    };
                    for dp in h.data_points() {
                        let matches = dp
                            .attributes()
                            .any(|kv| kv.key.as_str() == attr_key && kv.value.as_str() == attr_val);
                        if matches {
                            count += dp.count();
                        }
                    }
                }
            }
        }
        count
    }

    /// Every `BeatMetrics` instrument produces the expected exported row(s):
    /// counters attributed by `track`, the attribute-free counters, and the
    /// phasor-slew histogram split by `consumer`/`outcome`. One test per
    /// instrument would be a lot of near-identical ceremony for a set of
    /// thin record_* wrappers over the same `Counter`/`Histogram` shape
    /// already exercised above (`records_token_usage_and_operation_count`);
    /// this pins them all in one pass instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn records_beat_metrics_rows_per_instrument() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let metrics = BeatMetrics::new(&provider.meter("test"));

        metrics.record_beat_fired("groove");
        metrics.record_beat_fired("groove");
        metrics.record_beat_fired("bassline-b");
        metrics.record_grid_reseed("groove");
        metrics.record_beat_sync_published();
        metrics.record_beat_sync_published();
        metrics.record_metronome_click();
        metrics.record_phasor_slew("metronome", 0.01, true); // deadband
        metrics.record_phasor_slew("metronome", 0.05, false); // stepped
        metrics.record_phasor_slew("time_well", -0.5, false); // stepped, negative error
        metrics.record_stale_cue_dropped();
        metrics.record_dj_clock_transition("beat_grid", "fold");
        metrics.record_dj_clock_transition("wallclock", "stale");
        metrics.record_dj_clock_transition("wallclock", "stale");
        metrics.record_dj_cue_dropped("stale", 3);
        metrics.record_dj_cue_dropped("flush", 1);

        provider.force_flush().expect("flush");
        let rm = exporter.get_finished_metrics().expect("metrics exported");

        assert_eq!(counter_sum(&rm, "kaijutsu.beat.fired", "track", "groove"), 2);
        assert_eq!(counter_sum(&rm, "kaijutsu.beat.fired", "track", "bassline-b"), 1);
        assert_eq!(counter_sum(&rm, "kaijutsu.beat.grid_reseed", "track", "groove"), 1);
        assert_eq!(counter_total(&rm, "kaijutsu.beat.sync_published"), 2);
        assert_eq!(counter_total(&rm, "kaijutsu.metronome.click"), 1);
        assert_eq!(counter_total(&rm, "kaijutsu.render_cue.stale_dropped"), 1);
        assert_eq!(
            histogram_row_count(&rm, "kaijutsu.phasor.slew_beats", "outcome", "deadband"),
            1,
            "one deadbanded observation recorded"
        );
        assert_eq!(
            histogram_row_count(&rm, "kaijutsu.phasor.slew_beats", "outcome", "stepped"),
            2,
            "two stepped observations recorded"
        );
        assert_eq!(
            histogram_row_count(&rm, "kaijutsu.phasor.slew_beats", "consumer", "time_well"),
            1,
            "the time_well-attributed observation is discoverable by consumer too"
        );
        assert_eq!(
            counter_sum(&rm, "kaijutsu.dj.clock_transition", "to", "beat_grid"),
            1,
            "one beat_grid transition"
        );
        assert_eq!(
            counter_sum(&rm, "kaijutsu.dj.clock_transition", "reason", "stale"),
            2,
            "two stale-reason transitions, discoverable by reason too"
        );
        assert_eq!(
            counter_sum(&rm, "kaijutsu.dj.cue_dropped", "reason", "stale"),
            3,
            "one fallback dropping 3 cues at once sums to 3, not 1"
        );
        assert_eq!(
            counter_sum(&rm, "kaijutsu.dj.cue_dropped", "reason", "flush"),
            1,
            "the flush-reason drop is discoverable separately from the stale one"
        );
    }

    fn u64_gauge_value(
        rm: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        metric: &str,
        cgroup: &str,
    ) -> Option<u64> {
        for r in rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() != metric {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Gauge(g)) = m.data() else {
                        continue;
                    };
                    for dp in g.data_points() {
                        if dp.attributes().any(|kv| kv.key.as_str() == "cgroup" && kv.value.as_str() == cgroup) {
                            return Some(dp.value());
                        }
                    }
                }
            }
        }
        None
    }

    fn f64_gauge_value(
        rm: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        metric: &str,
        cgroup: &str,
    ) -> Option<f64> {
        for r in rm {
            for sm in r.scope_metrics() {
                for m in sm.metrics() {
                    if m.name() != metric {
                        continue;
                    }
                    let AggregatedMetrics::F64(MetricData::Gauge(g)) = m.data() else {
                        continue;
                    };
                    for dp in g.data_points() {
                        if dp.attributes().any(|kv| kv.key.as_str() == "cgroup" && kv.value.as_str() == cgroup) {
                            return Some(dp.value());
                        }
                    }
                }
            }
        }
        None
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn records_confinement_gauges_by_cgroup() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let metrics = ConfinementMetrics::new(&provider.meter("test"));

        let snapshot = kaijutsu_confinement::ConfinementTelemetry {
            status: kaijutsu_confinement::BackendStatus {
                kind: kaijutsu_confinement::BackendKind::CgroupV2,
                degraded_reason: None,
                anchor_path: Some("/sys/fs/cgroup/example.scope".to_string()),
                controllers: vec!["cpu".into(), "memory".into(), "io".into(), "pids".into()],
            },
            service: Some(kaijutsu_confinement::CgroupStats {
                cpu_usage_usec: Some(12_345),
                memory_current: Some(4 * 1024 * 1024),
                memory_peak: Some(8 * 1024 * 1024),
                memory_oom_kills: Some(0),
                pids_current: Some(12),
                pids_peak: Some(16),
                psi_cpu_some_avg10: Some(0.25),
                ..Default::default()
            }),
            exec: Some(kaijutsu_confinement::CgroupStats {
                cpu_usage_usec: Some(98_765),
                cpu_throttled_usec: Some(500),
                cpu_nr_throttled: Some(3),
                memory_current: Some(16 * 1024 * 1024),
                memory_peak: Some(32 * 1024 * 1024),
                memory_oom_kills: Some(1),
                io_rbytes: Some(1024),
                io_wbytes: Some(2048),
                pids_current: Some(4),
                pids_peak: Some(10),
                psi_cpu_some_avg10: Some(1.5),
                psi_memory_some_avg10: Some(0.75),
                psi_io_some_avg10: Some(0.1),
            }),
        };

        metrics.record_telemetry(&snapshot);
        provider.force_flush().expect("flush");
        let rm = exporter.get_finished_metrics().expect("metrics exported");

        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.cpu.usage_usec", "service"), Some(12_345));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.cpu.usage_usec", "exec"), Some(98_765));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.cpu.throttled_usec", "exec"), Some(500));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.cpu.nr_throttled", "exec"), Some(3));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.memory.current_bytes", "service"), Some(4 * 1024 * 1024));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.memory.peak_bytes", "exec"), Some(32 * 1024 * 1024));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.memory.oom_kills", "exec"), Some(1));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.io.read_bytes", "exec"), Some(1024));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.io.write_bytes", "exec"), Some(2048));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.pids.current", "service"), Some(12));
        assert_eq!(u64_gauge_value(&rm, "kaijutsu.confinement.pids.peak", "exec"), Some(10));
        assert_eq!(f64_gauge_value(&rm, "kaijutsu.confinement.psi.cpu_some_avg10", "service"), Some(0.25));
        assert_eq!(f64_gauge_value(&rm, "kaijutsu.confinement.psi.memory_some_avg10", "exec"), Some(0.75));
        assert_eq!(f64_gauge_value(&rm, "kaijutsu.confinement.psi.io_some_avg10", "exec"), Some(0.1));
    }

}
