# Systemic Architecture Plan

Ephemeral hub coordinating the next systemic architectural swing in Kaijutsu.
Delete each wave as it ships. When every wave is complete, fold any enduring
rules into their owning documents (`AGENTS.md`, [`rings.md`](rings.md),
[`verb-matrix.md`](verb-matrix.md), [`runtime-and-metabolism.md`](runtime-and-metabolism.md),
[`opposed-mirrors.md`](opposed-mirrors.md), [`storage.md`](storage.md),
[`artifacts.md`](artifacts.md), and [`time.md`](time.md)) and delete this file.

This plan sequences the remaining architecture waves after Wave 1 (admission
fixes, staged `RpcGate`, universal `authority.toml`, out-of-kernel
`kaijutsu-kaishd`, and [`storage.md`](storage.md) Steps 5–10), Wave 2
(Protocol v2 SSH subsystem split), Wave 3 (unified `VERB_MATRIX`, pre-dispatch
tool-call guardians, `scout`, and audited `steward`), and Wave 4A–4C
(class-split `RuntimePool`, caller-preserving RC trampoline, bounded refcounted
`hyoushigi::Timeline`, and `beat-materializer` offload) shipped to `main`.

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

Waves 1–3 and 4A–4C have shipped to `main`. Remaining work is Wave 4D
(revision-scoped artifacts and CAS GC), Wave 5 (opposed-mirrors cross-kernel
labs), and Wave 6 (operational weather and ambient presence).

### Wave 4D — Revision-scoped artifacts, uniform CAS byte authorization, and pin-safe GC

Implement [`artifacts.md`](artifacts.md) slice 1 so private artifact revisions
cannot be read by raw CAS digest across scopes and GC respects all live pins.
Details live in [`artifacts.md`](artifacts.md) and
[`runtime-and-metabolism.md`](runtime-and-metabolism.md).

- Add `KernelDb` tables/migration for `artifacts`, `artifact_revisions`
  (`artifact:<id>`, `artifact:<id>@<n>`), `artifact_origins`,
  `artifact_grants` (private by default; `this_revision` vs. `follow`
  forward-only shares; presets `context`, `supervisor_tree`, `track`,
  `collection`, `house`), and `artifact_pins` (`keep`/`release`).
- Route byte authorization through one `(revision_or_hash, reader, operation)`
  helper across `kj artifact`, `kj cas`, `/v/cas/<hash>`, SFTP, `ui.capnp`
  `Vfs`, `audio.capnp` `readAudioConfig` `/v/cas/**`, `kaishd` `readArtifact`,
  block media hydration, listings/logs, and exports. Private artifact hashes
  are never readable by raw digest outside granted scopes (`OwnerUserKey` may
  audit; legacy non-artifact CAS blobs keep `house`/`reads_cas` behavior).
- Ship `kj artifact put|get|info|list|update|history|restore|share|revoke|keep|release`
  plus pin-safe `kj cas gc [--dry-run]` and 7-day `cas_reads` hourly rollup
  compaction, all registered in `VERB_MATRIX` (`kj/matrix.rs`).

**Done when:** Private artifact revisions cannot be read by raw hash across
scopes; every artifact verb is registered bijectively in `VERB_MATRIX`; CAS GC
respects all aliases, pins, and concurrent writes.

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

Waves 1–3 and 4A–4C are merged to `main`; Waves 4D, 5, and 6 are next.
Historical note: `docs/instrument-design.md` was retired into `AGENTS.md` and
[`rings.md`](rings.md); confirmed decisions include automatic `mcp-<owner>`
session binding with `private-*` / `isolated-*` filtering, `kaijutsu-control`
alongside separate `audio`/`video`/`xr` namespaces, pre-dispatch tool-call
guardians aimed at accidental leakage and composable policy (including advisory
post-dispatch checks for ordinary in-workspace `builtin.file:{edit,write}`),
defensive `scout`, human-only tuned `steward` with periodic portal audits, and
splitting Wave 5 (opposed mirrors) from Wave 6 (operational weather).
