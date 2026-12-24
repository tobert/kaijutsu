//! Sink-side bounded single-note performance guard.
//!
//! Pure, FFI-free state a physical MIDI sink owns for one performance scope.
//! A [`NoteGuard`] permits one active note at a time on one exactly resolved
//! endpoint, enforces its Note Off no later than [`MAX_NOTE_HOLD`] or the lease
//! expiry, and emits cleanup Note Offs on stop, cancel, disconnect, release,
//! or expiry without model cooperation. Only Note On and Note Off messages
//! exist in this module: no CC, SysEx, Program Change, clock, or broad panic
//! message can be produced, and a missing, ambiguous, or replugged target is
//! refused rather than routed to a fallback port.

use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::clock::DIALED_IN_UNCERTAINTY;

/// Hard upper bound on one sounding note.
pub const MAX_NOTE_HOLD: Duration = Duration::from_secs(2);

/// Hard upper bound on a lease's validity window from issue to expiry.
pub const MAX_LEASE_LIFETIME: Duration = Duration::from_secs(5);

/// The exact zero-based wire channel nibbles this milestone accepts: MIDI
/// channels 1, 2, 3, and 10 after the kernel converts from 1-based input.
pub const PERFORMANCE_CHANNELS: [u8; 4] = [0, 1, 2, 9];

/// Hard upper bound on Note On velocity for a performance note.
pub const MAX_NOTE_VELOCITY: u8 = 96;

/// Performance scope a guard serves (for example one track or one cue
/// owner). A guard refuses leases carrying any other scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub u64);

impl ScopeId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }
}

/// Identifier for one note lease. A guard starts leases in increasing order
/// and refuses any that is not newer than the last it started or retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LeaseId(pub u64);

impl LeaseId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }
}

/// Sink-local endpoint generation. Incremented whenever a physical port is
/// opened, replaced, or replugged into the same address.
pub type EndpointGeneration = u64;

/// One exact physical endpoint a sink can address.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EndpointRoute {
    pub device: String,
    pub address: String,
    pub generation: EndpointGeneration,
}

/// The exact endpoint a lease was issued against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EndpointPin {
    pub device: String,
    pub address: String,
    pub generation: EndpointGeneration,
}

impl EndpointRoute {
    pub fn pin(&self) -> EndpointPin {
        EndpointPin {
            device: self.device.clone(),
            address: self.address.clone(),
            generation: self.generation,
        }
    }
}

/// Why an endpoint pin could not be resolved exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetError {
    /// No route names this device.
    Missing { device: String },
    /// Two or more routes name this device. Refused even if one matches the
    /// pin: a guess could reach the wrong physical port.
    Ambiguous { device: String, matches: usize },
    /// The device is present, but its address or generation differs from the
    /// pinned endpoint: the physical target was replaced or replugged.
    Replugged {
        device: String,
        expected_address: String,
        expected_generation: EndpointGeneration,
        actual_address: String,
        actual_generation: EndpointGeneration,
    },
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { device } => {
                write!(f, "target device '{device}' has no matched endpoint")
            }
            Self::Ambiguous { device, matches } => {
                write!(
                    f,
                    "target device '{device}' has {matches} matched endpoints; refusing an ambiguous route"
                )
            }
            Self::Replugged {
                device,
                expected_address,
                expected_generation,
                actual_address,
                actual_generation,
            } => {
                write!(
                    f,
                    "target device '{device}' expected {expected_address} generation {expected_generation}, found {actual_address} generation {actual_generation}; refusing a replugged route"
                )
            }
        }
    }
}

impl std::error::Error for TargetError {}

/// Resolve a pinned target against the sink's current route snapshot.
///
/// Exactly one route must name `pin.device`, and its address and generation
/// must both equal the pin. There is no fallback to another device, port, or
/// the render port.
pub fn resolve_target<'a>(
    routes: &'a [EndpointRoute],
    pin: &EndpointPin,
) -> Result<&'a EndpointRoute, TargetError> {
    let mut matches = routes.iter().filter(|route| route.device == pin.device);
    let Some(first) = matches.next() else {
        return Err(TargetError::Missing { device: pin.device.clone() });
    };
    let count = 1 + matches.count();
    if count > 1 {
        return Err(TargetError::Ambiguous { device: pin.device.clone(), matches: count });
    }
    if first.address != pin.address || first.generation != pin.generation {
        return Err(TargetError::Replugged {
            device: pin.device.clone(),
            expected_address: pin.address.clone(),
            expected_generation: pin.generation,
            actual_address: first.address.clone(),
            actual_generation: first.generation,
        });
    }
    Ok(first)
}

/// One bounded note request. Constructing a lease does not validate it; the
/// guard refuses invalid fields, stale timing, bound overruns, and reused ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteLease {
    pub id: LeaseId,
    pub scope: ScopeId,
    pub endpoint: EndpointPin,
    /// Zero-based wire channel nibble; must be one of [`PERFORMANCE_CHANNELS`].
    pub channel: u8,
    pub note: u8,
    /// Note On velocity 1..=[`MAX_NOTE_VELOCITY`].
    pub velocity: u8,
    pub issued_at: Instant,
    pub expires_at: Instant,
    pub hold: Duration,
}

impl NoteLease {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: LeaseId,
        scope: ScopeId,
        endpoint: EndpointPin,
        channel: u8,
        note: u8,
        velocity: u8,
        issued_at: Instant,
        expires_at: Instant,
        hold: Duration,
    ) -> Self {
        Self {
            id,
            scope,
            endpoint,
            channel,
            note,
            velocity,
            issued_at,
            expires_at,
            hold,
        }
    }
}

/// A validated Note On message on one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NoteOn {
    channel: u8,
    note: u8,
    velocity: u8,
}

impl NoteOn {
    fn new(channel: u8, note: u8, velocity: u8) -> Self {
        Self { channel, note, velocity }
    }

    pub fn channel(self) -> u8 {
        self.channel
    }

    pub fn note(self) -> u8 {
        self.note
    }

    pub fn velocity(self) -> u8 {
        self.velocity
    }

    /// The three wire bytes: `0x9n`, note, velocity.
    pub fn bytes(self) -> [u8; 3] {
        [0x90 | self.channel, self.note, self.velocity]
    }
}

/// A validated Note Off message on one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NoteOff {
    channel: u8,
    note: u8,
}

impl NoteOff {
    fn new(channel: u8, note: u8) -> Self {
        Self { channel, note }
    }

    pub fn channel(self) -> u8 {
        self.channel
    }

    pub fn note(self) -> u8 {
        self.note
    }

    /// The three wire bytes: `0x8n`, note, velocity 0.
    pub fn bytes(self) -> [u8; 3] {
        [0x80 | self.channel, self.note, 0]
    }
}

/// The only MIDI messages this guard can emit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoteMessage {
    On(NoteOn),
    Off(NoteOff),
}

impl NoteMessage {
    pub fn bytes(self) -> [u8; 3] {
        match self {
            Self::On(on) => on.bytes(),
            Self::Off(off) => off.bytes(),
        }
    }
}

/// One note currently sounding under a guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveNote {
    pub scope: ScopeId,
    pub lease: LeaseId,
    pub target: EndpointPin,
    pub note_on: NoteOn,
    pub started_at: Instant,
    /// The note must be off at this instant, whichever bound is earlier.
    pub off_by: Instant,
}

/// One message ready for the sink, pinned to the endpoint that owns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteEmission {
    pub scope: ScopeId,
    pub lease: LeaseId,
    pub target: EndpointPin,
    pub message: NoteMessage,
    /// Logical emission instant: start time, enforced `off_by`, or the cleanup
    /// event's time.
    pub at: Instant,
}

/// Why a note could not be started or released.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardError {
    ScopeMismatch { expected: ScopeId, got: ScopeId },
    Closed,
    InvalidChannel(u8),
    InvalidNote(u8),
    InvalidVelocity(u8),
    InvalidHold,
    Timeout { requested: Duration, max: Duration },
    LeaseNotYetValid { lease: LeaseId },
    StaleLease { lease: LeaseId },
    ReplayedLease { lease: LeaseId },
    AlreadySounding { active: LeaseId, requested: LeaseId },
    LeaseMismatch { active: Option<LeaseId>, got: LeaseId },
    Target(TargetError),
}

impl fmt::Display for GuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScopeMismatch { expected, got } => {
                write!(f, "note lease scope {got:?} does not belong to guard scope {expected:?}")
            }
            Self::Closed => write!(f, "perform guard is closed after cancel"),
            Self::InvalidChannel(channel) => {
                write!(
                    f,
                    "wire MIDI channel {channel} is not one of the permitted channels 0, 1, 2, 9"
                )
            }
            Self::InvalidNote(note) => write!(f, "MIDI note {note} is outside 0..=127"),
            Self::InvalidVelocity(velocity) => {
                write!(f, "Note On velocity {velocity} is outside 1..={MAX_NOTE_VELOCITY}")
            }
            Self::InvalidHold => write!(f, "note hold must be greater than zero"),
            Self::Timeout { requested, max } => {
                write!(f, "note timing {requested:?} exceeds the {max:?} bound")
            }
            Self::LeaseNotYetValid { lease } => {
                write!(f, "note lease {lease:?} is not valid yet at the guard's clock")
            }
            Self::StaleLease { lease } => {
                write!(f, "note lease {lease:?} is stale (expired before start)")
            }
            Self::ReplayedLease { lease } => {
                write!(f, "note lease {lease:?} is not newer than the last this guard used")
            }
            Self::AlreadySounding { active, requested } => {
                write!(
                    f,
                    "note guard already sounds lease {active:?}; refusing lease {requested:?} until its Note Off"
                )
            }
            Self::LeaseMismatch { active, got } => {
                write!(
                    f,
                    "release names lease {got:?}, but the active lease is {active:?}; refusing to release another lease"
                )
            }
            Self::Target(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for GuardError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Target(error) => Some(error),
            _ => None,
        }
    }
}

/// One-scope guard over one sounding note.
#[derive(Debug)]
pub struct NoteGuard {
    scope: ScopeId,
    active: Option<ActiveNote>,
    last_lease: Option<LeaseId>,
    closed: bool,
}

impl NoteGuard {
    pub fn new(scope: ScopeId) -> Self {
        Self { scope, active: None, last_lease: None, closed: false }
    }

    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    pub fn active(&self) -> Option<&ActiveNote> {
        self.active.as_ref()
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Validate and start one bounded note, returning its Note On emission.
    /// No state or emission changes on error.
    pub fn start(
        &mut self,
        lease: NoteLease,
        routes: &[EndpointRoute],
        now: Instant,
    ) -> Result<NoteEmission, GuardError> {
        if lease.scope != self.scope {
            return Err(GuardError::ScopeMismatch { expected: self.scope, got: lease.scope });
        }
        if self.closed {
            return Err(GuardError::Closed);
        }
        if !PERFORMANCE_CHANNELS.contains(&lease.channel) {
            return Err(GuardError::InvalidChannel(lease.channel));
        }
        if lease.note > 0x7F {
            return Err(GuardError::InvalidNote(lease.note));
        }
        if lease.velocity == 0 || lease.velocity > MAX_NOTE_VELOCITY {
            return Err(GuardError::InvalidVelocity(lease.velocity));
        }
        if lease.hold.is_zero() {
            return Err(GuardError::InvalidHold);
        }
        if lease.hold > MAX_NOTE_HOLD {
            return Err(GuardError::Timeout { requested: lease.hold, max: MAX_NOTE_HOLD });
        }
        let Some(lifetime) = lease.expires_at.checked_duration_since(lease.issued_at) else {
            return Err(GuardError::StaleLease { lease: lease.id });
        };
        if lifetime > MAX_LEASE_LIFETIME {
            return Err(GuardError::Timeout { requested: lifetime, max: MAX_LEASE_LIFETIME });
        }
        if now < lease.issued_at {
            return Err(GuardError::LeaseNotYetValid { lease: lease.id });
        }
        if now >= lease.expires_at {
            return Err(GuardError::StaleLease { lease: lease.id });
        }
        if !self.is_unused(lease.id) {
            return Err(GuardError::ReplayedLease { lease: lease.id });
        }
        if let Some(active) = &self.active {
            return Err(GuardError::AlreadySounding {
                active: active.lease,
                requested: lease.id,
            });
        }
        let route = resolve_target(routes, &lease.endpoint).map_err(GuardError::Target)?;
        let Some(hold_end) = now.checked_add(lease.hold) else {
            return Err(GuardError::Timeout { requested: lease.hold, max: MAX_NOTE_HOLD });
        };
        let off_by = hold_end.min(lease.expires_at);
        if off_by <= now {
            return Err(GuardError::StaleLease { lease: lease.id });
        }
        let note_on = NoteOn::new(lease.channel, lease.note, lease.velocity);
        let target = route.pin();
        self.active = Some(ActiveNote {
            scope: self.scope,
            lease: lease.id,
            target: target.clone(),
            note_on,
            started_at: now,
            off_by,
        });
        self.last_lease = Some(lease.id);
        Ok(NoteEmission {
            scope: self.scope,
            lease: lease.id,
            target,
            message: NoteMessage::On(note_on),
            at: now,
        })
    }

    /// Whether `lease` is newer than every lease started or retired here.
    pub fn is_unused(&self, lease: LeaseId) -> bool {
        self.last_lease.is_none_or(|last| lease > last)
    }

    /// Refuse `lease` and every older one from now on. An older note already
    /// sounding keeps its own deadline.
    pub fn retire(&mut self, lease: LeaseId) {
        self.last_lease = self.last_lease.max(Some(lease));
    }

    /// Model-requested release. Only the active lease may release the note;
    /// a mismatch leaves the active note sounding until its enforced off_by.
    pub fn release(
        &mut self,
        lease: LeaseId,
        now: Instant,
    ) -> Result<Option<NoteEmission>, GuardError> {
        let Some(active) = self.active.as_ref() else {
            return Err(GuardError::LeaseMismatch { active: None, got: lease });
        };
        if active.lease != lease {
            return Err(GuardError::LeaseMismatch { active: Some(active.lease), got: lease });
        }
        if now >= active.off_by {
            return Ok(self.advance(now));
        }
        let active = self.active.take().expect("checked active note");
        Ok(Some(off_emission(active, now)))
    }

    /// Advance the guard's clock. Emits the enforced Note Off once `off_by`
    /// is reached; idempotent after the note is off.
    pub fn advance(&mut self, now: Instant) -> Option<NoteEmission> {
        let active = self.active.as_ref()?;
        if now < active.off_by {
            return None;
        }
        let active = self.active.take().expect("checked active note");
        let at = active.off_by;
        Some(off_emission(active, at))
    }

    /// Transport stop for this scope: release any active note now, leave the
    /// scope reusable for a later lease.
    pub fn stop(&mut self, now: Instant) -> Option<NoteEmission> {
        let active = self.active.take()?;
        Some(off_emission(active, now))
    }

    /// Cancel this scope: release any active note now and close the guard so
    /// no late lease can reopen it.
    pub fn cancel(&mut self, now: Instant) -> Option<NoteEmission> {
        self.closed = true;
        let active = self.active.take()?;
        Some(off_emission(active, now))
    }

    /// An endpoint at this device/address disconnected or was replugged.
    /// Release the active note when it targets that endpoint; a note on
    /// another endpoint is left alone.
    pub fn disconnect(&mut self, endpoint: &EndpointPin, now: Instant) -> Option<NoteEmission> {
        let matches = self.active.as_ref().is_some_and(|active| {
            &active.target == endpoint
        });
        if !matches {
            return None;
        }
        let active = self.active.take()?;
        Some(off_emission(active, now))
    }
}

fn off_emission(active: ActiveNote, at: Instant) -> NoteEmission {
    NoteEmission {
        scope: active.scope,
        lease: active.lease,
        message: NoteMessage::Off(NoteOff::new(active.note_on.channel(), active.note_on.note())),
        target: active.target,
        at,
    }
}

/// One note as the kernel asks a sink for it. The sink turns
/// `expires_epoch_ns` into its own monotonic deadline once, on receipt, so
/// time spent queued counts against the lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRequest {
    pub lease: u64,
    pub scope: u64,
    pub device: String,
    pub address: String,
    pub generation: EndpointGeneration,
    /// Zero-based wire channel nibble.
    pub channel: u8,
    pub note: u8,
    pub velocity: u8,
    pub hold_ms: u64,
    /// Lease expiry on the kernel's wallclock.
    pub expires_epoch_ns: u64,
}

/// The sink's own answer to a [`NoteRequest`]. An error or silence from the
/// path to the sink is not this answer: the note may have sounded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteAck {
    pub lease: u64,
    pub scope: u64,
    pub outcome: AckOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AckOutcome {
    /// The Note On was sent.
    Started,
    /// Nothing was sent.
    Refused { reason: String },
}

/// End one lease in one scope. Repeating it repeats the receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndRequest {
    pub lease: u64,
    pub scope: u64,
}

/// Why a lease is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The sink's own deadline sent the Note Off.
    Deadline,
    /// An [`EndRequest`] sent the Note Off early.
    Requested,
    /// The lease ended before it sounded; it can no longer start.
    NeverStarted,
}

/// The terminal state of one lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndReceipt {
    pub lease: u64,
    pub scope: u64,
    pub reason: EndReason,
}

/// The sink's estimate of the kernel's wallclock and its error bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockReading {
    pub kernel_epoch_ns: u64,
    pub uncertainty_ns: u64,
}

/// Why a sink refused a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkError {
    /// No kernel clock estimate, or one looser than
    /// [`crate::clock::DIALED_IN_UNCERTAINTY`].
    UncertainClock,
    /// The lease may already have expired on the kernel's clock.
    Expired { lease: u64 },
    /// The expiry is further off than any lease lasts.
    ExpiryTooFar { lease: u64 },
    /// An end request for another scope, or for a lease older than the last.
    UnknownLease { lease: u64, scope: u64 },
    Guard(GuardError),
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UncertainClock => write!(f, "the sink does not know the kernel's clock well enough"),
            Self::Expired { lease } => write!(f, "note lease {lease} has expired"),
            Self::ExpiryTooFar { lease } => {
                write!(f, "note lease {lease} expires more than {MAX_LEASE_LIFETIME:?} from now")
            }
            Self::UnknownLease { lease, scope } => {
                write!(f, "this sink holds no lease {lease} in scope {scope}")
            }
            Self::Guard(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SinkError {}

/// A [`NoteGuard`] driven by kernel requests. It does no I/O: the owner sends
/// each emission and calls [`Self::advance`] at [`Self::next_deadline`], from
/// a timer that does not depend on the kernel connection.
#[derive(Debug)]
pub struct NoteSink {
    guard: NoteGuard,
    /// The last lease to end, so a repeated end repeats its answer.
    ended: Option<EndReceipt>,
}

impl NoteSink {
    pub fn new(scope: ScopeId) -> Self {
        Self { guard: NoteGuard::new(scope), ended: None }
    }

    /// Start the requested note, or refuse it with no emission.
    pub fn start(
        &mut self,
        request: &NoteRequest,
        routes: &[EndpointRoute],
        clock: Option<ClockReading>,
        now: Instant,
    ) -> Result<NoteEmission, SinkError> {
        let clock = clock
            .filter(|clock| u128::from(clock.uncertainty_ns) <= DIALED_IN_UNCERTAINTY.as_nanos())
            .ok_or(SinkError::UncertainClock)?;
        // The latest the kernel's clock can be: the note may end early by the
        // error bound, never late.
        let latest = clock.kernel_epoch_ns.saturating_add(clock.uncertainty_ns);
        let remaining = Duration::from_nanos(request.expires_epoch_ns.saturating_sub(latest));
        if remaining.is_zero() {
            return Err(SinkError::Expired { lease: request.lease });
        }
        if remaining > MAX_LEASE_LIFETIME {
            return Err(SinkError::ExpiryTooFar { lease: request.lease });
        }
        let lease = NoteLease::new(
            LeaseId(request.lease),
            ScopeId(request.scope),
            EndpointPin {
                device: request.device.clone(),
                address: request.address.clone(),
                generation: request.generation,
            },
            request.channel,
            request.note,
            request.velocity,
            now,
            now + remaining,
            Duration::from_millis(request.hold_ms),
        );
        self.guard.start(lease, routes, now).map_err(SinkError::Guard)
    }

    /// End one lease. A lease not seen yet is retired, so a note request
    /// that arrives after its end is refused.
    pub fn end(
        &mut self,
        request: EndRequest,
        now: Instant,
    ) -> Result<(EndReceipt, Option<NoteEmission>), SinkError> {
        let unknown = SinkError::UnknownLease { lease: request.lease, scope: request.scope };
        if ScopeId(request.scope) != self.guard.scope() {
            return Err(unknown);
        }
        let lease = LeaseId(request.lease);
        if let Some(active) = self.guard.active().filter(|active| active.lease == lease) {
            let reason = if now >= active.off_by { EndReason::Deadline } else { EndReason::Requested };
            let off = self.guard.release(lease, now).map_err(SinkError::Guard)?;
            return Ok((self.record(lease, reason), off));
        }
        if let Some(ended) = self.ended.filter(|ended| ended.lease == request.lease) {
            return Ok((ended, None));
        }
        if !self.guard.is_unused(lease) {
            return Err(unknown);
        }
        self.guard.retire(lease);
        Ok((self.record(lease, EndReason::NeverStarted), None))
    }

    fn record(&mut self, lease: LeaseId, reason: EndReason) -> EndReceipt {
        let receipt = EndReceipt { lease: lease.0, scope: self.guard.scope().0, reason };
        self.ended = Some(receipt);
        receipt
    }

    /// When the sounding note must be off.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.guard.active().map(|active| active.off_by)
    }

    /// The Note Off due at `now`, if any.
    pub fn advance(&mut self, now: Instant) -> Option<NoteEmission> {
        let off = self.guard.advance(now)?;
        self.record(off.lease, EndReason::Deadline);
        Some(off)
    }
}

#[cfg(test)]
mod sink_tests {
    use super::*;

    const EPOCH: u64 = 1_800_000_000_000_000_000;
    const HOLD: Duration = Duration::from_millis(200);

    fn routes(generation: u64) -> Vec<EndpointRoute> {
        vec![EndpointRoute { device: "jd-xi".into(), address: "test:1".into(), generation }]
    }

    fn clock() -> Option<ClockReading> {
        Some(ClockReading { kernel_epoch_ns: EPOCH, uncertainty_ns: 1_000_000 })
    }

    fn note(lease: u64) -> NoteRequest {
        NoteRequest {
            lease,
            scope: 1,
            device: "jd-xi".into(),
            address: "test:1".into(),
            generation: 7,
            channel: 9,
            note: 60,
            velocity: 80,
            hold_ms: HOLD.as_millis() as u64,
            expires_epoch_ns: EPOCH + 4_000_000_000,
        }
    }

    fn end(lease: u64) -> EndRequest {
        EndRequest { lease, scope: 1 }
    }

    fn receipt(lease: u64, reason: EndReason) -> EndReceipt {
        EndReceipt { lease, scope: 1, reason }
    }

    #[test]
    fn an_acknowledgement_names_its_note_and_outcome_on_the_wire() {
        for (outcome, json) in [
            (AckOutcome::Started, r#"{"lease":3,"scope":1,"outcome":{"kind":"started"}}"#),
            (AckOutcome::Refused { reason: "no".into() }, r#"{"lease":3,"scope":1,"outcome":{"kind":"refused","reason":"no"}}"#),
        ] {
            let ack = NoteAck { lease: 3, scope: 1, outcome };
            assert_eq!(serde_json::to_string(&ack).unwrap(), json);
            assert_eq!(serde_json::from_str::<NoteAck>(json).unwrap(), ack);
        }
        for bad in ["{}", r#"{"lease":3,"scope":1}"#, r#"{"lease":3,"scope":1,"outcome":{"kind":"played"}}"#] {
            assert!(serde_json::from_str::<NoteAck>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_note_ends_at_its_deadline_without_an_end_request() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        let on = sink.start(&note(1), &routes(7), clock(), now).unwrap();
        assert_eq!(on.message.bytes(), [0x99, 60, 80]);
        assert_eq!(sink.next_deadline(), Some(now + HOLD));
        assert!(sink.advance(now + HOLD - Duration::from_millis(1)).is_none());
        let off = sink.advance(now + HOLD).unwrap();
        assert_eq!((off.message.bytes(), off.target.generation), ([0x89, 60, 0], 7));
        assert_eq!(sink.next_deadline(), None);
        for _ in 0..2 {
            let ended = sink.end(end(1), now + HOLD * 2).unwrap();
            assert_eq!(ended, (receipt(1, EndReason::Deadline), None));
        }
    }

    /// The end request can win the race with the owner's timer.
    #[test]
    fn an_end_request_past_the_deadline_reports_the_deadline() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        sink.start(&note(1), &routes(7), clock(), now).unwrap();
        let (ended, off) = sink.end(end(1), now + HOLD).unwrap();
        assert_eq!(ended, receipt(1, EndReason::Deadline));
        assert_eq!(off.unwrap().at, now + HOLD);
        assert!(sink.advance(now + HOLD * 2).is_none(), "one Note Off");
    }

    #[test]
    fn an_end_request_stops_the_note_once_and_repeats_its_receipt() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        sink.start(&note(1), &routes(7), clock(), now).unwrap();
        let at = now + Duration::from_millis(20);
        let (ended, off) = sink.end(end(1), at).unwrap();
        assert_eq!(ended, receipt(1, EndReason::Requested));
        assert_eq!(off.unwrap().message.bytes(), [0x89, 60, 0]);
        assert_eq!(sink.end(end(1), now + HOLD).unwrap(), (ended, None));
        assert!(sink.advance(now + HOLD).is_none(), "one Note Off");
    }

    #[test]
    fn an_end_that_arrives_first_retires_the_lease() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        for _ in 0..2 {
            assert_eq!(sink.end(end(1), now).unwrap(), (receipt(1, EndReason::NeverStarted), None));
        }
        assert_eq!(
            sink.start(&note(1), &routes(7), clock(), now),
            Err(SinkError::Guard(GuardError::ReplayedLease { lease: LeaseId(1) }))
        );
        assert!(sink.start(&note(2), &routes(7), clock(), now).is_ok(), "a newer lease still plays");
    }

    #[test]
    fn an_end_for_another_scope_or_an_older_lease_leaves_the_note_sounding() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        sink.start(&note(5), &routes(7), clock(), now).unwrap();
        for wrong in [EndRequest { lease: 5, scope: 2 }, EndRequest { lease: 4, scope: 1 }] {
            assert_eq!(
                sink.end(wrong, now),
                Err(SinkError::UnknownLease { lease: wrong.lease, scope: wrong.scope })
            );
        }
        assert!(sink.advance(now + HOLD).is_some(), "the note sounded to its deadline");
    }

    #[test]
    fn retiring_a_newer_lease_leaves_the_sounding_note_its_deadline() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        sink.start(&note(1), &routes(7), clock(), now).unwrap();
        assert_eq!(sink.end(end(2), now).unwrap(), (receipt(2, EndReason::NeverStarted), None));
        assert!(sink.advance(now + HOLD).is_some());
        assert_eq!(sink.end(end(1), now + HOLD).unwrap(), (receipt(1, EndReason::Deadline), None));
        assert!(sink.start(&note(2), &routes(7), clock(), now + HOLD).is_err(), "lease 2 stays retired");
    }

    #[test]
    fn an_unknown_or_elapsed_clock_refuses_the_note() {
        let now = Instant::now();
        let loose = DIALED_IN_UNCERTAINTY.as_nanos() as u64 + 1;
        let at = |kernel_epoch_ns, uncertainty_ns| Some(ClockReading { kernel_epoch_ns, uncertainty_ns });
        let expiry = note(1).expires_epoch_ns;
        let too_far = expiry - MAX_LEASE_LIFETIME.as_nanos() as u64 - 2_000_000;
        for (clock, refusal) in [
            (None, SinkError::UncertainClock),
            (at(EPOCH, loose), SinkError::UncertainClock),
            (at(expiry, 0), SinkError::Expired { lease: 1 }),
            (at(expiry + 1, 0), SinkError::Expired { lease: 1 }),
            // Expired somewhere inside the error bound.
            (at(expiry - 1_000_000, 1_000_000), SinkError::Expired { lease: 1 }),
            (at(too_far, 0), SinkError::ExpiryTooFar { lease: 1 }),
        ] {
            let mut sink = NoteSink::new(ScopeId(1));
            assert_eq!(sink.start(&note(1), &routes(7), clock, now), Err(refusal), "{clock:?}");
            assert_eq!(sink.next_deadline(), None);
        }
        let mut sink = NoteSink::new(ScopeId(1));
        assert!(sink.start(&note(1), &routes(7), clock(), now).is_ok(), "a known clock plays");
    }

    /// Time queued before the sink saw the request shortens the note.
    #[test]
    fn a_late_request_ends_by_the_lease_expiry() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        let late = ClockReading { kernel_epoch_ns: note(1).expires_epoch_ns - 50_000_000, uncertainty_ns: 0 };
        sink.start(&note(1), &routes(7), Some(late), now).unwrap();
        assert_eq!(sink.next_deadline(), Some(now + Duration::from_millis(50)));
    }

    #[test]
    fn a_replaced_endpoint_generation_refuses_the_note() {
        let now = Instant::now();
        let mut sink = NoteSink::new(ScopeId(1));
        assert!(matches!(
            sink.start(&note(1), &routes(8), clock(), now),
            Err(SinkError::Guard(GuardError::Target(TargetError::Replugged { actual_generation: 8, .. })))
        ));
        let current = NoteRequest { generation: 8, ..note(2) };
        assert!(sink.start(&current, &routes(8), clock(), now).is_ok(), "the current generation plays");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(raw: u64) -> ScopeId {
        ScopeId::new(raw)
    }

    fn lease_id(raw: u64) -> LeaseId {
        LeaseId::new(raw)
    }

    fn route(device: &str, address: &str, generation: u64) -> EndpointRoute {
        EndpointRoute {
            device: device.to_string(),
            address: address.to_string(),
            generation,
        }
    }

    fn pin(device: &str, address: &str, generation: u64) -> EndpointPin {
        route(device, address, generation).pin()
    }

    fn lease(
        id: u64,
        scope: ScopeId,
        endpoint: EndpointPin,
        note: u8,
        issued_at: Instant,
        hold: Duration,
        lifetime: Duration,
    ) -> NoteLease {
        NoteLease::new(
            lease_id(id),
            scope,
            endpoint,
            2,
            note,
            MAX_NOTE_VELOCITY,
            issued_at,
            issued_at + lifetime,
            hold,
        )
    }

    /// Synthetic sink-side double: records every byte and endpoint the guard
    /// hands it. It never touches a live device.
    #[derive(Default)]
    struct MockSink {
        sent: Vec<(EndpointPin, [u8; 3], Instant)>,
    }

    impl MockSink {
        fn emit(&mut self, emission: NoteEmission) {
            self.sent
                .push((emission.target, emission.message.bytes(), emission.at));
        }

        fn messages(&self) -> Vec<([u8; 3], String, u64)> {
            self.sent
                .iter()
                .map(|(target, bytes, _)| (*bytes, target.address.clone(), target.generation))
                .collect()
        }
    }

    #[test]
    fn a_delayed_disconnect_cannot_stop_the_replacement_generation() {
        let now = Instant::now();
        let old = route("jd-xi", "test:1", 7);
        let new = route("jd-xi", "test:1", 8);
        let mut guard = NoteGuard::new(scope(1));
        let hold = Duration::from_millis(100);
        let request = lease(1, scope(1), new.pin(), 60, now, hold, MAX_LEASE_LIFETIME);
        guard.start(request, std::slice::from_ref(&new), now).unwrap();
        assert!(guard.disconnect(&old.pin(), now).is_none());
        let off = guard.advance(now + hold).unwrap();
        assert_eq!(off.target, new.pin());
        assert!(resolve_target(&[old], &off.target).is_err());
        assert!(guard.stop(now + hold).is_none());
    }

    #[test]
    fn start_emits_note_on_to_exact_endpoint_and_enforces_note_off_at_deadline() {
        let t0 = Instant::now();
        let routes = vec![route("minibrute", "26:0", 7)];
        let target = pin("minibrute", "26:0", 7);
        let mut guard = NoteGuard::new(scope(11));
        let mut sink = MockSink::default();

        let l = lease(
            1,
            scope(11),
            target.clone(),
            60,
            t0,
            Duration::from_millis(500),
            Duration::from_secs(1),
        );
        let on = guard
            .start(l, &routes, t0)
            .expect("exact endpoint must start");
        assert_eq!(on.message, NoteMessage::On(NoteOn::new(2, 60, 96)));
        assert_eq!(on.message.bytes(), [0x92, 60, 96]);
        assert_eq!(on.target, target);
        assert_eq!(on.at, t0);
        let active = guard.active().expect("note is active");
        assert_eq!(active.off_by, t0 + Duration::from_millis(500));
        sink.emit(on);

        assert!(
            guard.advance(t0 + Duration::from_millis(499)).is_none(),
            "note is still bounded and sounding before its deadline"
        );
        let off = guard
            .advance(t0 + Duration::from_millis(500))
            .expect("enforced Note Off at the deadline without model cooperation");
        assert_eq!(off.message, NoteMessage::Off(NoteOff::new(2, 60)));
        assert_eq!(off.message.bytes(), [0x82, 60, 0]);
        assert_eq!(off.target, target);
        assert_eq!(off.at, t0 + Duration::from_millis(500));
        sink.emit(off);
        assert!(guard.active().is_none());
        assert!(
            guard.advance(t0 + Duration::from_millis(600)).is_none(),
            "expiry emits exactly one Note Off"
        );

        assert_eq!(
            sink.messages(),
            vec![
                ([0x92, 60, 96], "26:0".into(), 7),
                ([0x82, 60, 0], "26:0".into(), 7),
            ]
        );
    }

    #[test]
    fn lease_expiry_bounds_the_active_note_earlier_than_hold() {
        let t0 = Instant::now();
        let routes = vec![route("minibrute", "26:0", 7)];
        let mut guard = NoteGuard::new(scope(1));
        let l = lease(
            1,
            scope(1),
            pin("minibrute", "26:0", 7),
            64,
            t0,
            Duration::from_millis(900),
            Duration::from_millis(500),
        );
        guard.start(l, &routes, t0).expect("start");
        assert_eq!(
            guard.active().expect("active").off_by,
            t0 + Duration::from_millis(500),
            "lease expiry caps the note hold"
        );
        assert!(guard.advance(t0 + Duration::from_millis(499)).is_none());
        let off = guard
            .advance(t0 + Duration::from_millis(500))
            .expect("off at lease expiry");
        assert_eq!(off.at, t0 + Duration::from_millis(500));
    }

    #[test]
    fn model_release_only_releases_the_matching_lease() {
        let t0 = Instant::now();
        let routes = vec![route("minibrute", "26:0", 7)];
        let mut guard = NoteGuard::new(scope(1));
        let l = lease(
            1,
            scope(1),
            pin("minibrute", "26:0", 7),
            60,
            t0,
            Duration::from_millis(500),
            Duration::from_secs(1),
        );
        guard.start(l, &routes, t0).expect("start");

        assert_eq!(
            guard.release(lease_id(99), t0 + Duration::from_millis(50)),
            Err(GuardError::LeaseMismatch {
                active: Some(lease_id(1)),
                got: lease_id(99),
            })
        );
        assert!(guard.active().is_some(), "wrong lease must not release the note");

        let off = guard
            .release(lease_id(1), t0 + Duration::from_millis(50))
            .expect("matching release")
            .expect("note was sounding");
        assert_eq!(off.message.bytes(), [0x82, 60, 0]);
        assert_eq!(off.at, t0 + Duration::from_millis(50));
        assert!(guard.active().is_none());
        assert_eq!(
            guard.release(lease_id(1), t0 + Duration::from_millis(60)),
            Err(GuardError::LeaseMismatch { active: None, got: lease_id(1) })
        );
    }

    #[test]
    fn bounds_invalid_fields_and_second_active_note_are_rejected() {
        let t0 = Instant::now();
        let routes = vec![route("minibrute", "26:0", 7)];
        let target = pin("minibrute", "26:0", 7);

        for (channel, note, velocity, expect) in [
            (3, 60, 96, "channel"),
            (4, 60, 96, "channel"),
            (8, 60, 96, "channel"),
            (10, 60, 96, "channel"),
            (15, 60, 96, "channel"),
            (16, 60, 96, "channel"),
            (2, 128, 96, "note"),
            (2, 60, 0, "velocity"),
            (2, 60, 97, "velocity"),
            (2, 60, 128, "velocity"),
        ] {
            let mut guard = NoteGuard::new(scope(1));
            let mut l = lease(
                1,
                scope(1),
                target.clone(),
                note,
                t0,
                Duration::from_millis(200),
                Duration::from_secs(1),
            );
            l.channel = channel;
            l.velocity = velocity;
            let err = guard.start(l, &routes, t0).expect_err("invalid field must refuse");
            match expect {
                "channel" => assert_eq!(err, GuardError::InvalidChannel(channel)),
                "note" => assert_eq!(err, GuardError::InvalidNote(128)),
                _ => assert_eq!(err, GuardError::InvalidVelocity(velocity)),
            }
            assert!(guard.active().is_none());
        }

        for channel in PERFORMANCE_CHANNELS {
            let mut guard = NoteGuard::new(scope(1));
            let l = lease(
                1,
                scope(1),
                target.clone(),
                60,
                t0,
                Duration::from_millis(100),
                Duration::from_secs(1),
            );
            let mut l = NoteLease { channel, ..l };
            l.velocity = MAX_NOTE_VELOCITY;
            let on = guard.start(l, &routes, t0).expect("permitted channel must start");
            assert_eq!(on.message.bytes(), [0x90 | channel, 60, MAX_NOTE_VELOCITY]);
        }

        let mut guard = NoteGuard::new(scope(1));
        let over_hold = lease(
            1,
            scope(1),
            target.clone(),
            60,
            t0,
            MAX_NOTE_HOLD + Duration::from_millis(1),
            Duration::from_secs(1),
        );
        assert!(matches!(
            guard.start(over_hold, &routes, t0),
            Err(GuardError::Timeout { .. })
        ));
        let zero_hold = lease(
            2,
            scope(1),
            target.clone(),
            60,
            t0,
            Duration::ZERO,
            Duration::from_secs(1),
        );
        assert_eq!(guard.start(zero_hold, &routes, t0), Err(GuardError::InvalidHold));
        let over_lease = lease(
            3,
            scope(1),
            target.clone(),
            60,
            t0,
            Duration::from_millis(200),
            MAX_LEASE_LIFETIME + Duration::from_millis(1),
        );
        assert!(matches!(
            guard.start(over_lease, &routes, t0),
            Err(GuardError::Timeout { .. })
        ));

        let first = lease(
            4,
            scope(1),
            target.clone(),
            60,
            t0,
            Duration::from_millis(500),
            Duration::from_secs(1),
        );
        guard.start(first, &routes, t0).expect("first note");
        let second = lease(
            5,
            scope(1),
            target,
            62,
            t0,
            Duration::from_millis(500),
            Duration::from_secs(1),
        );
        assert_eq!(
            guard.start(second, &routes, t0),
            Err(GuardError::AlreadySounding {
                active: lease_id(4),
                requested: lease_id(5),
            })
        );
        assert_eq!(guard.active().expect("still active").note_on.note(), 60);
    }

    #[test]
    fn stale_not_yet_valid_replayed_and_wrong_scope_leases_are_rejected() {
        let t0 = Instant::now();
        let routes = vec![route("minibrute", "26:0", 7)];
        let target = pin("minibrute", "26:0", 7);

        let mut guard = NoteGuard::new(scope(1));
        let expired = lease(
            1,
            scope(1),
            target.clone(),
            60,
            t0,
            Duration::from_millis(200),
            Duration::from_millis(500),
        );
        assert_eq!(
            guard.start(expired.clone(), &routes, t0 + Duration::from_millis(500)),
            Err(GuardError::StaleLease { lease: lease_id(1) })
        );
        assert_eq!(
            guard.start(expired.clone(), &routes, t0 - Duration::from_millis(1)),
            Err(GuardError::LeaseNotYetValid { lease: lease_id(1) })
        );
        assert_eq!(
            guard.start(
                lease(
                    2,
                    scope(9),
                    target.clone(),
                    60,
                    t0,
                    Duration::from_millis(200),
                    Duration::from_millis(500),
                ),
                &routes,
                t0
            ),
            Err(GuardError::ScopeMismatch {
                expected: scope(1),
                got: scope(9),
            })
        );

        let l = lease(
            3,
            scope(1),
            target,
            60,
            t0,
            Duration::from_millis(200),
            Duration::from_millis(500),
        );
        guard.start(l.clone(), &routes, t0).expect("start");
        guard
            .release(lease_id(3), t0 + Duration::from_millis(50))
            .expect("release")
            .expect("off");
        assert_eq!(
            guard.start(l, &routes, t0 + Duration::from_millis(100)),
            Err(GuardError::ReplayedLease { lease: lease_id(3) })
        );
    }

    /// A, B, then A again, all unexpired.
    #[test]
    fn an_older_unexpired_lease_is_refused_after_a_newer_one() {
        let t0 = Instant::now();
        let routes = vec![route("jd-xi", "test:1", 7)];
        let mut guard = NoteGuard::new(scope(1));
        let of = |id| lease(id, scope(1), routes[0].pin(), 60, t0, Duration::from_millis(100), Duration::from_secs(1));
        for id in [1, 2] {
            guard.start(of(id), &routes, t0).unwrap();
            guard.release(lease_id(id), t0).unwrap().unwrap();
        }
        assert_eq!(
            guard.start(of(1), &routes, t0),
            Err(GuardError::ReplayedLease { lease: lease_id(1) })
        );
        assert!(guard.start(of(3), &routes, t0).is_ok());
    }

    #[test]
    fn ambiguous_missing_and_replugged_targets_refuse_without_any_emission() {
        let t0 = Instant::now();
        let target = pin("minibrute", "26:0", 7);
        let l = lease(
            1,
            scope(1),
            target.clone(),
            60,
            t0,
            Duration::from_millis(200),
            Duration::from_secs(1),
        );

        let cases: Vec<(Vec<EndpointRoute>, fn(&TargetError) -> bool)> = vec![
            (vec![], |e| matches!(e, TargetError::Missing { .. })),
            (
                vec![
                    route("minibrute", "26:0", 7),
                    route("minibrute", "26:1", 7),
                ],
                |e| matches!(e, TargetError::Ambiguous { matches: 2, .. }),
            ),
            (
                vec![route("minibrute", "26:0", 8)],
                |e| matches!(e, TargetError::Replugged { expected_generation: 7, actual_generation: 8, .. }),
            ),
            (
                vec![route("minibrute", "27:0", 8)],
                |e| matches!(e, TargetError::Replugged { .. }),
            ),
            (
                vec![
                    route("minibrute", "26:0", 7),
                    route("minibrute", "26:0", 7),
                ],
                |e| matches!(e, TargetError::Ambiguous { matches: 2, .. }),
            ),
        ];

        for (routes, is_expected) in cases {
            let mut guard = NoteGuard::new(scope(1));
            let err = guard
                .start(l.clone(), &routes, t0)
                .expect_err("unroutable target must refuse");
            let GuardError::Target(target_error) = err else {
                panic!("expected target error, got {err:?}");
            };
            assert!(is_expected(&target_error), "unexpected target error: {target_error:?}");
            assert!(guard.active().is_none(), "no note started");
        }
    }

    #[test]
    fn scoped_cleanup_on_stop_cancel_disconnect_and_expiry_leaves_other_scope_alone() {
        let t0 = Instant::now();
        let routes = vec![
            route("minibrute", "26:0", 7),
            route("keylab", "28:0", 3),
        ];
        let a_target = pin("minibrute", "26:0", 7);
        let b_target = pin("keylab", "28:0", 3);

        let mut guard_a = NoteGuard::new(scope(1));
        let mut guard_b = NoteGuard::new(scope(2));
        let mut sink = MockSink::default();

        let a1 = lease(
            1,
            scope(1),
            a_target.clone(),
            60,
            t0,
            Duration::from_millis(800),
            Duration::from_secs(1),
        );
        let b1 = lease(
            2,
            scope(2),
            b_target.clone(),
            64,
            t0,
            Duration::from_millis(800),
            Duration::from_secs(1),
        );
        sink.emit(guard_a.start(a1, &routes, t0).expect("a start"));
        sink.emit(guard_b.start(b1, &routes, t0).expect("b start"));

        // Stop only scope 1; scope 2 remains sounding.
        let a_off = guard_a
            .stop(t0 + Duration::from_millis(100))
            .expect("stop emits scope 1 Note Off");
        assert_eq!(a_off.message.bytes(), [0x82, 60, 0]);
        assert_eq!(a_off.target, a_target);
        sink.emit(a_off);
        assert!(guard_a.active().is_none());
        assert!(guard_b.active().is_some(), "scope 2 survives scope 1 stop");

        // A stopped guard accepts a later lease, then cancel closes it.
        let a2 = lease(
            3,
            scope(1),
            a_target.clone(),
            62,
            t0 + Duration::from_millis(150),
            Duration::from_millis(300),
            Duration::from_millis(500),
        );
        sink.emit(guard_a.start(a2, &routes, t0 + Duration::from_millis(150)).expect("a2 start"));
        let a_cancel = guard_a
            .cancel(t0 + Duration::from_millis(200))
            .expect("cancel emits Note Off");
        assert_eq!(a_cancel.message.bytes(), [0x82, 62, 0]);
        sink.emit(a_cancel);
        assert!(guard_a.is_closed());
        assert!(guard_a.active().is_none());
        let a_late = lease(
            4,
            scope(1),
            a_target.clone(),
            65,
            t0 + Duration::from_millis(250),
            Duration::from_millis(100),
            Duration::from_millis(400),
        );
        assert_eq!(
            guard_a.start(a_late, &routes, t0 + Duration::from_millis(250)),
            Err(GuardError::Closed)
        );
        assert!(guard_b.active().is_some(), "scope 2 survives scope 1 cancel");

        // Disconnect on scope 2's endpoint releases only scope 2.
        let mut guard_c = NoteGuard::new(scope(3));
        let c1 = lease(
            5,
            scope(3),
            a_target.clone(),
            67,
            t0 + Duration::from_millis(300),
            Duration::from_millis(500),
            Duration::from_secs(1),
        );
        sink.emit(guard_c.start(c1, &routes, t0 + Duration::from_millis(300)).expect("c start"));
        let b_disc = guard_b
            .disconnect(&b_target, t0 + Duration::from_millis(350))
            .expect("disconnect emits scope 2 Note Off");
        assert_eq!(b_disc.message.bytes(), [0x82, 64, 0]);
        assert_eq!(b_disc.target, b_target);
        sink.emit(b_disc);
        assert!(guard_b.active().is_none(), "scope 2 cleared");
        assert!(guard_c.active().is_some(), "scope 3 survives scope 2 disconnect");
        assert!(
            guard_c.disconnect(&b_target, t0 + Duration::from_millis(360)).is_none(),
            "disconnect for another endpoint leaves scope 3 active"
        );

        // Expiry cleans only scope 3.
        let c_expire = guard_c
            .advance(t0 + Duration::from_millis(800))
            .expect("scope 3 expiry Note Off");
        assert_eq!(c_expire.message.bytes(), [0x82, 67, 0]);
        sink.emit(c_expire);
        assert!(guard_c.active().is_none());
        assert!(guard_b.active().is_none());

        assert_eq!(
            sink.messages(),
            vec![
                ([0x92, 60, 96], "26:0".into(), 7),
                ([0x92, 64, 96], "28:0".into(), 3),
                ([0x82, 60, 0], "26:0".into(), 7),
                ([0x92, 62, 96], "26:0".into(), 7),
                ([0x82, 62, 0], "26:0".into(), 7),
                ([0x92, 67, 96], "26:0".into(), 7),
                ([0x82, 64, 0], "28:0".into(), 3),
                ([0x82, 67, 0], "26:0".into(), 7),
            ]
        );
    }

    #[test]
    fn generated_bytes_are_note_messages_only_never_cc_sysex_program_or_clock() {
        let t0 = Instant::now();
        let routes = vec![route("minibrute", "26:0", 7)];
        let target = pin("minibrute", "26:0", 7);
        let mut guard = NoteGuard::new(scope(1));
        let mut out: Vec<[u8; 3]> = Vec::new();

        let l = lease(
            1,
            scope(1),
            target.clone(),
            60,
            t0,
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        out.push(guard.start(l, &routes, t0).expect("start").message.bytes());
        out.push(
            guard
                .advance(t0 + Duration::from_millis(100))
                .expect("off")
                .message
                .bytes(),
        );

        let l2 = lease(
            2,
            scope(1),
            target.clone(),
            61,
            t0 + Duration::from_millis(150),
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        out.push(guard.start(l2, &routes, t0 + Duration::from_millis(150)).expect("start").message.bytes());
        out.push(guard.stop(t0 + Duration::from_millis(180)).expect("stop").message.bytes());

        let l3 = lease(
            3,
            scope(1),
            target,
            62,
            t0 + Duration::from_millis(200),
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        out.push(guard.start(l3, &routes, t0 + Duration::from_millis(200)).expect("start").message.bytes());
        out.push(guard.cancel(t0 + Duration::from_millis(220)).expect("cancel").message.bytes());

        assert_eq!(out.len(), 6);
        for bytes in &out {
            assert_eq!(bytes.len(), 3);
            let status = bytes[0] & 0xF0;
            assert!(
                status == 0x80 || status == 0x90,
                "only Note Off/Note On status allowed, got {bytes:?}"
            );
            assert!(bytes[1] < 0x80 && bytes[2] < 0x80, "data bytes stay 7-bit: {bytes:?}");
            assert!(
                status != 0xB0 && status != 0xC0 && status != 0xF0 && status != 0xF8,
                "never CC, Program Change, SysEx, or clock: {bytes:?}"
            );
            assert!(
                bytes[0] != 0xF8 && bytes[1] != 123 && bytes[1] != 120,
                "no clock or broad panic CC 120/123: {bytes:?}"
            );
        }
        assert_eq!(
            out,
            vec![
                [0x92, 60, 96],
                [0x82, 60, 0],
                [0x92, 61, 96],
                [0x82, 61, 0],
                [0x92, 62, 96],
                [0x82, 62, 0],
            ]
        );
    }
}