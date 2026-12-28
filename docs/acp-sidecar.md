# ACP Sidecar (`kaijutsu-acp sidecar`)

`kaijutsu-acp sidecar` runs a stock ACP v1 coding agent (`agy acp`,
`@agentclientprotocol/claude-agent-acp`, or a custom command) in a 1:1 managed
process attached to a single Kaijutsu context.

The sidecar owns the child agent process on your local machine. It connects to
the kernel over SSH, attaches as peer `driver/<context_id>`, forwards
`kaijutsu-mcp` pinned to that context, mirrors responses and external tool calls
into the context block log, and bridges permission escalations into Kaijutsu's
approval ledger.

## Architecture

- **One context, one driver.** The kernel enforces a single active
  `driver/<full-32-hex-context-id>` peer per client-placed context.
- **Turn sequencing stays in the kernel.** `kj drive`, `kj ping`,
  `kj board post --ping`, `kj interrupt`, and TUI prompt submission coordinate
  through the kernel as usual. `kj drive` and TUI prompt submissions arriving
  while a sidecar turn is already running queue in FIFO order (and unclaimed
  queued turns auto-cancel if `kj interrupt` fires before they are claimed).
  `kj ping` and `kj board post --ping` leave their notification block in the
  log without starting a second turn while one is already in flight.
  `kj drift push` queues unread context blocks for the next admitted turn (it
  does not start a turn on its own). The sidecar claims admitted turns with
  `kj session claim-turn`, watches for interrupts with
  `kj session wait-interrupt`, and settles them with `kj session settle-turn`.
  On restart/re-attach, the sidecar seeds its cursor from the kernel's last
  settled turn anchor (falling back to the last mirrored output across server
  restarts), delivers any trailing offline or mid-turn drifts and prompts on
  the next turn, and includes a compact `<prior_context_tail>` in
  `<kaijutsu_sidecar>`. A mid-turn driver disconnect faults in-flight and
  queued `TurnLease`s with error blocks and restores passive `client` hold
  behavior.
- **Driver principal sharing.** Forwarding `kaijutsu-mcp` with the same SSH
  key shares the sidecar's driver principal. Prefer a dedicated `--character`
  enrolled key over a root `user` key for unattended runs. Unless `--no-mcp`
  is set, the sidecar exports `KAIJUTSU_SESSION` and `KAIJUTSU_AGENT` — and
  sets or clears `KAIJUTSU_CHARACTER` and `KAIJUTSU_PARENT` to match its flags —
  on the child agent process as fallback pinning for any user-configured
  `kaijutsu-mcp` spawned alongside `session/new` `mcpServers` without explicit
  `--session`/`--agent` flags. Note that those environment variables are names
  (not credentials) inherited by child processes; `--no-mcp` clears inherited
  `KAIJUTSU_*` variables but does not disable servers configured in the agent's
  own global settings. Any `kaijutsu-mcp --connect` pinned via `--session` or
  `KAIJUTSU_SESSION` skips the default PPID hook socket unless `--hook-socket`
  is passed explicitly.
- **Two execution hosts.** The child ACP agent runs workspace reads, edits, and
  builds on the sidecar host in `--cwd`. The attached `kaijutsu` MCP `shell`
  tool executes kaish and `kj` commands on the Kaijutsu kernel.
- **No duplicate shell blocks.** The sidecar suppresses mirrored `ToolCall` /
  `ToolResult` blocks for `mcp__kaijutsu__shell`, `kaijutsu:shell`,
  `kaijutsu/shell`, `shell` carrying `_meta` server `"kaijutsu"`, or lazy
  `call_mcp_tool` wrappers whose `raw_input` names server `"kaijutsu"`
  (`ServerName`/`serverName`/`server_name`/`server`) and tool `"shell"`
  (`ToolName`/`toolName`/`tool_name`/`tool`), because `kaijutsu-mcp` already
  authors them in the context.
- **Ledger bridge.** ACP `session/request_permission` requests call
  `kj session gate-tool --instance <backend>` (`agy`, `claude`, or `acp`).
  Pending asks appear in `kj ledger list` as `<instance>.<tool>` and are
  answered through `kj ledger allow` / `kj ledger deny` (`--remember session`).
- **Pass `--no-mcp` to skip `kaijutsu-mcp`.** When testing or wrapping an agent
  that supplies its own transport (including chaining another `kaijutsu-acp`),
  `--no-mcp` sends an empty `mcpServers` list in `session/new`.

## Launch recipes (tmux)

### Google Antigravity (`--backend agy`, default)

```bash
tmux new-session -d -s 'agy-work' \
  kaijutsu-acp sidecar \
    --connect --host kernel.example.ts.net --port 2222 \
    --character 'gemini' \
    --backend agy \
    --label 'agy-work' \
    --cwd '/work/project' \
    --add-dir '/work/wt'
```

Repeatable `--add-dir <path>` mounts extra directories (such as a worktree root
or shared notes directory) into the agent's workspace and sandbox: forwarded as
`--add-dir` to `agy acp` and as `_meta.claudeCode.options.additionalDirectories`
to `claude-agent-acp`. It cannot be combined with an explicit `-- <agent_cmd>`.

Default child command:
`agy acp --sandbox --disable-telemetry --include-default-customizations=false`

Default mode: `auto`.

### Claude Agent ACP (`--backend claude`)

```bash
tmux new-session -d -s 'claude-work' \
  kaijutsu-acp sidecar \
    --connect --host kernel.example.ts.net --port 2222 \
    --character 'claude' \
    --backend claude \
    --label 'claude-work' \
    --cwd '/work/project'
```

Default child command: `claude-agent-acp` when present on `$PATH`, otherwise
`npx --yes @agentclientprotocol/claude-agent-acp`.

Default mode: `acceptEdits`.

### Custom ACP v1 agent (`--backend custom`)

```bash
kaijutsu-acp sidecar \
  --connect --host kernel.example.ts.net --port 2222 \
  --character actor \
  --backend custom \
  --label custom-work \
  --cwd /work/project \
  -- /work/my-acp-agent
```

`--backend custom` requires an explicit command after `--`, leaves the
agent's default mode unchanged unless `--mode` is passed, and does not inject a
vendor-specific `_meta` system-prompt card.

## Multi-host naming

The sidecar reports the local hostname in `SessionAttach.host`, so
`kj context list` and `kj context info` tag contexts with `[host:<host>]` (for
example `[host:workstation-a]` vs `[host:workstation-b]`).

When `--session` is omitted and `--label` is provided, the sidecar derives the
session ID as `<host>:<label>`. Restarting the sidecar on the same host
re-attaches to the same context; starting a second host with the same `--label`
fails loudly instead of silently colliding. Pass `--session '<id>'` to override.

## Subscription safety guards

By default, the sidecar protects signed-in subscriptions from silent API credit
billing:

- `agy`: strips `GEMINI_API_KEY` and `GOOGLE_API_KEY` from the child process.
  By default `--backend agy` requires `session/new` to return an object at
  `_meta.antigravity.tier` or the sidecar exits with an error.
- `claude`: strips `ANTHROPIC_API_KEY` and passes
  `_meta.claudeCode.options.settingSources = []` so interactive hooks do not
  double-mirror into Kaijutsu.
- `custom`: strips `GEMINI_API_KEY`, `GOOGLE_API_KEY`, and `ANTHROPIC_API_KEY`.

Pass `--allow-api-key-env` only when you intentionally want API key variables
forwarded and Antigravity tier checks skipped.

## Working with a sidecar context

```bash
kj drift push 'agy-work' 'updated API contract in /work/project/src/api.rs'
kj drive 'agy-work' --prompt 'implement the handler and run tests'
kj drive 'agy-work' --effort high --prompt 'debug the failing invariant'
kj drive 'agy-work' --effort high --for 15m --prompt 'review edge cases'
kj drive 'agy-work' --reset-effort --prompt 'continue routine edits'
kj ping 'agy-work'
kj interrupt --immediate 'agy-work'
kj ledger list
kj ledger allow '<ask-id>' --remember session
```

`kj drive --effort` supports `low`, `medium`, `high`, and `max` on sidecar
contexts (`persistent` is refused). `max` selects the first advertised option
among `xhigh`, `max`, and `high`.

## Cache warmth heuristics

When the agent emits ACP `UsageUpdate` notifications, the sidecar records
`used` as `input_tokens` (overridden by `_meta.antigravity.turnUsage.inputTokens`
when present) plus any `_meta.antigravity.turnUsage` breakdown
(`outputTokens`, `cacheReadTokens`, `cacheWriteTokens`, `reasoningTokens` /
`thoughtTokens`) via `kj session settle-turn`.

For providers ending in `-acp` (`agy-acp`, `claude-acp`, `custom-acp`) with
`input_tokens > 0`, the kernel defaults `cache_ttl_secs` to `300` (5 minutes),
matching both Gemini implicit prefix caching and Claude ephemeral prompt
caching.
