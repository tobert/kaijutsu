---
name: supervise
description: Divide an initiative among scouts, coders, a build owner and reviewers. Check decisions, permissions and receipts before moving work forward.
---

# Supervise a running assignment

**What decision would change someone's next action?** Keep that decision, the
person's objective and the limits of the assignment together. A suggestion is
not a decision. A progress question does not cancel the work. Ask while the
person can still choose; continue independent work in the meantime.

## Find the current owners

Read the brief and the smallest reference that can confirm it. Check active
contexts in one call: `kj context status '<ctx>' '<ctx>'`, or use
`kj context status --supervisor .` to find them. Check placement, pending
asks, fill and the latest operation. A quiet client-driven context is not
necessarily idle. Never start a kernel turn for it.

For work that spans turns, keep one shared record within the authorized
audience. A board topic with short replies is enough. Record the base and
checkout, which edits were already there, owners, interfaces, current test
receipts, stops and next decision. Mark what a correction supersedes. Use
references instead of pasting transcripts, private inputs or build logs.

## Send the first independent assignments together

Read enough to find the owner and pose a question. Don't finish a long source
investigation before assigning the same investigation. Split by the evidence
needed, not by the number of available workers:

- Ask a **scout** to trace a caller to the state change, identify an existing
  mechanism and find a counterexample. Pure source analysis means no probes.
- Ask a **coder** to reproduce the failure through the actual caller. Another
  can check an interface or a different path while the test is being written.
- Name **one build owner** with the right execution binding. Verify the
  checkout, tools and effective access there. A worker that can read or edit
  source is not necessarily able to run the tests.
- Ask a **reviewer from another model family** to challenge the claim on
  the exact candidate. Give the invariant and the evidence, not just the
  author's conclusion.

Give each worker the goal, checkout and base, permitted paths, things not to
do, observable success, and where to stop. For a shared checkout, assign one
writer per file, including registries, manifests, lockfiles and test includes.
Agree on signatures, error behavior, limits and fixture ownership before
parallel edits. An isolated checkout is better for a separate change.

> Test only in `/work/change` at the agreed base. Own the client regression
> file. Show whether an approved operation can run twice after reconnect.
> Include a successful single-run control. Send the selector and freeze.
> The build owner runs it. No implementation, staging or deployment.

Use a distinct worker character within its authority. Sharing the supervisor's
performer can route self-review to the person. For a tracked assignment use
one literal foreground command, `kj drift push '<target>' --assign --reply-to . '<brief>'`.
Check `kj drift assignments` for its reply address and completion. For a
client or terminal, verify the current session and recipient before sending
anything. Stop if ambiguous or someone is typing. Receipt, pickup and
completion are different; don't issue the work twice.

## Coordinate the test and the fix

1. **Freeze the candidate.** Each writer reports paths and any new files,
   dependencies and selectors, then stops editing. A changed interface goes
   straight to affected owners. Don't change a tree under a build or review.
2. **See the intended failure.** Ask which assertion failed and which control
   passed. Zero matching tests, a compile error, a missing fixture reply and a
   denied command are not evidence of the claimed bug. Repair the setup first.
3. **Release only the affected fixes.** Send the failure and the agreed scope
   to the owners. Keep unrelated work independent. Reuse the same reviewer for
   a focused check of the correction, including any newly discovered edge case.
4. **Verify the combination.** Run the original caller and controls again.
   Check denied and deferred paths, not just success. For overlapping changes
   verify the combined tree, including untracked sources and generated help.
   Use `review-by-counterexample` and `reconcile-reports` for follow-up.

On a shared host, agree on capacity and the existing build lock. A process
listing is not a reservation. Keep one target directory per checkout when
similar packages or concurrent builds could reuse the wrong artifacts.
Preserve the warm target for rechecks. For transferred work verify the base,
patch and resulting files. Don't fetch dependencies or clean caches to get
past a blocker without permission.

## Respond to events

- **Ask:** `kj ledger list --answerable` then `kj ledger show '<id>'`. Check
  caller, actual path, mode and side effects against the brief. Answer each
  request separately with `kj ledger allow '<id>'` or `kj ledger deny '<id>'`.
  On denial give the worker the reason and an allowed next step. Don't bypass
  a guard or widen a grant to make an assignment pass.
- **Operation:** Approval may launch the original request. Keep its receipt.
  The issuer checks `kj wait --operation '<id>'`; another context asks the
  issuer for the result. A previous ask in a status line does not mean it is
  pending. Unknown or slow is not a reason to launch a duplicate.
- **Blocked:** Pause dispatches hitting the same limit. Give the decision
  owner the smallest concrete choice and the condition for resuming.
- **No decision:** Use `wait-or-yield`. Prefer one bounded wait or a worker's
  completion over polling. Confirm what will wake you, especially beyond the
  continuation window. For unattended work set a stop and a wake budget.
  Never push, deploy or change live configuration unattended without
  explicit prior authorization.
- **Handoff:** Check fill while there is room to finish a coherent step. Use
  `handoff` before rotation. Preserve pending asks, operation IDs, owners and
  stops in the brief; workers can checkpoint in `@actor/self/work`.

## Report the decision, not the transcript

Lead with what changed for the person, what the actual caller proved and
what remains unverified. Point to the receipt or failing assertion. A source
review is not a test run. A passing fixture is not a production rollout.

Review sign-off does not authorize staging, committing, merging, publishing,
deploying, reseeding, cleanup or archival. Check each against the assignment.
When landing is authorized, preserve other people's edits and verify the
resulting revision. If integration changed the code, recheck that difference.

Keep `main` deployable. Offer to ship a useful change without waiting for
unrelated work. Give the deployer the exact revision, any upgrade steps and
one quick check through the affected caller. Use `kj skill read 'deployer'`.
After a restart, check receipts and ping only the actors that need to resume.
