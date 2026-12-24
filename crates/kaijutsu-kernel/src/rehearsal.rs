//! A resident bass rehearsal: a model proposes notation, the kernel decides
//! each phrase and sends one bar at a time to one granted attachment.
//!
//! The model never holds output authority. It answers a request for a named
//! phrase; an answer after the cutoff is dropped, never moved to a later
//! phrase. The sink owns every Note Off (`kaijutsu_audio::rehearsal`).
//!
//! Compiled for tests only: nothing issues a [`Grant`], and no daemon
//! implements the actions. Time is whatever the caller passes in.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use kaijutsu_abc::performance::JdXiSession;
use kaijutsu_abc::performance::phrase::{
    BAR_TICKS, BARS_PER_PHRASE, BEATS_PER_BAR, KeyName, PHRASE_BPM, Phrase, plan_phrase,
};
use kaijutsu_audio::clock::DIALED_IN_UNCERTAINTY;
use kaijutsu_audio::performance::{EndpointPin, MAX_LEASE_LIFETIME, ScopeId};
use kaijutsu_audio::rehearsal::{BarAck, BarNote, BarOutcome, BarRequest, StopReceipt, StopRequest, StopWhen};
use kaijutsu_hyoushigi::{
    Body, Cell, ContextHash, ContextQuery, Fallback, Recipe, Resolution, ResolveFuture, Resolver, ResolverCtx,
    ResolverId, Span, Tick, TickClock, TickDelta, Timeline,
};
use kaijutsu_types::{PrincipalId, TrackId};
use serde::Serialize;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{mpsc, oneshot};

use crate::audio_nodes::{AUDIO_ACTIONS, AudioNodeInfo, AudioNodeRegistry, AudioRequest};

/// Beats of silence before bar 1. They are not part of the form.
pub(crate) const COUNT_IN_BEATS: u32 = 4;
/// Beats before a phrase starts when its content is decided.
pub(crate) const CUTOFF_BEATS: u32 = 2;
/// Beats before a bar starts when it is sent.
pub(crate) const LEAD_BEATS: u32 = 1;
/// Consecutive missed requests that put the rehearsal on its seed.
pub(crate) const MISS_LIMIT: u32 = 3;

const PHRASE_BEATS: u32 = BARS_PER_PHRASE * BEATS_PER_BAR;
/// The ABC voice every phrase is written for.
const VOICE: &str = "bass";
const ABC_MIME: &str = "text/vnd.abc";
const REST: &str = "X:1\nT:rest\nV:bass\nM:4/4\nL:1/4\nQ:1/4=78\nK:C\nz4|z4|z4|z4|\n";

/// Output authority for one rehearsal: one attachment, one port, one channel.
/// Not serializable, clonable, or inherited.
pub(crate) struct Grant {
    /// Whose proposals count.
    pub(crate) performer: PrincipalId,
    pub(crate) node: AudioNodeInfo,
    /// The channel of the attachment granted. A later attachment of the same
    /// node is never sent to.
    pub(crate) sender: mpsc::Sender<AudioRequest>,
    pub(crate) port: String,
    pub(crate) endpoint: EndpointPin,
    /// One-based.
    pub(crate) channel: u8,
    pub(crate) velocity: u8,
    pub(crate) scope: ScopeId,
    pub(crate) expires: Instant,
}

/// What is agreed before the rehearsal starts. Bars are one-based.
pub(crate) struct Form {
    /// A whole number of phrases.
    pub(crate) bars: u32,
    /// The key from each bar on. Starts at bar 1; changes fall on phrases.
    pub(crate) harmony: Vec<(u32, KeyName)>,
    /// The ABC phrase that plays from bar 1.
    pub(crate) opening: String,
    /// Approved ABC phrases to fall back to. The first that fits plays.
    pub(crate) seeds: Vec<String>,
}

/// What became of a proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Proposal {
    /// It plays at the bar it names unless a later valid one replaces it.
    Staged,
    /// The bar was already decided, or the rehearsal is over.
    Late,
    /// A valid proposal for this bar with the same or a higher revision is
    /// already staged.
    Superseded,
    /// Nobody asked for a new phrase at this bar.
    Unrequested,
    NotPerformer,
    Invalid(String),
}

/// Where a phrase came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Opening,
    /// A requested proposal.
    Swap,
    /// The last valid phrase again.
    Repeat,
    Seed,
    /// Nothing approved fits the harmony.
    Rest,
}

/// The choice made for one phrase at its cutoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    pub(crate) bar: u32,
    pub(crate) source: Source,
    /// Consecutive requests missed so far, this one included.
    pub(crate) misses: u32,
}

/// Why a rehearsal is over. Only [`Self::Finished`], [`Self::Stopped`],
/// [`Self::Overran`] and [`Self::Truncated`] say anything about the sink; for
/// the rest, see [`Rehearsal::silence`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The form played to its last bar, and the sink confirmed in time that it
    /// is silent and cut nothing short.
    Finished,
    /// Stopped at the bar line asked for: the sink confirmed in time that it
    /// is silent, that it read which bar was the last, that no later one
    /// sounded, and that none was cut short.
    Stopped,
    /// The sink is silent, but this bar sounded after the last one asked for.
    Overran { bar: u32 },
    /// The sink is silent, but it ended this bar before its notes were over.
    Truncated { bar: u32 },
    /// Asked to end, but the sink did not confirm in time that it ended there.
    Unconfirmed,
    Revoked,
    Expired,
    /// The granted attachment is gone.
    Detached,
    /// The sink will play nothing more.
    SinkClosed(String),
    /// The sink's answer did not name the bar it was asked for, or had not
    /// come when the next one was due to be sent.
    Unanswered,
}

/// What the sink has said about being silent, whatever ended the rehearsal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Silence {
    /// The sink has not been told to stop at once, or may still answer.
    Awaited,
    /// Its queue is empty and it owns no note.
    Confirmed,
    /// The answer was lost, late, unreadable, for another scope, or named a
    /// note that may still be sounding. See [`Rehearsal::uncertain_off`].
    Unknown,
}

/// A phrase and the ABC it was planned from.
#[derive(Clone)]
struct Written {
    abc: String,
    phrase: Phrase,
}

/// A bar sent and not yet answered.
struct Asked {
    bar: u32,
    lease: u64,
    reply: Reply,
}

/// A stop sent and not yet answered.
struct StopSent {
    when: StopWhen,
    /// An answer first read from here on is too late to confirm an ending: it
    /// does not say when it was given.
    until: Instant,
    reply: Reply,
}

/// The last bar is known, and the sink has still to confirm it is silent.
struct Closing {
    /// When the last bar ends.
    at: Instant,
    /// The last bar the sink was told to play. `None` at the end of the form,
    /// where no bar follows.
    last: Option<u32>,
    /// What it is called once the sink confirms.
    then: Ended,
}

impl Closing {
    /// When to ask the sink to confirm. The stop that asks also releases, and
    /// the sink may place its bars this much later than the kernel does.
    fn confirm_at(&self) -> Instant {
        self.at + DIALED_IN_UNCERTAINTY
    }
}

type Reply = oneshot::Receiver<Result<Vec<u8>, String>>;
type Slot = mpsc::OwnedPermit<AudioRequest>;

/// Hands an already decided phrase to the timeline.
struct Decided(String);

impl Resolver for Decided {
    fn id(&self) -> ResolverId {
        ResolverId::new("rehearsal.decided")
    }

    fn can_respeculate(&self) -> bool {
        false
    }

    fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration {
        Duration::ZERO
    }

    fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash {
        ContextHash::of(self.0.as_bytes())
    }

    fn resolve(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ResolveFuture {
        Box::pin(std::future::ready(Ok(Resolution::new(self.0.as_bytes(), ABC_MIME))))
    }
}

/// One rehearsal. The owner calls [`Self::tick`] at [`Self::next_wake`].
pub(crate) struct Rehearsal {
    grant: Grant,
    session: JdXiSession,
    bars: u32,
    harmony: Vec<(u32, KeyName)>,
    seeds: Vec<Written>,
    start: Instant,
    start_epoch_ns: u64,

    /// The opening, then the last requested phrase that played.
    last_valid: Written,
    /// Bars with a request, kept after they are decided.
    requested: BTreeSet<u32>,
    /// The highest valid revision for each open request.
    staged: BTreeMap<u32, (u64, Written)>,
    misses: u32,
    decisions: Vec<Decision>,

    timeline: Timeline,
    /// The phrase the timeline committed last, by its first bar.
    playing: Option<(u32, Phrase)>,
    /// The next phrase to decide, by its first bar.
    next_phrase: u32,
    next_bar: u32,
    last_lease: u64,
    asked: Vec<Asked>,
    dropped: Vec<u32>,

    /// Places in the queue, held from the start: a full queue cannot keep a
    /// stop from the sink, nor a second, harder one.
    after_slot: Option<Slot>,
    halt_slot: Option<Slot>,
    closing: Option<Closing>,
    stops: Vec<StopSent>,
    ended: Option<Ended>,
    silence: Silence,
    uncertain: Option<u8>,
    last_tick: Instant,
}

impl Rehearsal {
    /// Check the grant and the form. The count-in starts at `start`, which is
    /// `start_epoch_ns` on the kernel's wallclock.
    pub(crate) fn new(grant: Grant, form: Form, start: Instant, start_epoch_ns: u64) -> Result<Self, String> {
        let session = JdXiSession::new(&[(VOICE, grant.channel)], grant.velocity).map_err(|e| e.to_string())?;
        if grant.endpoint.device != "jd-xi" || grant.endpoint.address.trim().is_empty()
            || grant.endpoint.generation == 0 || grant.port.trim().is_empty() || grant.scope.0 == 0 {
            return Err("the grant does not name one endpoint and scope".into());
        }
        if form.bars == 0 || !form.bars.is_multiple_of(BARS_PER_PHRASE) {
            return Err(format!("a form of {} bars is not whole phrases", form.bars));
        }
        if form.harmony.first().is_none_or(|(bar, _)| *bar != 1)
            || form.harmony.iter().any(|(bar, _)| !starts_phrase(*bar) || *bar > form.bars)
            || !form.harmony.is_sorted_by(|a, b| a.0 < b.0) {
            return Err("harmony starts at bar 1 and changes only where phrases start".into());
        }
        let write = |abc: String| match plan_phrase(&abc, &session) {
            Ok(phrase) => Ok(Written { abc, phrase }),
            Err(e) => Err(e.to_string()),
        };
        let opening = write(form.opening)?;
        if !opening.phrase.fits(form.harmony[0].1) {
            return Err("the opening is not in the key of bar 1".into());
        }
        let seeds = form.seeds.into_iter().map(write).collect::<Result<_, _>>()?;
        let slot = || grant.sender.clone().try_reserve_owned().map_err(|_| "the attachment has no room for a stop".to_string());
        let (after_slot, halt_slot) = (Some(slot()?), Some(slot()?));
        let clock = TickClock {
            ticks_per_sec: PHRASE_BPM as f64 / 60.0,
            commit_margin: TickDelta::new(LEAD_BEATS as i64),
            ..TickClock::default()
        };
        Ok(Self {
            session, bars: form.bars, harmony: form.harmony, seeds, start, start_epoch_ns,
            last_valid: opening, requested: BTreeSet::new(), staged: BTreeMap::new(), misses: 0, decisions: Vec::new(),
            timeline: Timeline::new(clock), playing: None, next_phrase: 1, next_bar: 1, last_lease: 0,
            asked: Vec::new(), dropped: Vec::new(),
            after_slot, halt_slot, closing: None, stops: Vec::new(), ended: None, silence: Silence::Awaited, uncertain: None,
            last_tick: start, grant,
        })
    }

    /// Ask for a new phrase at `bar`. Only a request creates a deadline. Bar 1
    /// is always the opening.
    pub(crate) fn request_swap(&mut self, bar: u32, now: Instant) -> Result<(), String> {
        if bar <= 1 || bar > self.bars || !starts_phrase(bar) {
            return Err(format!("no phrase to swap starts at bar {bar}"));
        }
        if self.is_over() || now >= self.at_beat(cutoff_beat(bar)) {
            return Err(format!("bar {bar} is already decided"));
        }
        self.requested.insert(bar);
        Ok(())
    }

    /// Answer a request with ABC for the phrase at `bar`. The performer numbers
    /// its answers for a bar; the highest valid `revision` before the cutoff
    /// plays, in whatever order they arrive.
    pub(crate) fn propose(&mut self, from: PrincipalId, bar: u32, revision: u64, abc: &str, now: Instant) -> Proposal {
        if from != self.grant.performer {
            return Proposal::NotPerformer;
        }
        if !self.requested.contains(&bar) {
            return Proposal::Unrequested;
        }
        if self.is_over() || now >= self.at_beat(cutoff_beat(bar)) {
            return Proposal::Late;
        }
        if self.staged.get(&bar).is_some_and(|(staged, _)| *staged >= revision) {
            return Proposal::Superseded;
        }
        match plan_phrase(abc, &self.session) {
            Ok(phrase) if phrase.fits(self.harmony_at(bar)) => {
                self.staged.insert(bar, (revision, Written { abc: abc.into(), phrase }));
                Proposal::Staged
            }
            Ok(_) => Proposal::Invalid(format!("the phrase is not in the key of bar {bar}")),
            Err(e) => Proposal::Invalid(e.to_string()),
        }
    }

    /// Do everything due by `now`: decide phrases, send bars, read answers.
    pub(crate) fn tick(&mut self, nodes: &AudioNodeRegistry, now: Instant) {
        self.last_tick = now;
        self.read_receipts(now);
        if self.ended.is_some() {
            return;
        }
        if now >= self.grant.expires {
            return self.halt(Ended::Expired, now);
        }
        if !self.attached(nodes) {
            return self.halt(Ended::Detached, now);
        }
        if let Some(ended) = self.read_answers(now) {
            return self.halt(ended, now);
        }
        if self.closing.is_some() {
            return self.confirm(now);
        }
        // In order of their own beats, however late this call is.
        while let Some(beat) = self.next_beat().filter(|beat| self.at_beat(*beat) <= now) {
            if self.next_phrase <= self.bars && beat == cutoff_beat(self.next_phrase) {
                self.decide(beat);
            } else if self.next_bar <= self.bars {
                if let Some(ended) = self.send_next(beat, now) {
                    return self.halt(ended, now);
                }
            } else {
                self.closing = Some(Closing { at: now, last: None, then: Ended::Finished });
                return self.confirm(now);
            }
        }
    }

    /// The next instant [`Self::tick`] has work.
    pub(crate) fn next_wake(&self) -> Option<Instant> {
        // Nothing wakes the owner for an answer, so look for one every beat.
        let waiting = self.stops.iter().any(|sent| self.last_tick < sent.until) || (self.ended.is_none() && !self.asked.is_empty());
        let poll = waiting.then(|| self.last_tick + at_tick(480));
        if self.ended.is_some() {
            return poll;
        }
        let next = match &self.closing {
            // Once the halt is sent, only its answer is left to wait for.
            Some(closing) => self.halt_slot.is_some().then_some(closing.confirm_at()),
            None => self.next_beat().map(|beat| self.at_beat(beat)),
        };
        [next, poll, Some(self.grant.expires)].into_iter().flatten().min()
    }

    /// Finish the bar playing and stop. It is over only when the sink has
    /// confirmed that; see [`Self::is_unconfirmed`].
    pub(crate) fn stop(&mut self, now: Instant) {
        if self.is_over() {
            return;
        }
        let last = (1..=self.bars).take_while(|bar| self.at_bar(*bar) <= now).last().unwrap_or(0);
        let at = if last == 0 { now } else { self.at_bar(last + 1) };
        self.closing = Some(Closing { at, last: Some(last), then: Ended::Stopped });
        self.stop_sink(StopWhen::After { bar: last }, now);
    }

    /// Whether the sink should be silent but has not said so.
    pub(crate) fn is_unconfirmed(&self, now: Instant) -> bool {
        let due = self.ended.is_some() || self.closing.as_ref().is_some_and(|closing| now >= closing.at);
        due && self.silence != Silence::Confirmed
    }

    /// What the sink has said about being silent. After [`Self::next_wake`]
    /// has nothing more, a further [`Self::tick`] can still read a late answer.
    pub(crate) fn silence(&self) -> Silence {
        self.silence
    }

    /// Withdraw the grant: nothing more sounds, and the owned note is
    /// released. It works until the sink has confirmed the end.
    pub(crate) fn revoke(&mut self, now: Instant) {
        self.halt(Ended::Revoked, now);
    }

    pub(crate) fn decisions(&self) -> &[Decision] {
        &self.decisions
    }

    /// The phrases committed to the timeline, one tick per beat.
    pub(crate) fn committed(&self) -> &[Cell] {
        self.timeline.committed()
    }

    /// Bars refused by the sink, or never sent because the kernel was late or
    /// the queue was full.
    pub(crate) fn dropped_bars(&self) -> &[u32] {
        &self.dropped
    }

    pub(crate) fn ended(&self) -> Option<&Ended> {
        self.ended.as_ref()
    }

    /// The note the sink could not end, once it has said so.
    pub(crate) fn uncertain_off(&self) -> Option<u8> {
        self.uncertain
    }

    pub(crate) fn scope(&self) -> ScopeId {
        self.grant.scope
    }

    fn is_over(&self) -> bool {
        self.ended.is_some() || self.closing.is_some()
    }

    fn at_beat(&self, beat: u32) -> Instant {
        self.start + at_tick(beat as u64 * 480)
    }

    fn at_bar(&self, bar: u32) -> Instant {
        self.at_beat(bar_beat(bar))
    }

    fn harmony_at(&self, bar: u32) -> KeyName {
        let from = self.harmony.partition_point(|(start, _)| *start <= bar);
        self.harmony[from - 1].1
    }

    /// The beat of the next decision, the next bar to send, or the end.
    fn next_beat(&self) -> Option<u32> {
        let decide = (self.next_phrase <= self.bars).then(|| cutoff_beat(self.next_phrase));
        let send = (self.next_bar <= self.bars).then(|| bar_beat(self.next_bar) - LEAD_BEATS);
        decide.into_iter().chain(send).min().or(Some(bar_beat(self.bars + 1)))
    }

    /// Whether the granted attachment is still the node's only one.
    fn attached(&self, nodes: &AudioNodeRegistry) -> bool {
        let granted = &self.grant.node;
        matches!(nodes.instances_of(&granted.node).as_slice(), [node]
            if node.instance == granted.instance && node.principal == granted.principal && node.attach_id == granted.attach_id)
            && nodes.sender_for(&granted.node, &granted.instance)
                .is_some_and(|(sender, _)| !sender.is_closed() && sender.same_channel(&self.grant.sender))
    }

    /// Choose the next phrase and put it on the timeline.
    fn decide(&mut self, beat: u32) {
        let bar = self.next_phrase;
        self.next_phrase += BARS_PER_PHRASE;
        let harmony = self.harmony_at(bar);
        let (source, written) = if bar == 1 {
            (Source::Opening, self.last_valid.clone())
        } else if let Some((_, written)) = self.staged.remove(&bar) {
            self.misses = 0;
            self.last_valid = written.clone();
            (Source::Swap, written)
        } else {
            if self.requested.contains(&bar) {
                self.misses += 1;
            }
            if self.misses < MISS_LIMIT && self.last_valid.phrase.fits(harmony) {
                (Source::Repeat, self.last_valid.clone())
            } else if let Some(seed) = self.seeds.iter().find(|seed| seed.phrase.fits(harmony)) {
                (Source::Seed, seed.clone())
            } else {
                let phrase = Phrase { key: harmony, notes: Vec::new() };
                (Source::Rest, Written { abc: REST.into(), phrase })
            }
        };
        self.decisions.push(Decision { bar, source, misses: self.misses });

        self.timeline.advance_to(Tick::new(beat as i64));
        let resolver = Decided(written.abc);
        let cell = Cell::deferred_on(
            Span::new(Tick::new(bar_beat(bar) as i64), TickDelta::new(PHRASE_BEATS as i64)),
            Recipe {
                resolver: resolver.id(),
                params: serde_json::Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            TrackId::solo(),
            if source == Source::Swap { self.grant.performer } else { PrincipalId::beat() },
        );
        // An unscheduled phrase is never committed, so its bars are dropped.
        if let Err(e) = self.timeline.schedule_preparing(cell, Box::new(resolver)) {
            tracing::error!(bar, error = %e, "rehearsal phrase was not scheduled");
        }
    }

    /// Send the next bar from the committed phrase, or drop it.
    fn send_next(&mut self, beat: u32, now: Instant) -> Option<Ended> {
        let bar = self.next_bar;
        self.next_bar += 1;
        self.timeline.advance_to(Tick::new(beat as i64));
        let first = bar - (bar - 1) % BARS_PER_PHRASE;
        if first == bar {
            self.playing = self.committed_phrase(bar).map(|phrase| (bar, phrase));
        }
        let phrase = self.playing.as_ref().filter(|(start, _)| *start == first).map(|(_, phrase)| phrase);
        let Some(phrase) = phrase.filter(|_| now < self.at_bar(bar)) else {
            self.dropped.push(bar);
            return None;
        };

        let from = (bar - first) * BAR_TICKS;
        let start = at_tick(bar_beat(bar) as u64 * 480);
        let place = |tick: u32| at_tick(bar_beat(bar) as u64 * 480 + (tick - from) as u64);
        let notes = phrase.notes.iter().filter(|note| (from..from + BAR_TICKS).contains(&note.start_tick)).map(|note| {
            let on = place(note.start_tick);
            BarNote {
                offset_ns: (on - start).as_nanos() as u64,
                hold_ns: (place(note.start_tick + note.duration_ticks) - on).as_nanos() as u64,
                note: note.pitch,
                velocity: note.velocity,
            }
        }).collect();
        let epoch = |at: Duration| self.start_epoch_ns + at.as_nanos() as u64;
        let lease = self.last_lease + 1;
        let endpoint = &self.grant.endpoint;
        let (request, reply) = audio_request("perform_bar", &BarRequest {
            lease,
            scope: self.grant.scope.0,
            device: endpoint.device.clone(),
            port: self.grant.port.clone(),
            address: endpoint.address.clone(),
            generation: endpoint.generation,
            channel: self.grant.channel - 1,
            bar,
            start_epoch_ns: epoch(start),
            end_epoch_ns: epoch(at_tick(bar_beat(bar + 1) as u64 * 480)),
            grant_end_epoch_ns: epoch(self.grant.expires.saturating_duration_since(self.start)),
            notes,
        });
        self.last_lease = lease;
        match self.grant.sender.try_send(request) {
            Ok(()) => self.asked.push(Asked { bar, lease, reply }),
            Err(TrySendError::Full(_)) => self.dropped.push(bar),
            Err(TrySendError::Closed(_)) => return Some(Ended::Detached),
        }
        None
    }

    /// The phrase the timeline committed at `bar`, read back from its content.
    fn committed_phrase(&self, bar: u32) -> Option<Phrase> {
        let start = Tick::new(bar_beat(bar) as i64);
        let cell = self.timeline.committed().iter().rev().find(|cell| cell.span.start == start)?;
        let Body::Concrete(content) = &cell.body else { return None };
        let abc = std::str::from_utf8(self.timeline.content_bytes(&content.hash)?).ok()?;
        plan_phrase(abc, &self.session).ok()
    }

    /// Read what the sink has said about bars sent. `Some` ends the rehearsal.
    /// A sink that has not answered for one bar is not sent the next.
    fn read_answers(&mut self, now: Instant) -> Option<Ended> {
        for mut asked in std::mem::take(&mut self.asked) {
            let bytes = match asked.reply.try_recv() {
                Ok(Ok(bytes)) => bytes,
                Err(TryRecvError::Empty) if now < self.at_beat(bar_beat(asked.bar + 1) - LEAD_BEATS) => {
                    self.asked.push(asked);
                    continue;
                }
                Ok(Err(_)) | Err(_) => return Some(Ended::Unanswered),
            };
            match serde_json::from_slice::<BarAck>(&bytes) {
                Ok(ack) if (ack.lease, ack.scope) == (asked.lease, self.grant.scope.0) => match ack.outcome {
                    BarOutcome::Queued => {}
                    // The stop was read before the bar it withdraws.
                    BarOutcome::Refused { closed: true, .. } if self.closing.is_some() => {}
                    BarOutcome::Refused { reason, closed: true } => return Some(Ended::SinkClosed(reason)),
                    BarOutcome::Refused { closed: false, .. } => self.dropped.push(asked.bar),
                },
                _ => return Some(Ended::Unanswered),
            }
        }
        None
    }

    /// Read what the sink has said about stops sent. The answer to the
    /// immediate one settles its silence, and names the end of a rehearsal
    /// that is closing.
    fn read_receipts(&mut self, now: Instant) {
        for mut sent in std::mem::take(&mut self.stops) {
            let in_time = now < sent.until;
            let immediate = sent.when == StopWhen::Now;
            let answer = match sent.reply.try_recv() {
                Err(TryRecvError::Empty) => {
                    // Kept past its time: a late answer still tells of silence.
                    self.stops.push(sent);
                    if immediate && !in_time {
                        self.silence = Silence::Unknown;
                        self.settle(None);
                    }
                    continue;
                }
                Ok(Ok(bytes)) => serde_json::from_slice::<StopReceipt>(&bytes).ok(),
                Ok(Err(_)) | Err(_) => None,
            };
            let receipt = answer.filter(|receipt| receipt.scope == self.grant.scope.0);
            self.uncertain = self.uncertain.or(receipt.and_then(|receipt| receipt.uncertain));
            if immediate {
                let silent = receipt.is_some() && self.uncertain.is_none();
                self.silence = if silent { Silence::Confirmed } else { Silence::Unknown };
                self.settle(receipt.filter(|_| in_time && silent));
            }
        }
    }

    /// Name how a closing rehearsal ended, given a receipt that confirms
    /// silence in time. An ending already named stays.
    fn settle(&mut self, receipt: Option<StopReceipt>) {
        if self.ended.is_some() {
            return;
        }
        self.ended = Some(match (receipt, self.closing.take()) {
            (Some(StopReceipt { overran: Some(bar), .. }), _) => Ended::Overran { bar },
            // Silence alone does not show the sink ever read where to end.
            (Some(receipt), Some(closing)) if closing.last.is_none() || receipt.after == closing.last => {
                match receipt.cut.filter(|bar| closing.last.is_none_or(|last| *bar <= last)) {
                    Some(bar) => Ended::Truncated { bar },
                    None => closing.then,
                }
            }
            _ => Ended::Unconfirmed,
        });
    }

    /// When the last bar must be over at the sink too, have it release whatever
    /// is left. Its answer settles how the rehearsal ended.
    fn confirm(&mut self, now: Instant) {
        if self.closing.as_ref().is_some_and(|closing| now >= closing.confirm_at()) {
            self.stop_sink(StopWhen::Now, now);
        }
    }

    /// End at once, unless it is already over. A rehearsal waiting for the
    /// sink to confirm its end is not.
    fn halt(&mut self, ended: Ended, now: Instant) {
        if self.ended.is_none() {
            self.ended = Some(ended);
            self.stop_sink(StopWhen::Now, now);
        }
    }

    fn stop_sink(&mut self, when: StopWhen, now: Instant) {
        let slot = match when {
            StopWhen::After { .. } => self.after_slot.take(),
            StopWhen::Now => self.halt_slot.take(),
        };
        if let Some(slot) = slot {
            let (request, reply) = audio_request("perform_stop", &StopRequest { scope: self.grant.scope.0, when });
            slot.send(request);
            self.stops.push(StopSent { when, until: now + MAX_LEASE_LIFETIME, reply });
        }
    }
}

fn starts_phrase(bar: u32) -> bool {
    bar % BARS_PER_PHRASE == 1
}

/// The beat `bar` starts on, counted from the start of the count-in.
fn bar_beat(bar: u32) -> u32 {
    COUNT_IN_BEATS + (bar - 1) * BEATS_PER_BAR
}

fn cutoff_beat(bar: u32) -> u32 {
    bar_beat(bar) - CUTOFF_BEATS
}

/// Time from the start of the count-in to a tick, 480 to a beat. Computed
/// whole, so rounding never accumulates.
fn at_tick(tick: u64) -> Duration {
    Duration::from_nanos((tick as u128 * 60_000_000_000 / (PHRASE_BPM as u128 * 480)) as u64)
}

fn audio_request(action: &str, params: &impl Serialize) -> (AudioRequest, Reply) {
    debug_assert!(AUDIO_ACTIONS.contains(&action), "{action} is not an audio action");
    let (reply, answer) = oneshot::channel();
    let params = serde_json::to_vec(params).expect("a rehearsal request serializes");
    (AudioRequest { action: action.into(), params, reply }, answer)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::time::Duration;

    use kaijutsu_abc::ast::{Mode, NoteName};
    use kaijutsu_abc::performance::{JdXiSession, plan};
    use kaijutsu_audio::performance::{ClockReading, EndpointRoute};
    use kaijutsu_audio::rehearsal::{
        BarEvent, BarSink, PortRoute, SinkAnswer, SinkRequest,
    };

    use super::*;

    const EPOCH: u64 = 1_800_000_000_000_000_000;
    const NODE: &str = "audio/test";
    const PORT: &str = "JD-Xi MIDI 1";
    /// Far past the end of any form here.
    const HOUR: Duration = Duration::from_secs(3_600);

    const A_MINOR: KeyName = KeyName { root: NoteName::A, accidental: None, mode: Mode::Minor };
    const E_MINOR: KeyName = KeyName { root: NoteName::E, ..A_MINOR };

    /// One bar of music: `(tick in the bar, ticks, pitch)`.
    type Line = &'static [(u64, u64, u8)];

    // Each phrase repeats one bar four times on one pitch, so a pitch in the
    // log names the phrase that played.
    const OPENING: (&str, Line) = ("A,,2A,,2", &[(0, 960, 45), (960, 960, 45)]);
    const NINTH: (&str, Line) = ("C,zC,z", &[(0, 480, 48), (960, 480, 48)]);
    const TWENTY_FIRST: (&str, Line) = ("E,/2E,/2E,z2", &[(0, 240, 52), (240, 240, 52), (480, 480, 52)]);
    const SEED: (&str, Line) = ("A,,,2z2", &[(0, 960, 33)]);
    const E_SEED: (&str, Line) = ("E,,z3", &[(0, 480, 40)]);
    const REST: (&str, Line) = ("z4", &[]);

    fn abc(key: &str, music: (&str, Line)) -> String {
        let bar = music.0;
        format!("X:1\nT:phrase\nV:bass\nM:4/4\nL:1/4\nQ:1/4=78\nK:{key}\n{bar}|{bar}|{bar}|{bar}|\n")
    }

    /// Time from the start of the count-in to a tick of the form, 480 to a
    /// beat. Computed whole, so nothing accumulates.
    fn tick_ns(bar: u32, tick: u64) -> u64 {
        let ticks = (COUNT_IN_BEATS as u64 * 480 + (bar as u64 - 1) * 1_920 + tick) as u128;
        (ticks * 60_000_000_000 / (78 * 480)) as u64
    }

    /// `beat` of `bar`, counted from 1 as a musician does.
    fn beat(bar: u32, beat: f64) -> Duration {
        Duration::from_nanos(tick_ns(bar, ((beat - 1.0) * 480.0) as u64))
    }

    /// One note as it should sound: on, off, pitch.
    type Sounding = (u64, u64, u8);

    /// `line` in every bar from `first` to `last`.
    fn bars(first: u32, last: u32, (_, line): (&str, Line)) -> Vec<Sounding> {
        (first..=last).flat_map(|bar| {
            line.iter().map(move |&(tick, ticks, pitch)| (tick_ns(bar, tick), tick_ns(bar, tick + ticks), pitch))
        }).collect()
    }

    /// The same notes when everything ends at `at`.
    fn cut(notes: Vec<Sounding>, at: Duration) -> Vec<Sounding> {
        let at = at.as_nanos() as u64;
        notes.into_iter().filter(|note| note.0 < at).map(|(on, off, pitch)| (on, off.min(at), pitch)).collect()
    }

    enum Act {
        Request(u32),
        /// On the next revision.
        Propose(u32, String),
        Stop,
        Revoke,
        /// The connection drops: the registry forgets it and the sink knows.
        Detach,
        /// The same daemon connects again.
        Reattach,
        /// The instrument comes back as another endpoint generation.
        Replug,
        /// The arranger does not run again until this time.
        StallUntil(Duration),
        /// Fill the attachment's queue; the sink does not read until this time.
        JamUntil(Duration),
        /// The sink reads nothing until this time. The queue has room.
        DeafUntil(Duration),
        /// The sink still obeys, but its answers no longer arrive.
        Mute,
        /// The next stop never reaches the sink.
        LoseStop,
    }

    /// How the mock answers a bar.
    #[derive(Clone, Copy, PartialEq)]
    enum Answer { Honest, OtherLease, Never }

    /// How the mock answers a stop it has obeyed.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Receipts { Honest, OtherScope, Garbled, Failed, Lost, OtherBar }

    /// The valid answer and every one that says nothing about silence.
    const ALL_RECEIPTS: [Receipts; 5] =
        [Receipts::Honest, Receipts::OtherScope, Receipts::Garbled, Receipts::Failed, Receipts::Lost];

    /// A rehearsal, its attachment and its instrument on one virtual clock.
    struct World {
        base: Instant,
        now: Duration,
        nodes: AudioNodeRegistry,
        performer: PrincipalId,
        node: AudioNodeInfo,
        rx: mpsc::Receiver<AudioRequest>,
        /// A second node, and any later attachment of the first.
        others: Vec<mpsc::Receiver<AudioRequest>>,
        ports: Vec<PortRoute>,
        sink: BarSink,
        answer: Answer,
        receipts: Receipts,
        lose_stop: bool,
        /// How far the sink's reading of the kernel clock is off, and the
        /// uncertainty it states.
        clock_error_ns: i64,
        uncertainty_ns: u64,
        rehearsal: Rehearsal,
        stalled: Duration,
        jammed: Duration,
        /// `(time since the count-in started, bytes)`.
        midi: Vec<(u64, [u8; 3])>,
        /// `(time, bar)` for every bar the sink was sent.
        received: Vec<(u64, u32)>,
        /// Replies the mock keeps open without answering.
        withheld: Vec<tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>>,
        proposals: Vec<(u32, Proposal)>,
    }

    fn ports(generation: u64) -> Vec<PortRoute> {
        vec![PortRoute {
            port: PORT.into(),
            route: EndpointRoute { device: "jd-xi".into(), address: "test:1".into(), generation },
        }]
    }

    fn form(bars: u32) -> Form {
        Form {
            bars,
            harmony: vec![(1, A_MINOR)],
            opening: abc("Am", OPENING),
            seeds: vec![abc("Am", SEED)],
        }
    }

    struct Attached {
        nodes: AudioNodeRegistry,
        node: AudioNodeInfo,
        sender: mpsc::Sender<AudioRequest>,
        rx: mpsc::Receiver<AudioRequest>,
        other: mpsc::Receiver<AudioRequest>,
    }

    fn attached() -> Attached {
        let mut nodes = AudioNodeRegistry::new();
        let (sender, rx) = mpsc::channel(4);
        let node = nodes.attach(NODE, "one", PrincipalId::new(), sender.clone()).unwrap();
        let (other_sender, other) = mpsc::channel(4);
        nodes.attach("audio/other", "two", PrincipalId::new(), other_sender).unwrap();
        Attached { nodes, node, sender, rx, other }
    }

    fn grant(on: &Attached, performer: PrincipalId, expires: Instant) -> Grant {
        Grant {
            performer, node: on.node.clone(), sender: on.sender.clone(),
            port: PORT.into(), endpoint: ports(7)[0].route.pin(),
            channel: 3, velocity: 80, scope: ScopeId(1), expires,
        }
    }

    impl World {
        fn new(form: Form) -> Self {
            Self::expiring(form, HOUR)
        }

        fn expiring(form: Form, expires: Duration) -> Self {
            let base = Instant::now();
            let performer = PrincipalId::new();
            let on = attached();
            let rehearsal = Rehearsal::new(grant(&on, performer, base + expires), form, base, EPOCH).unwrap();
            // Dropping `on.sender` leaves the registry and the grant holding it.
            let Attached { nodes, node, rx, other, .. } = on;
            Self {
                base, now: Duration::ZERO, nodes, performer, node, rx,
                others: vec![other], ports: ports(7),
                sink: BarSink::new(rehearsal.scope()), answer: Answer::Honest,
                receipts: Receipts::Honest, lose_stop: false,
                clock_error_ns: 0, uncertainty_ns: 0, rehearsal,
                stalled: Duration::ZERO, jammed: Duration::ZERO,
                midi: vec![], received: vec![], withheld: vec![], proposals: vec![],
            }
        }

        /// Play `script` and then whatever is left, visiting only the instants
        /// at which something is due.
        fn run(&mut self, script: Vec<(Duration, Act)>) {
            assert!(script.is_sorted_by_key(|(at, _)| *at), "a script is in time order");
            let mut script = VecDeque::from(script);
            for _ in 0..50_000 {
                let wake = self.rehearsal.next_wake().map(|at| (at - self.base).max(self.stalled));
                let due = self.sink.next_deadline().map(|at| at - self.base);
                let unread = (self.jammed > self.now).then_some(self.jammed);
                let next = script.front().map(|(at, _)| *at);
                let Some(at) = [next, wake, due, unread].into_iter().flatten().min() else { return };
                self.now = self.now.max(at);
                while script.front().is_some_and(|(at, _)| *at <= self.now) {
                    let (_, act) = script.pop_front().unwrap();
                    self.act(act);
                }
                // Twice: the second pass reads the first one's answers.
                for _ in 0..2 {
                    if self.now >= self.stalled {
                        self.rehearsal.tick(&self.nodes, self.base + self.now);
                    }
                    self.serve();
                }
            }
            panic!("still due at {:?} after 50000 steps", self.now);
        }

        fn act(&mut self, act: Act) {
            let now = self.base + self.now;
            match act {
                Act::Request(bar) => self.rehearsal.request_swap(bar, now).unwrap(),
                Act::Propose(bar, abc) => {
                    let revision = self.proposals.len() as u64 + 1;
                    let result = self.rehearsal.propose(self.performer, bar, revision, &abc, now);
                    self.proposals.push((bar, result));
                }
                Act::Stop => self.rehearsal.stop(now),
                Act::Revoke => self.rehearsal.revoke(now),
                Act::Detach => {
                    assert!(self.nodes.detach_attachment(&self.node.instance, self.node.attach_id));
                    self.rx.close();
                    // Nothing the sink says can come back.
                    self.receipts = Receipts::Lost;
                    let events = self.sink.disconnect(now);
                    self.record(events);
                }
                Act::Reattach => {
                    let (sender, rx) = mpsc::channel(4);
                    self.nodes.attach(NODE, "one", self.node.principal, sender).unwrap();
                    self.others.push(rx);
                }
                Act::Replug => {
                    self.ports = ports(8);
                    let events = self.sink.advance(&self.ports, now);
                    self.record(events);
                }
                Act::StallUntil(until) => self.stalled = until,
                Act::DeafUntil(until) => self.jammed = until,
                Act::Mute => self.answer = Answer::Never,
                Act::LoseStop => self.lose_stop = true,
                Act::JamUntil(until) => {
                    self.jammed = until;
                    let (sender, _) = self.nodes.sender_for(NODE, "one").unwrap();
                    while sender.try_send(AudioRequest {
                        action: "inventory".into(), params: vec![], reply: tokio::sync::oneshot::channel().0,
                    }).is_ok() {}
                }
            }
        }

        /// What the daemon does: read everything that has reached it, and hand
        /// it to the sink at once.
        fn serve(&mut self) {
            let (mut requests, mut replies) = (Vec::new(), Vec::new());
            while self.now >= self.jammed {
                let Ok(AudioRequest { action, params, reply }) = self.rx.try_recv() else { break };
                if action == "perform_stop" && std::mem::take(&mut self.lose_stop) {
                    continue;
                }
                let request = match action.as_str() {
                    "inventory" => continue,
                    "perform_bar" => SinkRequest::Bar(serde_json::from_slice(&params).unwrap()),
                    "perform_stop" => SinkRequest::Stop(serde_json::from_slice(&params).unwrap()),
                    other => panic!("the rehearsal sent '{other}'"),
                };
                if let SinkRequest::Bar(bar) = &request {
                    self.received.push((self.now.as_nanos() as u64, bar.bar));
                }
                requests.push(request);
                replies.push(reply);
            }
            let clock = ClockReading {
                kernel_epoch_ns: (EPOCH + self.now.as_nanos() as u64).checked_add_signed(self.clock_error_ns).unwrap(),
                uncertainty_ns: self.uncertainty_ns,
            };
            let (answers, events) = self.sink.serve(&requests, &self.ports, Some(clock), self.base + self.now);
            assert_eq!(answers.len(), replies.len());
            self.record(events);
            for (reply, answer) in replies.into_iter().zip(answers) {
                if self.answer == Answer::Never {
                    self.withheld.push(reply);
                    continue;
                }
                let answer = match answer {
                    SinkAnswer::Bar(mut ack) => {
                        ack.lease += u64::from(self.answer == Answer::OtherLease);
                        Ok(serde_json::to_vec(&ack).unwrap())
                    }
                    SinkAnswer::Stop(receipt) => match self.receipts {
                        Receipts::Honest => {
                            receipt.map(|receipt| serde_json::to_vec(&receipt).unwrap()).map_err(|e| e.to_string())
                        }
                        Receipts::OtherScope => {
                            let receipt = receipt.unwrap();
                            Ok(serde_json::to_vec(&StopReceipt { scope: receipt.scope + 1, ..receipt }).unwrap())
                        }
                        Receipts::OtherBar => {
                            let receipt = receipt.unwrap();
                            let after = receipt.after.map(|bar| bar + 1);
                            Ok(serde_json::to_vec(&StopReceipt { after, ..receipt }).unwrap())
                        }
                        Receipts::Garbled => Ok(b"{}".to_vec()),
                        Receipts::Failed => Err("the mock failed".into()),
                        Receipts::Lost => continue,
                    },
                };
                let _ = reply.send(answer);
            }
        }

        fn record(&mut self, events: Vec<BarEvent>) {
            for event in events {
                if let BarEvent::Send { emission, .. } = event {
                    assert_eq!(emission.target, ports(7)[0].route.pin(), "only the granted endpoint is sent to");
                    self.midi.push(((emission.at - self.base).as_nanos() as u64, emission.message.bytes()));
                }
            }
        }

        /// Exactly `notes` sounded, on wire channel 2, each ended on time, and
        /// no other attachment was sent anything.
        fn assert_played(&mut self, notes: Vec<Sounding>) {
            let expected: Vec<_> = notes.into_iter()
                .flat_map(|(on, off, pitch)| [(on, [0x92, pitch, 80]), (off, [0x82, pitch, 0])]).collect();
            if let Some(at) = (0..expected.len().max(self.midi.len())).find(|&i| expected.get(i) != self.midi.get(i)) {
                panic!(
                    "message {at}: expected {:?}, sent {:?} ({} expected, {} sent)",
                    expected.get(at), self.midi.get(at), expected.len(), self.midi.len(),
                );
            }
            for other in &mut self.others {
                assert!(other.try_recv().is_err(), "another attachment is sent nothing");
            }
        }

        /// The decision at each of `bars`, as `(bar, source, misses)`.
        fn decided(&self, bars: &[u32]) -> Vec<(u32, Source, u32)> {
            self.rehearsal.decisions().iter().filter(|d| bars.contains(&d.bar))
                .map(|d| (d.bar, d.source, d.misses)).collect()
        }

        fn assert_ended(&self, ended: Ended) {
            assert_eq!(self.rehearsal.ended(), Some(&ended));
        }
    }

    fn swap(bar: u32, music: (&str, Line)) -> [(Duration, Act); 2] {
        [
            (beat(bar - 4, 1.0), Act::Request(bar)),
            (beat(bar - 2, 1.0), Act::Propose(bar, abc("Am", music))),
        ]
    }

    fn missed(bar: u32) -> (Duration, Act) {
        (beat(bar - 4, 1.0), Act::Request(bar))
    }

    // ── controls ────────────────────────────────────────────────────────────

    /// The fixture music, read by the planner that already exists, is what
    /// [`bars`] says it is.
    #[test]
    fn control_the_fixture_music_is_what_the_tests_expect() {
        let session = JdXiSession::new(&[("bass", 3)], 80).unwrap();
        for (key, music) in [
            ("Am", OPENING), ("Am", NINTH), ("Am", TWENTY_FIRST), ("Am", SEED), ("Em", E_SEED), ("Am", REST),
        ] {
            let notes: Vec<_> = plan(&abc(key, music), &session).unwrap().notes.iter()
                .map(|n| (n.start_tick as u64, n.duration_ticks as u64, n.pitch)).collect();
            let expected: Vec<_> = (0..4).flat_map(|bar| music.1.iter().map(move |n| (bar * 1_920 + n.0, n.1, n.2))).collect();
            assert_eq!(notes, expected, "{}", music.0);
        }
    }

    #[test]
    fn control_the_grid_is_78_beats_a_minute_after_one_bar_of_count_in() {
        assert_eq!(tick_ns(1, 0), 3_076_923_076);
        assert_eq!(tick_ns(297, 0) - tick_ns(1, 0), 910_769_230_770);
        assert_eq!(beat(9, 1.0).as_nanos() as u64, tick_ns(9, 0));
    }

    #[test]
    fn control_the_granted_attachment_is_the_registered_one() {
        let on = attached();
        let grant = grant(&on, PrincipalId::new(), Instant::now());
        let (sender, principal) = on.nodes.sender_for(NODE, &grant.node.instance).unwrap();
        assert!(sender.same_channel(&grant.sender));
        assert_eq!(principal, grant.node.principal);
        assert_eq!(on.nodes.count(), 2);
    }

    // ── the form ────────────────────────────────────────────────────────────

    #[test]
    fn two_requested_swaps_land_on_bars_9_and_21_of_296() {
        let mut w = World::new(form(296));
        w.run(swap(9, NINTH).into_iter().chain(swap(21, TWENTY_FIRST)).collect());

        w.assert_played([bars(1, 8, OPENING), bars(9, 20, NINTH), bars(21, 296, TWENTY_FIRST)].concat());
        w.assert_ended(Ended::Finished);
        let phrases: Vec<u32> = (0..74).map(|n| n * 4 + 1).collect();
        let decided = w.decided(&phrases);
        assert_eq!(decided.len(), 74);
        for (bar, source, misses) in decided {
            let expected = match bar { 1 => Source::Opening, 9 | 21 => Source::Swap, _ => Source::Repeat };
            assert_eq!((source, misses), (expected, 0), "bar {bar}");
        }
    }

    #[test]
    fn every_bar_is_sent_one_beat_ahead_and_every_phrase_is_on_the_timeline() {
        let mut w = World::new(form(16));
        w.run(vec![]);
        let expected: Vec<_> = (1..=16).map(|bar| (tick_ns(bar, 0), bar)).collect();
        assert_eq!(w.received.len(), 16);
        for ((sent, bar), (start, expected_bar)) in w.received.iter().zip(expected) {
            assert_eq!(*bar, expected_bar);
            let lead = start - sent;
            // One beat is 769230769.2 ns; each time is rounded down on its own.
            assert!((769_230_768..=769_230_770).contains(&lead), "bar {bar} was sent {lead} ns ahead");
        }
        let spans: Vec<_> = w.rehearsal.committed().iter().map(|cell| (cell.span.start.get(), cell.span.len.get())).collect();
        assert_eq!(spans, [(4, 16), (20, 16), (36, 16), (52, 16)]);
    }

    #[test]
    fn a_grant_or_form_outside_the_agreement_is_refused() {
        let now = Instant::now();
        let on = attached();
        let refused = |change: fn(&mut Grant, &mut Form)| {
            let (mut grant, mut form) = (grant(&on, PrincipalId::new(), now + HOUR), form(16));
            change(&mut grant, &mut form);
            Rehearsal::new(grant, form, now, EPOCH).is_err()
        };
        assert!(!refused(|_, _| ()), "the fixture is accepted");
        let cases: [(&str, fn(&mut Grant, &mut Form)); 13] = [
            ("no channel", |g, _| g.channel = 0),
            ("a channel the instrument lacks", |g, _| g.channel = 4),
            ("a silent velocity", |g, _| g.velocity = 0),
            ("a loud velocity", |g, _| g.velocity = 97),
            ("no scope", |g, _| g.scope = ScopeId(0)),
            ("no port", |g, _| g.port.clear()),
            ("no generation", |g, _| g.endpoint.generation = 0),
            ("another device", |g, _| g.endpoint.device = "other".into()),
            ("part of a phrase", |_, f| f.bars = 18),
            ("no harmony at bar 1", |_, f| f.harmony[0].0 = 5),
            ("a key change inside a phrase", |_, f| f.harmony.push((7, E_MINOR))),
            ("an opening in another key", |_, f| f.opening = abc("Em", E_SEED)),
            ("a seed that is not a phrase", |_, f| f.seeds.push("A,,".into())),
        ];
        let accepted: Vec<_> = cases.into_iter().filter(|(_, change)| !refused(*change)).map(|(what, _)| what).collect();
        assert!(accepted.is_empty(), "accepted: {accepted:?}");
    }

    // ── requests and proposals ──────────────────────────────────────────────

    #[test]
    fn a_swap_is_requested_for_a_phrase_that_is_still_open() {
        let mut w = World::new(form(16));
        let mut ask = |bar, at| w.rehearsal.request_swap(bar, w.base + at).is_ok();
        assert!(ask(5, beat(4, 2.5)), "just before the cutoff");
        for (bar, at) in [(6, beat(1, 1.0)), (0, beat(1, 1.0)), (17, beat(1, 1.0)), (9, beat(8, 3.0))] {
            assert!(!ask(bar, at), "bar {bar} at {at:?}");
        }
    }

    #[test]
    fn a_proposal_counts_only_from_the_performer_for_a_requested_phrase() {
        let mut w = World::new(form(16));
        let at = w.base + beat(1, 1.0);
        let nine = abc("Am", NINTH);
        w.rehearsal.request_swap(9, at).unwrap();
        assert_eq!(w.rehearsal.propose(PrincipalId::new(), 9, 1, &nine, at), Proposal::NotPerformer);
        assert_eq!(w.rehearsal.propose(w.performer, 5, 1, &nine, at), Proposal::Unrequested);
        assert!(matches!(w.rehearsal.propose(w.performer, 9, 1, &abc("Em", E_SEED), at), Proposal::Invalid(_)), "another key");
        assert!(matches!(w.rehearsal.propose(w.performer, 9, 2, "la la la", at), Proposal::Invalid(_)));
        assert_eq!(w.rehearsal.propose(w.performer, 9, 3, &nine, at), Proposal::Staged, "an invalid answer can be corrected");
        assert!(matches!(w.rehearsal.propose(w.performer, 9, 4, "la la la", at), Proposal::Invalid(_)));
        w.run(vec![]);
        w.assert_played([bars(1, 8, OPENING), bars(9, 16, NINTH)].concat());
    }

    /// The cutoff is two beats before the phrase. A late answer plays nowhere,
    /// not even at the next phrase.
    #[test]
    fn a_late_proposal_is_dropped_and_never_slides() {
        for (at, staged) in [(beat(8, 2.99), true), (beat(8, 3.0), false), (beat(10, 1.0), false)] {
            let mut w = World::new(form(16));
            w.run(vec![missed(9), (at, Act::Propose(9, abc("Am", NINTH)))]);
            let (answer, music, decision) = if staged {
                (Proposal::Staged, NINTH, (9, Source::Swap, 0))
            } else {
                (Proposal::Late, OPENING, (9, Source::Repeat, 1))
            };
            assert_eq!(w.proposals, [(9, answer)], "{at:?}");
            assert_eq!(w.decided(&[9, 13]), [decision, (13, Source::Repeat, decision.2)]);
            w.assert_played([bars(1, 8, OPENING), bars(9, 16, music)].concat());
        }
    }

    /// The performer's numbering decides, not the order of arrival, and each
    /// bar counts its own revisions.
    #[test]
    fn the_highest_valid_revision_plays_whatever_order_they_arrive_in() {
        let mut w = World::new(form(20));
        let at = w.base + beat(1, 1.0);
        for bar in [9, 13] {
            w.rehearsal.request_swap(bar, at).unwrap();
        }
        let (ninth, other) = (abc("Am", NINTH), abc("Am", TWENTY_FIRST));
        let mut propose = |bar, revision, abc: &str| w.rehearsal.propose(w.performer, bar, revision, abc, at);
        assert!(matches!(propose(9, 5, "la la la"), Proposal::Invalid(_)));
        assert_eq!(propose(9, 2, &other), Proposal::Staged);
        assert_eq!(propose(9, 3, &ninth), Proposal::Staged);
        assert_eq!(propose(9, 2, &other), Proposal::Superseded);
        assert_eq!(propose(9, 3, &other), Proposal::Superseded, "one revision is one phrase");
        assert_eq!(propose(13, 1, &other), Proposal::Staged);
        w.run(vec![]);
        w.assert_played([bars(1, 8, OPENING), bars(9, 12, NINTH), bars(13, 20, TWENTY_FIRST)].concat());
    }

    // ── misses and recovery ─────────────────────────────────────────────────

    /// A silent, a late and an invalid answer are each one miss. Phrases
    /// nobody asked to change neither count nor reset.
    #[test]
    fn the_third_missed_request_in_a_row_falls_back_to_the_seed() {
        let mut w = World::new(form(32));
        w.run(vec![
            missed(5),
            missed(13),
            (beat(12, 1.0), Act::Propose(13, "la la la".into())),
            (beat(12, 2.0), Act::Propose(13, "la la".into())),
            missed(21),
            (beat(21, 1.0), Act::Propose(21, abc("Am", NINTH))),
        ]);
        assert_eq!(w.decided(&[1, 5, 9, 13, 17, 21, 25, 29]), [
            (1, Source::Opening, 0), (5, Source::Repeat, 1), (9, Source::Repeat, 1), (13, Source::Repeat, 2),
            (17, Source::Repeat, 2), (21, Source::Seed, 3), (25, Source::Seed, 3), (29, Source::Seed, 3),
        ]);
        w.assert_played([bars(1, 20, OPENING), bars(21, 32, SEED)].concat());
        w.assert_ended(Ended::Finished);
    }

    #[test]
    fn without_a_seed_that_fits_the_fallback_is_rest() {
        for seeds in [vec![], vec![abc("Em", E_SEED)]] {
            let mut w = World::new(Form { seeds, ..form(20) });
            w.run(vec![missed(5), missed(9), missed(13)]);
            assert_eq!(w.decided(&[13, 17]), [(13, Source::Rest, 3), (17, Source::Rest, 3)]);
            w.assert_played(bars(1, 12, OPENING));
            w.assert_ended(Ended::Finished);
        }
    }

    #[test]
    fn a_valid_swap_starts_the_count_again() {
        let mut w = World::new(form(28));
        let mut script = vec![missed(5), missed(9)];
        script.extend(swap(13, NINTH));
        script.extend([missed(17), missed(21)]);
        script.sort_by_key(|(at, _)| *at);
        w.run(script);
        assert_eq!(w.decided(&[9, 13, 17, 21, 25]), [
            (9, Source::Repeat, 2), (13, Source::Swap, 0), (17, Source::Repeat, 1),
            (21, Source::Repeat, 2), (25, Source::Repeat, 2),
        ]);
        w.assert_played([bars(1, 12, OPENING), bars(13, 28, NINTH)].concat());
    }

    /// On the seed, an unrequested or late phrase changes nothing. A fresh
    /// request answered in time does, and the count starts again.
    #[test]
    fn only_a_fresh_requested_swap_recovers_from_the_seed() {
        let mut w = World::new(form(40));
        w.run(vec![
            missed(5), missed(9), missed(13),
            (beat(14, 1.0), Act::Propose(17, abc("Am", TWENTY_FIRST))),
            missed(21),
            (beat(21, 1.0), Act::Propose(21, abc("Am", TWENTY_FIRST))),
            missed(29),
            (beat(26, 1.0), Act::Propose(29, abc("Am", NINTH))),
            missed(33), missed(37),
        ]);
        assert_eq!(w.proposals, [(17, Proposal::Unrequested), (21, Proposal::Late), (29, Proposal::Staged)]);
        assert_eq!(w.decided(&[13, 17, 21, 25, 29, 33, 37]), [
            (13, Source::Seed, 3), (17, Source::Seed, 3), (21, Source::Seed, 4), (25, Source::Seed, 4),
            (29, Source::Swap, 0), (33, Source::Repeat, 1), (37, Source::Repeat, 2),
        ]);
        w.assert_played([bars(1, 12, OPENING), bars(13, 28, SEED), bars(29, 40, NINTH)].concat());
    }

    /// A requested rest is an answer like any other, and it repeats.
    #[test]
    fn a_requested_rest_plays_and_recovers() {
        let mut w = World::new(form(24));
        let mut script = vec![missed(5), missed(9), missed(13)];
        script.extend(swap(17, REST));
        w.run(script);
        assert_eq!(w.decided(&[13, 17, 21]), [(13, Source::Seed, 3), (17, Source::Swap, 0), (21, Source::Repeat, 0)]);
        w.assert_played([bars(1, 12, OPENING), bars(13, 16, SEED)].concat());
        assert_eq!(w.received.len(), 24, "a bar of rest is still sent");
    }

    // ── harmony ─────────────────────────────────────────────────────────────

    /// No request is made here: the harmony moves by itself, which is not a
    /// miss, and the last valid phrase returns with its key.
    #[test]
    fn a_harmony_change_rechecks_the_repeating_phrase() {
        for (seeds, source, music) in [
            (vec![abc("Am", SEED), abc("Em", E_SEED)], Source::Seed, E_SEED),
            (vec![abc("Am", SEED)], Source::Rest, REST),
        ] {
            let harmony = vec![(1, A_MINOR), (9, E_MINOR), (17, A_MINOR)];
            let mut w = World::new(Form { harmony, seeds, ..form(20) });
            w.run(vec![]);
            assert_eq!(w.decided(&[5, 9, 13, 17]), [
                (5, Source::Repeat, 0), (9, source, 0), (13, source, 0), (17, Source::Repeat, 0),
            ]);
            w.assert_played([bars(1, 8, OPENING), bars(9, 16, music), bars(17, 20, OPENING)].concat());
        }
    }

    #[test]
    fn a_harmony_change_rechecks_the_seed() {
        let mut w = World::new(Form { harmony: vec![(1, A_MINOR), (17, E_MINOR), (21, A_MINOR)], ..form(24) });
        w.run(vec![missed(5), missed(9), missed(13)]);
        assert_eq!(w.decided(&[13, 17, 21]), [(13, Source::Seed, 3), (17, Source::Rest, 3), (21, Source::Seed, 3)]);
        w.assert_played([bars(1, 12, OPENING), bars(13, 16, SEED), bars(21, 24, SEED)].concat());
    }

    // ── endings ─────────────────────────────────────────────────────────────

    /// Bar 4 is already queued at the sink when each of these happens.
    const MID_BAR: f64 = 4.5;

    #[test]
    fn a_stop_finishes_the_bar_and_withdraws_the_next() {
        let mut w = World::new(form(16));
        w.run(vec![(beat(3, MID_BAR), Act::Stop)]);
        assert_eq!(w.received.last().map(|(_, bar)| *bar), Some(4), "bar 4 was already sent");
        w.assert_played(bars(1, 3, OPENING));
        w.assert_ended(Ended::Stopped);
    }

    #[test]
    fn revoking_releases_the_note_at_once_and_nothing_follows() {
        let mut w = World::new(form(16));
        let at = beat(3, MID_BAR);
        w.run(vec![(at, Act::Revoke), (beat(5, 1.0), Act::Stop)]);
        w.assert_played(cut(bars(1, 16, OPENING), at));
        w.assert_ended(Ended::Revoked);
    }

    /// A stop lets the bar finish. Until it has, the grant can still be lost.
    #[test]
    fn a_stopping_rehearsal_can_still_be_revoked_or_expire() {
        let at = beat(3, MID_BAR);
        let mut w = World::new(form(16));
        w.run(vec![(beat(3, 1.5), Act::Stop), (at, Act::Revoke)]);
        w.assert_played(cut(bars(1, 3, OPENING), at));
        w.assert_ended(Ended::Revoked);

        let mut w = World::expiring(form(16), at);
        w.run(vec![(beat(3, 1.5), Act::Stop)]);
        w.assert_played(cut(bars(1, 3, OPENING), at));
        w.assert_ended(Ended::Expired);
    }

    #[test]
    fn a_stop_in_the_count_in_plays_nothing() {
        let mut w = World::new(form(16));
        let after_bar_1_was_sent = Duration::from_nanos(tick_ns(1, 0) - 1_000_000);
        w.run(vec![(after_bar_1_was_sent, Act::Stop)]);
        assert_eq!(w.received.len(), 1);
        w.assert_played(vec![]);
        w.assert_ended(Ended::Stopped);
    }

    #[test]
    fn an_expired_grant_ends_like_a_revoked_one() {
        let at = beat(3, MID_BAR);
        let mut w = World::expiring(form(16), at);
        w.run(vec![]);
        w.assert_played(cut(bars(1, 16, OPENING), at));
        w.assert_ended(Ended::Expired);
    }

    /// Before each of these the kernel has sent bar 4 and then goes quiet.
    /// The first grant ends in bar 3, the second in bar 4.
    #[test]
    fn a_grant_ends_on_time_while_the_kernel_sleeps() {
        for at in [beat(3, MID_BAR), beat(4, 1.5)] {
            let mut w = World::expiring(form(16), at);
            w.run(vec![(beat(3, 4.2), Act::StallUntil(beat(6, 1.5)))]);
            w.assert_played(cut(bars(1, 16, OPENING), at));
            w.assert_ended(Ended::Expired);
        }
    }

    /// The sink cannot tell which way its clock is off, so it must end early
    /// enough for either.
    #[test]
    fn no_clock_error_lets_a_note_outlive_the_grant_while_the_kernel_sleeps() {
        for error in [-25_000_000, 25_000_000] {
            for at in [beat(3, MID_BAR), beat(4, 1.0), beat(4, 1.5)] {
                let mut w = World::expiring(form(16), at);
                (w.clock_error_ns, w.uncertainty_ns) = (error, 25_000_000);
                w.run(vec![(beat(3, 4.2), Act::StallUntil(beat(6, 1.5)))]);
                let last = w.midi.last().expect("bars 1 to 3 sounded");
                assert_eq!(last.1[0], 0x82, "the last message is a Note Off");
                assert!(last.0 <= at.as_nanos() as u64, "ended at {} for a grant to {at:?}, clock off by {error}", last.0);
                assert_eq!(w.midi.len() % 2, 0);
                w.assert_ended(Ended::Expired);
            }
        }
    }

    /// Bar 4 was queued before the stop, and the stop is read after its bar
    /// line. The sink stops at once, and nobody claims it stopped in time.
    #[test]
    fn a_stop_read_after_its_bar_line_ends_the_next_bar_and_is_not_called_stopped() {
        let mut w = World::new(form(16));
        let read = beat(4, 1.5);
        w.run(vec![(beat(3, 4.2), Act::JamUntil(read)), (beat(3, MID_BAR), Act::Stop)]);
        w.assert_played(cut(bars(1, 16, OPENING), read));
        assert_ne!(w.rehearsal.ended(), Some(&Ended::Stopped));
        assert!(w.rehearsal.ended().is_some());
        w.assert_ended(Ended::Overran { bar: 4 });
    }

    /// The same ending as [`a_stop_the_sink_never_confirms_is_not_called_stopped`],
    /// reached by playing the form out.
    #[test]
    fn a_form_is_finished_only_when_the_sink_confirms_it() {
        let mut w = World::new(form(4));
        w.run(vec![(beat(4, 4.2), Act::Mute)]);
        w.assert_played(bars(1, 4, OPENING));
        w.assert_ended(Ended::Unconfirmed);
    }

    /// Between the bar line and the sink's answer the end is open, and says so.
    #[test]
    fn a_stop_is_unconfirmed_from_its_bar_line_until_the_sink_answers() {
        let mut w = World::new(form(16));
        let (bar_line, base) = (beat(4, 1.0), w.base);
        w.rehearsal.stop(base + beat(3, MID_BAR));
        assert!(!w.rehearsal.is_unconfirmed(base + bar_line - Duration::from_nanos(1)));
        assert!(w.rehearsal.is_unconfirmed(base + bar_line));
        assert_eq!(w.rehearsal.ended(), None);

        w.now = bar_line;
        w.run(vec![]);
        assert!(!w.rehearsal.is_unconfirmed(base + bar_line), "the sink has answered");
        w.assert_ended(Ended::Stopped);
    }

    #[test]
    fn a_stop_read_at_its_bar_line_goes_before_the_next_bar() {
        let mut w = World::new(form(16));
        w.run(vec![(beat(3, 4.2), Act::JamUntil(beat(4, 1.0))), (beat(3, MID_BAR), Act::Stop)]);
        w.assert_played(bars(1, 3, OPENING));
        w.assert_ended(Ended::Stopped);
    }

    /// Bar 4 and the stop that withdraws it wait in the queue together.
    #[test]
    fn a_stop_read_with_the_bar_it_withdraws_is_an_ordinary_stop() {
        let mut w = World::new(form(16));
        w.run(vec![(beat(3, 3.5), Act::DeafUntil(beat(3, 4.8))), (beat(3, MID_BAR), Act::Stop)]);
        assert_eq!(w.received.last().map(|(_, bar)| *bar), Some(4));
        w.assert_played(bars(1, 3, OPENING));
        w.assert_ended(Ended::Stopped);
    }

    /// The bar line has passed and the sink has said nothing yet.
    #[test]
    fn an_unconfirmed_stop_can_still_be_revoked() {
        let mut w = World::new(form(16));
        let read = beat(4, 3.5);
        w.run(vec![
            (beat(3, 4.2), Act::JamUntil(read)), (beat(3, MID_BAR), Act::Stop), (beat(4, 1.5), Act::Revoke),
        ]);
        w.assert_played(cut(bars(1, 16, OPENING), read));
        w.assert_ended(Ended::Revoked);
    }

    #[test]
    fn a_stop_the_sink_never_confirms_is_not_called_stopped() {
        let mut w = World::new(form(16));
        w.run(vec![(beat(3, 4.2), Act::Mute), (beat(3, MID_BAR), Act::Stop)]);
        w.assert_played(bars(1, 3, OPENING));
        assert_ne!(w.rehearsal.ended(), Some(&Ended::Stopped));
        assert!(w.rehearsal.ended().is_some(), "the kernel gives up waiting");
    }

    /// The sink answers a millisecond after the kernel asks it to confirm the
    /// end, but the kernel first looks six seconds later. It cannot tell when
    /// the answer came.
    #[test]
    fn an_answer_first_read_after_its_deadline_confirms_no_ending() {
        let ms = Duration::from_millis(1);
        for (last, bars_in_form, stop) in [(3, 16, true), (4, 4, false)] {
            let mut w = World::new(form(bars_in_form));
            let line = beat(last + 1, 1.0) + DIALED_IN_UNCERTAINTY;
            let mut script = vec![
                (beat(last, 4.8), Act::DeafUntil(line + ms)),
                (line + ms / 2, Act::StallUntil(line + Duration::from_secs(6))),
            ];
            if stop {
                script.insert(0, (beat(last, MID_BAR), Act::Stop));
            }
            w.run(script);
            w.assert_played(bars(1, last, OPENING));
            w.assert_ended(Ended::Unconfirmed);
        }
    }

    /// A stop in bar 3 of 16, and a form of 4 bars played out: `(last bar,
    /// bars in the form, stop, what it is called)`. The last note of each ends
    /// at its bar line.
    const GRACEFUL: [(u32, u32, bool, Ended); 2] = [(3, 16, true, Ended::Stopped), (4, 4, false, Ended::Finished)];

    fn graceful(last: u32, stop: bool) -> Vec<(Duration, Act)> {
        if stop { vec![(beat(last, MID_BAR), Act::Stop)] } else { vec![] }
    }

    /// The sink may run its bars up to 25 ms either side of the kernel's.
    #[test]
    fn a_graceful_end_lets_the_last_note_finish_at_either_extreme_of_the_clock() {
        for (last, bars_in_form, stop, ended) in GRACEFUL {
            for error in [-25_000_000_i64, 0, 25_000_000] {
                let mut w = World::new(form(bars_in_form));
                (w.clock_error_ns, w.uncertainty_ns) = (error, 25_000_000);
                w.run(graceful(last, stop));
                let shift = |at: u64| at.checked_add_signed(-error).unwrap();
                w.assert_played(bars(1, last, OPENING).into_iter().map(|(on, off, pitch)| (shift(on), shift(off), pitch)).collect());
                w.assert_ended(ended.clone());
            }
        }
    }

    /// The sink is 40 ms behind and says 25, so its last note is still sounding
    /// when the kernel has it release everything.
    #[test]
    fn an_end_that_cut_the_last_note_is_not_called_a_success() {
        for (last, bars_in_form, stop, claimed) in GRACEFUL {
            let mut w = World::new(form(bars_in_form));
            (w.clock_error_ns, w.uncertainty_ns) = (-40_000_000, 25_000_000);
            w.run(graceful(last, stop));
            let (off, _) = *w.midi.last().unwrap();
            assert!(off < tick_ns(last + 1, 0) + 40_000_000, "the note was cut");
            assert_ne!(w.rehearsal.ended(), Some(&claimed));
            assert!(w.rehearsal.ended().is_some());
            w.assert_ended(Ended::Truncated { bar: last });
        }
    }

    /// The grant outlives the bar line by less than the sink's clock is sure
    /// of, so the sink ends it, and the last note, before the line.
    #[test]
    fn a_grant_that_ends_with_the_last_bar_is_not_called_a_success() {
        for (last, bars_in_form, stop, _) in GRACEFUL {
            let line = beat(last + 1, 1.0);
            let mut w = World::expiring(form(bars_in_form), line + Duration::from_millis(10));
            w.uncertainty_ns = 25_000_000;
            w.run(graceful(last, stop));
            w.assert_played(cut(bars(1, last, OPENING), line - Duration::from_millis(15)));
            w.assert_ended(Ended::Expired);
        }
    }

    /// Bar 4 starts and is cut by the second stop. The sink is silent, but it
    /// never heard where it was meant to end.
    #[test]
    fn a_lost_stop_is_not_called_stopped_because_the_sink_is_silent() {
        let mut w = World::new(form(16));
        let read = beat(4, 1.5);
        w.run(vec![
            (beat(3, 4.2), Act::LoseStop), (beat(3, MID_BAR), Act::Stop), (beat(3, 4.8), Act::DeafUntil(read)),
        ]);
        w.assert_played(cut(bars(1, 16, OPENING), read));
        w.assert_ended(Ended::Unconfirmed);
    }

    #[test]
    fn a_receipt_for_another_last_bar_is_silence_but_not_stopped() {
        let mut w = World::new(form(16));
        w.receipts = Receipts::OtherBar;
        w.run(vec![(beat(3, MID_BAR), Act::Stop)]);
        w.assert_played(bars(1, 3, OPENING));
        w.assert_ended(Ended::Unconfirmed);
        assert_eq!(w.rehearsal.silence(), Silence::Confirmed);
    }

    /// The kernel stops waiting after five seconds, but an answer it is woken
    /// for later still counts as evidence of silence, and only of that.
    #[test]
    fn a_late_receipt_settles_silence_and_not_the_ending() {
        let mut w = World::new(form(16));
        let (at, line) = (beat(3, MID_BAR), beat(4, 1.0) + DIALED_IN_UNCERTAINTY);
        w.rehearsal.stop(w.base + at);
        w.rehearsal.tick(&w.nodes, w.base + line);
        assert_eq!(w.rehearsal.silence(), Silence::Awaited);
        w.rehearsal.tick(&w.nodes, w.base + line + MAX_LEASE_LIFETIME);
        assert_eq!(w.rehearsal.silence(), Silence::Unknown);
        w.assert_ended(Ended::Unconfirmed);
        assert_eq!(w.rehearsal.next_wake(), None, "nothing wakes the owner for it");

        w.now = line + MAX_LEASE_LIFETIME;
        w.serve();
        w.rehearsal.tick(&w.nodes, w.base + w.now);
        assert_eq!(w.rehearsal.silence(), Silence::Confirmed);
        w.assert_ended(Ended::Unconfirmed);
    }

    /// Why it ended is the kernel's to say. Whether it is silent is the
    /// sink's, and only a readable receipt for this scope says so.
    #[test]
    fn only_a_valid_receipt_settles_silence_whatever_the_cause() {
        let causes: [(Ended, fn() -> (World, Vec<(Duration, Act)>)); 4] = [
            (Ended::Revoked, || (World::new(form(16)), vec![(beat(3, MID_BAR), Act::Revoke)])),
            (Ended::Expired, || (World::expiring(form(16), beat(3, MID_BAR)), vec![])),
            (Ended::Unanswered, || {
                let mut w = World::new(form(16));
                w.answer = Answer::OtherLease;
                (w, vec![])
            }),
            // Replugged while bar 1 is queued and nothing sounds.
            (Ended::SinkClosed(String::new()), || {
                (World::new(form(16)), vec![(beat(1, 1.0) - Duration::from_millis(1), Act::Replug)])
            }),
        ];
        for (cause, scene) in causes {
            for receipts in ALL_RECEIPTS {
                let (mut w, script) = scene();
                w.receipts = receipts;
                w.run(script);
                let ended = w.rehearsal.ended().expect("it is over");
                assert_eq!(std::mem::discriminant(ended), std::mem::discriminant(&cause), "{ended:?}");
                assert_eq!(
                    w.rehearsal.is_unconfirmed(w.base + HOUR), receipts != Receipts::Honest, "{cause:?}, {receipts:?}",
                );
            }
        }
    }

    #[test]
    fn a_lost_attachment_or_an_uncertain_note_is_not_silence() {
        for (act, note) in [(Act::Detach, None), (Act::Replug, Some(45))] {
            let mut w = World::new(form(16));
            w.run(vec![(beat(3, MID_BAR), act)]);
            assert!(w.rehearsal.is_unconfirmed(w.base + HOUR));
            assert_eq!(w.rehearsal.uncertain_off(), note);
        }
    }

    /// The immediate stop of a graceful ending is on its way when the grant is
    /// withdrawn. There is no second one, so its answer has to count.
    #[test]
    fn revoking_a_closing_rehearsal_keeps_the_answer_it_is_waiting_for() {
        for receipts in ALL_RECEIPTS {
            let mut w = World::new(form(16));
            w.receipts = receipts;
            let (base, line) = (w.base, beat(4, 1.0) + DIALED_IN_UNCERTAINTY);
            let revoked = line + Duration::from_millis(1);
            w.rehearsal.stop(base + beat(3, MID_BAR));
            w.rehearsal.tick(&w.nodes, base + line);
            w.rehearsal.revoke(base + revoked);
            w.assert_ended(Ended::Revoked);
            assert!(w.rehearsal.is_unconfirmed(base + revoked), "the sink has not answered");

            w.now = revoked;
            w.run(vec![]);
            w.assert_ended(Ended::Revoked);
            assert_eq!(w.rehearsal.is_unconfirmed(base + HOUR), receipts != Receipts::Honest, "{receipts:?}");
        }
    }

    /// The kernel stops on time, but the sink does not read it until bar 5.
    #[test]
    fn a_grant_ends_on_time_while_its_stop_is_delayed() {
        for at in [beat(3, MID_BAR), beat(4, 1.5)] {
            let mut w = World::expiring(form(16), at);
            w.run(vec![(beat(3, 4.2), Act::JamUntil(beat(5, 1.5)))]);
            w.assert_played(cut(bars(1, 16, OPENING), at));
            w.assert_ended(Ended::Expired);
        }
    }

    /// Inside a bar, and at a bar line where one note ends as the next is due.
    #[test]
    fn an_end_at_the_instant_a_note_is_due_does_not_start_it() {
        for at in [beat(3, 3.0), beat(4, 1.0)] {
            let mut w = World::new(form(16));
            w.run(vec![(at, Act::Revoke)]);
            w.assert_played(cut(bars(1, 16, OPENING), at));
            w.assert_ended(Ended::Revoked);

            let mut w = World::expiring(form(16), at);
            w.run(vec![]);
            w.assert_played(cut(bars(1, 16, OPENING), at));
            w.assert_ended(Ended::Expired);
        }
    }

    /// The stop has waited behind other requests, and the sink reads them all
    /// just as bar 4 is due.
    #[test]
    fn a_stop_behind_a_backlog_goes_before_the_note_that_is_due() {
        let mut w = World::new(form(16));
        let read = beat(4, 1.0);
        w.run(vec![(beat(3, 4.2), Act::JamUntil(read)), (beat(3, MID_BAR), Act::Revoke)]);
        w.assert_played(cut(bars(1, 16, OPENING), read));
        w.assert_ended(Ended::Revoked);
    }

    #[test]
    fn a_lost_attachment_is_not_replaced_by_its_successor() {
        let mut w = World::new(form(16));
        let at = beat(3, MID_BAR);
        w.run(vec![(at, Act::Detach), (beat(4, 1.0), Act::Reattach)]);
        w.assert_played(cut(bars(1, 16, OPENING), at));
        w.assert_ended(Ended::Detached);
    }

    /// No Note Off can reach the old endpoint and the new one is not sent any.
    #[test]
    fn a_replugged_instrument_ends_the_rehearsal_and_reports_its_note() {
        let mut w = World::new(form(16));
        let at = beat(3, MID_BAR);
        w.run(vec![(at, Act::Replug)]);
        let mut expected: Vec<_> = bars(1, 3, OPENING).into_iter()
            .flat_map(|(on, off, pitch)| [(on, [0x92, pitch, 80]), (off, [0x82, pitch, 0])]).collect();
        expected.pop();
        assert_eq!(w.midi, expected);
        assert!(matches!(w.rehearsal.ended(), Some(Ended::SinkClosed(_))), "{:?}", w.rehearsal.ended());
        assert_eq!(w.rehearsal.uncertain_off(), Some(45));
        assert_eq!(w.received.last().map(|(_, bar)| *bar), Some(5), "the refused bar is the last one sent");
    }

    // ── trouble between the kernel and the sink ─────────────────────────────

    #[test]
    fn a_stalled_kernel_drops_whole_bars_and_rejoins_the_grid() {
        let mut w = World::new(form(12));
        w.run(vec![(beat(2, 3.0), Act::StallUntil(beat(4, 1.5)))]);
        w.assert_played([bars(1, 2, OPENING), bars(5, 12, OPENING)].concat());
        assert_eq!(w.rehearsal.dropped_bars(), [3, 4]);
        w.assert_ended(Ended::Finished);
    }

    /// The kernel sleeps through the cutoff for bar 9 and wakes in bar 10. The
    /// swap was answered in time, so it still decides bars 11 on.
    #[test]
    fn a_kernel_stalled_past_a_cutoff_still_decides_in_order() {
        let mut w = World::new(form(16));
        let mut script: Vec<_> = swap(9, NINTH).into();
        script.push((beat(7, 2.0), Act::StallUntil(beat(10, 1.5))));
        w.run(script);
        assert_eq!(w.decided(&[9, 13]), [(9, Source::Swap, 0), (13, Source::Repeat, 0)]);
        w.assert_played([bars(1, 7, OPENING), bars(11, 16, NINTH)].concat());
        assert_eq!(w.rehearsal.dropped_bars(), [8, 9, 10]);
    }

    /// The stop has a place reserved in the queue from the start.
    #[test]
    fn a_full_queue_drops_a_bar_and_still_carries_the_stop() {
        let mut w = World::new(form(12));
        w.run(vec![(beat(2, 1.0), Act::JamUntil(beat(3, 2.0)))]);
        w.assert_played([bars(1, 2, OPENING), bars(4, 12, OPENING)].concat());
        assert_eq!(w.rehearsal.dropped_bars(), [3]);

        let mut w = World::new(form(12));
        let read = beat(2, 3.5);
        w.run(vec![(beat(2, 1.0), Act::JamUntil(read)), (beat(2, 1.5), Act::Revoke)]);
        w.assert_played(cut(bars(1, 12, OPENING), read));
        w.assert_ended(Ended::Revoked);
    }

    #[test]
    fn an_answer_about_another_bar_ends_the_rehearsal() {
        let mut w = World::new(form(12));
        w.answer = Answer::OtherLease;
        w.run(vec![]);
        w.assert_played(vec![]);
        assert_eq!(w.received.len(), 1);
        w.assert_ended(Ended::Unanswered);
    }

    #[test]
    fn a_sink_that_does_not_answer_for_a_bar_is_not_sent_the_next() {
        let mut w = World::new(form(12));
        w.answer = Answer::Never;
        w.run(vec![]);
        assert_eq!(w.received.len(), 1);
        w.assert_played(cut(bars(1, 12, OPENING), beat(1, 4.0)));
        w.assert_ended(Ended::Unanswered);
    }

    /// Two attachments of one node leave no way to tell which is meant.
    #[test]
    fn a_second_attachment_of_the_node_ends_the_rehearsal() {
        let mut w = World::new(form(12));
        let (sender, rx) = mpsc::channel(4);
        w.nodes.attach(NODE, "another", w.node.principal, sender).unwrap();
        w.others.push(rx);
        w.run(vec![]);
        w.assert_played(vec![]);
        w.assert_ended(Ended::Detached);
    }
}
