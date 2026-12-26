# SSH Subsystems as Role and Protocol Boundaries

Status: architecture direction (2026-12-26). `sftp` and `kaijutsu-kaishd` already run as dedicated SSH subsystems; `kaijutsu-rpc` still carries UI, console administration, and audio commands in one Cap'n Proto schema (`kaijutsu.capnp`).

## Why split `kaijutsu-rpc` along SSH subsystems

Today a single `kaijutsu.capnp` schema (~1,500 lines, one `WIRE_VERSION`) serves interactive clients (TUI, Android, XR), root-person console administration, and real-time audio/MIDI daemons. Compacting unused RPC methods or changing an operator call forces every client—including Android and XR headsets—to rebuild together.

SSH natively multiplexes independent subsystem channels over **one** authenticated TCP connection. Splitting roles into a small family of subsystems gives each surface its own `.capnp` schema, its own `WIRE_VERSION`, and a protocol-level trust boundary checked at `subsystem_request`:

| Subsystem | Schema | Who may open it | Purpose |
|---|---|---|---|
| `kaijutsu-ui` | `ui.capnp` | Authenticated user, agent, or device keys (bounded by `Reader::may_read` and seat rules) | Plain interactive client traffic: context list/roster, block queries, compose input, block/turn subscriptions, boards, editor pop-ups. Stable `WIRE_VERSION` across TUI, Android, Web, and XR displays. |
| `kaijutsu-console` | `console.capnp` | Verified `user` SSH key for a live root person only (refused at handshake for agent/device keys) | Operator surface: console `kj` execution, ledger ask feed/decisions, kernel quiesce/status, key enrollment. Keeps administration in `kj` rather than duplicating verbs as RPCs. |
| `kaijutsu-kaishd` | `kaishd.capnp` | Authorized execution peers (already implemented in Waves 2–3) | Remote confined shell execution, durable background ops, typed anchored file read/edit. |
| `kaijutsu-audio` | `audio.capnp` | Audio/MIDI daemon keys | Real-time clock sync, PCM/MIDI routing, `AudioNodeCommands` (pulled out of the UI schema). |
| `kaijutsu-xr` | `xr.capnp` | Connected headset device/seat keys | Typed agent-to-headset command and scene-state channel (see below). |
| `sftp` | SFTP | Existing session-scoped mounts & reverse `/r` shares | File transfer and reverse read-only mounts. |

## Core invariants

1. **One `Kernel`, one `auth.db`, one `PrincipalId`.** Subsystems are schema and capability-surface boundaries, never separate kernels or separate identity stores. SSH authenticates the connection once (`PrincipalId` + `KeyKind: User | Agent | Device`); the server's `subsystem_request` handler authorizes which subsystems that key may open before any Cap'n Proto message parses.
2. **One connection, multiple channels.** A desk TUI authenticates once with a `user` key and opens `kaijutsu-ui` (chat, roster, boards) alongside `kaijutsu-console` (operator `kj`, ledger triage). An enrolled agent or headset opens only the subsystems its key kind permits.
3. **Keep administration in `kj`.** `kaijutsu-console` stays small and routes operator commands through `kj` rather than adding one RPC per admin verb.
4. **Split only on real boundaries.** A subsystem earns its own `.capnp` when it has a distinct trust boundary (`console`, `kaishd`), distinct data-plane cadence (`audio`, live VR scene commands), or independent client versioning (`ui`).

## Driving the VR app dynamically (`kj xr` -> `kaijutsu-xr`)

`kaijutsu-xr` has two distinct needs:

1. **Plain UI state (`kaijutsu-ui`):** reading transcripts, score blocks, boards, roster state, and sending local dictation drafts (`xr-helper`). Reuses the exact same `kaijutsu-ui` schema as TUI and Android—zero duplicated subscription plumbing.
2. **Agent-driven dynamic scene control (`kaijutsu-xr`):** letting an agent drive the VR room directly (re-layout panels, bring a build log closer, dim the room, swap skybox/scene preset, show a `choices` card, whisper a status cue, calm/resume, inspect what panels are currently up) so voice + agent steering replaces static config panels.

### How an agent drives the headset

```text
  Voice (local lfm3-omni) ──▶ xr-helper / coordinator agent (gemini, astra, …)
                                         │
                                  calls `kj xr <verb>`
                                         │
                                  Kernel (`kj/xr.rs`):
                                  - gate.toml + authority check
                                  - finds connected `kaijutsu-xr` session
                                    (refuses loudly if none connected)
                                         │
                           typed Cap'n Proto over `kaijutsu-xr`
                                         ▼
                                    `kaijutsu-xr`:
                                  - enforces local safety rules
                                    (AgentGate 2s pacing, local B/Esc wins,
                                     only person opens mic)
                                  - applies scene change or prompts choices
                                  - returns typed `SceneAck` / `SceneState` /
                                    `ChoicePicked` immediately
```

Compared to carrying untyped JSON envelopes inside `xr-helper` text drifts (`docs/xr-design.md` §2.6):

- **Hard provenance:** only kernel-authorized `kj xr` calls can send commands down `kaijutsu-xr`; random peer drifts to `xr-helper` stay plain prose and can never spoof scene commands.
- **Immediate presence & query/response:** the kernel knows whether a headset is live on `kaijutsu-xr`, refuses loudly when disconnected, and supports round-trip scene queries (`kj xr scene inspect`) so an agent can see what's in the room before moving or spawning panels.
- **No replay hazards:** commands ride a live session channel rather than an append-only transcript log, so an old `quit` or `recenter` can never replay on reconnect.
- **Composable with `xr-helper` drifts:** prose messages, dictation drafts, and human-readable history still live in `xr-helper` over `kaijutsu-ui`, while live scene commands and interactive `choices` ride `kaijutsu-xr`.

## Phased migration path

1. Keep `kaijutsu-kaishd` as the proving ground (Waves 2–3 already live).
2. Extract `kaijutsu-xr` (`xr.capnp`) as the first new subsystem alongside `kaijutsu-ui` when wiring `kj xr` to live `kaijutsu-xr`, leaving `kaijutsu-rpc` untouched for existing clients.
3. Split `kaijutsu-console` (`user`-key handshake gate) and `kaijutsu-audio` (`AudioNodeCommands`) out of `kaijutsu-rpc`, renaming the remaining lean UI surface to `kaijutsu-ui` (keeping a compatibility alias during transition).
