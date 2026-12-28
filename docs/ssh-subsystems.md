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
| `kaijutsu-ui` | `ui.capnp` (planned) | Authenticated user/agent/device keys (bounded by `Reader::may_read` and per-context admission) | Roster, block queries, compose input, subscriptions, boards, editor pop-ups |
| `kaijutsu-console` | `console.capnp` (planned) | Verified `KeyRole::User` for a live root person only | Console `kj`, `kj.person` asks, quiesce/status, key enrollment |
| `kaijutsu-control` | `control.capnp` (planned) | Verified user keys, enrolled agent/supervisor keys, and enrolled control-surface device keys | Assigned-reviewer ledger queue and `decideAsk` (T4), automatic `mcp-<owner>` session binding, and hardware actions and status feeds (e.g. Stream Deck). `kj.person`, `--remember`, and held root drifts still require a live `KeyRole::User`. |
| `kaijutsu-kaishd` | `kaishd.capnp` (live) | Authorized `KeyRole::Kaishd` execution peers | Confined shell execution, durable background ops, anchored file RPCs |
| `kaijutsu-audio` | `audio.capnp` (planned) | Verified live `audio/<host>` rig identity, not passive `listen` or mere context join | Clock sync, PCM/MIDI routing, `AudioNodeCommands` |
| `kaijutsu-video` | `video.capnp` (reserved) | Enrolled video rig keys | Dedicated capture/display transport and control |
| `kaijutsu-xr` | `xr.capnp` (read-only loopback fixture) | Enrolled headset `KeyRole::Device` keys (role and live enrollment planned) | Typed agent-to-headset scene commands and `SceneState` queries (live command delivery unbuilt) |
| `sftp` / `kaijutsu-share` | SFTP / share | Existing session-scoped mounts & `/r` reverse shares (built) | File transfer and reverse read-only mounts |

Invariants: one `Kernel`, one `auth.db`, one `PrincipalId`; keep administration
in `kj` rather than adding one RPC per admin verb; split only on real trust,
cadence, or versioning boundaries. Keep audio, video, and XR in separate
namespaces; align presentation with modeled clocks and timestamps rather than
multiplexing their traffic into one protocol.

The planned protocol v2 reset drops legacy `kaijutsu.capnp` interfaces as
subsystems split out. Today the server explicitly refuses a mismatched
`WIRE_VERSION` in [`World.bindKernel`](../crates/kaijutsu-server/src/rpc.rs).
A transition alias must not restore privileges removed from a subsystem.

## Driving dynamic surfaces (`kj xr` and stand commands)

- **Headset control (`kaijutsu-xr`):** `kj xr` writes durable blocks today;
  live headset consumption is unbuilt. In the target split, transcripts,
  scores, and dictation stay on `kaijutsu-ui`; scene commands and `choices`
  cards use a typed `kaijutsu-xr` channel for provenance, live presence,
  round-trip `SceneState` inspection, and no transcript replay. Local safety
  rules (2 s `AgentGate`, local `B`/`Esc` wins, only the person opens the mic)
  stay on the headset ([xr.md](xr.md)).
- **Surface commands proposal (`score.show/1`):** *The kernel can ask; the
  surface decides.* Opted-in stands (e.g. Android tablets running **Follow
  scores**) accept an exact preloaded edition/part/bar and return
  `presented` (frame submitted), `declined` (pinned/private), or
  `outcomeUnknown` (never silently retried on disconnect). Open design choice:
  add `Kernel.attachSurfaces` on `kaijutsu-rpc` vs. align with this SSH
  subsystem split ([issues.md](issues.md)).

## Phased migration path

1. Keep `kaijutsu-kaishd` as the live proving ground.
2. Extend the read-only XR rehearsal to enrolled headset devices and live
   command delivery, leaving `kaijutsu-rpc` in place for existing clients.
3. Split out `kaijutsu-console`, `kaijutsu-control`, and `kaijutsu-audio`.
   Keep `kaijutsu-video` reserved and move the remaining UI traffic to
   `kaijutsu-ui`.
