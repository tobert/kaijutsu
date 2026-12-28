# Tools

A context's **loadout** is the set of tools it is bound to (`kj binding show`).
A **loaded** tool is a bound tool whose definition the provider receives on
each request (`kj tool list --loaded`). Binding never implies loading.

## Built contract (S0, S1, S1b, S2)

- **Loaded set (`mcp::loaded`, `NotificationKind::ToolLoaded`):** Recorded as
  notification blocks in the context log (never hydrated as messages). Each
  shipped rc directory loads its starter set in `create/S10-binding.kai`
  (e.g. `supervisor`/`actor`/`claude`/`gemini` load `read` and `edit`; `banto`
  loads `read` only).
- **Empty-load refusal:** A context with bound tools and none loaded (or all
  loaded tools on absent instances) refuses its turn and names `kj tool load -c`
  or `kj context rotate`.
- **Mid-turn rebuild (S2):** After each tool round, `runtime/llm_stream.rs`
  checks for new `ToolLoaded` blocks and rebuilds the request's tool list and
  `InstructionForm` before the next inference in the same turn.
- **Who may load (`kj tool load -c '<ctx>'`):** The context's performer, rc
  lifecycle, supervisor's performer, or lineage root (`GovernedAct::LoadTools`).
  Always checked against the target's binding.
- **`shell_check`:** Bound with `facade:shell` (not `facade:shell_readonly`);
  validates kaish source (`command` or UTF-8 `file` up to 256 KiB under cwd).
  No rc loads it by default; discover via `tool_search`.
- **Discovery (`builtin.tool_search:tool_search`, `kj tool search`):** Both run
  `mcp::tool_rank::search`: BM25 over each bound tool's instance id, name,
  description, and parameter names and descriptions. The default limit is 10
  and the cap is 50. Each hit is one line (visible name, instance, loaded or
  not, first sentence, parameter names), and the result ends with the
  `kj tool load` command for the hits not yet loaded. It matches whole words,
  not meanings: a hand-written fixture of 300 tools pins which task phrasings
  miss the top five.
- **Bound-instance line (`<loadable-tools>`):** `<situation>` carries one
  line naming every instance the context is bound to, loaded or not:
  `<loadable-tools find="kj tool search">builtin.file, external.jira (issues,
  sprints)</loadable-tools>`. It is present when the context can run `shell`
  and absent otherwise. It reads the effective binding
  (`Kernel::loadable_tools`), not the running servers, so loading a tool or a
  server going down leaves it unchanged. Names are sorted. Built-in instances
  are named alone; an external server adds its `description` from `mcp.toml`
  (at most 120 characters, one line), never text the server supplies.
  Descriptions, and the external names a `*` covers, are the ones the last
  reconcile of `mcp.toml` accepted, so an edit shows after `kj mcp reload`, and
  a file that does not parse keeps the previous ones. A server granted by name
  stays on the line after it leaves the file. A server that failed to connect or
  resolve a secret is still named. Under `*` it names the built-in instances
  `*` covers and those configured servers. `kj tool search` cannot find the
  tools of a server that is down. A `ListTools` hook that hides tools does
  not change the line.
- **Measurement (S0):** `llm/request_dump.rs` logs tool count and serialized
  `tool_bytes` on every `llm request` line and dump header.

## Verbs

```sh
kj tool list [-c '<ctx>'] [--loaded]
kj tool search '<query>' [--limit N]
kj tool show '<name>'
kj tool load [-c '<ctx>'] '<name>'...
```

`<name>` accepts a visible name, `instance:tool`, or bare `instance` (for all
bound tools on it). Loading an already-loaded tool is a no-op. `show` prints
one tool's full description and input schema without loading it, and refuses an
instance that has several.

## Unbuilt slices (S4–S6)

Tracked in [issues.md](issues.md): Anthropic `defer_loading` /
`tool_addition` (S4), OpenAI Responses `additional_tools` (S5), and embedding
rerank (S6). Unloading is not planned (`kj stage exclude` + `kj fork` covers it).

## Hosted tools

A **hosted tool** runs inside the model provider's own sampling loop. The
kernel never dispatches or approves individual calls (`context_egress` does not
constrain them). Implemented in `llm/hosted.rs`, `kernel_db/hosted_tools.rs`,
and `kj/slot.rs`:

| Provider | Tools | Wire shape |
|---|---|---|
| Anthropic | `web_search` (`web_search_20250305`), `web_fetch` (`web_fetch_20250910`) | Typed `tools[]` entries; `server_tool_use` / `*_tool_result`; `citations`; `pause_turn` (resumed up to 5×/turn) |
| ChatGPT plan (`chatgpt`) | `web_search` | `web_search_call` output items over WebSocket or HTTP (`allowed_domains` only) |
| OpenAI Responses (`openai-responses`) | `web_search` | `web_search_call` output items over HTTP (`allowed_domains` only) |
| Gemini | `web_search` | `googleSearch` + `toolConfig.includeServerSideToolInvocations: true` + grounding metadata |
| Other backends | none | — |

- **Opt-in per character model:** `kj character model hosted set '<character>' '<tool>' --type '<wire_type>' [--max-uses N] [--allow-domain H]... [--block-domain H]...` (and `remove`). Copied into the context's `model` slot at creation (immutable). One-shot prompts, distill, and gate slots get none.
- **Replay & lowering:** Same-provider requests replay raw `provider_payload`
  byte for byte (required by Claude thinking bindings). Cross-provider forks
  lower hosted calls to ordinary tool call/result pairs (`lower_foreign_hosted`).
  Unknown output items fail loudly with a protocol error.
- **Billing:** Captured into `turn_tool_uses` via `tool_prices` / `kj price set-tool`.

Open hosted-tool checks (ChatGPT plan live `web_search`, `web_fetch` domain
lists, code execution container state, `web_search_20260209`) are tracked in
[issues.md](issues.md).
