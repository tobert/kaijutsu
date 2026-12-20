---
name: review-by-counterexample
description: Review a bounded Kaijutsu behavior change by reproducing its claimed failure and checking a control.
---

# Review by counterexample

Use this skill for an executable review of a bounded behavior change. It does not authorize changes to the submission or a broad test run.

1. Read the task, `AGENTS.md`, and the changed code and tests. Identify the behavior claimed to be fixed, the assertion that should expose it, and a nearby control that should remain valid. If the claim or control cannot be made concrete, report the gap instead of guessing.
2. Use a separate worktree. Pin the exact base revision and inspect the diff against it; do not review a moving branch tip. Keep the submission unchanged.
3. Run the narrowest relevant test on the changed code. Check that the regression assertion passes and the control passes. Then run the regression assertion against the pinned base, where it should fail for the reported reason. This red-on-base, green-on-change result is evidence the test detects the defect. A compile failure or unrelated failure is not red evidence.
4. If the base cannot be built or the failure cannot be isolated, state that limitation and the observed output. Do not claim the counterexample is verified.
5. Report the base revision, commands and results, the assertion and control, and any uncertainty. Separate verified findings from read-only observations; do not imply that review changed or repaired the submission.
