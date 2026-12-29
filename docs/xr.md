# Kaijutsu XR

A VR-first spatial client. Built on `beyondsky`'s seated 3DoF model
(`ash` + `openxr` + `gilrs` + `vt100`) with `kaijutsu-abc`, `kaijutsu-audio`,
`kaijutsu-client`, and `kaijutsu-present`.

- **TUI (`kaijutsu-tui`):** desk work, editing, diffs, ledger triage, `user`-key
  confirmations, break-glass console, kitty previews.
- **Android (`android/` + `kaijutsu-android-core`):** pocket/piano stand,
  on-device speech, USB MIDI, ABC stand, Record Clip.
- **XR (`kaijutsu-xr`):** spatial music stand and ensemble room (Bigscreen
  Beyond 2 via Monado/OpenXR or SteamVR; keyboard + gamepad via `gilrs`).

## Built and unbuilt

- **Built:** Live kernel attach (`live.rs`: watched context, tracks, beat
  clock, latest ABC block, `Ensemble`), off-thread `resvg` rasterization, a
  `LocalBeat` cursor, `.y4m` capture (`record.rs`), avatars and bubbles, the 1–9
  distance scale (`distance.rs`, step 5 = 4.0 m, CLI `--dist` default
  6 = 6.8 m), the 2 s `AgentGate` (`calm`/`resume`), yaw and gaze `recenter`,
  the spherical canopy, and the typed `kaijutsu-xr` control channel: `kj xr`
  reaches the headset's `HeadsetCommandGate`, which answers each command with
  its outcome and `SceneState` (`xr.capnp`, `xr_cmd.rs`).
- **Unbuilt:** Dictation (`voice.rs` only changes `LocalDraft` state; no mic
  capture or `lfm3-omni` wiring), reporting a picked `choices` option back
  (`reportChoiceSelected` exists on the wire; the headset never calls it), a
  mirrored terminal (`term_slot.rs` is unused), the `xr-helper` context,
  mipmaps, anisotropy, `CompositionLayerQuad`, and the FFT ribbon
  ([issues.md](issues.md)).

## Authority model (no `user` key in XR)

Never load an unlocked `user` key into `kaijutsu-xr` (it links vendor OpenXR C
runtimes, Vulkan drivers, and audio stacks). Give it an enrolled `device` key,
which may open `kaijutsu-ui` and `kaijutsu-xr` but not `kaijutsu-console`:

- **Reads:** `list_contexts`, `list_tracks`, `watch_contexts([score_ctx])`,
  `subscribe_context`, and `/v/cas` need only `Reader::may_read` / `reads_cas`.
- **Commands:** `kj xr` reaches only a headset its caller is authorized for.
  There is no remote microphone-open command (only the person opens it at the
  headset), local `B`/`Esc` always wins, and each command gets one explicit
  outcome; `outcomeUnknown` is never retried.
- **Intermediary (`xr-helper`, unbuilt):** A client-placed context
  (`[sessions] placement = "client"`, minimal `[client]` `authority.toml` with
  `facade:shell` and `drift` only) that pushes dictation with
  `kj drift push 'banto'`. Guardians would mark it `trusted: false` because
  `xr-helper` is not the actor's supervisor. Asks and break-glass
  administration stay on the TUI or Android.

## Music-view comfort rules

- **No strobing:** Nothing large flashes; reduced motion freezes the far field
  while the road/beat keeps moving.
- **Never color alone:** Trouble pulses or uses shape/wireframe alongside color.
- **One visual clock:** Draw from `LocalBeat` / `actor.clock_handle().now_ns()`,
  never local `SystemTime::now()` for beat math.
- **One hue rule:** Golden-ratio spacing keyed on the character (survives
  rotation/reconnect), skipping reserved trouble colors.

## Controls

| Action | Stdin / keyboard | Gamepad (`gilrs`) |
|---|---|---|
| Recenter (yaw / gaze) | `recenter` / `r`, `recenter gaze` / `R` | `North` (Y) / — |
| Toggle `calm` | `calm` / `resume` / `esc` | `East` (B) |
| Toggle mic (dictation stub) | `mic` / `v` | `West` (X) |
| React `:)` / `:|` / `:(` | `react good` / `1`, `2`, `3` | `South` (A) / — |
| Send / discard draft | `send`, `discard` | — |
| Previous / next bar | `prev` / `h`, `next` / `l` | D-pad Left / Right |
| Distance (1–9) | `dist -` / `j`, `dist +` / `k`, `dist <1..9>` | D-pad Up / Down |
| Tempo | `bpm <30..300>` | — |
| Previous / next part | `part prev` / `[`, `part next` / `]` | LB / RB |
| Toggle `.y4m` record | `rec` / `record` | `Select` |
| Quit | `quit` / `q` | `Start` |

## Build and run

```sh
cargo test -p kaijutsu-xr
cargo build -p kaijutsu-xr --features openxr --release
XR_RUNTIME_JSON=/path/to/openxr_monado-dev.json \
  ./target/release/kaijutsu-xr run --bpm 112 --dist 6
```

Subcommands/flags include `probe`, `--connect`, `--user`, `--track`,
`--context`, `--abc <path>`, `--voice "1"`, `--dist <1..9>`, and
`--record-dir <dir>` (`crates/kaijutsu-xr/src/main.rs`).
