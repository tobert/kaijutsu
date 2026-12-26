# Character — the persistent someone a name resolves to

Design and current behavior. Built: the sheet, the keyring, attribution, the handoff log, and the type melt. `AGENTS.md` links here so documentation remains accurate.

## Current implementation

| Part | Contract |
|---|---|
| Identity and sheet | `PrincipalId`, kernel-owned name, creation/retirement timestamps, optional `handoff_ctx`, a `root` flag, `root_ctx`, `rc_dir` (directory under `/config/rc/`), `accepts_pings` (default `true`), `reads_cas` (default `true`; only a person changes it, see `docs/operating.md`, "Stored objects"), and root pointers `console_ctx` and `mcp_hub_ctx`. `kj character create [--root] [--rc <dir>]|list|show|set --root|--no-root|--rc <dir>|--console <ctx>|--no-console|--pings|--no-pings|--cas|--no-cas|retire`. |
| Bootstrap | `kaijutsu-server bootstrap` runs `init`, creates missing shipped characters and starts with a human shell. Models belong to the separate chat characters. `kaijutsu-server init --as <name> --key <pubkey-file>` creates the first root character. |
| Root context | Each live root character has one `root_ctx`: labeled with the character's name, played by it, with no parent and no supervisor (root console). |
| Person | A person is a root character. Contexts performed by a person run no model turns, draft as shell, and skip self-review checks. |
| Legacy model console | Older installations may have a separate `console_ctx` performed by a non-root character. Fresh bootstrap leaves this pointer empty. |
| Wire facts | `ContextHandleInfo` carries `performer`, `performedByPerson`, `isRootConsole`, `isConsole`, and `isMcpSession`, computed in kernel. |
| Credentials | `auth.db` binds fingerprints to principals; `add-key --as <character>` binds to an existing character; a root character needs an explicit `--role` (`docs/operating.md`, "Host key administration"). |
| Context | Carries `performer`, `senpai_ctx`, `persona`, and copied `context_slots`. Created via `kj context create '<character>'`. |
| Gate layers | `gate.toml` layers: `[global]`, `[rc.<dir>]`, `[root]`, and `[character.<name>]`. Narrowest decides. |
| Supervisor edge | Every context answers to one supervisor context (`contexts.senpai_ctx`), except a root console. |
| Model | One model (`character_models`) plus `distill`, `image`, `audio`, `video`, `speech` slots (`character_slots`). Copied to `context_slots` at creation. |
| Guardian | Optional `guardian_id` on `characters` and `contexts` (`kj character set --guardian`, `kj context set --guardian`), resolved live (`context → performer → supervisor`). |
| Approval | Asks snapshot performer and reviewer. Reviewer alone decides; performer cannot approve except self-confirmation. |
| Standing rules | `kj ledger allow '<id>' --remember character [--family]` binds a rule to the performer. |
| Retirement | `kj character retire '<name>'` concludes and archives live contexts performed by the character in one transaction. |
| Handoff | Ordinary context referenced by `handoff_ctx`, created on first note. |
| Rc | Runs `/config/rc/<rc_dir>/<verb>/`. Scripts read `KJ_CHARACTER` and `KJ_RC_DIR`. |
| Rotation | `kj context rotate [<context>]` creates a successor with the predecessor's character, supervisor, slots, env, and cwd. |

## One human console

On a new kernel, `kaijutsu-server bootstrap` defaults to `console` for
the human character and its context label. Use `--as <name>` to choose a
different name. The login key maps to the principal independently of the
Unix username. The console runs shell commands even when no backend is
configured. Start daily model work in its own context. Rotate the shell
with `kj context rotate console`.

### Retire a legacy model console

This is an explicit offline operation. Finish and verify the binary
upgrade first. The [deployment verifier](../contrib/deploy-check.md)
expects the same console ID across a restart. A consolidation changes
which context owns that label.

1. Inspect the person's sheet, both context IDs, their children and
   name-based configuration such as `[character.<name>]` gate rules.
   Resolve references to the former name, including external scripts.
   Keep the old context IDs for historical lookups.
2. Settle all asks and active work. Hold admissions, stop the server,
   and save a verified copy of the databases, sidecars and local rc.
   Rehearse the following operation on the copy first.
3. Run `kaijutsu-server consolidate-console --as '<person>' --replace '<full-model-console-id>'`.
   The kernel verifies the pair under its service lock. The transaction
   archives the model seat, moves its live direct reports to the human
   shell, and renames the human character and shell to `console`.
   The principal, credentials, human context ID and MCP hub ID remain.
   Existing messages retain their authors. A conflicting name or label
   stops the move. Only one person can own the literal name `console`.
4. Restart under the hold. Verify SSH login, the human principal and
   console ID, the archived log by full ID, reviewer routing and the MCP
   hub before releasing the hold. If validation fails, stop and restore
   the verified copy before admitting new work.

## The type melts into the character

A context has no type; what it does comes from its character: the rc directory shapes its lifecycle, gate layers govern its statements, and model slots answer its turns.

- **A context**: `performer`, `senpai_ctx`, `persona`, `forked_from`, label, and copied `context_slots`.
- **A character's sheet**: name, `root` flag, `rc_dir`, model, slots (`distill`, `image`, `audio`, `video`, `speech`), `guardian_id`, and pointers (`root_ctx`, `console_ctx`, `mcp_hub_ctx`, `handoff_ctx`).
- **rc directory**: `/config/rc/<rc_dir>/`. Defaults to character name, or `person` for roots.
- **The judge**: character `judge` whose model is a council server. Judge shadows are recorded in `context_shadows` (kind `judge`).

### Create a character from a template

`kj character create --from 'reader' 'second-reader'` copies a live, non-root
character's rc directory, model and its settings, secondary slots, and default
guardian. Give the template's name or a unique prefix of its name or short id.
`--rc` and `--guardian` override the copied defaults. `--model` replaces the
primary model and all its settings. With `--model`, use `--max-tokens` to set a
response limit or omit it to use the backend model's default.

The new character gets its own principal and starts without contexts or handoff
history. The template's `[character.<name>]` gate rules and host-only
`authority.toml` stay with the template. Characters sharing an rc directory
still use the same `[rc.<dir>]` rules. An existing name returns its sheet unchanged.

## Configuration steward

Use `steward` for on-demand configuration advice and catalog changes. Before
creating its first context, install this host-only file at
`<config-root>/rc/steward/authority.toml`. If another character runs the
`steward` directory, substitute **the character's name** in the path.

```toml
version = 1

[native]
grants = [
  "facade:shell", "builtin.tool_search", "builtin.turn", "catalog",
  "facade:edit_input", "facade:submit_input", "facade:commit_capture",
]
```

The last three facades let a person compose, submit and capture input. They
are not model tools. The create scripts never grant `catalog`: an unconverted
character using these defaults lacks it. Once the file has been latched,
a missing or invalid file grants nothing. See [character authority](character-authority.md).

As the operator, use `kj character show 'steward'` to check its model and
choose a guardian. Review `kj gate status --character 'steward'` and
`kj gate check` before opening a context. The shipped guardian profile does
not select a judge. Give the steward its task directly; it does not take
model assignments. Ask for the proposed diff before authorizing changes.

`catalog` adds the following access without `house` or `config-write`:

- All `kj price` reads, `set`, `set-tool` and `import` (dry run or live).
- `kj backend list` and `kj backend model set` for an existing model not used
  by a guardian or council judge. Only `--context-window`, `--max-tokens`, `--effort`,
  `--thinking-budget` and `--thinking-style` are available. `--clear` may
  unset the last four. No provider extras, embeddings or connection changes.
  Each edit waits for a person, like any other `kj backend` write
  ([the rule](approval-identity.md)).
- `kj character list|show`, `kj rc list|show|plan`, `kj config list|show`
  and `kj gate status|check`.

These are capability limits. The gate and guardian still review submissions.
The steward proposes other changes for the person to make.

## Chomosuke

Chomosuke keeps a rolling summary on its own `memory` board. Each revision
reads the previous post and recent source blocks. The next reader can follow
the block references back to the conversation or score.

Create a context for the configured character with
`kj context create 'chomosuke' --name 'rehearsal-reader' --env 'KJ_SUMMARY_CONTEXT=rehearsal'`
to summarize that conversation. Each tick samples its latest 12 included, completed
user and model text blocks. The memory topic is
`chomosuke/memory/context-<source-context-id>`. Omit `KJ_SUMMARY_CONTEXT`
to observe played ABC and the latest directions in each running track's
`handoff` topic. Chomosuke publishes its observation to `chomosuke/memory/vibe`
when the turn completes. A new handoff can prompt a revision on the next
observer tick even when the score is unchanged.

For musicians configured to produce 16 bars of 4/4 per turn, wake each
musician every 64 beats and Chomosuke every 128. The musician's tick script
sets the requested phrase length. On the default eight-bar phrases, use 32
and 64 beats respectively. With the musician and observer contexts ready,
repeat the bass commands for drums and chords.

```sh
kj transport attach --context 'bass' --track 'band' --wakeup 64
kj transport attach --context 'rehearsal-reader' --track 'band' --wakeup 128
kj context set 'bass' --env 'KJ_VIBE_TOPIC=chomosuke/memory/vibe'
kj board post '@track/band' --title 'handoff' 'Leave beat four of the last chord bar empty.'
```

Use `kj board reply '@track/band/handoff' '<direction>'` for later cues.
Each musician that opted in reads up to 600 chars of the latest vibe
when it starts a phrase. A turn already in progress keeps the observation it read.
Read the target tick in that musician's prompt, then check the ABC in
`score-band` and the outcome in `kj transport work --track 'band'`.

The score observer hears when its model reads audio. An `audio` slot is only
needed to send clips to a different model. Bind the model before creating the
listening context.
For example, on a Nagaya backend serving LFM3-Omni:

```sh
kj character model set 'chomosuke' 'nagaya/lfm3-omni' --max-tokens 160 --effort none
kj context create 'chomosuke' --name 'listening-reader' --env 'KJ_LISTEN=band'
kj transport attach --context 'listening-reader' --track 'band' --wakeup 256
```

With a General MIDI SoundFont at
`$XDG_DATA_HOME/kaijutsu/models/soundfont/default.sf2`, each fresh score
observation can include up to eight seconds from the start of the mix of
recent committed phrases. At 130 BPM, 256 beats gives the observer about
two minutes between listens while the musicians wake every 64 beats. The
listener replaces its previous clip. The
track handoff and played ABC still supply the written directions and score.

Chomosuke's create rc composes its stance with the instructions for the
source. A conversation reader tracks decisions and open questions. A score
reader describes one attack, rest, or phrase length in the score or rendered
clip. It receives parts from the latest played tick on each track so it can
compare chairs that started together. A change to the source files takes effect when create runs. To
change an existing reader, edit its stored system block.

### Toolie at the sound desk

Give the listener and the engineer the same track board topic. Anyone with
write access to the topic can ask the engineer for a measurement or a change.
A musician can keep playing while the request waits.

```sh
kj board post '@track/band' --title 'sound' 'Sound desk for the band.'
kj context set 'listening-reader' --env 'KJ_ENGINEER_TOPIC=@track/band/sound'
kj context create 'toolie' --name 'sound-engineer' --env 'KJ_ENGINEER_TOPIC=@track/band/sound'
kj transport attach --context 'sound-engineer' --track 'band' --wakeup 32 --rotate 8
kj board reply '@track/band/sound' 'Engineer request: Check whether the three chairs launched together.'
```

The example assumes a Toolie character with the `toolie` rc directory and
a tool-calling model. For plain LFM3 on Nagaya, set the character model
with `kj character model set 'toolie' 'nagaya/lfm3' --max-tokens 256 --effort none`
before creating or rotating Toolie. On this backend `--effort none` sends
`thinking: false`. Register `contrib/rehearsal_desk.py` with Python as
the stdio server `rehearsal_desk` in the rehearsal kernel's `mcp.toml`,
then run `kj mcp reload`. An `Engineer request:` gives Toolie the status
tool. An `Engineer change:` also gives it tools to set a chair's MIDI
control and restore its baseline for that turn. To give the desk a control,
run the script locally with `--establish chords pan 64`, for example. This
sends the baseline to the synth. Use the same state path and destination for
the local command and the server. MIDI controller values sent by a score or
another operator can supersede a desk setting.

Chomosuke writes one observation in plain text. Its rc posts the note to
the musicians' vibe and forwards it to the configured desk as an inspection
request. Toolie decides whether a measurement would help. The listener's
prompt contains the score, optional clip, and any new track handoff. The
desk keeps its own timing receipts and mixer controls.

To have the listener post directly, create it with `KJ_POST_NOTES=band`
and attach it to that track. Its only model tool is `add_note`. The score
excerpt shows the opening of each part, up to two bars. The listener posts
a short take and copies an explicit `@Toolie` address into the note. A successful
call writes to `chomosuke/music-notes/band`. Its rc mirrors the posted body
to the musicians' vibe when the turn ends with a final reply. Configure
Toolie with `KJ_OBSERVER_NOTES=chomosuke/music-notes/band` at creation.
On its next wake, Toolie reads new notes. An opening `@Toolie` in the body
sends a note to the sound desk with its source block ID. An ordinary note
requires no engineer turn. Toolie can read board topics with `notes`.

Toolie wakes every 32 beats
and rotates every eight track phrases in this example. Its claim and result
refer to the original post. The result carries the desk tool's recorded
output and block references. A turn without a desk call reports that it
recorded no measurement or change. A successor reports an interrupted claim and
leaves the decision to retry with the requester.

## What a character is

A character is one continuous lineage of interactions made of contexts, models, and rc directories. The sheet holds them together as pointers.

- The sheet is pointers, not content. Prose, policy, and lists belong in contexts or directories the sheet points at.
- The lineage is the point, not the row. A character outlives any single context; contexts are performances of it.

## Supervisor and actor

Every context answers to one supervisor context (`contexts.senpai_ctx`), except a root console (`characters.root_ctx`).

- **Setting and moving the supervisor edge**: Set at context creation or fork. Moved with `kj context set '<ctx>' --supervisor '<target>'`. The kernel refuses cycles and archived targets.
- **What the supervisor edge governs**:
  - **Review routing**: Asks climb `senpai_ctx` to the first live character reviewer.
  - **Drift permissions**: `kj drift push .supervisor` is allowed in `gate.toml`.
  - **Authority**: The context's performer or any character along its supervisor chain up to the lineage root may move, conclude, promote/demote, or archive the context.
- **Model slots**: `model`, `distill`, `image`, `audio`, `video`, and `speech` live on the character (`character_models`, `character_slots`) and are copied into `context_slots` at context creation. There are no fallbacks and no mid-context recasts. Gate judging binds a guardian character (`guardian_id`) and resolves live.

### The bridge identity: a key per model character
`credentials` is keyed by fingerprint (`auth_db.rs`), so the string selecting a key from the agent finds the principal. `kaijutsu-mcp` takes `--key-fingerprint` and `--key-file` to connect as a named model character rather than with the person's own key.

```sh
ssh-keygen -t ed25519 -N "" -C "kaijutsu-lead" -f ~/.ssh/kaijutsu-lead
kj character create 'kaijutsu-lead' --rc 'mcp'
kaijutsu-server add-key ~/.ssh/kaijutsu-lead.pub --as kaijutsu-lead
ssh-add ~/.ssh/kaijutsu-lead
```

### One supervisor per initiative

The daily lead agrees on priorities with the person. An initiative lead
owns one outcome and coordinates its actors. An initiative lead uses the
supervisor stance. Astra, the daily lead, has her own stance on the supervisor
environment and loadout.
A peer request can fit the scope and still displace a commitment. Surface
that conflict before accepting it.

Keep working detail with the actors. An initiative lead reports decisions
needed, changes in risk and verified results with references to the work.
At rotation, pass on open asks and operation receipts so the next lead
can check outstanding work before repeating it.

### The handoff is an ordinary context
Each character gets a handoff log: a context with no performer, pointed at by `handoff_ctx`, created by the first `kj handoff note`.
- `kj handoff note '<note>'` appends one block to the handoff context.
- `kj handoff tail [--window N] ['<character>']` reads the last N notes.

### Bootstrap: the person creates themself
`kaijutsu-server init --as <name> --key <pubkey-file>` creates a root character with a minted id. Roots are equal: 1 is typical, more than one possible. Adding keys stays host-only, with no anonymous auth. `init` leaves its key role `unknown`: the key is still a full key for the root, and gets console assist approval only through `set-key-role`.
