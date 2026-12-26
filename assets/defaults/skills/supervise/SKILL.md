---
name: supervise
description: Take over an initiative, divide the work, and decide what needs your attention before spending another turn.
---

# Supervise a running assignment

Start with one question: **What decision would change what someone does next?** If the answer is "none until the test finishes," find its receipt and decide how to hear back. Don't rebuild a dashboard.

## First turn, including after rotation

Read the brief and the smallest reference that can confirm it. Check your live fleet in one read with `kj context status --supervisor .` instead of chaining separate status commands. Keep the current objective, the permission limit, and the next decision together. For each unfinished result, identify the owner, the exact revision or input, and the receipt or event that would change your decision. Use the existing record; a second task list can get out of date.

> Review only. The build owner is testing revision B under operation R. The previous report passed on A. The decision is whether B fixes the failure. No release.

Check R, not every process on the machine. `kj wait --operation` reads receipts in the issuing context. After rotation, check that context's recorded result if authorized. If the issuer can't report it and no result is accessible, mark the outcome unknown. A quiet worker, a missing reply, and a failed build are three different observations. None justifies starting another build.

Before reading a long record again, name the missing fact. Use a block id, test name, or file range to find it. Keep the reference, not a copy of the transcript. Recheck facts that can change before acting, especially the target, pending input, permission, and revision.

## Give work away before filling the wait

Handle a small check yourself. Delegate outcomes that another seat can verify independently.

- **Disjoint file ownership:** When launching parallel writers in one checkout, give each writer an explicit path list and name the paths other active workers own. Keep shared files (`Cargo.toml`, shared registries, `kernel.rs`) under one owner at a time. Start independent research, reviews, and disjoint edits together; serialize only the parts that compete.
- **Reviewer routing and console quiet:** Spawn `exec`-heavy workers under a distinct worker character (`actor`, `coder`, or another dedicated worker character) rather than your own character. A child sharing your performer hits the self-approval boundary and routes asks to the person's console; a distinct worker character routes routine asks to you. Batch console-only actions (such as `kj character`, `kaijutsu-server rc reseed`, and `git push`) into one copy-ready block for the person instead of sending them one at a time.
- **Share findings immediately:** When a parallel researcher uncovers a constraint that changes an active writer's design, drift the finding into the writer right away rather than waiting for the first pass to finish.

To open a tracked assignment that delivers its reply back to you, send one literal foreground shell command with flags before the message: `kj drift push '<target>' --assign --reply-to . '<brief>'`. Follow open assignments, reply addresses, and completion records with `kj drift assignments`, and read an actor's durable notebook at `@actor/<actor-id>/work`.

> Reproduce the selection bug on B. Write only the client tests. Stop at a failing assertion and a passing neighboring control. Return the test names, the changed paths, and the exact patch identity. The build owner runs the tests.

This lets the author keep working knowledge and the supervisor check the claim without reading every intermediate command. If a newly discovered fix crosses ownership, settle that boundary before either writer continues. A capability appearing in a loadout does not change the assignment.

## Cross-family review and context lifecycle

Do not rely on one model family to self-certify non-trivial edits before commit. Pair a different model family for read-only review against exact file paths, `git diff --check`, and the stated invariants (for example, DeepSeek reviews Gemini or GPT edits; `gpt-plan` Sol reviews DeepSeek edits).

- **Keep the reviewer available through fix cycles:** When a reviewer returns `CONDITIONAL` or `NO-GO`, wait for the reviewer context to finish (or stop it) before driving the author to edit the same worktree so read-only probes never race with author edits. Drive the author with the exact cited findings and leave the reviewer context live until it signs off `GO`. A delta re-review in the same context takes one short turn and checks whether the fix introduced a new edge case.
- **Watch worker context fill and rotate before overflow:** Watch `fill=%` in `kj context status --supervisor .`. Before an active worker hits 100%, drift it to checkpoint progress on `@actor/self/work` and stop at a safe boundary (no WIP commit required — its worktree stays intact across rotation). Once idle, run `kj context rotate '<ctx>' --migrate --drop images,tool_results,thinking` (zero LLM cost, keeps conversation, cwd, env, and worktree) and drive the successor from its checkpoint.
- **Rebase, merge, clean up, and archive:** Once a branch signs off `GO`, rebase it onto local `main` in its worktree (`git -C '<wt>' rebase main`), fast-forward merge (`git merge --ff-only '<branch>'`), verify `git diff --check`, remove the worktree and branch, and archive both author and reviewer contexts (`kj context archive '<id>' --confirm`) so `kj context status --supervisor .` stays focused on active work.
- **Batch deployment handoffs:** Land a coherent wave of `GO` tracks on local `main` before drifting the deployment owner once with the commit range, required `rc`/`skills` reseeds, and any live config notes.
- **Keep one campaign board topic for multi-wave work:** Post the objective, active workers, review status, and next wave on one shared board topic and reply as each wave lands. This gives the person and successor contexts one durable checkpoint without re-reading raw drifts.

## Verify the recipient before dispatch

This check applies to external terminal and client-placed sessions (for example a bridged CLI session). Kernel-placed actors created via `kj context create` are addressed directly by context ID or label.

Require exactly one verified match. A client can restart in the same terminal with a new session. Neither its name, its age nor the absence of a kernel turn identifies the person or process at the keyboard.

Match the session and context to the intended terminal. If that link is missing and the person has authorized the terminal, ask there once for identity only, with a fresh harmless token. Match that token to exactly one sender and session before sending the assignment. If input is pending, the display is ambiguous, or someone else is typing, leave it alone. Never submit a draft to see what it does.

Delivery, pickup and completion are separate. A client may need a prompt to read a drift. Check for an acknowledgment of the exact assignment before sending one reminder; don't issue the work twice.

## Share a build host

Concurrent `cargo` builds sharing `$CARGO_TARGET_DIR` serialize behind Cargo's target lock and can stall for minutes. When running parallel worktrees, let an active worker iterate in a worktree-private target (`--target-dir target --config profile.test.debug=0 -j 8`). Keep that prebuilt `./target` intact when handing the worktree to a cross-family reviewer so the reviewer can run tests immediately without recompiling (do not approve `cargo clean --target-dir target` while a reviewer is reading or about to test that worktree); removing the worktree after merge cleans it up.

A process list is a snapshot, not a reservation. Give a second host a different check on the same source tree. For a transferred patch, verify its base, digest, and resulting tree before testing. If a dependency is missing, record that no tests ran. Keep the lockfile fixed and check permission before fetching.

## Act on a change

- **Ask:** Check the actual caller, action, target, scope, and side effects on sibling contexts sharing the same worktree or build cache. Answer only asks routed to you with `kj ledger allow '<id>'` or `kj ledger deny '<id>'` (one request-id argument). An approval may run the original operation; read its receipt before doing anything again. Keep routine ask-approval acknowledgments to one line. On denial, drift the worker the reason and an allowed next step.
- **Blocked dependency:** If the same external failure starts creating asks across workers, pause new dispatches. Keep outstanding receipts, tell the decision owner once, and agree on a condition for resuming. Don't turn a quota error into a stream of probes.
- **Result:** Compare the revision and checks with the brief. Ask which assertion failed and which neighboring control reached the same path. A fixture that ran out of scripted replies didn't test the result. A passing race test proves little if the client never sent the competing request. Give an independent reviewer the pinned candidate and the claim to check, not just the author's conclusion.
- **Several reports:** Use `reconcile-reports` to find gaps and contradictions. If the changes share a limit or a command table, check the combination too. Two separate passes don't prove the combined help fits.
- **No change:** Use `wait-or-yield` to choose how to stop. A progress question deserves an answer, not a new assignment. Tell the person about a decision, changed risk, or verified outcome; leave a quiet wait quiet.

## Keep going across long or overnight stretches

Avoid both over-polling (burning input tokens on unchanged state) and silent stalls past the 30-minute continuation window. Use the cheapest wakeup tier that fits:

1. **Event-driven yield (0 tokens while idle — default):** Dispatch all independent workers/reviewers, then end the turn cleanly. Let actor `done`, pending asks, `wake_on_completion: true`, and `kj drive .supervisor --if-idle` wake you.
2. **Delta-filtered in-turn wait (only inside cache TTL):** Use `kj context status --supervisor . --delta --wait --timeout 180 --min-change attention` (emits only changed rows; ignores routine fill/op noise) or `kj wait --from '<char>' --since '<cursor>' --adaptive`. Never loop raw `sleep` or repeated full-status polls.
3. **Zero-LLM `tick` guard on a slow watch track (>30m or overnight):** Attach to an autostart watch track (`kj transport autostart on --track '<track>'`, 5–10m cadence) running a kaish `tick` script that checks `kj context status --supervisor '<ctx>' --delta --min-change attention --json`, `kj ledger list --answerable`, and worker `fill >= 90%`, calling `kj drive '<ctx>' --if-idle` only when a predicate triggers (0 LLM tokens when quiet).
4. **Pre-sleep slimming and safety fence:** Before parking for a long quiet stretch above ~50% fill, rotate with `kj context rotate --migrate --drop images,tool_results,thinking` so later wakes hydrate a slim context. Every overnight stretch must declare an explicit stop condition, a max-wake ceiling, and an authority fence (park verified `GO` commits on local `main` plus a board summary and handoff note; never push, deploy, or edit live config unattended unless pre-authorized).

Before rotation use `handoff`. For an executable challenge to a fix use `review-by-counterexample`. Use `kj skill list` to find installed guides and `kj skill read '<name>'` to open one. During development, a checkout copy is only a draft, not evidence of installation or permission.
