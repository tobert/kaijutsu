//! Archives the contexts of finished subagents off the hook path, which has no
//! time to spare for a busy kernel. Each context has its own task, so one that
//! is slow or held delays no other. A failure that can pass is retried with a
//! doubling delay, a bounded number of times.
//!
//! The queue lives in this process. A reconnect does not lose it: a context id
//! outlives the connection. A process exit does, after [`ArchiveQueue::drain`].

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kaijutsu_client::constants::{BACKOFF_BASE, BACKOFF_MAX};
use kaijutsu_client::{ActorHandle, ArchiveError, CallError};
use kaijutsu_types::{ContextId, RefusalKind};
use tokio::task::JoinSet;

/// Where a queued archive goes: the kernel, or a test's stand-in.
pub trait ArchiveSink: Send + Sync + 'static {
    /// Whether nothing is left to archive: the context is archived, or the
    /// kernel no longer lists it. A restarted kernel lists no archived context.
    fn is_archived(&self, id: ContextId) -> impl Future<Output = Result<bool, ArchiveError>> + Send;
    fn archive(&self, id: ContextId) -> impl Future<Output = Result<(), ArchiveError>> + Send;
}

impl ArchiveSink for ActorHandle {
    async fn is_archived(&self, id: ContextId) -> Result<bool, ArchiveError> {
        let contexts = self.list_contexts().await.map_err(ArchiveError::List)?;
        Ok(contexts.iter().find(|context| context.id == id).is_none_or(|context| context.archived))
    }

    async fn archive(&self, id: ContextId) -> Result<(), ArchiveError> {
        self.archive_context_from_parent(id).await
    }
}

/// How often a failing archive is tried, and how far apart.
#[derive(Debug, Clone, Copy)]
struct Retry {
    attempts: u32,
    first_delay: Duration,
    max_delay: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self { attempts: 8, first_delay: BACKOFF_BASE, max_delay: BACKOFF_MAX }
    }
}

/// Whether another attempt could end differently. A held archive runs when its
/// reviewer allows it, and asking again would only ask the reviewer again.
fn may_pass(error: &ArchiveError) -> bool {
    match error {
        ArchiveError::List(call) | ArchiveError::Call(call) => match call {
            CallError::Refused(refusal) => refusal.kind == RefusalKind::GateUnavailable,
            CallError::PermanentlyFailed(_) | CallError::Shutdown => false,
            CallError::NotReady(_) | CallError::Rpc(_) | CallError::Timeout(_) => true,
            CallError::Vfs { .. } => false,
        },
        ArchiveError::Unsettled(_) => true,
        ArchiveError::Refused(_) => false,
    }
}

/// Archive `id`, returning once it is archived or given up, which is logged.
async fn run(sink: impl ArchiveSink, id: ContextId, retry: Retry) {
    let context = id.short();
    let mut delay = retry.first_delay;
    for attempt in 1..=retry.attempts {
        // A call that timed out may have landed, and a cleared session
        // archives its children itself.
        let outcome = match sink.is_archived(id).await {
            Ok(true) => Ok(()),
            Ok(false) => sink.archive(id).await,
            Err(e) => Err(e),
        };
        let error = match outcome {
            Ok(()) => {
                tracing::info!(%context, attempt, "archived a finished subagent's context");
                return;
            }
            Err(error) => error,
        };
        if attempt == retry.attempts || !may_pass(&error) {
            tracing::error!(%context, attempt, "gave up archiving a finished subagent's context: {error}");
            return;
        }
        tracing::debug!(%context, attempt, ?delay, "could not archive a subagent's context yet: {error}");
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(retry.max_delay);
    }
}

/// The archives still running. Dropping the queue abandons them.
#[derive(Default)]
pub(crate) struct ArchiveQueue {
    tasks: Mutex<JoinSet<()>>,
    pending: Arc<Mutex<HashSet<ContextId>>>,
}

impl ArchiveQueue {
    /// Start archiving `id`. The caller has already written everything the
    /// context should hold, and queues each context once.
    pub(crate) fn push(&self, sink: impl ArchiveSink, id: ContextId) {
        self.push_with(sink, id, Retry::default());
    }

    fn push_with(&self, sink: impl ArchiveSink, id: ContextId, retry: Retry) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
        let pending = Arc::clone(&self.pending);
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            run(sink, id, retry).await;
            pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        });
    }

    /// Wait up to `timeout` for the queued archives, then abandon and log the
    /// rest.
    pub(crate) async fn drain(&self, timeout: Duration) {
        let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        if tokio::time::timeout(timeout, async { while tasks.join_next().await.is_some() {} }).await.is_ok() {
            return;
        }
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let left: Vec<String> = pending.iter().map(|id| id.short()).collect();
        tracing::error!(contexts = %left.join(", "), "exiting with finished subagents' contexts not archived");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use kaijutsu_types::Refusal;

    /// One scripted answer to an archive call.
    enum Answer {
        Done,
        Fail(ArchiveError),
        /// The call times out here but lands in the kernel.
        LandsLate,
        Never,
    }

    #[derive(Clone, Default)]
    struct Kernel(Arc<Mutex<State>>);

    #[derive(Default)]
    struct State {
        answers: VecDeque<Answer>,
        calls: u32,
        archived: bool,
    }

    impl Kernel {
        fn answering(answers: impl IntoIterator<Item = Answer>) -> Self {
            let kernel = Self::default();
            kernel.0.lock().unwrap().answers.extend(answers);
            kernel
        }

        fn state(&self) -> (u32, bool) {
            let state = self.0.lock().unwrap();
            (state.calls, state.archived)
        }
    }

    impl ArchiveSink for Kernel {
        async fn is_archived(&self, _: ContextId) -> Result<bool, ArchiveError> {
            Ok(self.0.lock().unwrap().archived)
        }

        async fn archive(&self, _: ContextId) -> Result<(), ArchiveError> {
            let answer = {
                let mut state = self.0.lock().unwrap();
                state.calls += 1;
                let answer = state.answers.pop_front().unwrap_or(Answer::Done);
                if matches!(answer, Answer::Done | Answer::LandsLate) {
                    state.archived = true;
                }
                answer
            };
            match answer {
                Answer::Done => Ok(()),
                Answer::Fail(error) => Err(error),
                Answer::LandsLate => Err(timed_out()),
                Answer::Never => std::future::pending().await,
            }
        }
    }

    fn timed_out() -> ArchiveError {
        ArchiveError::Call(CallError::Timeout(Duration::from_millis(1)))
    }

    fn refused(kind: RefusalKind) -> ArchiveError {
        ArchiveError::Call(CallError::Refused(Refusal { kind, reason: "no".into(), subject: String::new(), ask: None, remedy: None }))
    }

    const QUICK: Retry = Retry { attempts: 4, first_delay: Duration::from_millis(1), max_delay: Duration::from_millis(2) };

    async fn finish(kernel: &Kernel) {
        let queue = ArchiveQueue::default();
        queue.push_with(kernel.clone(), ContextId::new(), QUICK);
        queue.drain(Duration::from_secs(30)).await;
        assert!(queue.pending.lock().unwrap().is_empty(), "the archive did not settle");
    }

    #[tokio::test]
    async fn a_failure_that_can_pass_is_retried_until_it_does() {
        let kernel = Kernel::answering([
            Answer::Fail(timed_out()),
            Answer::Fail(ArchiveError::Unsettled("its archive lifecycle could not settle".into())),
            Answer::Fail(refused(RefusalKind::GateUnavailable)),
        ]);
        finish(&kernel).await;
        assert_eq!(kernel.state(), (4, true));
    }

    #[tokio::test]
    async fn an_archive_that_landed_is_not_sent_again() {
        let kernel = Kernel::answering([Answer::LandsLate]);
        finish(&kernel).await;
        assert_eq!(kernel.state(), (1, true));
    }

    #[tokio::test]
    async fn a_held_or_denied_archive_is_sent_once() {
        for kind in [RefusalKind::Pending, RefusalKind::Denied, RefusalKind::CapabilityDenied] {
            let kernel = Kernel::answering([Answer::Fail(refused(kind))]);
            finish(&kernel).await;
            assert_eq!(kernel.state(), (1, false), "{kind:?}");
        }
    }

    /// A held drift, a missing authority and a missing context do not change
    /// by waiting.
    #[tokio::test]
    async fn a_refusal_the_kernel_gave_is_sent_once() {
        let kernel = Kernel::answering([Answer::Fail(ArchiveError::Refused("kj context archive: refused".into()))]);
        finish(&kernel).await;
        assert_eq!(kernel.state(), (1, false));
    }

    #[tokio::test]
    async fn an_archive_that_keeps_failing_is_given_up() {
        let kernel = Kernel::answering((0..10).map(|_| Answer::Fail(timed_out())));
        finish(&kernel).await;
        assert_eq!(kernel.state(), (QUICK.attempts, false));
    }

    #[tokio::test]
    async fn drain_abandons_an_archive_that_does_not_finish() {
        let kernel = Kernel::answering([Answer::Never]);
        let queue = ArchiveQueue::default();
        let id = ContextId::new();
        queue.push_with(kernel.clone(), id, QUICK);
        queue.drain(Duration::from_millis(50)).await;
        assert!(queue.pending.lock().unwrap().contains(&id), "the abandoned archive is still named as pending");
    }
}
