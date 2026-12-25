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
  Banto checks it on its own clock and wakes the requester once. The supervisor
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

## First measurements (2026-12-21)

Astra checked eleven of her own idle gaps of about two hours (7069 to 7194 s
from the end of one turn to the start of the next). Ten of the wakes made a
single model call. Nine of those read over 98 percent of their input from
cache. One read nothing from cache, on 175,414 input tokens.

So a two-hour gap is not reliably cold on that backend, and one miss in ten
is not a fixed lifetime either. What follows from it:

- **Measure before suppressing.** Record, for the first call of every turn,
  the cache-read and cache-write counts and what kind of trigger started the
  turn. Per-turn totals hide a first-call miss behind later warm calls.
- **The clock is the last successful provider usage**, with a margin set per
  backend. A backend with no measured lifetime is "unknown", not cold.
- **Gate idle pings only.** A drive and the kernel's reviewer wake are
  deliberate and stay as they are.
- **A wake request needs structure before the rule can ship.** Banto has no
  general authority to drive another character, and a board topic's prose
  cannot grant one. A request has to be bound to its requester, and the
  wake has to report what happened to it: a ping that was only recorded must
  not resolve the request.
- **No automatic rotation on wake yet.** Hydration sends the whole eligible
  history, and nothing shows which part of the prefix a late turn uses.
  Compare an opt-in handoff-plus-tail fork on synthetic cases first: whole
  tool pairs, unfinished and cancelled work, media, no private drift, no
  duplicated correspondence or cursors. Check self-attribution too: a
  filtered fork may leave `source_context` naming the predecessor, which
  hydration would then present as a drive from another context. Reproduce
  that before changing anything.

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
