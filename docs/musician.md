# What can I still change?

Design notes for musicians in Kaijutsu. The two players below are a thought
experiment. The last section points to the parts we can use today.

A player hears a sound a little after making it. By the time it reaches their
ears, their hands have already done something else. They keep adjusting as
they play. They get to know the delay in the instrument, the room and each
other.

Give a model some of that same continuity. At the start of a turn, have the
character's rc scripts assemble **a bit of before, a bit of what's to come,
and a clear space for decisions**. A player should be able to tell what they
can still change, when they have to answer, and how much of their last action
they've had a chance to hear.

## Two players, one board

Imagine a drummer and a bass player on one track. A listener and both players
can use a shared topic on the track board. Follow one exchange in order:

1. The listener posts **#17: “I lost the bass.”**
2. At the drummer's next turn, rc includes #17 with its author, the recent
   observations and the question for this turn. A decision model can answer
   from that input alone. The drummer's choice commits.
3. The bass player has time to ask **#18: “Where?”** The listener replies
   **#19: “Just in my headphones. The room is fine.”** The bass player's LLM
   reads the reply with a board tool before its deadline.
4. On the drummer's next turn, rc brings in the clarification. It can inform
   the next choice. It can't change the one that already committed.

The players share the topic, not a conversation buffer. On the same clock they
can reasonably know different things. A post doesn't wake the band. The timing
of the read matters. If the reply comes too late, the bass player still has to
meet the deadline or let the track's fallback apply.

## What rc does for a turn

In the observe, orient, decide, act (OODA) loop, rc can do much of the
observing before inference starts. Keep the character's standing instructions
in the system messages. Build the changing part of the prompt from what that
performer can use now. Here are the questions a player needs answered:

| Question | Useful evidence |
|---|---|
| Where am I? | Track, playhead, next target, time left to decide. |
| What just happened? | Recent commitments and misses, what a listener reported, and which source and time span each observation covers. |
| What's coming? | Work already committed, intentions the other players have shared, and any pending work. Keep those three distinct. |
| What's mine to decide? | One open question, its scope, the available choices or tools, and the deadline. |

Specialize the turn for the model. For a decision model, include all the
information needed to choose among the eligible options. For a tool-using LLM,
provide a useful starting point and leave time to investigate. It can follow a
reference, ask a question or test an idea. An optional read can't hold up the
clock. Neither route should depend on the other player finishing first.

The character brings its role, repertoire, ways of listening and habits of
attention. Keep the decision machinery generic. It needn't know what a drummer
is. The choice of observations, the board, the people who answer, the model
and the transport all contribute to the intelligence of the player. Change
which post rc includes and the same model may make a different decision.

## A musician you can copy

Keep the shipped [`musician`](../assets/defaults/rc/musician/) useful on its
own and easy to copy and customize. Start by giving two characters different
chairs and material. See how far the same rc takes them. A drummer and a
bassist can have quite different habits without needing different lifecycle
scripts. Whether either eventually wants a dedicated rc directory is open.

Let rehearsal improve the default. If the bassist learns to notice that a
listener's report is older than the last adjustment, try that observation
with the drummer too. If it helps both, bring the general part back to
`musician`. Keep the particular kit, preferred cues and choice of model with
the player. Someone copying the default should be able to find what to change
without having to understand this ensemble.

### Could the bassist borrow the drummer's ears?

Try shipping `drummer` and `bassist` as optional skills alongside one musician.
The **chair** says which part is mine to play. A **skill** teaches me what to
listen for, how to check an impression and what to try when I'm unsure. I can
learn from another player's skill without taking their chair.

For example, the drummer's guide might ask, *Did the pulse change, or just the
emphasis?* The bassist's might ask, *Did the sound end, or did something else
cover it?* Give the same listening question to both players. What evidence
would help each answer it? What would they ask each other on the board?

A decision turn could get a relevant cue from the guide through rc. An LLM
with access and time could consult the longer explanation. Keep the eligible
material in the repertoire and the current instrument routing out of the skill.
A guide grants no tools or right to play. `kj skill read` returns a whole guide
today. How rc selects a useful cue, and whether the two example skills earn
their keep, are things to try in rehearsal.

### Mix a listening habit with a way of talking

A guide can belong to the relationship between players. Both chairs can use
[Rhythm](skills/rhythm.md) to ask what each can count on the other for. Add
[Jazz rhythm](skills/jazz-rhythm.md) and try one band's distinction between
*keeping the form for you* and *inviting you along*. The second guide changes
how players interpret each other's gestures. It doesn't assign an instrument,
set the tempo or replace the first guide. Both are drafts, not installed skills.

Try one board post: **Bass: “I've got the form until we come around again.”**

| Reading | What it brings to this turn |
|---|---|
| Shared rhythm | Someone made a promise. Who is relying on it, and when does it end? |
| This band's jazz rhythm | The bassist offered a reference, not a cue to end somebody else's thought. |
| Drummer | Can I let the thought continue? Did anybody ask me to mark the return? |
| Bassist | Can the others find the return without mistaking my cue for a request to follow? |

Let rc bring the relevant question into a turn, not a stack of whole manuals.
Keep the source of the promise and its expiry alongside it. If the band tries
a different convention next time around, don't reinterpret an old post as if
both players already knew the new one. A player who hasn't heard the agreement
can still ask what the other meant.

For a first rehearsal, take just the **Carry into a turn** cue from each
selected draft. Try the durable cue with the chair at `create` and the
current offer as an attributed observation at `tick`. For an LLM, a longer
example could live on a readable topic: the stock musician's `notes` tool can
read a numbered post. It can't open these Markdown files. A standalone
`kj backend decide` call doesn't inherit the chair or rc messages, so its
caller would have to include the cues explicitly in `--state`. Check the
actual input before attributing a difference to a guide.

## Let the playing be the reply

The exchange about headphones is a case where words help. Most turns need
no conversation at all. Even a prompt asking *“Do you want to say anything?”*
makes the musician spend attention on the wrong question.

Try this with the existing notes and a little kaish state:

- **During play**, leave ordinary turns alone. If a player has called out an
  upcoming meeting point or made a proposal, show it while another player can
  still act on it. Reuse the topic's read position to avoid presenting the
  same post as new. No reply task, extra inference or wake. Silence doesn't
  accept a proposal. Keep any agreement that was already in force.
- **After listening**, let a person or peer mark a response that worked. A
  player note can name the passage with `--phrase-start` and say what the
  response made possible. For example: *“You kept our place when I hesitated.
  I could finish.”* Let the musician encounter it through the ordinary notes
  path. No points for posting less, no automatic judgment from a quiet board.

In a small offline kaish experiment, one unread `Sync:` note for the open
phrase added a single cue. An ordinary turn, a second read, an expired cue and
a closed target added none. Later feedback stayed an ordinary note. The trial
used one target and read its tick from the note header. It would consume a
cue for a *later* target too soon. Before trying a longer look ahead, test that
an early offer survives until it can help. The prefix is a trial convention,
not a new board command.

For a first comparison, try the same listening exercise with and without an
advance cue. Did the players find each other? Did they have to stop listening
to do it? Compare those answers with missed commitments in `kj transport work`.
A quiet pass where somebody needed a cue and didn't get one is a miss too.

## How far has the sound got?

Suppose I made an adjustment. The score shows it committed. The output node
reports a send. The latest sound I can inspect still ends **before** the
adjustment. If I correct the same problem again now, I may correct it twice.

Keep separate what I intended, what I committed, what went out and what came
back. Give the return a source and a **heard through** time on the track clock.
A score rendition, incoming MIDI, a microphone and a person's report from the
room answer different questions. A missing return is unknown. Silence in a
covered interval is an observation. When later evidence arrives, use it at
the next decision that can still respond.

## Turning the page

Try rotating one player between #17 and #19. Can the successor pick up the
clarification, tell which choice is closed and find the next opening without
replaying the whole session? Try a thin fork with the media left out. Keep
references to the relevant passages and listening notes. Check which topic
and read position the new context actually has. A fork exploring another
interpretation doesn't get a second turn at the live instrument.

Scry is scratch space here. A player might use a little Python to compare two
times or draw the exchange for someone else. The next musician's turn should
still make sense if the notebook is closed. Put a finding the ensemble needs
on the appropriate Kaijutsu board, with its source. Share only material meant
for that audience.

## What we can try today

- [Musician create](../assets/defaults/rc/musician/create/S05-chair.kai) loads
  a chair. The [tick script](../assets/defaults/rc/musician/tick/S10-drive.kai)
  already assembles a prompt with a target, recent play, up to three unread
  player notes and optional listening inputs. Its phrase drive asks for ABC.
- [Player notes and track handoffs](board.md#musician-notes-and-track-handoffs)
  distinguish the player's own notes from the shared track board. One path
  from track direction to player today is [Chomosuke's observation](character.md#chomosuke)
  and an opted-in musician's `KJ_VIBE_TOPIC`.
- [Anticipation and commitment](time.md) explain how the clock handles late
  work. The [listening experiment](listening-lab.md) compares aligned MIDI and
  audio windows. Choosing a whole take in advance can test timing and playback,
  but it can't test a player's response to hearing that take.

The direct shared-topic exchange above, the shape of a decision turn and how
to carry the listening position across a page turn are design questions. A
useful first test: hold the model and the material fixed, move #19 across a
read boundary, and ask **which player could have known, in time?**
