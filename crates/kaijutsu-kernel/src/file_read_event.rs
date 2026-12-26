//! The file-read event: one telemetry record each time a caller's read of a
//! file enters the kernel.
//!
//! It is a `tracing` event, so the existing OpenTelemetry layer exports it
//! and nothing is written to SQLite. Emission is fire-and-forget: it takes no
//! lock, does no I/O and cannot fail the read it describes. Call it once,
//! where the caller's bytes are produced (the shell's `MountBackend::read`,
//! the file tools, editor open, the disk side of `kj diff`, SFTP), and never
//! from the mount table, so the kernel's own reads of rc and config are not
//! counted.
//!
//! A site that has no identity emits what it has: a missing field is absent
//! from the event rather than filled with a stand-in principal.

use kaijutsu_types::{ContextId, PrincipalId};

/// Event target. A subscriber filters on it to route or drop these events.
pub const TARGET: &str = "kaijutsu_kernel::file_read";

/// The entry point a read arrived by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadRoute {
    /// The shell's `MountBackend::read` (`cat`, `grep`, redirects).
    Shell,
    /// The MCP file tool `read`.
    FileTool,
    /// An editor session opening a file.
    EditorOpen,
    /// The disk side of `kj diff`.
    KjDiff,
    /// An SFTP read.
    Sftp,
}

impl ReadRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::FileTool => "file tool",
            Self::EditorOpen => "editor open",
            Self::KjDiff => "kj diff",
            Self::Sftp => "sftp",
        }
    }
}

/// One read, described after the bytes were produced and before they are
/// returned to the caller.
pub struct FileRead<'a> {
    pub route: ReadRoute,
    pub path: &'a str,
    /// The bytes served to the caller: a ranged read passes the window it
    /// returned, so the size and hash describe what the caller saw.
    pub served: &'a [u8],
    /// The window asked for, as text (`lines 3-9`, `bytes 0+4096`); `None`
    /// for a whole-file read.
    pub range: Option<String>,
    pub performer: Option<PrincipalId>,
    pub requester: Option<PrincipalId>,
    pub context: Option<ContextId>,
    /// The file's VFS generation when the route knows it.
    pub generation: Option<u64>,
}

/// Whether anything is listening, so a caller can skip work that only the
/// event needs (a `getattr` for the generation).
pub fn enabled() -> bool {
    tracing::enabled!(target: TARGET, tracing::Level::INFO)
}

/// Emit the event. Hashes `served` only when a subscriber wants the event.
pub fn emit(read: &FileRead<'_>) {
    if !enabled() {
        return;
    }
    let hash = kaijutsu_cas::ContentHash::from_data(read.served);
    let performer = read.performer.map(|p| p.to_hex());
    let requester = read.requester.map(|p| p.to_hex());
    let context = read.context.map(|c| c.to_hex());
    tracing::info!(
        target: TARGET,
        route = read.route.as_str(),
        path = read.path,
        size = read.served.len() as u64,
        content_hash = %hash,
        range = read.range.as_deref(),
        performer = performer.as_deref(),
        requester = requester.as_deref(),
        context = context.as_deref(),
        generation = read.generation,
        "file read"
    );
}

/// A capture subscriber for tests: records every read event's fields.
#[cfg(test)]
pub(crate) mod capture {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::Layer;

    pub(crate) type Event = BTreeMap<String, String>;

    #[derive(Clone, Default)]
    pub(crate) struct Captured(Arc<Mutex<Vec<Event>>>);

    impl Captured {
        pub(crate) fn events(&self) -> Vec<Event> {
            self.0.lock().unwrap().clone()
        }
    }

    struct Fields<'a>(&'a mut Event);

    impl Visit for Fields<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_string(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    struct Sink(Captured);

    impl<S: tracing::Subscriber> Layer<S> for Sink {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            if event.metadata().target() != super::TARGET {
                return;
            }
            let mut fields = Event::new();
            event.record(&mut Fields(&mut fields));
            (self.0).0.lock().unwrap().push(fields);
        }
    }

    /// Install the capture for the current thread until the guard drops.
    /// Use on a current-thread runtime so the read and the capture share a thread.
    pub(crate) fn install() -> (Captured, tracing::subscriber::DefaultGuard) {
        // With only one dispatcher alive, a callsite's interest is cached from
        // whichever thread reaches it first, so a thread with no subscriber can
        // switch it off for this one. A second dispatcher that is never anyone's
        // default makes tracing consult them all.
        static SECOND: std::sync::LazyLock<tracing::Dispatch> =
            std::sync::LazyLock::new(|| tracing::Dispatch::new(tracing_subscriber::registry()));
        std::sync::LazyLock::force(&SECOND);
        let captured = Captured::default();
        let subscriber = tracing_subscriber::registry().with(Sink(captured.clone()));
        let guard = tracing::subscriber::set_default(subscriber);
        (captured, guard)
    }
}
