# Kaijutsu XR

A VR-first spatial client replacing the removed Bevy desktop app (empty
`crates/kaijutsu-app/` dir removed). Built on `beyondsky`'s seated 3DoF model
(`ash` + `openxr` + `gilrs` + `vt100`) with `kaijutsu-abc`, `kaijutsu-audio`,
`kaijutsu-client`, and `kaijutsu-present`.

- **TUI (`kaijutsu-tui`):** desk work, editing, diffs, ledger triage, `user`-key
  confirmations, break-glass console, kitty previews.
- **Android (`android/` + `kaijutsu-android-core`):** pocket/piano stand,
  on-device speech, USB MIDI, ABC stand, Record Clip.
- **XR (`kaijutsu-xr`):** spatial music stand and ensemble room (Bigscreen
  Beyond 2 via Monado/OpenXR or SteamVR; keyboard + gamepad via `gilrs`).

## Built today vs. stubbed

- **Built:** Live kernel attach (`live.rs`: `watch_contexts([score_ctx])`,
  `subscribe_context`, `list_tracks`, `clock.now_ns()`, `BeatRef::disposition`,
  `Ensemble`, `abc_title_whisper`), off-thread `resvg` rasterization
  (`spawn_raster_worker`), `LocalBeat` cursor synced to `lay_out`, `.y4m`
  capture (`record.rs`), `avatar.rs`/`bubbles.rs`, 1–9 distance scale
  (`distance.rs`, step 5 = 4.0 m, CLI `--dist` default 6 = 6.8 m), 2 s
  `AgentGate` (`calm`/`resume`), yaw + gaze `recenter`, spherical `canopy.rs`,
  and a minimal `xr.capnp` read-only loopback probe stub.
- **Stubbed / unbuilt:** Dictation/ASR backend (`voice.rs` only flips
  `LocalDraft` state — no mic capture or nagaya `lfm3-omni` wiring yet; rename
  candidate → `dictation.rs`), mirrored `term_slot.rs` (exported but unused),
  `kj xr` headset consumption (`xr_cmd.rs` unused; `XR_CMD_VERSION = 1`
  duplicated outside `kaijutsu-types`), `xr-helper` rc dir, mipmaps/anisotropy/
  `CompositionLayerQuad`, and FFT ribbon ([issues.md](issues.md)).

## Authority model (no `user` key in XR)

Never load an unlocked `user` key into `kaijutsu-xr` (it links vendor OpenXR C
runtimes, Vulkan drivers, and audio stacks):

- **Reads:** `list_contexts`, `list_tracks`, `watch_contexts([score_ctx])`,
  `subscribe_context`, and `/v/cas` need only `Reader::may_read` / `reads_cas`.
  (`getBlocks` replaced retired `get_context_history`.) Note `kj transport
  list|work` is a `HOUSE_VERB`, not in `QUIET_READS`.
- **Target intermediary (`xr-helper`, unbuilt):** Client-placed context
  (`[sessions] placement = "client"`, minimal `[client]` `authority.toml` with
  `facade:shell` + `drift` only, no `drive`/`supervise`/`operator`/`transport`).
  Outward dictation pushes via `kj drift push 'banto'`, which guardians mark
  `trusted: false` because `xr-helper` is not the actor's supervisor. Asks and
  break-glass admin stay on the TUI or Android.
- **Control safety:** Remote commands never open the microphone (only the
  person opens it at the headset), local `B`/`Esc` always wins, and an `id`
  executes at most once. Open choice: `xr-helper` drifts vs. `kaijutsu-xr` SSH
  subsystem (`xr.capnp`; see [ssh-subsystems.md](ssh-subsystems.md)).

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
