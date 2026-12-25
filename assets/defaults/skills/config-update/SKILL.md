---
name: config-update
description: Inspect, diff, and update /config/rc, /config/skills, /config/kernel/gate.toml, and host-only authority.toml without losing local overrides.
---

# Update `/config` safely

The deployed tree under `/config` is live truth; a checkout copy in `assets/defaults/` is only a draft until reseeded. Diff first, preserve deliberate local edits, and verify the effective state through the kernel.

## `/config/rc` (scripts, stances, and symlinks)

1. Compare installed files to shipped defaults without writing anything:
   `kaijutsu-server rc reseed --diff` (add `--dir '<path>'` to inspect another tree).
   The report sorts paths into missing, absent on purpose (`.keep`), differs, kept divergence, type or symlink changes, retired, local-only, character authority (status only, never content), and unchanged.
2. Inspect what a character will actually run:
   `kj rc list`, `kj rc show '<path>'`, and `kj rc plan '<character>' [verb]`.
   Stored instruction edits (`kj context instruction edit`) take effect on the next turn; `/config/rc` edits affect future lifecycle runs, new contexts, and rotations.
3. Preserve intentional overrides or removals by placing `<filename>.keep` beside the path. Neither plain nor `--force` reseed replaces a `.keep` entry.
4. Run `kaijutsu-server rc reseed` to install missing defaults while leaving diverged files alone. Use `--force` only after reviewing the diff; it refuses while any character's `rc_dir` still names a retired directory. Repoint with `kj character set '<name>' --rc '<dir>'` or place a `.keep` file in the retired directory.

## `/config/skills` (shared Markdown guides)

1. Diff without writing: `kaijutsu-server skills reseed --diff`.
2. Protect a local edit or intentional omission with `SKILL.md.keep` beside `SKILL.md`.
3. Install missing defaults with `kaijutsu-server skills reseed`. Use `--force` only after confirming no local edits will be lost.

## `/config/kernel/gate.toml` (approval policy)

`gate.toml` is read from disk on every shell submission; edits need no rebuild or reseed. `rc reseed` never touches `/config/kernel`.

1. Inspect the active file with `kj config show 'gate.toml'` and check effective posture and unused sections with `kj ledger rules`.
2. Validate edits with `kj gate check`. An invalid `gate.toml` fails closed and refuses every gated shell submission until fixed.
3. Restore the embedded default explicitly with `kj config reset 'gate.toml'`.

## Host-only `authority.toml` (and `config-writes.toml`)

These files live under `rc/<character>/` on the host, follow the character rather than its `rc_dir`, and are never read or overwritten by `rc reseed` (their contents are never printed by `--diff`).

- **Latch and fail-closed warning:** once a character's `authority.toml` is latched, a missing, unreadable, or invalid file grants nothing until the operator repairs it on the host.
- Do not assume a copy in a shared `rc_dir` affects another character; edit the character's own host file and verify effective permissions with the actual caller.
