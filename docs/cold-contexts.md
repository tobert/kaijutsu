# Cold contexts: when a wake is worth its tokens

Status: proposal. Nothing here is built. The questions at the end are for
research before anyone writes code.

## The problem

A provider keeps a context's prompt prefix cached for a short time after its
last call. A turn inside that window reads the prefix at the cached price. A
turn after it pays to write the whole prefix again. For a long-lived named
character with a large context, one wake after expiry costs far more than the
work it does.

On 2026-12-21 the three coordinating characters looked like this:

| Character | Scheduled wake | Wakes with nothing to do |
|---|---|---|
| banto | tick every 10 min, no inference unless a probe finds a signal | routine sweep about every 50 to 60 min |
| astra | tick every 60 s (stopped that day) | a bell every 2 h, around the clock |
| senpai | none | none |

Banto's sweeps cost under a dollar a week on a cheap model. That is its role
and it stays. Astra's bell and any ping that lands on a long-idle context are
the waste: each one rewrites a cache nobody was using.

## Direction

- **Banto keeps a clock. Named characters do not.** A named character goes
  idle when its work is done and stays idle until something that matters
  arrives.
- **A wake request is data, not a timer.** A character that wants to be woken
  posts the condition on banto's board (`wake <label> when <condition>`).
  Banto checks it on its own clock and wakes the requester once. The senpai
  and banto `S05-env.md` files carry this as of 2026-12-21.
- **A drift never starts a turn.** It already waits for the reader's next
  turn. That stays.

## Proposal 1: a ping to a cold context starts nothing

Today `kj ping` (`kj/ping.rs`) starts a turn on an idle target, or joins a
running one. It already returns a quiet acknowledgement for a target that
cannot run turns.

Add one more quiet case: the target is idle and cold. The kernel writes the
ping notice into the target's log, so the next real turn reads it, and starts
no turn.

- **Cold** means the target's last model call ended longer ago than its
  backend's cache lifetime, less a margin. The margin is 5 to 10 percent, so a
  one-hour cache counts as cold at about 55 minutes and a five-minute cache at
  about 4.5 minutes. A wake that arrives just inside the nominal lifetime
  would otherwise lose the race.
- **The lifetime belongs to the backend**, not to the ping. It is a fact about
  a provider and how the request was built, so it lives with the backend's
  configuration and has a conservative default.
- **The sender is told.** The reply says the ping was recorded and the target
  is cold, and names the deliberate path: `kj drive '<ctx>' --if-idle`. A
  drive is a decision to spend; a ping is a nudge.
- **Banto's wake of a requester is a deliberate wake.** If banto uses `kj ping`
  for it, the cold rule would swallow the one wake that was asked for. Either
  banto drives, or a ping that answers a standing request is exempt. This has
  to be settled before the rule ships.

## Proposal 2: what a cold context carries when it does wake

Drifts pile up on an idle context. When it finally takes a turn it pays for
the cache rewrite and then reads a backlog, some of it stale.

Two options, not exclusive:

- **Hold instead of deliver.** Drifts to a cold context queue outside its log
  and are summarized, or dropped by the sender's choice, when it next wakes.
- **Rotate on wake, keeping a tail.** A cold context that wakes is replaced by
  a successor whose input is the handoff plus the blocks after the last real
  turn. The cache has to be rewritten anyway, so the wake is the cheapest
  moment to shrink the prefix. `kj context rotate` and `kj stage exclude`
  already build a successor from a chosen set of blocks.

The second one changes what a conversation is across a wake, so it needs the
same care as any change to hydration (`docs/contexts.md`).

## Questions for research

1. What cache lifetimes do our backends really give us, per provider and per
   request shape, and do any of them refresh on read? Measure with
   `cache_read_tokens` on live contexts instead of trusting documentation.
2. What does one cold wake cost for astra, senpai and banto at their usual
   context sizes, against a warm one? This sets how much machinery is worth
   building.
3. How often does a ping today land on a cold target, and how many of those
   turns did useful work? The ledger and turn counters can answer this for the
   last few weeks.
4. Is "last model call ended" the right clock, or should it be the last cache
   write? They differ when a turn makes many calls.
5. For rotation with a tail: how much of a long-idle context's prefix does its
   next turn use? If the answer is "little", rotation on wake pays for itself.
6. Should the cold rule apply to `kj drive --if-idle` from a tick script, or
   only to pings? Banto's own sweep is the case to think through.
