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
| `kaijutsu-console` | `console.capnp` | A `user` key of a live root person | Console `kj`, root-console shell draft submit, `kj.person` asks, REPL, console assist, context MCP declaration |
| `kaijutsu-control` | `control.capnp` | `user` keys, enrolled `agent` and `device` keys, and a live person's `device` key | Approval ledger queue and `decideAsk` (T4), `mcp-<owner>` session binding. `kj.person`, `--remember`, and held root drifts still require a live `user` key. |
| `kaijutsu-kaishd` | `kaishd.capnp` | `kaishd` keys only | Confined shell execution, durable background ops, anchored file RPCs |
| `kaijutsu-audio` | `audio.capnp` | An `audio` key whose principal is a live `audio/<host>` rig | Clock reports, PCM and MIDI routing, `AudioNodeCommands`, and digest-bound CAS reads (`Audio.openCas`/`AudioCasReader`) |
| `kaijutsu-video` | `video.capnp` | `video` and `user` keys | Reserved namespace for capture and display |
| `kaijutsu-xr` | `xr.capnp` | `user` keys and enrolled `device` keys | Typed scene commands to a headset and `SceneState` queries |
| `kaijutsu-surface` | `surface.capnp` | `user` keys and enrolled `device` keys | Typed control & telemetry for interactive surfaces (music-stand tablets, displays) via `kj surface` |
| `sftp`, `kaijutsu-share` | SFTP, share | `user`, `agent`, and `unknown` keys (a share from an `unknown` key needs an enrollment) | Session-scoped mounts and read-only `/r` reverse shares |

Invariants: one `Kernel`, one `auth.db`, one `PrincipalId`; keep administration
in `kj` rather than adding one RPC per admin verb; split only on real trust,
cadence, or compatibility boundaries. Audio, video, and XR keep separate
namespaces; align presentation with modeled clocks and timestamps rather than
multiplexing their traffic into one protocol.

Audio rigs stay barred from `sftp` and `kaijutsu-ui`. CAS prefetch uses the
digest-bound, range-limited `Audio.openCas` / `AudioCasReader` capability
(live rig and effective CAS grant checks before existence, one audit row per
object, live recheck on each 1..256 KiB read, no fallback); captured takes
travel the other way as `pull-v1` keep reads over `AudioNodeCommands`.
`Audio.readAudioConfig` keeps its existing allowlist (audio config files and
`/v/cas/**`). Android's Pocket Cue Monitor keeps its ordinary `user` key SFTP
path.

A client sends its protocol major when it binds, and the server refuses a
different one. Schema changes follow [schema/README.md](../schema/README.md).

## Submitting a shell draft from a root console

Compose edits and command results stay on `kaijutsu-ui`. In your own live root
console, `Console.submitShellDraft` runs the stored draft through kaish on
`kaijutsu-console`. The call verifies your live `user` key, console ownership,
and the submit and shell facades. It accepts only an exact match for the
stored draft, including whitespace. Your submitted copy is never executed.
After pre-call checks, the kernel verifies that the connection still has its
live user key and that the original root console is still current before
consuming the draft. If either check fails, or a sibling changed or consumed
the draft revision, nothing runs and any remaining draft stays in place.

Console-only `kj` verbs also recheck the live key and the original root console
when they run. Switching context within a program does not carry that access
to the new context. If a pre-call gate would need to store the program for
later approval, the submit refuses without opening that ask or consuming the
draft: the approval worker cannot recreate a live Console invocation. For a
standalone `kj` verb, `:kj` uses the separate structured Console path and its
existing approval behavior. `kaijutsu-ui` does not inherit Console access.
If the server does not implement `submitShellDraft`, the client reports that
failure rather than retrying the command on `kaijutsu-ui`.

## Driving dynamic surfaces (`kj xr` and stand commands)

- **Headset control (`kaijutsu-xr`):** `kj xr` sends typed scene commands to an
  attached headset. Transcripts and scores stay on `kaijutsu-ui`; scene
  commands and `choices` cards use the `kaijutsu-xr` channel for provenance,
  live presence, round-trip `SceneState` inspection, and no transcript replay.
  Local safety rules (the 2 s `AgentGate`, local `B`/`Esc` wins, only the person
  opens the mic) stay on the headset ([xr.md](xr.md)).
- **Interactive surfaces (`kaijutsu-surface`):** *The kernel can ask; the
  surface decides.* `kj surface` inspects and drives attached surfaces (music
  stand tablets, wall displays) with durable SSH key identity plus temporary
  aliases (`kj surface alias`), battery/display telemetry, and local safety
  gates enforced on the device: remote commands apply only while in Stand Mode
  (`notInStandMode` otherwise), pinned charts return `heldLocal` unless
  `--force`, and remote CAS clip capture (`kj surface record`) requires both
  Stand Mode and the device's local "Allow remote mic" opt-in (`micNotArmed`).
