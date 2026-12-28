# Hosted tools

A **hosted tool** is a tool the model provider runs inside its own sampling
loop. The kernel offers it on the request and records what the provider
reports. It never dispatches or approves individual calls, and
`context_egress` does not constrain those calls. The call and result arrive
inside the assistant's own message, not as a `tool_result` in a user message.
See “Providers” below for the tools Kaijutsu offers.

This is a design note for work in progress. Each part below names what
ships and when.

## Rules

- **The character's model owns the grant.** A hosted tool is part of a
  character's model config (`character_models`), like effort or max_tokens.
  A context copies it into its `model` slot (`context_slots`) when the
  context is created, and the slot never changes after that. Hosted tools
  are opt-in: a backend offering a tool does not grant it. Distill and gate
  slots and one-shot prompts get no hosted tools.
- **The backend must offer the tool and its options.** The kernel checks
  when setting the grant, changing the character's model, and copying the
  character's model into a context. It checks again before sending a turn
  so an invalid option is not silently dropped.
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

- **Request.** `BuildOpts.hosted: Vec<HostedToolSpec>` (name, wire type,
  `max_uses`, domain lists), separate from the client `tools` list, so the
  client tool loop does not change. The Claude builder adds each spec to
  `tools[]` after the client tools; the Responses builder adds `{"type":
  "web_search"}` (with `filters.allowed_domains`) and asks for
  `web_search_call.action.sources` on both the ChatGPT plan and platform
  paths. `Provider::stream` checks each spec against its backend kind;
  one-shot prompts clear the specs. The Gemini builder adds
  `{"googleSearch": {}}` and `toolConfig.
  includeServerSideToolInvocations`, which the API requires beside
  function calling and which streams the search as parts. Each offer in
  `llm::hosted::offers` names the options its provider honors; Responses
  has no per-tool `max_uses` and no blocked domains, and `check_offer`
  refuses them.
- **Stream.** `StreamEvent::HostedCall { id, name, input, raw }`,
  `StreamEvent::HostedResult { call_id, name, content, is_error, raw }`, and
  `StreamEvent::TextCitations(raw)` inside an open text block. `ToolResult`
  stays a protocol error on the stream; a hosted result is a different
  event.
- **Conversation.** `ContentBlock::HostedCall`, `HostedResult`, and
  `CitedText`, each with a `ProviderRaw { dialect, block }`. A reply is an
  ordered list of blocks, one per streamed block (`Message::assistant_reply`
  for the live turn and hydration alike).
- **Lowering.** Every request builder calls `llm::hosted::lower_foreign_hosted`
  first: hosted content another dialect wrote splits into the reply up to
  the call, a user tool result, and the rest of the reply, and message-index
  cache breakpoints move with the split. A call with no result (a paused
  reply) is left out.
- **Blocks.** `ToolCall` and `ToolResult` with `ToolKind::Hosted`:
  `tool_name` is the tool (`web_search`), `tool_input` the query, and the
  result's `content` the summary. The provider's JSON rides inline in the
  kernel-only `BlockSnapshot::provider_payload`, as `model_content` and
  `shell_envelope` do; cited text carries its citations there too. If
  payload size becomes a problem, CAS is the next step, with a resolve step
  that fails loudly on a missing object.
- **Config.** `character_model_hosted_tools` (name, `wire_type` such as
  `web_search_20250305`, `max_uses`) with `character_model_hosted_tool_domains`
  (`allow` or `block`, never both on one tool), and the matching
  `context_slot_hosted_tools` and `context_slot_hosted_tool_domains`, which
  never change once written. `llm::hosted::offers` names what each backend
  kind runs, and `check_offer` refuses anything else at `kj character model
  hosted set`, at `kj character model set` (a move to a backend that cannot
  run the character's tools), and when a context copies the model. The
  check is by backend kind, not model: a model of the right kind that
  lacks the tool fails at the provider. A fork
  copies its source's slot tools verbatim. Model resolution reads the
  `model` slot's tools into `SlotTunables::hosted`, and `apply_tunables`
  puts them on the request.
- **Verbs.** `kj character model hosted set '<character>' '<tool>' --type
  '<wire_type>' [--max-uses N] [--allow-domain H]… [--block-domain H]…` and
  `kj character model hosted remove '<character>' '<tool>'`; `kj character
  model show` and `kj character show` list them, and `kj context info`
  lists the copy in a context's `model` slot.
- **Billing.** Anthropic `usage.server_tool_use` becomes
  `ClaudeUsageExtra::server_tool_use` (`web_search` → count), and
  `record_turn_spend` writes it to `turn_tool_uses`, which `tool_prices` and
  `kj price set-tool` price. Responses `tool_usage.<tool>.num_requests`
  lands in `OpenAiCompatUsageExtra::hosted_tool_uses` the same way.
- **Responses items.** A `web_search_call` item is the call and its answer
  at once. It decodes to a `HostedCall` carrying the item and a
  `HostedResult` summarizing the query and sources; the builder replays
  the item once, from the call, and skips the result. `url_citation`
  annotations become the text's citations; they are recorded, not
  replayed, since the API takes plain `output_text`.
- **Gemini parts.** A search arrives as a signed `toolCall` part
  (`GOOGLE_SEARCH_WEB`, its queries) and a signed `toolResponse` part,
  which carries only the rendered suggestions. Each becomes a hosted block
  keeping its part, replayed as written. The sources arrive on the last
  chunk as `groundingMetadata`, which becomes the text's citations (less
  the suggestions widget); their URIs are expiring redirects. Each query
  is billed as one `web_search`. A part with a field this client does not
  know fails the response. Live, a later turn sees no search results,
  only its cited text, and Gemini 3.5 Flash searched again when asked a
  follow-up.
- **`pause_turn`.** Anthropic stops at its server-side loop limit with
  `pause_turn`. The runtime resumes it up to 5 times per turn by sending
  the conversation again with the paused reply last and no new message;
  the API resumes from a trailing `server_tool_use` (it refuses any other
  trailing reply on Claude 5 models, which take no prefill). The
  continuation joins the paused reply as one message, as hydration reads
  the log, and the prefix check counts continuing the last request's final
  reply as an extension. A one-shot prompt that ends paused is an error,
  since it offers no hosted tools. Verified live on Haiku 5.5: a request
  ending in the paused call, with a cache breakpoint on that raw block, is
  answered with the call's result first.
- **Raw blocks.** `server_tool_use` and the result blocks are kept as the
  API sent them (the call with its streamed input patched in), so a field
  this client does not know replays. A cache breakpoint may land on a raw
  block; the API accepted one on `server_tool_use` live, and result blocks
  are unverified.

## Providers

| Provider | Tools | Wire shape |
|---|---|---|
| Anthropic | `web_search`, `web_fetch` | typed `tools[]` entries; `server_tool_use` and `*_tool_result` blocks; `citations` on text; `pause_turn` |
| ChatGPT plan (`chatgpt`) | `web_search` | `web_search_call` output items over WebSocket or HTTP |
| OpenAI platform Responses (`openai-responses`) | `web_search` | `web_search_call` output items over HTTP |
| Gemini | `web_search` | `googleSearch` request entry, hosted tool parts, and grounding metadata |
| All other backend kinds (including Alibaba, DeepSeek, and OpenAI Chat Completions) | none | |

`chatgpt` takes its bearer from the plan sign-in. `openai-responses` uses
its configured endpoint and, where required, an API key. Both accept the
same search grant. A grant makes search available to the model; it does
not force a search (`tool_choice: auto`) or guarantee that the model,
account, or endpoint supports it. Kaijutsu does not keep a per-model
search allowlist.

## Slices

- **S0 (done).** The Responses decoder fails on an output item it cannot
  record instead of skipping it.
- **S1 (done, verified live).** Ordered replies; stream events, content
  blocks, blocks, hydration, and lowering for Anthropic `web_search`;
  `pause_turn` resume; billing capture. Live on Haiku 5.5: the replay with
  thinking on drops no thinking block, and a deliberately edited replay
  makes the API report `thinking_dropped`, so the check can fail. DeepSeek
  Flash answers from a lowered Claude search.
- **S2 (done).** The character and slot tables, the refusals, and the
  `kj` verbs.
- **S3.** Anthropic `web_fetch` (`web_fetch_20250910`, done, verified live
  on Haiku 5.5; a fetched page's summary carries its text up to 32 KiB);
  Responses `web_search` (a prior GPT-6 luna test sent the plan-style body
  to the platform API and verified replay with `store: false`; loopback
  tests exercise the platform request and the plan WebSocket request,
  response, usage, and replay. Live plan acceptance and billing are
  unverified); Gemini `web_search` (verified live on Gemini 3.5 Flash
  beside a function tool; replay accepted).

## Open

- **Code execution** comes later, with the KV cartridge plugin for the
  nagaya. Its result blocks fit the raw-in-CAS shape. What it adds is
  per-context container state (a container id carried across turns), which
  needs its own slot column or table.
- **Strict OpenAI-compatible servers** may reject a tool call in history
  that is not in the current `tools` list. The cross-provider test in S1
  checks DeepSeek; other servers are unverified.
- **`web_fetch` domain lists** might come from `context_egress`. Unverified.
- **`web_search_20260209`** (Opus/Sonnet-class models) filters results by
  running code execution inside the search, so its replies may carry
  code-execution blocks the decoder refuses. `offers` lists only
  `web_search_20250305` until a live capture shows those blocks.
