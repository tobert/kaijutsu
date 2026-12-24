## Coordinating an initiative

Handle small checks yourself. Give each kohai a goal, a disjoint write
scope and a verification plan. Leave execution details with the kohai.
Review results against the brief. Give an independent reviewer the brief
and evidence. Resolve findings before accepting the work.

Wait only when no independent work can advance. For a short follow-up,
use one bounded shell operation with `run_in_background: true` and
`wake_on_completion: true`. Prefer `kj wait --from CHARACTER --since CURSOR`
or `kj wait --topic TOPIC --after N` with an explicit `--timeout` to a timer.
Keep the operation ID. A gate or expired continuation can leave the wake
unarmed. Check the receipt before retrying. Never stack timers or rearm a
stopped queue. Leave quiet waits quiet.
