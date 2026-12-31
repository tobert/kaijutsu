# Musicians, rehearsal observers, and stand frames

Design notes and shipped building blocks for musical performers playing on a
shared `hyoushigi` pulse ([time.md](time.md), [board.md](board.md#musician-notes-and-track-handoffs)).

## Lead a rehearsal

Start with `kj skill read 'house-band'` for a chart the players bring, or
try one of the two games built around *Half a Pedal*:

- `kj skill read 'second-knock'` gives the leader two takes of a duet.
  Publish one take at a time. Ask the players to find the change.
- `kj skill read 'pass-eight'` gives four soloists eight bars each. The
  backing has three simultaneous parts for `kj audio render`, not three
  tunes to put on a stand.

Read the guides away from the audience. Tool results can appear in the
[Android](android.md) feed. The guides use `text` fences so reading one
won't replace the score. To show a take, copy only that tune into an `abc`
fence in a new message. A skill read neither starts [playback](audio-io.md)
nor grants permission to record.

## Shipped building blocks

- **Musician rc (`assets/defaults/rc/musician/`):** `create/S05-chair.kai`
  loads a chair (`chairs/{bass,drums,pads}.md`); `create/S30-hydrate.kai`
  keeps a 16-block window; `tick/S10-drive.kai` assembles target tick, tempo,
  recent phrases (`KJ_HEARD`), up to three unread `music-notes` posts, and
  optional listening clips (`KJ_LISTEN=<track>`) or MIDI transcriptions
  (`KJ_LISTEN_INPUT` / `KJ_LISTEN_INPUT_SOURCE`).
- **Track handoffs:** Musicians opt into observer cues via `KJ_VIBE_TOPIC`
  (up to 600 chars read per phrase). Band-wide directions live on
  `@track/<track>/handoff`.
- **Chomosuke (observer) & Toolie (sound desk):** Shipped under
  `assets/defaults/rc/{chomosuke,toolie}/` with `contrib/rehearsal_desk.py`
  (`mcp.toml` stdio server `rehearsal_desk`). Key env vars:
  - `KJ_SUMMARY_CONTEXT=<ctx>` — summarize latest 12 user/model blocks to
    `chomosuke/memory/context-<id>`.
  - `KJ_LISTEN=<track>` — render up to 8 s of recent phrases via the SoundFont
    (`$XDG_DATA_HOME/kaijutsu/models/soundfont/default.sf2`) for audio-capable
    models; publishes to `chomosuke/memory/vibe`.
  - `KJ_ENGINEER_TOPIC=@track/<track>/sound` / `KJ_POST_NOTES=<track>` /
    `KJ_OBSERVER_NOTES=chomosuke/music-notes/<track>` — route observations and
    `Engineer request:` / `Engineer change:` messages to Toolie (`notes` and
    `add_note` tools).
- **Listening lab rehearsal:** Offline synthetic MIDI/PCM alignment script at
  `contrib/listening_lab_rehearsal.py` (uses `kj audio snapshot`,
  `kj cas get --out`, `kj audio beats` with `~/.local/share/kaijutsu/models/beat-this/`,
  and `KJPC` v2 WAV manifests; live hardware take and `KJPC` symphonia test
  remain open in [issues.md](issues.md)). Note: `keystep-pro.md` lists factory
  default MIDI channels `1–4` (user-assignable).

## Reference and delta frames (proposed)

Not yet built (existing pieces: `KJ_HEARD`, `kj transport work`,
`StandState.computeVisualBeat`, `Layout::bar_at` / `x_at` / `beat_at`,
`StandReadingState`, `measureAbcSystems` JNI). Goal: feed musician turns
video-style snapshots as non-`turn_scoped` conversation blocks (never in the
system prompt, preserving prompt cache):

- **Reference frame:** Full state (bar/beat/tick/bpm/key/section, stand clef
  and visible bars, committed/planned/open horizon, recent reactions).
- **Delta frame:** Changes since that reader's last delivered frame (resend a
  reference frame on create/fork/rotation, after a gap, when longer, or before
  leaving the 16-block hydration window).
- **Planned verbs:** `kj stand frame`, `kj stand set` (clef/part/page), and
  `kj stand react` (`:)`, `:|`, `:(`, carrying latency-corrected beat heard).

## Open design questions

Direct shared-topic exchanges between chairs, `drummer`/`bassist` skills,
`heard through` tracking (separating intended, committed, sent, and heard
time), read-position survival across rotation, reaction visibility scope, and
showing `planned` music before deadline are tracked in [issues.md](issues.md).
