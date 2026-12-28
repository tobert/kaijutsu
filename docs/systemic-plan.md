# Systemic Architecture Plan

Ephemeral hub coordinating the next systemic architectural swing in Kaijutsu.
Delete each wave as it ships. When every wave is complete, fold any enduring
rules into their owning documents (`AGENTS.md`, [`rings.md`](rings.md),
[`verb-matrix.md`](verb-matrix.md), [`runtime-and-metabolism.md`](runtime-and-metabolism.md),
[`opposed-mirrors.md`](opposed-mirrors.md), [`storage.md`](storage.md),
[`artifacts.md`](artifacts.md), and [`time.md`](time.md)) and delete this file.

This plan puts **dual-mode sunset first** so every subsequent wave builds on
one authority model, one execution model, and one storage model instead of
preserving legacy fallback paths.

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
| [`rings.md`](rings.md) | 4-Ring model (0–3), sanctioned crossings, alignment with `AGENTS.md` and `ssh-subsystems.md`, full 73-method RPC + 5-SSH-subsystem audit, compile-time `RpcGate`, and universal tool-call guardian judging | Enduring |
| [`verb-matrix.md`](verb-matrix.md) | Unified declarative `kj` verb-and-flag authorization matrix (`kj/matrix.rs`), 4 exhaustive `clap` reflection invariants, and zero-Rust-edit character specialization including `scout` | Enduring |
| [`runtime-and-metabolism.md`](runtime-and-metabolism.md) | Class-split `RuntimePool`, RC lifecycle trampoline, offloading blocking work from `beat-scheduler`, bounding `hyoushigi::Timeline`, non-poisoning `BlockStore` recovery, artifact-scoped CAS retention/GC, and operational-weather ambient presence | Enduring |
| [`opposed-mirrors.md`](opposed-mirrors.md) | Cross-linked containerized kernels (`kaijutsu-mcp` + `kaijutsu-acp sidecar`), failure modes under symmetric wiring, 5 peering fixes, 6 architectural design opportunities, and 3 container lab experiments | Enduring |
| [`storage.md`](storage.md) | No clean-read file documents, `buffers.db`, blocks as SQL rows, pull-based `readText`, and retiring `oplog` / `doc_snapshots` | Sibling |
| [`artifacts.md`](artifacts.md) | Named CAS references, origins, multi-model annotations, collections, and private-import policy | Sibling |
| [`kaishd.md`](kaishd.md) | Out-of-process execution daemon, `kaishd.capnp`, cgroup v2 confinement, and local parity | Sibling |
| [`musician.md`](musician.md) | Musician chairs, listening habits, skills, and shared-clock rehearsal workflows | Sibling |

## Ordered execution waves

Waves are ordered to delete dual-mode complexity first, seal Ring 0–1 seams
before generalizing Ring 2 dispatch, separate runtime classes before turning up
loop concurrency, and unlock cross-kernel labs last.

### Wave 1 — Dual-mode sunset first

Eliminate legacy parallel modes so every later wave enforces a single path.
Details live in [`rings.md`](rings.md#dual-mode-sunset) and
[`storage.md`](storage.md).

- **1A. Universal `authority.toml`.**
  - Ship embedded default templates in `assets/defaults/authority/<name>.toml`
    (outside `assets/defaults/rc/`, preserving `seed_scripts.rs`'s rule that
    `kaijutsu-server rc reseed` never embeds or overwrites host-only
    `rc/<character>/authority.toml`) for every entry in
    `shipped_characters()`, `person` (copied to `rc/<root_name>/authority.toml`
    on `init` and `kj character create --root`), `collaborator`, and `mcp`.
  - Add offline `kaijutsu-server authority check` (read-only diff against live
    `context_bindings`, never auto-copying runtime grants) and
    `kaijutsu-server authority seed`. Update deploy preflight checks to refuse
    starting without a valid file for every non-internal character.
  - Shrink `assets/defaults/rc/*/create/S10-binding.kai` down to `kj tool load`
    lines (keeping narrowing scripts such as `companion/fork/S25-binding.kai`).
  - Delete `authority_latched == false` unconverted fallback branches in
    `crates/kaijutsu-kernel/src/authority.rs`, `kernel_db/context_bindings.rs`,
    and `mcp/broker.rs` (`resource_standing`), and fix the open authority gaps
    listed in [`rings.md`](rings.md#1a-universal-authoritytoml).
- **1B. Out-of-kernel host `exec`.**
  - Ship `contrib/kaijutsu-kaishd@.service` with `Delegate=cpu io memory pids`
    and `ConfinementMode::Required` for `Profile::Exec`. Support running under
    a separate `kaijutsu-work` Unix account for OS-level Ring 0 isolation from
    `kernel.db`, `auth.db`, `host_key`, and `rc/*/authority.toml`.
  - Finish `context_execution` inheritance on `kj fork` and `kj context rotate`,
    and CAS artifact staging between `kaijutsu-kaishd` and the kernel.
  - Change `ContextShellInputs::load`
    (`crates/kaijutsu-kernel/src/runtime/context_shell.rs`) from
    `ExternalExec::Allow` to `ExternalExec::Deny`. Replace
    `SshServerConfig::with_host_exec()` in tests with a loopback
    `kaijutsu-kaishd` harness.
- **1C. Storage dual-write sunset ([`storage.md`](storage.md)).**
  - Complete the `storage.md` cutover once clean file reads stop minting durable
    `BlockStore` documents (`buffers.db` owning dirty edits) and
    `block_row_divergences` stays empty on the deployed kernel.
  - Switch loads to `blocks`, `block_chunks`, and `block_payloads`; switch
    streaming text to pull-based `readText`; delete `oplog` and `doc_snapshots`
    compaction; delete unreferenced file documents and vacuum.

**Done when:** No unconverted character mode exists; `kaijutsu-server` never
spawns arbitrary host commands under `ExternalExec::Allow`; `kernel.db` loads
directly from normalized block rows with no `oplog` dual-write.

### Wave 2 — Ring 0/1 hardening, `RpcGate`, and SSH subsystem split

Close the audited Ring 0 and Ring 1 bypasses structurally so future handlers
cannot silently omit caller checks, then split privilege domains onto dedicated
SSH subsystems. Details live in
[`rings.md`](rings.md#ring-0-config-and-buffer-seams),
[`rings.md`](rings.md#ssh-subsystems-as-protocol-level-ring-boundaries), and
[`rings.md`](rings.md#wire-admission-and-rpcgate).

- **2A. Hardening and compile-time `RpcGate` (no wire break).**
  - Replace cached `ConfigWrites` on `VfsImpl` and `SftpSession` with live
    `ConfigReach` closures backed by `auth.db` role re-reads.
  - Restrict raw `Vfs.{write, create}` and mutating forward SFTP ops to verified
    `OwnerUserKey` (or explicit grant).
  - Check `ConfigReach` and `Capability::Editor` before `editorKeys` or
    `editorInsert` mutates shared `FileDocumentCache` buffers.
  - Use `openat` + `O_NOFOLLOW` on `/config` writes, pass `config.auth_db_path`
    into `AuthorityGuard::with_kernel_state`, and run `refuse_host_read` on
    `kj backend set --api-key-file`.
  - Seal `KernelImpl` in `crates/kaijutsu-server/src/rpc.rs` behind
    `rpc_admission::RpcGate` so handlers cannot touch `&Kernel` or
    `&SharedBlockStore` without choosing an admission guard (`T0`–`T5`).
  - Fix all 21 audited RPC, SSH, and session deviations in one tested sweep,
    including `kj/session.rs` `binding_is_own` on live `session attach` and
    fingerprint-pinned `approval_resume.rs`.
  - Retiring `docs/instrument-design.md` into `AGENTS.md` (with all citations
    updated) lands on the `rings-and-waves` branch.
- **2B. Phased SSH subsystem split ([`ssh-subsystems.md`](ssh-subsystems.md)).**
  - Extract `kaijutsu-xr` (`xr.capnp`) alongside `kaijutsu-kaishd`.
  - Split `kaijutsu-console` (`console.capnp`, handshake-gated strictly to
    `KeyRole::User` root keys so agent keys cannot even open the channel) and
    `kaijutsu-audio` (`audio.capnp`, `AudioNodeCommands`) out of `kaijutsu-rpc`.
  - Rename the lean interactive surface to `kaijutsu-ui` (`ui.capnp`) with a
    compatibility alias during transition.

**Done when:** Every active RPC method compiles through `RpcGate`; all 21
deviations have failing-then-passing regression tests; demoting a `user` key or
editing `config-writes.toml` takes effect immediately on open VFS, SFTP, and
reverse-share sessions; `kaijutsu-console` rejects non-`user` keys at SSH
handshake; `docs/instrument-design.md` is retired with zero dangling references.

### Wave 3 — Unified declarative `kj` matrix, universal tool-call guardians, and `scout`

Consolidate `kj` dispatch authorization into one table, extend automated
guardian judging to every broker and sidecar tool call (focused on accidental
leakage and composable Markdown policy), and ship the defensive `scout`
archetype. Details live in [`verb-matrix.md`](verb-matrix.md) and
[`rings.md`](rings.md#universal-tool-call-guardians-accidental-leakage-and-flexible-policy).

- Replace `kj/house.rs`, `kj/person.rs` (`refusal_before_the_ask`),
  `kj/effect.rs` (`QUIET_READS`), and `kj/mod.rs` (`destroy_refusal`) with
  `crates/kaijutsu-kernel/src/kj/matrix.rs` (`VERB_MATRIX`) and the 5-step
  dispatch pipeline.
- Enforce the 4 exhaustive `clap` reflection invariants in tests (bijective
  leaf coverage, flag classification, alias equivalence, help-matches-dispatch).
- Fix `kj transport list` reachability, `claude` subagent
  `kj session attach --subagent`, and uniform `CallerScope` enforcement on worker
  verbs.
- Widen `council::gate::eligible` to judge `Origin::Hook` tool calls across
  `builtin.*`, `external.*`, `context.<hex>.*` (passing `council: true` in
  `Broker::settle_escalation`), ACP sidecar `kj session gate-tool`, and gated
  cross-context transfers, rendering untrusted server `ToolAnnotations`
  distinctly from kernel facts.
- Ship the defensive read-only `scout` character archetype (inspecting untrusted
  repos and external sources ahead of `coder` under `kaishd` `Profile::ReadOnly`
  with outbound `leaks` and inbound `hijacked` guardian rules) plus reusable
  `musician` chair/skill templates as pure data files.

**Done when:** Adding a `kj` verb or flag without classifying it in `VERB_MATRIX`
fails `cargo test`; broker and sidecar tool calls route through Decisions/chat
guardians with CAS-pinned `council_evidence`; `scout` runs read-only forward
reconnaissance with zero Rust changes.

### Wave 4 — Runtime burst split, RC trampoline, pure beat loop, and artifact-scoped CAS

Keep long recursive loops from starving short coordination bursts, real-time
clocks, or storage. Details live in
[`runtime-and-metabolism.md`](runtime-and-metabolism.md).

- Move `approval_resume::run_delivery` out of pool admission and split
  `RuntimePool` into `Turn`, `Burst`, and `Background` classes.
- Trampoline nested RC lifecycles (`rotate` invoking `fork` and `attach`) through
  `rc_lifecycle::submit` and `rc_runs` settlement instead of recursing on the
  16 MiB `LocalSet` stack.
- Move `materialize_committed`, CAS I/O, `AbcToMidiDeriver`, and `$HEARD`
  snapshots off `beat-scheduler`'s `current_thread` loop; keep a bounded
  8-phrase `$HEARD` ring and cached performer id per track.
- Add `committed_base` and `failure_base` offsets to `hyoushigi::Timeline` and
  evict confirmed `Timeline.cas` entries so playing tracks stay bounded in RAM.
- Replace latched process-lifetime `entry.poisoned = true` in `BlockStore` with
  single-document reload/rollback from committed SQLite state.
- Implement `Artifact` records ([`artifacts.md`](artifacts.md)) carrying access
  scopes (`context`, `supervisor_tree`, `track`, `collection`, `house`) and 4
  retention classes (`ephemeral_spill`, `session_work`, `pinned_evidence`,
  `library`) enforced uniformly across `kj`, `/v/cas`, SFTP, and RPC `Vfs`, plus
  `kj cas gc --dry-run` and `cas_reads` compaction.

**Done when:** Saturating all `Turn` slots never drops a `tick` or `done`
lifecycle; nested RC verbs execute flat without relying on 16 MiB stack depth;
a slow disk write or SQLite checkpoint never stalls `beat-scheduler`; a failed
`journal_op` never wedges a context until restart; private artifacts cannot be
read by raw hash across scopes; CAS GC reclaims unreferenced `ephemeral_spill`
bytes safely.

### Wave 5 — Opposed-mirrors cross-linked kernels

Turn cross-linked containerized kernels driving each other into a repeatable
compatibility, quarantine, and red-team lab. Details live in
[`opposed-mirrors.md`](opposed-mirrors.md).

- Propagate `io.kaijutsu.v1.{trace, origin_kernel_id, origin_turn_id, hop_count,
  max_hops, visited_contexts}` end-to-end across `kaijutsu-mcp` and
  `kaijutsu-acp`; reject self-loops and approval cycles loudly.
- Expose `--pin-host-key` and `--known-hosts` on `kaijutsu-mcp` and
  `kaijutsu-acp`, add `--peer` session defaults on `kaijutsu-mcp`, and stamp
  `_meta.server` and `kernel_id` on `kaijutsu-acp` `ToolCall` notifications.
- Stand up the three container lab experiments (`N` versus `N-1` upgrade gate,
  adversarial DeepSeek Ring red-team arena, and damped critique/musical or
  quarantine-kernel topologies).

**Done when:** Two containers with pinned keys and DeepSeek backends run
bounded multi-hop exchanges with unified W3C traces and loud cycle/hop stops.

### Wave 6 — Operational weather and ambient presence

Make emergent fleet rhythm audible without forcing coding workers onto an
artificial metronome. Details live in
[`runtime-and-metabolism.md`](runtime-and-metabolism.md#operational-weather-and-ambient-presence).

- Add the lock-free `SystemWeather` aggregator projecting smoothed `[0.0, 1.0]`
  channels at `/run/pulse/weather.json` (plus optional `FlowBus` `Timing` topic)
  for zero-LLM synth MIDI CCs and XR presence.
- Add opt-in `KJ_LISTEN_SYSTEM=1` to
  `assets/defaults/rc/musician/tick/S10-drive.kai` for ambient chairs.

**Done when:** Fleet CPU/PSI, lock contention, TTFT, and pending asks drive
ambient MIDI/XR presence and optional `musician` cues without extra load on
the beat thread.

## Current status

Out for architectural review on branch `rings-and-waves` (no runtime prototyping
yet). Confirmed choices: `scout` for defensive forward reconnaissance, universal
tool-call guardians aimed at accidental leakage and composable policy, retiring
`docs/instrument-design.md` into `AGENTS.md`, and splitting Wave 5 (opposed
mirrors) from Wave 6 (operational weather). `sup` confirmed that `ssh-xr-1`
(`edcbc4de5`) was the loopback XR rehearsal after enrollment fixture
stabilization (not a live subsystem activation) and `ssh-xr-check` checks out
`vi-text-check`, confirming [`ssh-subsystems.md`](ssh-subsystems.md) is the
current SSH subsystem plan. A `gpt-6.3-astra` cross-doc review is running in
`rings-review`.
