# kaijutsu-kaishd: bind a context to an execution environment

Stage 1 (read-only probes) is implemented; everything beyond "Stage 1 implementation boundary" is a design draft. Proposed examples show target syntax, not commands to run today.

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

Stage 1 uses the authenticated SSH connection, a dedicated `Kaishd` key role, and the `kaijutsu-kaishd` SSH subsystem with bounded JSON-lines frames. Beyond Stage 1, extend that authenticated channel with a narrow provider command feed (reusing the client callback pattern and Cap'n Proto machinery where structured streaming fits). The `Kaishd` role may register its environment, receive admitted requests and report their outcomes; it is not a person's key or a general kernel login. Enforce that distinction at session and channel admission, not just in the role parser. Administration stays in `kj`. Negotiate versions and capabilities before advertising availability.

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

## Trial sequence after the fixed probes

Expand inspection first: use the existing kaish reader, search and structured pipelines against a disposable checkout. Verify line anchors, bounded output, path confinement, and no local fallback. Compare the same tasks with and without separate read/edit tools on opt-in contexts; do not remove those tools globally. Measure round trips, stale edits, retries and whether the worker can recover without a second tool.

A build is a distinct permission, not a read. Cargo runs build scripts and procedural macros; even an offline build can execute repository code. Start with a pinned, isolated checkout, private writable target and scratch directories, no inherited secrets, bounded resources and a reviewed offline build profile. Keep general Python execution out of the inspection profile. Offer Python in an isolated development profile for analysis and scripting, with the same filesystem, process and network restrictions as other executable code.

Only then try kaish edits in an isolated worktree: read an anchor, change the file concurrently, prove the stale edit refuses, re-read, apply the intended edit, verify the diff and discard the worktree. Keep an explicit way back to the existing tool set.

## Delivery order and exit tests

1. **Prove placement (Stage 1, shipped).** Enroll a test provider over SSH, bind one test context to one existing checkout and run `pwd` plus a read-only Git query. Put different sentinel files at the same path on both machines. Check the remote value, reject an ungranted caller, disconnect and prove there is no local fallback. Keep ordinary contexts unchanged.
2. **Prove local confinement pilot (Wave 1).** Ship `kaijutsu-confinement` (`service/` + `exec/`), embedded in-place `exec` refusal, unified `kaish-kernel` launch policy, and telemetry on the local kernel (fixes `docs/issues.md` shared-cgroup exposure before admitting builds).
3. **Prove useful work with confinement (Stage 2a/2b).** Expand `kaijutsu-kaishd` with the in-memory `boot_id`/`conn_seq` multiplexed wire protocol and the shared confinement crate. Start with read-only inspection (no cgroup prerequisite), then require operator-configured resource controls before admitting builds. Read, edit and test an isolated checkout; reject a stale anchor; run a background build, bounce the network (same `boot_id`), reconcile without relaunch, and crash-restart (new `boot_id`) to prove fail-fast `Unknown` reporting. Fetch an artifact after removing the provider.
4. **Prove local parity.** Run the same fixtures against a local daemon and a remote one. Audit remaining native execution, host mounts, Python and stdio MCP paths. Disable direct host execution for a test kernel and prove the supported workflows still work before switching defaults.
5. **Broaden availability.** Add constrained interactive and disposable profiles, deferred character/context priority tiers once precedence and reconnect semantics are settled, and per-job supervision. Test laptop sleep, local resource veto, key expiry and destruction of a provider with outstanding work. Keep slow admission and polling off the beat path.

The portability checkpoint is a kernel that can coordinate agents without spawning a native process. That helps a future WASI core; it does not solve SQLite, networking, TLS, clocks or runtime portability. Keep those separate from this first delivery.
