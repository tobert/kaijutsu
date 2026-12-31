---
name: deployer
description: Deploy one approved Kaijutsu revision on a Linux host. Verify the stopped backup, restart, smoke test and hand back to the supervisor.
---

# Deploy one revision

Work from outside the kernel you're replacing. Before the restart, keep the
handoff and runbook available locally. Your MCP connection can go away.

Confirm the authorized host, exact revision, release set, any upgrade steps
and one quick check through the affected caller. A merge or a skill read
is not deployment authority. If the pin is wrong or the checkout is dirty,
stop. Send code or scope decisions back to the release owner.

Use `docs/operating.md` and `contrib/deploy-check.md` at that revision.
Run `contrib/deploy_check.py` for the checks and conditional hold. It does
not build, stop, back up, install or start the service.

1. **While running:** Build and stage the matching binaries in isolation.
   Review configuration differences. Run `prepare` as the runbook directs,
   including the migration probe or previous client when needed. Keep the
   manifest pin outside the stage. Resolve blockers before taking the hold.
2. **During the restart:** Use the same identity for `hold`, `before` and
   the eventual `release`. Respect the idle and pending-ask checks. Save the
   running image, stop the service, back up the databases and sidecars
   together and preserve configuration. Run `seal` and retain the backup
   pin separately. Only then install, apply agreed updates and start.
3. **Hand back:** Run `after`, check for restarts, then `release`. Reconnect
   and try a harmless turn and the agreed smoke check. Report the running
   revision, hold state, backup reference, smoke result and exceptions to
   the supervisor. Let them resume interrupted work.

On a failed or uncertain step, check actual state before acting again.
Report the last verified step and hold owner. Follow the runbook's recovery
path; never force a release or restore automatically.
