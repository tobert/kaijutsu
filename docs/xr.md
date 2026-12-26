# Kaijutsu XR

A VR-first spatial client for Kaijutsu, replacing the Bevy desktop app
(`kaijutsu-app`, preserved in git history before this branch). It follows
the seated 3DoF model from `beyondsky` (`ash` + `openxr` + `gilrs` + `vt100`),
paired with `kaijutsu-abc`, `kaijutsu-audio`, `kaijutsu-client`, and
`kaijutsu-present`. See [`xr-design.md`](xr-design.md) for the indirect-user
authority model, tracker/FFT overlays, and full build order.

There is no desktop preview window: `kaijutsu-tui` already covers 2D preview
(including kitty images). `kaijutsu-xr` focuses on headset ergonomics, 3DoF
pointing, and music-room presence.

## Hardware and input modes

- **Headset:** Bigscreen Beyond 2 (BSB2) via Monado/OpenXR or SteamVR.
- **Right now:** 3DoF head tracking + **keyboard** and **gamepad** (including
  1st-gen Steam Controller in gamepad mode via `gilrs`).
- **Voice:** nagaya `lfm3-omni` first (swappable to Gemini/OpenAI once
  verified), routed through `kaijutsu_client::local_draft::LocalDraft`:
  mic starts closed, silence never sends, late finals never overwrite manual
  edits, `calm` closes the mic while keeping partial words, and the room
  shows an unmistakable mic-open halo in view.
- **Later:** Steam Frame controllers (6DoF pointing/ray gestures).

## Client roles

- **TUI (`kaijutsu-tui`):** desk work, editing, diffs, ledger triage, kitty previews.
- **Android (`android/` + `kaijutsu-android-core`):** pocket and piano stand,
  on-device voice, USB MIDI capture, multi-voice ABC stand, reactions.
- **XR (`kaijutsu-xr`):** spatial music stand and ensemble room, with a
  mirrored `kaijutsu-tui` pane (`term_slot`) next to live `lay_out` score panels.

## What carries over from `beyondsky`

- **Distance scale 1–9 (`distance.rs`):** log-interpolated from 0.6 m (step 1)
  through 4.0 m (step 5, comfortable) to 42 m (step 9).
- **Agent calm/pacing gate (`gate.rs`):** 2 s minimum gap between agent
  batches; `calm` pauses all agent changes and overlays until expiry or resume.
- **Recenter modes (`pose.rs`):** `recenter` resets yaw and keeps gravity
  level; `recenter gaze` aligns to full head orientation for lying back.
- **Canopy layout (`canopy.rs`):** equal-area golden-angle placement over a
  spherical cap.
- **Terminal mirror (`term_slot.rs`):** `vt100` cell grid ready for GPU text upload.

## Controls (first pass)

| Action | Stdin / keyboard | Gamepad (`gilrs`) |
|---|---|---|
| Recenter (yaw) | `recenter` / `r` | `North` (Y) |
| Recenter (gaze) | `recenter gaze` / `R` | — |
| Toggle `calm` | `calm` / `resume` / `esc` | `East` (B) |
| Toggle mic (voice) | `mic` / `v` | `West` (X) |
| Gaze tap / react `:)` | `react good` / `1` | `South` (A) |
| React `:|` / `:(` | `react neutral` / `2`, `react bad` / `3` | — |
| Previous / next bar | `prev` / `h`, `next` / `l` | D-pad Left / Right |
| Closer / farther (1–9) | `dist -` / `j`, `dist +` / `k` | D-pad Up / Down |
| Previous / next part | `part prev`, `part next` | `LeftTrigger` / `RightTrigger` (LB/RB) |
| Quit | `quit` / `q` | `Start` |

Agents will send cues with `kj xr`. The headset does not read them yet; see
[`xr-design.md`](xr-design.md), section 2, item 6.

## Build and run

Core tests (no GPU, headset, or `glslc` needed):

```sh
cargo test -p kaijutsu-xr
```

Build and run on the BSB2 (needs `glslc` plus locally cached `ash`, `openxr`,
and `gilrs`):

```sh
cargo build -p kaijutsu-xr --features openxr --release
XR_RUNTIME_JSON=/path/to/openxr_monado-dev.json \
  ./target/release/kaijutsu-xr run --bpm 112
```

(Pass `--abc path/to/tune.abc` and `--voice "1"` to inspect a specific part,
and pipe control lines via stdin or a FIFO exactly like `beyondsky`.)
