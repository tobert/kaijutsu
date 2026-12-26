# RC, `/config`, and system prompt assembly

Every context is shaped by its performer's rc directory (`/config/rc/<rc_dir>/`)
and the kernel configuration mounted under `/config`.

## `/config` and mounts

Config is ordinary host files reached through `LocalBackend`:

- **Five sibling mounts:** `/config/rc`, `/config/skills`, `/config/kernel`,
  `/config/client`, and `/config/midi` are sibling mount points in the kernel
  mount table (`mounts.toml`, `--config-root`, or `--mount`). `/config` itself
  has no backing store, and the host's `/etc` remains a plain read-only host path.
- **Seeds and reseeding (`assets/defaults/`):** Shipped defaults are embedded
  at compile time from `assets/defaults/`. On a fresh tree, boot seeds missing
  files. When deploying changes to `assets/defaults/rc/`, materialize them onto
  the host with `kaijutsu-server rc reseed [--force]`. Without `--force`,
  reseed installs new files and reports any host files that differ from the
  seed without overwriting them.
  `rc reseed --diff [--dir <path>]` only reads: it prints how the installed
  tree differs from the shipped defaults as unified diffs (installed is the
  old side) and writes nothing, not even a missing directory. It sorts paths
  into missing, absent on purpose (`.keep`), differs, kept divergence, type
  or symlink changes, retired, local-only, character authority, and an
  unchanged count. A character's `authority.toml` and `config-writes.toml`
  are named with their status only; their contents are never read. A
  two-way diff does not show which side changed, and nothing is merged. It cannot be combined with `--force`.
  Inside the tree, symlinks are compared by target and never followed; the
  root itself may be a link. A missing root prints a count, not every file.
  Shared Markdown guides under `/config/skills` follow the same seed contract
  via `kaijutsu-server skills reseed [--force]` and `skills reseed --diff`
  (using `SKILL.md.keep` to preserve local edits or removals).
- **Local kernel config (`/config/kernel`):** Holds `gate.toml`, `mcp.toml`,
  `theme.toml`, `distillation.md`, and `continuation.md`. Because local config
  points at host secrets and local endpoints, `rc reseed` never overwrites
  `/config/kernel`. Use `kj config list|show|reset` to inspect or explicitly
  restore embedded defaults.
- **Read-only to characters:** every tree reads for everyone and changes only
  for the person's own client (`user` key), the rc lifecycle, and `kj rc
  add|rm` for a `house` holder at canonical script paths only. `kj config
  reset` meets the caller's reach like a file write. A character changes
  `/config` only where a person granted it in the host-only
  `rc/<character>/config-writes.toml` (`docs/character-authority.md`,
  Config writes). A model that should change its rc files asks its person,
  or the person grants that directory.

## RC directories and lifecycle verbs

A context has no type; it runs the lifecycle scripts in its performer's
`rc_dir` (`/config/rc/<rc_dir>/<verb>/`). A context with no performer runs no
rc.

### Shipped archetypes and characters (`assets/defaults/rc/`)
Each top-level directory except `collaborator/`, `lib/`, `mcp/`, and `person/`
ships a character of the same name, which `kaijutsu-server bootstrap` creates
when it is missing (`seed_scripts::shipped_characters`). Adding a directory
ships a character.

Houses compose and customize shipped archetypes in three ways:

1. **Cast a house character onto an archetype:** create a character whose
   `rc_dir` points at a shipped archetype (for example `--rc 'actor'` or
   `--rc 'supervisor'`), keeping character identity and host-only
   `authority.toml` separate from the shared scripts.
2. **Compose a new directory with symlinks:** link unchanged lifecycle scripts
   and guides from `/config/rc/lib/` or another archetype (as `astra/` does
   over `supervisor/`), owning only the files that differ.
3. **Edit in place with `.keep`:** modify an installed file directly and place
   `<filename>.keep` beside it so neither `rc reseed` nor `rc reseed --force`
   overwrites it. Review drift with `kaijutsu-server rc reseed --diff`.

- `person/`: root characters (persons). Grants operator and house capabilities
  without `drive`; runs no model turns.
- `supervisor/`, `actor/`: the core characters — `supervisor` coordinates and keeps
  state, `actor` is the pure general-assistant archetype for bounded work from
  investigation through verification. Both split loop stance (`S00-stance.md`)
  from Kaijutsu mechanics (`S05-env.md`). `actor/` stays general-purpose: its
  stance and environment carry no coding, cargo, or worktree specifics.
- `coder/`: `actor`'s coding specialization. It owns its coding stance and
  environment, links `actor`'s binding and `done` hook plus the shared `lib/`
  lifecycle scripts, and adds `S30-build-cache.kai` (one shared
  `CARGO_TARGET_DIR`) and `S31-worktree.kai`, which sets `KJ_WORKTREE_ROOT` to
  `$HOME/src/wt` at create unless the caller already set one. Override the root
  with `--env 'KJ_WORKTREE_ROOT=<dir>'` at create or by editing the installed
  `S31-worktree.kai`. Its `rc.toml` declares `[supervise] spawnable = true`.
- `reviewer/`: `actor`'s read-only review specialization. It owns its review
  stance and environment, binds only the read-only file tool alongside the
  shell, task, search and turn capabilities (no `builtin.file:edit`,
  `builtin.file:write`, or `editor`), links the shared `lib/` lifecycle
  scripts and the actor `done` hook, and shares `S30-build-cache.kai` so
  verification builds reuse `CARGO_TARGET_DIR`. It ships no `S31-worktree.kai`:
  a reviewer inspects existing checkouts and sibling worktrees without
  creating them. Its `rc.toml` declares `[supervise] spawnable = true`.
- `steward/`: on-demand configuration advice and catalog tuning for a person.
  It ships `spawnable = false` and `human_only = true`. Its create scripts
  load the shell, tool search and `done`, but no host execution, file tools,
  build cache, worktree setup or supervisor notification hook. The scripts
  do **not** grant `catalog`. Set up the [character's host authority](character.md#configuration-steward)
  before first create. `kj skill read 'steward-tuning'` covers routine changes.
- `astra/` shares the supervisor environment, loadout, and lifecycle scripts
  under its own stance. To personalize it, edit the installed
  `astra/create/S00-stance.md` and put a `S00-stance.md.keep` beside it so
  neither reseed mode replaces it. `S00-stance.kai` is what loads it: a
  `.keep` beside an absent `S00-stance.kai` silences the shipped stance in
  both modes, which suits an install that loads its own prompt from another
  script. See [Astra](astra.md) for the console
  setup and verification plan.
- `banto/`, `companion/`, `storyteller/`, `musician/`, `toolie/`, `assistant/`,
  `chomosuke/`, `council/`, `guardian/`: other shipped model characters.
  `banto` supervises long-running work and review queues (`S00-stance.md` +
  `S05-env.md`). It holds supervise, drive and drift for coordination.
  It retains a writable kaish shell for gated reports and handoffs.
  Its loadout omits host execution, file edit and write tools, binding
  administration, operator, configuration, transport, system and house.
  Use the human console for these operations. Existing contexts keep their
  bindings until rebuilt. Inspect local gate overrides separately.
  `guardian` holds the review stance for gate guardians.
  (Retired rc directories are named by a plain `rc reseed` and moved aside on
  `rc reseed --force`, which refuses while any character's rc dir still names
  a retired directory; repoint it with `kj character set <name> --rc <dir>` or
  keep the directory with a `.keep` file.)
- `judge/`: council judge shadow character (runs no chat turns and binds no
  tool loadout).
- `mcp/`: characters for external MCP bridge sessions (`kaijutsu-lead`).
- `lib/`: shared script bodies (`create/`, `fork/`, `drift/`, `submit/`,
  `archive/`, `hooks/`). Character directories link to `/config/rc/lib/...` via
  symlinks so a single edit in `lib/` reaches every character that shares it.

### Lifecycle verbs and execution order
The kernel runs scripts in `/config/rc/<rc_dir>/<verb>/`. A filename starts
with an optional `S` and one to three digits, followed by `-name.kai`.
The kernel sorts filenames lexically after stripping only the leading `S`:
`S00-first.kai`, `100-middle.kai`, `S20-last.kai`. Padding matters.

`S10-bind.kai` and `10-bind.kai` occupy the same slot. If both exist, the
kernel rejects the verb before running any script. Use `kj rc show` and
`kj rc rm` with the exact paths to inspect and remove the unwanted copy.
Reseeding keeps the installed spelling; it does not rename shipped files.
Shared library paths and Markdown companions are literal. If a script derives
its companion name from `$0`, check that the matching `.md` file exists.

Lifecycle events:

| Verb | When it runs | Typical work |
|---|---|---|
| `create` | `kj context create` or bootstrap | Author stance (`S00-stance.kai`) and runtime env (`S05-env.kai`), bind loadout (`S10-binding.kai`), seed handoff/predecessor/arrival/datetime/orientation/house rules (`S16`–`S36`), install shell guard (`S45`), build council contexts (`S50`). |
| `fork` | `kj fork` | Mark cache breakpoint (`S30`), refresh datetime (`S40`), build council contexts (`S50`). |
| `attach` | `kj attach` | Per-attach hooks on the target context. |
| `drift` | `kj drift push` / `flush` / `pull` / `merge` | Prompt-cache maintenance (`S40-cache.kai`) or opt-in turn wake. |
| `submit` | Before a turn a person starts by submitting a compose draft; drives (`kj drive`), ticks, and drift wakes run none | Per-turn notifications (e.g., companion one-turn handoff view, storyteller reminders). |
| `tick` | Beat scheduler tick on an attached track | Musician phrase drive (`S10-drive.kai`), companion check-in/rotation, banto supervision (`S10-watch.kai`). Operators persist a watch track across restarts with `kj transport autostart on --track '<track>'`. The shell acts as the system principal for the context it serves; filters such as `kj ledger list --answerable` and `kj board recent --others` judge by that context's performer, and `privileged` grants no authority there. |
| `rotate` | Beat scheduler page-turn | Periodic context rotation. |
| `archive` | Before `kj context archive` or `kj character retire` commits | Leave the clock: the companion detaches from its track (`S10-detach.kai`). |
| `done` | After an autonomous turn ends | Tell the supervisor how it ended and wake it (actor `S10-notify.kai`). Driven actor seats such as `actor`, `coder`, and `reviewer` ship this hook and load `builtin.turn:done`; interactive collaborator seats (`gemini`, `claude`, `astra`, `collaborator`) load no `done` tool and ship no hook. |

For a worked example of how `create`, `tick` and `rotate` can give two
players different views of a shared track, see [What can I still change?](musician.md).

### `rc.toml`: what a directory declares

An rc directory may declare client-driven sessions in `rc.toml` at its root:

```toml
[sessions]
placement = "client"
```

`kj session attach` reads `/config/rc/<rc_dir>/rc.toml` when it creates a
session's context. With the declaration, the context is client-driven: it
gets the character's slots except `model` and `distill`, its placement is
stored as `client` for its life, and its session binding is written in the
same transaction, before the create scripts run. The kernel runs no turns in
it (`docs/contexts.md`, "Agent sessions"). A subagent takes its session's
stored placement. No `rc.toml`, or none with `[sessions]`, keeps kernel
placement. An unknown key, a `placement` other than `"client"`, or a file the
kernel cannot read refuses the attach with exit 1, names the file and the
key, and creates nothing. `claude/` and `gemini/` ship this declaration.
Non-force reseed installs a missing `rc.toml` and preserves a local override.
The declaration affects new session contexts, not native `kj context create`
or contexts that already exist.

An rc directory may also declare whether an operator-less supervisor seat may
create characters running it:

```toml
[supervise]
spawnable = true
```

`kj context create` reads this when the caller lacks `operator`. A directory
with no `rc.toml`, or none with `[supervise]`, is spawnable only when its name
is `actor` (backward compatibility). `spawnable = false` refuses; an unknown
table or key, a missing `spawnable`, a non-boolean value, or any read or parse
error refuses the create (fail closed), naming the file and key. `actor/`,
`coder/`, and `reviewer/` ship `spawnable = true`; `supervisor/`, `astra/`,
`banto/`, `person/`, `mcp/`, and other non-worker seats stay non-spawnable.

To accept only a person's direct requests over drift, ping and drive, add:

```toml
[input]
human_only = true
```

These commands check the recipient's live rc directory. With `human_only`,
`kj drift push` (including staged and actor-addressed sends), `notify`,
`merge`, `kj ping` and `kj drive` refuse a model or agent, even when it acts
for a person. Flushing a queue also checks the original author. The sender
must be a live root character using a verified owner session, and the usual
capability and target checks still apply. For example, the shipped `person/`
has no `drive`; the person can submit a prompt directly instead.

Omitting `[input]` or setting `human_only = false` leaves the existing rules
in force. An invalid declaration refuses delivery. `human_only` guards only
these drift, ping and drive commands. It does not restrict cross-context
writes with `kj block create -c` or handoff notes with `kj handoff note --for`.

`kj binding profile 'session'|'native'` exits 1 when the profile does not fit
the stored placement, so a create script grants a profile only after the
kernel accepts it:

```sh
kj binding profile "${KJ_PLACEMENT:-native}" && kj binding allow 'exec'
```

Every lifecycle of a client-driven context (create, `kj context rebind`,
drift, archive) sets `KJ_PLACEMENT=session` from the stored placement. A
client-driven context is never forked or rotated. An attach to one whose
newest create run failed reports it in `.data.create_lifecycle`; read the
run with `kj ledger runs '<run-id>'`.

### `.kai` scripts vs. `.md` companion data
- Only matching `.kai` files execute. Before running a verb, the kernel
  snapshots the `.kai` programs and records a durable run in `rc_runs` and
  `rc_run_scripts`.
- `.md` files are data, never executed directly. Stance and primer scripts read
  their companion `.md` file at execution time:
  ```sh
  cat "${0%.kai}.md" | kj context instruction add
  ```
- Scripts receive `KJ_CHARACTER` (performer name), `KJ_RC_DIR`,
  `KJ_PLACEMENT=session` in every lifecycle of a client-driven context
  (information only; `kj binding profile` reads the stored placement), context
  environment variables (`kj context env`), `ROTATED_FROM` (on rotation), and
  verb-specific variables (`KJ_PARENT_BLOCK_COUNT` on `fork`,
  `KJ_ROTATE_MODE` on the successor's `create` after rotation: `fresh`,
  `migrate`, or `compact`; submit/tick facts;
  `KJ_DONE_STATUS`, `KJ_DONE_FEEDBACK`, `KJ_TURN_ID`, `KJ_INPUT_BLOCK`,
  and `KJ_OUTPUT_BLOCK` on `done`). The input names the block the turn started
  from. An autonomous drive with a prompt anchors its turn at that prompt.
- A context's environment variables reach a script, and a hook body, as shell
  variables. None is
  exported to a program the script starts, and `PATH`, `HOME`, `PWD`, `OLDPWD`
  and `IFS` keep the host's values: a lifecycle script writes as a person, a
  hook guards a call, and the context stores what its own seat chose. A script that wants a program to
  see one exports it itself.

### The `done` verb
The kernel fires `done` once for each autonomous turn that ends, with
`KJ_DONE_STATUS` set to how it ended: the model's own report from the `done`
tool (`done`, `blocked`, `gave_up`, `refused`, with its feedback in
`KJ_DONE_FEEDBACK`), or `ended`, `max_tokens`, `max_iterations`, `declined` (the
provider refused the request; no feedback, so its words stay out of the
context that hears of it), or `failed` when the turn stopped without one. A turn that never started because startup
failed reports `failed`. A canceled turn and a turn a person prompted fire
nothing. The context stays live, so a supervisor that finds the work going well
drives it again with `kj drive '<actor>' --prompt '<brief>'`. The actor seed pushes the
report to `.supervisor` and runs `kj drive .supervisor --if-idle`: a supervisor in a turn
reads the drift after its next tool round, and an idle supervisor takes a turn.
The `done` tool and hook belong to driven actor seats such as `actor`, `coder`, and `reviewer`;
interactive collaborator seats (`gemini`, `claude`, `astra`, which shares the supervisor
binding, and the review-only `collaborator`) neither grant `builtin.turn` nor ship a
`done/` script. Removed `gemini` and `claude` `done` hooks are named as retired seeds in
both spellings (`S10-notify.kai` and the bare `10-notify.kai` alias), so `rc reseed --diff`
reports them and `rc reseed --force` removes them unless a `<path>.keep` beside one
preserves it. The `collaborator/create/S10-binding.kai` change needs a reseed refresh on
upgrade: `rc reseed --diff` reports the diverged binding and `rc reseed --force` replaces
it (unless kept with a `.keep`).

## System prompt assembly (`llm/system_prompt.rs`)

At the start of each model turn, the kernel assembles the system prompt and
reuses it for subsequent requests in that turn.

1. **Stored system instruction blocks.** The kernel joins non-excluded,
   non-ephemeral, non-draft blocks with `Role::System` and `BlockKind::Text`
   using `\n\n` in document order.
2. **Runtime `<situation>` block.** The kernel appends a snapshot of context
   state and identities from turn start.
   ```xml
   <situation>
     <context id="019abc..." label="lead" state="live"/>
     <model provider="deepseek" name="deepseek-chat"/>
     <performer id="019def..." name="supervisor"/>
     <supervisor id="019000..." context="ann" character="ann"/>
   </situation>
   ```

### Stance register and live edits
- Shipped stances (`S00-stance.md`) use direct second-person (`you`) and follow
  the cybernetic coupling rules in `docs/writing.md`, "Cybernetic stance":
  position and authority, observables, effectors, and verification — without
  pushing a forced persona. Kaijutsu runtime mechanics live in `S05-env.md`
  (`<environment>`), and workspace `AGENTS.md` lives in `S36-house-rules.kai`
  (`<house_rules path="...">`).
- Shipped rc directories include no model-specific prompt nudges. To add a
  local model-specific adjustment on a host, drop a script such as
  `/config/rc/<rc_dir>/create/S08-local-tuning.kai` that reads the resolved
  model and appends a stored instruction block:
  ```sh
  model="$(kj context info --json | jq -r '.model // ""')"
  case "$model" in
    *some-model*) printf '%s\n' '<local note>' | kj context instruction add ;;
  esac
  ```
- `kj context instruction list|show|add|edit` and `kj stage exclude '<id>'`
  modify the stored instruction blocks of a live context and take effect on its
  next turn.
- Editing a file under `/config/rc/` changes future lifecycle runs and newly
  created or rotated contexts; it does not rewrite instruction blocks already
  stored in existing contexts.

## Kaish execution and hooks

- **`EmbeddedKaish` (`runtime/embedded_kaish.rs`):** Wraps the kaish kernel per
  context, wiring VFS mounts, file buffer cache, per-context `JobManager`,
  output preview limits (`PREVIEW_LIMIT_BYTES`), `HOME`/`PATH`, and W3C trace
  context.
- **Shell file operations.** Add `kaijutsu_kernel::shell_file=info` to the
  server's `RUST_LOG` filter to follow successful operations on mounted
  files as they finish. Records carry the operation, path, session, context,
  requester, and performer. A rename includes both paths. A redirect can
  open a file and write its output in separate operations. A program that
  opens a host file itself bypasses the shell backend.
- **Workbench diffs.** An agent's shell tool call or a recorded interactive
  command can create and update a diff while it runs. Kaish captures
  successful text writes, appends, and patches under the writable
  `~/src` mount and directories configured with `--rw-mount` or
  `[workspace].rw`. The first pending change starts a 100 ms window.
  The kernel drains pending changes when the command finishes, including
  after cancellation. Each command owns one diff block per changed path.
  Another writer's edit starts a separate section if the next write sees
  different file contents. The context change feed delivers updates and a
  reconnecting client recovers the current patch from the context snapshot.
  Each text snapshot can contain up to 256 KiB. A later uncaptured write to
  a tracked file marks the patch incomplete. Scratch files on the default
  `/tmp` mount, symlink aliases, and files opened directly by host programs
  fall outside this capture path. File renames and removals appear in the
  server's shell file trace.
  Commands keep up to 8 MiB of recent file snapshots in memory. Older
  snapshots go in a private directory under `workbench-spill` beside the
  kernel's `cas` directory. Command completion removes it. A server crash
  can leave a directory there.
- **Host execution policy (`runtime/context_shell.rs`):** Controlled by the
  context's loadout. Contexts with the `Exec` capability run with
  `ExternalExec::Allow`; read-only contexts (`toolie`, `musician`) run with
  `ExternalExec::LookupOnly` and a builtin read-only `git` tool.
- **Shell escape guard (`S45-shell-guard.kai`):** Every shipped character that
  grants `Exec` installs the `shell-escape-guard` `pre_call` hook on
  `shell`. Its hook body lives at `/config/rc/lib/hooks/shell-guard.kai`
  and is read fresh from `/config` on each call, inspecting `KJ_TOOL_PLAN` to
  refuse unnecessary `sh -c` / `bash -c` wrappers and suggest native kaish or
  `kj` commands. If the context's working directory no longer exists, the
  shell call returns an error instead of opening an ask. The kernel moves the
  context to the nearest existing parent below `/`, or clears the working
  directory if no such parent exists. The refused command does not run.
