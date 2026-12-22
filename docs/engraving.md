# Engraving

`kaijutsu-abc` turns ABC text into staff notation for the app, the tui,
Android and `kj block render`. Models write the music and people read it from
a phone, a tablet on a stand, a terminal or a wall. This page says what the
engraver promises and what comes next. Known defects are in
[`issues.md`](issues.md).

## How it works

1. `plan` reads each voice once. It settles pitch, rhythm, beams, curves and
   marks, and knows nothing about the page.
2. `space` puts notes that sound together in shared columns, breaks systems
   and justifies them.
3. `draw` places the marks of one system.

The result is a list of glyphs, lines, paths and text. A client draws the list
itself or asks `svg` for a document. Lengths are in staff spaces until the last
step, so a caller sets the staff size and the page width independently.

## What it promises

- Any text the parser accepts can be engraved, at any width, without a panic.
- Every width shows the same music.
- Music added at the end leaves earlier systems where they were.
- Every system of a page has one staff size.
- Layout is not the slow part. It takes well under a millisecond for a page.

`tests/reflow.rs` holds these. `tests/engraving.rs` says what the notation
must show, read back from the marks by `tests/score`.

## What comes next

In order. Each step is useful alone.

1. **Use the time map.** `lay_out` returns when each spot on the page sounds
   and which bar it is in. Next: a cursor that moves with the beat, starting
   from a tapped bar, looping a passage, and reactions tied to a bar
   ([`frames.md`](frames.md)). It counts beats as written, so the order repeats
   are played in is still missing.
2. **Playback that follows the page.** Dynamics, hairpins, accents, staccato,
   tempo changes, swing and D.C./D.S. The page shows them and `midi.rs` ignores
   them, so a player hears something other than what they read.
3. **Clef and transposition for the reader.** The same tune in the clef, key
   and octave the player chose on their device, with new chord symbols and sensible spelling.
4. **A page as well as a scroll.** Breaks chosen for a page height, at places
   where a player has a rest to turn, with a size suited to the reading
   distance.
5. **Cheaper drawing on phones.** Send the marks or raw pixels across JNI in
   place of a PNG. Marks would also draw sharply at any zoom.
6. **Writing on the score.** Each mark knows the source text it came from, so a
   player can point at a bar and a model can answer about that bar.
7. **Harder notation.** Two voices on one staff, piano staves, chord diagrams,
   drum notation with a legend, percussion and tablature.
8. **Use outside kaijutsu.** A small documented API, no required font for text,
   and other input formats such as MusicXML.
