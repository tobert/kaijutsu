# Frames: what a player knows when a turn starts

Status: design. Nothing here is built except the parts named under
"What exists".

A model that plays with people gets a snapshot with each turn: where the music
is, what is already written ahead, what each person's stand shows, and how they
reacted. The snapshots work like video. A **reference frame** says everything.
A **delta frame** says what changed since the last one the model was given.

## What a frame looks like

Lines of text for state, ABC for music. This is a reference frame:

```
frame 412, everything
now: bar 33 beat 1, tick 128, 72 bpm, 4/4, Bb, section B
stand amy/phone: trombone 1, tenor clef, showing bars 33-36
ahead: changes to 64, bass to 40, drums to 36, trombone 1 open from 37
changes 33-40: | Bbmaj7 | Gm7 | Cm7 | F7 | Dm7 | G7 | Cm7 F7 | Bb6 |
bass 33-36 (committed): B,,2 F,,2 | G,,2 D,2 | C,2 G,,2 | F,,2 A,,2 |
bass 37-40 (planned): D,2 A,,2 | G,,2 B,,2 | C,2 F,,2 | B,,4 |
reactions: amy :) at bar 30 beat 3, had just heard trombone 1 bars 28-30
```

The next one is a delta:

```
frame 413, since 412
now: bar 37 beat 1, tick 144
stand amy/phone: bass clef, showing bars 37-40
drums 37-40 (planned): ...
reactions: amy :| at bar 35 beat 2, had just heard trombone 1 bars 33-35
```

Music ahead is **committed** (it will play), **planned** (it may still change)
or **open** (nobody has written it). A frame holds whatever exists when it is
made and never waits for more.

## Rules

- **State is data and frames are readings of it.** The kernel keeps each
  frame's state as rows. A delta compares two states. The text can change
  without losing the record.
- **Each reader has a place.** A delta is written against the last frame that
  context was given, so a skipped turn loses nothing.
- **Send everything** on a context's first turn, after a fork or rotation,
  after a gap, when a delta would be longer, and before the last reference
  frame leaves the hydration window. Musicians keep 16 blocks
  (`rc/musician/create/S30-hydrate.kai`), so a fixed count of turns is not
  enough: the rule must look at the window.
- **A frame is a block in the conversation**, not part of the system prompt.
  Changing the system prompt each turn would throw away the provider's cache.
- **A preference never cancels music being written.** Chords, key, meter and
  form belong in a phrase's basis (`time.md`). Clef, page and reactions do not:
  they shape the next phrase.
- **The device decides what it can.** Changing clef redraws the page at once,
  with no model turn. ABC names pitches, so the same phrase reads correctly in
  any clef. The frame tells the model which clef the person is reading.

## Reactions

One tap sends `:)`, `:|` or `:(`. The tap carries what the device knew:

- the beat the person was hearing, corrected for audio latency
- the score block, part and bars on the page
- the device's name

The kernel adds what was sounding. People react late, so the frame names the
bars just before the tap and does not claim a single note caused it. A
reaction may be about the page and not the music; the frame gives both and the
model may ask. A reaction stays in the record after the frame that carried it.

## What exists

| Need | Today |
|---|---|
| A prompt per phrase | `rc/musician/tick/S10-drive.kai` builds one by hand: tick, tempo, recent phrases, notes, what the person played |
| Recent music | `KJ_HEARD`, the track's last eight phrases |
| Music ahead | The timeline has it and `kj transport work` prints it. Players are not given it |
| A system message mid-conversation | `kj block create --role system --kind notification --turn-scoped` |
| Device to kernel | `executeKj` with `quiet`, made for a client's own bookkeeping. No new wire method is needed |
| The beat on the stand | `StandState.computeVisualBeat`, corrected for latency |
| Beat to bar and place on the page | `Layout::bar_at`, `EngravedSystem::x_at` and `beat_at` in `kaijutsu-abc` |
| Stand settings | `StandReadingState`: part, page, chart. Stored on the device and sent nowhere |

`turn_scoped` lets a provider clear a message at the next user message. A delta
needs the frames before it, so frames must not be turn-scoped.

## Android, end to end

1. The player changes clef or part. `StandReadingState` stores it and the page
   redraws through `measureAbcSystems`, which needs a clef argument.
2. The app runs `kj stand set` quietly with that device's settings. It sends
   again after a reconnect.
3. A tap runs `kj stand react` with the face, the beat heard and the score
   block. A tap made offline is kept with its beat and sent later, marked late.
4. On the next tick the kernel compares states and appends a frame, then drives
   the turn. `S10-drive.kai` loses the prompt text the frame replaces.

The Bevy app would send the same two commands from its score panel. The tui
sends settings and a key for each face. Neither needs its own design.

## Order of work

1. **Frame state and text in the kernel**, as a pure function from state and
   previous state to text. Try it on real sessions with `kj stand frame`.
2. **Music ahead**, read from the timeline into the frame.
3. **`kj stand set` and `kj stand react`**, with rows in the kernel database.
4. **The musician tick** delivers frames.
5. **Android**: clef control, three faces, the cursor.
6. **Bevy and tui.**

## Not decided

- Who sees a reaction: every player on the track, or only the one whose part is
  on the page.
- Whether `planned` music is shown before its deadline. It lets players answer
  each other sooner, and they will sometimes answer music that never plays.
