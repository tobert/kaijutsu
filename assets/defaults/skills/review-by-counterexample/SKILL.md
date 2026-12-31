---
name: review-by-counterexample
description: Review a bounded Kaijutsu behavior change by reproducing its claimed failure and checking a control.
---

# Review by counterexample

Use this skill for an executable review of a bounded behavior change. It does not authorize changes to the submission or a broad test run.

1. Read the task, `AGENTS.md`, and the changed code and tests. Identify the behavior claimed to be fixed, the assertion that should expose it, and a nearby control that should remain valid. If the claim or control cannot be made concrete, report the gap instead of guessing.
2. Pin the exact base revision and inspect the diff against it; do not review a moving branch tip. Never mutate the author's branch worktree.
3. Run the narrowest relevant test on the changed code (reusing a worktree-private target if the author already built one). Check that the regression assertion passes and the control passes. When verifying the pinned base, run the regression assertion in a separate detached worktree where it should fail for the reported reason; this red-on-base, green-on-change result is evidence the test detects the defect. A compile failure or unrelated failure is not red evidence.
4. If a base checkout cannot be built cleanly or is impractical on a busy build host, verify the base path read-only (for example with `git show '<base>:<path>'` and a targeted probe) and explicitly report that a pinned-base red run was skipped. Do not claim the counterexample is verified without running it.
5. Report the base and candidate, commands and results, the assertion and control, and any uncertainty. Separate verified findings from read-only observations. For an upgrade, say which prior state the test exercised.
6. When a fix comes back, review the changed lines on the new candidate and check the original counterexample again. Say which findings remain open. A review of the earlier patch does not cover the fix.
