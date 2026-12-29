# kaijutsu-kaishd: bind a context to an execution environment

**A context works in one place by default.** Give a context an enrolled
`kaijutsu-kaishd` provider (`--execution '<label-or-fingerprint>' --workspace '<name>'`)
and its `pwd`, reads, edits, searches, builds, and background operations run in
that checkout with no SSH commands or local fallback on disconnect.

Status: built (`kaishd.capnp`, `crates/kaijutsu-kaishd/`,
`crates/kaijutsu-confinement/`). Unbuilt: a caller for artifact staging,
priority tiers, per-job sub-cgroups, and pluggable sandboxes
([issues.md](issues.md)).

## Ownership and binding

| Owner | Responsibilities |
|---|---|
| Kernel | Characters, inference placement, context lifecycle, `kj`, RC, virtual objects, effective authority, approvals, durable receipts (`ShellOperationRegistry`) |
| `kaijutsu-kaishd` | Local kaish runtime, workspace roots, host policy, native tools, bounded in-memory op table, process confinement |
| `kaijutsu-audiod` | Independent real-time audio/MIDI daemon (never runs shells or transfers on the audio thread) |

- Binding stores the stable provider identity, workspace identity, binding
  generation, and workspace-relative `rel_cwd` on `context_execution`, resolved
  by exact fingerprint or unique friendly label (`execution/provider.rs`).
- Separate from inference placement ([contexts.md](contexts.md)). No implicit
  fallback to the kernel host after restart, disconnect, revocation, or invalid
  cwd.
- `ShellServer` routes via parsed `plan_program` AST: standalone `kj` commands
  run locally in the kernel (blocking redirects, heredocs, and host-path
  `--out` flags); whole workspace programs run remotely via `runKaish`; mixed
  programs (including substitutions combining `kj` and workspace commands)
  refuse before any side effects with a split hint.

## Protocol & disconnect discipline (`kaishd.capnp`)

`kaijutsu-kaishd` speaks its own Cap'n Proto schema (`kaishd.capnp`) over the
`kaijutsu-kaishd` SSH subsystem using dedicated `KeyRole::Kaishd` keys, which
may open no other subsystem:

- **Capabilities:** `KaishdHost.register` (one-shot latch) returns
  `KaishdSession`; daemon exposes `KaishdProvider` (`ping`, `runKaish`,
  `queryStatus`, `cancel`, `awaitOp`, `fileRead`, `fileEdit`, `fileWrite`,
  `readArtifact`). Both ends enforce explicit `ReaderOptions` and byte caps.
  `readArtifact` with `Registry::stage_remote_artifact` pulls build and render
  outputs into the kernel CAS in bounded chunks (256 KiB per chunk, 16 MiB
  total) without giving `kaijutsu-kaishd` filesystem access to the kernel's
  data directory. No production path calls it yet ([artifacts.md](artifacts.md)).
- **Profiles:** `Profile::ReadOnly` runs embedded `kaish-kernel` with
  `ExternalExec::Deny` (plus read-only `kaish-tools-git` unless `--deny-git`),
  requiring no `Capability::Exec`. `Profile::Exec` enables `ExternalExec::Allow`
  and requires operator-configured confinement plus `Capability::Exec`. Both
  disable in-place POSIX `exec` (`with_allow_in_place_exec(false)`).
- **Boot & connection identity:** Each daemon process mints a random `boot_id`
  and increments `conn_seq` per dial; each connection gets a server `attach_id`
  so stale teardowns never evict newer sessions. Keepalives run 5 s / 15 s and
  re-check `auth.db`.
  - Same `boot_id`, higher `conn_seq`: displaces stale socket and reconciles
    in-flight ops via `queryStatus`/`awaitOp` without re-execution.
  - Different `boot_id`: probes old peer with `ping`; dead peer is displaced
    (CAS on `attach_id`) and old in-flight ops become `Unknown` (`StreamClosed`);
    live old peer refuses the newcomer loudly (no split-brain).
- **Fail fast:** Fixed `max_concurrent_ops` returns `Rejected(Busy)`. File
  operations use typed anchored RPCs over the mount table below.

## Mounts

The daemon shows a context a table of host directories, each at its own path
with links resolved:

| Option | Access |
|---|---|
| `--root '<dir>'` | Read-write. Commands start here and `cd` stays here |
| `--rw '<dir>'` | Read-write |
| `--ro '<dir>'` | Read-only |
| `--hide '<path>'` | Refused, for a file or directory inside a mount |

- The longest mount covering a path decides. A path no mount covers does not
  exist. A hidden path keeps its name in listings. With `--root` alone, only the workspace is visible.
- Shell commands and the typed file calls share the table (`mounts.rs`, on
  kaish's `VfsRouter`). `--profile read-only` and read-only calls make every
  mount read-only.
- Each mount opens files with Linux `openat2`
  (`BENEATH | NO_SYMLINKS | NO_XDEV`). A read follows a symlink by looking its
  target up in the table again. A write through a symlink is refused.
- A mount covers one filesystem. `--ro /` shows neither `/proc` nor a separately
  mounted `/home`. Mount the parts of a home that a context needs instead of
  the whole home with a list of secrets to hide.
- A directory that holds a mount cannot be moved or deleted. There is no trash:
  it would move files by host path, around the table.
- Startup refuses a mount that shows a guarded path unless `--hide` covers it.
- **Mounts govern kaish, not the programs it starts.** `cargo` or `python` under
  `--profile exec` sees what the daemon's account can see. The built-in
  read-only `git` reads a repository directly, so `--hide` does not cover a
  file committed to, or tracked in, a visible repository.

## Process confinement (`kaijutsu-confinement`)

Both `kaijutsu-kernel` and `kaijutsu-kaishd` share `crates/kaijutsu-confinement`
(same-UID cgroups are cooperative resource control, not adversarial sandboxing;
see [rings.md](rings.md)):

```text
<exclusive-delegated-anchor>/   # subtree_control = +cpu +memory +io +pids
├── service/                    # server/daemon + stdio MCP servers (cpu.weight=200, memory.low)
└── exec/                       # kaish external children (cpu.weight=50, memory.high, memory.max < unit cap, pids.max)
```

- `Auto` (default) selects `CgroupV2` when an exclusive writable delegated
  anchor exists, else degrades once at startup to `ProcessPriority` (clamped
  `nice` + optional `ioprio_set`); `Required` fails startup loudly.
- `--profile exec` defaults to `ConfinementMode::Required` and should run
  under `contrib/kaijutsu-kaishd@.service` with a dedicated `kaijutsu-work`
  Unix account separate from `kaijutsu-server`. Pass
  `--kernel-data-dir '<path>'`, `--kernel-config-dir '<path>'`,
  `--auth-db '<path>'`, and `--host-key '<path>'` (plus repeatable
  `--forbid-path '<path>'`) so startup verifies those paths are absent of
  symlinks, owned by a different Unix UID, and unreadable (`kernel.db`,
  `auth.db`, `host_key`, `config-writes.toml`, `mcp.toml`, and
  `rc/*/authority.toml`). Startup also probes workspace writability for
  `--profile exec`.
- A daemon may share the kernel's account when its operator accepts that
  commands can then read and write kernel state. Run it as a user unit with
  `Delegate=cpu io memory pids` and `--confinement required`, and omit the
  guarded-path options: the UID and readability checks run only for the paths
  they name.
- Commands get the workspace root as `HOME`. A toolchain kept in the account's
  real home needs its location in the context's variables, for example
  `--env RUSTUP_HOME='<path>' --env CARGO_HOME='<path>'` on `kj context create`.
- Once `CgroupV2` is active, any per-command `cgroup.procs` write failure fails
  that launch loudly rather than running unconfined.
- `service/` vs. `exec/` stats and PSI stall percentages surface in
  `kj system status` and OpenTelemetry metrics.
