---
name: wait-or-yield
description: Choose between a bounded wait, ending a turn with a way back, and handing back an assignment. Check what can actually wake you.
---

# Wait for evidence or give up the turn?

**A wait returns to this caller. A yield ends this turn.** Both may depend on the same operation, but only the second needs a way to start a later turn. An idle context is not proof that anyone will call it back.

## Make one decision before you stop

Complete this sentence: "I still own ___; when ___ changes, I will ___." If you own a decision you can make now, make it first. If you owe a tracked result, check `kj drift assignments` and send it to `.reply-to` before ending the turn. `done` reports to the supervisor. It doesn't close the tracked assignment, whose sender may be someone else.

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

## Wait for a tracked result or a worker needing attention

When `kj wait --help` lists `--on`, take a snapshot after creating the workers and before sending work. Check the listed IDs for existing decisions and keep the cursor. Add `--json` for timestamped `matches`.

```sh
kj wait --on '@actors,@replies' --timeout 0
```

Send the assignment. To catch a result that arrived while you were working, resume from that cursor:

```sh
kj wait --on '@actors,@replies' --since '<cursor>' --timeout 90
```

`@actors` checks current direct-worker attention, not every idle transition. `@replies` checks delivered tracked results addressed to this actor, not `done` reports or ordinary drifts. Check the assignment ID. If the cursor is stale, reconcile outstanding work with `kj drift assignments` before relying on a new snapshot. Waiting never asks for a later turn.

## End the turn and wake once for a tracked reply

If `kj yield --help` lists `--wake-on`, a kernel-driven actor with a local shell can request one later turn. Use this only when you own the follow-up and no other return path is needed.

1. **Before sending work**, run `kj wait --on '@replies' --timeout 0`. Keep that cursor. A combined `@actors,@replies` cursor will not work.
2. Send a tracked assignment with `--reply-to .`. Check any replies you already have. If you still need one, send only `kj yield --wake-on '@replies' --since '<cursor>' --expires 5m` in a foreground shell call.
3. A wake needs `drive` and a standing allow for `kj drive --if-idle`. A refusal leaves this turn open. Expiry never extends the continuation window or starts a turn by itself.

The wake is for the first unseen tracked reply, not a specific assignment. On return, check the assignment ID and reconcile the rest with `kj drift assignments`. Inspect the receipt with `kj context wake-status '<id>'` or cancel a still-armed wake with `kj context wake-cancel '<id>'`. It does not follow rotation.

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

If `kj wait --help` lists `--brief`, use `kj wait --operation '<id>' --brief` when the exit code is enough. The wait can finish successfully even if the command failed. The last ask ID does not mean approval is still pending. Omit `--brief` for the end of the logs or use `kj wait --operation '<id>' --json` to inspect the full receipt.

If the connection breaks after submission, mark the outcome unknown. Check the original operation, the receiving worker's acknowledgment and the resulting state before authorizing a retry. If a side effect cannot be ruled out, hand the decision to its owner. A new turn, reconnect or stale cursor does not start a new attempt.

## Token-efficient waiting and overnight runs

Prefer the cheapest wake mechanism that can still fire:

1. **Let a confirmed event bring you back.** A worker's `done`, an ask assigned to you or a background completion can wake you. If relying on `wake_on_completion: true`, end the turn normally where allowed. Don't call `kj yield`.
2. **Wait in this turn.** `kj context status --supervisor . --wait --timeout 180` returns the baseline if needed, then on later calls waits for attention. For just the changes and cursor, use `kj context status --supervisor . --delta --json | jq '{cursor,changed}'`. For one peer, use `kj wait --from` with that character's cursor.
3. **Past the continuation window.** Arrange a confirmed pickup with an authorized owner. Don't build a wake budget from separate status checks and drives. Two overlapping checks can spend the same wake twice.
4. **Before leaving.** Record the receipt, stop condition, wake limit and any no-push or no-deploy restriction. If the context is nearly full, plan a handoff before sleeping.

## End a turn deliberately

`kj yield` must be the only tool call of a reply. Use a single literal foreground shell command. Check `kj yield --help` on its own.

- Keep the work without scheduling a wake: `kj yield --inert --reason 'Waiting for an explicit choice'`.
- Return a report through `builtin.turn:done`: call `done` or use `kj yield --blocked --feedback 'Need the target revision'`. The other report modes are `--done`, `--gave-up` and `--refused`.

Both an inert yield and a successful report end automatic resumes for the current continuation chain, including earlier turns' work. Jobs keep running. A yield never waits for approval. If refused, the turn continues.

## Rehearsal

> A job is expected in two hours. Your completion window is shorter. A peer offers to send a drift; the periodic monitor is dormant.

There is no confirmed two-hour wake. Ask the owner for one authorized pickup when the result is ready, or mark the gap and leave a receipt to check next time. Don't start a chain of short waits to keep the window open.
