# kaijutsu-kaishd: bind a context to an execution environment

Stage 1 (read-only probes), Wave 1 (local delegated confinement pilot), Wave 2 (Cap'n Proto v2 subsystem and read-only kaish inspection), and Wave 3 core (durable remote background ops, `Profile::Exec` with required confinement, typed anchored file read/edit/write RPCs, and friendly provider labels) are implemented; remaining items below (CAS artifact transfer, local parity defaults, priority tiers) are upcoming work. Proposed examples show target syntax where noted.

**A context works in one place by default.** Give an actor a checkout on a build machine and its ordinary `pwd`, read, edit, search, test and background operations all see that checkout. The model does not need an SSH command, a second model, or a terminal on the destination. If the machine goes away, the context can still talk to its supervisor. Its next edit must not land on the kernel host.

## Stage 1 implementation boundary

The first implementation is deliberately read-only. Use the enrolled SSH key fingerprint as `--execution`, not a friendly label. One provider advertises one workspace and an operator-managed generation. Change that generation when replacing its checkout or policy. Both local and remote providers connect over the same SSH subsystem, `kaijutsu-kaishd`, with a pinned server key. This isolates a provider from the general RPC bootstrap. The protocol is a bounded, versioned JSON-lines exchange ([wire types](../crates/kaijutsu-types/src/kaishd.rs)), not a second administrative API. One hello identifies the workspace. Require the exact `ready-v1` acknowledgement line before treating startup as successful. Recheck the key owner and role before each dispatch. Match one request at a time to a reply on that connection. Use dedicated keys, not reclassified general login keys. Before downgrade, remove provider keys, drain sessions and archive bound contexts. Prevent their reactivation on older kernels: they ignore both binding and role. Changing a key to `unknown` is not revocation.

The entire remote vocabulary is `pwd`, `cat .kaishd-sentinel` and `git rev-parse HEAD`. These are exact read-only probes, not general shell execution. No arbitrary filenames, edits, background work or mixed programs. A disconnected context can still ask `kj context info .` through the broker shell under an admitting policy. Structured RPC execution from a bound context is refused in this slice. Lifecycle scripts remain trusted kernel code with access to kernel VFS and configuration; placement is not an RC sandbox. Do not expand global shell permissions to admit probes. Friendly labels, general kaish execution, durable build receipts, artifact transfer, process confinement, and priority tiers below describe the target, not Stage 1.

## First rehearsal

```sh
# Illustrative only. A person has already enrolled build/linux and exposed this worktree.
kj context create 'actor' --name 'check-linux' --execution 'build/linux' --workspace 'project'
kj context info 'check-linux'
# inference: kernel   execution: build/linux   workspace: project   cwd: /work/project
```

Inside that context, use the existing tools. `git rev-parse HEAD`, an anchored edit, and `cargo test --locked` operate on the same disk. A background test returns an ordinary operation ID. `kj wait --operation '<id>'` consults the kernel, even during a provider outage. The supervisor sees which environment and source revision produced the result. No agent has to paste a patch into chat or watch a terminal for a prompt.

## One kernel, multiple execution environments

An **execution environment** is an enrolled instance of `kaijutsu-kaishd`, not a hostname. A laptop might offer `laptop/build` in a container and `laptop/preview` in a graphical session. They have different keys, roots and policies. A disposable VM can expose only one job. The kernel machine can offer `home/dev` through the same interface; proximity confers no extra access.

| Owner | Responsibilities |
|---|---|
| Kernel | Characters, inference placement, context lifecycle, `kj`, RC, virtual objects, effective authority, approvals, durable operation receipts and delivery |
| `kaijutsu-kaishd` | Local kaish runtime, registered workspace roots, host policy, native tools, process supervision, resource limits, bounded in-memory operation table and optional CAS cache |
| `kaijutsu-audiod` | Independent audio process, device and sampling control, real-time work. Never run shells, guardian inference or transfers on its audio thread. |

Keep the daemon standalone: share protocol types, kaish integration, SSH client and CAS code, not the kernel database or agent runtime. A local stdio MCP can later be a kaish command in that environment, with its own policy checks. Do not export every host tool into every model request. Federation, automatic fleet scheduling, live desktop control and a WASI port are not prerequisites.

## Binding is durable, connection state is not

- Store the stable provider identity, workspace identity and binding generation on the context. Resolve human labels at selection time. A reconnect by the enrolled identity is not a rebind. Reusing a label or enrolling a replacement machine does not inherit outstanding work.
- Keep this separate from [inference placement](contexts.md), the SSH client host, performer, requester and supervisor. Binding a client-driven context does not allow the kernel to drive it. Show both placements, workspace, cwd and availability in context info and the model's environment.
- On creation check the creator's right to assign and the child's effective access. A fork can inherit the selection only after revalidation, never the parent's grants. A committed rotation transfers the selection and outstanding references once; an abort leaves the predecessor responsible. Do not clone a process or resubmit a job.
- Start with explicit selection at creation. Existing unbound contexts retain current behavior during migration. No implicit fallback for bound contexts, including after restart, disconnect, revocation or an invalid cwd. A later explicit move requires fresh authorization, a new generation and a visible cwd reset. Old receipts stay attached to the original execution.
- Scope cwd and shell state per context, not per connection. A background job cannot change the foreground cwd. Bind reads, anchored edits and execution to the same workspace generation; reject stale edits and root escapes. Do not silently map a remote path to a local path with the same spelling.

## One execution primitive, two namespaces

`run_kaish` is the provider operation behind the existing shell, not a new standing tool for every host. Send a whole kaish program, not an interpolated SSH command. Run native pipelines at the destination. Preserve structured results, stdin, output limits, exit status, cwd changes and the [shell envelope](shell-envelope.md). Route file-tool requests through typed host-local operations in that same environment, not generated command strings containing file contents.

Keep kernel-native kaish for RC, `kj` administration, context data and kernel virtual paths. For the first slice, route standalone kernel commands locally and whole workspace programs remotely. Use the parsed plan, not a prefix match. Reject unsupported mixed programs before effects, including nested substitutions; tell the caller how to split the operation. Do not split a pipeline between machines implicitly. Later, an explicitly delegated `kj` bridge could support composition without handing a child process the provider key or authority to hop to another host.

## Transport and admission

Stage 1 used the authenticated SSH connection, a dedicated `Kaishd` key role, and the `kaijutsu-kaishd` SSH subsystem with bounded JSON-lines frames. Starting in Wave 2, that same `kaijutsu-kaishd` SSH subsystem speaks its own standalone Cap'n Proto schema (`kaishd.capnp`), completely separate from `kaijutsu.capnp` and `kaijutsu-rpc`. Keeping specialized surfaces on dedicated SSH subsystems with standalone `.capnp` schemas isolates admission, versioning, and schema churn from the general kernel RPC (a pattern that also fits future narrow surfaces such as remote UI controls). The `Kaishd` role may register its environment, receive admitted requests and report their outcomes; it is not a person's key or a general kernel login. Enforce that distinction at session and channel admission, not just in the role parser. Configure explicit `capnp::message::ReaderOptions` (`traversal_limit_in_words`, `nesting_limit`) and wire payload caps on both ends of `twoparty::VatNetwork`. Administration stays in `kj`. Negotiate versions and capabilities before advertising availability.

1. The kernel checks the actual caller's effective tools, workspace and [approval identity](approval-identity.md). Bind the operation to its original context, performer, turn, binding generation, provider, input digest, limits and approval. Never reconstruct authority from shell variables.
2. The daemon checks the enrolled origin, profile, current policy, cwd and resources at execution time. Neither side can widen the other's grant. An approval for one request cannot authorize changed bytes or a different destination. Revocation blocks new admissions.
3. Deterministic rules handle routine work. A local guardian may review ambiguous requests or escalate to the person. A proxy that chooses different commands is delegated work, not evidence that an exact command ran. Record what actually executed.
4. Keep keys and unrelated environment variables out of child processes. A command allowlist is not isolation: builds run repository code. Use a separate account or sandbox for untrusted work; bound CPU, memory, disk, network and lifetime locally. A preview profile does not imply access to the entire desktop.

## Disconnects, receipts and artifacts

Keep `kaijutsu-kaishd` rigid, fail-fast, and **in-memory**: no on-disk execution journal and no unbounded output spool buffer on the provider. The kernel owns durable operation receipts (`ShellOperationRegistry`) and records intent before dispatch.

Reuse the attachment and dead-peer discipline of `AudioNodeRegistry` (`crates/kaijutsu-kernel/src/audio_nodes.rs`) and [device commands](device-commands.md), kept on the isolated `kaijutsu-kaishd` SSH subsystem so provider keys never reach `kaijutsu-rpc`:

- **Boot and connection identity.** Each `kaijutsu-kaishd` process mints a random `boot_id` at startup (unchanged across network bounces; fresh on crash or restart) and increments a monotonic `conn_seq` on each dial. Every accepted connection receives a server-side `attach_id`; teardown detaches only by `attach_id`, so a dying half-open socket can never evict a newer live session.
- **Dead-peer detection.** Both ends run short keepalives (`Ping`/`Pong`, for example every 5 s, dead after 15 s) so half-open links over Wi-Fi or tailnets fail fast instead of hanging on TCP retransmit timeouts.
- **Network bounce vs crash (no split-brain).** On reconnect with the same `(fingerprint, boot_id)` and a higher `conn_seq`, the kernel immediately displaces the stale socket and sends `QueryStatus` for in-flight `op_id`s; `kaishd` answers from its bounded in-memory table (active ops plus a small bounded recently-finished cache for bounce pickup). On a **different** `boot_id`, the kernel probes the existing connection with `Ping`: if the old connection is dead, the kernel displaces it, immediately marks old in-flight ops `Unknown` (never silently re-running them), and admits the new `boot_id`; if the old `boot_id` still answers, the kernel refuses the newcomer loudly to prevent split-brain.
- **Fail fast on saturation.** Enforce a fixed `max_concurrent_ops` and return `Rejected(Busy)` immediately when full rather than queuing unbounded work. Cancellation is a request, not proof that a process group stopped. Expiry of an agent's wake permission does not cancel work or discard evidence.

Return the provider identity, source identity when available, actual command, timing, status and bounded output. A dirty checkout is not described by HEAD alone. For reproducible builds, materialize a declared snapshot in an isolated worktree and verify its tree before launch. Never overwrite a person's checkout. Record missing artifacts separately from successful process exit.

Reuse [client CAS resolution](../crates/kaijutsu-client/src/sftp.rs) and [server SFTP admission](../crates/kaijutsu-server/src/sftp.rs). The resolver fetches misses and verifies content locally. [Reverse shares](../crates/kaijutsu-client/src/share_server.rs) are session-scoped and read-only, not writable remote mounts. Verify authorized publication, cache isolation, pin lifetime and retrieval by a second client before promising durable output from an ephemeral host. A hash alone is not permission. No new blob transport.

## Process confinement, resource telemetry, and future priority tiers

Heavy host I/O and external command execution belong in `kaijutsu-kaishd`, not directly under the kernel process. Until all local execution moves behind a local `kaijutsu-kaishd`, both the kernel's embedded kaish runtime and `kaijutsu-kaishd` share the same confinement and telemetry crate.

Same-UID cgroups are **resource control for cooperative workloads**, not an adversarial security sandbox (`docs/instrument-design.md`). A process holding `exec` under the service's Unix account still shares that Unix trust boundary.

### Shared confinement crate and thin kaish seam

Place confinement and resource telemetry in a standalone workspace crate (`crates/kaijutsu-confinement`, shared by `kaijutsu-kernel` and `kaijutsu-kaishd`, with no kernel database or agent runtime dependencies). Keep `kaish-kernel` free of cgroup, systemd, and container logic:

- **Refuse in-place `exec` in embedded mode.** `kaish-kernel`'s `exec` builtin calls POSIX `execve` in place, which would replace the `kaijutsu-server` or `kaijutsu-kaishd` process image when `ExternalExec::Allow` is active. Add an explicit opt-in config knob on `kaish-kernel` (defaulting to standalone POSIX behavior) so embedded server and daemon shells refuse in-place `exec` loudly while leaving standalone `kaish` unchanged.
- **Single child-launch inventory.** Thread a minimal prepared child launch policy through `KernelConfig` → `ExecContext` → `SpawnContext` alongside `kill_children_on_parent_death`, and apply it across every child spawn path: `spawn::spawn_process` (native external commands, `spawn` builtin, and `WrappedTool` such as `python3`/`python`), `dispatch::try_external`, and `tools/builtin/env.rs` (routed through the shared child spawn path so `env VAR=1 cmd` cannot bypass confinement). Outside kaish, explicitly inventory stdio MCP spawns (`crates/kaijutsu-kernel/src/mcp/servers/external.rs::harden_child_command`) and record their placement decision (kept in `service/` for Wave 1 so `exec/` OOMs or resets cannot take down shared MCP servers; revisited if any MCP server becomes memory-heavy).
- **Direct cgroupfs v2 over heavy wrappers.** On Linux, implement cgroup v2 control and telemetry directly on `std::fs` and `rustix` (avoiding D-Bus or cgroup v1 dependencies, enabling fake-cgroupfs unit tests, and exposing `cgroup.kill`, `cgroup.events`, and `cpu.idle`).
- **Pre-exec migration semantics and admission bounds.** Open and validate the target `cgroup.procs` FD (`O_WRONLY | O_CLOEXEC`) in the parent before `fork`, retain it through spawn, and inside `pre_exec` use only audited async-signal-safe syscalls, fixed bytes (`b"0\n"`), and raw errno (no allocation, locks, logging, panic, or rich errors). Require a complete write (`n == 2`) and **fail the launch loudly** on any placement error. Migration in `pre_exec` runs before target user code (`execve`), not atomically at `fork`: Linux cgroup v2 `pids.max` rejects `fork`/`clone` inside the cgroup, not administrative migrations into `cgroup.procs`, so `exec/pids.max` bounds descendants *after* migration while incoming concurrent launches are bounded in software above migration. (Atomic birth-in-cgroup via `clone3(CLONE_INTO_CGROUP)` on Linux >= 5.7 can be evaluated later if hard launch-time PID admission is needed.)

### Delegated cgroup v2 layout and deployment contract

Delegation and memory isolation are deployment contracts, not automatic consequences of creating two directories. Start with a **flat** two-leaf layout for Wave 1:

```text
<exclusive-delegated-anchor>/   # empty of peers; subtree_control = +cpu +memory +io +pids
├── service/                    # server or daemon moves itself here before enabling controllers
│                               # cpu.weight=200, memory.low (best-effort reclaim protection)
└── exec/                       # shared leaf for kaish external children
                                # cpu.weight=50, memory.high (throttle), memory.max (< unit cap), pids.max
```

- **Anchor discovery and drain check.** Discover the cgroup v2 mount from `/proc/self/mountinfo` and current membership from `/proc/self/cgroup`. Verify the anchor is writable, has ancestor-enabled controllers, and contains **only** the current process before moving self into `service/` and enabling `cgroup.subtree_control`. Moving one PID does not move peer processes (for example, Podman `--init` leaves PID 1 in the container root, blocking `subtree_control`), already-spawned children, or already-charged memory. Never move unrelated tasks or rewrite manager-owned controls on the anchor itself. Handle `EEXIST` and prune stale empty leaves cleanly on restart.
- **Memory headroom.** Size `exec/memory.max` strictly **below** the unit's `MemoryMax` with explicit headroom (for example, `32G` under a `40G` unit) so `exec/` hits its own ceiling before an ancestor or global OOM can select `service/`. `service/memory.low` is best-effort reclaim protection, not hard reserved RAM; `memory.high` throttles and reclaims while `memory.max` is the ceiling.
- **Startup modes (`Auto` vs `Required`).** `Auto` (default) selects `CgroupV2` when a valid exclusive delegated anchor is present and degrades once at startup to `ProcessPriority` (logging and reporting the degraded mode explicitly). `Required` fails startup loudly if delegation or required controllers are absent. **`Auto` is startup-only:** once `CgroupV2` is active, a per-command placement failure always fails that launch rather than retrying unconfined.
- **Best-effort Unix fallback (`ProcessPriority`).** On macOS, non-delegated Linux terminals, and rootless containers without a writable delegated anchor, apply `setpriority` (`nice`, clamped `>= self_nice` so unprivileged processes never fail with `EPERM` trying to raise priority) and optional best-effort Linux `ioprio_set` (`ionice`) to new launches. Use `pgid` (+ `pidfd` on Linux; `pgid` only on macOS) for teardown. Running the kernel in a Linux VM with clients on macOS remains the recommended macOS deployment.

### Resource telemetry

Read OS-accounted cgroup v2 files from `service/` and `exec/` with minimal overhead:

- `cpu.stat` (`usage_usec`, `user_usec`, `system_usec`, `nr_throttled`, `throttled_usec`)
- `io.stat` (per-device `rbytes`, `wbytes`, `rios`, `wios`)
- `memory.current`, `memory.peak`, and `memory.events` (`high`, `max`, `oom`, `oom_kill`)
- `cpu.pressure`, `io.pressure`, and `memory.pressure` (PSI stall percentages)
- `pids.current`, `pids.peak`, and `cgroup.procs` (direct non-recursive task list)

Surface `service/` versus `exec/` counters in `kj system status` and OpenTelemetry metrics. On a shared `exec/` leaf, `memory.events:oom_kill` and peak counters are cgroup-scoped (not attributable to one concurrent command); pair them with child wait status rather than claiming per-command attribution in Wave 1.

### Deferred beyond Wave 1: priority tiers, per-job supervision, and sandboxes

Hold these out of Wave 1 until the flat delegated pilot is proved in production:

- **Character and context priority tiers (`idle` / `low` / `normal` / `high`).** Defer until tier precedence, provider-local ceilings, versioned live updates across `kaishd` reconnects, and rotation transfer semantics are specified. Note the exact Linux semantics when implemented: `cpu.weight` shares CPU only under contention (neither a cap nor a reservation); leaving `idle` must both clear `cpu.idle=0` and restore `cpu.weight`; `io.weight` requires `bfq` or `blk-iocost` and `io.weight=1` is not true I/O idle (`io.max` is device-scoped); and a branch cgroup (`exec/ctx-<id>/`) cannot simultaneously host direct tasks and child `job-<op-id>/` leaves.
- **Per-job sub-cgroups and Kaijutsu-owned job supervision.** A held FD does not prevent `rmdir`. Any future per-job leaf requires an owned generation/lease, closing admission and draining in-flight launches before `cgroup.kill` / `rmdir`, waiting on recursive `cgroup.events:populated=0`, and still reaping direct children via `waitpid`. Keep kaish's `JobManager` for intra-script pipelines while Kaijutsu's `ShellOperationRegistry` owns durable context-level operations (`ps`, `kj wait`).
- **Additional confinement backends.** Pluggable sandboxes (Landlock, seccomp, `bwrap`/userns, nested container delegation, macOS `sandbox-exec`) join behind the same crate once a second real driver exists to design against.

## Wave 1: Local delegated confinement pilot

Self-contained implementation spec for the first slice (directly resolves the shared-cgroup issue in `docs/issues.md` and lays the confinement crate for `kaijutsu-kaishd`).

### Scope and non-goals

- **In scope:** Flat `service/` + `exec/` cgroup v2 isolation on Linux (`Auto` and `Required` startup modes), best-effort `nice` fallback on Unix, software concurrency bound above `pre_exec` migration, explicit in-place `exec` refusal in embedded mode, unified `kaish-kernel` child launch helper (covering external commands, `spawn`, `env`, and wrapped tools), explicit stdio MCP inventory, `service/` vs `exec/` telemetry in `kj system status` and OpenTelemetry, systemd `Delegate=` unit updates, and 4-layer verification.
- **Out of scope for Wave 1:** `kaijutsu-kaishd` v2 wire protocol, character/context `--priority` DB/CLI tiers, per-context or per-job sub-cgroups, `JobManager` replacement, and rootless Podman inner-cgroup delegation (containers use `Auto` → `ProcessPriority` fallback in Wave 1).

### Shared interface contract (lock before fanning out)

- **`crates/kaijutsu-confinement`:**
  - `pub enum ConfinementMode { Auto, Required }`
  - `pub struct ExecLimits { pub service_cpu_weight: u16, pub service_memory_low_bytes: Option<u64>, pub exec_cpu_weight: u16, pub exec_memory_high_bytes: Option<u64>, pub exec_memory_max_bytes: Option<u64>, pub exec_pids_max: Option<u64>, pub exec_nice_delta: i32, pub max_concurrent_launches: usize }`
  - `pub struct ConfinementHandle` — created once at server startup (`ConfinementHandle::init(mode, limits)`), exposes `backend_status() -> BackendStatus`, `prepare_child() -> Result<PreparedChild>` (acquires concurrency permit, returns validated `exec/cgroup.procs` FD + clamped target `nice`), and `snapshot_telemetry() -> ConfinementTelemetry`.
  - `pub struct CgroupStats` — `cpu_usage_usec`, `cpu_throttled_usec`, `cpu_nr_throttled`, `memory_current`, `memory_peak`, `memory_oom_kills`, `io_rbytes`, `io_wbytes`, `pids_current`, `pids_peak`, `psi_cpu_some_avg10`, `psi_memory_some_avg10`, `psi_io_some_avg10`.
- **`kaish-kernel`:**
  - `KernelConfig::with_allow_in_place_exec(bool)` (default `true` for standalone `kaish`; Kaijutsu sets `false`).
  - `pub struct ChildLaunchPolicy { #[cfg(target_os = "linux")] pub cgroup_procs_fd: Option<Arc<OwnedFd>>, #[cfg(unix)] pub nice: Option<i32> }` on `KernelConfig` → `ExecContext` → `SpawnContext`, applied in one audited `pre_exec` helper.

### Parallel tracks

1. **Track A — `crates/kaijutsu-confinement` (new standalone crate):**
   - Implement `/proc/self/mountinfo` + `/proc/self/cgroup` anchor discovery, exclusive-drain verification, `service/` + `exec/` creation, self-migration, `subtree_control` activation, optional controller probing, restart cleanup (`EEXIST` / empty leaf pruning), `Auto` vs `Required` handling, software concurrency semaphore (`max_concurrent_launches`), clamped `nice` fallback (`>= self_nice`), and cgroup v2 stat + PSI parsers.
   - Unit tests against a `TempDir` fake cgroupfs covering path parsing, anchor drain refusal (non-empty peers), controller ordering, limit formatting, stat/PSI parsing, `Auto` degradation, and `Required` fail-loud.
   - Linux delegated-scope integration tests (gated on running in a writable delegated scope, runnable via `systemd-run --user --scope -p Delegate=yes -- cargo test -p kaijutsu-confinement -- --ignored`): real `cgroup.procs` write, full PID budget / concurrency cap, deleted-target fail-loud, real `cpu.stat` / `memory.peak` readback, and OOM containment (`exec/memory.max=16M`, `memory.swap.max=0` when present, 64 MiB child OOM-killed while parent in `service/` survives).
2. **Track B — `tobert/kaish` (`kaish-kernel`):**
   - Add `with_allow_in_place_exec(false)` refusal in `tools/builtin/exec.rs` (standalone default stays `true`).
   - Add `ChildLaunchPolicy` on `KernelConfig` → `ExecContext` → `SpawnContext` and one audited async-signal-safe `pre_exec` helper (`write` full `b"0\n"` with raw errno check + `setpriority`).
   - Wire across `spawn::spawn_process`, `dispatch::try_external`, and route `tools/builtin/env.rs::execute_with_env` through `spawn_process` (closing the `env` bypass).
   - Tests: in-place `exec` refusal returns an error without replacing the test process; `env` and wrapped commands inherit the same launch policy; placement error fails launch loudly without unconfined retry.
3. **Track C — Kaijutsu wiring, telemetry, and ops (`kaijutsu-kernel`, `kaijutsu-server`, `kaijutsu-telemetry`, `contrib/`):**
   - Initialize `ConfinementHandle` early in `kaijutsu-server` startup (before spawning Tokio worker tasks or MCP helpers) from CLI/env config (`--confinement auto|required`, `--exec-memory-max`, `--exec-cpu-weight`, etc.) and attach to `Kernel`.
   - Wire `ChildLaunchPolicy` + `with_allow_in_place_exec(false)` in `crates/kaijutsu-kernel/src/runtime/embedded_kaish.rs::with_identity_mode`.
   - Audit `crates/kaijutsu-kernel/src/mcp/servers/external.rs::harden_child_command` and document in code why stdio MCP servers remain in `service/` for Wave 1.
   - Expose `backend_status` and `service/` vs `exec/` stats in `kj system status` and add OTel gauges in `kaijutsu-telemetry`.
   - Add `Delegate=cpu io memory pids` (and documented `MemoryMax` headroom guidance) to `contrib/kaijutsu-server.service` and `contrib/install-systemd.sh`.

### Wave 1 exit gates

- `exec /bin/true` inside an `ExternalExec::Allow` `EmbeddedKaish` returns a clear refusal and leaves the test kernel responsive.
- Under `systemd-run --user --scope -p Delegate=yes`:
  - `cat /proc/self/cgroup`, `env cat /proc/self/cgroup`, and wrapped `python3` run via `EmbeddedKaish` all report membership in `.../exec` while the server sits in `.../service`.
  - A 64 MiB allocator under `exec/memory.max=16M` is OOM-killed (`memory.events:oom_kill >= 1`) while the parent test kernel stays healthy.
  - A deleted or unwritable `exec/cgroup.procs` fails the command launch loudly rather than falling back unconfined.
- Outside delegation (and on macOS): `Auto` selects `ProcessPriority` (logged once, visible in `kj system status`, child inherits clamped `nice`), and `Required` fails startup loudly.
- Separate smoke check in rootless Podman (`contrib/agent-dev/kaijutsu-dev@.container`) confirms clean `Auto` degradation without startup errors when `--init` occupies the container cgroup root.

## Wave 2: Cap'n Proto v2 subsystem and read-only kaish inspection

Self-contained implementation spec for Stage 2a: replace the Stage 1 JSON-lines probe channel with a dedicated `kaishd.capnp` Cap'n Proto RPC protocol on `kaijutsu-kaishd`, implement the in-memory `boot_id`/`conn_seq` lifecycle, and move bound contexts from three hardcoded probe strings to full read-only kaish inspection.

### Scope and non-goals

- **In scope:** Standalone `kaishd.capnp` over `SSH_KAISHD_SUBSYSTEM` (clean cutover from Stage 1 JSON-lines), `KaishdHost` / `KaishdProvider` / `KaishdSession` capabilities, `boot_id` + `conn_seq` + server `attach_id` teardown discipline, bidirectional 5 s / 15 s `ping` keepalives with `auth.db` revocation checks, bounce displacement + `queryStatus`/`awaitOp` recovery, crash live-probe split-brain guard (CAS on `probed_attach_id`), bounded in-memory op table + recently-finished cache detached from RPC `Promise` drops, fixed `max_concurrent_ops` fail-fast `Busy`, best-effort `cancel` + `CancelOnDrop`, embedded kaibo-style read-only `kaish-kernel` (`ExternalExec::Deny`, `with_allow_in_place_exec(false)`) with `kaish-tools-git` (`GitConfig::read_only()`, gated by `--deny-git`), `ConfinedWorkspaceBackend` over Linux `openat2` + confined `cd` + locked `/v/blobs`, `kaijutsu-confinement` status reporting in `kaijutsu-kaishd`, parsed `plan_program` AST shell routing in `kaijutsu-kernel` (with hostless `kj` dispatch inside `ShellServer`), workspace-relative `rel_cwd` stored on `context_execution`, and full `ShellEnvelope` + `stdin` + output cap fidelity.
- **Read-only authority model (kaibo-style, no `exec`):** A `Profile::ReadOnly` provider has **no system commands** (`ExternalExec::Deny`) — only in-process read-only kaish builtins and safe embedded tools (`kaish-tools-git` read-only now; `kaish-tools-curl` is an example of a similar future embedded tool). Tool descriptions and refusals state this explicitly. Because a `Profile::ReadOnly` provider cannot run host binaries or mutate disk, read-only workspace inspection does **not** require `Capability::Exec` (reserving `exec` for Wave 3 `Profile::Exec`). Both `builtin.shell_readonly` and `builtin.shell` (when bound to a `Profile::ReadOnly` provider) are exposed with an honest bound-workspace description (no `/v/cas` `sed` hint; `run_in_background: true` refused cleanly). Explicit `deny`/`ask` rules in `gate.toml` and learned ledger rules still fire, while uncovered read-only workspace builtins do not trigger `Escalate`→`Deny` (avoiding any expansion of `[global].allow` in `gate.toml`). Standalone `kj` commands still go through the full `gate.toml` and ledger policy unchanged.
- **Out of scope for Wave 2 (deferred to Wave 3 / Stage 2b):** Durable remote background receipts in `ShellOperationRegistry` (`run_in_background: true`, `kj wait --operation`), writable and build profiles (`Profile::Exec`, `ExternalExec::Allow`, requiring `Capability::Exec` and operator-configured confinement), restricted allowlisted command profiles (e.g., kaish configured commands exposing only `cargo build` without general exec — deferred until profile and isolation semantics are settled), approval-resume replay to bound contexts, typed host-local file read/edit RPCs (`fileRead`/`fileEdit`), live output streaming (`OutputSink`), friendly provider labels (`--execution 'build/linux'`), fork/rotation binding transfer, and CAS artifact transfer. `kaishd.capnp` is structured so all of these add methods or fields via normal Cap'n Proto evolution without replacing the transport again.

### Shared interface contract (lock before fanning out)

- **Standalone schema (`kaishd.capnp` at workspace root):**
  - Never folded into `kaijutsu.capnp` and never served on `kaijutsu-rpc`.
  - Both ends construct `capnp_rpc::twoparty::VatNetwork` with explicit `ReaderOptions` (`traversal_limit_in_words` sized to at least `2 * max_payload + framing`, tight `nesting_limit`), enforce explicit stdout/stderr/data byte caps before encoding, cap `queryStatus` batch sizes so replies cannot exceed `traversal_limit_in_words`, and handle `capnp::NotInSchema` gracefully on enum reads for forward compatibility.
  - **Bootstrap and capabilities:**
    - `interface KaishdHost` (server bootstrap; latched to at most one `register` call per SSH channel):
      - `register @0 (hello :Hello, provider :KaishdProvider) -> (session :KaishdSession);`
    - `interface KaishdProvider` (daemon capability, called by kernel):
      - `ping @0 () -> ();`
      - `runKaish @1 (req :RunKaishRequest) -> (res :RunKaishReply);`
      - `queryStatus @2 (opIds :List(Text)) -> (statuses :List(OpStatus));`
      - `cancel @3 (opId :Text) -> (cancelled :Bool);`
      - `awaitOp @4 (opId :Text) -> (status :OpStatus);`
    - `interface KaishdSession` (server handle returned to daemon):
      - `ping @0 () -> ();`
  - **Core structs:**
    - `Hello`: `protocolVersion :UInt32` (`2`), `provider :Text` (enrolled key fingerprint, verified against the authenticated SSH key), `workspace :Text`, `workspaceRoot :Text` (canonical display root so `pwd`, `[cwd now ...]`, and `kj context info` agree), `generation :Text`, `bootId :Data` (16-byte random UUIDv4 minted once at daemon startup), `connSeq :UInt64` (monotonic per dial), `profile :Profile` (`readOnly` | `exec`), `maxConcurrentOps :UInt32`, `confinementBackend :Text`.
    - `RunKaishRequest`: `opId :Text`, `workspace :Text`, `generation :Text`, `cwd :Text` (workspace-relative path; empty string means workspace root), `program :Text`, `stdin :union { none :Void; bytes :Data; }`, `env :List(EnvVar)` (`name :Text`, `value :Text`), `timeoutMs :UInt64`, `outputLimitBytes :UInt32`, `readOnly :Bool`, `background :Bool` (reserved; Wave 2 refuses `true`).
    - `RunKaishReply`: union of `completed :RunOutcome` and `rejected :Reject` (`reason :RejectReason` in `{busy, policyDenied, workspaceMismatch, invalidCwd, invalidProgram}`, `message :Text`). Pre-execution refusals map to `ShellStatus::Rejected` ("nothing ran").
    - `RunOutcome`: `exitCode :Int32` (using kaish `original_code.unwrap_or(code)` on output spill), `termination :Termination` (`normal` | `timedOut` | `canceled` — preserving partial `stdout`/`stderr` on timeout or cancellation instead of conflating with `Rejected`), `stdout :Data`, `stderr :Data`, `dataJson :Text` (cleared when `truncated`), `contentType :Text`, `cwd :Text` (updated workspace-relative path), `truncated :Bool`, `durationUs :UInt64`, `sourceHead :Text` (optional HEAD OID when available).
    - `OpStatus`: `opId :Text`, union of `running :Void`, `completed :RunOutcome`, `rejected :Reject`, `unknown :Void`. Post-dispatch disconnect or new-`boot_id` `unknown` maps to `ShellStatus::StreamClosed`.
- **Rust `Send` / `!Send` boundary:**
  - `kaijutsu-kernel::execution::Registry` speaks plain `Send` Rust types (`RunKaishRequest`, `RunKaishReply`, `OpStatus`, `ProviderAttachment`) over `tokio::sync::mpsc` / `oneshot` channels and has no `capnp` dependency.
  - The `!Send` `capnp-rpc` `LocalSet` bridge lives strictly inside `crates/kaijutsu-server/src/kaishd.rs` (spawned via `spawn_kaish_thread` to satisfy stack tests) and `crates/kaijutsu-kaishd`.
  - Per-connection `attach_id` guards teardown (matching `AudioNodeRegistry::detach_attachment`), same-`boot_id` displacement requires `new.conn_seq > current.conn_seq`, different-`boot_id` displacement after a failed `ping` CAS-checks `current.attach_id == probed_attach_id`, and `auth.db` role + owner are re-checked both before every dispatch and on server keepalive ticks.

### Parallel tracks

1. **Track A — `kaishd.capnp`, kernel `execution::Registry`, and server subsystem (`kaijutsu-types`, `kaijutsu-kernel`, `kaijutsu-server`):**
   - Author `kaishd.capnp` and wire `build.rs` compilation in `kaijutsu-server` and `kaijutsu-kaishd` (replacing Stage 1 JSON-lines wire structs with shared Rust DTOs in `kaijutsu-types`).
   - Upgrade `crates/kaijutsu-kernel/src/execution/provider.rs` with `attach_id`, `(fingerprint, boot_id, conn_seq, profile, workspace_root)` attachment state, strict `conn_seq` bounce displacement + `queryStatus`/`awaitOp` recovery (holding foreground callers across same-`boot_id` bounce replacement), different-`boot_id` live-probe (`ping`) split-brain guard with `probed_attach_id` CAS, in-flight op tracking, `CancelOnDrop` RAII guard, and `cancel` dispatch.
   - Replace the JSON-lines loop in `crates/kaijutsu-server/src/kaishd.rs` with a `LocalSet` `twoparty::VatNetwork` (with explicit `ReaderOptions` and one-shot `register` latch) serving `KaishdHost` on `SSH_KAISHD_SUBSYSTEM`, running 5 s / 15 s bidirectional `ping` keepalives, re-checking `auth.db` before every `runKaish` dispatch and on keepalive ticks, and tearing down strictly by `attach_id`.
2. **Track B — `kaijutsu-kaishd` daemon runtime (`crates/kaijutsu-kaishd`):**
   - Switch to `kaishd.capnp` (`KaishdProvider` implementation + `KaishdSession` keepalive loop) and add a reconnect loop that keeps the same `boot_id` and increments `conn_seq` on transport drop while exiting cleanly (status 0) on explicit auth/subsystem rejection or signal. Update `audit.rs` to accept both 32-hex and 36-char UUIDv7 `opId`s.
   - Implement `ConfinedWorkspaceBackend` (`kaish_kernel::KernelBackend`) directly over `kaijutsu-kaishd`'s Linux `openat2` dirfd (`ResolveFlags::BENEATH | NO_SYMLINKS | NO_XDEV`) rather than `kaish_vfs::LocalFs`. Lock or unmount writable `/v/blobs` and `/v/jobs`, set `HOME` to the workspace root, register a confined `cd` tool override and read-only denied builtins (`vi`, `edit`, `kill`, `bg`, `fg`, etc.) so `cd /`, `cd /v`, `cd /dev`, symlinks, and writes all fail closed mid-script.
   - Embed `kaish-kernel` (`ExternalExec::Deny`, `with_allow_in_place_exec(false)`) plus `kaish-tools-git` (`GitConfig::read_only()`, omitted when `--deny-git` is set; note `gix` reads `.git` via ceilinged `std::fs` when Git is enabled). Run each op on a worker thread with `kaish_kernel::RECOMMENDED_STACK_SIZE` (16 MiB) detached from the `capnp-rpc` `LocalSet` and `Promise` drop lifecycle, backed by the bounded in-memory op table (`max_concurrent_ops` fail-fast `Busy`, cancellation tokens, cloneable watch/oneshot handles for `awaitOp`, and a bounded FIFO recently-finished cache for bounce pickup).
   - Wire `kaijutsu-confinement` (`Auto`/`Required` startup flags, reported in `Hello.confinementBackend`; read-only profile starts cleanly even without cgroup delegation).
3. **Track C — AST shell routing, per-context remote `cwd`, broker/gate rules, and end-to-end verification (`kaijutsu-kernel`, `kaijutsu-server/tests/kaishd.rs`):**
   - Store workspace-relative `rel_cwd` on `context_execution` (leaving `context_shell.cwd`'s absolute-path invariant untouched); discard `cwd` changes on `shell_readonly`; surface `workspace_root` + `rel_cwd` in `kj context info`.
   - Update `Broker::list_visible_tools` and `Broker::call_tool_inner` / `evaluate_phase_body` for the kaibo-style `Profile::ReadOnly` authority contract (expose `builtin.shell_readonly` and `builtin.shell` with an honest bound-workspace description; no `Capability::Exec` required for `Profile::ReadOnly`; honor explicit `deny`/`ask` rules without escalating uncovered read-only builtins).
   - Replace Stage 1's 3-string `BoundCommand::parse` by routing inside `ShellServer` using `kaish_kernel::ast::plan::plan_program`:
     - Standalone kernel-native `kj` programs dispatch directly through `KjDispatcher` inside `ShellServer` (preserving `kj yield` and `kj drift` `ShellOrigin` while refusing redirects, heredocs, and host-path `--out` flags so nothing can write to the kernel host; works even while the provider is disconnected).
     - Whole workspace programs (including commandless variable setup chained with workspace commands, e.g. `X=src; find "$X"`) route remotely via `kernel.execution().run_kaish(...)`, preserving `stdin`, `ShellEnvelope` (`stdout`, `stderr`, `exit_code`, `data`, truncation, `StreamClosed` on post-dispatch `Unknown`), and per-context `rel_cwd`.
     - Mixed programs (including nested command substitutions combining `kj` and workspace commands) are rejected before any side effects with an explicit hint telling the caller how to split them.
   - Update and expand `crates/kaijutsu-server/tests/kaishd.rs` to cover every Wave 2 exit gate with both in-process mock `KaishdProvider` clients and the real `kaijutsu-kaishd` loopback binary (using `git info` / `git log -n 1 --json` for `kaish-tools-git`).

### Wave 2 exit gates

- **Subsystem and identity isolation:** `KeyRole::Kaishd` is refused on `kaijutsu-rpc`, `sftp`, and `share`; `User`/`Agent` keys are refused on `kaijutsu-kaishd`; a `Hello` claiming another key's fingerprint or a second `register` on the same channel is refused; revoking a provider key in `auth.db` terminates both active and idle sessions (on dispatch or keepalive tick) and `kaishd` exits cleanly with status 0.
- **Kaibo-style read-only inspection & confinement:** `pwd`, `cat`, `grep`, `find`, `glob`, `jq`, `git info`, `git log -n 1 --json`, pipelines, `stdin`, and `cd subdir && pwd` run remotely on a `Profile::ReadOnly` provider **without** `Capability::Exec` and without modifying `[global].allow` in `gate.toml`; `--deny-git` omits/refuses `git`; two bound contexts on the same provider keep independent `rel_cwd`s (`shell_readonly` discards `cwd` changes); path escapes (`cd /`, `cd /v`, `cd /dev`, `cat /etc/passwd`, symlinks outside root) and writes (`echo x > file`, `echo x > /v/blobs/y`) fail closed with zero local fallback.
- **AST routing & kernel-host write barrier:** Standalone `kj context info .` and `kj yield` succeed locally even while the provider is offline; `kj context info . > /tmp/pwn` and host-path `--out` flags are refused on bound contexts; whole workspace pipelines route remotely; mixed programs (`pwd; kj context list`, `kj context info $(cat .kaishd-sentinel)`) are refused before any effects with a clear split hint.
- **Network bounce vs crash vs split-brain:**
  - Reconnect with the same `(fingerprint, boot_id)` and higher `conn_seq` displaces the old socket without evicting the newer `attach_id` on old-socket teardown; an in-flight op survives the socket drop and completes via `awaitOp` / `queryStatus` without re-execution.
  - Reconnect with a new `boot_id` after the old connection stops answering `ping` displaces the dead peer (via `probed_attach_id` CAS) and reports prior in-flight ops as `ShellStatus::StreamClosed` (`Unknown`, never re-running them).
  - Reconnect with a new `boot_id` while the old `boot_id` still answers `ping` refuses the newcomer loudly.
- **Saturation, cancellation, and partial output:** Exceeding `max_concurrent_ops` returns `Rejected(Busy)` (`ShellStatus::Rejected`); `cancel(opId)` and `CancelOnDrop` abort an active op cleanly and return `RunOutcome` (`termination: canceled`) with partial output; timeouts return `RunOutcome` (`termination: timedOut`) with partial output; a peer that stops answering `ping` is detached within the dead-peer timeout.

## Trial sequence after the fixed probes

Expand inspection first: use the existing kaish reader, search and structured pipelines against a disposable checkout. Verify line anchors, bounded output, path confinement, and no local fallback. Compare the same tasks with and without separate read/edit tools on opt-in contexts; do not remove those tools globally. Measure round trips, stale edits, retries and whether the worker can recover without a second tool.

A build is a distinct permission, not a read. Cargo runs build scripts and procedural macros; even an offline build can execute repository code. Start with a pinned, isolated checkout, private writable target and scratch directories, no inherited secrets, bounded resources and a reviewed offline build profile. Keep general Python execution out of the inspection profile. Offer Python in an isolated development profile for analysis and scripting, with the same filesystem, process and network restrictions as other executable code.

Only then try kaish edits in an isolated worktree: read an anchor, change the file concurrently, prove the stale edit refuses, re-read, apply the intended edit, verify the diff and discard the worktree. Keep an explicit way back to the existing tool set.

## Delivery order and exit tests

1. **Prove placement (Stage 1, shipped).** Enroll a test provider over SSH, bind one test context to one existing checkout and run `pwd` plus a read-only Git query. Put different sentinel files at the same path on both machines. Check the remote value, reject an ungranted caller, disconnect and prove there is no local fallback. Keep ordinary contexts unchanged.
2. **Prove local confinement pilot (Wave 1, shipped).** Ship `kaijutsu-confinement` (`service/` + `exec/`), embedded in-place `exec` refusal, unified `kaish-kernel` launch policy, and telemetry on the local kernel (fixes `docs/issues.md` shared-cgroup exposure before admitting builds).
3. **Prove Cap'n Proto v2 subsystem and read-only inspection (Wave 2 / Stage 2a, shipped).** Move `kaijutsu-kaishd` onto standalone `kaishd.capnp` over `SSH_KAISHD_SUBSYSTEM` with `boot_id`/`conn_seq`/`attach_id`, keepalives, bounce/crash/split-brain handling, in-daemon read-only `kaish-kernel`, and parsed AST routing in `kaijutsu-kernel`.
4. **Prove durable remote work, builds, edits, and artifacts (Wave 3 / Stage 2b, core shipped).** Wire durable remote operations into `ShellOperationRegistry` (`run_in_background`, `kj wait --operation`, bounce reconciliation, crash `StreamClosed` settlement), require operator-configured confinement before admitting `Profile::Exec` (`ExternalExec::Allow`) builds, add typed anchored file read/edit/write RPCs and friendly provider labels; CAS artifact transfer from ephemeral providers remains next.
5. **Prove local parity.** Run the same fixtures against a local daemon and a remote one. Audit remaining native execution, host mounts, Python and stdio MCP paths. Disable direct host execution for a test kernel and prove the supported workflows still work before switching defaults.
6. **Broaden availability.** Add constrained interactive and disposable profiles, deferred character/context priority tiers once precedence and reconnect semantics are settled, and per-job supervision. Test laptop sleep, local resource veto, key expiry and destruction of a provider with outstanding work. Keep slow admission and polling off the beat path.

The portability checkpoint is a kernel that can coordinate agents without spawning a native process. That helps a future WASI core; it does not solve SQLite, networking, TLS, clocks or runtime portability. Keep those separate from this first delivery.
