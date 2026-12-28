# SSH Subsystems as Role and Protocol Boundaries

Status: architecture direction (2026-12-26). `sftp`, `kaijutsu-share`, and
`kaijutsu-kaishd` already run as dedicated SSH subsystems, and `xr.capnp` exists
as a read-only loopback rehearsal fixture; `kaijutsu-rpc` still carries UI,
console administration, and audio commands in `kaijutsu.capnp` (**2,358 lines**).

## Target subsystem split

SSH multiplexes independent subsystem channels over **one** authenticated
connection (`PrincipalId` + `KeyRole { User, SpecializedMcp, Kaishd, Unknown }`
in `crates/kaijutsu-server/src/auth_db.rs`). Splitting roles gives each surface
its own `.capnp` schema, `WIRE_VERSION`, and handshake check at
`subsystem_request`:

| Subsystem | Schema | Who may open it | Purpose |
|---|---|---|---|
| `kaijutsu-ui` | `ui.capnp` | Authenticated user/agent/device keys (bounded by `Reader::may_read`) | Roster, block queries, compose input, subscriptions, boards, editor pop-ups |
| `kaijutsu-console` | `console.capnp` | Verified `user` key for a live root person only | Console `kj`, ledger feed/decisions, quiesce/status, key enrollment |
| `kaijutsu-kaishd` | `kaishd.capnp` | Authorized execution peers (built) | Remote confined shell execution, durable background ops, anchored file RPCs |
| `kaijutsu-audio` | `audio.capnp` | `audio/<host>` keys | Clock sync, PCM/MIDI routing, `AudioNodeCommands` |
| `kaijutsu-xr` | `xr.capnp` | Connected headset keys (rehearsal stub built) | Typed agent-to-headset scene commands and `SceneState` queries |
| `sftp` / `kaijutsu-share` | SFTP / share | Existing session-scoped mounts & `/r` reverse shares (built) | File transfer and reverse read-only mounts |

Invariants: one `Kernel`, one `auth.db`, one `PrincipalId`; keep administration
in `kj` rather than adding one RPC per admin verb; split only on real trust,
cadence, or versioning boundaries.

## Driving dynamic surfaces (`kj xr` and stand commands)

- **Headset control (`kaijutsu-xr`):** Plain transcripts, scores, and dictation
  stay on `kaijutsu-ui`; live scene commands and `choices` cards ride a typed
  `kaijutsu-xr` channel for hard provenance, live presence, round-trip
  `SceneState` inspection, and no transcript replay hazards. Local safety rules
  (2 s `AgentGate`, local `B`/`Esc` wins, only the person opens the mic) stay
  on the headset ([xr.md](xr.md)).
- **Surface commands proposal (`score.show/1`):** *The kernel can ask; the
  surface decides.* Opted-in stands (e.g. Android tablets running **Follow
  scores**) accept an exact preloaded edition/part/bar and return
  `presented` (frame submitted), `declined` (pinned/private), or
  `outcomeUnknown` (never silently retried on disconnect). Open design choice:
  add `Kernel.attachSurfaces` on `kaijutsu-rpc` vs. align with this SSH
  subsystem split ([issues.md](issues.md)).
