//! Writes done off the hook path: a session log's new blocks, and a typed
//! subagent's prompt and reply blocks, then its archive. A hook has no time to spare for a
//! busy or absent kernel, and a hook cut off by its budget loses what it was
//! awaiting. Each context's jobs run in the order queued, and one context's
//! slow job delays no other's. A failure that can pass is retried with a
//! doubling delay, a bounded number of times.
//!
//! The queue lives in this process. A reconnect does not lose it: a context id
//! outlives the connection. A process exit does, after [`MirrorQueue::drain`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kaijutsu_client::constants::{BACKOFF_BASE, BACKOFF_MAX};
use kaijutsu_client::{ActorHandle, ArchiveError, AuthorBlock, CallError};
use kaijutsu_types::{ContextId, RefusalKind};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Where queued jobs go: the kernel, or a test's stand-in.
pub trait MirrorSink: Send + Sync + 'static {
    /// Whether nothing is left to archive: the context is archived, or the
    /// kernel no longer lists it. A restarted kernel lists no archived context.
    fn is_archived(&self, id: ContextId) -> impl Future<Output = Result<bool, ArchiveError>> + Send;
    fn archive(&self, id: ContextId) -> impl Future<Output = Result<(), ArchiveError>> + Send;
    fn write(&self, block: AuthorBlock) -> impl Future<Output = Result<(), CallError>> + Send;
    /// Whether the newest block of this author and role in the context is
    /// this one.
    fn landed(&self, block: &AuthorBlock) -> impl Future<Output = Result<bool, CallError>> + Send;
}

impl MirrorSink for ActorHandle {
    async fn is_archived(&self, id: ContextId) -> Result<bool, ArchiveError> {
        let contexts = self.list_contexts().await.map_err(ArchiveError::List)?;
        Ok(contexts.iter().find(|context| context.id == id).is_none_or(|context| context.archived))
    }

    async fn archive(&self, id: ContextId) -> Result<(), ArchiveError> {
        self.archive_context_from_parent(id).await
    }

    async fn write(&self, block: AuthorBlock) -> Result<(), CallError> {
        self.author_block(block).await.map(drop)
    }

    async fn landed(&self, block: &AuthorBlock) -> Result<bool, CallError> {
        let blocks = self.get_all_blocks(block.context_id).await?;
        Ok(blocks
            .iter()
            .rfind(|b| b.author() == block.principal_id && b.role == block.role && b.kind == block.kind)
            .is_some_and(|b| b.content == block.content))
    }
}

/// How often a failing job is tried, and how far apart.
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

/// Write `block`, returning once it is written or given up, which is logged.
/// A call can fail after the kernel applied it, and a block has no
/// idempotency key, so each retry first reads whether it is there.
async fn run_write(sink: impl MirrorSink, block: AuthorBlock, retry: Retry) {
    let context = block.context_id.short();
    let mut delay = retry.first_delay;
    for attempt in 1..=retry.attempts {
        let outcome = match if attempt == 1 { Ok(false) } else { sink.landed(&block).await } {
            Ok(true) => Ok(()),
            Ok(false) => sink.write(block.clone()).await,
            Err(e) => Err(e),
        };
        let Err(error) = outcome else { return };
        if attempt == retry.attempts || !matches!(error, CallError::NotReady(_) | CallError::Rpc(_) | CallError::Timeout(_)) {
            tracing::error!(%context, attempt, role = ?block.role, "gave up writing a subagent's block: {error}");
            return;
        }
        tracing::debug!(%context, attempt, ?delay, "could not write a subagent's block yet: {error}");
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(retry.max_delay);
    }
}

/// What a resumed subagent can do about its context's queued archive.
#[derive(Default)]
struct Archive {
    /// Whether the context is archived. Held while an attempt is at the
    /// kernel, so a cancel waits out the one in flight.
    archived: tokio::sync::Mutex<bool>,
    cancel: CancellationToken,
}

/// Archive `id`, returning once it is archived, cancelled or given up, the
/// last of which is logged.
async fn run_archive(sink: impl MirrorSink, id: ContextId, retry: Retry, state: Arc<Archive>) {
    let context = id.short();
    let mut delay = retry.first_delay;
    for attempt in 1..=retry.attempts {
        let mut archived = state.archived.lock().await;
        if state.cancel.is_cancelled() {
            return;
        }
        // A call that timed out may have landed, and a cleared session
        // archives its children itself.
        let outcome = match sink.is_archived(id).await {
            Ok(true) => Ok(()),
            Ok(false) => sink.archive(id).await,
            Err(e) => Err(e),
        };
        let error = match outcome {
            Ok(()) => {
                *archived = true;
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
        drop(archived);
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = state.cancel.cancelled() => return,
        }
        delay = (delay * 2).min(retry.max_delay);
    }
}

/// The jobs still running. Dropping the queue abandons them.
#[derive(Default)]
pub(crate) struct MirrorQueue {
    tasks: Mutex<JoinSet<()>>,
    /// Per context, what the last job queued for it drops when it ends.
    tails: Mutex<HashMap<ContextId, oneshot::Receiver<()>>>,
    /// Unfinished jobs per context.
    pending: Arc<Mutex<HashMap<ContextId, u32>>>,
    /// The latest archive queued for each context.
    archives: Mutex<HashMap<ContextId, Arc<Archive>>>,
}

impl MirrorQueue {
    /// Write `block` after what is already queued for its context.
    pub(crate) fn write(&self, sink: impl MirrorSink, block: AuthorBlock) {
        self.push(block.context_id, run_write(sink, block, Retry::default()));
    }

    /// Archive `id` after what is already queued for it. The caller queues
    /// it after the context's last write, and again only after
    /// [`Self::cancel_archive`].
    pub(crate) fn archive(&self, sink: impl MirrorSink, id: ContextId) {
        self.archive_with(sink, id, Retry::default());
    }

    fn archive_with(&self, sink: impl MirrorSink, id: ContextId, retry: Retry) {
        let state = Arc::new(Archive::default());
        self.archives.lock().unwrap_or_else(|e| e.into_inner()).insert(id, Arc::clone(&state));
        self.push(id, run_archive(sink, id, retry, state));
    }

    /// Stop `id`'s queued archive, waiting for an attempt already at the
    /// kernel. `false` when the context is archived. Cutting this future off
    /// cancels nothing.
    pub(crate) async fn cancel_archive(&self, id: ContextId) -> bool {
        let state = self.archives.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
        let Some(state) = state else { return true };
        let archived = state.archived.lock().await;
        if !*archived {
            state.cancel.cancel();
        }
        !*archived
    }

    /// Run `job` after what is already queued for `id`.
    pub(crate) fn push(&self, id: ContextId, job: impl Future<Output = ()> + Send + 'static) {
        let (ended, tail) = oneshot::channel::<()>();
        let before = self.tails.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tail);
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()).entry(id).or_default() += 1;
        let pending = Arc::clone(&self.pending);
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            // Nothing is sent on the channel: it closes when that job ends.
            if let Some(before) = before {
                let _ = before.await;
            }
            job.await;
            let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(left) = pending.get_mut(&id) {
                *left -= 1;
                if *left == 0 {
                    pending.remove(&id);
                }
            }
            drop(ended);
        });
    }

    /// Wait up to `timeout` for what is queued for `id`. `false` when it is
    /// still running; it keeps running.
    pub(crate) async fn settle(&self, id: ContextId, timeout: Duration) -> bool {
        let (done, reached) = oneshot::channel::<()>();
        self.push(id, async move {
            let _ = done.send(());
        });
        tokio::time::timeout(timeout, reached).await.is_ok()
    }

    /// Wait up to `timeout` for the queued jobs, then abandon and log the
    /// rest.
    pub(crate) async fn drain(&self, timeout: Duration) {
        let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        if tokio::time::timeout(timeout, async { while tasks.join_next().await.is_some() {} }).await.is_ok() {
            return;
        }
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let left: Vec<String> = pending.keys().map(|id| id.short()).collect();
        tracing::error!(contexts = %left.join(", "), "exiting with mirrors unfinished");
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
        /// Failures the next writes return.
        writes: VecDeque<CallError>,
        /// Whether a write that returns a failure has been applied anyway.
        failed_writes_land: bool,
        /// The calls that reached the kernel, writes that failed left out.
        log: Vec<&'static str>,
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

    impl MirrorSink for Kernel {
        async fn is_archived(&self, _: ContextId) -> Result<bool, ArchiveError> {
            Ok(self.0.lock().unwrap().archived)
        }

        async fn archive(&self, _: ContextId) -> Result<(), ArchiveError> {
            let answer = {
                let mut state = self.0.lock().unwrap();
                state.calls += 1;
                state.log.push("archive");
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

        async fn write(&self, _: AuthorBlock) -> Result<(), CallError> {
            let answer = {
                let mut state = self.0.lock().unwrap();
                let answer = state.writes.pop_front();
                if answer.is_none() || state.failed_writes_land {
                    state.log.push("write");
                }
                answer
            };
            answer.map_or(Ok(()), Err)
        }

        async fn landed(&self, _: &AuthorBlock) -> Result<bool, CallError> {
            Ok(self.0.lock().unwrap().log.contains(&"write"))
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
        let queue = MirrorQueue::default();
        let id = ContextId::new();
        queue.archive_with(kernel.clone(), id, QUICK);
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

    fn block(id: ContextId) -> AuthorBlock {
        AuthorBlock::text(id, kaijutsu_types::PrincipalId::new(), kaijutsu_types::Role::Model, "reply")
    }

    #[tokio::test]
    async fn an_archive_waits_for_the_write_queued_before_it() {
        let kernel = Kernel::default();
        kernel.0.lock().unwrap().writes.push_back(CallError::Rpc("busy".into()));
        let queue = MirrorQueue::default();
        let id = ContextId::new();
        queue.push(id, run_write(kernel.clone(), block(id), QUICK));
        queue.archive_with(kernel.clone(), id, QUICK);
        queue.drain(Duration::from_secs(30)).await;
        assert_eq!(kernel.0.lock().unwrap().log, ["write", "archive"]);
    }

    #[tokio::test]
    async fn a_write_that_landed_is_not_sent_again() {
        let kernel = Kernel::default();
        {
            let mut state = kernel.0.lock().unwrap();
            state.failed_writes_land = true;
            state.writes.push_back(CallError::Rpc("connection lost".into()));
        }
        run_write(kernel.clone(), block(ContextId::new()), QUICK).await;
        assert_eq!(kernel.0.lock().unwrap().log, ["write"]);
    }

    #[tokio::test]
    async fn a_cancelled_archive_is_not_sent_again() {
        let kernel = Kernel::answering([Answer::Fail(timed_out())]);
        let queue = MirrorQueue::default();
        let id = ContextId::new();
        let slow = Retry { first_delay: Duration::from_secs(600), max_delay: Duration::from_secs(600), ..QUICK };
        queue.archive_with(kernel.clone(), id, slow);
        while kernel.state().0 == 0 {
            tokio::task::yield_now().await;
        }
        assert!(queue.cancel_archive(id).await);
        queue.drain(Duration::from_secs(30)).await;
        assert_eq!(kernel.state(), (1, false));
    }

    #[tokio::test]
    async fn cancelling_an_archive_that_is_done_says_so() {
        let kernel = Kernel::default();
        let queue = MirrorQueue::default();
        let id = ContextId::new();
        queue.archive_with(kernel.clone(), id, QUICK);
        while !kernel.state().1 {
            tokio::task::yield_now().await;
        }
        assert!(!queue.cancel_archive(id).await);
    }

    #[tokio::test]
    async fn drain_abandons_an_archive_that_does_not_finish() {
        let kernel = Kernel::answering([Answer::Never]);
        let queue = MirrorQueue::default();
        let id = ContextId::new();
        queue.archive_with(kernel.clone(), id, QUICK);
        queue.drain(Duration::from_millis(50)).await;
        assert!(queue.pending.lock().unwrap().contains_key(&id), "the abandoned archive is still named as pending");
    }
}
