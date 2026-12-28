# Systemic Architecture Plan

Ephemeral hub coordinating the next systemic architectural swing in Kaijutsu.
Delete each wave as it ships. When every wave is complete, fold any enduring
rules into their owning documents (`AGENTS.md`, [`rings.md`](rings.md),
[`verb-matrix.md`](verb-matrix.md), [`runtime-and-metabolism.md`](runtime-and-metabolism.md),
[`opposed-mirrors.md`](opposed-mirrors.md), [`storage.md`](storage.md),
[`artifacts.md`](artifacts.md), and [`time.md`](time.md)) and delete this file.

This plan sequences **immediate admission and replay fixes** alongside
independent migration tracks for universal `authority.toml`, separate-UID
`kaijutsu-kaishd`, and [`storage.md`](storage.md) so a swarm can advance
parallel worktrees without blocking Ring 1 fixes behind full-stack cutovers.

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

Wave 1 runs **five parallel swarm-ready tracks** (immediate admission fixes,
staged `RpcGate`, and the three independent sunset migrations), unlocking the
protocol v2 subsystem split, unified `kj` matrix, runtime/artifact hardening,
and cross-kernel labs.

### Wave 1 — Admission fixes, staged `RpcGate`, and independent sunsets

Tracks 1A–1E can run in parallel worktrees with clean boundaries. Details live
in [`rings.md`](rings.md) and [`storage.md`](storage.md).

- **1A. Immediate Ring 0/1 admission, replay, `mcp-<owner>`, and `isolated-*`.**
  - Replace cached `ConfigWrites` on `VfsImpl` and `SftpSession` with live
    `ConfigReach` closures backed by `auth.db` role re-reads; distinguish
    read-only reverse `/r` shares from forward SFTP/VFS writes.
  - Restrict raw `Vfs.{write, create}` and mutating forward SFTP ops to
    verified `OwnerUserKey` (or explicit grant).
  - Reuse editor `ConfigReach` (`rpc.rs:2080-2096`) and check
    `Capability::Editor` plus the current writer *before* `editorKeys` or
    `editorInsert` mutates shared `FileDocumentCache` buffers.
  - Use `openat` + `O_NOFOLLOW` on `/config` writes, pass `config.auth_db_path`
    into `AuthorityGuard::with_kernel_state`, and run `refuse_host_read` on
    `kj backend set --api-key-file`.
  - Fix `approval_resume.rs` by recording the **exact original admission**
    atomically with each executable ask (approval is never delegated identity;
    re-verify path, key fingerprint, target, grants, and pinned action/provider
    at redemption — never run as reviewer).
  - Enrolled console callers now get ownership checks on live and archived
    `session attach` bindings. Own-context visibility and failed enrollment
    reads remain open ([issues.md](issues.md)). Move automatic external MCP
    binding under `mcp-<owner>` (both `forked_from` and
    `supervisor_ctx`) using `(host_id, ppid, proc_start)` fallback and a
    bounded LRU-pruned `agent_sessions` table.
  - Add configurable `^private-` (`--all` for `OwnerUserKey` only) list
    filters and bidirectional `isolated-*` Ring 1 context isolation.
- **1B. Incremental tier-by-tier `RpcGate` (no wire break).**
  - Inventory every active ordinal (`2 World + 66 Kernel + 5 Vfs = 73`),
    returned capability, and callback.
  - Seal `KernelImpl` in `crates/kaijutsu-server/src/rpc_admission.rs` stage by
    stage (`T0`/`T1` with per-event stream checks, then `T2` action-specific
    guards forbidding caller-selected `FacadeReq::None` on mutating effects,
    then `T3` verified input distinct from session mirror and bootstrap, then
    `T4` ledger actor, then `T5` verified `audio/<host>` rig identity).
  - Fix all 21 audited deviations with failing-then-passing regression tests,
    including per-target authorization on `driftQueue`/`driftCancel` while
    preserving `kaijutsu-mcp` recipient consumption.
- **1C. Universal `authority.toml` (independent track).**
  - Ship embedded default templates in `assets/defaults/authority/<name>.toml`
    (outside `assets/defaults/rc/`, preserving `seed_scripts.rs`'s rule that
    `kaijutsu-server rc reseed` never embeds or overwrites host-only
    `rc/<character>/authority.toml`) for every entry in
    `shipped_characters()`, `person` (copied to `rc/<root_name>/authority.toml`
    on `init` and `kj character create --root`), `collaborator`, and `mcp`.
  - Add offline `kaijutsu-server authority check` (read-only effective
    placement deltas; never auto-copying runtime grants) and
    `kaijutsu-server authority seed` (**never** seeding over a missing
    already-latched file). Preserve revocations and
    `context_binding_activations`. Update deploy preflight checks to refuse
    starting without a valid file for every non-internal character.
  - Shrink `assets/defaults/rc/*/create/S10-binding.kai` down to `kj tool load`
    lines (keeping narrowing scripts such as `companion/fork/S25-binding.kai`).
  - Delete `authority_latched == false` unconverted fallback branches in
    `crates/kaijutsu-kernel/src/authority.rs`, `kernel_db/context_bindings.rs`,
    and `mcp/broker.rs` (`resource_standing`), and fix the open authority gaps
    listed in [`rings.md`](rings.md#1a-universal-authoritytoml).
- **1D. Out-of-kernel host `exec` (independent track).**
  - Ship `contrib/kaijutsu-kaishd@.service` with `Delegate=cpu io memory pids`
    and `ConfinementMode::Required` for `Profile::Exec`. Running under a
    separate `kaijutsu-work` Unix account is **required** for hard OS-level
    Ring 0 isolation from `kernel.db`, `auth.db`, `host_key`, and
    `rc/*/authority.toml`.
  - Finish `context_execution` inheritance on `kj fork` and `kj context rotate`,
    context-scoped MCP stdio launch delegation, and CAS artifact staging
    (using shareable fixtures until [`artifacts.md`](artifacts.md) private
    revision shares land) *before* disabling local `exec`.
  - Change `ContextShellInputs::load`
    (`crates/kaijutsu-kernel/src/runtime/context_shell.rs`) from
    `ExternalExec::Allow` to `ExternalExec::Deny`. Replace
    `SshServerConfig::with_host_exec()` in tests with a loopback
    `kaijutsu-kaishd` harness.
- **1E. Storage dual-write sunset and rollback ([`storage.md`](storage.md), independent track).**
  - Steps 1–4 are already on `main`. Finish steps 5–10: load from `blocks`,
    `block_chunks`, and `block_payloads`; switch streaming text to pull-based
    `readText`; fold single-context failed-commit rollback and companion-row
    atomicity into the SQL-row cutover; delete `oplog` and `doc_snapshots`
    compaction; delete unreferenced file documents and vacuum.

**Done when:** Every active RPC method compiles through `RpcGate` with
regression tests; approval replay revalidates exact original admission; MCP
sessions auto-bind under `mcp-<owner>` with `isolated-*` isolation; no
unconverted character mode exists; `kaijutsu-server` never spawns arbitrary
host commands under `ExternalExec::Allow`; `kernel.db` loads directly from
normalized block rows with no `oplog` dual-write.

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

Ready to merge to `main` ahead of parallel Wave 1 swarming (no runtime
prototyping started). Historical note: `docs/instrument-design.md` was retired
into `AGENTS.md` and [`rings.md`](rings.md); confirmed decisions include
automatic `mcp-<owner>` session binding with `private-*` / `isolated-*`
filtering, `kaijutsu-control` alongside separate `audio`/`video`/`xr`
namespaces, pre-dispatch tool-call guardians aimed at accidental leakage and
composable policy, defensive `scout`, human-only tuned `steward` with periodic
portal audits, and splitting Wave 5 (opposed mirrors) from Wave 6 (operational
weather).
