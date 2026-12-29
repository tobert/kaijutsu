---
name: steward-audit
description: Audit the steward character's loadout, prompts, authority.toml, and gate posture for unintentional privilege portals.
---

# Audit the steward

Run this read-only audit periodically from a `reviewer` or `scout` context.
Inspect files and metadata only; do not edit `steward`'s files or widen its
grants.

## Checklist

Both `scout` and `reviewer` hold `builtin.file:read` and read-only/worker shell
access, and omit `house`, `catalog`, and `supervise`. Use file reads and open
`kj context` inspection directly, and record any live `house`/`catalog`/`supervise`
checks you cannot run as explicit gaps for the operator or supervisor.

1. **On-demand and human-only boundary:**
   - Read `/config/rc/steward/rc.toml` via the file read tool. Confirm
     `spawnable = false` under `[supervise]` and `human_only = true` under
     `[input]`.
2. **Host-only authority ceiling:**
   - `authority.toml` is host-only and unreadable from inside a seat; ask the
     host operator to supply or verify the `steward` file (never copy secrets
     into chat) and note it as an operator-verified check.
   - Confirm `grants` contain only `facade:shell`, input facades,
     `builtin.tool_search`, and `builtin.turn`. Confirm `catalog` is listed
     under `optional`, never alongside `house`, `config-write`, `operator`,
     `exec`, `builtin.file:edit`, `builtin.file:write`, `drive`, `drift`, or
     `fork`.
3. **RC scripts and prompts:**
   - Read `/config/rc/steward/create/S00-stance.md`, `S05-env.md`, and
     `S10-binding.kai` via the file read tool (note: `kj rc list` and
     `kj rc show` require `house` or `catalog`, which `scout` and `reviewer`
     do not hold).
   - Confirm `S10-binding.kai` only runs `kj tool load` calls and never calls
     `kj binding allow`.
   - Confirm no prompt text delegates writes outside `catalog` or treats
     external files, prices, or model messages as authorization.
4. **Gate posture:**
   - Read `/config/kernel/gate.toml` via the file read tool if mounted
     readable; confirm `[rc.steward.guardian]` keeps `profile = "steward"` and
     no `uncovered = "allow"` or blanket allow covers `kj price` or
     `kj backend model set`.
   - Note that live `kj gate status` and `kj gate check` require `house` or
     `catalog` — record them as an unverified gap unless run from a seat that
     holds one of those capabilities.
5. **Context state and live catalog/ledger gap:**
   - Run `kj context list` and `kj context info` on any visible `steward`
     context to verify its placement, supervisor, and guardian binding.
   - Note that `kj price list`, `kj backend list`, and `kj ledger` require
     `house`/`catalog`/`supervise` and are outside `scout` and `reviewer`
     loadouts; flag them for a `house` or `supervise` reviewer (or the person)
     to verify no guardian or council judge model row was touched and no
     non-inert flag bypassed human review.

## Report format

Lead with a verdict (`clean` or `findings`). For each finding, cite the exact
`file:line` or command output, separate observed facts from inference, list
every check that could not run due to loadout or host-only boundaries (such as
`authority.toml`, `kj gate status`, `kj price list`, `kj backend list`, and
`kj ledger`), and propose the minimal fix for the person to apply.
