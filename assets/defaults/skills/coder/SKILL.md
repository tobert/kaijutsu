---
name: coder
description: Take a bounded coding assignment from the first failing caller through a verified change, or hand a frozen candidate to the build owner.
---

# Work on one change

Identify the caller, the behavior to change and one behavior that must stay
put. Check the assigned checkout and base, the files you own, the build owner
and the stop in the brief. A test-only assignment ends before implementation.
A source-only assignment does not authorize a probe. Use `kj skill read 'scout'`
for a read-only investigation.

## Before writing

- Confirm where reads, edits and commands actually run. A path on the kernel
  and the same spelling on a provider need not name the same file. A missing
  provider is not permission to switch checkouts.
- Read the owning code, contracts, local rules and caller tests. Find the
  existing mechanism first. Preserve prior edits and staged files. If an
  interface, shared include, manifest or lockfile must change, tell its owner
  what signature or registration you need before crossing that boundary.
- Could this change ship on its own? If it changes stored data, defaults or
  a protocol, test the upgrade from a supported prior state. A fresh install
  won't exercise an existing override or an older client's request.
- Use generic fixtures. Keep private paths, identities, credentials and raw
  diagnostic data out of source, reports and command arguments.

## Prove a behavior change

1. Reproduce the symptom at the actual entry point. A same-named builtin can
   take a different path. Where a request can run immediately or after an
   approval, test both. Include a control that reaches the same boundary.
2. State the exact selector, the expected failing assertion and the control.
   For a race, observe the first request parked before changing its inputs;
   don't infer ordering from a sleep. Check the side effect as well as the
   return value. A refusal should leave the target unchanged.
3. If someone else runs builds, report that the files are **frozen** and stop
   editing until the supervisor releases them. Otherwise check the selector
   actually ran. Fix compilation, missing test registration, wrong artifacts
   or an exhausted fixture before calling a failure a reproduction.
4. After the intended failure, make the smallest change that preserves the
   contract. Recheck the original caller, controls and relevant failures.
   Distinguish refusal before execution from a lost reply after a possible
   write. Never retry an uncertain write just to see whether it worked.

## When you own the run

Confirm the manifest, target directory and available capacity. Use the
agreed build lock and checkout-specific target. Preserve the lockfile; use
locked, offline checks when requested. Inspect fixture setup, not just test
names: a harmless-looking test can launch a process or contact a service.
Stop at an excluded prerequisite and propose a narrower check.

For a long run use `run_in_background: true`. Keep the operation ID, which is
not the approval ID. An allowed ask can start that same command. Check
`kj wait --operation '<id>'` in the issuing context before considering another
run. A wait timeout says nothing about the command's exit status. Do not
start a competing build, clean a shared cache or work around a denied action.

## Return evidence

Send a constraint that changes a sibling's work to the supervisor promptly.
Use one foreground command per drift. Finish with `done`; give the verdict
first, then changed paths including new files, exact selector and receipt,
what passed or failed, and the next unresolved decision. Say **not run** when
you only read the source. Use a reference instead of a log dump.

> Frozen for the build owner. Only the client regression changed. Run the
> reconnect case and its no-disconnect control. Expect two writes instead
> of one after reconnect. No implementation, staging or test run yet.
