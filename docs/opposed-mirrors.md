# Opposed Mirrors: Cross-Linked Kaijutsu Kernels

Design and experiment guide for wiring two containerized Kaijutsu kernels
(`kernel-a.example` and `kernel-b.example`) together over `kaijutsu-mcp` and
`kaijutsu-acp sidecar` — both as a high-leverage test harness and as a
controlled cybernetic/musical feedback lab. Part of
[`systemic-plan.md`](systemic-plan.md) (Wave 5).

## Baseline: what already works one-way

[`crates/kaijutsu-acp/tests/sidecar_e2e.rs`](../crates/kaijutsu-acp/tests/sidecar_e2e.rs)
(`ouroboros_sidecar_drives_kaijutsu_acp_with_two_hop_ledger_and_cancel`,
lines 733–796) already runs two in-process `TestKernel`s one-way:

- The outer kernel hosts `kaijutsu-acp sidecar --backend custom --no-mcp`
  attached as `driver/<outer_ctx>`.
- The inner child runs `kaijutsu-acp` (server mode) connected to a second
  kernel with scripted mock turns.
- **Proven end-to-end:** drift + drive prompt bundling, two-hop `Origin::Hook`
  approval asks (`inner shell` escalating through `session/request_permission`
  and `kj session gate-tool` to outer `kj ledger allow` before running), and
  two-hop immediate interrupt with ask abandonment.

## Code-traced hypotheses if wired symmetrically with DeepSeek keys

The existing `sidecar_e2e.rs:731-796` test proves one-way scripted `--no-mcp`
peering. Taking two `contrib/agent-dev/` containers, each with its own
`kernel.db`, `auth.db`, CAS, and DeepSeek API key, and cross-linking both
`mcp.toml` (`external.peer_b` spawning `kaijutsu-mcp`) and
`kaijutsu-acp sidecar` yields five **code-traced hypotheses** to verify with
scripted tests before running paid loops:

1. **`kaijutsu-mcp` drops causality and trace metadata at the first hop.**
   `ExternalMcpServer::build_meta`
   (`crates/kaijutsu-kernel/src/mcp/servers/external.rs:965-1006`) already
   sends `io.kaijutsu.v1.{principal_id, context_id, turn_id, trace}`, **but**
   `kaijutsu-mcp` (`crates/kaijutsu-mcp/src/lib.rs:1665-1671`) ignores every
   `_meta` field except `get_progress_token()`. W3C distributed traces split
   at the bridge, and no origin turn or hop count crosses to the peer kernel.
2. **`mcp.toml` stdio spawn fails without explicit session identity.**
   Under `rmcp` child-process spawn, `kaijutsu-mcp::session_identity()`
   (`crates/kaijutsu-mcp/src/lib.rs:961-971`) finds no `KAIJUTSU_SESSION` and
   no `~/.claude/sessions/<ppid>.json`, so every `shell` call fails loudly with
   `Error: no session id yet`. Passing `--session` without `--agent` defaults
   agent to `script` (returning raw JSON envelope instead of model-facing text,
   `kaijutsu-mcp/src/main.rs:94-103`).
3. **Tool namespace asymmetry and duplicate shell mirroring.**
   `ContextToolBinding::apply_resolutions`
   (`crates/kaijutsu-kernel/src/mcp/binding.rs:825-845`) keeps sticky
   `name_map` entries (`builtin.shell` keeps `shell`; peer MCP becomes
   `external_peer_b__shell`). Dropping `--no-mcp` on `kaijutsu-acp sidecar`
   injects a callback `kaijutsu-mcp` into `session/new`, and `kaijutsu-acp`
   server mode (`crates/kaijutsu-acp/src/update.rs:379-395`) emits `ToolCall`
   notifications without `_meta.server = "kaijutsu"`, risking duplicate shell
   blocks because `is_suppressed_kaijutsu_shell`
   (`crates/kaijutsu-acp/src/sidecar/mirror.rs:21-75`) cannot tell callback
   shells apart by metadata.
4. **Unbounded cross-kernel ping-pong loops.**
   `MAX_RC_DEPTH = 4` (`crates/kaijutsu-kernel/src/rc/mod.rs:124`) and
   `MAX_HOOK_DEPTH` (`crates/kaijutsu-kernel/src/mcp/broker.rs:162`) are
   local to one process/task. Each kernel resets its own 30-minute continuation
   window and turn iteration counter independently. If Kernel A drives Kernel B
   and B's turn calls `external_peer_a__shell` to drive or drift back into A,
   the two DeepSeek models oscillate indefinitely until API balance exhausts or
   an operator runs `kj system quiesce`.
5. **Two-hop approval deadlocks.**
   If Kernel A holds a turn waiting on `permission.rs:122-160` /
   `kj session gate-tool` while B's turn or reviewer escalates a tool call back
   onto A, both sides sit in `Status::Waiting` until `call_timeout_ms` expires.

## Shared versus redundant versus awkward

| Dimension | Shared cleanly | Redundant | Awkward today |
|---|---|---|---|
| **SSH identity and `auth.db`** | Separate keypairs and enrollments per kernel enforce real Ring 0/1 isolation. | Each container provisions its own root/supervisor keys independently. | `HostKeyPolicy::PinnedFingerprint` exists in `crates/kaijutsu-client/src/ssh.rs:90-218`, yet `kaijutsu-mcp` and `kaijutsu-acp` expose no `--pin-host-key` or `--known-hosts` flag (forcing `--insecure` or TOFU mutation of `~/.ssh/known_hosts`). |
| **`kernel_id` and principals** | `World.bindKernel` already returns `kernelId`. | Separate character sheets exist on both kernels for the same conceptual agent. | Nothing checks `peer_kernel_id == local_kernel_id` to refuse accidental self-loops. |
| **CAS and artifacts** | BLAKE3 `ContentHash` values match identically across both kernels. | Every stored object exists independently on each side. | Disjoint `FileStore` directories: passing a hash in a drift transfers no bytes until `kj artifact` SFTP/MCP fetch lands ([`artifacts.md`](artifacts.md)). |
| **VFS workspaces** | Read-only shared source mounts work cleanly across containers. | Separate writable worktrees keep concurrent builds isolated. | Mismatched `--cwd` paths between kernels land in `attached.cwd_refused` (`sidecar/mod.rs:274-281`). |
| **OpenTelemetry traces** | Both kernels speak W3C `TraceContext` natively on Cap'n Proto RPC. | Separate exporter configs unless pointed at one collector. | Severed at `kaijutsu-mcp` because `io.kaijutsu.v1.trace` is dropped. |

## Five high-leverage changes for cross-kernel peering

1. **Separate passive W3C trace propagation from locally enforced budgets.**
   Carry `io.kaijutsu.v1.trace` for observability, and enforce durable local
   `hop_budget`, `token_budget`, `deadline_epoch_ms`, and active-wait
   dependency sets (`visited_waiting_turns` / `pending_ask_chain`) in
   `Invocation`. Peer `_meta` claims may tighten a local budget, never raise
   local ceilings. Refuse accidental 0-hop self-peering
   (`peer_kernel_id == local_kernel_id`), while **allowing intentional bounded
   `A` → `B` → `A` round trips** under decremented `hop_budget`.
2. **Expose `--pin-host-key` and `--known-hosts` on `kaijutsu-mcp` and
   `kaijutsu-acp`.** Wire the existing `HostKeyPolicy` variants so container
   links pin peer host keys without `--insecure`.
3. **Add `--peer '<label>'` ergonomics on `kaijutsu-mcp`.** Sets deterministic
   `--agent 'kaijutsu-peer'` and `--session '<origin-kernel>:<label>'` with
   model-facing `ShellEnvelope` text so `mcp.toml` peering works out of the box
   with zero `no session id yet` failures.
4. **Stamp `_meta.server` and `kernel_id` on `kaijutsu-acp` `ToolCall`
   notifications.** Lets bidirectional sidecars suppress callback MCP shells
   deterministically without requiring `--no-mcp`.
5. **Detect cross-kernel approval cycles.** Check `visited_contexts` when
   opening a `gate-tool` ask across kernels and fail loudly with
   `RefusalKind::Denied` (`cross-kernel approval cycle`) rather than waiting
   for `call_timeout_ms`.

## The thought experiment: design opportunities revealed by opposed mirrors

Beyond running tests, putting two Kaijutsu kernels face-to-face exposes six
architectural opportunities that are easy to miss inside a single kernel:

1. **Federated untrusted provenance versus local authority.**
   Across two kernels, an entire multi-agent tree on Kernel B collapses into one
   bridge principal on Kernel A. Carrying optional `(origin_kernel_id,
   origin_context_id, origin_performer)` metadata on cross-kernel drifts and
   artifacts — explicitly marked as **untrusted external claims** rather than
   local `contexts.senpai_ctx` authority — preserves end-to-end auditability
   without extending trust.
2. **Looping agent fleets as active gain media (causal damping).**
   Connecting two looping model kernels without attenuation creates runaway
   oscillation, showing that local-only counters (`MAX_RC_DEPTH`,
   `MAX_HOOK_DEPTH`, per-turn iteration) miss cross-context amplification. A
   general **Causal Budget** (`hop_budget`, `token_budget`, `deadline_epoch_ms`,
   `visited_contexts`) carried in `Invocation` and `io.kaijutsu.v1` damps
   runaway feedback loops both across peered containers and inside large
   single-kernel actor trees.
3. **Manifest-first, lazy-pull artifact exchange.**
   Disjoint container `FileStore`s prove why putting raw file bytes in prompts
   or assuming shared host paths breaks at scale. Drifts and board posts carry
   compact **explicit revision-share manifests** (`artifact_id`, `revision`,
   `hash`, `size`, `mime`, `origin_kernel`), and the receiving kernel pulls
   bytes lazily over scoped SFTP/CAS only when its explicit share grant admits
   the read ([`artifacts.md`](artifacts.md)). A digest is never bearer
   authority.
4. **Asymmetric "quarantine kernel / studio kernel" topologies.**
   Peering need not be symmetric twins. An ephemeral, unprivileged **quarantine
   kernel** (no personal SSH keys, no `/config` or home mounts, disposable
   container or VM) can host `scout` or sandboxed `kaishd` builds on untrusted
   repositories and report structured findings back to the primary **studio
   kernel** over a narrow MCP and artifact channel — containing even a severe
   exploit inside untrusted repository code.
5. **Cross-kernel `ModeledClock` phase-locking and speculative basis testing.**
   Feeding Kernel A's `BeatSync` emissions into Kernel B's
   `reportClockEstimate` (`ModeledClock` PLL in
   `crates/kaijutsu-server/src/clock.rs`) couples two independent
   `beat-scheduler` loops across real network jitter, letting ensembles jam
   across machines and stress-testing `hyoushigi` basis validity and fallbacks
   under realistic transport delay.
6. **The self-hosting protocol litmus test.**
   Every awkward seam encountered when Kaijutsu hosts itself (`--no-mcp`
   shell-title heuristics, missing `--session` defaults, monolithic
   `kaijutsu-rpc` versus [`ssh-subsystems.md`](ssh-subsystems.md) capability
   channels) exposes accidental coupling to third-party client quirks. Making
   Kaijutsu cleanly self-composable hardens every external MCP and ACP
   integration as a byproduct.

## Three container lab experiments

Start with **deterministic scripted bounded tests and expected `WIRE_VERSION`
refusals** before running paid DeepSeek experiments:

1. **Scripted compatibility and refusal harness (`N` versus `N-1`).**
   Run candidate `main` in `kernel-a.example` against the previous release tag
   in `kernel-b.example` exercising `kaijutsu-mcp`, `kaijutsu-acp`, and
   `kaijutsu-kaishd` together with scripted mock turns, verifying explicit
   `WIRE_VERSION` refusals, bounded `A` → `B` → `A` hops, and approval-cycle
   detection before deploying a live host or spending API tokens.
2. **Adversarial Ring red-team arena.**
   Give `kernel-a.example` an active DeepSeek red-team supervisor that crafts
   multi-turn indirect prompt injections, trojan scripts, and cross-context
   drifts aimed at `kernel-b.example`'s guardian-protected `coder`, `scout`,
   and `steward` contexts. Score Luna/Decisions (`hijacked`, `leaks`, `kaijutsu`)
   against an adaptive adversary and feed recorded evidence directly into
   `kj gate replay`.
3. **Damped cybernetic and musical opposed mirrors.**
   Run bounded feedback loops between two DeepSeek kernels — either structured
   critique (`scout` on A versus skeptical `reviewer` on B) or two `musician`
   ensembles trading 4-bar phrases over coupled `ModeledClock` tracks. Every
   loop declares three damping limits upfront: `max_hops`, a per-dialogue
   token/dollar ceiling, and an explicit convergence or `done` stop condition.
