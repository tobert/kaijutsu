//! The [`Resolver`] trait and the committed view it reads.
//!
//! Content-specific behavior lives behind `Resolver`; the scheduler is
//! content-agnostic so new modalities implement `Resolver` without changing the substrate.

use crate::cell::{Cell, ResolverId};
use crate::content::{ContentRef, ContextHash};
use crate::work::Timing;
use kaijutsu_types::{PrincipalId, Tick};
use std::time::Duration;
use thiserror::Error;

/// Work owned by one timeline attempt. Polling must return promptly. Dropping
/// this future must release or cancel its work; a detached task is not ownership.
pub type ResolveFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Resolution, ResolveError>> + Send + 'static>>;

/// Read-only committed view handed to a resolver.
///
/// Enforces structurally that a speculation reads only committed history and
/// ambient inputs, not another uncommitted speculation.
pub trait ResolverCtx {
    /// The playhead position this resolve targets.
    fn now(&self) -> Tick;
    /// An ambient input by key (resolver-interpreted bytes), e.g. a beat counter.
    fn ambient(&self, key: &str) -> Option<Vec<u8>>;
    /// The most recent committed content at or before `tick`.
    fn content_before(&self, tick: Tick) -> Option<ContentRef>;
    /// The most recent committed content `performer` played at or before
    /// `tick`. Another performer's content and the transport's fallback
    /// copies are not this performer's.
    fn content_by(&self, performer: PrincipalId, tick: Tick) -> Option<ContentRef>;
}

/// Output of `resolve`: content bytes for this cell plus any emitted cells.
///
/// Bytes remain in RAM until commit, when they crystallize to CAS and stamp
/// the committed cell with a [`ContentRef`]. On a squash the resolution is
/// discarded, so speculation must be side-effect-free. Emitted cells append new
/// memories or open work and cannot rewrite committed cells.
#[derive(Debug, Clone)]
pub struct Resolution {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub emitted: Vec<Cell>,
    /// What the producer measured for this attempt; see [`Timing`].
    pub timing: Option<Timing>,
}

impl Resolution {
    pub fn new(bytes: impl Into<Vec<u8>>, mime: impl Into<String>) -> Self {
        Self {
            bytes: bytes.into(),
            mime: mime.into(),
            emitted: Vec::new(),
            timing: None,
        }
    }

    /// Report the producer's measured wall-clock time for this attempt.
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = Some(timing);
        self
    }

    /// Attach cells this resolve emits into the open future (or the past).
    /// Concrete emissions reference bytes already in durable CAS; only this
    /// resolution's own bytes enter the timeline's content map at commitment.
    ///
    /// **Track/player inheritance contract:** an emission is part of the
    /// committing parent's act, so the engine stamps every emitted cell with the
    /// parent's `track` and `played_by` at commit. A resolver SHOULD construct
    /// emissions on the same track as its own cell; setting a divergent track or
    /// player is a contract misread and is loud (debug assert / `tracing::error`)
    /// but non-fatal — the parent's values win. The concrete consumers (MIDI
    /// siblings, in-track automation) are same-track by definition.
    pub fn with_emitted(mut self, emitted: Vec<Cell>) -> Self {
        self.emitted = emitted;
        self
    }

    /// Hash the bytes and retain their declared interpretation. Equal bytes share
    /// CAS storage; different MIME labels remain distinct content references.
    pub fn content_ref(&self) -> ContentRef {
        ContentRef::of(&self.bytes, self.mime.clone())
    }
}

/// A failed attempt: why, and what the producer measured before it failed.
#[derive(Debug, Error)]
#[error("resolver failed: {message}")]
pub struct ResolveError {
    pub message: String,
    pub timing: Option<Timing>,
}

impl ResolveError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self { message: message.into(), timing: None }
    }

    /// Report the producer's measured wall-clock time before the failure.
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = Some(timing);
        self
    }
}

/// The one content-specific capability. A recipe names a `Resolver` by
/// [`ResolverId`]; the engine looks it up and drives it through the lifecycle.
///
/// `Send + Sync` because a [`Timeline`](crate::Timeline) owns its resolvers and
/// is itself driven from a kernel beat-scheduler thread distinct from the one
/// that registers them — the engine stays single-threaded internally, but the
/// whole timeline must be shareable across threads to be pumped.
pub trait Resolver: Send + Sync {
    fn id(&self) -> ResolverId;

    /// Whether an invalid basis may start another preparation attempt. A handoff
    /// from an already admitted producer returns false: only its caller can
    /// decide to run that producer again.
    fn can_respeculate(&self) -> bool { true }

    /// Durable input that requested this work, when there is one. Failure
    /// feedback uses this anchor instead of guessing from performer identity.
    fn source_block(&self) -> Option<kaijutsu_types::BlockId> { None }


    /// Wall-clock estimate; feeds lead-time derivation
    /// (`speculate_at = start − beats_for(estimate × safety)`).
    fn estimate_cost(&self, params: &serde_json::Value, rctx: &dyn ResolverCtx) -> Duration;

    /// The equivalence class this resolve is valid for — snapshotted at
    /// `speculate_at`, recomputed at `commit_deadline` to commit-or-squash.
    fn compute_basis(&self, params: &serde_json::Value, rctx: &dyn ResolverCtx) -> ContextHash;

    /// Start owned preparation. Copy required inputs from the committed view
    /// before returning; the future cannot borrow a changing timeline. Both this
    /// call and polling must be bounded and nonblocking. Output may be discarded.
    fn resolve(
        &self,
        params: &serde_json::Value,
        rctx: &dyn ResolverCtx,
    ) -> ResolveFuture;
}
