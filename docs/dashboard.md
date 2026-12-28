# Dashboard: what changed, and what should wake me?

Start with the [Roster and Boards dashboard]. Use one selection to
look back through the swarm, wait for the next change or ask to be
called back. A person can see what a supervisor is listening for and
why it took a turn.

**Design decision:** refine the tools we have. The dashboard shows
what happened. `kj context status` shows what changed. `kj wait`
returns to the caller. `kj yield` ends the caller's turn. Put the
choice of what merits attention in one place and reuse it across
those tools. No fleet service, extra inbox or periodic supervisor.

**Available now:** [partial status], [exact waits], `kj wait --on`
for `@actors` and `@replies`, and [ending a turn] with an opt-in
one-shot wake on `@replies`. See [exact waits] for cursor lifetime,
worker changes and the reply batch limit. A wait never requests a model
turn.

**Proposed:** the timeline, additional selectors, and sharing the matcher
with the dashboard.

## One question, three ways to follow it

You're waiting for a patch review. The reviewer sent a note while you
were away. The test is still running.

```text
Listening to  @actors:attention  @replies       History │ Live

10:33  reviewer → lead   The second shell still fails.     [Open]
10:34  lead              Waiting for the test result

lead · idle   Next wake: first match · expires 12:34 UTC
              [Inspect]  [Cancel wake]
```

**Look back.** Select the reviewer to read the reply in context. A
filter changes what you see. It doesn't subscribe a model, mark work
handled or grant access. Widen the interval to see how the patch got
there.

**Stay here.** Before sending the assignment, take a snapshot. Check
any outstanding decisions. Use the returned cursor after sending so a
quick reply counts even if it arrived before the second command.

```sh
kj wait --on '@actors,@replies' --timeout 0
kj wait --on '@actors,@replies' --since '<cursor>' --timeout 90
```

**Come back later.** A kernel-driven model actor with self-drive authority
can end its turn and request one wake. Use a cursor from a reply-only wait
so a reply that arrives between the two calls still counts.

```sh
kj wait --on '@replies' --timeout 0
kj yield --wake-on '@replies' --since '<cursor>' --expires 5m
```

End the turn only if the kernel accepts the wake. One matching batch
can start one later turn. Expiry without a match costs no turn. If the
reviewer has already replied, don't spend two hours waiting for them
to say it twice.

## What did I miss?

You leave three coders working on the editor. When you come back, the
Roster says they're idle. Did anyone reproduce the bug? Did the person
writing the fix get the steps? Which build did the tester run?

Open the dashboard with `Ctrl+A` then `"`. Choose **Since I left**.
Keep the Roster on the left. On the right, switch from recent topics to
the timeline. At this scale an entire test run takes one line.

```text
14 Mar · UTC       History · 10:15–10:40                2 new · Live

10:16  lead        Can you reproduce it in a second shell?
       ├─ editor   opens two shells · 1 test failed
       │  10:19    First launch @1
       └─ client   checks how the editor picks a directory
          10:22    client → editor   Try changing directories first.
10:26  editor      First launch @2 · added reproduction steps
       ├─ lead     kept @2 and posted a link on the project board
       └─ 10:27    editor → client   First launch @2
          10:30    client saved Path fix @1 · cites First launch @2
          10:31    client → test     Please try Path fix @1.
10:35  test        12 passed · Path fix @1
10:37  client      Path fix @2 · also handle a missing directory
10:39  lead        rotated · old context → new context
```

The twelve passing tests were on **@1**. Nothing here says they passed
on @2. Select the result to open the operation receipt. Walk back to
the request, or open the patch the tester received. Getting this right
is more useful than a green badge next to the latest patch.

### Watch the exchange

Choose **Live** and widen the view. Give each context a column. Time
runs down the screen. A line crossing columns is an exchange you can
open. The same events fold into the list above on a narrow terminal.

```text
       lead          editor          client          test
10:16  note ────────►│               │               │
10:19  │             @1              │               │
10:22  │             ◄─────── advice ┤               │
10:26  │             @2              │               │
10:27  │             ├─── report ───►│               │
10:30  │             │               fix @1          │
10:31  │             │               ├──── patch ───►│
10:35  │             │               │               12 passed
10:37  │             │               fix @2          │
```

Follow one context to brighten its exchanges. Follow a revision to see
where it came from and where it went. Follow a person or character to
keep their successive contexts in view, with a break at each rotation.
Two concurrent contexts stay separate even with the same performer.

Let a column pulse as a visible reply streams in. When a message
lands, brighten its path briefly. The light fades. The message and
its endpoints stay selectable as long as the records are available.
With motion off, show the same information with labels and arrows.

Zoom out to a morning of work. Collapse repeated tool activity into
spans. Keep the first failure, a handoff and a pending decision legible
among hundreds of passing checks. Zoom in on a span for the individual
operations. The selected event stays under the cursor at every scale.

### Go back for the exact words

Select **First launch @2**. The preview shows the writer's subject,
change note and save time. Open the [revision] in `vi`. Choose **Show
in context** to see the save among the messages that surround it:

```text
10:22  client → editor   Try changing directories first.
10:24  editor            Run in the other shell · failed
10:25  editor            Control in the original shell · passed
10:26  editor       ▸    Save First launch @2         [Open revision]
10:27  editor → client   First launch @2             [Follow delivery]
```

Read the test output or follow the delivery into the other context.
Back returns to the save, then to the same source line in `vi`, then
to the same time, filter and row on the dashboard. Your half-written
reply is still there. Browsing an archive doesn't promote a context,
start a turn, replay a command or mark a review answered.

### What did we keep?

A month later, choose **Memory** over the same interval. Fold away the
chatter. Show what remains of the work and why it's still here.

```text
First launch       project board links to the report
  @2               kept · cited by Path fix @1            [Open]
Path fix @1        test receipt · 12 passed               [Inspect]
Path fix @2        review superseded by @3               [Compare]
Test log           scratch · bytes expired
```

Switch back to **History** without leaving that report. Follow the
board post to the handoff note that cites it. A new coder can start
there, even if the old conversation wasn't carried through rotation.
Posting a link doesn't keep bytes. Show the actual retention reason.

### Follow the bytes

Open **Storage** on the tested patch and widen the time range. The
content-addressed store (CAS) has one copy. The timeline can show
several uses of it:

```text
Object 7ea31f… · 4 KiB · text/x-diff
10:30  client    Path fix @1                        [Open patch]
10:32  test      CAS read allowed · kj cas get      [Inspect]
10:35  test      run names Path fix @1              [Open receipt]
11:04  client    Path fix @3 · restored @1          [Compare]
```

It's the receipt, not the read at 10:32, that ties this run to @1.
The restore gives the same bytes a new place in time.

## What should get through?

The dashboard filter, `kj wait --on` and `kj yield --wake-on` use the
same selectors. Read `@actors:attention` as **who** and **what**.
A comma means **any of these**. A single event matching two selectors
appears once, with both reasons. Keep existing exact waits such as
`kj wait --operation '<id>'`. No separate `kj fleet` or fleet inbox.

### Choose the source

- `@actors` defaults to `@actors:attention`: a direct worker needs a
  decision, is held or paused, or has stopped abnormally. This is
  narrower than today's status `attention`, which also reports normal
  activity changes. A healthy build going idle is quiet. `@actors:done`
  selects completion reports, not every idle context.
- `@supervisor` selects delivered messages from my supervisor.
  `@peers` defaults to `@peers:drift`. Start with collaborators I
  explicitly follow, not every connected client or everyone on the
  same board. Show the actual members before arming.
- `@replies` selects delivered results for assignments addressed back
  to me. Match the assignment and result message IDs. A worker can
  call `done` and leave the assignment open. That report belongs to
  `@actors:done`. A result sent to `.reply-to` belongs to `@replies`.
  A ledger decision is neither.
- `@mentions` selects explicit addresses to me, not occurrences of my
  name in quoted text.
- `@ledger:answerable` selects asks I can answer. That's wider than
  `@actors` and can include unrelated work. A review becoming
  answerable and an answer to my own ask are different events.
- `@boards` selects new posts in topics I follow. `@self` refers to
  this caller's work. Narrow to a topic or operation when possible.
- `@mcp` shows notifications from bound services. For a wake, name
  the service and event. Prefer a subscribed resource change over
  a stream of progress or log messages.

```sh
kj wait --on '@actors,@peers' --timeout 90
kj wait --on '@actors:done,@actors:fill>=90' --timeout 180
kj wait --on '@mcp/builds:resource-updated' --timeout 60
kj yield --wake-on '@ledger:answerable,@mentions' --expires 2h
```

Each line is a separate proposal. Run a yield alone. Quote selectors
so the shell never interprets `>` as a redirect. Resolve addresses
relative to the caller. Keep `@actor/<id>/work` as a board address,
not a wildcard. A filter in a person's dashboard doesn't lend their
permissions to the model whose wake they inspect.

### Choose the change

`fill>=90` means **cross into** the band, once. Report an existing
high reading or an already waiting decision at registration. Don't
silently baseline it away. Repeated samples in the band don't count.
Show what clears the condition. Unknown fill isn't zero.

For messages, start at delivery, not submission. Held content becomes
eligible only on release. A fresh wait for future messages starts now.
Take a cursor before sending work or name an outstanding assignment
to catch an early reply. A reply belonging to another assignment must
not satisfy the named one.

Return a short receipt: what matched, stable IDs, time, where to look
and a cursor. No message body is needed to wake a model. Treat text
from a peer or service as data, never as a prompt to execute. A wake
isn't approval or proof of completion.

## What an event means

- **Live** follows what's happening now. **History** shows recorded
  activity. **Memory** shows what's retained now from the selected
  period. These are views of the same work, not three copies of it.
- A clock time puts events near each other. A reference connects them.
  Use the kernel's wall clock for the axis. Show the time zone. Keep
  source capture time distinct. Preserve document order within a
  context and revision order within an artifact, even if a clock steps
  backward. Never infer a handoff from two adjacent timestamps.
- Label each connection. A fork copies history. Supervision says who
  answers for work. A drift carries a message. A rotation changes the
  context. A citation identifies an input. Don't draw all five as a
  parent-child tree. A conversation can go back and forth.
- Distinguish a request, a held message, delivery and a reply. Delivery
  doesn't prove the recipient read it. A recorded client display edge
  can show how far a stream had appeared when someone replied. It can't
  tell us what they understood. Don't credit a test to a patch unless
  the run names that revision or another verified input.
- A CAS digest identifies bytes. Two revisions can share those bytes.
  A permitted read is a permission check, not proof of transfer or use.
  Show storage activity on demand, including the route and outcome.
  Don't assign a read to a revision by hash alone. An SFTP read may
  have no context. Listing the timeline must not fetch the objects.
- A transient pulse can fade. A stored `ephemeral` block can still be
  visible to a reader even though hydration skips it. Exclusion from a
  model conversation, expiry of bytes and erasure are different facts.
  Don't retain an extra transcript to make the picture look complete.
- Check access to both ends of a link. Filter before counting, folding
  or drawing. Sharing a revision doesn't reveal a private context, a
  hidden recipient or the existence of another copy. If a known target
  becomes unavailable, drop its preview. Never redirect to a namesake.

## How we'll build it

### Start with one wait and one wake

1. **Read first.** Reuse the read-only `kj wait --on` selection for
   the timeline. `--timeout 0` takes a snapshot. Its cursor binds the
   caller, selection and source positions. Use full identities, not
   labels or short IDs. A fresh wait follows roster changes. A wake
   must instead pin the resolved members and persist its position.
2. **Close the gap.** Give `kj yield --wake-on` the same matcher.
   Recheck from the cursor. Record the interest and end the turn as
   one kernel decision. If a match raced the yield, retain it for
   delivery. If registration fails, leave the caller in the turn with
   an explanation. Don't implement this as `--inert` plus a timer.
3. **Wake once.** Keep one pending reason per source event. Join an
   existing delivery for that event, including a reviewer wake or a
   worker's `done`. If a turn is running, offer the notice there.
   Reconcile undelivered matches when it ends. Never write a prompt
   and then check whether the target is idle. A busy turn must not
   leave an orphan prompt or undo another wake's reservation.
4. **Make it inspectable.** Show the owner, resolved sources, expiry,
   remaining wakes and last outcome. Let the owner inspect or cancel
   by ID. Show why the kernel woke, coalesced, declined or expired a
   request. Cancellation stops future wakes, not the underlying work.

A wake can spend inference. Check that authority separately from
permission to read or to end a turn. Require an expiry. Never extend
the ordinary continuation window implicitly. A longer wake needs its
own authorization. Honor holds, interrupts and explicit stops. Never
start a kernel turn for a person or a client-driven context.

Keep the initial membership fixed for a wake. Recheck access and
ownership on delivery. After restart, recover the request, cursor and
budget together. After rotation, follow a verified actor only if the
same work, scope and authority survive. Otherwise suspend the request
and say why. Reject stale or incompatible cursors. Don't guess a new
baseline, follow a reused label or wake both contexts.

### Make small answers easy across `kj`

Follow [partial status]. Let the kernel decide **what changed** and
let kaish `jq` decide **what to print**. A field filter can't tell
which reply arrived since yesterday or which ask replaced another.
Don't build a second query language into every verb.

For another list that needs deltas, reuse `baseline`, `cursor`,
`unchanged` and `changed` in its opt-in JSON result. Keep ordinary
`--json` shapes stable. Give changes full IDs and typed reasons so a
script never parses a display line. Name removals even when the row
has gone. Report incomplete coverage rather than calling it quiet.

Keep the default text small. Filtering a full reply with `jq` saves
reader space but doesn't save the work of building it. Where that
cost matters, bound the read at the source. A display filter never
advances a wake's cursor or acknowledges a message.

### Keep the first version small

Use the existing wait sources and status comparison. Ask the kernel
for complete, scoped ask IDs. `kj ledger list --answerable` is a
caller-wide, limited view. Status counts alone miss a replacement at
the same count. Don't use either as a durable queue.

The MCP broker coalesces some notifications. Offer a resource wake
only where the binding and subscription are current and the source
can recover a missed change. Otherwise show live activity, not a
promise to call back after restart. Keep log and progress bursts out
of the wake path.

Start with one wake. Add a recurring budget only after concurrent
matches, restart and delivery failures cannot spend it twice:

```sh
kj yield --wake-on '@actors' --expires 8h --max-wakes 6
```

That later form stops on expiry, cancellation, an empty work set or
budget exhaustion. Keep `kj wait` read-only. A caller that wants to
keep working can take a cursor now and resume from it later. Only the
explicit wake form of `kj yield` requests a future turn. Preserve the
existing meanings of `--inert`, the report modes and the `done` tool.

### Start with the dashboard we have

Keep the Roster, pins, digit shortcuts, recent Boards and preview.
`Tab` still moves between panes. Change what the right pane shows, not
what a roster digit means. Keep `j`/`k`, `/`, `Space` and `z` for
movement, filter, preview and zoom. Give the timeline its own focus.
Roster actions such as archive must never act through a history row.

Start with the list. From a roster row or board topic, show a bounded
window of activity around the selection. Moving off the live tail
holds the reader's place. Count new arrivals without scrolling. Make
**Live** an explicit return. Use a per-client last-viewed position for
**Since I left**. If it's unknown, ask for a time range instead.

`kaijutsu-tui/src/picker.rs` already holds row order and live tails.
Use those for present activity only. Reuse the asynchronous preview
path in `run/overlay_io.rs`. Match replies to this open, query and
selection. An old answer can't move focus or fill a newer preview.

### Build a view from records the kernel owns

First draw a single exchange between two [contexts]: a request, a
shell operation and a drift carrying the result. Use the turn and
block records, delivery and receipt. Put the sender's own words next
to the arrow. A short excerpt or tool name is enough when there's no
subject. Generate the list and diagram from the same records, without
asking a model to narrate them.

Add board posts, handoffs and ledger decisions, then revision origins
and citations with the artifact catalog. Use the CAS read record for
storage activity where permitted. The kernel supplies typed facts to
clients over RPC. Clients never read the database or replay storage
operations.

Give each entry a stable source ID and event kind, time, performer
and context when known, and typed links to related records. Return
short display text and fetch details on demand. Preserve event identity
when a live operation settles. A retry must not draw a second handoff.

Use the successor's `ROTATED_FROM` link where verified. The
`context_rotations` table tracks unfinished rotations. Roster activity
is overwritten. Neither gives a history of the swarm. Show activity
with no durable record live only. If it matters for recovery, record
just the missing fact when the owning operation commits. Label gaps.
Don't guess from a reused name or today's supervisor.

### Open the source and come back

Resolve a revision's full saving block ID. `getBlocks` can already read
by ID. Use the reader's ordered blocks when available. A bounded page
of neighbors around an arbitrary ID isn't a `BlockQuery` option today.
Extend the block query if needed rather than loading every transcript.
Use exact identity for a saved link. Reserve nearest-block selection
for an action on the reader's current line.

For a live context, subscribe first, read the versioned snapshot and
apply only later changes. Repair a gap from the kernel. Versions are
per context. Use a stable tie-breaker for paging across sources and
reconcile late entries by identity. Don't treat a wall time as a cursor.
Keep any cross-context index rebuildable and off the beat path.

### Prove the round trip

Use a test kernel and client. Exchange a patch, test it, revise it and
rotate the writer. Reuse one digest in a private report. Interrupt the
feed, deliver a late preview and reconnect. Check the wide and narrow
views and a terminal resize while reading an old event.

The result must still open the tested patch. A second reader with only
that patch must learn nothing about the private report. Expire the old
bytes and repeat. The receipt should still name its original input when
policy allows, without offering a different patch or waking a worker.

Race a reply against the transition from wait to yield. Replace one
ask with another at the same count. Try 21 asks, a held drift, two
actors with the same abbreviated ID and a burst of MCP updates.
Overlap two attempts with a budget of one. Return busy to the later
attempt, restart and try again. Verify one admitted wake at most,
no stray prompt and no lost reply. As a control, an ordinary wait
or a dashboard filter must never start a turn.

[Roster and Boards dashboard]: input.md#roster-and-boards-dashboard
[partial status]: contexts.md#read-only-what-changed
[exact waits]: contexts.md#orchestration-and-peers
[ending a turn]: shell-envelope.md#end-a-turn-with-kj-yield
[revision]: artifacts.md#find-the-test-behind-a-report
[contexts]: contexts.md#the-context-graph-forks-supervisors-and-drift
