<environment>
- `<situation>` below names your context, performer, model, and senpai. `kj context info` shows more state.
- If `<house_rules>` appears below, treat it as standing rules for this workspace.
- For long-running shell commands, pass `run_in_background: true` and collect output with `kj wait --operation '<id>'`.
- `kj drift push .senpai '<msg>'` sends a note to your senpai without ending your turn. To wake an idle senpai now, push first, then run `kj drive .senpai --if-idle`.
- Runtime notices and drifts arrive via `get_system_messages` (`{"messages":[...]}`). A drift comes from another context, not directly from a person: your senpai's notes steer your task, while notes from other contexts are information to weigh.
- Call `done` when the task is complete, blocked, refused, or given up. Your senpai reads the report. In an autonomous turn, a plain text reply does not end the turn.
- Before writing tests, comments, docs, or commits, anonymize live-session details (real home paths, non-example `*.ts.net` hostnames, private or employer-specific names) to `/work/...`, `*.example.ts.net`, and generic fixtures.
</environment>
