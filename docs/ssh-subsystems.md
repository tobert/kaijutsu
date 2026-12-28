# SSH Subsystems as Role and Protocol Boundaries

Status: architecture direction (2026-12-26). `sftp` and `kaijutsu-kaishd` already run as dedicated SSH subsystems; `kaijutsu-rpc` still carries UI, console administration, and audio commands in one Cap'n Proto schema (`kaijutsu.capnp`).

## Why split `kaijutsu-rpc` along SSH subsystems

Today a single `kaijutsu.capnp` schema (~1,500 lines, one `WIRE_VERSION`) serves interactive clients (TUI, Android, XR), root-person console administration, and real-time audio/MIDI daemons. Compacting unused RPC methods or changing an operator call forces every client—including Android and XR headsets—to rebuild together.

SSH natively multiplexes independent subsystem channels over **one** authenticated TCP connection. Splitting roles into a small family of subsystems gives each surface its own `.capnp` schema, its own `WIRE_VERSION`, and a protocol-level trust boundary checked at `subsystem_request`:

| Subsystem | Schema | Who may open it | Purpose |
|---|---|---|---|
| `kaijutsu-ui` | `ui.capnp` | Authenticated user, agent, or device keys (bounded by `Reader::may_read` and per-context admission rules) | Interactive client views only: context list/roster, block queries, compose input, block/turn subscriptions, boards, editor pop-ups. Stable `WIRE_VERSION` across TUI, Android, Web, and XR displays. |
| `kaijutsu-console` | `console.capnp` | Verified `KeyRole::User` SSH key for a live root person only (refused at handshake for agent/device keys) | Root-person administration: console `kj` execution, `kj.person` asks, key enrollment, kernel quiesce/status. Keeps administration in `kj` rather than duplicating verbs as RPCs. |
| `kaijutsu-control` | `control.capnp` | Verified `KeyRole::User` keys, enrolled `Agent`/supervisor keys, and enrolled control-surface device keys (such as a Stream Deck) | Assigned-reviewer ledger queue and `decideAsk` (`T4`, while `kj.person`, `--remember`, and held root drifts still require live `KeyRole::User`), automatic enrolled-agent session binding under `mcp-<owner>`, and compact hardware/operator control actions and status feeds. |
| `kaijutsu-kaishd` | `kaishd.capnp` | `KeyRole::Kaishd` execution providers only (live today) | Remote and local confined shell execution, durable background ops, typed anchored file read/edit. |
| `kaijutsu-audio` | `audio.capnp` | Verified live `audio/<host>` rig daemon identity (not passive `listen` or mere context join) | Real-time clock sync, PCM/MIDI routing, `AudioNodeCommands` (pulled out of the UI schema). |
| `kaijutsu-video` | `video.capnp` *(reserved)* | Enrolled video capture/display rig keys | Dedicated video transport/control namespace, kept separate from audio and XR. |
| `kaijutsu-xr` | `xr.capnp` | Enrolled headset `KeyRole::Device` keys *(probe schema merged; live enrollment unbuilt)* | Typed agent-to-headset command and scene-state channel (`kj xr` currently emits durable blocks; live headset consumption is unbuilt). |
| `sftp` | SFTP | Existing session-scoped mounts & reverse `/r` shares | File transfer and reverse read-only mounts. |

## Core invariants

1. **One `Kernel`, one `auth.db`, one `PrincipalId`.** Subsystems are schema and capability-surface boundaries, never separate kernels or separate identity stores. SSH authenticates the connection once (`PrincipalId` + `KeyKind: User | Agent | Device`); the server's `subsystem_request` handler authorizes which subsystems that key may open before any Cap'n Proto message parses.
2. **One connection, multiple channels.** A desk TUI authenticates once with a `user` key and opens `kaijutsu-ui` (chat, roster, boards) alongside `kaijutsu-console` (root-person `kj`) and `kaijutsu-control` (ledger triage). An enrolled agent, supervisor, Stream Deck, or headset opens only the subsystems its key kind permits.
3. **Keep administration in `kj`.** `kaijutsu-console` stays small and routes operator commands through `kj` rather than adding one RPC per admin verb.
4. **Separate media and spatial namespaces.** Audio (`kaijutsu-audio`), video (`kaijutsu-video`), and XR scene control (`kaijutsu-xr`) stay in separate namespaces rather than multiplexing together. Keeping XR separate lets it evolve rapidly after core subsystems settle while software clock/timestamp alignment (`ModeledClock`) synchronizes audio, video, and XR at presentation time.
5. **Protocol v2 reset and wire safety.** An upcoming protocol v2 reset drops historical `kaijutsu.capnp` baggage cleanly. Mismatched `WIRE_VERSION` refuses explicitly (`crates/kaijutsu-server/src/rpc.rs:1757-1764`), and transition aliases must never restore privileges removed from a subsystem.
6. **Split only on real boundaries.** A subsystem earns its own `.capnp` when it has a distinct trust boundary (`console`, `control`, `kaishd`), distinct data-plane cadence (`audio`, `video`, live VR scene commands), or independent client versioning (`ui`).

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

1. Keep `kaijutsu-kaishd` as the proving ground (already live).
2. Wire `kaijutsu-xr` (`xr.capnp` read-only probe is merged for loopback tests) with enrolled `KeyRole::Device` headset keys once live headset consumption replaces durable-block-only `kj xr`.
3. Split `kaijutsu-console` (`KeyRole::User` handshake gate), `kaijutsu-control` (ledger `T4`, automatic `mcp-<owner>` session binding, and control surfaces), `kaijutsu-audio` (`AudioNodeCommands`), and reserved `kaijutsu-video` out of `kaijutsu-rpc`, renaming the remaining lean UI surface to `kaijutsu-ui` (keeping a compatibility alias that never widens removed privileges).
