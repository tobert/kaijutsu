---
name: wait-or-yield
description: Choose between a bounded wait, ending a turn with a way back, and handing back an assignment. Check what can actually wake you.
---

# Wait for evidence or give up the turn?

**A wait returns to this caller. A yield ends this turn.** Both may depend on the same operation, but only the second needs a way to start a later turn. An idle context is not proof that anyone will call it back.

## Make one decision before you stop

Complete this sentence: "I still own ___; when ___ changes, I will ___." If you no longer own the work, report the outcome and what remains unverified through the assignment's completion route, such as `done` for a worker that has it. If you own a decision you can make now, make it first.

| Situation | Choice |
|---|---|
| A short result settles the decision, and this caller can stay occupied | Use one bounded `kj wait` on the narrowest relevant source. Local foreground `kj wait` clamps cleanly to the outer `shell` `timeout_ms` minus safety margin and exits 0 with `Timeout reached.` instead of being killed. See `kj wait --help` for syntax. |
| Several workers can proceed independently and one of them will need you | Agree on the return path before ending the turn. A direct worker's `done` can wake its idle supervisor. An ordinary drift alone may sit unread. |
| An explicit decision is needed and nothing should run automatically | Record the reason and who can resume the work. End the turn without reporting success or setting a timer. Check whether any earlier wake is still armed. |
| The deadline matters even if nothing changes | Agree on who will check and when. A completion notice or a request to a periodic monitor cannot guarantee a turn at the deadline. Without confirmation, say who must start the next check, not that it will happen. |

## Check the return path

1. **Catch up first.** A new `kj wait --from` starts at the current delivery position, not at the start of the assignment. If a reply might already have arrived, check the named exchange. Resume with the returned cursor for this context and sender, including after a timeout. A matching sender can have several assignments; verify which result arrived.
2. **Choose one owner.** Prefer an existing completion signal to a second timer. A ping asks for attention; it doesn't attest to success or guarantee interruption of a foreground wait. An RC `tick` hook needs an attached, active track (inspect the effective plan with `kj rc plan '<character>' tick`; operators persist a watch track across restarts with `kj transport autostart on --track '<track>'`). Check the effective schedule and what the hook does, not just the default file. If you ask a monitor for a check, specify when to stop checking. A request isn't confirmation.
3. **Keep the deadline.** A timeout, unrelated message, or repeated status check is not progress. Reassess only the decision that was due. If a wait would hide an urgent response, shorten it or end the turn with a confirmed return path. Don't cancel the underlying work just to stop waiting.
4. **Reconcile on return.** Read the receipt before retrying. Several signals can refer to one result. Check for a newer stop or change of authority. After rotation (`kj context rotate --handoff '<brief>' --continue` starts the successor once this turn ends; omit `--continue` to leave it idle), check the old context's last exchange and verify what the successor can read and what will wake it. `@actor/self/work` and open assignments follow rotation; a drift cursor belongs to one context and sender. If you can't recover a result, report the gap.

## Wait for one peer without losing an early reply

If the return route is a drift, take a cursor **before** sending the assignment. The sender is a character, not a context id.

```sh
kj wait --from 'reviewer' --timeout 0 --json | jq '{status,cursor}'
```

Save the cursor, send the brief, and do any independent work. If the result is still missing, use that cursor:

```sh
kj wait --from 'reviewer' --since '<cursor>' --timeout 3m --json | jq '{status,block_id,cursor}'
```

For `--from`, `timeout` reports no matching delivery, not a failed job. `delivered` identifies one drift. Keep the new cursor either way. The message may reach your conversation on the next tool round. If it doesn't, read just that block with `kj block read '<block-id>'`. Don't add `--max-bytes` to `--from`.

If a peer's client is live but a promised reply is late, check for a pending decision on the assigned action. A single file prompt can stop the client. Only handle it if authorized; otherwise tell its owner what is waiting. Don't resubmit the assignment.

## A missing acknowledgment is not a failed operation

For a short follow-up, request `run_in_background: true` and `wake_on_completion: true` together on the shell call. Save the operation id. A wake signals that a receipt is available; use `kj wait --operation '<id>'` to read it. A gate or an expired continuation can leave a job without a wake.

If the connection breaks after submission, mark the outcome unknown. Check the original operation, the receiving worker's acknowledgment and the resulting state before authorizing a retry. If a side effect cannot be ruled out, hand the decision to its owner. A new turn, reconnect or stale cursor does not start a new attempt.

## Token-efficient waiting and overnight runs

Prefer the cheapest wake mechanism that can still fire:

1. **Yield idle (0 tokens):** Once independent work is running and an event wake is armed (`done`, pending ask, `wake_on_completion: true`, or `kj drive .supervisor --if-idle`), end the turn cleanly instead of waiting in-turn.
2. **Delta-filtered wait (bounded, inside cache TTL):** When monitoring several contexts in-turn, prefer `kj context status --supervisor . --delta --wait --timeout 180 --min-change attention` over full status polls; for peer/board replies, prefer `--adaptive` (1/1/4/4/40m backoff). Never loop short `sleep` or repeated full reads.
3. **Zero-LLM `tick` guard (>30m / overnight):** Beyond the 30-minute continuation window, pair a slow autostart watch track (`kj transport autostart on --track '<track>'`) with a kaish `tick` script that checks delta status / asks / fill thresholds and calls `kj drive '<ctx>' --if-idle` only on real state changes (0 tokens when nothing changed).
4. **Slim before sleeping and fence the run:** Rotate high-fill contexts with `--migrate --drop images,tool_results,thinking` before a long quiet stretch so cold wakes stay cheap. State a stop condition, a max-wake budget, and any no-push/no-deploy fence before leaving an autonomous loop running.

## End a turn deliberately

When available, `kj yield` runs alone in a foreground shell call. Inert keeps responsibility without scheduling a wake. Reporting needs `builtin.turn:done`. Both a successful report and an inert yield end automatic resumes for the current continuation chain, including work started by earlier turns. Jobs keep running. If you rely on their wake, end the turn normally instead. The gate must allow yield outright; it does not wait for approval.

## Rehearsal

> A job is expected in two hours. Your completion window is shorter. A peer offers to send a drift; the periodic monitor is dormant.

There is no confirmed two-hour wake. Ask the owner for one authorized pickup when the result is ready, or mark the gap and leave a receipt to check next time. Don't start a chain of short waits to keep the window open.
