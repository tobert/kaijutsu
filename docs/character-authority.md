# Character authority

Status: built. Universal `authority.toml` is enforced for every non-internal character (`docs/rings.md`, "1A. Universal authority.toml").

A character's host-only `<config-root>/rc/<character>/authority.toml` answers
one question: what may contexts performed by this character do? The kernel
enforces the answer; rc scripts cannot grant power past it.

## The file

Named for the **character**, never `rc_dir` (a `/` maps to a nested directory
such as `audio/host`; empty, `.`, `..`, or backslash segments map to no file).
Characters sharing an rc directory never share authority.

```toml
version = 1

[native]                  # kernel-placed context
grants = ["facade:shell", "drive", "drift", "fork", "context-servers"]
optional = ["exec"]       # off until a person activates it for one context

[client]                  # client-driven context (contexts.placement = client)
grants = ["*", "facade:*", "drift", "cc", "operator"]
```

Entries use the `kj binding allow` vocabulary (`docs/tools.md`). A placement
without a table refuses context creation; nothing falls back and `*` implies no
authorities (`drive`, `house`, `context-servers`, etc.).

- **`catalog`:** Inspection, `kj price` updates, and limited non-guardian
  model metadata edits — no `house` or `config-write` (see
  [Configuration steward](character.md#configuration-steward)).
- **`listen` / `render`:** Independent optional grants for audio observation
  (`devices`, `notes`, passive MIDI inventory) and offline SoundFont rendering
  to CAS. Neither grants keeping, playback, transport, MIDI output, or beat
  detection on host files.
- **`context-servers`:** Ceiling entry admitting only the context's own
  client-declared MCP servers (`context.<context-hex>.<name>`). Declaring a
  server also requires the lineage-root person's `user` key, or the context's
  live non-person performer holding effective `exec`.

The `/config` mount refuses `rc/*/authority.toml` for read and write. Once the
kernel loads a character's file it latches `characters.authority_latched`; from
then on a missing or invalid file grants nothing and never falls back to rc.

## Enforcement semantics

- **Create & latch:** Resolved and latched before the context-insert
  transaction (pruning runs outside the transaction). Create writes the
  placement's `grants` as both binding and grant basis; rc scripts may only
  narrow it (repeating a basis grant succeeds under `set -e`).
- **Effective check:** Stored binding intersected with current `grants` plus
  exact-matching activated `optional` entries, minus standing revocations.
  Read through one function across broker, `kj`, board policy, vi, fork, and
  context info.
- **Resources (`builtin.resources`):** `list_resources`, `read_resource`, and
  `subscribe` are checked by the authority layer (standing revocations and
  converted ceilings); `unsubscribe` and teardown are never gated. Updates
  re-check at write time after any await. Unconverted contexts without
  revocations keep existing resource access.
- **Revoking vs. adding:** Removing an entry from `authority.toml` takes effect
  on the next check and prunes stored bindings, grant basis, and activations
  (re-adding requires create, rotation, or `kj binding refresh`).
  `kj binding revoke` stores a revocation that survives refresh, rebind, fork,
  and rotation; only a person's `kj binding allow` lifts it.
- **Optional activations:** Turned on per context by a person's
  `kj binding allow '<exact-entry>' '<ctx>'`; removed whenever the entry leaves
  `optional` (or changes across a kernel restart).
- **Fork & rotation:** Fork cuts the child's binding to the child's placement
  `grants`, drops activations, and carries revocations. Rotation realizes the
  successor from the current file and carries both revocations and activations.
- **Unusable file:** Narrowing (`reset`, `revoke`) still works when the file is
  missing or broken; `allow`, `refresh`, and activation fail closed.
- **Denials:** Name the character, placement, and file
  (`rc/<character>/authority.toml (placement native)`).

Implementation lives in `crates/kaijutsu-kernel/src/authority.rs`,
`crates/kaijutsu-kernel/src/mcp/binding.rs`, and
`crates/kaijutsu-kernel/src/mcp/context_servers.rs`.

## Every way in (ingress summary)

Target trust model: every ingress meets identity, reach, and presence checks.
Note that full character conversion and removing per-command lists remain open
goals ([issues.md](issues.md)); the table below reflects current reality.

| Ingress | Identity | Reach | Presence | Current state |
|---|---|---|---|---|
| kaish shell (model, MCP) | principal + performer | binding / `authority.toml` | gate / guardian | Built (`gate.toml` + `approval_rules` still active) |
| `kj` over RPC (`kjc`, TUI) | principal | binding | gate for agents | Built; argv bypasses kaish |
| Editor keys | session opener | binding | n/a (no commands) | `:r`, `:r !`, `:e` removed |
| Peer attach | owner principal | nick bound to owner | n/a | Built; `audio/` reserved; `invokePeer` retired |
| `audiod` | `audio/<host>` | `kj audio` / closed actions | guardian | Built (`attachAudioNode` / `AudioNodeCommands`) |
| `drive`, `ping`, `drift` | performer | supervisor edge | guardian | Built; person/client contexts refused |
| `replExec` | person's `user` key | context | `PreCall` hooks / gate | Built |

## Config writes

Every `/config` tree is read-only to characters across shell, file tools, vi,
`kj cp`, RPC `Vfs`, and SFTP. Reads stay open. Three callers write:

1. **The person:** live root character with their `user` key (not a bridge key).
2. **The rc lifecycle:** `ShellPolicy::Rc`.
3. **The kernel:** seeding, and `kj rc add|rm` for a `house` holder at
   canonical script paths only (`/config/rc/<dir>/<verb>/[S]XX-name.{kai,md}`),
   either after a person allows the call or under `config-writes.toml`.

Grant paths to a character in host-only
`<config-root>/rc/<character>/config-writes.toml` (separate from
`authority.toml` and unlatched; never exposed through `/config`):

```toml
version = 1
write = ["/config/kernel/council", "/config/rc/coder"]
```

Characters cannot create symlinks or hard links inside `/config` trees (even
under a grant). Host-path verbs (`kj block cat --out`, `kj block original --out`,
`kj cas get --out`, `kj cas put`, `kj play`, `kj midi send sysex`, `kj audio beats`,
`kj audio render --soundfont`) enforce the same reach and refuse kernel state
or grant files. `kj db backup` is person-only.

Known limits: in-kernel host `exec` is disabled (`ExternalExec::Deny`);
separate-UID OS isolation for host execution requires running `kaijutsu-kaishd`
under a dedicated `kaijutsu-work` account ([kaishd.md](kaishd.md)). `/config`
writes use descriptor-safe `openat`/`O_NOFOLLOW` traversal via
`LocalBackend::config_safe`. Remaining open items are tracked in
[issues.md](issues.md).

## Rollout

1. Run `kaijutsu-server rc reseed --diff` (read-only).
2. Run `kaijutsu-server authority check` (read-only comparison against live `context_bindings`).
3. Run `kaijutsu-server authority seed` for never-latched characters, then review/author `<config-root>/rc/<character>/authority.toml` for custom character names (`name != rc_dir`).
