# Kaijutsu XR

A lean spatial client for Kaijutsu, replacing the Bevy desktop app
(`kaijutsu-app`, preserved in git history before this branch). It follows
the seated 3DoF model from `beyondsky` (`ash` + `openxr` + `cosmic-text` +
`vt100`), paired directly with `kaijutsu-abc`, `kaijutsu-audio`,
`kaijutsu-client`, and `kaijutsu-present`.

## Client roles

- **TUI (`kaijutsu-tui`):** desk work, editing, diffs, ledger triage, picker.
- **Android (`android/` + `kaijutsu-android-core`):** pocket and piano stand,
  on-device voice, USB MIDI capture, multi-voice ABC stand, reactions.
- **XR (`kaijutsu-xr`):** spatial music stand and ensemble room. Rather than
  re-implementing a flat chat/ledger UI in 3D, it floats a mirrored
  `kaijutsu-tui` pane (`term_slot`) next to live `lay_out` score panels.

## What carries over from `beyondsky`

- **Distance scale 1–9 (`distance.rs`):** one log-interpolated scale from
  0.6 m (step 1) through 4.0 m (step 5, comfortable) to 42 m (step 9).
  Nothing hangs closer than 0.6 m.
- **Agent calm/pacing gate (`gate.rs`):** agent-initiated scene changes wait
  at least 2 s between batches; `calm` pauses all agent changes and overlays
  until it expires or the wearer resumes. Queries always answer.
- **Canopy layout (`canopy.rs`):** equal-area golden-angle placement over a
  spherical cap for lying back or arranging scores and terminal panes without
  crowding the centre or poles.
- **Terminal mirror (`term_slot.rs`):** reads ANSI output through `vt100`
  into a fixed cell grid ready for `cosmic-text` GPU texture upload.

## Score panels without PNG round-trips

`score_panel.rs` calls `kaijutsu_abc::engrave::layout::lay_out` directly and
keeps the vector marks, staff positions, bar timings, and beat-to-x map in
memory:

- A requested part filters to that exact voice and fails loudly if missing;
  it never substitutes another part or the full score.
- `cursor_at(beat)` locates the system, horizontal position, printed bar
  number, and beat-in-bar for a live beat cursor driven by `BeatSync`.
- `bar_at_x(system, x)` maps a gaze or tap back to `(bar, beat)` for looping
  and `frames.md` reactions.

## Build order

1. **Pure spatial core + SVG preview CLI (this scaffold).** Zero new
   dependencies beyond what the workspace already locks (`vt100`, `clap`,
   `serde`). Run `cargo run -p kaijutsu-xr -- preview --beat 2.5 --out /tmp/xr-score.svg`
   to inspect a multi-system score with the beat cursor placed by `lay_out`.
2. **Vulkan + OpenXR backend (`openxr` feature).** Pull `ash`, `openxr`, and
   `cosmic-text` behind an optional feature so Linux/CI builds stay light.
   Draw `EngravingElement` marks directly in linear-light HDR with optional
   bloom, low/monocular scrim notifications, and gaze recenter.
3. **Live session + `frames.md`.** Connect via `kaijutsu-client::ActorHandle`,
   subscribe to `BeatSync` and `RenderCue` (using `kaijutsu_audio::cue_sched`),
   mirror a live `tmux` pane running `kaijutsu-tui`, and send `kj stand set` /
   `kj stand react` on part changes and bar taps.
4. **Volumetric rooms.** Re-imagine Time Well rays and Heroic phrase lanes as
   analytic shaders rather than `bevy_pbr` scenes.

## Running the preview

```sh
cargo test -p kaijutsu-xr
cargo run -p kaijutsu-xr -- preview --beat 5.5 --out /tmp/xr-score.svg
cargo run -p kaijutsu-xr -- probe
```
