# 会術 Kaijutsu

People, models and apps play one instrument. One `Kernel` per server process
sequences their work. Keep the shared pulse moving while models think and
media travels. Firm, explicit boundaries at the outer rings (host conservation,
principal and SSH-subsystem isolation, and per-character authority ceilings)
keep the cooperative interior light, scriptable, and focused; `docs/rings.md`
and `docs/ssh-subsystems.md` distinguish today's enforced seams from staged
target rings.

## Working together

Amy is accountable for our work. Follow her objective and corrections, raise
conflicting evidence, and ask her about decisions she owns. Continue independent
work while waiting. A progress question does not cancel the assignment.

Read the owning code and docs first. Prefer extending or removing a mechanism
to building a second one. Internal designs can change substantially; respect
kaish and kaibo compatibility promises. Treat unexpected edits as another
player's work. Coordinate overlapping changes. Working on `main` is normal;
use worktrees under `~/src/wt/` for PRs.

Give Terra/Helium/Hydrogen bounded, well-defined tasks and Sol/Carbon/Astra
ambiguous ones. Use Kaibo for review, DeepSeek directly for bulk work, cheap
models for probes, OpenRouter for comparisons. Spend hosted GPT sol/astra-tier
deliberately. Ask Amy before posting publicly or to repos we don't own.

## Find the existing mechanism

Crates live under `crates/`; names below omit `kaijutsu-` except
`approval-ledger` and `claude-code-peer`.

| Need | Start here | Contract |
|---|---|---|
| SSH identity, RPC, reconnect | `server` (`auth.db`, `rpc.rs`), `client` (`ActorHandle`, outboxes, subscriptions), `wire`, `types`, `schema/*.capnp` | `docs/ssh-subsystems.md`, `docs/rings.md`; Cap'n Proto over one SSH subsystem per role; the kernel calls clients back only on subscription feeds (editor pop-ups ride `EditorEvents.onEditorOpen`) and `AudioNodeCommands` |
| Fork, drift, ping, actors, boards, rotation, shadows | `kernel` (`kj/`, `KernelDb`, block store, hydration) | `docs/contexts.md`, `docs/board.md` |
| Characters, loadouts, prompts | `kernel` (`authority.rs`, `mcp/`, `rc/`), `assets/defaults/rc/` | `docs/character.md`, `docs/character-authority.md`, `docs/rc.md`, `docs/tools.md` |
| Approval, guardians, replay | `approval-ledger`, `kernel` (`council/`, broker hooks), `council` | `docs/approval-identity.md`, `docs/luna.md` |
| Shell, background work | `kernel` (`runtime/context_shell.rs`, embedded kaish, jobs, durable receipts), `kaishd`, `confinement` | `docs/shell-envelope.md`, `docs/kaishd.md` |
| Files, mounts, binary media | `kernel` (`vfs/`, `file_tools/`, `buffers.db`), `cas`, `index`, `server` SFTP | `docs/storage.md`; `/r` serves session-scoped, read-only reverse SFTP shares (`client/src/share_server.rs`) |
| Interactive clients and bridges | `tui` (ratatui), `xr` (VR-first headset client), `android-core`, `editor` (vi), `present`, `viz`, `notify`, `mcp` (stdio and hooks), `acp` (agent over stdio), `claude-code-peer` (`PROTOCOL.md`) | `docs/input.md`, `docs/artifacts.md`, `docs/xr.md`, `docs/android.md`, `docs/acp-sidecar.md` |
| Beats, watches, scores, MIDI | `server/src/beat.rs`, `hyoushigi`, `abc`, `audio`, `audio-runtime` | `docs/time.md`, `docs/audio-io.md`, `docs/engraving.md`, `docs/musician.md` |

## Invariants

- **State.** Commands express intent. Commit semantic operations and materialized
  state atomically, then publish events. On a gap ask the kernel again. Clients
  never interpret storage operations. Block text is a `String`; stream with
  `push_str`. Discuss any change to single-sequencer text semantics first.
- **Interfaces.** Read over RPC; keep `authorBlock`, compose input, block queries,
  change feeds and bootstrap reads there. Edit through kaish and block tools.
  Put administration in `kj`, not new wire methods.
- **History.** A context is durable metadata and a multi-writer block log with
  edits and exclusions. A conversation is the append-only sequence hydrated
  for a model. Async input arrives by mailbox cursor; snapshot repair needn't
  reorder stored blocks. `kj stage exclude '<id>' && kj fork` changes the child's
  input. Archive retains history and receipts; `kj context promote '<id>'`
  restores. There is no context deletion command.
- **Identity.** A character persists across contexts. Distinguish the fixed
  performer, requester (`created_by`), SSH principal, `forked_from` (provenance)
  and supervisor (accountability; none for a root console). The supervisor
  tree routes review today; `docs/rings.md` proposes using it to isolate
  `mcp-<owner>` bridge subtrees and `isolated-*` contexts. Placement determines
  who drives inference. Never start a kernel turn for a client-driven context.
- **Authority.** Bound tools and definitions loaded into a model request differ.
  Check effective permissions, not stored grants alone. Host-only
  `rc/<character>/authority.toml` follows the character, not its rc directory.
  Once latched, a missing or invalid file grants nothing. Capabilities do not
  isolate programs sharing a Unix account. See `docs/rings.md` for current
  enforcement and the planned boundaries.
- **Execution.** `EmbeddedKaish` owns `ExternalExec` policy. Configured MCP
  stdio launch via `rmcp`, `kaijutsu-acp sidecar`, and `kaishd`/`confinement`
  are the sanctioned subprocess paths. Discuss new `Command::new` or
  `/bin/sh -c` paths first. Disk owns file content; respect generations and swaps.
- **Time.** Resolver start and poll must not block the beat path. Admit slow
  work off that path. Keep coordination, inference and hardware timing separate.
  Model the clock, stamp emissions, back-date sinks, drop missed beats and
  reject stale data. Reuse the scheduled-periodic grid, runtime and CAS.
- **Input.** TUI owns alt-screen and copy mode. Act on
  `kaijutsu_present::reader::target`; preserve vi and `Ctrl+A` chords.

## Verify and operate

**Keep `main` deployable.** Each change that lands must build and be safe to
ship without a follow-up fix. Finished means the relevant tests passed,
another model family reviewed the code, and we followed up on the findings.
Before pushing, run a broader slice of the suite covering the affected crates
and their callers. Deploy often; a merge is not permission to deploy.
For the deployer guide, run `kj skill read deployer` in the MCP shell or
open the MCP resource `kj://skills/deployer/SKILL.md`.

For behavior changes, see the test fail for the intended reason first. Verify
through the actual caller. Exercise construction, identity, settlement and
lifecycle through a running test kernel and client; test broker paths directly
when a same-named builtin differs. Keep host execution off in tests. Only
explicit subprocess cases need `SshServerConfig::ephemeral().with_host_exec()`;
kaish builtins don't.

Server, ABC and MCP consolidate integration tests in each crate's `tests/it.rs`.
Register new files there. Tests changing process env or cwd, or counting
process-wide resources, need a separate `[[test]]` with a reason in `Cargo.toml`.
Check for competing builds on the same target. Report evidence, uncertainty
and untested paths. Fail loudly on invalid assumptions.

Edit defaults in `assets/defaults/`. `/config` groups host-backed rc, skills,
kernel, client and MIDI mounts (`--config-root`, `mounts.toml`, `--mount`).
Inspect with `kj config list` and `kaijutsu-server rc reseed --diff` /
`skills reseed --diff` before deployment. Reseed preserves local differences
unless forced; it doesn't update `/config/kernel`. Stored instruction edits
affect the next turn; rc edits affect future lifecycle runs. See
`docs/operating.md` before touching a live service.

## Writing and git

- Read `docs/writing.md` before prose, help, comments or schemas. Explain
  non-obvious intent and constraints. Check emitted `kj` help and tool schemas.
- Keep handoffs in uncommitted `signoff.md` or `~/exomemory/kaijutsu/signoff.md`.
  Track open work in `docs/issues.md`; remove shipped items. Fold decisions
  into `docs/devlog.md` in chronological order.
- Keep large media out of git. Use `/work/...`, `*.example.ts.net`, `.example`
  hosts and generic fixtures instead of real home paths, private hostnames or
  employer-specific names in code, tests, docs, comments and commits.
- Stage named files only. Match local style; no `cargo fmt` or manual reformatting
  (see `README.md`, “Code Style”). Explain decisions and validation in commits
  and PRs. Credit contributing models with `Co-Authored-By`. For Kaijutsu sessions
  put a character/model tagline above those trailers, e.g.
  `🦖 ╰(°▽°)╯ 会術 · supervisor (Gemini Carbon) + actor (Claude Sonnet)`.

The standard we walk by is the standard we accept — 改善（かいぜん）.
