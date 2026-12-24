//! Sink-side player for a rehearsal: whole bars on a shared clock, one note at
//! a time.
//!
//! A [`BarSink`] accepts a bar only before it starts, holds at most the bar
//! playing and the next one, and owns every Note Off. It drives a
//! [`NoteGuard`](crate::performance::NoteGuard), so it can send only the Note
//! On and Note Off messages that guard allows. It ends with its grant whether
//! or not the kernel says so.
//!
//! It does no I/O: the owner sends each emission. At
//! [`BarSink::next_deadline`], and whenever a request arrives or the ports
//! change, the owner takes every request waiting and passes them all to
//! [`BarSink::serve`]. It calls [`BarSink::disconnect`] when it loses the
//! kernel.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::clock::DIALED_IN_UNCERTAINTY;
use crate::performance::{
    ClockReading, EndpointGeneration, EndpointPin, EndpointRoute, LeaseId, MAX_LEASE_LIFETIME, MAX_NOTE_HOLD,
    MAX_NOTE_VELOCITY, NoteEmission, NoteGuard, NoteLease, NoteMessage, PERFORMANCE_CHANNELS, ScopeId, TargetError,
    resolve_target,
};
use crate::should_fire_at;

/// Bars a sink holds at once: the one playing and the next.
pub const MAX_QUEUED_BARS: usize = 2;
/// Notes in one bar.
pub const MAX_BAR_NOTES: usize = 64;

/// One matched endpoint and the port it was matched by. A device can expose
/// several ports; only the named one is a target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortRoute {
    pub port: String,
    pub route: EndpointRoute,
}

/// One note of a bar. It ends at `offset_ns + hold_ns`, inside the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarNote {
    pub offset_ns: u64,
    pub hold_ns: u64,
    pub note: u8,
    pub velocity: u8,
}

/// One bar as the kernel asks a sink for it. No notes is a bar of rest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarRequest {
    pub lease: u64,
    pub scope: u64,
    pub device: String,
    pub port: String,
    pub address: String,
    pub generation: EndpointGeneration,
    /// Zero-based wire channel nibble.
    pub channel: u8,
    /// One-based.
    pub bar: u32,
    /// Start and end of the bar on the kernel's wallclock.
    pub start_epoch_ns: u64,
    pub end_epoch_ns: u64,
    /// When the grant behind this bar ends, on the same clock. Nothing sounds
    /// from then on.
    pub grant_end_epoch_ns: u64,
    pub notes: Vec<BarNote>,
}

/// The sink's own answer to a [`BarRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarAck {
    pub lease: u64,
    pub scope: u64,
    pub outcome: BarOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BarOutcome {
    Queued,
    /// None of the bar will sound. `closed` when no later bar will either.
    Refused { reason: String, closed: bool },
}

/// End one scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopRequest {
    pub scope: u64,
    pub when: StopWhen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopWhen {
    /// Play nothing after this bar. Read too late, once a later bar is
    /// sounding, it ends that bar at once. Bar 0 is before the first.
    After { bar: u32 },
    /// Withdraw everything and release the note sounding.
    Now,
}

/// What a stopped scope leaves behind. Repeating a stop repeats its receipt.
/// The receipt for [`StopWhen::Now`] means the queue is empty and no note is
/// owned, unless `uncertain`. It does not mean an earlier
/// [`StopWhen::After`] was kept, or even read: `after` and `overran` say that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopReceipt {
    pub scope: u64,
    /// The last bar allowed by the [`StopWhen::After`] stops read so far, the
    /// earliest if there were several. `None` if none was read.
    pub after: Option<u32>,
    /// The bar allowed to finish.
    pub finishing: Option<u32>,
    /// A bar later than `after`, which had already sounded when that stop was
    /// read.
    pub overran: Option<u32>,
    /// The earliest bar that did not play out: an immediate stop, the end of
    /// the grant or a lost target ended its note early or withdrew its notes.
    /// Bars withdrawn by [`StopWhen::After`] do not count.
    pub cut: Option<u32>,
    /// The note this stop released.
    pub released: Option<u8>,
    /// A note whose Note Off could not be sent because its endpoint went
    /// away. It may still be sounding.
    pub uncertain: Option<u8>,
}

/// One request, as the owner read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkRequest {
    Bar(BarRequest),
    Stop(StopRequest),
}

/// The reply to one [`SinkRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkAnswer {
    Bar(BarAck),
    Stop(Result<StopReceipt, BarError>),
}

/// What [`BarSink`] did, for its owner to carry out or report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BarEvent {
    Send { bar: u32, emission: NoteEmission },
    /// The Note On came due more than [`crate::CUE_GRACE`] ago, or its note or
    /// the grant is already over, and is dropped.
    Missed { bar: u32, note: u8 },
    /// The endpoint of the sounding note is gone. No Note Off was sent.
    OffUncertain { bar: u32, note: u8, target: EndpointPin },
}

/// Why a sink refused a request. A refused bar leaves the queue unchanged,
/// except that [`Self::Target`] and [`Self::Retargeted`] close the sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BarError {
    /// The scope was stopped, disconnected, or lost its endpoint.
    Closed,
    WrongScope(u64),
    /// No kernel clock estimate, or one looser than
    /// [`crate::clock::DIALED_IN_UNCERTAINTY`].
    UncertainClock,
    /// The bar has already started.
    Late { bar: u32 },
    /// The bar ends more than [`crate::performance::MAX_LEASE_LIFETIME`] from
    /// now, or not after it starts.
    BadSpan { bar: u32 },
    /// The grant ends before the bar starts.
    Expired { bar: u32 },
    /// The bar is not after the last one queued.
    OutOfOrder { bar: u32 },
    /// The lease is not newer than the last one queued.
    Replayed { lease: u64 },
    /// The bar starts before the last queued one ends.
    Overlap { bar: u32 },
    Full,
    Channel(u8),
    /// The note at this index is out of range, out of order, or past the bar.
    Note(usize),
    TooManyNotes(usize),
    Target(TargetError),
    /// The bar names another endpoint or channel than the first bar did.
    Retargeted { bar: u32 },
}

impl fmt::Display for BarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "this rehearsal is over at the sink"),
            Self::WrongScope(scope) => write!(f, "this sink does not serve scope {scope}"),
            Self::UncertainClock => write!(f, "the sink does not know the kernel's clock well enough"),
            Self::Late { bar } => write!(f, "bar {bar} has already started"),
            Self::BadSpan { bar } => write!(f, "bar {bar} does not end within a lease's lifetime"),
            Self::Expired { bar } => write!(f, "the grant ends before bar {bar} starts"),
            Self::OutOfOrder { bar } => write!(f, "bar {bar} is not after the last queued bar"),
            Self::Replayed { lease } => write!(f, "bar lease {lease} is not newer than the last"),
            Self::Overlap { bar } => write!(f, "bar {bar} starts before the last queued bar ends"),
            Self::Full => write!(f, "{MAX_QUEUED_BARS} bars are already queued"),
            Self::Channel(channel) => write!(f, "wire channel {channel} is not a performance channel"),
            Self::Note(index) => write!(f, "note {index} is out of range, out of order, or past the bar"),
            Self::TooManyNotes(count) => write!(f, "a bar holds at most {MAX_BAR_NOTES} notes, not {count}"),
            Self::Target(error) => error.fmt(f),
            Self::Retargeted { bar } => write!(f, "bar {bar} names another endpoint or channel than this rehearsal started on"),
        }
    }
}

impl std::error::Error for BarError {}

/// Where a rehearsal plays: fixed by its first accepted bar.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    port: String,
    endpoint: EndpointPin,
    channel: u8,
}

/// One accepted bar, on the sink's own clock.
#[derive(Debug)]
struct QueuedBar {
    bar: u32,
    end: Instant,
    /// The notes not yet started, in order.
    notes: VecDeque<DueNote>,
}

#[derive(Debug)]
struct DueNote {
    on: Instant,
    hold: Duration,
    note: u8,
    velocity: u8,
}

/// Plays one rehearsal scope. See the module docs.
#[derive(Debug)]
pub struct BarSink {
    guard: NoteGuard,
    /// Leases for the guard, one per note. Bar leases are counted apart.
    last_note: u64,
    /// The bar of the last note started.
    sounding: u32,
    bars: VecDeque<QueuedBar>,
    target: Option<Target>,
    /// The earliest the grant can end, on this clock. A later bar may bring it
    /// forward, never put it back.
    grant_end: Option<Instant>,
    last_lease: Option<u64>,
    last_bar: u32,
    /// End of the last accepted bar, on the kernel's clock and on this one.
    last_end: Option<(u64, Instant)>,
    closed: bool,
    receipt: StopReceipt,
}

impl BarSink {
    pub fn new(scope: ScopeId) -> Self {
        Self {
            guard: NoteGuard::new(scope),
            last_note: 0,
            sounding: 0,
            bars: VecDeque::new(),
            target: None,
            grant_end: None,
            last_lease: None,
            last_bar: 0,
            last_end: None,
            closed: false,
            receipt: StopReceipt {
                scope: scope.0, after: None, finishing: None, overran: None, cut: None, released: None,
                uncertain: None,
            },
        }
    }

    pub fn scope(&self) -> ScopeId {
        self.guard.scope()
    }

    /// Whether every later bar will be refused.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Take a whole bar, or refuse it whole.
    pub fn queue(
        &mut self,
        request: &BarRequest,
        ports: &[PortRoute],
        clock: Option<ClockReading>,
        now: Instant,
    ) -> Result<(), BarError> {
        let bar = request.bar;
        if ScopeId(request.scope) != self.guard.scope() {
            return Err(BarError::WrongScope(request.scope));
        }
        if self.closed {
            return Err(BarError::Closed);
        }
        let ClockReading { kernel_epoch_ns: kernel_now, uncertainty_ns } = clock
            .filter(|clock| u128::from(clock.uncertainty_ns) <= DIALED_IN_UNCERTAINTY.as_nanos())
            .ok_or(BarError::UncertainClock)?;
        if request.start_epoch_ns <= kernel_now {
            return Err(BarError::Late { bar });
        }
        // Bars are placed by the best estimate. The grant ends by the latest the
        // kernel's clock can be, so an error either way only shortens it.
        let grant_end_epoch_ns = request.grant_end_epoch_ns.saturating_sub(uncertainty_ns);
        if grant_end_epoch_ns <= request.start_epoch_ns || self.grant_end.is_some_and(|end| end <= now) {
            return Err(BarError::Expired { bar });
        }
        let length = request.end_epoch_ns.saturating_sub(request.start_epoch_ns);
        if length == 0 || Duration::from_nanos(request.end_epoch_ns - kernel_now) > MAX_LEASE_LIFETIME {
            return Err(BarError::BadSpan { bar });
        }
        if self.last_lease.is_some_and(|last| request.lease <= last) {
            return Err(BarError::Replayed { lease: request.lease });
        }
        if bar <= self.last_bar {
            return Err(BarError::OutOfOrder { bar });
        }
        if self.last_end.is_some_and(|(end, _)| request.start_epoch_ns < end) {
            return Err(BarError::Overlap { bar });
        }
        self.forget_finished(now);
        if self.bars.len() >= MAX_QUEUED_BARS {
            return Err(BarError::Full);
        }
        if !PERFORMANCE_CHANNELS.contains(&request.channel) {
            return Err(BarError::Channel(request.channel));
        }
        if request.notes.len() > MAX_BAR_NOTES {
            return Err(BarError::TooManyNotes(request.notes.len()));
        }

        // Each bar is placed by its own clock reading, and two readings may
        // disagree by their error. Notes never start before the last bar ends.
        let start = now + Duration::from_nanos(request.start_epoch_ns - kernel_now);
        let floor = self.last_end.map_or(start, |(_, end)| end);
        let mut notes = VecDeque::with_capacity(request.notes.len());
        let mut free_from = 0;
        for (index, note) in request.notes.iter().enumerate() {
            let off = note.offset_ns.checked_add(note.hold_ns).filter(|off| *off <= length);
            let Some(off) = off.filter(|_| {
                note.note <= 0x7F
                    && (1..=MAX_NOTE_VELOCITY).contains(&note.velocity)
                    && note.hold_ns > 0
                    && Duration::from_nanos(note.hold_ns) <= MAX_NOTE_HOLD
                    && note.offset_ns >= free_from
            }) else {
                return Err(BarError::Note(index));
            };
            free_from = off;
            let on = (start + Duration::from_nanos(note.offset_ns)).max(floor);
            let hold = (start + Duration::from_nanos(off)).saturating_duration_since(on);
            if hold.is_zero() {
                return Err(BarError::Overlap { bar });
            }
            notes.push_back(DueNote { on, hold, note: note.note, velocity: note.velocity });
        }

        let target = Target {
            port: request.port.clone(),
            endpoint: EndpointPin {
                device: request.device.clone(),
                address: request.address.clone(),
                generation: request.generation,
            },
            channel: request.channel,
        };
        let resolved = if self.target.as_ref().is_some_and(|held| *held != target) {
            Err(BarError::Retargeted { bar })
        } else {
            resolve_target(&on_port(ports, &target.port), &target.endpoint).map(|_| ()).map_err(BarError::Target)
        };
        if let Err(error) = resolved {
            // The sounding note keeps its deadline; `advance` settles it.
            self.closed = true;
            self.withdraw();
            return Err(error);
        }

        let end = start + Duration::from_nanos(length);
        let grant_end = now + Duration::from_nanos(grant_end_epoch_ns - kernel_now);
        self.grant_end = Some(self.grant_end.map_or(grant_end, |held| held.min(grant_end)));
        self.target = Some(target);
        self.last_lease = Some(request.lease);
        self.last_bar = bar;
        self.last_end = Some((request.end_epoch_ns, end));
        self.bars.push_back(QueuedBar { bar, end, notes });
        Ok(())
    }

    /// Everything the owner has for the sink at `now`: the requests waiting, in
    /// order, and whatever is due. A stop anywhere among them goes before any
    /// note that is due and before the bars ahead of it: a bar it would let
    /// finish has already started, so none of those can still play. Answers
    /// match `requests` one for one.
    pub fn serve(
        &mut self,
        requests: &[SinkRequest],
        ports: &[PortRoute],
        clock: Option<ClockReading>,
        now: Instant,
    ) -> (Vec<SinkAnswer>, Vec<BarEvent>) {
        // Before the stop, which may only claim a release it can deliver.
        let mut events = self.check_target(ports, now);
        let scope = self.scope().0;
        let stops = || requests.iter().filter_map(move |request| match request {
            SinkRequest::Stop(stop) if stop.scope == scope => Some(stop.when),
            _ => None,
        });
        // The later-bar stops first: only they can tell what overran.
        for when in stops().filter(|when| *when != StopWhen::Now) {
            events.extend(self.end(when, now));
        }
        if stops().any(|when| when == StopWhen::Now) {
            events.extend(self.end(StopWhen::Now, now));
        }
        events.extend(self.advance(ports, now));
        let answers = requests.iter().map(|request| match request {
            SinkRequest::Bar(request) => {
                let outcome = match self.queue(request, ports, clock, now) {
                    Ok(()) => BarOutcome::Queued,
                    Err(e) => BarOutcome::Refused { reason: e.to_string(), closed: self.closed },
                };
                SinkAnswer::Bar(BarAck { lease: request.lease, scope: request.scope, outcome })
            }
            SinkRequest::Stop(request) => SinkAnswer::Stop(self.stop(*request, now).map(|(receipt, stopped)| {
                events.extend(stopped);
                receipt
            })),
        }).collect();
        (answers, events)
    }

    /// Everything due by `now`, in order. At one instant a note's end comes
    /// before another's start. Once `now` has reached the end of the grant no
    /// note starts, not even one due before it: the sounding note ends, and
    /// the sink closes. If the
    /// pinned endpoint is gone from `ports`, send nothing, report the sounding
    /// note, and close. If it is still there beside another match, release the
    /// note on it and close.
    pub fn advance(&mut self, ports: &[PortRoute], now: Instant) -> Vec<BarEvent> {
        let mut events = self.check_target(ports, now);
        let Some(target) = self.target.clone().filter(|_| !self.is_idle()) else { return events };
        if let Some(end) = self.grant_end.filter(|end| *end <= now) {
            events.extend(self.end_grant(end));
            return events;
        }
        let routes = on_port(ports, &target.port);
        loop {
            let off = self.guard.active().map(|active| active.off_by);
            let on = self.next_on();
            let Some(due) = off.into_iter().chain(on).min().filter(|due| *due <= now) else { break };
            if off == Some(due) {
                if let Some(emission) = self.guard.advance(now) {
                    events.push(BarEvent::Send { bar: self.sounding, emission });
                }
            } else {
                events.extend(self.start_next(&routes, &target, now));
            }
        }
        self.forget_finished(now);
        events
    }

    /// The grant ended at `end`: end the sounding note, there or at its own
    /// earlier deadline, and report the notes that should have started by then.
    fn end_grant(&mut self, end: Instant) -> Vec<BarEvent> {
        let missed: Vec<_> = self.bars.iter()
            .flat_map(|queued| queued.notes.iter().map(move |note| (queued.bar, note)))
            .filter(|(_, note)| note.on < end)
            .map(|(bar, note)| BarEvent::Missed { bar, note: note.note })
            .collect();
        let mut events: Vec<_> = self.guard.advance(end).into_iter()
            .map(|emission| BarEvent::Send { bar: self.sounding, emission }).collect();
        events.extend(self.disconnect(end));
        events.extend(missed);
        events
    }

    /// Closed with nothing left to play or release.
    fn is_idle(&self) -> bool {
        self.closed && self.bars.is_empty() && self.guard.active().is_none()
    }

    /// Close if the pinned endpoint is gone or no longer the only match.
    fn check_target(&mut self, ports: &[PortRoute], now: Instant) -> Vec<BarEvent> {
        let Some(target) = self.target.clone().filter(|_| !self.is_idle()) else { return Vec::new() };
        let routes = on_port(ports, &target.port);
        if resolve_target(&routes, &target.endpoint).is_ok() {
            return Vec::new();
        }
        if routes.iter().any(|route| route.pin() == target.endpoint) {
            return self.disconnect(now);
        }
        self.close();
        let Some(unsent) = self.guard.stop(now) else { return Vec::new() };
        let note = pitch(unsent.message);
        self.receipt.uncertain = Some(note);
        vec![BarEvent::OffUncertain { bar: self.sounding, note, target: target.endpoint }]
    }

    /// Take no more bars and withdraw every note not started.
    fn close(&mut self) {
        self.closed = true;
        self.withdraw();
        self.grant_end = None;
        self.receipt.finishing = None;
    }

    /// Drop the bars queued, and note the first with something left to play.
    fn withdraw(&mut self) {
        let unplayed = self.bars.iter().find(|queued| !queued.notes.is_empty()).map(|queued| queued.bar);
        self.receipt.cut = self.receipt.cut.or(unplayed);
        self.bars.clear();
    }

    /// Start or drop the next note.
    fn start_next(&mut self, routes: &[EndpointRoute], target: &Target, now: Instant) -> Option<BarEvent> {
        let queued = self.bars.iter_mut().find(|queued| !queued.notes.is_empty())?;
        let bar = queued.bar;
        let DueNote { on, hold, note, velocity } = queued.notes.pop_front()?;
        let missed = BarEvent::Missed { bar, note };
        if !should_fire_at(on, true, now) || on + hold <= now {
            return Some(missed);
        }
        self.last_note += 1;
        // Started at its due time, so its Note Off stays on the grid.
        let lease = NoteLease::new(
            LeaseId(self.last_note), self.guard.scope(), target.endpoint.clone(), target.channel, note, velocity,
            on, on + hold, hold,
        );
        match self.guard.start(lease, routes, on) {
            Ok(emission) => {
                self.sounding = bar;
                Some(BarEvent::Send { bar, emission })
            }
            Err(_) => Some(missed),
        }
    }

    fn next_on(&self) -> Option<Instant> {
        self.bars.iter().find_map(|queued| queued.notes.front()).map(|note| note.on)
    }

    fn forget_finished(&mut self, now: Instant) {
        self.bars.retain(|queued| !queued.notes.is_empty() || now < queued.end);
    }

    /// End the sounding note now, or at its deadline if that has passed.
    fn release(&mut self, now: Instant) -> Option<BarEvent> {
        let emission = match self.guard.advance(now) {
            Some(emission) => emission,
            None => self.guard.stop(now)?,
        };
        self.receipt.released = Some(pitch(emission.message));
        Some(BarEvent::Send { bar: self.sounding, emission })
    }

    /// End this scope.
    pub fn stop(&mut self, request: StopRequest, now: Instant) -> Result<(StopReceipt, Vec<BarEvent>), BarError> {
        if ScopeId(request.scope) != self.guard.scope() {
            return Err(BarError::WrongScope(request.scope));
        }
        let events = self.end(request.when, now);
        Ok((self.receipt, events))
    }

    fn end(&mut self, when: StopWhen, now: Instant) -> Vec<BarEvent> {
        let StopWhen::After { bar: last } = when else {
            return self.disconnect(now);
        };
        let last = self.receipt.after.map_or(last, |earlier| earlier.min(last));
        self.receipt.after = Some(last);
        self.forget_finished(now);
        self.bars.retain(|queued| queued.bar <= last);
        if !self.closed {
            self.closed = true;
            self.receipt.finishing = self.bars.back().map(|queued| queued.bar);
        }
        if self.sounding <= last {
            return Vec::new();
        }
        self.receipt.overran = Some(self.sounding);
        self.release(now).into_iter().collect()
    }

    /// The kernel is gone: [`StopWhen::Now`] with nobody to answer.
    pub fn disconnect(&mut self, now: Instant) -> Vec<BarEvent> {
        if self.guard.active().is_some_and(|active| now < active.off_by) {
            self.receipt.cut = self.receipt.cut.or(Some(self.sounding));
        }
        self.close();
        self.release(now).into_iter().collect()
    }

    /// The next instant [`Self::advance`] has work.
    pub fn next_deadline(&self) -> Option<Instant> {
        let off = self.guard.active().map(|active| active.off_by);
        // The end of the grant matters only while there is something to end.
        let note = off.into_iter().chain(self.next_on()).min()?;
        Some(self.grant_end.map_or(note, |end| end.min(note)))
    }
}

/// The routes matched by the port named `port`.
fn on_port(ports: &[PortRoute], port: &str) -> Vec<EndpointRoute> {
    ports.iter().filter(|route| route.port == port).map(|route| route.route.clone()).collect()
}

fn pitch(message: NoteMessage) -> u8 {
    match message {
        NoteMessage::On(on) => on.note(),
        NoteMessage::Off(off) => off.note(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CUE_GRACE;

    const EPOCH: u64 = 1_800_000_000_000_000_000;
    const MS: u64 = 1_000_000;
    /// One bar in these tests: 2 s.
    const BAR: u64 = 2_000;
    const PORT: &str = "JD-Xi MIDI 1";

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn port(name: &str, address: &str, generation: u64) -> PortRoute {
        PortRoute {
            port: name.into(),
            route: EndpointRoute { device: "jd-xi".into(), address: address.into(), generation },
        }
    }

    fn ports() -> Vec<PortRoute> {
        vec![port(PORT, "test:1", 7)]
    }

    /// The kernel's clock `ms` after `base`, read exactly.
    fn clock(ms: u64) -> Option<ClockReading> {
        Some(ClockReading { kernel_epoch_ns: EPOCH + ms * MS, uncertainty_ns: 0 })
    }

    fn note(offset: u64, hold: u64, note: u8) -> BarNote {
        BarNote { offset_ns: offset * MS, hold_ns: hold * MS, note, velocity: 80 }
    }

    /// Bar `bar` on its own lease; bar 1 starts one second after `base`.
    fn bar(bar: u32, notes: &[BarNote]) -> BarRequest {
        let start = EPOCH + (1_000 + (bar as u64 - 1) * BAR) * MS;
        BarRequest {
            lease: bar as u64, scope: 1,
            device: "jd-xi".into(), port: PORT.into(), address: "test:1".into(), generation: 7,
            channel: 2, bar,
            start_epoch_ns: start, end_epoch_ns: start + BAR * MS,
            grant_end_epoch_ns: EPOCH + 3_600_000 * MS,
            notes: notes.to_vec(),
        }
    }

    /// Two back-to-back repeats of one pitch, then another pitch after a gap.
    fn line() -> [BarNote; 3] {
        [note(0, 500, 45), note(500, 500, 45), note(1_500, 500, 48)]
    }

    fn stop(when: StopWhen) -> StopRequest {
        StopRequest { scope: 1, when }
    }

    fn receipt(finishing: Option<u32>, released: Option<u8>, uncertain: Option<u8>) -> StopReceipt {
        StopReceipt { scope: 1, after: None, finishing, overran: None, cut: None, released, uncertain }
    }

    /// The same, from a sink that has read a stop after bar `last`.
    fn receipt_after(last: u32, finishing: Option<u32>, released: Option<u8>) -> StopReceipt {
        StopReceipt { after: Some(last), ..receipt(finishing, released, None) }
    }

    const ON_45: [u8; 3] = [0x92, 45, 80];
    const OFF_45: [u8; 3] = [0x82, 45, 0];
    const ON_48: [u8; 3] = [0x92, 48, 80];
    const OFF_48: [u8; 3] = [0x82, 48, 0];

    /// Each sent message as `(ms since base, bytes)`.
    fn sent(base: Instant, events: &[BarEvent]) -> Vec<(u64, [u8; 3])> {
        events.iter().map(|event| match event {
            BarEvent::Send { emission, .. } => {
                assert_eq!((emission.target.address.as_str(), emission.target.generation), ("test:1", 7));
                ((emission.at - base).as_millis() as u64, emission.message.bytes())
            }
            other => panic!("not a message: {other:?}"),
        }).collect()
    }

    /// Advance at each deadline until `until` or the sink has nothing left.
    fn play(sink: &mut BarSink, base: Instant, until: u64) -> Vec<(u64, [u8; 3])> {
        let mut events = Vec::new();
        for _ in 0..1_000 {
            let Some(due) = sink.next_deadline().filter(|due| *due <= at(base, until)) else {
                return sent(base, &events);
            };
            events.extend(sink.advance(&ports(), due));
        }
        panic!("the sink never runs out of deadlines");
    }

    /// Bars 1 and 2 of [`line`], queued before bar 1 starts.
    fn two_bars(base: Instant) -> BarSink {
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&bar(1, &line()), &ports(), clock(0), base).unwrap();
        sink.queue(&bar(2, &line()), &ports(), clock(0), base).unwrap();
        sink
    }

    #[test]
    fn a_bar_round_trips_and_refuses_unknown_fields() {
        let request = bar(1, &line());
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<BarRequest>(&json).unwrap(), request);
        assert!(serde_json::from_str::<BarRequest>(&json.replacen('{', r#"{"program":3,"#, 1)).is_err());
        let json = r#"{"scope":1,"when":{"after":{"bar":3}}}"#;
        assert_eq!(serde_json::to_string(&stop(StopWhen::After { bar: 3 })).unwrap(), json);
        let ack = BarAck { lease: 1, scope: 1, outcome: BarOutcome::Refused { reason: "no".into(), closed: true } };
        let json = r#"{"lease":1,"scope":1,"outcome":{"kind":"refused","reason":"no","closed":true}}"#;
        assert_eq!(serde_json::to_string(&ack).unwrap(), json);
        assert!(serde_json::from_str::<BarAck>("{}").is_err());
    }

    #[test]
    fn queued_bars_play_on_the_grid_and_every_note_ends_before_the_next() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        assert_eq!(sink.next_deadline(), Some(at(base, 1_000)));
        assert_eq!(play(&mut sink, base, 60_000), [
            (1_000, ON_45), (1_500, OFF_45), (1_500, ON_45), (2_000, OFF_45), (2_500, ON_48), (3_000, OFF_48),
            (3_000, ON_45), (3_500, OFF_45), (3_500, ON_45), (4_000, OFF_45), (4_500, ON_48), (5_000, OFF_48),
        ]);
        assert!(!sink.is_closed(), "a later bar may still come");
    }

    #[test]
    fn a_bar_of_rest_is_queued_and_sends_nothing() {
        let base = Instant::now();
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&bar(1, &[]), &ports(), clock(0), base).unwrap();
        assert!(play(&mut sink, base, 60_000).is_empty());
        sink.queue(&bar(2, &line()), &ports(), clock(2_500), at(base, 2_500)).unwrap();
        assert_eq!(play(&mut sink, base, 60_000).len(), 6);
    }

    /// Each refusal leaves the bar already queued to play as it was.
    #[test]
    fn a_bar_out_of_turn_is_refused_whole() {
        let base = Instant::now();
        let first = bar(1, &line());
        let changed = |change: fn(&mut BarRequest)| {
            let mut request = bar(2, &line());
            change(&mut request);
            request
        };
        let loose = Some(ClockReading { kernel_epoch_ns: EPOCH, uncertainty_ns: 26 * MS });
        let cases = [
            (changed(|r| r.scope = 2), clock(0), BarError::WrongScope(2)),
            (changed(|_| ()), None, BarError::UncertainClock),
            (changed(|_| ()), loose, BarError::UncertainClock),
            (changed(|r| r.start_epoch_ns = EPOCH), clock(0), BarError::Late { bar: 2 }),
            (changed(|r| r.end_epoch_ns = EPOCH + 5_001 * MS), clock(0), BarError::BadSpan { bar: 2 }),
            (changed(|r| r.end_epoch_ns = r.start_epoch_ns), clock(0), BarError::BadSpan { bar: 2 }),
            (changed(|r| r.lease = 1), clock(0), BarError::Replayed { lease: 1 }),
            (changed(|r| r.start_epoch_ns -= MS), clock(0), BarError::Overlap { bar: 2 }),
        ];
        for (request, clock_now, error) in cases {
            let mut sink = BarSink::new(ScopeId(1));
            sink.queue(&first, &ports(), clock(0), base).unwrap();
            assert_eq!(sink.queue(&request, &ports(), clock_now, base), Err(error));
            assert_eq!(play(&mut sink, base, 60_000).len(), 6, "the first bar still plays");
        }
    }

    #[test]
    fn a_third_bar_waits_for_the_first_to_end() {
        let base = Instant::now();
        let short = |n: u32| {
            let mut request = bar(n, &[note(0, 100, 45)]);
            request.start_epoch_ns = EPOCH + n as u64 * 500 * MS;
            request.end_epoch_ns = request.start_epoch_ns + 500 * MS;
            request
        };
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&short(1), &ports(), clock(0), base).unwrap();
        sink.queue(&short(2), &ports(), clock(0), base).unwrap();
        assert_eq!(sink.queue(&short(3), &ports(), clock(0), base), Err(BarError::Full));
        assert_eq!(play(&mut sink, base, 1_000).len(), 3);
        sink.queue(&short(3), &ports(), clock(1_000), at(base, 1_000)).unwrap();
        assert_eq!(play(&mut sink, base, 60_000).len(), 3);
    }

    #[test]
    fn a_bar_with_one_bad_note_or_channel_is_refused_whole() {
        let base = Instant::now();
        let good = note(0, 500, 45);
        let loud = BarNote { velocity: 97, ..note(500, 500, 45) };
        let silent = BarNote { velocity: 0, ..loud };
        for bad in [
            note(500, 500, 128), loud, silent,
            note(500, 0, 45), note(500, 2_001, 45),
            note(499, 100, 48), // starts while the first sounds
            note(1_900, 101, 45), // sounds past the bar
        ] {
            let mut sink = BarSink::new(ScopeId(1));
            assert_eq!(sink.queue(&bar(1, &[good, bad]), &ports(), clock(0), base), Err(BarError::Note(1)), "{bad:?}");
            assert_eq!(sink.next_deadline(), None);
        }
        let mut sink = BarSink::new(ScopeId(1));
        let crowd: Vec<_> = (0..65).map(|n| note(n * 10, 5, 45)).collect();
        assert_eq!(sink.queue(&bar(1, &crowd), &ports(), clock(0), base), Err(BarError::TooManyNotes(65)));
        let mut elsewhere = bar(1, &line());
        elsewhere.channel = 3;
        assert_eq!(sink.queue(&elsewhere, &ports(), clock(0), base), Err(BarError::Channel(3)));
        sink.queue(&bar(1, &line()), &ports(), clock(0), base).expect("a refusal does not use up the lease");
    }

    /// The owner's timer wakes late, inside bar 1's last note.
    #[test]
    fn a_stalled_sink_ends_its_note_drops_what_it_missed_and_rejoins_the_grid() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        assert_eq!(sent(base, &sink.advance(&ports(), at(base, 1_000))), [(1_000, ON_45)]);
        let late = at(base, 2_700);
        let events = sink.advance(&ports(), late);
        assert_eq!(sent(base, &events[..1]), [(1_500, OFF_45)], "{events:?}");
        assert_eq!(events[1..], [BarEvent::Missed { bar: 1, note: 45 }, BarEvent::Missed { bar: 1, note: 48 }]);
        assert_eq!(play(&mut sink, base, 60_000).first(), Some(&(3_000, ON_45)), "bar 2 starts where it always did");
    }

    #[test]
    fn a_note_on_within_the_grace_still_ends_on_the_grid() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        let events = sink.advance(&ports(), at(base, 1_000) + CUE_GRACE);
        assert_eq!(sent(base, &events), [(1_000, ON_45)]);
        assert_eq!(sink.next_deadline(), Some(at(base, 1_500)));
    }

    #[test]
    fn a_stop_at_the_next_bar_finishes_this_one() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        let before = play(&mut sink, base, 1_200);
        assert_eq!(before, [(1_000, ON_45)]);
        let (stopped, events) = sink.stop(stop(StopWhen::After { bar: 1 }), at(base, 1_200)).unwrap();
        assert_eq!((stopped, events), (receipt_after(1, Some(1), None), vec![]));
        assert!(sink.is_closed());
        assert_eq!(sink.queue(&bar(3, &line()), &ports(), clock(1_200), at(base, 1_200)), Err(BarError::Closed));
        assert_eq!(play(&mut sink, base, 60_000), [(1_500, OFF_45), (1_500, ON_45), (2_000, OFF_45), (2_500, ON_48), (3_000, OFF_48)]);
    }

    #[test]
    fn a_stop_at_the_next_bar_before_any_bar_plays_nothing() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        let (stopped, events) = sink.stop(stop(StopWhen::After { bar: 0 }), at(base, 500)).unwrap();
        assert_eq!((stopped, events), (receipt_after(0, None, None), vec![]));
        assert_eq!(sink.next_deadline(), None);
    }

    #[test]
    fn a_stop_now_releases_the_note_once_and_repeats_its_receipt() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        play(&mut sink, base, 1_200);
        assert_eq!(
            sink.stop(StopRequest { scope: 2, when: StopWhen::Now }, at(base, 1_200)),
            Err(BarError::WrongScope(2))
        );
        let (stopped, events) = sink.stop(stop(StopWhen::Now), at(base, 1_200)).unwrap();
        assert_eq!(stopped, StopReceipt { cut: Some(1), ..receipt(None, Some(45), None) });
        assert_eq!(sent(base, &events), [(1_200, OFF_45)]);
        assert_eq!(sink.stop(stop(StopWhen::Now), at(base, 1_300)).unwrap(), (stopped, vec![]));
        assert_eq!((sink.next_deadline(), sink.is_closed()), (None, true));
    }

    #[test]
    fn a_stop_now_overrides_a_stop_at_the_next_bar() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        play(&mut sink, base, 1_200);
        sink.stop(stop(StopWhen::After { bar: 1 }), at(base, 1_200)).unwrap();
        let (stopped, events) = sink.stop(stop(StopWhen::Now), at(base, 1_300)).unwrap();
        assert_eq!(stopped, StopReceipt { cut: Some(1), ..receipt_after(1, None, Some(45)) });
        assert_eq!(sent(base, &events), [(1_300, OFF_45)]);
        assert_eq!(sink.next_deadline(), None);
    }

    #[test]
    fn losing_the_kernel_releases_the_note_and_closes() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        play(&mut sink, base, 1_200);
        assert_eq!(sent(base, &sink.disconnect(at(base, 1_200))), [(1_200, OFF_45)]);
        assert_eq!((sink.next_deadline(), sink.is_closed()), (None, true));
        assert!(sink.disconnect(at(base, 1_300)).is_empty());
    }

    /// A new generation is another instrument as far as the pin knows, so it
    /// gets no bytes, and the old one coming back changes nothing.
    #[test]
    fn a_lost_endpoint_gets_no_bytes_and_its_note_is_reported() {
        for gone in [vec![port(PORT, "test:1", 8)], vec![]] {
            let base = Instant::now();
            let mut sink = two_bars(base);
            play(&mut sink, base, 1_200);
            let events = sink.advance(&gone, at(base, 1_200));
            let target = ports()[0].route.pin();
            assert_eq!(events, [BarEvent::OffUncertain { bar: 1, note: 45, target }]);
            assert_eq!((sink.next_deadline(), sink.is_closed()), (None, true));
            assert!(sink.advance(&ports(), at(base, 1_500)).is_empty());
            assert_eq!(sink.queue(&bar(3, &line()), &ports(), clock(1_500), at(base, 1_500)), Err(BarError::Closed));
            let (stopped, events) = sink.stop(stop(StopWhen::Now), at(base, 1_600)).unwrap();
            assert_eq!((stopped, events), (StopReceipt { cut: Some(1), ..receipt(None, None, Some(45)) }, vec![]));
        }
    }

    /// A second matching instrument makes the target ambiguous, but the owned
    /// note's own endpoint is still there to be told.
    #[test]
    fn an_ambiguous_endpoint_releases_the_note_and_closes() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        play(&mut sink, base, 1_200);
        let both = [port(PORT, "test:9", 3), port(PORT, "test:1", 7)];
        assert_eq!(sent(base, &sink.advance(&both, at(base, 1_200))), [(1_200, OFF_45)]);
        assert_eq!((sink.next_deadline(), sink.is_closed()), (None, true));
        let (stopped, events) = sink.stop(stop(StopWhen::Now), at(base, 1_300)).unwrap();
        assert_eq!((stopped, events), (StopReceipt { cut: Some(1), ..receipt(None, Some(45), None) }, vec![]));
    }

    /// The bar arrives before the owner has reported the change of ports.
    #[test]
    fn a_bar_for_another_generation_never_rebinds_the_sink() {
        for generation in [7, 8] {
            let base = Instant::now();
            let mut sink = two_bars(base);
            play(&mut sink, base, 3_100);
            let replugged = [port(PORT, "test:1", 8)];
            let mut request = bar(3, &line());
            request.generation = generation;
            assert!(sink.queue(&request, &replugged, clock(3_100), at(base, 3_100)).is_err());
            assert!(sink.is_closed());
            let events = sink.advance(&replugged, at(base, 3_100));
            assert!(matches!(events[..], [BarEvent::OffUncertain { bar: 2, note: 45, .. }]), "{events:?}");
            assert_eq!(sink.queue(&bar(4, &line()), &ports(), clock(3_200), at(base, 3_200)), Err(BarError::Closed));
        }
    }

    /// `bar(n, line())` under a grant that ends `end` ms after `base`.
    fn granted_until(n: u32, end: u64) -> BarRequest {
        BarRequest { grant_end_epoch_ns: EPOCH + end * MS, ..bar(n, &line()) }
    }

    /// Inside a note, and as one note ends and the next is due.
    #[test]
    fn the_end_of_the_grant_releases_the_note_and_closes() {
        for end in [1_200, 1_500] {
            for late in [0, 700] {
                let base = Instant::now();
                let mut sink = BarSink::new(ScopeId(1));
                sink.queue(&granted_until(1, end), &ports(), clock(0), base).unwrap();
                assert_eq!(sent(base, &sink.advance(&ports(), at(base, 1_000))), [(1_000, ON_45)]);
                assert_eq!(sink.next_deadline(), Some(at(base, end)));
                assert_eq!(sent(base, &sink.advance(&ports(), at(base, end + late))), [(end, OFF_45)], "{end} + {late}");
                assert_eq!((sink.next_deadline(), sink.is_closed()), (None, true));
            }
        }
    }

    /// The owner's timer wakes late but within the grace: the note due at
    /// 1000 or 1500 ms is already past the grant and must not start.
    #[test]
    fn a_sink_waking_after_the_grant_starts_nothing_and_ends_its_note() {
        for (end, played, wake, expected) in [
            (1_050, 0, 1_050, vec![]),
            (1_050, 0, 1_090, vec![]),
            (1_550, 1, 1_550, vec![(1_500, OFF_45)]),
            (1_550, 1, 1_590, vec![(1_500, OFF_45)]),
            // The note sounding outlasts the grant.
            (1_450, 1, 1_590, vec![(1_450, OFF_45)]),
        ] {
            let base = Instant::now();
            let mut sink = BarSink::new(ScopeId(1));
            sink.queue(&granted_until(1, end), &ports(), clock(0), base).unwrap();
            assert_eq!(play(&mut sink, base, if played == 0 { 900 } else { 1_400 }).len(), played);
            let mut events = sink.advance(&ports(), at(base, wake));
            events.retain(|event| !matches!(event, BarEvent::Missed { .. }));
            assert_eq!(sent(base, &events), expected, "grant to {end}, awake at {wake}");
            assert_eq!((sink.next_deadline(), sink.is_closed()), (None, true));
        }
    }

    /// The reading may be wrong by its uncertainty either way. The bar moves
    /// with the error; the note is over by the true end at 1200 ms every time.
    #[test]
    fn the_grant_never_ends_late_at_either_extreme_of_the_clock() {
        for (error, uncertainty, on, off) in [
            (-25_i64, 25, 1_025, 1_200), (0, 25, 1_000, 1_175), (25, 25, 975, 1_150), (0, 0, 1_000, 1_200),
        ] {
            let base = Instant::now();
            let mut sink = BarSink::new(ScopeId(1));
            let reading = ClockReading {
                kernel_epoch_ns: EPOCH.checked_add_signed(error * MS as i64).unwrap(),
                uncertainty_ns: uncertainty * MS,
            };
            sink.queue(&granted_until(1, 1_200), &ports(), Some(reading), base).unwrap();
            assert_eq!(play(&mut sink, base, 60_000), [(on, ON_45), (off, OFF_45)], "{error} within {uncertainty}");
        }
    }

    #[test]
    fn a_later_bar_never_extends_the_grant() {
        let base = Instant::now();
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&granted_until(1, 3_200), &ports(), clock(0), base).unwrap();
        sink.queue(&bar(2, &line()), &ports(), clock(0), base).unwrap();
        assert_eq!(play(&mut sink, base, 60_000)[6..], [(3_000, ON_45), (3_200, OFF_45)]);
        assert!(sink.is_closed());
    }

    #[test]
    fn a_bar_that_starts_after_the_grant_is_refused() {
        let base = Instant::now();
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&granted_until(1, 3_000), &ports(), clock(0), base).unwrap();
        assert_eq!(sink.queue(&granted_until(2, 3_000), &ports(), clock(0), base), Err(BarError::Expired { bar: 2 }));
        assert_eq!(play(&mut sink, base, 60_000).len(), 6, "the bar inside the grant plays whole");
    }

    /// Bar 1's last note ends and bar 2's first is due as the sink reads.
    #[test]
    fn an_immediate_stop_goes_before_everything_waiting_with_it() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        play(&mut sink, base, 2_900);
        let requests = [
            SinkRequest::Bar(bar(3, &line())),
            SinkRequest::Stop(stop(StopWhen::After { bar: 2 })),
            SinkRequest::Stop(stop(StopWhen::Now)),
        ];
        let (answers, events) = sink.serve(&requests, &ports(), clock(3_000), at(base, 3_000));
        assert_eq!(sent(base, &events), [(3_000, OFF_48)]);
        let stopped = SinkAnswer::Stop(Ok(StopReceipt { cut: Some(2), ..receipt_after(2, None, Some(48)) }));
        let refused = BarOutcome::Refused { reason: BarError::Closed.to_string(), closed: true };
        assert_eq!(answers, [
            SinkAnswer::Bar(BarAck { lease: 3, scope: 1, outcome: refused }), stopped.clone(), stopped,
        ]);
    }

    /// Asked to end after bar 1, and read inside bar 2's first note, exactly
    /// at its start, or once bar 2 is over.
    #[test]
    fn a_stop_read_after_its_last_bar_ends_the_next_and_says_so() {
        for (read, before, sent_now, overran, released) in [
            (3_200, 7, vec![(3_200, OFF_45)], Some(2), Some(45)),
            (3_000, 5, vec![(3_000, OFF_48)], None, None),
            (5_100, 12, vec![], Some(2), None),
        ] {
            let base = Instant::now();
            let mut sink = two_bars(base);
            assert_eq!(play(&mut sink, base, read - 1).len(), before);
            let requests = [SinkRequest::Stop(stop(StopWhen::After { bar: 1 }))];
            let (answers, events) = sink.serve(&requests, &ports(), clock(read), at(base, read));
            assert_eq!(sent(base, &events), sent_now, "read at {read}");
            let expected = StopReceipt { overran, ..receipt_after(1, None, released) };
            assert_eq!(answers, [SinkAnswer::Stop(Ok(expected))], "read at {read}");
            assert_eq!((sink.next_deadline(), sink.is_closed()), (None, true));
        }
    }

    /// The stop to keep, the note that broke it, and the halt that follows are
    /// all read at once. The halt must not hide the overrun.
    #[test]
    fn a_halt_read_with_a_late_stop_still_reports_the_overrun() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        play(&mut sink, base, 3_100);
        let requests = [StopWhen::Now, StopWhen::After { bar: 1 }].map(|when| SinkRequest::Stop(stop(when)));
        let (answers, events) = sink.serve(&requests, &ports(), clock(3_200), at(base, 3_200));
        assert_eq!(sent(base, &events), [(3_200, OFF_45)]);
        let expected = SinkAnswer::Stop(Ok(StopReceipt { overran: Some(2), ..receipt_after(1, None, Some(45)) }));
        assert_eq!(answers, [expected.clone(), expected]);
    }

    /// Inside the first note, in the gap before the last one, inside that, and
    /// exactly as it ends.
    #[test]
    fn a_stop_now_says_which_bar_it_cut() {
        for (read, released, cut) in [
            (1_200, Some(45), Some(1)), (2_200, None, Some(1)), (2_999, Some(48), Some(1)), (3_000, Some(48), None),
        ] {
            let base = Instant::now();
            let mut sink = BarSink::new(ScopeId(1));
            sink.queue(&bar(1, &line()), &ports(), clock(0), base).unwrap();
            play(&mut sink, base, read - 1);
            let (stopped, _) = sink.stop(stop(StopWhen::Now), at(base, read)).unwrap();
            assert_eq!(stopped, StopReceipt { cut, ..receipt(None, released, None) }, "read at {read}");
        }
    }

    #[test]
    fn a_later_stop_never_lets_more_bars_play() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        for (asked, kept) in [(2, 2), (1, 1), (2, 1)] {
            let (stopped, _) = sink.stop(stop(StopWhen::After { bar: asked }), at(base, 500)).unwrap();
            assert_eq!(stopped.after, Some(kept), "asked for {asked}");
        }
        assert_eq!(play(&mut sink, base, 60_000).len(), 6, "bar 1 only");
    }

    /// The notes at 1000 and 1500 ms should have started, the one at 2500 not.
    #[test]
    fn notes_lost_to_the_end_of_the_grant_are_reported() {
        let base = Instant::now();
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&granted_until(1, 1_550), &ports(), clock(0), base).unwrap();
        let missed = BarEvent::Missed { bar: 1, note: 45 };
        assert_eq!(sink.advance(&ports(), at(base, 2_600)), [missed.clone(), missed]);
    }

    /// A stop names bars by number, so the numbers have to mean the order.
    #[test]
    fn bars_are_queued_in_the_order_of_their_numbers() {
        let base = Instant::now();
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&bar(1, &line()), &ports(), clock(0), base).unwrap();
        let again = BarRequest { bar: 1, ..bar(2, &line()) };
        assert_eq!(sink.queue(&again, &ports(), clock(0), base), Err(BarError::OutOfOrder { bar: 1 }));
    }

    #[test]
    fn a_stop_for_another_scope_stops_nothing() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        let other = SinkRequest::Stop(StopRequest { scope: 2, when: StopWhen::Now });
        let (answers, events) = sink.serve(&[other], &ports(), clock(1_000), at(base, 1_000));
        assert_eq!(sent(base, &events), [(1_000, ON_45)]);
        assert_eq!(answers, [SinkAnswer::Stop(Err(BarError::WrongScope(2)))]);
    }

    /// The stop and the unplugging are seen together, so no release is claimed.
    #[test]
    fn a_stop_read_with_a_lost_endpoint_reports_the_note_uncertain() {
        let base = Instant::now();
        let mut sink = two_bars(base);
        play(&mut sink, base, 1_200);
        let (answers, events) = sink.serve(&[SinkRequest::Stop(stop(StopWhen::Now))], &[], clock(1_200), at(base, 1_200));
        assert!(matches!(events[..], [BarEvent::OffUncertain { bar: 1, note: 45, .. }]), "{events:?}");
        let expected = StopReceipt { cut: Some(1), ..receipt(None, None, Some(45)) };
        assert_eq!(answers, [SinkAnswer::Stop(Ok(expected))]);
    }

    /// Channel 10 is a performance channel, but not the one this rehearsal
    /// started on. The note already sounding keeps its deadline.
    #[test]
    fn a_bar_for_another_channel_is_refused_and_closes_the_sink() {
        let base = Instant::now();
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&bar(1, &line()), &ports(), clock(0), base).unwrap();
        play(&mut sink, base, 1_200);
        let mut drums = bar(2, &line());
        drums.channel = 9;
        assert_eq!(sink.queue(&drums, &ports(), clock(1_200), at(base, 1_200)), Err(BarError::Retargeted { bar: 2 }));
        assert!(sink.is_closed());
        assert_eq!(play(&mut sink, base, 60_000), [(1_500, OFF_45)]);
    }

    /// The second reading puts the kernel 10 ms further on than the first did.
    #[test]
    fn a_clock_correction_between_bars_never_overlaps_their_notes() {
        let base = Instant::now();
        let mut sink = BarSink::new(ScopeId(1));
        sink.queue(&bar(1, &line()), &ports(), clock(0), base).unwrap();
        let mut events = play(&mut sink, base, 2_600);
        sink.queue(&bar(2, &line()), &ports(), clock(2_610), at(base, 2_600)).unwrap();
        events.extend(play(&mut sink, base, 60_000));
        assert_eq!(events[5..8], [(3_000, OFF_48), (3_000, ON_45), (3_490, OFF_45)]);
        assert_eq!(events.len(), 12);
    }

    #[test]
    fn a_bar_reaches_only_the_named_port_of_the_one_device() {
        let base = Instant::now();
        let queue = |ports: &[PortRoute]| BarSink::new(ScopeId(1)).queue(&bar(1, &line()), ports, clock(0), base);
        let second_port = port("JD-Xi MIDI 2", "test:2", 7);
        assert_eq!(queue(&[second_port.clone(), port(PORT, "test:1", 7)]), Ok(()));
        let device = || "jd-xi".to_string();
        assert_eq!(queue(&[second_port]), Err(BarError::Target(TargetError::Missing { device: device() })));
        assert_eq!(
            queue(&[port(PORT, "test:1", 7), port(PORT, "test:9", 7)]),
            Err(BarError::Target(TargetError::Ambiguous { device: device(), matches: 2 }))
        );
        assert!(matches!(queue(&[port(PORT, "test:1", 8)]), Err(BarError::Target(TargetError::Replugged { .. }))));
    }
}
