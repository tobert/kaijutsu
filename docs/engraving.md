# Engraving

`kaijutsu-abc` turns ABC text into staff notation for `kaijutsu-xr`,
`kaijutsu-tui`, Android, and `kj block render`. Known defects and open items
are in [issues.md](issues.md).

## How it works

1. `plan` reads each voice once (pitch, rhythm, beams, curves, marks).
2. `space` aligns simultaneous notes into shared columns, breaks systems, and
   justifies them.
3. `draw` places marks of one system in staff spaces so callers scale staff
   size and page width independently.

## What it promises

- Any accepted ABC engraves at any width without panicking.
- Every width shows the same music; appending music leaves earlier systems
  unchanged.
- Every system on a page shares one staff size; layout takes under 1 ms/page.

Held by `tests/reflow.rs`, `tests/engraving.rs`, and `tests/score`.

## What comes next

1. **Time map (partial):** `kaijutsu-xr` already renders a live `lay_out`-backed
   beat cursor (`shaders/room.frag`). Repeat-order playback mapping, tapped-bar
   starts, looping, and bar reactions remain open (see [musician.md](musician.md)).
2. **Playback fidelity (partial):** MIDI plays dynamics, accents, and staccato.
   `!ppp!` to `!ff!` set a voice's velocity from 16 to 112 in steps of 16, and
   `!fff!` sets 127; before its first mark a voice plays at the caller's
   velocity. An accent adds 16. Staccato halves the sound, not the time to the
   next note. JD-Xi note plans keep the session's velocity and play only the
   staccato. Hairpins, inline `Q:`, swing, and D.C./D.S. remain open.
3. **Reader clef & transposition:** Per-device clef, key, octave, and chords.
4. **Pages vs. scrolls:** Rest-aware page breaks sized to reading distance.
5. **Cheaper Android drawing:** Marks or raw pixels across JNI instead of PNG.
6. **Writing on the score:** Source-span links from marks to text.
7. **Harder notation:** Two voices/staff, piano staves, chord diagrams, drums, tab.
8. **External reuse:** Small documented API, fontless text, MusicXML input.
