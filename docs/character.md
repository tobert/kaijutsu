# Character — the persistent someone a name resolves to

A character is a persistent principal (`PrincipalId`) held together by pointers
to its contexts, models, and rc directory. Prose, policy, and lists live in the
targets those pointers name.

## Current implementation

| Part | Contract |
|---|---|
| Identity and sheet | `PrincipalId`, kernel-owned name, creation/retirement timestamps, `root` flag, `rc_dir`, `accepts_pings` (default `true`), `reads_cas` (default `true`; person-only, see [operating.md](operating.md#stored-objects)), and pointers `root_ctx`, `console_ctx`, `mcp_hub_ctx`, `handoff_ctx`. |
| CLI | `kj character create [--root] [--rc '<dir>'] [--from '<template>'] [--model '<m>'] [--max-tokens N] [--guardian '<g>'] '<name>'`; `list`; `show`; `set --root\|--no-root\|--rc '<dir>'\|--console '<ctx>'\|--no-console\|--pings\|--no-pings\|--cas\|--no-cas\|--guardian '<g>'\|--no-guardian`; `model`; `slot`; `retire '<name>'`. |
| Bootstrap | `kaijutsu-server bootstrap` runs `init`, creates missing shipped characters, and starts with a root console (`console`, or `--as '<name>'`). `kaijutsu-server init --as '<name>' --key '<pubkey>'` creates the first root character (key role `unknown` until `set-key-role`). |
| Root vs. legacy console | Each live root character (person) has one `root_ctx`: no parent, no supervisor, no model turns, skips self-review. Older installs may still have a separate non-root `console_ctx` (retire offline with `kaijutsu-server consolidate-console`; see [operating.md](operating.md)). |
| Wire facts | `ContextHandleInfo` carries `performer`, `performedByPerson`, `isRootConsole`, `isConsole`, and `isMcpSession`. |
| Credentials | `auth.db` binds fingerprints to principals; `add-key --as '<character>'` binds a key (root characters require `--role`; see [operating.md](operating.md#host-key-administration)). |
| Model & slots | One primary model (`character_models`) plus `distill`, `image`, `audio`, `video`, `speech` slots (`character_slots`), copied to `context_slots` at creation. No mid-context recasts or silent fallbacks. |
| Guardian | Optional `guardian_id` on `characters` and `contexts`, resolved live (`context → performer → supervisor`). |
| Retirement | `kj character retire '<name>'` concludes and archives live contexts performed by the character in one transaction. |
| Handoff | Ordinary performer-less context at `handoff_ctx`, created on first `kj handoff note` (`kj handoff tail [--window N] ['<character>']`). |

A context has no type: its `rc_dir` (default: character name, or `person` for
roots), `gate.toml` layers (`[global]`, `[rc.<dir>]`, `[root]`,
`[character.<name>]`), and copied `context_slots` determine how it behaves.
Judge shadows use character `judge` (`context_shadows` kind `judge`).

`kj character create --from '<template>' '<name>'` copies a live non-root
character's `rc_dir`, model/settings, secondary slots, and default guardian
(refused with `--root`). Host-only `authority.toml` and `[character.<name>]`
gate rules stay with the template.

## Supervisor and actor

Every context answers to one supervisor context (`contexts.senpai_ctx`), except
a root console (`characters.root_ctx`). Move it with
`kj context set '<ctx>' --supervisor '<target>'` (refuses cycles and archived
targets). The supervisor edge governs review routing (asks climb to the first
live non-performer reviewer), `.supervisor` drifts, and move/conclude/archive
authority.

Bridge sessions connect with a dedicated key per model character
(`kaijutsu-mcp --key-file` or `--key-fingerprint`, enrolled via
`kaijutsu-server enroll-agent-key`; see [operating.md](operating.md#agent-key-enrollment)).

## Configuration steward

Use `steward` for on-demand configuration advice and catalog changes. Before
creating its first context, install host-only
`<config-root>/rc/steward/authority.toml`:

```toml
version = 1

[native]
grants = [
  "facade:shell", "builtin.tool_search", "builtin.turn", "catalog",
  "facade:edit_input", "facade:submit_input", "facade:commit_capture",
]
```

The create scripts never grant `catalog`. Once latched, a missing or invalid
file grants nothing ([character-authority.md](character-authority.md)). `catalog`
adds `kj price` reads/writes, `kj backend list` and limited metadata edits via
`kj backend model set` on non-guardian/non-council-judge rows (each edit still
waits for a person; see [approval-identity.md](approval-identity.md)), and
read-only `character`/`rc`/`config`/`gate` inspection. `kj skill read 'steward-tuning'`
covers routine workflows.

## Client-placed characters (`claude` and `gemini`)

Both `assets/defaults/rc/claude/` and `assets/defaults/rc/gemini/` declare
client placement for bridged sessions in `rc.toml` (`[sessions] placement = "client"`):

- **Bridged (`client` placement):** Attached via `kaijutsu-mcp` with a
  dedicated SSH key. Receives no `model`/`distill` slot and runs no kernel
  turns (`kj ping` returns `{"client_driven": true, "turn": "none"}`, exit 0;
  `kj fork` and `kj context rotate` refuse). `S00-stance.md` and `S05-env.md`
  are skipped.
- **Native (`kernel` placement):** Created with `kj context create '<char>'`,
  running on an operator-chosen model (`kj character model set`).

Grants come from host-only `rc/<character>/authority.toml` (templates ship
under `assets/defaults/authority/`, outside `assets/defaults/rc/` so `rc reseed`
never overwrites host files). `rc.toml` supports `[sessions]`, `[supervise]`,
and `[input]` (`crates/kaijutsu-kernel/src/rc/rc_toml.rs`).
Neither character grants `builtin.turn` or ships a `done/` hook.

To provision a client-placed character on a host:
1. Run `kaijutsu-server rc reseed --diff`, then `rc reseed` (no `--force`).
2. Create an ed25519 key, run `kj character create '<name>' --rc '<name>'`, and
   bind it with `kaijutsu-server add-key '<pubkey>' --as '<name>'`.
3. Author `<config-root>/rc/<name>/authority.toml` with `[native]` and `[client]`
   tables (keep `exec`/`operator`/`house` narrow; shipped `gemini.toml` omits
   them) and configure any `[rc.<name>]` `gate.toml` layer.
4. Point the external client's `kaijutsu-mcp` config at `--key-file` /
   `--key-fingerprint` and verify via `kj whoami`, `kj context info`,
   `kj binding show`, and `kj ping`.

`character.toml` (`model = "none"` at bootstrap) is not built yet — see
[issues.md](issues.md).

## Rehearsal observers

Chomosuke (rolling board summary / score observer on `chomosuke/memory`) and
Toolie (sound-desk engineer using `contrib/rehearsal_desk.py`) are configured
with `KJ_SUMMARY_CONTEXT`, `KJ_LISTEN`, `KJ_VIBE_TOPIC`, `KJ_POST_NOTES`,
`KJ_OBSERVER_NOTES`, and `KJ_ENGINEER_TOPIC`. See [musician.md](musician.md)
and the shipped scripts under `assets/defaults/rc/{chomosuke,toolie}/`.
