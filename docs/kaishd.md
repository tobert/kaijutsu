# kaijutsu-kaishd: bind a context to an execution environment

`kj context create 'coder-sol' --workspace 'kaijutsu'` places a direct worker
in a project. The project can name a checkout on an enrolled `kaijutsu-kaishd`
provider. Files and workspace programs go to that provider. If it disconnects,
they fail rather than switching to a local checkout.

Status: built (`kaishd.capnp`, `crates/kaijutsu-kaishd/`,
`crates/kaijutsu-confinement/`). Unbuilt: a caller for artifact staging,
priority tiers, per-job sub-cgroups, and pluggable sandboxes
([issues.md](issues.md)).

## Place a worker in a project

From a supervisor with permission to place both workers:

```sh
kj workspace list
kj workspace show 'kaijutsu'
kj context create 'coder-sol' --workspace 'kaijutsu'
kj context create 'reviewer' --workspace 'kaijutsu'
kj context info 'coder-sol'
```

Use the label returned by `create` if the character's name was already taken.
`show` reports **your** access and the provider status. `context info` reports
**the worker's** access, the export profile and current directory. A provider
can be `available` or `unavailable`. A `board_only` project has no provider,
local directory or file tools. Its workers can use standalone `kj` commands.
Project membership does not grant access to boards or conversations.

At turn start, `<situation>` names the project, the worker's access and the
provider status. An online provider supplies the absolute `cwd`. Offline, the
prompt keeps only the last export-relative `rel_cwd`. It does not include
project environment values. Revoking use removes the entry on the next turn.

The two workers start in the same directory but keep separate working
directories. A foreground `cd` in `shell` moves just that worker. Background
commands and `shell_readonly` do not save directory changes. The starting
directory is **not** an access boundary: the workers can see other paths on
the same export. See [Mounts](#mounts).

An `exec` profile does not give every member native execution. On that
profile the shipped reviewer uses `read` for files and `shell` for standalone
`kj` commands. A worker separately granted `shell_readonly` can use it for
read-only kaish programs. Read `AGENTS.md` with the provider's file tool;
create scripts run in the kernel and do not load a local copy. The installed
commit guard refuses a commit it cannot inspect.

### Configure the project as an operator

This example assumes the characters already exist. The supervisor `lead`
answers to a console played by `owner`. The connected provider `build/linux`
exports `src` at `/work/src` with profile `exec`.

```sh
kj workspace exports
kj workspace project 'kaijutsu' --execution 'build/linux' --export 'src' --dir 'kaijutsu' --env 'MODE=dev'
kj workspace grant 'kaijutsu' --root 'owner' --use 'lead' --access 'member'
kj workspace grant 'kaijutsu' --root 'owner' --use 'coder-sol' --access 'build'
kj workspace grant 'kaijutsu' --root 'owner' --place 'lead' --worker 'coder-sol'
kj workspace grant 'kaijutsu' --root 'owner' --use 'reviewer' --access 'read'
kj workspace grant 'kaijutsu' --root 'owner' --place 'lead' --worker 'reviewer'
```

The kernel checks `/work/src/kaijutsu` on the provider at configuration and
again at placement. It pins the provider fingerprint, export, generation,
root and profile. A restart alone does not change the generation. A changed
export needs a new generation and a new project definition and context;
`kj workspace project` creates, never replaces. Omit the provider options to
create a board-only project. Use `member` for its workers.

A new project has no grants. The supervisor needs its own use grant and a
placement grant for each worker. Each worker also needs a use grant in that
lineage and a compatible loadout. Placement adds no capabilities. `--env`
sets nonsecret defaults for new contexts. Context settings take precedence;
`kj context info . --json` shows `env_sources`. Leave `HOME`, `SSH_AUTH_SOCK`
and kernel invocation variables out of project settings.

`kj workspace revoke 'kaijutsu' --root 'owner' --use 'coder-sol'` stops new
file and workspace calls, including a build approved but not yet dispatched.
It does not undo work already sent. A later grant does not revive the old
admission. Revoke `--place 'lead' --worker 'coder-sol'` instead to stop only
new placements by that supervisor.

### Project or export?

`kj context create 'coder-sol' --execution 'build/linux' --workspace 'src'`
is the operator-only form. It selects the **export** at its root without
joining a project, even if a project is also named `src`. With `--workspace`
alone the name always selects a project. With neither flag the kernel does
not select a provider. Legacy path groups and `kj workspace bind` stay local.

## Guarded commits

Use a writable `shell` on an `exec` export with Git enabled. Stage named
paths, review the staged diff, then send the commit as its own foreground
call. For example, send these as three separate calls:

```sh
git -C 'notes' add -- 'README.md'
git -C 'notes' diff --cached
git -C 'notes' commit -m 'Describe the setup' -m 'Checked the example against a fresh checkout.'
```

Use literal `-C` directories and one or more literal `-m` or `--message`
arguments. `-C` does not change the context's directory. Do not supply stdin,
redirects, wrappers, a pipeline, paths to commit, `-a`, `-F`, `--amend` or
`--no-verify`. The guard covers commits visible in the kaish plan. It is not
a sandbox for native programs, scripts, Git aliases or other Git operations.

The provider uses an in-process writer, not host Git. It requires a normal
or linked SHA-1 checkout. One writable mount must cover the working tree,
its Git directory and the common Git directory. Mounting a linked checkout
alone leaves its repository outside the mount.

For both author and committer, the provider looks up `user.name` and
`user.email` in this order:

1. The provider account's `$XDG_CONFIG_HOME/git/config`, defaulting to
   `~/.config/git/config`.
2. The same account's `~/.gitconfig`.
3. The repository's common `config`, shared by linked checkouts.

The last value wins **for each field** of `user.name` and `user.email`. A
repository can override just the email. An empty or invalid final value stops
the commit. This precedence does not cover safety checks: every config source
must pass them, so a local `commit.gpgSign = false` does not override account
signing. The provider uses its own startup environment, not the requesting
shell's `HOME` or `XDG_CONFIG_HOME`. The shell gets no new mount or access to
these files. The provider rereads them at launch and before publishing the
ref. A changed identity needs a new inspection.

The account is the Unix user running `kaishd`, not necessarily the kernel or
console owner. The shipped `contrib/kaijutsu-kaishd@.service` sets
`ProtectHome=yes`, which can hide home files; verify the service account and
which config files are visible in the service's environment. If a config file
or its directory is absent, the writer uses the remaining sources, including
the repository's `config`, but a permission error or unreadable config stops
the commit even with a local identity. An unset or invalid `HOME` is refused.

Only the identity goes to the writer. Account aliases, editors and credential
helpers do not run. The provider refuses includes (including `includeIf`),
active or uncertain commit signing, configured hooks, URL rewrites, account
remotes and separate author or committer overrides, even with a complete local
identity. Each config file must be a regular file of at most 256 KiB without
symbolic links or extra hard links. System Git config is not read. Do not use
this route if you rely on system settings for hooks, signing or rewrites.

Active repository hooks, unsupported repository configuration, binary
changes and unresolved conflicts stop inspection. So do split or
sparse indexes, index extensions other than `TREE`, submodules in the tree,
shallow or alternate object stores and hard-linked objects (common in local
clones). Check `git status` for a merge, cherry-pick, revert, rebase or bisect
in progress. Those operations also block a guarded commit. The kernel omits
provider diagnostics from refusals to keep repository details private.

The guard refuses incomplete input rather than scanning a prefix. Limits
include 262,144 object-store paths, an 8 MiB index, 2 MiB of staged additions,
64 KiB of message text and 64 KiB of remote metadata.

An explicit `Deny` in gate policy stops the call before inspection. An `Allow`
does not skip inspection. The provider sends the kernel staged additions, the
normalized message, fetch and push destinations, and author and committer
emails for private checks. A pre-call hook can still refuse **after** the
kernel has read that evidence.

An ask records the command and a review fingerprint, not the staged text or
destination list. If the provider restarts or the binding, caller, working
directory, environment, commit policy or commit changes, the review no longer
applies. The writer verifies the candidate and compares the previous ref at
publication. It does not lock out other writers changing the index,
configuration or repository operation state.

A nonzero exit does not prove that the branch stayed put. Read the receipt:
the writer can report an error after the ref moved, or say it could not
confirm the update. After an interruption or either error, check
`git status` and `git log -1` before deciding what to do next. Even a
rejected update can leave unreachable objects.

### Private checks

The provider rejects evidence containing its account's home path before
sending it to the kernel. The kernel checks for its own home path and for
credential patterns. On public repositories it also rejects non-example
Tailscale hostnames. Customize the kernel's checks in
`/config/kernel/commit-guard.kai`, outside the rc seed:

```sh
KJ_COMMIT_INTERNAL_REMOTES='^https://forge[.]example/team/'
KJ_COMMIT_PRIVATE_PATTERNS='sample-private-marker'
KJ_COMMIT_DENY_EMAILS='@private[.]example$'
KJ_COMMIT_REQUIRE_ATTRIBUTION='true'
```

Each of the first three values takes up to 64 newline-separated,
case-insensitive regular expressions. A repository is internal only when
there is at least one destination and **every** fetch and push URL matches
an internal pattern. Private patterns and denied author or committer emails
apply to all other repositories. Required attribution applies everywhere:
include a `Co-Authored-By:` or `Assisted-by:` trailer.

The file is optional. Use only literal string assignments in at most 16 KiB
of UTF-8. No script, substitution or environment expansion runs. A read or
parse error stops the commit. The old `KJ_COMMIT_ATTRIBUTION_HINT` and
`KJ_COMMIT_ALLOW_NO_VERIFY` settings are accepted but have no effect.

Upgrade the kernel and provider before updating the S46 hook body. An older
provider cannot inspect the commit. An older hook can still refuse the call,
and the new hook refuses calls if the kernel does not supply a plan.

### Provider loopback test pattern

Change one reviewed fact while an ask is pending, then submit a fresh request:
check independently on disk that the refusal had no side effects, and use the
fresh ask as the positive control. The slow worked example applies this to a
guarded commit's provider account email. Paths below are relative to
`crates/kaijutsu-kaishd/src`. The worked example and harness are in
`guarded_commit_e2e.rs`; helpers are `run_one_session` in `main.rs`,
`RepoFixture` and `GuardedCase` in `guarded_commit/fixtures.rs`, and the
ordinary-path counters from `OpTable::new_guarded_e2e` in `ops.rs`. Run it from
the workspace root on Linux:

```sh
cargo test --locked -p kaijutsu-kaishd --bin kaijutsu-kaishd guarded_commit_e2e::guarded_commit_rechecks_account_identity_through_ssh_approval -- --ignored --exact
```

Expect exactly 1 passed; zero tests is a selector miss, not success. The exact
name does not run unrelated ignored live-daemon tests.

1. Use disposable inputs: temporary repository and account files, ephemeral
   keys, `AuthDb` principals, and a loopback `SshServer` with an in-process
   kernel and real provider transport through `run_one_session`. Do not change
   process environment or CWD; avoid real home paths and native programs.
2. Drive the actual caller path: the worker calls the kernel shell broker
   directly in process; the fixture links the waiting input/output pair so
   approval pickup settles the original receipt. The provider and reviewer
   authenticate as separate loopback SSH principals.
3. Record the ordinary `runKaish` start count after setup (two setup `pwd`
   probes here). The protected operation must not make ordinary calls or
   increase the count.
4. Snapshot repository and worktree state, open the first ask with the request,
   change one reviewed fact after the ask (here the provider account email),
   then call `approve` for the stale ask; it records the original receipt and
   checks the settled receipt keeps the same operation and block ids. The
   response alone does not prove no side effect: check the snapshot
   independently on disk with `GuardedCase::assert_unchanged`.
5. Submit a fresh ask with the same request after the change and call `approve`
   for the positive control. On success, `GuardedCase::assert_published` reads
   the published commit object on disk: message, parent, tree, and identity.
6. Bound waits with timeouts, shut down the runtime worker, and join the server
   task on normal completion.

Limits: no external CLI daemon, host command, OS confinement, or systemd
validation.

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
  `readArtifact`, `inspectCommit`, `runGuardedCommit`). Both ends enforce
  explicit `ReaderOptions` and byte caps.
  `readArtifact` with `Registry::stage_remote_artifact` pulls build and render
  outputs into the kernel CAS in bounded chunks (256 KiB per chunk, 16 MiB
  total) without giving `kaijutsu-kaishd` filesystem access to the kernel's
  data directory. No production path calls it yet ([artifacts.md](artifacts.md)).
- **Profiles:** `Profile::ReadOnly` runs embedded `kaish-kernel` with
  `ExternalExec::Deny` (plus read-only `kaish-tools-git` unless `--deny-git`),
  requiring no `Capability::Exec`. `Profile::Exec` enables `ExternalExec::Allow`
  for writable shell requests with operator-configured confinement and
  `Capability::Exec`. A read-only request still denies native programs. Both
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
