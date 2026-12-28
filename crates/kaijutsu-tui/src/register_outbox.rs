//! The register outbox: the vi register writes a key made reach the kernel
//! in the order they were made, and the key path never waits on one
//! (`docs/input.md`, "The vi editor and registers").
//!
//! One writer task sends each batch and waits for its answer before sending
//! the next, because the kernel applies writes in the order it receives
//! them.
//!
//! A batch the kernel refuses leaves the local registers ahead of the
//! kernel's. The writer then reads the kernel's copy, and [`land`] replaces
//! the local text registers with it and says so on the status line. A batch
//! that was not sent, or whose outcome is unknown, leaves the local registers
//! as they are: they may hold the only copy of a yank. No failed batch is
//! sent again, because a delete shifts the numbered ring and so writes are
//! not idempotent.
//!
//! Every other replacement of the local registers, after lost events or for
//! `:regpull`, goes through the writer too, so the copy is read only with
//! nothing queued and dropped if the registers changed since.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kaijutsu_client::{ActorHandle, CallError};
use kaijutsu_types::editor::{RegisterText, RegisterWrite};
use tokio::sync::mpsc;

use crate::app::App;

/// Why a batch may not be in the kernel's registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutError {
    /// The kernel answered that it did not take the batch.
    Refused(String),
    /// The batch was not sent, or no answer says what became of it.
    Unknown(String),
}

impl From<CallError> for PutError {
    fn from(error: CallError) -> Self {
        let answered = match &error {
            CallError::Refused(_) => true,
            // `Rpc` also carries a connection lost mid-call and local send
            // failures. Only an exception the kernel sent is marked remote,
            // and a remote disconnect says nothing about the batch.
            CallError::Rpc(message) => message.contains("remote exception:") && !message.contains("isconnected"),
            _ => false,
        };
        let message = error.to_string();
        if answered { Self::Refused(message) } else { Self::Unknown(message) }
    }
}

/// Where the writer sends batches: the kernel, or a test's stand-in.
pub trait RegisterSink: 'static {
    /// Send one batch to the kernel's copy of this player's registers.
    fn put(&self, writes: Vec<RegisterWrite>) -> impl Future<Output = Result<(), PutError>>;
    /// The kernel's copy of this player's text registers.
    fn get(&self) -> impl Future<Output = Result<Vec<RegisterText>, String>>;
}

impl RegisterSink for ActorHandle {
    fn put(&self, writes: Vec<RegisterWrite>) -> impl Future<Output = Result<(), PutError>> {
        let actor = self.clone();
        async move { actor.registers_put(writes).await.map_err(PutError::from) }
    }

    fn get(&self) -> impl Future<Output = Result<Vec<RegisterText>, String>> {
        let actor = self.clone();
        async move { actor.registers_get().await.map_err(|e| e.to_string()) }
    }
}

/// Why the writer has something to tell: failed batches, a refresh after
/// lost events, `:regpull`, or several of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owed {
    /// How many writes the failed batches held.
    pub writes: usize,
    /// The first refusal, or the first unsent or unknown outcome if any batch
    /// had one. Empty without a failed batch.
    pub error: String,
    /// Some batch was unsent or its outcome is unknown.
    unknown: bool,
    /// Kernel events lost, when a refresh was asked for after them.
    pub lost: Option<u64>,
    /// `:regpull` asked for the copy.
    pub pull: bool,
}

impl Owed {
    fn merge(&mut self, other: Owed) {
        self.writes += other.writes;
        if self.error.is_empty() || (other.unknown && !self.unknown) {
            self.error = other.error;
        }
        self.unknown |= other.unknown;
        if let Some(n) = other.lost {
            *self.lost.get_or_insert(0) += n;
        }
        self.pull |= other.pull;
    }
}

/// What [`land`] puts on the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub owed: Owed,
    /// The kernel's text registers, read with nothing queued behind them, or
    /// why they could not be read. `None` keeps the local registers.
    pub kernel: Option<Result<Vec<RegisterText>, String>>,
    /// How many messages the writer had taken when it read `kernel`.
    seen: u64,
    /// How many pushes had been applied when it asked for `kernel`.
    pushed: u64,
}

enum Outgoing {
    Put(Vec<RegisterWrite>),
    /// Read the kernel's copy.
    Read(Owed),
}

/// The sending half, held by the client. Sending never waits.
#[derive(Clone, Default)]
pub struct RegisterOutbox {
    /// `None` on a `default()` outbox: a client built for a test has no
    /// writer, and a send there fails loudly.
    tx: Option<mpsc::UnboundedSender<Outgoing>>,
    /// How many messages have been queued.
    queued: Arc<AtomicU64>,
    /// How many writes another client pushed have been applied.
    pushed: Arc<AtomicU64>,
}

impl RegisterOutbox {
    /// Queue `writes` behind everything already sent.
    pub fn send(&self, writes: Vec<RegisterWrite>) -> Result<(), String> {
        self.queue(Outgoing::Put(writes))
    }

    /// Ask for the kernel's copy to replace the local registers after `lost`
    /// events, some of which may have been other clients' writes.
    pub fn refresh_after_lost_events(&self, lost: u64) -> Result<(), String> {
        self.queue(Outgoing::Read(Owed { lost: Some(lost), ..Owed::default() }))
    }

    /// Ask for the kernel's copy to replace the local registers (`:regpull`).
    pub fn pull(&self) -> Result<(), String> {
        self.queue(Outgoing::Read(Owed { pull: true, ..Owed::default() }))
    }

    /// Another client's write was applied to the local registers: a copy
    /// asked for before now may lack it.
    pub fn note_push(&self) {
        self.pushed.fetch_add(1, Ordering::SeqCst);
    }

    fn queue(&self, outgoing: Outgoing) -> Result<(), String> {
        self.tx
            .as_ref()
            .ok_or_else(|| "no register writer is attached".to_string())?
            .send(outgoing)
            .map_err(|_| "the register writer stopped".to_string())?;
        self.queued.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Say on the status line what the writer has to tell, and replace the local
/// text registers with the kernel's copy when it brought one. A copy asked for
/// before writes queued or pushes applied since then lacks them, so it is read
/// again instead.
pub fn land(app: &mut App, report: Report) {
    app.send_register_writes();
    let Report { owed, kernel, seen, pushed } = report;
    let lost = owed.lost.map_or_else(String::new, |n| format!("{n} kernel events lost; "));
    let (writes, error) = (owed.writes, owed.error.clone());
    let refused = format!("{lost}{writes} register write(s) not saved by the kernel");
    let cells = match kernel {
        None => {
            let kept = if owed.lost.is_some() || owed.pull { "registers not refreshed; " } else { "" };
            app.note(format!(
                "{lost}{kept}{writes} register write(s) may not be shared (:regpull takes the kernel's copy): {error}"
            ));
            return;
        }
        Some(Ok(cells)) => cells,
        Some(Err(e)) => {
            app.note(if writes > 0 {
                format!("{refused}: {error}; reading its registers failed too: {e}; try :regpull")
            } else if owed.pull {
                format!("{lost}:regpull failed: {e}")
            } else {
                format!("{lost}registers not refreshed: {e}")
            });
            return;
        }
    };
    let puts = &app.register_puts;
    if puts.queued.load(Ordering::SeqCst) != seen || puts.pushed.load(Ordering::SeqCst) != pushed {
        if let Err(e) = puts.queue(Outgoing::Read(owed)) {
            app.note(format!("{lost}registers not refreshed: {e}"));
        }
        return;
    }
    let replaced = app.compose.replace_registers(&cells);
    app.note(match replaced {
        Ok(()) if writes > 0 => format!("{refused}, so registers were reset to its copy: {error}"),
        Ok(()) if owed.pull => format!("{lost}{} registers pulled from the kernel", cells.len()),
        Ok(()) => format!("{lost}registers refreshed from the kernel"),
        Err(e) if writes > 0 => format!("{refused}: {error}; its copy was refused here: {e}"),
        Err(e) if owed.pull => format!("{lost}:regpull refused the kernel's registers: {e}"),
        Err(e) => format!("{lost}registers not refreshed: {e}"),
    });
}

/// The writer: ends when every [`RegisterOutbox`] clone is dropped.
async fn write_all(
    sink: impl RegisterSink,
    mut rx: mpsc::UnboundedReceiver<Outgoing>,
    report_tx: mpsc::UnboundedSender<Report>,
    pushes: Arc<AtomicU64>,
) {
    let mut taken = 0;
    // What has not been reported yet.
    let mut owed: Option<Owed> = None;
    while let Some(outgoing) = rx.recv().await {
        taken += 1;
        let more = match outgoing {
            Outgoing::Put(writes) => {
                let count = writes.len();
                sink.put(writes).await.err().map(|error| {
                    let (error, unknown) = match error {
                        PutError::Refused(error) => (error, false),
                        PutError::Unknown(error) => (error, true),
                    };
                    Owed { writes: count, error, unknown, ..Owed::default() }
                })
            }
            Outgoing::Read(more) => Some(more),
        };
        if let Some(more) = more {
            owed.get_or_insert_default().merge(more);
        }
        // Report, and read the copy, only with nothing left to send: a copy
        // read earlier lacks a write the local registers hold.
        if !rx.is_empty() {
            continue;
        }
        let Some(unknown) = owed.as_ref().map(|owed| owed.unknown) else {
            continue;
        };
        let pushed = pushes.load(Ordering::SeqCst);
        let kernel = if unknown { None } else { Some(sink.get().await) };
        if !rx.is_empty() {
            continue;
        }
        if let Some(owed) = owed.take() {
            let _ = report_tx.send(Report { owed, kernel, seen: taken, pushed });
        }
    }
}

/// Start the writer on the current `LocalSet`. Reports come back on the
/// receiver.
pub fn spawn_local(sink: impl RegisterSink) -> (RegisterOutbox, mpsc::UnboundedReceiver<Report>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (report_tx, report_rx) = mpsc::unbounded_channel();
    let pushed = Arc::<AtomicU64>::default();
    tokio::task::spawn_local(write_all(sink, rx, report_tx, pushed.clone()));
    (RegisterOutbox { tx: Some(tx), queued: Arc::default(), pushed }, report_rx)
}

/// Start the writer on the multi-threaded Tokio runtime using an `ActorHandle`.
pub fn spawn(actor: ActorHandle) -> (RegisterOutbox, mpsc::UnboundedReceiver<Report>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (report_tx, report_rx) = mpsc::unbounded_channel();
    let pushed = Arc::<AtomicU64>::default();
    tokio::spawn(write_all(actor, rx, report_tx, pushed.clone()));
    (RegisterOutbox { tx: Some(tx), queued: Arc::default(), pushed }, report_rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_client::NotReadyReason;
    use kaijutsu_types::editor::{RegisterShape, RegisterWriteKind};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::time::Duration;

    fn delete(text: &str) -> RegisterWrite {
        RegisterWrite { kind: RegisterWriteKind::Delete, text: text.into(), shape: RegisterShape::Linewise }
    }

    #[derive(Clone, Default)]
    struct Recorder {
        seen: Rc<RefCell<Vec<Vec<RegisterWrite>>>>,
        /// What each `put` fails with, in order; a `put` past the end
        /// succeeds.
        fails: Rc<RefCell<VecDeque<CallError>>>,
        /// How often `get` was asked.
        gets: Rc<Cell<usize>>,
        /// What `get` answers.
        holds: Vec<RegisterText>,
    }

    impl RegisterSink for Recorder {
        fn put(&self, writes: Vec<RegisterWrite>) -> impl Future<Output = Result<(), PutError>> {
            self.seen.borrow_mut().push(writes);
            let fail = self.fails.borrow_mut().pop_front();
            async move {
                tokio::task::yield_now().await;
                fail.map_or(Ok(()), |e| Err(e.into()))
            }
        }

        fn get(&self) -> impl Future<Output = Result<Vec<RegisterText>, String>> {
            self.gets.set(self.gets.get() + 1);
            let holds = self.holds.clone();
            async move { Ok(holds) }
        }
    }

    fn refused() -> CallError {
        CallError::Rpc("Cap'n Proto error: Failed: remote exception: registers_put failed: refused".into())
    }

    fn not_ready() -> CallError {
        CallError::NotReady(NotReadyReason::Connecting { attempt: 1 })
    }

    fn timeout() -> CallError {
        CallError::Timeout(Duration::from_secs(1))
    }

    fn failing(fails: impl IntoIterator<Item = CallError>) -> Recorder {
        Recorder {
            fails: Rc::new(RefCell::new(fails.into_iter().collect())),
            holds: vec![cell('"', "kernel\n")],
            ..Recorder::default()
        }
    }

    /// Yank one line per failure, `one` then `two`, all queued before the
    /// writer runs; land the report; then `p` must paste the last yank.
    fn keeps_the_local_yank(fails: Vec<CallError>) {
        on_local_set(async move || {
            let yanks = &["one", "two"][..fails.len()];
            let sink = failing(fails);
            let (sent, gets) = (sink.seen.clone(), sink.gets.clone());
            let (outbox, mut failed) = spawn_local(sink);
            let mut app = App::new("t".to_string());
            app.register_puts = outbox;
            for yank in yanks {
                app.compose.yank_lines(yank);
                app.send_register_writes();
            }

            let report = failed.recv().await.expect("reported");
            assert_eq!((report.owed.writes, &report.kernel), (yanks.len(), &None));
            land(&mut app, report);

            app.compose.put().expect("put");
            assert_eq!(app.compose.text(), *yanks.last().expect("a yank"));
            assert_eq!((sent.borrow().len(), gets.get()), (yanks.len(), 0), "nothing resent or read");
            let note = app.notice().unwrap_or_default();
            assert!(note.contains("may not be shared") && note.contains(":regpull"), "{note:?}");
        });
    }

    #[test]
    fn a_batch_the_actor_was_not_ready_for_keeps_the_local_yank() {
        keeps_the_local_yank(vec![not_ready()]);
    }

    #[test]
    fn a_batch_that_timed_out_keeps_the_local_yank() {
        keeps_the_local_yank(vec![timeout()]);
    }

    #[test]
    fn a_run_of_refused_and_unsent_batches_keeps_the_local_yank() {
        keeps_the_local_yank(vec![refused(), not_ready()]);
        keeps_the_local_yank(vec![timeout(), refused()]);
    }

    /// Only an answer from the kernel is a refusal.
    #[test]
    fn a_lost_or_local_rpc_error_is_not_a_refusal() {
        assert!(matches!(PutError::from(refused()), PutError::Refused(_)));
        for message in [
            "Cap'n Proto error: Disconnected: Peer disconnected",
            "Cap'n Proto error: Disconnected: remote exception: gone",
            "Not connected to server",
            "Capability no longer valid",
        ] {
            assert!(matches!(PutError::from(CallError::Rpc(message.into())), PutError::Unknown(_)), "{message}");
        }
        for error in [not_ready(), timeout(), CallError::Shutdown, CallError::PermanentlyFailed("auth".into())] {
            assert!(matches!(PutError::from(error.clone()), PutError::Unknown(_)), "{error}");
        }
    }

    fn cell(name: char, text: &str) -> RegisterText {
        RegisterText { name, text: text.into(), shape: RegisterShape::Linewise }
    }

    fn on_local_set<T>(body: impl AsyncFnOnce() -> T) -> T {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        tokio::task::LocalSet::new().block_on(&rt, body())
    }

    /// Batches reach the sink in the order they were queued.
    #[test]
    fn batches_arrive_in_order() {
        let seen = on_local_set(async || {
            let sink = Recorder::default();
            let seen = sink.seen.clone();
            let (outbox, mut failed) = spawn_local(sink);
            outbox.send(vec![delete("one\n")]).expect("queued");
            outbox.send(vec![delete("two\n"), delete("three\n")]).expect("queued");
            drop(outbox);
            assert_eq!(failed.recv().await, None, "no failure, and the writer ended with its outbox");
            seen.take()
        });
        assert_eq!(seen, vec![vec![delete("one\n")], vec![delete("two\n"), delete("three\n")]]);
    }

    /// Refused batches come back once, with their size, the first reason and
    /// the kernel's copy; none is sent again.
    #[test]
    fn refused_batches_come_back_with_the_kernels_copy_and_are_not_resent() {
        let (failed, sent) = on_local_set(async || {
            let sink = failing([refused(), refused()]);
            let sent = sink.seen.clone();
            let (outbox, mut failed) = spawn_local(sink);
            outbox.send(vec![delete("one\n"), delete("two\n")]).expect("queued");
            outbox.send(vec![delete("three\n")]).expect("queued");
            (failed.recv().await.expect("reported"), sent.take())
        });
        assert_eq!(failed.owed.writes, 3);
        assert!(failed.owed.error.contains("registers_put failed"), "{}", failed.owed.error);
        assert_eq!(failed.kernel, Some(Ok(vec![cell('"', "kernel\n")])));
        assert_eq!(sent.len(), 2);
    }

    /// The local registers take the kernel's copy and the status line says so.
    #[test]
    fn a_refusal_resets_the_local_registers_to_the_kernels() {
        on_local_set(async || {
            let (outbox, mut failed) = spawn_local(failing([refused()]));
            let mut app = App::new("t".to_string());
            app.register_puts = outbox;
            app.compose.yank_lines("local");
            app.send_register_writes();

            land(&mut app, failed.recv().await.expect("reported"));

            app.compose.put().expect("put");
            assert_eq!(app.compose.text(), "kernel");
            let note = app.notice().unwrap_or_default();
            assert!(note.contains("not saved") && note.contains("reset"), "{note:?}");
        });
    }

    /// A copy read before a later write is not applied: the write would be
    /// lost here and kept by the kernel.
    #[test]
    fn a_copy_older_than_a_queued_write_is_read_again() {
        on_local_set(async || {
            let (outbox, mut failed) = spawn_local(failing([refused(), refused()]));
            let mut app = App::new("t".to_string());
            app.register_puts = outbox;
            app.compose.yank_lines("first");
            app.send_register_writes();
            let stale = failed.recv().await.expect("reported");
            app.compose.yank_lines("later");

            land(&mut app, stale);
            assert_eq!(app.notice(), None, "nothing was reset yet");
            let fresh = failed.recv().await.expect("read again");
            assert_eq!(fresh.owed.writes, 2, "both refused batches");
            land(&mut app, fresh);
            app.compose.put().expect("put");
            assert_eq!(app.compose.text(), "kernel");
        });
    }

    /// A refresh asked for while a yank is still queued reads the copy after
    /// the yank landed.
    #[test]
    fn a_refresh_reads_the_copy_after_the_queued_writes() {
        on_local_set(async || {
            let sink = failing([]);
            let (sent, gets) = (sink.seen.clone(), sink.gets.clone());
            let (outbox, mut reports) = spawn_local(sink);
            let mut app = App::new("t".to_string());
            app.register_puts = outbox;
            app.compose.yank_lines("local");
            app.send_register_writes();
            app.register_puts.refresh_after_lost_events(3).expect("queued");
            app.register_puts.pull().expect("queued");
            assert_eq!((sent.borrow().len(), gets.get()), (0, 0), "nothing read ahead of the yank");

            let report = reports.recv().await.expect("reported");
            assert_eq!((sent.borrow().len(), gets.get()), (1, 1), "one read for both");
            land(&mut app, report);
            let note = app.notice().unwrap_or_default();
            assert!(note.contains("3 kernel events lost") && note.contains("registers pulled"), "{note:?}");
        });
    }

    /// A copy read before a yank made since is not applied.
    #[test]
    fn a_refresh_older_than_a_later_yank_is_read_again() {
        on_local_set(async || {
            let sink = failing([]);
            let gets = sink.gets.clone();
            let (outbox, mut reports) = spawn_local(sink);
            let mut app = App::new("t".to_string());
            app.register_puts = outbox;
            app.register_puts.refresh_after_lost_events(1).expect("queued");
            let stale = reports.recv().await.expect("reported");
            app.compose.yank_lines("later");

            land(&mut app, stale);
            app.compose.put().expect("put");
            assert_eq!(app.compose.text(), "later", "the stale copy was not applied");
            land(&mut app, reports.recv().await.expect("read again"));
            assert_eq!(gets.get(), 2);
            assert!(app.notice().unwrap_or_default().contains("registers refreshed"));
        });
    }

    /// Another client's push applied after the copy was read is not undone by
    /// that copy.
    #[test]
    fn a_copy_older_than_an_applied_push_is_read_again() {
        on_local_set(async || {
            let sink = failing([]);
            let gets = sink.gets.clone();
            let (outbox, mut reports) = spawn_local(sink);
            let mut app = App::new("t".to_string());
            app.register_puts = outbox;
            app.register_puts.pull().expect("queued");
            let stale = reports.recv().await.expect("reported");
            app.apply_register_push(&delete("pushed\n"));

            land(&mut app, stale);
            assert_eq!(app.notice(), None, "nothing was replaced yet");
            app.compose.put().expect("put");
            assert_eq!(app.compose.text(), "pushed");
            land(&mut app, reports.recv().await.expect("read again"));
            assert_eq!(gets.get(), 2);
        });
    }

    /// A refresh behind a write that may not have landed keeps the local text.
    #[test]
    fn a_refresh_behind_an_unsent_write_keeps_the_local_yank() {
        on_local_set(async || {
            let sink = failing([not_ready()]);
            let gets = sink.gets.clone();
            let (outbox, mut reports) = spawn_local(sink);
            let mut app = App::new("t".to_string());
            app.register_puts = outbox;
            app.compose.yank_lines("local");
            app.send_register_writes();
            app.register_puts.refresh_after_lost_events(2).expect("queued");

            land(&mut app, reports.recv().await.expect("reported"));
            app.compose.put().expect("put");
            assert_eq!(app.compose.text(), "local");
            assert_eq!(gets.get(), 0);
            let note = app.notice().unwrap_or_default();
            assert!(note.contains("registers not refreshed") && note.contains("may not be shared"), "{note:?}");
        });
    }

    /// A client with no writer says so rather than dropping the writes.
    #[test]
    fn an_unattached_outbox_refuses() {
        assert!(RegisterOutbox::default().send(vec![delete("x\n")]).is_err());
    }
}
