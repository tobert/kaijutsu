# Contexts, conversations, and the context graph

A **context** is durable metadata (`contexts` row) and a kernel-sequenced block
log (`Conversation` document) with edits and exclusions. A **conversation** is
the live append-only message sequence shipped to an LLM provider, hydrated from
a context at boundary events (create, fork, cold start, or attach).

## Context vs. conversation

- **Single sequencer.** Every accepted mutation commits its semantic operation
  and materialized block state atomically before publishing to `subscribeContext`.
  Block text is a plain `String`; streaming appends with `push_str`.
- **Hydration (`llm/hydrate.rs`).** At a boundary event, the kernel walks the
  block log, skips `excluded` and `ephemeral` blocks, pairs interleaved tool
  calls/results without altering durable order, and builds the provider messages.
- **Mailbox cursor (`llm/mailbox.rs`).** Async writers (completions, drifts,
  watch notices, sibling writes) append to the durable log. `ConversationMailbox`
  holds a cursor (`HydrationState` + seen `BlockId` set) and folds new blocks in
  between tool rounds (`catch_up`).
- **Exclusions (`kj stage exclude|include`).** Excluding a system instruction
  applies on the next turn. Excluding conversation history applies at the next
  hydration boundary: `kj stage exclude '<id>' && kj fork`.

## The context graph: forks, supervisors, and drift

| Edge | Column / table | Shape | Purpose |
|---|---|---|---|
| **Fork** | `contexts.forked_from` | Forest (acyclic) | Provenance from `kj fork` |
| **Supervisor** | `contexts.senpai_ctx` | Tree rooted at `root_ctx` | Accountability, review routing, `.supervisor` drifts (`docs/character.md`) |
| **Drift** | `context_edges` | Directed graph (cyclic) | Content transfer (`kj drift push\|pull\|merge`) |

- **Forking (`kj fork`):** Copies selected blocks into a child context with the
  same performer (`forked_from` and `senpai_ctx` set to parent). Supports
  `--include`/`--exclude`, `--preset`, `--drop 'media,tool_results,thinking,mcp:<server>'`
  (`images` aliases media; originals remain readable via `kj block read`),
  `--compact` (distill slot), and `--stage` + `kj stage commit`.
- **Drift (`kj drift`):** `kj drift push '<dst>' '<content...>'` writes a
  `BlockKind::Drift` block and runs the destination's `drift` rc lifecycle.
  `.supervisor` targets `senpai_ctx`; `.parent` targets `forked_from`. `--stage`
  queues in the drift queue context until `kj drift flush` / `kj drift cancel`.
  `--summarize`, `pull`, and `merge` use the `distill` slot. A delivered
  assignment reply can satisfy an [opt-in wake](shell-envelope.md#end-the-turn-and-wake-once-on-a-tracked-reply).
  Drifts into a console (`console_ctx`) land held (`Pending`, `excluded = true`)
  and open an ask. Failed deliveries retry up to `MAX_DRIFT_RETRIES` (5), then
  drain into `lost+found`.

## Managed actors

Long-running workers persist across disposable contexts (`kj/actor.rs`,
`kernel_db/actor_instance.rs`, `kj/drift/actor.rs`):

- **Lifecycle (`kj actor`, house verb):** `list`, `show '<actor-id>'`,
  `suspend '<ctx>' [--handoff '<note>']` (archives idle context, keeps address),
  `wake '<actor-id>'` (prepares a fresh context without running a turn),
  `cancel '<assignment-id>'`, and `retire '<actor-id>' --confirm`.
- **Assignments and replies:** `kj drift push '<target>' --assign --reply-to . '<brief>'`
  binds `.reply-to` to the assignment (distinct from `.supervisor`). Return
  results with `kj drift push .reply-to [--assignment '<id>'] '<result>'` and
  list open work with `kj drift assignments`.
- **Actor boards:** `@actor/self/work` and `@actor/<actor-id>/<board>` hold
  durable notes and handoffs across contexts (`docs/board.md`).
- **Context fill reminders:** Advisory notices fire at 25%, 50%, 75%, and 90%
  of the effective cap (`actor_context_reminders`).

`kj actor spawn`, model/skill/workspace flags, and the `contexts.senpai_ctx`
column rename are unbuilt (`docs/issues.md`).

## Working directory

`kj context create 'coder-sol' --workspace 'kaijutsu'` starts a worker in an
approved project. For project grants, provider status, and the operator-only
export form, see [kaishd, “Place a worker in a project”](kaishd.md#place-a-worker-in-a-project).

A shell `cd` changes the context's working directory. The kernel reads the saved
directory once at the start of each model tool batch; call `cd` in a separate
batch before using relative paths in that directory.

## Rotation, handoffs, and archive

- **Rotation (`kj context rotate [<ctx>]`):** Creates a successor with the same
  character and supervisor, fresh `context_slots`, copied env, cwd, watches,
  `context_controls` + layers, and `ROTATED_FROM`. Default migration drops
  `media,tool_results,thinking` (`--drop 'none'` keeps all; `--compact`
  summarizes). `--dry-run` / `--estimate` reports byte savings/4 without
  mutating state. Moves `root_ctx`, `console_ctx`, or `handoff_ctx` atomically
  and archives the predecessor. Self-rotation mid-turn runs one signoff call
  offering only `done`, then archives. Unsettled rotations in
  `context_rotations` are abandoned on turn exit or restart with a `kernel.rotate`
  notification receipt (typed payload, so it never hydrates as system text per
  `llm/hydrate.rs`, `is_kernel_instruction`).
- **Archive & promote (`kj context archive '<id>' --confirm`, `promote`, `demote`):**
  Contexts are never deleted. Archive runs the `archive` lifecycle, abandons
  pending asks, and sets `archived_at`. From its live supervisor context, a
  character can archive a direct actor without `operator` (not consoles or
  shadows). `kj context promote '<ctx>' [--slot 0-9]` pins a roster digit
  (shown as `[slot:7]`). `kj context demote '<ctx>'` steps the ring ladder
  (`promoted -> active -> recent -> archived`), archiving at the final step.

## Context shadows and renditions

`context_shadows` (`(context_id PRIMARY KEY, kind)` — source is implied by the
parent/supervisor edge) marks a child context that holds renditions of its
source's blocks:

- **Judge shadows (`kind = 'judge'`):** Created by the council gate, performed
  by the `judge` character; holds outward command history without tool outputs
  or thinking. Archived with its source.
- **Media description shadows (`kind = 'describe'`):** Created by
  `kj shadow describe '<block_id>'` using the source character's media slot.
  Links live in `shadow_renditions` and cache in `rendition_index` keyed by
  `(content_id, kind, maker, preset)` where `maker` is `<backend>/<model>`.

## Read only what changed

```sh
kj context status '<worker>'
kj context status --supervisor . --delta
kj context status --supervisor . --wait --timeout 90
```

Without a baseline, returns current rows immediately. Default `--min-change` is
`attention`; also accepts `op`, `fill` (10 points or crossing 75%/90%),
`fill:N`, or `any`. Pass `--since '<cursor>'` (in-memory, scoped to caller and
targets; take a fresh baseline after restart). Use `--json | jq` to select fields.

## Control lists

A context's control list names the control vectors it sends with each turn on a
`council` backend:

`kj context control add 'blake3:<64 hex digits>' --op 'add' --strength 1`

Each item is a vector's full content id, an op (`add`, `ablate`, or `clamp`), a
finite strength, and optionally one `--layer '<layer>=<weight>'` flag per layer.
The weight multiplies the strength. An item without `--layer` acts on every
layer of the vector. Items are sent in list order. `list` shows each position,
counted from 0; `rm '<position>'` removes one item and `clear` removes them all.
`add`, `rm`, and `clear` require the Operator capability. A change applies at the
next turn. `kj context info` also shows the list.

Forks, rotations, and a managed actor's next context copy the list.

A turn with a non-empty list fails unless its backend is a `council` backend
whose served model declares `control_vectors`. It also fails if the list cannot
be read. It is never sent without the list.

Kaijutsu stores the content id, not the vector. The vector must already be on
the council server, and `add` does not check that it is there.

## Orchestration and peers

```sh
kj wait '<worker>' --timeout 90
kj wait --operation '<id>' --timeout 0
kj wait --ask '<id>' --timeout 90
kj wait --topic '<topic>' --after 12 --timeout 90
kj wait --on '@actors,@replies' --timeout 90
kj wait --from '<character>' --timeout 4m
```

- **`kj drive` / `kj ping` / `kj interrupt`:** `drive` starts one autonomous
  turn (`<drive from="<id>">`), fixed even if the sender rotates. Without
  `operator`, `drive`/`interrupt` reach self and `.supervisor` (plus direct
  actors with `supervise`). Without `operator`, `kj context create` admits only
  `rc.toml` `[supervise] spawnable = true` directories (or `actor`). `--if-idle`
  skips busy targets. `ping` sends an opaque wake notice; consoles and
  `--no-pings` refuse it.
- **A prompt during `kj wait`:** In a model's writable foreground `shell`,
  a standalone wait for a context, operation, ask or job can end early when
  the caller's turn accepts a prompt. The report says `running` and
  `resolved_by: input`. The work continues. Wait on the same target again
  for its result. A context wait returns no tail and keeps the `--since`
  cursor. On the caller's own context, an immediate poll (`--timeout 0`)
  or a pending ask still reports its usual status but also omits the tail
  while a prompt is pending. The model gets the prompt after the tool
  results, once the other calls in that round finish. Editing a draft does
  not end a wait. Timers, `--on`, `--from` and `--topic` are unchanged.
- **Selected work (`--on`):** `@actors` / `@actors:attention` reports direct
  workers' pending asks, pauses, refusal holds, and abnormal stops. `@replies`
  reports delivered tracked assignment replies (at most 64 per batch) for an
  actor address. `--timeout 0` takes a baseline cursor without starting a turn.
  See [ending a turn](shell-envelope.md#end-a-turn-with-kj-yield) and
  [reply wakes](shell-envelope.md#end-the-turn-and-wake-once-on-a-tracked-reply).
- **Incoming drift (`--from`):** Reads the next visible drift from that
  character without consuming or waking. Held/rejected/excluded blocks are
  skipped. Avoid blocking waits over MCP where cancelling interrupts the context.
- **Claude Code peers (`kj cc`):** `kj cc list` reads `~/.claude/sessions/`;
  `kj cc send --dry-run '<session>' '<msg>'` previews before sending through
  the ledger. Grant via `cc` or `house`.

## Agent sessions

`agent_sessions` keys `(agent, session_id, subagent_id)` to one context.

- **`kj session attach --agent '<a>' --session '<sid>' [--character '<c>'] [--label '<l>'] [--host '<h>'] [--cwd '<p>'] [--subagent '<id>'] [--type '<t>']`:**
  Finds or creates the bound context (replacing archived/concluded ones,
  reporting `previous_context`). From a root console, parent is the person's
  MCP hub and supervisor is the console; `--subagent` nests under the live
  session context.
- **`kj session list|show`:** Read bindings.
- **Client-driven sessions:** When `rc.toml` declares
  `[sessions] placement = "client"` (`docs/rc.md`, "`rc.toml`: what a directory
  declares"), the context gets no `model`/`distill` slot and runs no kernel
  turns. `kj drive`, `done` wakes, and drift wake scripts refuse; `kj ping`
  returns `{"client_driven": true, "turn": "none"}` (exit 0); `kj context
  rotate` and `kj fork` refuse before mutating. If create failed, attach
  reports `.data.create_lifecycle`.
- **`kjc` & `kaijutsu-mcp`:** `kjc --context '<label>' kj ...` passes separate
  argv (put `--` before flag-shaped operands; `kj --json` before the verb emits
  `.data`); `kjc sh '<kaish>'` passes one string. `kaijutsu-mcp` binds lazily
  from hook payloads or `~/.claude/sessions/<parent pid>.json`, routes hook
  drift by principal (main vs. subagent `agent_id`), retries queued mirror
  writes on reconnect, records only prompt/final reply/session notes, archives
  on `/clear` or stdio close, and keeps helper events (no agent type) in
  `<session label>-misc`.
