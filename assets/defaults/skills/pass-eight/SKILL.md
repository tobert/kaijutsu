---
name: pass-eight
description: Trade eight bars each over a live rhythm section or the included Half a Pedal backing. Count in once, pass an idea through four solos and end together.
---

# Pass eight

Ask for the chart, concert key, tempo and solo order. If the players need a
starting point, see `kj skill read 'house-band'`. With a different tune,
agree on one complete section and arrange matching accompaniment. Do not cut
the form to fit the recording. With a live rhythm section, have one player
give the count and cue the ending.

## Give the players the changes

For *Half a Pedal*, show the first chart from `kj skill read 'second-knock'`
or just the changes below. Use concert C, 4/4, quarter = 96. Each chord lasts
one bar. The backing leaves the melody to the players.

    1 Dm7  | 2 G7 | 3 Cmaj7 | 4 Am7 |
    5 Dm7  | 6 G7 | 7 Fmaj7 | 8 C6  |

Have someone point to the next soloist in bar 7. Switch on the next bar 1,
without another count. A player can pass, hold one note or play the written
line. Ask each player to borrow one thing from the previous phrase.

| Turn | After first click | What the band does | Invitation |
| --- | --- | --- | --- |
| 1 | 2.5 s | Space between bass notes | Start with two knocks. |
| 2 | 22.5 s | Chords off the beat | Keep the gap, change the pitches. |
| 3 | 42.5 s | High keys and little skips | Make a two-note answer grow. |
| 4 | 62.5 s | Long chords, half-time drums | Stretch a note across a change. |

On the last turn cue everyone into C6 on beat 1 of bar 8. Hold three beats,
release on beat 4. Let the silence finish. Ask whose idea should become the
next written take. Wait for a player to answer before changing the chart.

## Operator copy: four turns without a melody

Keep this off the stands. The three `X:` tunes start **together**: acoustic
bass, electric piano and drums. Four stick clicks precede the first solo.
The group follows the beat, not model replies or a screen refresh.

If the group wants a render, have the operator use one console context the
players are not watching. Rendering needs `render` or `house`; playback needs
`house`. Use a General MIDI SoundFont with percussion. Choose fresh files in
an existing writable directory on the **kernel host**. For this original only:

1. Copy the ABC inside the `text` fence, without the fence, to a new `.abc`
   file. Run `kj artifact put --mime 'text/vnd.abc' '<host-path.abc>'` and
   look up the ABC hash with `kj artifact info '<revision>'`.
2. Run `kj audio render '<abc-hash>' --rate 16000 --max-seconds 6` for the
   count and entrance. This creates a WAV in CAS, not a private revision or
   a playback cue. Use the **returned WAV hash**, not the ABC hash.
3. Export with `kj cas get '<wav-hash>' --out '<check.wav>'`. Check the
   outputs, volume and mute control. On the group's cue, `kj play '<check.wav>'`
   sends the audio inline to **all eligible sinks**. Confirm the clicks and
   first downbeat by ear. On silence or a wrong output, stop and use a live
   count instead of stacking another cue.
4. Run `kj audio render '<abc-hash>' --rate 16000` for all four turns. Expect
   about 2.7 MB of mono audio, leaving room in the audio daemon's 4 MiB RPC
   traversal limit. Check the size. Run `kj cas get '<full-wav-hash>' --out '<full.wav>'`.
   Wait for a fresh cue before `kj play '<full.wav>'`. No recording is needed.

```text
X:1
T:Half a Pedal - bass
M:4/4
L:1/8
Q:1/4=96
%%MIDI program 32
K:C clef=bass
z8 |
!mp!D,,2 F,,2 z2 C,2 | G,,2 z2 D,2 F,2 | C,,2 G,,2 B,,2 G,,2 | A,,2 E,2 z2 E,2 |
D,,2 F,,2 z2 C,2 | G,,2 z2 D,2 F,2 | F,,2 C,2 z2 A,,2 | C,,2 G,,2 C,2 E,2 |
!mf!D,,3 A,, z2 C, D, | G,,2 z D, z G,, A,, B,, | C,2 G,, z E,,2 G,,2 | A,,3 E, z G,, A,, C, |
D,2 z A,, F,,2 A,, C, | G,,2 D, z F,2 D,2 | F,,3 C, z A,, G,, F,, | C,,2 G,,2 A,,2 C,2 |
!mp!D,,2 z2 A,,2 z2 | G,,2 z2 B,,2 D,2 | C,2 z2 G,,2 z2 | A,,2 E,2 z2 C,2 |
D,,2 z2 A,,2 C,2 | G,,2 z2 D,2 z2 | F,,2 z2 C,2 A,,2 | C,2 G,,2 A,,2 C, z |
D,,4 A,,3 C, | G,,6 F,,2 | C,,4 G,,4 | A,,6 C,2 |
D,,4 F,,4 | G,,4 D,2 B,,2 | F,,4 A,,2 G,,2 | C,,6 z2 |]

X:2
T:Half a Pedal - electric keys
M:4/4
L:1/8
Q:1/4=96
%%MIDI program 4
K:C
z8 |
!p!z2 [F,A,C]2 z3 [A,CF] | z [F,B,D]2 z2 [F,B,D]2 z | [E,G,B,]2 z3 [G,B,E] z2 | [G,CE]2 z6 |
z2 [F,A,C]2 z3 [A,CF] | z [F,B,D]2 z2 [F,B,D]2 z | z2 [A,CE]2 z2 [A,CE]2 | [E,G,A,C]4 z4 |
!mp!z [F,A,C] z3 [A,CF]2 z | z [F,B,D] z [F,B,D] z2 [B,DF] z | z [G,B,E]2 z2 [E,G,B,] z2 | z2 [G,CE]2 z [G,CE] z2 |
z [A,CF] z2 [F,A,C]2 z2 | [F,B,D] z2 [B,DF] z [F,B,D] z2 | z [A,CE] z3 [E,A,C]2 z | [E,G,A,C]2 z [E,G,A,C] z4 |
!p!z [CFA] z [FAc] z [CFA] z2 | z [DFB] z [B,DF] z [DFB] z [B,DF] | z [EGB] z [B,EG] z [EGB] z2 | z [CEG] z [EGA] z4 |
z [CFA] z [FAc] z2 [CFA] z | z [B,DF] z [DFB] z2 [B,DF] z | z [CEA] z [EAc] z [CEA] z2 | [EGA]2 z2 [CEA]2 z2 |
!mp![F,A,C]6 z2 | [F,B,D]4 z2 [B,DF]2 | [E,G,B,]6 z2 | [G,CE]4 z4 |
[F,A,C]6 z2 | [F,B,D]6 z2 | [E,A,C]4 [A,CE]4 | [E,G,A,C]6 z2 |]

X:3
T:Half a Pedal - sticks
M:4/4
L:1/8
Q:1/4=96
%%MIDI channel 10
K:C
!mf!^C,,2 ^C,,2 ^C,,2 ^C,,2 |
!p![C,,^F,,]2 D,,2 ^F,,2 D,,2 | C,,2 [D,,^F,,]2 C,,2 D,, ^F,, | [C,,^F,,]2 D,,2 ^F,,2 D,,2 | C,,2 D,,2 z2 ^F,,2 |
[C,,^F,,]2 D,,2 ^F,,2 D,,2 | C,,2 [D,,^F,,]2 C,,2 D,, ^F,, | C,,2 D,,2 ^F,,2 D,,2 | C,,2 D,,2 ^F,,2 D,, A,, |
!mp![C,,^F,,] ^F,, D,, ^F,, ^F,, C,, D,, ^F,, | C,, ^F,, D,, ^F,, C,, ^F,, D,, z | [C,,^F,,] ^F,, D,, z ^F,, C,, D,, ^F,, | C,, ^F,, D,, ^F,, C,, z D,, D,, |
C,, ^F,, D,, ^F,, ^F,, C,, D,, ^F,, | C,, z D,, ^F,, C,, ^F,, D,, z | C,, ^F,, D,, z ^F,, C,, D,, ^F,, | C,, ^F,, D,, ^F,, C,, A,, D,, z |
!p!C,, ^F,, z ^F,, C,, ^F,, D,, z | C,, ^F,, D,, ^F,, C,, ^F,, z ^F,, | C,, ^F,, z ^F,, C,, ^F,, D,, z | C,, ^F,, D,, ^F,, z2 D,,2 |
C,, ^F,, z ^F,, C,, ^F,, D,, z | C,, ^F,, D,, ^F,, C,, z D,, z | C,, ^F,, z ^F,, C,, ^F,, D,, z | C,,2 D,,2 A,,2 D,, D,, |
!mp!C,,2 ^F,,2 D,,2 ^F,,2 | C,,2 ^F,,2 D,,2 z2 | C,,2 ^F,,2 D,,2 ^F,,2 | C,,2 z2 D,,2 z2 |
C,,2 ^F,,2 D,,2 ^F,,2 | C,,2 ^F,,2 D,,2 z2 | C,,2 D,,2 A,,2 D,,2 | [C,,^F,,]6 z2 |]
```
