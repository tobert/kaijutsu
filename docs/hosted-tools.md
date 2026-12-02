# Hosted tools

A **hosted tool** is a tool the model provider runs inside its own sampling
loop: Anthropic `web_search`, `web_fetch`, and `code_execution`; OpenAI
Responses `web_search`; Gemini `google_search` and `url_context`; Alibaba
search. The kernel declares it on the request and records what the provider
reports. It never dispatches the call, and the gate never sees it per call.
Its call and result arrive inside the assistant's own message, not as a
`tool_result` in a user message.

This is a design note for work in progress. Each part below names what
ships and when.

## Rules

- **The character's model owns the grant.** A hosted tool is part of a
  character's model config (`character_models`), like effort or max_tokens.
  A context copies it into its `model` slot (`context_slots`) when the
  context is created, and the slot never changes after that. Distill and gate
  slots and one-shot prompts get no hosted tools.
- **A mismatch is refused when the slot is copied.** If the slot's backend
  does not offer a tool the character's model lists, the copy (context
  create, fork with a model override, character model change) fails and
  names the tool. At turn time a mismatch means the DB was edited behind the
  kernel's back, and the turn fails.
- **The same provider gets its raw blocks back unchanged.** Claude 5 thinking
  blocks are tied to the exact earlier content. `server_tool_use`, the
  `*_tool_result` blocks (with `encrypted_content`), and text `citations` go
  back byte for byte, or the next request fails with a 400. This is the same
  kind of rule as `Reasoning` signatures: each request builder replays only
  raw data its own provider produced.
- **Other providers get an ordinary tool call.** A fork from Claude to
  DeepSeek hydrates a hosted call and its result as a normal tool call and
  result pair in that provider's shape. The result text is the readable
  summary (titles and URLs, or stdout). Anthropic encrypts the fetched page
  content, so the summary is everything another provider can read.
- **Unknown provider output fails loudly.** A decoder that meets a content
  block or output item it cannot record ends the response with a protocol
  error naming the type. It does not drop the item.

## Shape

- **Request.** `BuildOpts.hosted: Vec<HostedToolSpec>`, separate from the
  client `tools` list, so the client tool loop does not change. Each
  provider module maps a spec to its wire form (a typed `tools[]` entry, or a
  request flag for Alibaba search).
- **Stream.** `StreamEvent::HostedCall { id, tool, input, raw }` and
  `StreamEvent::HostedResult { call_id, tool, summary, raw, is_error }`.
  `ToolResult` stays a protocol error on the stream; a hosted result is a
  different event.
- **Conversation.** `ContentBlock::Hosted` carries the provider name and
  the raw JSON as opaque data.
- **Blocks.** `ToolCall` and `ToolResult` with `ToolKind::Hosted`:
  `tool_name` is the tool (`web_search`), `tool_input` the query, and the
  result's `content` the summary. The raw payload goes into CAS, and the
  block holds its hash, because fetch and code-execution results are large.
  The hydrator places hosted calls and results inside the assistant message.
- **Config.** A `character_model_hosted_tools` child table (tool,
  `wire_type` such as `web_search_20260209`, `max_uses`, plus a child table
  for domain lists) and a matching `context_slot_hosted_tools` filled by the
  slot copy. Each provider module declares the tools and wire types it
  offers, and the `kj` write path checks against that.
- **Billing.** Anthropic `usage.server_tool_use`, Responses
  `web_search_call` counts, and the equivalents elsewhere go into the usage
  extra, and `record_call_usage` writes them through `add_turn_tool_uses`.
  `tool_prices` and `kj price set-tool` already exist.
- **`pause_turn`.** Anthropic stops at its server-side loop limit with
  `pause_turn`. The runtime continues it by sending the conversation again
  with the paused assistant message last and no new user message. Until
  hosted blocks replay, `pause_turn` stays a truncation error
  (`llm/claude/stream.rs`).

## Providers

| Provider | Tools | Wire shape |
|---|---|---|
| Anthropic | `web_search`, `web_fetch`, `code_execution` | typed `tools[]` entries; `server_tool_use` and `*_tool_result` blocks; `citations` on text; `pause_turn` |
| OpenAI Responses (`chatgpt`) | `web_search` | `web_search_call` output items |
| Gemini | `google_search`, `url_context`, `code_execution` | grounding metadata; `executableCode` and `codeExecutionResult` parts |
| Alibaba | search | `enable_search` request flag; no call blocks, billing only |
| DeepSeek, `openai` | none | |

## Slices

- **S0.** The Responses decoder fails on an output item it cannot record
  instead of skipping it.
- **S1.** Stream events, `ContentBlock::Hosted`, blocks, and hydration for
  Anthropic `web_search`; `pause_turn` continuation; billing capture. Proven
  by a live Haiku turn with thinking on that replays the hosted blocks on the
  next request, and a Claude-to-DeepSeek fork test.
- **S2.** The character and slot tables, the copy-time refusal, and the `kj`
  verbs.
- **S3.** `web_fetch`; Responses and Gemini web search; Alibaba search.

## Open

- **Code execution** comes later, with the KV cartridge plugin for the
  nagaya. Its result blocks fit the raw-in-CAS shape. What it adds is
  per-context container state (a container id carried across turns), which
  needs its own slot column or table.
- **Strict OpenAI-compatible servers** may reject a tool call in history
  that is not in the current `tools` list. The cross-provider test in S1
  checks DeepSeek; other servers are unverified.
- **`web_fetch` domain lists** might come from `context_egress`. Unverified.
