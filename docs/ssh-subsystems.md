# SSH Subsystems as Role and Protocol Boundaries

Status: built, except `kaijutsu-video` (reserved; bind and ping only) and the
`score.show/1` surface proposal. Each role connects over its own SSH subsystem
with its own schema under `schema/`. The server refuses the `kaijutsu-rpc`
subsystem name and any unknown name.

## Subsystems

SSH multiplexes independent subsystem channels over **one** authenticated
connection, identified by a `PrincipalId` and a `KeyRole`
(`crates/kaijutsu-server/src/auth_db.rs`). `ssh.rs` checks the role, and the
key's live standing, when the subsystem is opened.

| Subsystem | Schema | Who may open it | Purpose |
|---|---|---|---|
| `kaijutsu-ui` | `ui.capnp` | `user`, `agent`, `device`, and `unknown` keys (bounded by `Reader::may_read` and per-context admission) | Roster, block queries, compose input, subscriptions, boards, editor pop-ups |
| `kaijutsu-console` | `console.capnp` | A `user` key of a live root person | Console `kj`, `kj.person` asks, REPL, console assist, context MCP declaration |
| `kaijutsu-control` | `control.capnp` | `user` keys, enrolled `agent` and `device` keys, and a live person's `device` key | Approval ledger queue and `decideAsk` (T4), `mcp-<owner>` session binding. `kj.person`, `--remember`, and held root drifts still require a live `user` key. |
| `kaijutsu-kaishd` | `kaishd.capnp` | `kaishd` keys only | Confined shell execution, durable background ops, anchored file RPCs |
| `kaijutsu-audio` | `audio.capnp` | An `audio` key whose principal is a live `audio/<host>` rig | Clock reports, PCM and MIDI routing, `AudioNodeCommands` |
| `kaijutsu-video` | `video.capnp` | `video` and `user` keys | Reserved namespace for capture and display |
| `kaijutsu-xr` | `xr.capnp` | `user` keys and enrolled `device` keys | Typed scene commands to a headset and `SceneState` queries |
| `sftp`, `kaijutsu-share` | SFTP, share | `user`, `agent`, and `unknown` keys (a share from an `unknown` key needs an enrollment) | Session-scoped mounts and read-only `/r` reverse shares |

Invariants: one `Kernel`, one `auth.db`, one `PrincipalId`; keep administration
in `kj` rather than adding one RPC per admin verb; split only on real trust,
cadence, or compatibility boundaries. Audio, video, and XR keep separate
namespaces; align presentation with modeled clocks and timestamps rather than
multiplexing their traffic into one protocol.

A client sends its protocol major when it binds, and the server refuses a
different one. Schema changes follow [schema/README.md](../schema/README.md).

## Driving dynamic surfaces (`kj xr` and stand commands)

- **Headset control (`kaijutsu-xr`):** `kj xr` sends typed scene commands to an
  attached headset. Transcripts and scores stay on `kaijutsu-ui`; scene
  commands and `choices` cards use the `kaijutsu-xr` channel for provenance,
  live presence, round-trip `SceneState` inspection, and no transcript replay.
  Local safety rules (the 2 s `AgentGate`, local `B`/`Esc` wins, only the person
  opens the mic) stay on the headset ([xr.md](xr.md)).
- **Surface commands proposal (`score.show/1`, unbuilt):** *The kernel can ask;
  the surface decides.* Opted-in stands (for example Android tablets running
  **Follow scores**) would accept an exact preloaded edition, part, and bar and
  return `presented` (frame submitted), `declined` (pinned or private), or
  `outcomeUnknown` (never silently retried on disconnect). The open choice is
  which schema carries it ([issues.md](issues.md)).
