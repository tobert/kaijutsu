# Character authority

Status: built. Characters never converted to file authority keep rc grants
(see Opting in).

A character's authority file answers one question: what may contexts this
character performs do? The kernel enforces the answer. Rc scripts start a
session; they do not grant power.

## The file

`<config-root>/rc/<character>/authority.toml`, named for the character, never
for its `rc_dir`. A `/` in the name is a nested directory (`audio/host`); a name
with an empty, `.` or `..` segment or a backslash maps to no file and is never
latched. Characters that share an rc directory never share authority,
and changing a character's `rc_dir` never changes its authority.

```toml
version = 1

[native]                  # a kernel-placed context
grants = ["facade:shell", "drive", "drift", "fork", "context-servers"]
optional = ["exec"]       # off until the operator turns it on for one context

[client]                  # a client-driven context (contexts.placement = client)
grants = ["*", "facade:*", "drift", "cc", "operator"]
```

Each entry uses the `kj binding allow` vocabulary (`docs/tools.md`). A
placement without a table is unsupported: the kernel refuses to create a
context there. Nothing falls back from one table to the other, and nothing is
implied: `*` still does not imply authorities such as `drive` or `house`.

`catalog` permits configuration inspection, price history updates and limited
changes to existing non-guardian model settings. It grants neither `house`
nor `config-write`. See the [steward setup and command list](character.md#configuration-steward).

For a musician who needs observation and offline rendering, add `"listen"`
and `"render"` to the existing placement's `optional` array. Keep the other
entries intact. The operator can activate either independently for one context;
there is no default grant. Neither entry implies `house` or the other entry.

- `listen`: inspect audio devices, observe notes and read passive MIDI inventory.
  Device identification sends a message, so it is not passive.
- `render`: turn authorized score or stored sources into a WAV in the shared
  store using the kernel's SoundFont. This does not authorize arbitrary host
  paths, private score export, or reads blocked by the character's CAS policy.

Neither permission enables keeping a recording, playback, transport control,
physical MIDI output, or beat detection on a host file. The command name in
`kj help` is an entry point, not permission for all its subcommands.

`context-servers` is the entry for MCP servers a client declares for a context
(`declareContextMcpServers`). Each runs as `context.<context hex>.<name>`, an id
no file can list because the context does not exist yet, and `*` never covers
it. With `context-servers` in `grants` (or activated from `optional`), a
context may hold the servers declared for that same context and none declared
for another, so a fork's child never uses its parent's. It raises the ceiling
only: the declaring path still writes the explicit instance grant. It implies
no other instance, `*` does not imply it, and revocations apply:
`kj binding revoke context-servers` denies all of the context's own scoped
servers (the tools leave the model's roster at once, though the stored rows
stay), and revoking one `context.<hex>.<name>` denies only that one. A person's
`kj binding allow context.<hex>.<name>` lifts a revocation of that instance
when `context-servers` is in `grants` or activated; while `context-servers`
itself stays revoked the allow is refused until it is allowed first, and
another context's scoped instance is always refused. Without
the entry a declared server is refused on a converted character, naming the
file.

A declared server is a program on the server host, so the authority entry is
not enough to declare one. The call takes the `user` key of the person at the
top of the context's supervisor chain, or a connection that performs the
context (live, not archived, not a person) while the context's effective
permissions include `exec`. Who may call and whether the grant would be
accepted are both settled before any program starts. An ACP bridge on its
character's own key therefore needs `exec` on each session that names MCP
servers; a bridge on the person's `user` key does not.

The kernel reads the file from the host. The `/config` mount refuses
`rc/*/authority.toml` for read and write, so no context and no `kj` verb can
see or change it. That is not host isolation: a host program running as the
same Unix user can still read and edit it. Edit it as a file; its history is
the audit trail.

## What the kernel does

- **Create.** Resolve the character and the placement once. In the transaction
  that inserts the context, write its binding: the placement's `grants`, and
  record those entries as the context's grant basis (what the file gave this
  context). Rc scripts then run and may only narrow it. A create script that fails leaves
  the binding the kernel wrote; no required restriction depends on a script.
- **Check.** Every check uses the effective binding: the context's stored
  binding intersected with the character's current `grants` plus any
  `optional` entries switched on for that context, minus every entry a
  stored revocation covers (revocations are read with the ceiling; a label
  that does not parse fails the read). The broker, `kj` dispatch,
  board policy, vi, fork, and context info all read it through one function.
- **Resources.** `read_resource`, `list_resources` and `subscribe` (so
  `builtin.resources` and every other caller) are gated by the authority layer
  only: they refuse an instance when a standing revocation covers it, or when
  the context is converted and its ceiling does not permit it, naming the
  revocation or the authority-file ceiling. Stored grants are not consulted: a
  context that merely does not list an instance (a console reading an external
  server, a tool-only grant) keeps its access, and so does an unconverted
  context with no revocation. Three states are kept apart: denied (above);
  a binding that does not list the instance (not a denial); and genuinely
  unbound (no stored binding and no ceiling), which is not gated. A converted
  context with an empty or absent binding is not unbound, since its ceiling
  still applies. A failed read of the binding refuses. `unsubscribe`, and the
  teardown of a release, clear or narrowing, are never gated.
- **Delivery.** Resource updates follow the same rule as the entry check: a
  context that may subscribe receives updates until the authority layer denies
  it, so a denial skips delivery (the subscription is kept, and a person's
  allow resumes it) and nothing else does. Notification fan-out (tool and log
  notices), which reaches only contexts whose stored rows include the instance,
  is checked against the full effective binding. Each check is repeated at the
  moment of the write, after any upstream read or hook has awaited, so a
  revocation that lands during one delivers and returns nothing. A subscribe that began with the instance listed is also refused if a
  narrowing removes it before the row lands, as that narrowing's sweep would have
  removed the row. A failed read
  of the binding delivers nothing and logs at error. The flush's failed-reread warning is part of the
  subscription's delivery and follows the resource rule above, not fan-out's.
- **Revoke.** Removing an entry from the file takes effect at the next check
  and, once a check observes it, removes it from every context's stored
  binding, grant basis, and activations, so adding it back reaches a context
  only through a fresh context, rotation, or `kj binding refresh`. Demoting
  an entry from `grants` to `optional` is observed the same way: the grant
  basis keeps `grants` only, and the stored binding keeps `grants` plus the
  context's activated optional entries, so promoting a demoted entry back
  restores nothing, by check or by rc, before a refresh. Removing it from a context (`kj binding revoke`, or an MCP unbind) is stored
  and survives refresh, rebind, fork, and rotation. The kernel retiring a
  context-scoped MCP server when its last session ends removes the grant and
  records no revocation, so the next attach succeeds while the file names that
  server. A revoke that changes
  nothing effective (the instance grant still covers the tool) is refused and
  not stored. A revocation covers what it names and what that entry
  contains: an instance covers its tools, `*` every instance `*` grants (not
  opt-in instances such as `builtin.turn`, nor
  context-scoped servers), `facade:*`
  every facade, and a facade (`facade:shell`) the builtin instances and tools it
  projects (`builtin.shell`, `builtin.shell:*`); an instance query and a tool
  query on a projected instance always agree. The check subtracts what a revocation covers, so a
  stored entry that survives a crash between recording and writing, a
  covering grant realized again by a refresh or rotation, and a fork's copy
  of the source's rows stay denied. `kj binding show` and `kj context info` report the effective
  view and list stored entries the file does not permit that no check has
  pruned yet, such as an optional entry no one activated. The first check
  that reads a character's file counts as a change, so converting a
  character prunes every stored entry the file does not allow, on every
  context it performs, and leaves no list of what was cut. Save
  `kj binding show` for each context before converting.
- **Add.** A new entry in the file reaches a context only through a fresh
  context, a rotation, or `kj binding refresh <ctx>` run from the console.
  Refresh rewrites the binding and the grant basis from the file and
  re-applies the context's stored revocations. A rotation realizes the
  successor from the file as it stands, so an entry the file lists again
  returns to the successor then.
- **Rc scripts.** For a converted context `kj binding allow X` from the rc
  lifecycle succeeds only when `grants` list X and X is in the context's grant
  basis: an entry the kernel wrote into this context from the file (create,
  the cut a fork makes to the file's grants, rotation, refresh, rebind). Held
  or not: a script that runs `kj binding reset` and then re-allows from the
  file's grants (companion's check-in fork) works, and an unmodified script
  that repeats a grant under `set -e` keeps working. It never restores one the
  context revoked, and never brings in an entry the file gained after the
  context was created (it is not in the basis; refused naming
  `kj binding refresh '<ctx>'`). Any other entry is refused. A context created
  before the basis existed has none recorded; its first reset (or rc allow)
  takes the stored entries that `grants` list as its basis, once. A refusal
  fails the create lifecycle and is recorded (entry, placement, file) for the
  create or attach reply's `authority_denials`.
  The basis check is waived for a context's own scoped instances
  (`context.<ctx>.<name>`) when `context-servers` is in its ceiling: the file
  never names such an id, so the ceiling entry admits it.
- **Optional grants.** An `optional` entry is off until the console turns it
  on for one context with `kj binding allow <grant> <ctx>`, which records an
  activation. A context's ceiling is the placement's `grants` plus its
  activated `optional` entries, so an entry moved from `grants` to `optional`
  is off at the next check and a stored entry with no activation is not
  allowed. Activation needs the exact entry: only a capability whose label
  equals an entry listed under `optional` is accepted (`builtin.file:read`
  under `optional = ["builtin.file"]` is refused, naming the listed entry),
  and the ceiling counts an activation only when its exact label is listed.
  A person's `allow` of a `grants` entry only lifts a recorded revocation of
  it or repeats one in the context's basis (an entry the file gained after the
  context was created arrives through `kj binding refresh`, which the refusal
  names). The exception is a context's own scoped
  instance under `context-servers`: it needs neither a revocation nor a basis
  entry. Binding-admin contexts and
  the rc lifecycle cannot activate anything. `kj binding revoke` removes the
  activation, and revoking a broader entry (`builtin.file`) removes the
  activations it covers and keeps refusing a later allow of a covered entry
  (`builtin.file:read`) while it stands. Anything above the file is refused
  for every caller, including the rc lifecycle.
- **Activation lifetime.** An activation lasts while its exact entry stays
  listed under `optional`. When a check reads a file that differs from what
  the kernel last read (the first read after a kernel start counts), it
  deletes, for every context the character performs, each activation whose
  entry the file no longer lists under that placement's `optional`: moved to
  `grants`, removed, or the table gone. An entry listed again later is off
  until the console activates it again. The file is read at each check, so an
  edit that is reverted before any check observes it is not seen; the window
  is between checks.
- **Persisting.** Every write of a stored binding (`kj binding`, `bind`, the
  bindings tool, a context-scoped server attach) refuses an entry the
  context's ceiling does not allow; narrowing and unchanged entries pass. A
  context-scoped server attach on a converted context therefore fails loudly
  unless the file names that server. The same write refuses an entry a stored
  revocation covers, naming the entry and the revocation: only a person's
  `kj binding allow` lifts a revocation. `bind` applies the same refusal to an
  instance whose row is already stored, so a context-scoped server a standing
  revocation covers never reports success while every tool is denied. The
  ceiling, the revocations and the rows the write is compared with come from
  one read. A context no
  authority file bounds ignores revocation rows.
- **Fork and rotation.** The child's binding is the source's effective binding,
  without instances a child never inherits (`builtin.perform`), cut to the
  child's placement `grants` (an activated optional entry does not
  follow a fork; activations are not copied), so a derived context never holds more than its source or its
  own file allows, and the child carries the source's revocations. The
  child's grant basis is written whenever the source is converted: a source
  with no binding row (a reset context) passes on its own basis cut to the
  child's `grants`, minus its revocations. A fork of a character with no usable table for the child's
  placement is refused, like a create. Rotation realizes the successor from
  the file and applies the predecessor's revocations and activations.
  Rotation copies activations and does not strip context-scoped grants as a
  fork does; that is safe because a file cannot name a scoped id in advance.
- **Latch.** The kernel resolves and latches a character's file before the
  transaction that creates its context, and for a character already latched it
  reads the file again there, so the prunes run outside the transaction. A
  transaction that meets an unsettled file, or one whose bytes changed after
  they were settled, refuses (it cannot prune), so a refused create cannot roll
  the latch or an observed removal back.
- **Rebind.** `kj context rebind` rewrites the binding from the file without
  running rc scripts for grants. Refresh and rebind write the binding and the
  grant basis in one transaction.
- **Unusable file.** Narrowing needs no file: `kj binding reset` and
  `kj binding revoke` on a converted context pass when the file is missing or
  broken (a revoke is still recorded), while `allow`, `refresh`, and activation
  keep failing closed, naming the file.
- **Refusals.** A denial names the character, the placement, and the file
  (`rc/<character>/authority.toml (placement native)`); it never advises a
  binding-admin context for a converted one.

## Config writes

Every `/config` tree is read-only to a character. Its shell, the kernel file
tools, vi, `kj cp`, the RPC `Vfs` capability and SFTP all refuse a change
there: a write, append, truncate, delete, rename in or out, `mkdir`, link or
`touch`. Reads stay open. The check follows the host file, so a writable
mount over the same host directory (`/tmp`, a `--rw-mount`) is refused too,
and so is removing or moving a directory that holds a tree.

Three callers keep writing:

- **The person.** A live root character writes through their own client with
  their `user` key, as before. Their `specialized-mcp` bridge key does not.
- **The rc lifecycle.** Scripts run as the kernel's work on files a person
  installed (`ShellPolicy::Rc`).
- **The kernel.** Seeding writes every tree. `kj rc add` and `kj rc rm` write
  for a caller who holds `house`, past the character's reach, after a person
  allows the call (`docs/approval-identity.md`, Changes to kaijutsu itself) or
  at a path the character's `config-writes.toml` lists, but only at a
  canonical script path (`/config/rc/<dir>/<verb>/[S]XX-name.{kai,md}`, optional `S`): never
  another tree, a stray file or a grant file. These are the sanctioned route
  for rc scripts. `kj config reset` meets the caller's reach like a file
  write: a person resets, a character needs a grant.

A person grants a character writes with a second host-only file beside its
authority file:

```toml
# <config-root>/rc/<character>/config-writes.toml
version = 1
write = ["/config/kernel/council", "/config/rc/coder"]
```

Each entry is an absolute path under `/config`; it admits that path and
everything below it. The file is read on every check and converts nothing:
it is separate from `authority.toml` and its latch, because writing an
authority file replaces a character's whole loadout. A file that does not
parse grants nothing, and the refusal says why. The `/config` mount refuses
`config-writes.toml` as it refuses `authority.toml`, so no grant reaches it,
not even one that covers `/config/rc`.

A character makes no link inside a tree, even under its grant: no symlink or
hard link there by any route, and no rename that moves a link in. A link it
placed could be swapped between a later write's check and the write. A person
still links.

The editor over RPC asks the connection's reach at each save, so a person's
bridge key opens and types but does not save `/config`.

Verbs that take a host path and bypass the VFS meet the same judgment. `kj
block cat --out`, `kj block original --out` and `kj cas get --out` refuse a
`/config` tree outside the caller's reach, judged at the file they land on,
following links, or at its parent when it does not exist yet. `kj cas put`,
`kj play`, `kj midi send sysex @<path>`, `kj audio beats` and `kj audio
render --soundfont` refuse to read the kernel's own state or a grant file.
`kj db backup` is a person's act: it copies every context and grant the
kernel keeps, so a character holding `operator` is refused, and even a
person's backup does not land in the kernel's own state.

A refusal names the tree, the character and the file:
`/config/kernel is read-only for actor; nothing was written. A person grants
actor writes under /config in rc/actor/config-writes.toml on the host.`

What this does not close: a context holding `exec` runs host programs as the
kernel's Unix user, which can write any of these files; a grant covering
`/config/rc` lets a character install scripts the rc lifecycle then runs with
these writes. A grant covering `/config/kernel` or `mcp.toml` changes what the
next `kj mcp reload` starts, and a person allows that reload. The checks judge a path and
then write it, so a link or directory changed in between is not seen
(`docs/issues.md`).

## Opting in

A character without an authority file keeps today's behavior: rc scripts
grant its loadout. Once the kernel has loaded a character's file, it records
that on the character row and from then on treats a missing or malformed file
as granting nothing; it never falls back to rc grants.

## Rollout

1. `kaijutsu-server rc reseed --diff` shows how installed rc trees differ from
   the shipped defaults, read-only.
2. A comparison report shows, per character and placement, the binding a file
   would produce next to each live context's actual binding. It changes
   nothing, and it never copies a live context's accumulated grants into a
   file.
3. Convert one character at a time by writing its file by hand. A converted
   character's rc scripts stop granting.

Compatibility caveat while characters are unconverted: resource access
(`builtin.resources` list, read and subscribe) is refused only by the
authority layer, a revocation or a converted context's ceiling. An
unconverted context has neither, so it keeps the access it has on a kernel
without this file: it can read and subscribe any registered instance's
resources, including another context's `context.<hex>.*` servers. A
converted context is bounded by its file, and `context-servers` admits only
its own scoped servers. A rehearsal on a mixed install should expect both
behaviours side by side until every character is converted.
