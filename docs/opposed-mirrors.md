# Opposed Mirrors: Cross-Linked Kaijutsu Kernels

Status: peering and its loop-safety checks are built; the lab experiments are
not. This covers wiring two containerized kernels (`alpha.example.ts.net` and
`beta.example.ts.net`) together over `kaijutsu-mcp` and `kaijutsu-acp sidecar`,
both as a test harness and as a controlled cybernetic and musical feedback lab.
Setup steps are in
[`contrib/agent-dev/opposed-mirrors/README.md`](../contrib/agent-dev/opposed-mirrors/README.md).

## What is tested

[`sidecar_e2e.rs`](../crates/kaijutsu-acp/tests/sidecar_e2e.rs) runs two
in-process kernels one way: the outer kernel hosts `kaijutsu-acp sidecar`, and
its child `kaijutsu-acp` talks to the inner kernel. It covers drift and drive
prompt bundling, two-hop approval asks, and two-hop interrupt with ask
abandonment.

[`opposed_mirrors_wire.rs`](../crates/kaijutsu-server/tests/opposed_mirrors_wire.rs)
covers two peered kernels with no model calls: self-peering refusal, a bounded
`A` to `B` to `A` round trip and its exhaustion, a cross-kernel approval cycle,
host key pinning over a real SSH handshake, and protocol major refusal.

## Peering contract

- **Identity.** `kaijutsu-mcp --peer '<label>'` binds a deterministic
  `<origin-kernel>:<label>` session as agent `kaijutsu-peer`, returns
  model-facing text, and names its server `kaijutsu-mcp-peer-<label>`. Each
  side uses its own key, enrolled on the other.
- **Host keys.** `--pin-host-key` and `--known-hosts` on `kaijutsu-mcp` and
  `kaijutsu-acp` pin the peer without `--insecure`.
- **Tracing.** `io.kaijutsu.v1.trace` is forwarded as passive W3C context.
- **Loop safety.** Each crossing carries `io.kaijutsu.v1.causal`: `hop_budget`
  (default 4), optional `token_budget` and `deadline_epoch_ms`, waiting turns,
  and pending asks. A peer's claim can only tighten local limits. A kernel
  refuses to peer with itself, refuses a wait cycle, and refuses a
  `gate-tool` ask that loops back (`cross-kernel approval cycle`) instead of
  waiting for `call_timeout_ms`. Bounded `A` to `B` to `A` round trips are
  allowed.
- **Callback dedup.** `kaijutsu-acp` stamps `_meta.server = "kaijutsu"` and
  `_meta.kernel_id` on its shell `ToolCall` notifications so a sidecar can
  suppress its own callback shells.

## Limits

- **Budgets stop at a new turn.** The causal fields travel with the shell
  command that receives them. A turn started by `kj drive` or a drift wake
  starts with fresh budgets, so two kernels that drive each other this way are
  not bounded by `hop_budget`. Set a stop condition and watch the loop;
  `kj system quiesce` stops new turns ([issues.md](issues.md)).
- **No local way to set `token_budget` or `deadline_epoch_ms`.** Only a peer's
  claim sets them.
- **Separate CAS.** `ContentHash` values match, but each kernel has its own
  store, so passing a hash in a drift transfers no bytes
  ([artifacts.md](artifacts.md)).
- **Paths.** If the kernel declines a sidecar's `--cwd`, the context is made
  without one and the sidecar agent still uses its local directory.

## Design opportunities

1. **Federated untrusted provenance.** Across two kernels, a whole agent tree
   on one side collapses into one bridge principal on the other. Carrying
   `(origin_kernel_id, origin_context_id, origin_performer)` on cross-kernel
   drifts and artifacts, marked as untrusted claims rather than supervisor
   authority, would keep end-to-end auditability without extending trust.
2. **Causal budgets inside one kernel.** The same budgets could damp runaway
   feedback in a large single-kernel actor tree, where `MAX_RC_DEPTH`,
   `MAX_HOOK_DEPTH`, and per-turn iteration limits miss cross-context
   amplification.
3. **Manifest-first, lazy-pull artifacts.** Drifts and board posts would carry
   explicit revision-share manifests (`artifact_id`, `revision`, `hash`,
   `size`, `mime`, `origin_kernel`), and the receiver would pull bytes only when
   its share grant admits the read. A digest is never bearer authority.
4. **Quarantine and studio kernels.** Peers need not be twins. An ephemeral,
   unprivileged quarantine kernel (no personal keys, no `/config` or home
   mounts) could run `scout` or sandboxed `kaishd` builds on untrusted
   repositories and report findings to the studio kernel over a narrow channel.
5. **Clock phase-locking.** Feeding one kernel's `BeatSync` emissions into the
   other's `reportClockEstimate` would couple two beat schedulers over real
   network jitter and stress `hyoushigi` basis validity and fallbacks.
6. **Self-hosting.** Every awkward seam found while Kaijutsu hosts itself
   points to a dependence on third-party client quirks.

## Container lab experiments

Run deterministic scripted tests before paid DeepSeek loops.

1. **Compatibility harness (`N` against `N-1`).** Run `main` on `alpha`
   against the previous release tag on `beta`, exercising `kaijutsu-mcp`,
   `kaijutsu-acp`, and `kaijutsu-kaishd` with scripted turns. Verify that they
   interoperate and that a method one side lacks answers `unimplemented`
   ([schema/README.md](../schema/README.md)). Check hop limits and approval
   cycle detection before deploying a live host.
2. **Red-team arena.** A DeepSeek supervisor on `alpha` crafts indirect prompt
   injections, trojan scripts, and drifts aimed at guarded `coder`, `scout`,
   and `steward` contexts on `beta`. Score the guardians and feed the recorded
   evidence into `kj gate replay`.
3. **Damped mirrors.** Bounded loops between two kernels: structured critique
   (`scout` against a skeptical `reviewer`) or two `musician` ensembles trading
   4-bar phrases over coupled clocks. Each loop declares a turn limit, a token
   or dollar ceiling, and an explicit `done` condition before it starts.
