# Systemic Architecture Plan

Ephemeral hub coordinating the next systemic architectural swing in Kaijutsu.
Delete each wave as it ships. When every wave is complete, fold any enduring
rules into their owning documents (`AGENTS.md`, [`rings.md`](rings.md),
[`verb-matrix.md`](verb-matrix.md), [`runtime-and-metabolism.md`](runtime-and-metabolism.md),
[`opposed-mirrors.md`](opposed-mirrors.md), [`storage.md`](storage.md),
[`artifacts.md`](artifacts.md), and [`time.md`](time.md)) and delete this file.

This plan sequences the remaining architecture waves after Wave 1 (admission
fixes, staged `RpcGate`, universal `authority.toml`, out-of-kernel
`kaijutsu-kaishd`, and [`storage.md`](storage.md) Steps 5–10) shipped to
`main`.

## Architectural thesis: conservation laws plus a composable interior

Kaijutsu avoids hardcoded agent classes (`CoderAgent`, `ReviewerAgent`). An
agent is assembled out of six orthogonal parts:

1. **Identity and model slots:** a persistent `Character` sheet and SSH key
   roles/enrollments ([`character.md`](character.md)).
2. **History versus model input:** a durable, multi-writer `Context` block log
   versus an append-only `Conversation` hydrated at boundary events and kept
   current by a mailbox cursor ([`contexts.md`](contexts.md)).
3. **Lifecycle scripts and declarations:** `/config/rc/<rc_dir>/<verb>/[S]XX-*.kai`,
   Markdown companions, and `rc.toml` declarations ([`rc.md`](rc.md)).
4. **Permission versus attention:** a deny-by-default `ContextToolBinding`
   ceilinged by host-only `authority.toml` versus `ToolLoaded` log blocks
   controlling which tool definitions the provider receives
   ([`character-authority.md`](character-authority.md), [`tools.md`](tools.md)).
5. **Placement:** inference placement (`kernel` versus `client` sidecars,
   [`acp-sidecar.md`](acp-sidecar.md)) and execution placement (in-kernel
   builtins versus confined `kaijutsu-kaishd`, [`kaishd.md`](kaishd.md)).
6. **Time and accountability:** optional attachment to a `hyoushigi` track clock
   and a mandatory `contexts.senpai_ctx` supervisor edge climbing to a guardian,
   decisions judge, or person ([`time.md`](time.md),
   [`approval-identity.md`](approval-identity.md)).

As models run longer recursive loops and specialized characters multiply
(`steward`, `coder`, `reviewer`, `musician` variants, and `scout`), the kernel's
role sharpens: enforce hard, uniform conservation laws at the outer rings
(Rings 0–2) with explicit, auditable crossings, so the cooperative interior
(Ring 3) stays light, scriptable, and cache-warm.

## Document map

| Document | Scope | Lifecycle |
|---|---|---|
| [`rings.md`](rings.md) | 4-Ring target model (0–3), sanctioned crossings, supervisor subtree compartmentalization (`mcp-<owner>`, `isolated-*`), full 73-method RPC (`2 World + 66 Kernel + 5 Vfs`) audit, staged `RpcGate`, and pre-dispatch typed tool-call guardians | Enduring |
| [`verb-matrix.md`](verb-matrix.md) | Unified declarative `kj` verb-and-flag authorization matrix (`kj/matrix.rs`), 5 reflection and behavioral invariants, and zero-Rust-edit character specialization including `scout` and audited `steward` | Enduring |
| [`runtime-and-metabolism.md`](runtime-and-metabolism.md) | Re-entrant `RuntimePool` split, caller-preserving RC trampoline, beat and admission offload, ordered-ack `hyoushigi::Timeline` bounds, revision-scoped CAS retention/GC, and off-clock `SystemWeather` | Enduring |
| [`opposed-mirrors.md`](opposed-mirrors.md) | Cross-linked containerized kernels (`kaijutsu-mcp` + `kaijutsu-acp sidecar`), code-traced hypotheses under symmetric wiring, 5 peering fixes, 6 architectural design opportunities, and 3 container lab experiments | Enduring |
| [`storage.md`](storage.md) | No clean-read file documents, `buffers.db`, blocks as SQL rows, pull-based `readText`, failed-commit rollback, and retiring `oplog` / `doc_snapshots` | Sibling |
| [`artifacts.md`](artifacts.md) | Immutable revisions, private defaults, explicit this-revision/forward shares, independent ask/`Keep` pins, and review workflows | Sibling |
| [`kaishd.md`](kaishd.md) | Out-of-process execution daemon, `kaishd.capnp`, cgroup v2 confinement, and local parity | Sibling |
| [`musician.md`](musician.md) | Musician chairs, listening habits, skills, and shared-clock rehearsal workflows | Sibling |

## Ordered execution waves

Wave 1 has shipped to `main`. Waves 2–6 unlock the protocol v2 subsystem split,
unified `kj` matrix, runtime/artifact hardening, and cross-kernel labs.

### Wave 2 — Protocol v2 reset and SSH subsystem split

Drop historical `kaijutsu.capnp` baggage and split privilege domains onto
dedicated SSH subsystems ([`ssh-subsystems.md`](ssh-subsystems.md)).

- Extract `kaijutsu-console` (`console.capnp`, handshake-gated strictly to
  `KeyRole::User` root keys so agent keys cannot even open the channel) and
  `kaijutsu-control` (`control.capnp`, carrying `T4` ledger queue/`decideAsk`,
  automatic `mcp-<owner>` session binding, and control-surface devices such as
  a Stream Deck).
- Keep media and spatial namespaces separate: `kaijutsu-audio` (`audio.capnp`,
  verified live `audio/<host>` identity), reserved `kaijutsu-video`
  (`video.capnp`), and `kaijutsu-xr` (`xr.capnp`, enrolled headset
  `KeyRole::Device` keys once live headset consumption replaces
  durable-block-only `kj xr`).
- Rename the lean interactive surface to `kaijutsu-ui` (`ui.capnp`); ensure
  mismatched `WIRE_VERSION` refuses explicitly and transition aliases never
  restore removed privileges.

**Done when:** `kaijutsu-console` rejects non-`user` keys at SSH handshake;
`kaijutsu-control` handles ledger review and `mcp-<owner>` binding cleanly;
`audio`, `video`, and `xr` live in separate namespaces; `kaijutsu-ui` carries
interactive UI views only.

### Wave 3 — Unified declarative `kj` matrix, pre-dispatch tool-call guardians, `scout`, and audited `steward`

Consolidate `kj` dispatch authorization into one table, classify every broker
and sidecar tool call once before dispatch (focused on accidental leakage and
composable Markdown policy without auto-releasing held content), ship the
defensive `scout` archetype, and enable guarded human-only `steward` tuning.
Details live in [`verb-matrix.md`](verb-matrix.md) and
[`rings.md`](rings.md#universal-tool-call-guardians-accidental-leakage-and-flexible-policy).

- Replace `kj/house.rs`, `kj/person.rs` (`refusal_before_the_ask`),
  `kj/effect.rs` (`QUIET_READS`), and `kj/mod.rs` (`destroy_refusal`) with
  `crates/kaijutsu-kernel/src/kj/matrix.rs` (`VERB_MATRIX`) and the 5-step
  dispatch pipeline, keeping `House` entry-only and retaining typed `Classify`
  and resolved-object checks.
- Enforce the 5 verification invariants (4 `clap` reflection checks plus
  `behavioral_outcome_equivalence` across callers, flags, aliases, and
  denials).
- Fix `kj transport list` reachability, `claude` subagent
  `kj session attach --subagent`, and uniform `CallerScope` enforcement on
  worker verbs.
- Classify every broker (`builtin.*`, `external.*`, `context.<hex>.*`) and ACP
  sidecar (`kj session gate-tool`) call once before dispatch, keeping hard
  denials and person holds (`Origin::Drift`, `Origin::Board`, durable
  console-assist dismissals) final. Bind CAS `council_evidence` to the actual
  destination and canonical arguments.
- Ship the defensive read-only `scout` character archetype (reporting findings
  via `done` rather than `kj drift push`, inspecting untrusted repos ahead of
  `coder` under `kaishd` `Profile::ReadOnly` with outbound `leaks` and inbound
  `hijacked` guardian rules), enable human-only `steward` inert config tuning
  paired with periodic `reviewer`/`scout` portal audits, and ship reusable
  `musician` chair/skill templates as pure data files.

**Done when:** Adding a `kj` verb or flag without classifying it fails
`cargo test`; behavioral equivalence holds across representative callers;
unhooked broker and sidecar tool calls pass the shared pre-dispatch policy
without auto-releasing held content; `scout` runs read-only forward
reconnaissance with zero Rust changes; `steward` tunes inert non-guardian model
defaults under human-only input and portal audits.

### Wave 4 — Re-entrant runtime split, caller-preserving RC trampoline, beat offload, and revision-scoped CAS

Keep long recursive loops from starving short coordination bursts, real-time
clocks, or storage. Details live in
[`runtime-and-metabolism.md`](runtime-and-metabolism.md).

- Move `approval_resume::run_delivery` out of pool admission while preserving
  bounded fair delivery and `worker.rs:335-374` re-entry, and split
  `RuntimePool` into `Turn`, `Burst`, and `Background` classes.
- Trampoline nested RC lifecycles (`rotate` invoking `fork` and `attach`)
  through `rc_lifecycle::submit` and `rc_runs` settlement, preserving the
  invoking `KjCaller`, cancellation token, and `Invocation.rc_depth`.
- Move `materialize_committed`, CAS I/O, `AbcToMidiDeriver`, `$HEARD`
  snapshots, and `beat.rs` → `admission.rs` `KernelDb` locks off
  `beat-scheduler`'s `current_thread` loop; keep a bounded 8-phrase `$HEARD`
  ring and cached performer id per track.
- Add `committed_base` and `failure_base` offsets to `hyoushigi::Timeline`,
  pinning RAM-only `Timeline.cas` bytes until ordered materialization
  acknowledgments (including partial siblings) confirm.
- Implement [`artifacts.md`](artifacts.md) revision-scoped access (`revision ×
  reader × operation`, private by default, explicit this-revision and forward
  shares, scopes as grant presets, independent ask/`Keep` pins) uniformly across
  `kj`, `/v/cas`, SFTP, RPC `Vfs`, caches, and exports, plus pin-safe
  `kj cas gc --dry-run` and `cas_reads` compaction.

**Done when:** Saturating all `Turn` slots never drops a `tick` or `done`
lifecycle and parents awaiting children never deadlock; nested RC verbs execute
flat with preserved caller/cancellation; a slow disk write or SQLite checkpoint
never stalls `beat-scheduler`; private artifact revisions cannot be read by raw
hash across scopes; CAS GC respects all aliases, pins, and concurrent writes.

### Wave 5 — Opposed-mirrors cross-linked kernels

Turn cross-linked containerized kernels driving each other into a repeatable
compatibility, quarantine, and red-team lab. Details live in
[`opposed-mirrors.md`](opposed-mirrors.md).

- Separate passive W3C `TraceContext` propagation from locally enforced durable
  hop/token budgets and active-wait dependency sets (`visited_waiting_turns` /
  `pending_ask_chain`); refuse 0-hop self-peering while allowing intentional
  bounded `A` → `B` → `A` round trips.
- Expose `--pin-host-key` and `--known-hosts` on `kaijutsu-mcp` and
  `kaijutsu-acp`, add `--peer` session defaults on `kaijutsu-mcp`, and stamp
  `_meta.server` and `kernel_id` on `kaijutsu-acp` `ToolCall` notifications.
- Run deterministic scripted bounded tests and expected `WIRE_VERSION` refusals
  first, then adversarial DeepSeek Ring red-team and damped critique/musical or
  quarantine-kernel container labs.

**Done when:** Two containers with pinned keys pass scripted `N` vs `N-1`
compatibility and `WIRE_VERSION` refusal gates, then run bounded `A` → `B` →
`A` DeepSeek exchanges with unified traces and loud cycle/budget stops.

### Wave 6 — Operational weather and ambient presence

Make emergent fleet rhythm audible without forcing coding workers onto an
artificial metronome. Details live in
[`runtime-and-metabolism.md`](runtime-and-metabolism.md#operational-weather-and-ambient-presence).

- Add the lock-free, off-clock `SystemWeather` aggregator projecting
  stale-aware, privacy-filtered `[0.0, 1.0]` channels at
  `/run/pulse/weather.json` (plus optional `FlowBus` `Timing` topic) for
  zero-LLM synth MIDI CCs and XR presence, distinguishing local cgroup reads
  from remote `kaishd` heartbeats.
- Add opt-in `KJ_LISTEN_SYSTEM=1` to
  `assets/defaults/rc/musician/tick/S10-drive.kai` for ambient chairs.

**Done when:** Fleet CPU/PSI, lock contention, TTFT, and pending asks drive
ambient MIDI/XR presence and optional `musician` cues without exposing private
context metadata or adding load to the beat thread.

## Current status

Wave 1 (tracks 1A–1E) is merged to `main`; Waves 2–6 are next. Historical note:
`docs/instrument-design.md` was retired into `AGENTS.md` and
[`rings.md`](rings.md); confirmed decisions include automatic `mcp-<owner>`
session binding with `private-*` / `isolated-*` filtering, `kaijutsu-control`
alongside separate `audio`/`video`/`xr` namespaces, pre-dispatch tool-call
guardians aimed at accidental leakage and composable policy, defensive `scout`,
human-only tuned `steward` with periodic portal audits, and splitting Wave 5
(opposed mirrors) from Wave 6 (operational weather).
