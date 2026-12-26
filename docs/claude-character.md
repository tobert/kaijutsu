# The `claude` character

Status: built. `assets/defaults/rc/claude/` ships the stance, both
loadouts and `rc.toml`; `crates/kaijutsu-kernel/tests/claude_character.rs`
covers them. `character.toml` is not built. Converting an installation is the
operator steps under "Activation order".

`claude` is one non-root identity with two performance environments:

- **Bridged.** A Claude Code session connects through `kaijutsu-mcp` with its
  own key. The client is the model. The kernel records, routes, and gates;
  it runs no inference in these contexts.
- **Native.** A context inside the kernel, performed by `claude` on a Claude
  model the operator chooses (Opus or Fable). It should feel like
  Claude in Claude Code: the stance carries that voice and working norms, and
  the loadout is a model-named character's broad seat: every instance and
  facade bound, a few tools loaded, `tool_search` for the rest.

The character names who acts. The context's persisted placement decides where
inference runs. The rc loadout and gate layers decide what the context may do.

## Status

Persisted placement, the turn-start refusal, the ping outcome, the rotation
refusal and the shipped rc directory are built and tested. Grants come from
the character's `authority.toml` (`docs/character-authority.md`). Not built:
`character.toml` model selection.

## Scope: opt-in per rc directory

Only an rc directory that declares client-driven sessions gets the new
placement. `rc/claude/` declares it; `rc/mcp/` does not. Sessions performed by
every other bridge character keep today's behavior exactly. Extending the
placement to `mcp` is a separate change, brought to review with compatibility
evidence.

### Declaring client-driven sessions

An rc directory declares client-driven sessions in `rc.toml` at its root,
`/config/rc/<rc_dir>/rc.toml`:

```toml
[sessions]
placement = "client"
```

`kj session attach` reads the performer's `rc.toml` from the live rc tree
when it creates a context. With no `rc.toml`, or no `[sessions]` table, the
session keeps today's behavior. An unknown table, an unknown key, or a
`placement` other than `"client"` refuses the attach with exit 1, names the
file and the key, and creates no context and no `agent_sessions` row. The
declaration is generic to agent sessions: any agent host (`claude-code`,
`codex`, an Antigravity bridge) gets the placement when its performer's rc
directory declares it. `rc.toml` holds rc-directory behavior only; bootstrap
metadata such as the model lives in `character.toml`.

## Kernel change: persisted placement decides inference

1. **Persisted placement.** Add `CharacterPlacement::Session { performer,
   senpai }`. When the performer's rc directory opts in, `kj session attach`
   creates its context with it. Creation copies the character's slots except
   `model` and `distill`, and writes `placement = client` on the context row
   and the `agent_sessions` row in one transaction, before create scripts run.
   The placement is immutable for the life of the context. Subagent contexts
   of a session are created with the same placement.
2. **Grants follow the persisted placement, never the environment.** Create
   scripts see `KJ_PLACEMENT` for information only. A binding script requests
   a profile (`session` or `native`); the kernel compares the request with
   the persisted placement and refuses a mismatch with exit 1 and the fix
   named. A user-set `KJ_PLACEMENT` grants nothing.
3. **No kernel turns in a client-driven context.** The turn-start path refuses
   with: `context <ctx> is driven by an external client and runs no kernel
   turns; send content with kj drift push`. This covers drive, `done`
   notifications, and drift wake scripts.
4. **Ping states the outcome.** `kj ping` to a client-driven context starts no
   turn and returns `{"client_driven": true, "turn": "none"}`, exit 0, so an
   actor's `done` script stays green. It does not claim delivery: nothing is
   written. Content goes by `kj drift push`. There is no automatic socket send.
5. **Rotation is refused before mutation.** `kj context rotate` on a
   client-driven context exits 1 before any write and names the fix: end the
   client session and attach again. A turn-start check alone cannot cover
   rotation, which re-copies the character's current model.

## Authority

Grants come from `rc/claude/authority.toml` on the host
(`docs/character-authority.md`). The file is the ceiling; rc scripts cannot
widen it.

```toml
version = 1

[client]   # bridged sessions
grants = ["*", "facade:*", "drive", "drift", "transport", "exec", "editor", "cc"]

[native]   # kernel-run contexts
grants = ["*", "facade:*", "drift", "drive", "fork", "editor", "transport"]
optional = ["exec", "house"]   # the console turns one on for one context
```

- **Client:** no `fork` (`kj fork` refuses a client-driven context, and a
  subagent attaches through the session instead), no `house`, no `operator`,
  no config-write, no system.
- **Native:** every instance and facade, and `transport`, so it can join a
  track. No `cc`, no `operator`. `exec` and `house` are off
  until the console enables one for one context (`kj binding allow 'house'
  '<ctx>'` before music, for `kj play`, `kj audio` and `kj midi`); neither is
  inherited from a bridged session, and an activated optional grant does not
  follow a fork. Neither placement grants `builtin.turn`: `claude` is an
  interactive collaborator seat and closes a turn with a plain reply
  (`docs/rc.md`, "The `done` verb").
- **`gate.toml`:** `[rc.claude]` starts from `[rc.mcp]`. Neither sets `uncovered`,
  so a statement no key covers goes to the guardian.

## The shipped rc directory: `assets/defaults/rc/claude/`

It follows `rc/gemini/` script for script.

- `create/S00-stance.md`: native stance, written by Claude in its own voice.
  Session-placed contexts skip it; Claude Code has its own system prompt.
- `create/S05-env.md`: runtime mechanics, including tool search and music.
- `create/S10-binding.kai`: requests the profile matching its placement and
  binds the loadouts above. Neither profile loads `done`; no `done/` hook
  ships, since the `done` hook belongs to driven seats (`actor`, `coder`).
- `S45-shell-guard` and `S50-council-seats`, as the seed tests require.
- `rc.toml`: `[sessions] placement = "client"`.
- No keys, host names, paths, or credentials in any seed file.

## Model choice

Bootstrap gives every chat character the single bootstrap model, with `judge`
special-cased by name. Replace the special case with `character.toml`. The
file is optional; bootstrap reads only the keys above and fails closed,
naming the file and key, on an unknown key or a bad value. `claude` ships
with `model = "none"`, so a fresh install has a bridge-ready `claude` that
runs no inference until an operator chooses a model:

```sh
kj character model set 'claude' 'anthropic/claude-haiku-5-5'
```

`kj character model unset 'claude'` reverses it for contexts created after
the unset. Existing contexts keep the model slot they were created with.

## Installations

- **Fresh:** `kaijutsu-server bootstrap` creates `claude --rc claude` with no
  model. Binding its key stays a host-only manual step (`kaijutsu-server
  add-key '<file>' --as claude`; `claude` is not a root, so no `--role` is needed).
- **Existing:** `kaijutsu-server rc reseed` installs `rc/claude/` where it is
  absent and leaves local edits alone. `rc reseed --force` restores shipped
  content over local edits, so an installation with a customized
  `rc/claude/` runs it without `--force`. Bootstrap and `kj character
  create` leave an existing `claude` row unchanged. An existing `claude` with
  rc `mcp` keeps working as a bridge character. Give it a model only after it
  moves to rc `claude`; see "Open questions" for the proposed guard.

## Activation order

Each step has a one-command reverse.

1. Land the kernel change and `rc/claude/`. Inert: no character uses the rc
   directory, and `rc/mcp/` does not opt in.
2. Per installation: write `rc/claude/authority.toml` on the host, then
   `kj character set 'claude' --rc 'claude'` (reverse: `--rc 'mcp'`). New sessions are client-placed with the bridged profile,
   which is narrower than `mcp`: they lose `operator`, `house`, config-write,
   and system. Existing contexts keep their loadout.
3. Per installation, optional: `kj character model set 'claude' '<model>'`
   (reverse: `unset`, for future contexts).

## Routing

- Content: `kj drift push '<ctx>'` under existing routing. A bridged context
  surfaces drifts to its client through the hook mirror on the next prompt.
- Wake: `kj ping '<ctx>'`. A native context takes a turn; a client-driven
  context reports that no turn started.
- Ack: drift to the sender's context, then ping it.

## Tests

Each test fails when the guarantee it names is removed.

- Ping, drive, `done`, drift wake: no turn starts in a client-placed context
  whose performer has a model.
- Rotate refuses a client-placed context, and the context row, slots, and
  binding are unchanged afterward.
- A client-placed context has no `model` slot; a native context of the same
  character has one.
- A binding script requesting `native` in a client-placed context, or with
  `KJ_PLACEMENT` forged, gets no native grants.
- Reattach of the same session returns the same context; archive and
  replacement create exactly one new context; subagents inherit the
  placement.
- A failed insert of the context and its `agent_sessions` row leaves neither
  row, and a retry creates exactly one context. A create script that fails
  leaves the context bound (rc scripts never roll back); a reattach returns
  that context and reports the failed create lifecycle in its reply text and
  in `.data.create_lifecycle`, so partial grants never read as healthy. After
  a failed client insert, a live context that only holds the session's label
  is never bound to the session.
- `kj fork` from a client-placed context refuses and writes nothing; a
  subagent attaches through the session.
- Mirror writes (User, Model, and System blocks from the hook mirror) land in
  a client-placed context and start no turn.
- `rc/mcp/` sessions are unchanged: same slots, grants, and ping behavior as
  before the change.
- `kj session attach` with no `rc.toml` or no `[sessions]` table behaves as
  before; a valid declaration places the session on the client; a malformed
  one refuses and creates no context and no `agent_sessions` row.
- Bootstrap fails closed on an unknown `character.toml` key or a bad model
  value, and creates `claude` with no model from a good one.
- Seed tests pass with `rc/claude/`; reseed without `--force` leaves a
  modified `claude/create/S00-stance.md` unchanged.

## Open questions

- Should a native `claude` context drift to a bridged context of the same
  character directly, or only through its supervisor?
- **Known door: kernel-placed contexts under a client context.** A judge
  shadow or an actor created under a client-driven context gets the kernel
  placement and its performer's model; only subagents attached through the
  session inherit the client placement. Decide whether such children should
  be refused, client-placed, or left as they are.
- **A guard against a privileged native identity.** Proposal: `kj character
  model set` refuses a character whose rc directory is `mcp`, or any rc
  directory without a native profile, and names the fix: `kj character set
  '<name>' --rc 'claude'` first. Without it, an `mcp` character given a model
  performs native contexts with the `mcp` loadout, which includes `operator`.
  The guard changes existing behavior, so it goes to a separate review with
  compatibility evidence.
