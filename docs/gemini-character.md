# The `gemini` character

Status: rc directory and documentation built on branch `feat/gemini-character`
(based on `character-authority`). Host `authority.toml`, host `rc.toml`, SSH
key provisioning, and live Antigravity cutover are operator steps; none of them
ship active in the repository.

`gemini` is one non-root character with two performance environments, following
the dual-mode placement model (`docs/claude-character.md`) and character
authority contract (`docs/character-authority.md`):

- **Bridged (`client` placement).** An Antigravity (`agy`) session connects
  through `kaijutsu-mcp` with its own SSH key. The external client runs
  inference and its own sandboxed workspace tools. The kernel mirrors hooks,
  delivers drifts via `PreInvocation` `injectSteps`, routes messages, and
  enforces authority without running kernel turns.
- **Native (`kernel` placement).** A context inside the kernel performed by
  `gemini` with an operator-chosen model and a minimal tool loadout.

## Collaboration stance

`gemini` acts as a peer collaborator for cross-cutting research, contract
synthesis, and verified implementation. It complements `astra` (daily senpai)
and `claude` (peer dual-mode engineer) without copying either role:

- Read primary code, schemas, contracts, and tests across boundaries before
  proposing edits.
- Separate observed output, inference, and unknowns; surface conflicts with
  exact citations early.
- Carry bounded, reversible work through red-green verification without pausing
  for routine confirmation; stop at genuine decisions, blocked gates, or
  conflicting edits from another player.
- Keep authority minimal by default; escalate live administration, host policy
  edits, and irreversible actions to the person or senpai.

The native stance lives in `assets/defaults/rc/gemini/create/S00-stance.md`
(loaded only in native contexts) and runtime mechanics in
`assets/defaults/rc/gemini/create/S05-env.md`.

## Shipped rc directory (`assets/defaults/rc/gemini/`)

Adding `assets/defaults/rc/gemini/` ships `gemini` in
`seed_scripts::shipped_characters()`. Each script respects persisted placement
through `KJ_PLACEMENT` and `kj binding profile`:

| Path | Native (`kernel`) | Bridged (`client`) |
|---|---|---|
| `create/S00-stance.kai` + `.md` | Authors `S00-stance.md` as `System/Text` | Skips (`KJ_PLACEMENT=session`) |
| `create/S05-env.kai` + `.md` | Authors `S05-env.md` as `System/Text` | Skips (`KJ_PLACEMENT=session`) |
| `create/S10-binding.kai` | Verifies `kj binding profile 'native'`, binds minimal native fallback loadout, loads `shell`, `tool_search`, `done`, `read`, `edit` | Verifies `kj binding profile 'session'`, binds minimal client fallback loadout, loads no provider tools |
| `create/S11-person-input.kai` | Sources `lib/create/S11-person-input.kai` (`facade:edit_input`, `facade:submit_input`, `facade:commit_capture`) | Skips (`KJ_PLACEMENT=session`) |
| `create/S16-handoff.kai` | Symlink to `lib/create/S16-handoff.kai` | Same |
| `create/S17-predecessor.kai` | Symlink to `lib/create/S17-predecessor.kai` | Same |
| `create/S18-arrival.kai` + `.md` | Symlink to `lib/create/S18-arrival.kai` with routes `astra` and `banto` | Same |
| `create/S20-cache.kai` | Symlink to `lib/create/S20-cache.kai` | Same |
| `create/S25-datetime.kai` | Symlink to `lib/create/S25-datetime.kai` | Same |
| `create/S36-house-rules.kai` | Sources `lib/create/S36-house-rules.kai` (`AGENTS.md`) | Skips (`KJ_PLACEMENT=session`) |
| `create/S45-shell-guard.kai` | Symlink to `lib/create/S45-shell-guard.kai` | Same |
| `create/S46-commit-guard.kai` | Symlink to `lib/create/S46-commit-guard.kai` | Same |
| `create/S50-council-seats.kai` | Symlink to `lib/create/S50-council-seats.kai` | Same |
| `drift/S40-cache.kai` | Symlink to `lib/drift/S40-cache.kai` | Same |
| `fork/S30-cache.kai`, `S40-datetime.kai`, `S50-council-seats.kai` | Cache, datetime, council seats on fork | Client contexts refuse `kj fork` |
| `done/S10-notify.kai` | Reports autonomous turn completion to `.senpai` and wakes a model senpai with `kj drive .senpai --if-idle \|\| true` | Client contexts run no kernel turns |

### Why `authority.toml` and `rc.toml` are not shipped active

1. **No shipped `authority.toml`.** `kaijutsu-server rc reseed` installs any
   missing shipped file. Shipping `authority.toml` in `assets/defaults/rc/gemini/`
   would convert and latch `gemini` on every host at the next reseed without
   operator review (`docs/character-authority.md`, "Opting in"). The operator
   authors `<config-root>/rc/gemini/authority.toml` by hand on each host.
2. **No shipped `rc.toml` yet.** `seed_scripts` currently collects only `.kai`,
   `.md`, and `.json` files. Until `.toml` seeding is decided, the operator
   writes `<config-root>/rc/gemini/rc.toml` on the host alongside
   `authority.toml`.

## Intended host files

### Host `rc.toml` (`<config-root>/rc/gemini/rc.toml`)

Opt `gemini` MCP sessions into persisted client placement so bridged sessions
receive no `model` or `distill` slot and refuse kernel turns, `kj fork`, and
`kj context rotate`:

```toml
[sessions]
placement = "client"
```

### Host `authority.toml` (`<config-root>/rc/gemini/authority.toml`)

Minimal per-placement grants, with no inherited administration (`operator`,
`house`, `admin`, `config-write`, `system`, `transport`, `cc`, `*`, and
`facade:*` are all omitted). Once this file exists on the host, the kernel
writes the placement's `grants` at context creation and enforces the ceiling on
every check. `S10-binding.kai` runs under `set -e`: its `kj binding profile`
fails closed on a placement mismatch, and each `kj binding allow` repeats a
grant. A file narrower than the shipped loadout fails the rc create
lifecycle loudly: the context is still created, with the file's grants but
without the tools `S10` would have loaded, and the reply to `kj context
create` or `kj session attach` warns that the lifecycle failed and names the
refused entry, placement, and file (also as `authority_denials` in its data),
never a script's output. Narrow the local `rc/gemini/` scripts
to match (`rc reseed` leaves local edits alone), then archive the context
and create it again, or load its tools by hand with `kj tool load -c`. A missing or unusable file, or one without the
placement's table, is different: the create is refused and no context
exists.

```toml
version = 1

[native]
grants = [
  "facade:shell",
  "facade:edit_input",
  "facade:submit_input",
  "facade:commit_capture",
  "builtin.file",
  "builtin.tasks",
  "builtin.tool_search",
  "builtin.turn",
  "drift",
  "drive",
  "fork",
  "editor",
]
optional = ["exec"]

[client]
grants = [
  "facade:shell",
  "builtin.file",
  "builtin.tool_search",
  "drift",
  "drive",
  "editor",
]
optional = ["exec", "senpai"]
```

Why each boundary is drawn here:

- **Native `[native]`:** Allows VFS inspection and editing (`builtin.file`),
  kaish/`kj` verbs (`facade:shell`), person conversation (`facade:edit_input`,
  `facade:submit_input`, `facade:commit_capture`), task tracking
  (`builtin.tasks`), tool discovery (`builtin.tool_search`), autonomous turn
  closure (`builtin.turn`), coordination (`drift`, `drive`, `fork`), and
  `kj vi` saves (`editor`). Host subprocess execution (`exec`) is off by default
  and turned on per context only from the human console (`kj binding allow
  'exec' '<ctx>'`).
- **Bridged `[client]`:** Allows `kj` coordination and VFS reads through
  `kaijutsu-mcp` (`facade:shell`, `builtin.file`, `builtin.tool_search`,
  `drift`, `drive`, `editor`). Omits `fork` (client contexts refuse forks),
  `builtin.turn` (no kernel turns), compose-input facades (input arrives in
  Antigravity), and `cc` (Claude Code specific). `exec` stays optional because
  Antigravity runs workspace commands in its own sandbox; `senpai` stays
  optional in case an operator explicitly enables direct-kohai supervision on
  one bridged session.

### Proposed local `gate.toml` section (`/config/kernel/gate.toml`)

Keep `uncovered = "ask"` rather than inheriting `[rc.mcp]`'s
`uncovered = "allow"`:

```toml
[rc.gemini]
uncovered = "ask"
allow = [
  "kj drift push",
  "kj handoff note",
  "kj context rotate",
  "kj fork",
]
```

Existing installations keep their local `/config/kernel/gate.toml`; review any
guardian binding (`kj character set 'gemini' --guardian '<guardian>'`) before
enabling unattended native turns.

## Continuity and memory

- **Kernel handoff log:** `S16-handoff.kai` injects the latest 12 notes from
  `gemini`'s character handoff log at context create. Record durable state with
  `kj handoff note '<summary>'` before rotation or session end.
- **Predecessor and arrival cards:** `S17-predecessor.kai` summarizes rotated
  predecessors, and `S18-arrival.kai` reads `S18-arrival.md` to surface live
  `astra` and `banto` routes.
- **Host notebook (optional):** Outside the repository, a local host notebook
  (for example under an operator-chosen `exomemory/gemini/` directory) can hold
  working notes across bridged sessions. Keep local paths, hostnames, and
  private session artifacts out of git.

## Operator provisioning and cutover

Agents do not generate SSH keys, bind credentials, or modify live host config.
Run the following steps as the operator after `character-authority` and
`feat/gemini-character` are reviewed, merged, and deployed.

### 1. Materialize rc defaults

Inspect differences first, then install missing files without `--force`:

```sh
kaijutsu-server rc reseed --diff
kaijutsu-server rc reseed
```

### 2. Generate a dedicated SSH keypair (operator only)

Create an unencrypted ed25519 keypair dedicated to `gemini` (separate from
`console` and `kaijutsu-lead`) and inspect its fingerprint:

```sh
ssh-keygen -t ed25519 -N "" -C "gemini" -f ~/.ssh/kaijutsu-gemini
ssh-keygen -lf ~/.ssh/kaijutsu-gemini.pub
```

Never commit private key material or copy host keys into the repository.

### 3. Create the character and bind the key

From the human console, create `gemini` if absent (leaving its model unset
until native Gemini inference is configured):

```sh
kj character create 'gemini' --rc 'gemini'
```

Bind the public key on the host and confirm registration:

```sh
kaijutsu-server add-key ~/.ssh/kaijutsu-gemini.pub --as 'gemini'
kaijutsu-server list-keys
```

Optional, if using `ssh-agent` with `--key-fingerprint` instead of `--key-file`:

```sh
ssh-add ~/.ssh/kaijutsu-gemini
```

Note on fresh bootstrap: `kaijutsu-server bootstrap` currently assigns the
bootstrap default model to every shipped character except `judge` until
`character.toml` (`model = "none"`) lands (`docs/claude-character.md`, "Model
choice"). On an existing installation, `rc reseed` does not create characters,
and `kj character create 'gemini' --rc 'gemini'` leaves the model unset. To
enable native Gemini turns later, choose a model explicitly:

```sh
kj character model set 'gemini' '<backend>/<model>' --max-tokens 16384
```

(The `gemini` backend requires `max_tokens` either on the character model or on
its `backend_models` row.) Reverse with `kj character model unset 'gemini'` for
future contexts.

### 4. Write host `rc.toml`, `authority.toml`, and local gate rules

1. Create `<config-root>/rc/gemini/rc.toml` with the `[sessions]` table above.
2. Create `<config-root>/rc/gemini/authority.toml` with the `[native]` and
   `[client]` tables above (adjusting grants to match local policy).
3. Add `[rc.gemini]` to `/config/kernel/gate.toml` if desired, and optionally
   bind a guardian (`kj character set 'gemini' --guardian '<guardian>'`).

### 5. Cut over Antigravity (`agy`) MCP configuration

Point the Antigravity `kaijutsu` MCP server entry at `kaijutsu-mcp` with the
dedicated key (choose either `--key-file` or `--key-fingerprint`, never both):

```json
{
  "mcpServers": {
    "kaijutsu": {
      "command": "/work/bin/kaijutsu-mcp",
      "args": [
        "--connect",
        "--host", "kernel.example.ts.net",
        "--port", "2222",
        "--key-file", "/work/keys/kaijutsu-gemini"
      ]
    }
  }
}
```

Or with `ssh-agent`: replace `"--key-file", "/work/keys/kaijutsu-gemini"` with
`"--key-fingerprint", "SHA256:<fingerprint>"`. Because the SSH key resolves to
the `gemini` principal, `--character` is not required. Keep the Antigravity
hook commands using `exec` with session-specific sockets so `PreInvocation`
`injectSteps` drift delivery remains isolated per session.

### 6. Verify and rollback

In a fresh Antigravity session after cutover, verify identity, client
placement, minimal binding, and drift routing:

```sh
kj whoami
kj context info
kj binding show
kj drift push 'astra' 'gemini identity cutover verified'
```

Expected:
- Performer is `gemini` (not `kaijutsu-lead` or `console`).
- Context placement is `client`, with no `model` slot.
- Binding shows only `[client].grants` (no `operator`, `house`, `exec`, `fork`,
  or `config-write`).
- `kj ping '<gemini-client-ctx>'` returns `{"client_driven": true, "turn": "none"}`
  with exit 0 and starts no kernel turn.

Rollback (one step each):
- Client cutover: restore the previous `--key-file` / `--key-fingerprint` in
  Antigravity's MCP config and restart the session.
- RC directory: `kj character set 'gemini' --rc 'mcp'` (only if no host
  `authority.toml` has latched `gemini`; once latched, edit
  `<config-root>/rc/gemini/authority.toml` directly).

## Verification and open dependencies

Verified in isolation in `crates/kaijutsu-kernel/tests/gemini_character.rs`:
- `seed_scripts::shipped_characters()` includes `gemini`, `reseed_rc_files`
  materializes all seeds and symlinks cleanly, and `diff_rc_tree` reports zero
  drift and no shipped `authority.toml`.
- Native `gemini` contexts load `S00-stance.md` and `S05-env.md` into the
  rendered system prompt, bind the exact minimal native loadout (no `exec`,
  `operator`, `house`, `admin`, `config-write`, `system`, `transport`,
  `senpai`, or `cc`), and load `shell`, `tool_search`, `done`, `read`, `edit`.
- Bridged `gemini` contexts (`rc.toml` `[sessions] placement = "client"` via
  `kj session attach`) persist `ContextPlacement::Client`, receive no `model`
  or `distill` slot, author zero native `System/Text` instruction blocks, bind
  only the minimal client loadout, and refuse `kj fork`, `kj context rotate`,
  and `kj drive` while `kj ping` returns `{"client_driven": true, "turn": "none"}`.
- With host `authority.toml` installed, `AuthorityService` enforces both
  `[native]` and `[client]` ceilings cleanly under `set -e`, rejects widening
  above the file, and accepts operator-enabled `optional = ["exec"]` per
  context.

Remaining items outside this branch:
- `character-authority` merge to `main`.
- Bootstrap `character.toml` (`model = "none"`) support for fresh installs.
- Operator key generation, `add-key --as 'gemini'`, host `rc.toml` and
  `authority.toml` creation, and live Antigravity cutover.
