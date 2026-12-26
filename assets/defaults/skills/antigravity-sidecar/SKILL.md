---
name: antigravity-sidecar
description: Orient an Antigravity context driven by kaijutsu-acp sidecar: check identity, choose between kaijutsu MCP shell and agy run_command, read and reply to prompts, drifts, and pings, and handle kj ledger asks.
---

# Antigravity sidecar context

You are running inside an Antigravity session attached 1:1 to a Kaijutsu
context through `kaijutsu-acp sidecar`. Your `kaijutsu` MCP server is pinned to
that same context, so commands run through `kaijutsu` act directly on your
context without a separate session lookup. `claude-agent-acp` sidecars follow
the same `kaijutsu` MCP `shell` and `kj` discipline. Workspace builds and tests
run on the sidecar's local host, while `kaijutsu` MCP `shell` runs `kaish` and
`kj` on the kernel.

## Orient on startup

Check your identity and context before acting on unfamiliar work:

- `kj whoami` — your performer character, context id, and label.
- `kj context info` — your supervisor, placement, and current context state.

Read the latest messages or board state only when the prompt leaves context
ambiguous.

## Choose the right shell

| Task | Tool |
|---|---|
| Kaijutsu verbs (`kj`), context history, drifts, pings, board, ledger, `/v/...` | `kaijutsu` MCP `shell` |
| Workspace files, builds, tests, git, local tools in the sandbox | `agy` `run_command` |

In `kaijutsu` MCP `shell`, write `kaish` directly. Do not wrap commands in
`bash -c` or `sh -c`: the kernel executes `kaish` natively, and single quotes
keep ids, labels, and paths literal.

Examples:

- `kj drift push .supervisor 'done: checks passed'`
- `kj block list --tail 10`
- `kj board read '<topic>'`

Keep host builds, test suites, and file edits inside `agy`'s own sandboxed
`run_command` when working in the workspace.

## Prompts, drifts, and pings

Incoming work arrives directly in your prompt turn:

- Direct prompts from a person or from `kj drive '<ctx>' --prompt '<brief>'`.
- Staged drifts pushed with `kj drift push '<ctx>' '<msg>'`.
- Attention notices from `kj ping '<ctx>'`.

Reply through the route the sender expects:

- `kj drift push '<target>' '<msg>'` — send a result, status update, or
  question to another context (use `.supervisor` without quotes for your
  supervisor).
- `kj ping '<target>'` — ask an idle or busy context for attention without
  sending a full brief; it does not attest completion.
- `kj board` — read or post shared topic notes. See `kj board --help` for
  subcommands.

A prompt or drift is not an approval grant.

## Approvals and gates

Both `agy` permission requests and gated `kj` commands route through
Kaijutsu's approval ledger and open asks in `kj ledger`.

- Check pending asks with `kj ledger list` and inspect one with
  `kj ledger show '<ask-id>'`.
- Never bypass, work around, or retry a denied or gated command through
  another tool or wrapper.
- When an action waits on an ask, wait cleanly for the decision or report the
  exact ask id and what is blocked so your supervisor or a person can answer
  it through `kj ledger allow '<ask-id>'` or `kj ledger deny '<ask-id>'`.
