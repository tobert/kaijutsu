# RC, `/config`, and system prompt assembly

Every context is shaped by its performer's rc directory (`/config/rc/<rc_dir>/`)
and the kernel configuration mounted under `/config`.

## `/config` and mounts

- **Five sibling mounts:** `/config/rc`, `/config/skills`, `/config/kernel`,
  `/config/client`, and `/config/midi` (`mounts.toml`, `--config-root`, or
  `--mount`). `/config` itself has no backing store; `/etc` stays a plain
  read-only host path.
- **Seeds & reseeding:** Embedded defaults live in `assets/defaults/`. On a
  fresh tree boot seeds missing files. On deploys run
  `kaijutsu-server rc reseed --diff` (read-only) then `rc reseed` (no
  `--force`). Put `<filename>.keep` beside modified or intentionally removed
  files to preserve them across `--force`. `/config/skills` follows the same
  contract (`skills reseed [--diff|--force]`, `SKILL.md.keep`).
- **Local kernel config (`/config/kernel`):** `gate.toml`, `mcp.toml`,
  `theme.toml`, `distillation.md`, `continuation.md`. `rc reseed` never
  overwrites `/config/kernel`; use `kj config list|show|reset`.
- **Read-only to characters:** Only the person's `user` key, the rc lifecycle,
  `kj rc add|rm` (canonical script paths for `house` holders, person-approved
  or under `config-writes.toml`), and authorized `kj config reset` may write
  ([character-authority.md](character-authority.md)).

## RC directories and lifecycle verbs

Every top-level directory under `assets/defaults/rc/` except `collaborator/`,
`lib/`, `mcp/`, and `person/` ships a character of the same name
(`seed_scripts::shipped_characters`). Customize by casting onto a shipped
archetype (`--rc`), composing with symlinks into `/config/rc/lib/`, or editing
in place with `.keep`.

| Directory | Role / notable defaults |
|---|---|
| `person/` | Root characters; `operator` + `house`, no `drive`, no model turns |
| `supervisor/` | Coordinates work and keeps state (`S00-stance.md` + `S05-env.md`) |
| `astra/` | Daily supervisor sharing `supervisor/`'s env, binding, and scripts |
| `banto/` | Long-running supervision/queues (`supervise`, `drive`, `drift`, writable kaish; no `exec`, file edits, `house`, or `operator`) |
| `actor/` | General bounded worker (`[supervise] spawnable = true`, no coding specifics) |
| `coder/` | Coding specialization (`spawnable = true`, `S30-build-cache.kai`, `S31-worktree.kai` setting `KJ_WORKTREE_ROOT`) |
| `reviewer/` | Read-only review specialization (`spawnable = true`, `S30-build-cache.kai`, no `edit`/`write`/`editor`/`S31-worktree`) |
| `steward/` | Config advice & catalog tuning (`spawnable = false`, `human_only = true`; `catalog` comes from host-only `authority.toml`, see [Configuration steward](character.md#configuration-steward)) |
| `claude/`, `gemini/` | Dual-mode client-placed characters (`[sessions] placement = "client"`, no `done/` hook; see [character.md](character.md)) |
| `companion/`, `storyteller/`, `musician/`, `toolie/`, `chomosuke/`, `assistant/`, `council/`, `guardian/` | Domain characters (music/rehearsal notes in [musician.md](musician.md); guardian stance in [approval-identity.md](approval-identity.md)) |
| `judge/` | Council judge shadow (no chat turns, no tool loadout) |
| `mcp/` | External MCP bridge sessions |
| `lib/` | Shared lifecycle scripts and hooks (`create/`, `fork/`, `drift/`, `submit/`, `archive/`, `hooks/`) |

### Lifecycle verbs and ordering

Scripts match `[S]<1-3 digits>-<name>.kai` (`.md` companions are data, loaded
via `cat "${0%.kai}.md" | kj context instruction add`). The kernel strips only
the leading `S` when sorting lexically; duplicate slots (e.g. `S10-x.kai` and
`10-x.kai`) fail the verb before running. Runs record durably in `rc_runs` and
`rc_run_scripts`.

| Verb | Trigger | Typical work |
|---|---|---|
| `create` | `kj context create` / bootstrap | `06-markdown.kai`, `S00-stance.kai`, `S05-env.kai`, `S10-binding.kai`, `S11-person-input.kai`, `S18-arrival.kai`, `S20-cache.kai`, `S25-datetime.kai`, `S35-orient.kai`, `S36-house-rules.kai`, `S45-shell-guard.kai`, `S46-commit-guard.kai`, `S50-council-seats.kai` |
| `fork` | `kj fork` | Cache breakpoint (`S30`), datetime (`S40`), council seats (`S50`) |
| `attach` | `kj attach` | Per-attach hooks (e.g. opt-in `lib/attach/S20-cold-cache.kai`) |
| `drift` | `kj drift push\|flush\|pull\|merge` | Prompt-cache maintenance (`S40-cache.kai`) or opt-in wake |
| `submit` | Person compose submit only | Per-turn notifications (skipped by `drive`, `tick`, drift wakes) |
| `tick` | Beat scheduler tick | Musician phrase drive, companion check-in, banto watch (`kj transport autostart on`) |
| `rotate` | Beat scheduler page-turn | Periodic context rotation |
| `archive` | Before archive / retire commits | Detach tracks (`S10-detach.kai`) |
| `done` | After autonomous turn ends | Report `KJ_DONE_STATUS` / `KJ_DONE_FEEDBACK` to `.supervisor` (`actor`, `coder`, `reviewer`; not interactive collaborators) |

Context env vars reach scripts and hook bodies as shell variables (not exported
to child programs); `PATH`, `HOME`, `PWD`, `OLDPWD`, and `IFS` keep host values.
Client-driven contexts set `KJ_PLACEMENT=session` on every lifecycle.

### Upgrade the handoff hooks

Shipped create and submit hooks no longer load character handoff notes or a
predecessor excerpt. Plain rotation starts a new conversation without copying
those blocks. Use `kj handoff tail` to read the character log, or choose
`kj context rotate --handoff '<brief>'`, `--migrate`, or `--compact` to carry
specific material. Earlier logs remain intact.

For an existing installation, follow the [deploy workflow](operating.md#deploy-workflow)
with these additional steps:

1. Run `kaijutsu-server rc reseed --diff` for the target RC mount. Ordinary
   `rc reseed` adds missing seeds; it does **not** replace existing files,
   even if they match an earlier release.
2. Review divergences, `.keep` markers, symlink targets, and supported
   numeric aliases without `S`. Replace the reviewed stock **bodies** at
   `lib/create/S16-handoff.kai`, `lib/create/S17-predecessor.kai`, and
   `companion/submit/S10-handoff.kai` in the installed RC mount with the
   inert versions from the release. Keep the per-character create links
   to those shared bodies. Review the changed companion `tick`, `create`,
   and `fork` files, Claude and Gemini prompts, and the optional cold-cache
   attach hint. When updating a linked companion fork script, preserve its
   installed link and update the target body. The updated companion tick
   warns without driving a turn and does not read the old wrap-up prompt.
   Leave local variants intact unless you review and approve changes to them;
   do not use blanket `--force`.
3. Update the handoff skill separately. Run `kaijutsu-server skills reseed --diff`
   for the target skills mount, then apply the reviewed release edit to the
   installed handoff `SKILL.md` if appropriate. Plain skills reseed will not
   replace that existing file either.
4. Check the diffs again. In a disposable context using the updated RC, verify
   that fresh create and plain rotation do not recall a test note or earlier
   prose, while `kj handoff tail` still finds the note and an explicit
   `--handoff` reaches its successor. If you use companion, check that submit
   does not recall notes and the size warning opens no turn before rotation
   on the next tick.

### `rc.toml`: what a directory declares

Three optional tables at `/config/rc/<rc_dir>/rc.toml` (`rc/rc_toml.rs`;
unknown tables or keys fail closed):

```toml
[sessions]
placement = "client"     # new sessions get no model/distill slot, no kernel turns

[supervise]
spawnable = true         # operator-less supervisors may create this rc_dir

[input]
human_only = true        # drift/ping/drive accept only a live root person's verified session
```

Use `kj binding profile "${KJ_PLACEMENT:-native}"` in `S10-binding.kai` so
scripts verify the kernel's stored placement before narrowing grants.

### The `done` verb

`done` fires once per ended autonomous turn with `KJ_DONE_STATUS` (`done`,
`blocked`, `gave_up`, `refused`, `ended`, `max_tokens`, `max_iterations`,
`declined`, or `failed`). Canceled and person-prompted turns fire nothing.

## System prompt assembly (`llm/system_prompt.rs`)

1. Non-excluded, non-ephemeral, non-draft `(Role::System, BlockKind::Text)`
   blocks joined by `\n\n` in document order.
2. Appended `<situation>` snapshot (`context`, `model`, `performer`,
   `supervisor`).

Stances follow [writing.md](writing.md) (`you`, plain ASCII, zero CLI flags).
Edit live instructions with `kj context instruction list|show|add|edit` or
`kj stage exclude '<id>'` (takes effect next turn). Edits under `/config/rc/`
affect future lifecycles only.

## Kaish execution and hooks

- **`EmbeddedKaish` (`runtime/embedded_kaish.rs`):** Per-context kaish kernel,
  VFS mounts, file buffer cache, `JobManager`, `PREVIEW_LIMIT_BYTES` (default
  **40 KiB**; see [shell-envelope.md](shell-envelope.md)), and trace context.
- **Shell file trace:** Enable `kaijutsu_kernel::shell_file=info` in `RUST_LOG`
  to log mounted file operations.
- **Workbench diffs (`runtime/workbench.rs`):** Captures text writes/appends/patches
  under `~/src` and configured writable mounts (100 ms debounce, 256 KiB text
  snapshot cap, 8 MiB retained in RAM with private `workbench-spill` overflow).
- **Host execution policy (`runtime/context_shell.rs`):** `Exec` grants
  `ExternalExec::Allow`; read-only contexts (`toolie`, `musician`) use
  `ExternalExec::LookupOnly` + read-only `git`.
- **Shell escape guard (`S45-shell-guard.kai`):** Installs `shell-escape-guard`
  `pre_call` hook reading `/config/rc/lib/hooks/shell-guard.kai` fresh per call
  to refuse unnecessary `sh -c`/`bash -c` wrappers. A deleted cwd refuses the
  call and moves the context to its nearest existing parent below `/`.
