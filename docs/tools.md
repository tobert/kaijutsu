# Tools

A context's **loadout** is the set of tools it may call: its binding
(`kj binding show`), set by its rc directory. A **loaded** tool is a bound
tool whose definition the provider receives on each request. A context can be
bound to hundreds of tools from builtin and external MCP instances, while the
provider sees definitions only for the few it has loaded.

This is the target design. "Slices" names what ships, in order. Hosted tools,
which the provider runs itself, are a separate mechanism
(`docs/hosted-tools.md`).

## Rules

- **The binding is the permission; the loaded set is attention.** Loaded is
  always a subset of bound. The list a request carries is computed from both
  each time it is built, so a tool whose binding is revoked drops out even if
  the context loaded it.
- **Loading never widens the binding.** `kj tool load` refuses a name outside
  the binding and names what is bound. Widening stays with `kj binding allow`.
  A tool on an instance that is not registered yet (an external server still
  starting) loads by `instance:tool` when the binding grants it, and the
  command says it is not running yet.
- **Loading never gates a call.** Dispatch checks the binding only. A bound
  tool that is not loaded can still be called through `shell`, where an
  unknown command falls through to the bound tool of that name.
- **The log holds the loaded set.** Each load is a `Notification` block of
  kind `ToolLoaded` in the context's block log, sequenced by the kernel like
  every other block. The loaded set is every load that is not excluded or a
  draft. Loads ride with the binding a fork copies: every fork shape, spawn
  and compact included, carries its source's loaded set into the child, and
  `kj stage exclude '<id>'` before the fork, or `kj fork --exclude '<id>'`,
  drops one. A load is not
  a message: hydration skips it, and the model learns of it from the tool
  list and from the output of the command that loaded it.
- **The rc directory loads the starting set.** Create scripts call
  `kj tool load` next to `kj binding allow`. There is no separate core-tool
  list.
- **The smallest useful loadout is `tool_search` and `shell`.** `shell` runs
  every `kj` verb and calls any bound tool by name; `tool_search` finds what
  to load, where the binding holds tools worth finding. An rc directory loads
  more where a schema earns its place: `done` where turns close with it, and
  hot tools such as file `read` and `edit`, whose structured arguments avoid
  shell quoting. banto, supervisor, actor, and person load file `read` and `edit`
  on one line of their `create/S10-binding.kai`; deleting that line moves
  their edits to the shell.
- **`shell_check` rides with the writable shell facade.** `facade:shell`
  binds it (`builtin.shell_check`); `facade:shell_readonly` does not, so a
  read-only seat such as the toolie stays one tool. A bare `*`
  covers it as it covers the shells. It validates kaish source (`command`, or
  a UTF-8 `file` up to 256 KiB), reports parse and builtin-catalog errors and
  the warnings an agent is shown, and echoes the plan and parse-error context
  from the source, so it reads the file's text. `file` must stay under the
  context's working directory (no absolute path, no `..` out of it; the check
  is lexical, so a symlink inside the cwd is followed by its mount) and
  passes the workspace guard `read` uses. It runs nothing, asks nothing, and
  authorizes no later run; context tools and gate policy are not checked. No
  rc directory loads it: it costs a schema, and `tool_search` finds it and
  the shell guard's refusals name it.
- **Who may load into a context follows the supervisor rule.** The context's
  performer and its rc lifecycle may load into it (joining a context with
  `kj context switch` does not count); so may its supervisor's performer
  and its lineage root, the authority that moves, rotates, and archives it
  (`GovernedAct::LoadTools`, `docs/character.md`, "Authority"). The check is
  always against the target's binding, never the loader's. An archived
  context takes no loads.
- **A context with bound tools and nothing loaded refuses its turn.** The
  refusal names `kj tool load -c` for its supervisor, or rotating or archiving
  it. So does a context whose loaded tools are all on instances that are not
  running, naming them. Contexts created before this
  design have bindings and no `ToolLoaded` blocks, so they stop here instead of
  running without tools; they are rotated or archived, not migrated. A context
  bound to no tools at all is unaffected. `kj context create` warns when its new context is bound with nothing loaded, and `rotate` refuses such a successor and leaves the predecessor live.
- **A load applies to the next request in the same turn.** After a step whose
  new blocks include a `ToolLoaded`, the runtime rebuilds the tool list before
  sending the next request. The prefix sensor records the rebuild as an
  expected change, not drift.
- **`tool_search` is the one declared discovery tool.** Everything else
  (`list`, `show`, `load`) is a `kj tool` verb reached through `shell`, so it
  costs no schema. A context without the `shell` facade cannot load at
  runtime, and its rc directory loads everything it needs.
- **Discovery text does not change when tools load.** `tool_search`'s
  description is fixed. The system prompt lists the bound instances (instance,
  tool count, one line each), which changes only when the binding changes.

## Shape

- **Block.** `NotificationKind::ToolLoaded` on the existing
  `NotificationPayload` (`instance`, `tools`, `count`). `content` is one
  line, for example `loaded external.jira: jira_search, jira_get_issue`. The
  block is authored by the requester, as every block is, and has no parent.
- **Bound and loaded views.** `Kernel::list_bound_tools` is the bound view,
  each tool with its instance. `mcp::loaded::loaded_set` reads the loaded set
  from the log, and the turn's request list is the bound tools it names.
  `ToolDefinition` gains its instance when a request builder needs to group
  tools (S4).
- **Verbs.**
  - `kj tool list [-c '<ctx>'] [--loaded]` lists bound tools and marks loaded
    ones (Read).
  - `kj tool search '<query>' [--limit N]` runs the same search as
    `tool_search` (Read).
  - `kj tool show '<name>'` prints a tool's full description and input
    schema without loading it (Read).
  - `kj tool load [-c '<ctx>'] '<name>'…` loads by visible name,
    `instance:tool`, or a bare `instance` for all its bound tools (Write).
    `-c` names another context, under the supervisor-chain rule above. Loading a
    loaded tool is a no-op that says so. Several names in one call make one
    block per instance. Shipped `gate.toml` policy lets a context load into
    itself without an ask.
  - `kj binding` moves under `kj tool` later; this design builds on `kj tool`
    so that move does not change these verbs.
- **`tool_search { query, limit? }`.** `limit` defaults to 10 and caps at 50.
  It searches the bound set and returns one line per hit, best first: visible
  name, instance, loaded or not, first sentence of the description, and
  parameter names. The result ends with the load command for the hits not yet
  loaded: `kj tool load 'jira_search' 'jira_get_issue'`.
- **Search.** BM25 over tokens from the instance id, the tool name (split on
  `_`, `-`, `.`, and case changes), the description, and parameter names and
  descriptions. The index is rebuilt when a broker `ToolAdded`, `ToolRemoved`,
  or `ToolChanged` arrives. With a few hundred tools a full scan is fine; no
  HNSW. Embedding rerank through `kaijutsu-index`'s `Embedder` is a later
  slice, done only if measured recall falls short.

## Delivery by provider

Every provider renders the `tools` array ahead of the conversation, so any
change to it misses the prompt cache from the first token. Each request
builder therefore delivers a load in the cheapest form its API accepts.

| Provider | `tools` array | A load mid-conversation |
|---|---|---|
| Anthropic (models that take `tool_addition`) | every bound tool; tools loaded before the first message are plain, the rest `defer_loading: true` | a system message with `tool_addition` / `tool_reference` blocks at the load's position |
| OpenAI Responses (`chatgpt`, `openai` Responses) | the tools loaded before the first message | an `additional_tools` input item at the load's position, replayed in place (pending the S5 probe) |
| Chat Completions (DeepSeek, `openai`, Alibaba), Gemini, and Anthropic models without `tool_addition` | the loaded set, in load order | the tool appended to `tools`; one prefix miss per load |

- **Anthropic.** Uses the beta header `inline-tools-2026-09-15`. The load's
  system message sits after the user message carrying the tool result and
  before the next assistant reply, which is where the API accepts it. This
  matters beyond cost: changing `tools[]` mid-conversation invalidates earlier
  thinking blocks, and sending them back is refused on Fable 5.2 and, depending
  on the account, on other models that check. `tool_addition` keeps both the
  cache and the thinking blocks. At least one tool must be non-deferred, or
  the API refuses the request; the shipped rc directories load `tool_search`
  and `shell`. A binding change still rewrites `tools[]`; that is rare and
  accepted.
- **Responses.** `additional_tools` makes tools callable from the item's
  position on. Namespaces with `defer_loading` need OpenAI's own
  `tool_search`, which the ChatGPT plan route refuses, so they are not the
  first choice.
- **Chat Completions.** These APIs have no deferral. A load costs one uncached
  prefill of the conversation, and the cache is warm again from the next
  request.

## Slices

Each slice starts with a test that fails for the intended reason.

- **S0. Measure (built).** The request sensor (`llm/request_dump.rs`
  `RequestSummary`) records the tool count and tool-definition bytes of every
  request on the `llm request` log line and in the dump header, so the
  starting size and the savings are observed rather than estimated.
- **S1. The loaded set (built).** `ToolLoaded` blocks, `mcp::loaded`,
  `kj tool list|load`, and request tool lists built from the loaded set.
  Shipped rc directories load their starting sets beside their grants;
  supervisor and actor gain `builtin.tool_search`. A bound context with nothing
  loaded refuses its turn. Tests: `kj::tool` and the `llm_stream` turn tests
  `a_request_carries_only_the_loaded_tools` and
  `a_bound_context_with_nothing_loaded_refuses_its_turn`.
- **S1b. Loading into an actor (built).** `kj tool load -c` under the supervisor
  rule. Test: a supervisor loads into its direct actor; an unrelated context is
  refused; a load outside the actor's binding is refused even when the supervisor
  holds that tool.
- **S2. Rebuild between steps.** The agentic loop rebuilds its tool list after
  a step that loaded something, and the prefix sensor accepts it. Test: a
  scripted provider calls `shell` with `kj tool load 'x'` at step 1 and `x` at
  step 2, and the step-2 request carries `x`.
- **S3. Search.** BM25 `tool_search`, `kj tool search|show`, and the bound
  instance list in the system prompt. Test with a fixture of 300 tool
  definitions, recorded from a real MCP server set: name a task, expect its
  tool in the top 5.
- **S4. Anthropic delivery.** `defer_loading` and `tool_addition`. Live probe
  on Haiku 5.5: a load mid-turn keeps `cache_read_input_tokens` above zero
  for the earlier prefix and drops no thinking block, and a deliberately edited
  `tools[]` shows the check can fail (the method used for hosted tools, S1).
  Also check whether deferred definitions bill as input tokens.
- **S5. Responses delivery.** Probe `additional_tools` on the plan route and
  the platform API: is it accepted, does the cache survive the item, and does
  a WebSocket continuation accept it. Then build it, or keep appending.
- **S6. Embedding rerank**, only if S3's recall test shows a gap.

## Open

- **A loaded tool's definition changes** (`ToolChanged`). Anthropic can take
  the new definition in place (`tool_addition` with a `tool_definition`);
  others rewrite `tools[]`. Behavior today is unchanged until a slice takes it
  up.
- **Unloading** is not planned. A fork with `kj stage exclude` covers it.
