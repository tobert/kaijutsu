//! # 拍子木 Hyoushigi — kaijutsu's heart of time
//!
//! Hyoushigi is kaijutsu's timing substrate (`docs/time.md`): the engine that
//! gives every context a sense of *when*, a memory of *what already happened*,
//! and a machine for *staging what comes next*.
//!
//! Core contract:
//!
//! - A [`Cell`] is a position ([`Span`]), content ([`Body`]), and state ([`CellState`]).
//! - [`Resolver`] is the single capability trait; the scheduler is content-agnostic.
//! - Content type lives inside [`ContentRef`] (`hash + open-string mime`).

pub mod cell;
pub mod content;
pub mod engine;
pub mod materialize;
pub mod resolver;
pub mod work;

#[cfg(test)]
mod anticipation;

pub use cell::{Body, Cell, CellState, ContextQuery, Fallback, Recipe, ResolverId};
pub use content::{ContentRef, ContextHash};
pub use engine::{
    COMMITTED_RETENTION, CommittedCellSnapshot, FAILURE_RETENTION, FailureEvent, MaterializeAck,
    Recovery, ScheduleError, SeedError, SquashEvent, TickClock, Timeline, TimelineGapError,
};
pub use resolver::{ResolveError, ResolveFuture, Resolution, Resolver, ResolverCtx};
pub use work::{CostSample, Disposition, FallbackReason, Readiness, SampleOutcome, Timing, WorkId, WorkStatus};

// The CAS hash newtype is the cell-body contract's anchor; re-export it so callers
// don't reach into `kaijutsu-cas` for the common case.
pub use kaijutsu_cas::ContentHash;

// Logical timeline coordinates live in `kaijutsu-types` (so blocks can name them
// without a dependency cycle); re-export for convenience.
pub use kaijutsu_types::{Span, Tick, TickDelta};
