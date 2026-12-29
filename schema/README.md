# Kaijutsu wire schemas

Cap'n Proto schemas for everything that crosses a process boundary. Each SSH
subsystem has its own file. `common.capnp` holds the value types they share
and defines no interfaces. `kaijutsu-wire` compiles all of them, and
`kaijutsu-kaishd` also compiles `kaishd.capnp`. See
[ssh-subsystems.md](../docs/ssh-subsystems.md) for who may open each one.

## Changing a schema

Cap'n Proto keeps old and new peers compatible if schemas only grow:

- **Add at the next free ordinal.** New fields, methods, union arms and enum
  values go at the end. Update the "next free ordinal" comment on interfaces.
- **Leave existing ordinals alone.** Never reuse or renumber one, and never
  change the type of an existing field or parameter. Renaming is safe.
- **Deprecate before removing.** Mark the item `# Deprecated: use X`, move
  callers off it, and later rename it `retiredNN`. The ordinal stays taken.
- **Make absence meaningful.** An older peer leaves a new field at its default,
  so choose fields whose default means "not provided". Add a `hasX` flag when
  zero is a real value.
- **Expect `Unimplemented`.** It is how a peer says it lacks a method. An
  optional callback is skipped for that peer; a required call reports it.

## Protocol major

`PROTOCOL_MAJOR` in `kaijutsu-types` is `0`. A client sends it once, when it
binds a subsystem, and the server refuses a different one. Schema changes do
not raise it.

While it is `0` we may break compatibility when that leaves a cleaner schema,
and then redeploy every peer together. Moving to `1` is a decision to stop
doing that.
