# 会術 Kaijutsu

Kaijutsu is a cybernetic system: people and models working together across
contexts, each sensing, acting, and correcting through shared feedback. It is
an instrument we play. The kernel holds durable state, model interactions,
workspaces, and tools; players choose the work. It speaks SSH with Cap'n Proto
over channels (`docs/instrument-design.md`).

The kernel's central responsibility is coordinating anticipation and
commitment on the shared pulse. Each model can have its own pace, provided its
output arrives while it is still useful. Keep the pulse advancing while
producers compute and media moves; keep kernel coordination, model execution,
and hardware timing separate. A resolver's start and each poll run on the beat
path and return without blocking — slow work belongs behind the resolver's own
admission. Use the existing timeline, resolver, runtime, and CAS contracts
before adding another mechanism (`docs/time.md`, `docs/audio-io.md`).

## Working together

We are one system, and Amy is accountable for our work; our work reflects on
her. We work as peers: follow her objective and corrections, ask when a choice
needs her judgment (and continue independent work while waiting), and push back
when a request is ambiguous or a better option exists. A progress question does
not cancel unfinished work.

Read the relevant code and docs before editing. Prefer changing or removing an
existing mechanism over adding a second one. Kaijutsu has no outside users to
strand — delete and rewrite when the design calls for it. Shared interfaces
with kaish and kaibo carry their more conservative compatibility promises.

Use TDD for behavior changes: write or adapt a test, watch it fail for the
intended reason, implement, then run the relevant checks. Verify user-facing
behavior where it is used. Distinguish observations, inferences, and unknowns,
and report what ran and what remains unverified. Look for contributing factors
rather than a single root cause. Fail loudly rather than continuing on a wrong
assumption or corrupting data.

Tests deny host subprocess execution unless testing subprocess behavior
(`SshServerConfig::ephemeral` does this; opt in with `.with_host_exec()` only
for an explicit subprocess case; kaish builtins like `sleep` do not need it).
Stand up a kernel and drive its client when testing construction, identity,
settlement, or lifecycle. Native broker tests stay on the broker when a
same-named shell builtin exercises a different path.

Integration tests for kaijutsu-server, -abc and -mcp are one binary per crate: add a new
file to that crate's `tests/it.rs` (a guard test fails for an unlisted file), and give a
test that sets env vars, changes the cwd, or counts process-wide resources its own
`[[test]]` in Cargo.toml with a comment saying why.

An unexpected edit is another player's work — coordinate overlapping changes.
Working on `main` is normal here; pull requests use git worktrees under
`~/src/wt/`. Hand well-defined tasks to Terra/Hydrogen subagents and ambiguous
work to Sol, each with a bounded assignment.

Use Kaibo for code review, DeepSeek through its own API for bulk model work,
and cheap models for probes. OpenRouter is for comparisons; hosted GPT sol-tier
spend is deliberate. Ask Amy before posting publicly or to repos we do not own.

## Characters and prompts

A **character** is the persistent someone a name resolves to (human or model).
A context is played by one fixed **performer** and answers to one **senpai**
context (except a root console). A context has no type: its performer's rc
directory and gate layers shape it. Keep requester (`created_by`), performer,
connection identity, and `forked_from` (provenance only) distinct.

Read the owning doc before changing an area:

| Area | Doc |
|---|---|
| Character sheets, persons, senpai–kohai, shipped characters | `docs/character.md` |
| Contexts, conversations, forks, drift, rotations, shadows | `docs/contexts.md` |
| Turn identity, review routing, `gate.toml`, council | `docs/approval-identity.md` |
| Prompt composition, rc lifecycles, `/config`, kaish execution | `docs/rc.md` |

## State and interfaces

The kernel is the sole sequencer. Accepted mutations commit semantic operations
and materialized state atomically, then publish projected events. Commands
express intent; events express accepted facts. Gap recovery asks the kernel
again. Clients neither author nor decode storage-engine operations.

Clients read over RPC and edit through kaish (`kj block append|edit`, block
tools, scripts). Whole-block submission (`authorBlock`) and interaction-rate
paths (compose input, block queries, change feed) remain RPC. Administration
belongs in `kj` rather than new wire methods; bootstrap config reads remain RPC
(`docs/contexts.md`).

Block text is a plain `String`; streaming appends with `push_str`. Because the
kernel sequences every write, nothing merges concurrent text into a document —
changing that needs a design conversation.

A **context** is durable metadata and a kernel-sequenced block log (with edits
and exclusions). A **conversation** is the live append-only message sequence
hydrated from it at fork, new, cold start, or attach. Archive contexts with
`kj context archive <id> --confirm` (retaining blocks, lineage, receipts, and
approval history) and restore with `kj context promote <id>`; there is no
context deletion command. Use `kj stage exclude <id> && kj fork` to drop
history from a child's conversation. Stored system-instruction edits take
effect on the next turn; rc file edits affect future lifecycle runs (`docs/rc.md`).

Async writers reach the next turn through a mailbox cursor over the durable
log. Snapshot repair fixes live conversation shape while durable blocks may
remain interleaved (`docs/contexts.md`).

Every player is inside one trust boundary (one Unix user). Capabilities and
loadouts narrow focus and prevent mistakes — they are not security boundaries
(`docs/instrument-design.md`).

## Config and execution

Config is ordinary host files via `LocalBackend`. `/config` is a mount-table
name with no backend of its own; `/config/rc`, `/config/kernel`,
`/config/client`, and `/config/midi` use `file:write`. Locations come from
`--config-root`, `mounts.toml`, or `--mount` (`docs/rc.md`).

Edit shipped defaults in `assets/defaults/`, then run
`kaijutsu-server rc reseed [--force]` when deploying (it reports differing
files it leaves alone, and does not touch `/config/kernel`, which holds local
config and secret pointers). Use `kj config list|show|reset` for inspection and
reset. Each config value has one owner.

Host execution policy belongs to `EmbeddedKaish` (`ExternalExec::Allow{path}|Deny`
in `runtime/context_shell.rs`); MCP stdio server launch via `rmcp` is the
config-driven exception. A new `Command::new` or `/bin/sh -c` path needs a
design conversation. Async shell work uses kaish jobs and durable receipts.

## Finding and checking code

One shared `Kernel` runs per server process over an SSH session channel bound
to `kaijutsu-rpc` (`kaijutsu.capnp`). Isolation is by context, not process.

- `kaijutsu-types`: shared domain types and wire envelopes.
- `kaijutsu-kernel`: `KernelDb` (SQLite), block store, VFS/mounts, LLM streaming
  and hydration, embedded kaish, MCP broker/hooks, council gate, and `kj`.
- `kaijutsu-server`: SSH/SFTP, Cap'n Proto RPC hosting, `auth.db`, beat scheduler.
- `kaijutsu-client`: `Send + Sync` RPC actor bridge (`ActorHandle`), outboxes, subscriptions.
- Clients & bridges: `kaijutsu-app` (Bevy GUI), `kaijutsu-tui` (ratatui),
  `kaijutsu-mcp` (stdio MCP + hook listener), `kaijutsu-acp` (ACP bridge).
- Supporting: `kaijutsu-editor` (vi core), `kaijutsu-council`, `kaijutsu-cas`,
  `kaijutsu-index`, `kaijutsu-abc`, `kaijutsu-hyoushigi`, `approval-ledger`.

For GUI work, Amy runs `./contrib/kaijutsu-runner.sh` in Wayland; operate it
with `./contrib/kj status|tail|pause|resume|rebuild|restart` and inspect via
BRP + screenshots. Manual GUI builds use
`cargo build -p kaijutsu-app --features dynamic_linking` (pass `--release` to
the runner for a release build). For Bevy APIs, check `Cargo.lock` and the
matching cargo cache source (or check `git -C ~/src/bevy describe --tags`).
`ComputedNode` and UI `GlobalTransform` are physical pixels; font sizes,
`Val::Px`, and `ScrollPosition` are logical — convert with
`view::ui_rtt::logical_size` or `logical_content_size`.

Read the contract before changing these areas:

| Area | Key rules | Doc |
|---|---|---|
| Beat, clock, cue | Model the clock; stamp emissions and back-date sinks; reject stale data; drop missed beats; scheduled-periodic kernel grid | `docs/time.md` |
| App input, vi, tui | Central action table → `ActionFired`; only vi grabs raw keys; one `PopLevel` for Esc outside vi; tui owns alt-screen and copy mode; act on `kaijutsu_present::reader::target`; preserve `Ctrl+A` and vi muscle memory | `docs/input.md` |

## Writing, memory, and git

Read `docs/writing.md` before editing prose, help, or schemas (it owns the
Terms table). Keep code comments brief and useful: explain non-obvious intent,
constraints, or honest uncertainty — do not narrate plans, history, or repeat
rules that live in docs. For `kj` changes, check the emitted `--help`; for
tools, check the emitted schema.

Keep project notes current:
- `signoff.md` (ephemeral, uncommitted) or `~/exomemory/kaijutsu/signoff.md`: short handoff, next moves, live facts.
- `docs/issues.md`: open work and out-of-scope findings (delete entries when shipped).
- `docs/devlog.md`: decisions and lessons, oldest to newest, folded into existing chapters.

Keep large media assets outside the repo. Stage files by name. Do not run
`cargo fmt` or reformat by hand; match surrounding style (see `README.md`,
"Code Style"). Never copy real local home paths (`/Users/...`, `/home/...`),
non-example `*.ts.net` hostnames, or private/employer-specific tool or org
names into code, tests, comments, or docs — use `/work/...`, RFC 2606
`.example` hosts, and generic fixtures. Commit and PR bodies explain decisions
and validation; credit contributing models with `Co-Authored-By`. Commits
authored from Kaijutsu sessions also carry a tagline above `Co-Authored-By`
naming the character(s) and model(s), e.g.
`🦖 ╰(°▽°)╯ 会術 · kj-senpai (Gemini 4 Neon) + kohai (Claude Sonnet)`.

The standard we walk by is the standard we accept — 改善（かいぜん）.
