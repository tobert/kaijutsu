# Contexts, conversations, and the context graph

A **context** is durable metadata (`contexts` row) and a kernel-sequenced block
log (`Conversation` document) with edits and exclusions. A **conversation** is
the live append-only message sequence shipped to an LLM provider, hydrated from
a context at boundary events (create, fork, cold start, or attach).

## Context vs. conversation

- **Single sequencer.** The kernel sequences every accepted mutation and
  commits the semantic operation and materialized block state atomically before
  publishing to subscribers (`subscribeContext`). Block text is a plain `String`;
  streaming appends with `push_str`.
- **Hydration (`llm/hydrate.rs`).** At a boundary event, the kernel walks the
  context's block log, skips blocks marked `excluded` or `ephemeral`, applies
  snapshot repair to pair interleaved tool calls and tool results for the
  provider wire without altering durable block order, and builds the provider
  message list.
- **Mailbox cursor (`llm/mailbox.rs`).** While a conversation is live, async
  writers (background shell completions, incoming drifts, file-watch notices,
  sibling writes) append blocks to the durable log. `ConversationMailbox` holds
  a cursor (`HydrationState` + seen `BlockId` set) over the log and folds new
  blocks into the conversation between tool rounds (`catch_up`).
- **Exclusions (`kj stage exclude|include`).** Excluding a system instruction
  block takes effect on the next turn. Excluding conversation history blocks
  takes effect on the next hydration boundary:
  `kj stage exclude '<id>' && kj fork` hydrates a child without those blocks.

## The context graph: forks, supervisors, and drift

Three distinct edges connect contexts:

| Edge | Column / table | Shape | Purpose |
|---|---|---|---|
| **Fork** | `contexts.forked_from` | Forest (acyclic) | Provenance: which parent context a child was copied from (`kj fork`). |
| **Supervisor** | `contexts.senpai_ctx` | Tree rooted at `root_ctx` | Accountability: who reviews asks, receives `.supervisor` drifts, and holds authority (`docs/character.md`). |
| **Drift** | `context_edges` | Directed graph (cyclic) | Content transfer between contexts (`kj drift push\|pull\|merge`). |

### Forking (`kj fork`)
- `kj fork` copies selected blocks from the current context into a new child
  context with the same performer, setting `forked_from` and `senpai_ctx` to
  the parent context.
- `--include` and `--exclude` filter block ranges (`0:5`, `end-10:`) or block
  keys; `--preset <name>` applies a stored fork filter preset.
- `kj fork --drop 'media,tool_results'` drops image, audio, and video blocks
  (`images` is an alias) and replaces large tool results with stubs. Dropped
  media with cached summaries leave text stubs; the originals stay readable
  by source block key with `kj block read`. `thinking` drops older reasoning
  but keeps the last turn's thinking. `mcp:<server>` slims only that server's
  tool results.
- `--compact` summarizes earlier turns on the context's `distill` model slot,
  retaining system instructions and the latest complete turn.
- `--stage` creates a staged fork whose block exclusions can be refined before
  `kj stage commit`.

### Drift and dead letters (`kj drift`)
- **Immediate by default.** `kj drift push '<dst>' '<content...>'` writes a
  `BlockKind::Drift` block directly into the destination context and runs the
  destination's `drift` rc lifecycle. `.supervisor` addresses the caller's
  `senpai_ctx`; `.parent` addresses `forked_from`.
- **Staging.** `kj drift push --stage` queues a `StagedDrift` in the durable
  drift queue context (`ensure_drift_queue_context`) until `kj drift flush` or
  `kj drift cancel '<id>'`.
- **Distillation.** `kj drift push --summarize`, `kj drift pull '<src>'`, and
  `kj drift merge` distill a context using the caller's `distill` slot.
- **Turn boundary.** A drift does not start or extend a turn on its own.
  The destination's `drift` rc script can call `kj drive`. A delivered
  assignment reply can also satisfy the recipient's [opt-in wake](shell-envelope.md#end-the-turn-and-wake-once-on-a-tracked-reply).
- **Console gate.** A drift into a person's console (`characters.console_ctx`)
  lands held (`Status::Pending` and `excluded = true`) and opens an ask;
  `kj ledger allow '<id>'` releases it.
- **Retries and `lost+found`.** Failed deliveries retry up to
  `MAX_DRIFT_RETRIES` (5), then move to the durable dead-letter log and drain
  into the well-known `lost+found` context (`ensure_lost_found_context`).

## Working directory

A shell `cd` changes the context's working directory. The kernel reads the
saved directory once at the start of each model tool batch. Call `cd` in a
separate batch before using relative paths in that directory.

## Rotation, handoffs, and archive

- **Rotation (`kj context rotate [<ctx>]`).** Creates a successor context
  played by the same character under the same supervisor, with fresh `context_slots`
  copied from the character, copied environment, working directory, file
  watches, and `context_controls` with their `context_control_layers`, and `ROTATED_FROM` set to the
  predecessor's ID. `kj context rotate --drop 'media,tool_results'` implies
  `--migrate`: carry the conversation without the old instructions or selected
  bulk. With no `--drop`, migration drops `media,tool_results,thinking`.
  Use `--drop 'none'` to migrate without thinning. `--compact` instead carries a
  summary and recent user/model text. The successor's `create` rc writes fresh
  instructions; `S16-handoff.kai` injects recent handoff notes except on
  migration, which carries the existing recap. `S17-predecessor.kai` skips the
  predecessor tail when history or an explicit handoff brief comes along.
  `kj context rotate --dry-run --drop 'media,tool_results'` (alias `--estimate`)
  reports carried and dropped payload from model-visible history in text or
  `--json`, without running scripts, changing contexts, or calling a model.
  The estimate divides net bytes saved by four; it is not a provider token
  count and excludes new output such as the compact summary and lifecycle notes.
  Rotation moves `root_ctx`, `console_ctx`, or `handoff_ctx` pointers
  atomically and archives the predecessor. When a
  context rotates itself from its running turn, it gets one final model call
  with only `done` available. The archive lifecycle runs after that call ends,
  whether or not the model calls `done`. An idle rotation does not call the
  model for signoff. A rotation that stops before it commits is abandoned:
  the successor is archived with its blocks kept, its track attachments are
  deleted, and the predecessor stays live and is attached to its tracks
  again. `context_rotations` records each rotation until it commits or is
  abandoned, and the kernel's start abandons any it still records, with a
  notice in the predecessor's log. A turn that ends without settling a
  deferred rotation has it abandoned the same way as its lease ends. The
  turn's completion is published before the settlement, but `kj wait` on the
  context does not return until the settlement has finished.
  A rotation writes its notes (what `--migrate` or `--compact` carried, and
  an abandoned or failed rotation's outcome) as typed log notifications from
  the kernel with instance `kernel.rotate`. They are receipts, not
  instructions: clients show them as notifications, and the model reads them
  as user-side notices like any typed notification. A typed payload is what
  keeps a `(System, Notification)` block from hydrating as system or
  developer text (`llm/hydrate.rs`, `is_kernel_instruction` and
  `is_turn_scoped_instruction`). The create lifecycle's stance is system text
  and is not affected.
- **Archive (`kj context archive '<id>' --confirm`) and promote
  (`kj context promote '<id>'`).** Contexts are never deleted. Archiving runs the
  performer's `archive` rc lifecycle, abandons pending asks for that context,
  and marks `archived_at` while retaining all blocks, lineage, execution
  receipts, and approval history. From the live supervisor context it plays, a
  character can archive a direct actor without `operator`. The default shell
  policy allows a plain command with one literal target. Neither exception
  applies to consoles or shadows. Fork provenance grants no archive
  authority, and `--children` still selects by fork provenance under the
  existing authority checks.

`kj context promote '<ctx>'` keeps an existing pin or claims the lowest
free roster digit. If all ten digits are pinned, a new pin is refused.
`kj context promote '<ctx>' --slot 7` pins or moves it to digit 7. If a
different context is pinned there, you also need permission to demote it.
That context returns to automatic placement. `kj context list` shows each
pin as `[slot:7]`. `kj context demote '<ctx>'` releases a pin without
moving any other pin. Recent open contexts fill unused digits by activity.
Use `Ctrl+A` then the digit to switch.

## Context shadows and renditions

A **context shadow** (`context_shadows` table, keyed by `(source_ctx, kind)`)
is a child context that follows a source context and holds renditions of its
blocks:

- **Judge shadows (`kind = 'judge'`).** Created by the council gate and
  performed by the `judge` character named in the source context's `gate.toml`
  layer. Holds the source context's outward command history in order, without
  tool outputs or thinking. Archived automatically when its source context is
  archived.
- **Media description shadows (`kind = 'description'`).** Created on demand by
  `kj shadow describe '<block_id>'` and performed by the source context's own
  character using its `image` (or `audio` / `video`) media slot copied as the
  shadow's `model` slot. Each generated description block is linked in
  `shadow_renditions` and cached in `rendition_index` by `(cas_hash, kind,
  backend_id, model, preset)` so repeated describes of the same media asset
  reuse the existing rendition.

## Read only what changed

For one worker, use `kj context status '<worker>'`. For all direct
workers, take a baseline and then wait for a change that needs you:

```sh
kj context status --supervisor . --delta
kj context status --supervisor . --wait --timeout 90
```

With no baseline, either call returns the current rows immediately.
Otherwise the default threshold is `attention`. An unchanged timeout
returns a short summary. It doesn't stop the work. Use
`--min-change op` to include routine operation changes or
`--min-change any` for all tracked changes. Age alone doesn't count.

**Changed rows and fewer fields are different requests.** Use kaish
`jq` to pick fields from an ordinary `--json` snapshot:

```sh
kj context status --supervisor . --json | jq 'map({label,activity})'
```

For a script that keeps its own place, save the cursor with the delta:

```sh
kj context status --supervisor . --delta --json | jq '{cursor,changed}'
```

The first result may be a baseline. Read `.baseline` and `.rows` if
that distinction matters. Delta JSON carries the current rows even
when `.changed` is empty. Pass `--since '<cursor>'` with the same
scope to compare again. A cursor belongs to the caller, effective
subject and targets. It's held in memory. After restart or expiry,
take a fresh baseline. Don't use it as a durable wake request.

`--min-change 'fill:10'` includes a change of ten percentage points
or a crossing of the 75% or 90% bands. It doesn't mean “wake above
10%.” For proposed subscriptions, see the [dashboard](dashboard.md).

## Orchestration and peers

Choose the smallest wait that answers the question. Each command
returns to its caller. None asks the kernel to start a later turn.

```sh
kj wait '<worker>' --timeout 90
kj wait --operation '<id>' --timeout 0
kj wait --ask '<id>' --timeout 90
kj wait --topic '<topic>' --after 12 --timeout 90
```

An ask's answer isn't the operation's result. Read the receipt to
find out what ran. To give up the turn instead, see [ending a turn].
Use [partial status] if any of several workers may need you.

[ending a turn]: shell-envelope.md#end-a-turn-with-kj-yield
[partial status]: #read-only-what-changed

- **Driving, pinging, and waiting.** `kj drive '<ctx>' --prompt '<brief>'` starts one
  autonomous turn on a target context. The kernel stores the brief as
  user text authored by the driving performer. For a drive from another
  context, `source_context` records the sending context at submission.
  The model reads the brief inside `<drive from="context ID">` on both
  live delivery and replay. The ID matches the short form in `<situation>`.
  It stays fixed if the sender rotates. A drive can request work within
  the existing assignment. Its user role alone establishes no authority.
  Older prompts without source metadata keep their original text.
  Without `--prompt`, the turn runs against the
  context's existing block log. A context that holds `drive` without `operator` (an actor)
  may drive only itself and its supervisor (`.supervisor`); with `supervise` it also
  reaches its direct actors, and `operator` reaches any context. `kj interrupt`
  has the same reach. A supervisor without `operator` creates only spawnable
  workers (`kj context create actor --name <lane>`, or `coder`, or any rc
  directory whose `rc.toml` declares `[supervise] spawnable = true`; `actor` is
  spawnable by default): any create path refuses a character whose rc directory
  is not spawnable, unless a live root character acts. `--if-idle` starts the turn only when the target has none running,
  and a busy target is left alone with nothing written. `kj ping '<ctx>'` is an
  opaque worker-level wake signal with no sender-authored message: the kernel
  writes a trusted notice naming the sender and any recent shared board
  activity, then wakes the target (or feeds the running turn's ingress so
  repeated pings coalesce). Consoles (`console_ctx`) and characters with
  `--no-pings` refuse pings; contexts that cannot run turns accept the ping as
  a no-op. `kj wait [<ctx>] [--since <cursor>] [--timeout <secs>]`
  waits for accepted turns, a background shell `--operation`, an `--ask`
  decision, or a kaish `--job`, returning the newest blocks and a `cursor` for
  the next wait (`status: idle | ask | running`).
- **Selected work.** `kj wait --on '@actors,@replies' --timeout 90`
  returns when either source matches in your current context, which you must
  perform or own. There is no target argument in this mode. `@actors` (also
  `@actors:attention`) reports direct workers' pending ask IDs, pauses, refusal
  holds, and abnormal stops of their latest chat turns, not routine idle. It reads
  current conditions, not transitions that have already cleared. `@replies`
  requires a current actor address and reports delivered tracked assignment
  results addressed to it, not ordinary drifts or `done` reports. Each line
  names the source context and reason, with the ask or turn ID where relevant.
  A reply names the assignment, message and delivered block. Add `--json` for
  timestamped `matches`. Neither format includes message or ask text. Waiting
  does not start a turn, acknowledge a message, or approve an ask.
  Use `--timeout 0` to take a snapshot, and keep the returned `cursor` before
  sending work if you need early replies. Without `--since`, the reply source
  starts at the current delivery position, while already active worker
  attention is reported immediately. Resume with `--since '<cursor>'` to check
  again, including replies delivered after that snapshot. A reply batch includes
  at most 64 results; keep paging from its cursor to check for more. A fresh
  wait follows changes to your direct workers by context ID without resetting
  its reply position. Cursors are bound to the caller, selection, and resolved
  sources. Resuming fails if a cursor expires or its source membership changes;
  take a new snapshot without `--since`.
- **Incoming drift.** `kj wait --from '<character>' --timeout 4m` reads the
  next visible drift push from that character in the current context. It
  neither wakes a context nor consumes the message. Without `--since`, it
  starts at the current delivery position, not in history. Pass the returned
  `cursor` back with `--since` to include messages delivered between calls.
  A matching result has the body and cursor; a timeout has only a receipt
  and cursor. Use a cursor with the same context and character, including
  when retrying a timeout. Held pushes count only when actually released;
  rejected, excluded, and private blocks are not returned. The delivery
  index starts empty on upgrade; it does not infer delivery from old blocks.
  Do not use a blocking wait over MCP where cancelling the shell interrupts
  the joined context rather than just the wait.
- **Claude Code peers (`kj cc`).** A bound `kaijutsu-mcp` session attaches in
  the peer registry as `mcp/<label>`. With `cc` or `house`, `kj cc list`
  reads Claude Code's local session files (`~/.claude/sessions/`). Use the
  session name or PID from that list, not the mirror's context ID.
  `kj cc send --dry-run '<session>' '<msg>'` previews the message without
  sending it. Put `--dry-run` before the target. A real send still goes
  through the approval ledger. The `cc` grant exposes no other house verbs.
  To grant it to one live context, run `kj binding allow 'cc' '<ctx>'` from
  the console. For future contexts, put `kj binding allow 'cc'` in a local
  `create/S13-cc.kai` under the intended performer's rc directory.

## Agent sessions

An agent session is a session of an outside agent host, such as Claude Code,
that kaijutsu mirrors into a context so a person can follow it from the tui or
the app. The kernel owns the binding: table `agent_sessions` keys
`(agent, session_id, subagent_id)` to one context.

- **`kj session attach --agent <a> --session <sid>`** finds or creates the
  session's context in one step. A live bound context is returned as it is.
  An archived or concluded one is replaced by a fresh context, which the reply
  names as `previous_context`; a dead context is never brought back. Run from
  a root console, the new context's parent is the person's MCP hub
  (`mcp/<name>`) and its supervisor is the console. The gate needs no ask for
  this top-level attach from the lineage root's console. The kernel picks the
  label: `cc-<cwd basename>-<first 8 of the session id>` with a `--cwd`;
  without one the id is kept whole (`kjc-deploy`), and a session named for
  its agent is just the agent (`kjc`). The label is for reading, not for
  finding the session. `--host` and `--cwd` apply to a new context.
- **Subagents.** `--subagent <id> [--type <t>]` binds a child context whose
  parent and supervisor are the live session's context.
- **`kj session list|show`** read the bindings. A context is an MCP session
  (`is_mcp_session`) when a binding names it.
- **Client-driven sessions.** When the performer's rc directory declares
  `[sessions] placement = "client"` in `rc.toml` (`docs/rc.md`, "`rc.toml`:
  what a directory declares"), the new context is client-placed: no `model`
  or `distill` slot, and no kernel turn ever. `kj drive`, an actor's `done`
  wake, and drift wake scripts refuse with exit 1 and name `kj drift push`.
  `kj ping` starts no turn, writes nothing, and returns `{"client_driven":
  true, "turn": "none"}` with exit 0, whatever the performer's ping setting
  or the rate limit. `kj context rotate` refuses before any write; end the
  client session and attach again for a fresh context. `kj fork` refuses
  before any write; attach a subagent through the session with `--subagent`.
  When the context's newest create lifecycle did not finish ok, every attach
  reply says so and carries `.data.create_lifecycle` (`outcome`, `run_id`,
  `failed_scripts`); `kj context rebind '<ctx>'` repairs a missing loadout,
  and its scripts see `KJ_PLACEMENT=session` as the create's did.

From a host shell, `kjc` runs one command in the selected context's working
directory and exits. Use `kjc --context 'console' kj whoami` for an existing
context labeled `console`. Without `--context`, each call binds the `kjc`
agent's `kjc` session, or another session with `--session 'deploy'`. Create
the default performer once with `kj character create 'kjc' --rc 'mcp'` in
kaish. In `gate.toml`, its rules go under `[character.kjc]`.

- `kjc kj context info 'release notes'` passes the verb and its arguments
  separately. Quote each literal for the host shell. For usage, run
  `kjc kj context info --help`. The command `kjc kj context info 'help'`
  looks up a context labeled `help`. Put `--` before flag-shaped operands,
  as in `kjc kj context info -- '--confirm'`.
- `kjc --context 'console' kj --json character list` prints the RPC result's
  `.data` (here, ids). A flag after the verb goes to that command:
  `kjc --context 'console' kj --json character list --json` asks for rows
  instead. Not all commands accept a trailing `--json`.
- `kjc sh 'echo "two words" && pwd'` passes one string for kaish to parse.
  The outer quotes protect the command from the host shell; the inner
  quotes reach kaish.

`kaijutsu-mcp`, the stdio MCP server each Claude Code session starts, binds
lazily: the first hook event or tool call that names a session runs
`kj session attach`, and no context exists before that. The session id comes
from the hook payload, or for a tool call before any hook, from Claude Code's
descriptor `~/.claude/sessions/<parent pid>.json`. A script with no agent host
names its own: `kaijutsu-mcp --connect --session <name>` binds as agent
`script`, and the same name binds the same context on the next run
(`contrib/kjmcp.py`). `kj whoami` names the context and the session it
mirrors.

Hook drift is routed by principal. Claude Code fires the parent session's
hooks for a subagent's tool calls, so an event with no `agent_id` takes the
main context's drift, and one that names a subagent takes only its already
bound child's staged drift (nothing, if none is bound) and never the main
context's.

`kaijutsu-mcp` caches the binding for its connection. A reconnect after a
kernel restart attaches again and gets the same context. Each prompt asks
again so a context archived under a live session is replaced.

The mirror records the person's prompts (User blocks) and the model's final
reply of each turn (`last_assistant_message`, Model blocks), plus short System
notes for session start, compaction, and subagents. It does not record tool
calls, file edits, transcripts, or thinking.

- **`/clear`** ends the session with reason `clear`: its context and its
  subagents' contexts are archived at once, and the new session id binds a new
  context. Any other end is recorded and archived only when the bridge's
  stdio closes, because Claude Code can report an end while it keeps running.
- **A subagent** gets its child context at `SubagentStart`. The `Agent` tool's
  prompt becomes the child's User block and `SubagentStop`'s reply its Model
  block; the prompt may land after the reply. Once both are in, in either
  order, the child is archived, and a second `SubagentStop` is dropped. A
  `SubagentStop` with no final message still ends it, with a System note.
  A later start, prompt or tool event for the same id means it was resumed:
  a queued archive is cancelled, or, if the child is already archived, the
  run is mirrored into a new child. The bridge does not promote the old one,
  which the gate holds for a person.
  The hook does not wait for the child's prompt and reply blocks or for the
  archive: the bridge queues them in that order. It retries a failure that
  can pass, with a doubling delay, then logs that it gave up; a refusal to
  archive, the gate's included, is sent once. At exit it gives the queue
  5 s. A child left live by that is archived by a `/clear` or ended session,
  not by a session start.
- **Host helpers**, the subagent events that carry no agent type (Claude
  Code's recaps and prompt suggestions), share one child per session,
  `<session label>-misc`. Their replies are Model blocks there, and the
  session's archive closes it.
- **A failed bind** (no session id, or an attach the gate holds) is reported
  in the hook reply, with the ask id when there is one, and the next event
  tries again.
