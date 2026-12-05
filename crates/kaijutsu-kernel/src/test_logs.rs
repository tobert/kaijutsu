//! Capture what a test logs, to assert on a log line an operator will read.

use std::sync::{Arc, Mutex};

/// A buffer holding what the current thread logs until the guard drops. A
/// log line a task logs on another thread is not captured.
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    /// Everything logged so far.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

pub(crate) fn capture_logs() -> (Captured, tracing::subscriber::DefaultGuard) {
    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let sink = Sink(buffer.clone());
    let subscriber = tracing_subscriber::fmt().with_writer(move || sink.clone()).with_ansi(false).finish();
    (Captured(buffer), tracing::subscriber::set_default(subscriber))
}

/// Keep one permissive subscriber registered for the life of the process.
/// Without one, a thread that hits a callsite while no subscriber is set can
/// cache `Interest::never` for it, and a scoped subscriber on another thread
/// then races that cache and can miss the event. A registered dispatcher
/// keeps every callsite at least `sometimes`. It lives on a parked thread
/// because a scoped default is thread-bound, and so leaves the one global
/// default (`llm_stream::usage_tests`) free.
pub(crate) fn pin_interest() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let (ready, wait) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("pin-interest".into())
            .spawn(move || {
                let sub = tracing_subscriber::fmt().with_writer(std::io::sink).with_max_level(tracing::Level::TRACE).finish();
                let _guard = tracing::subscriber::set_default(sub);
                ready.send(()).ok();
                loop {
                    std::thread::park();
                }
            })
            .expect("spawn the interest-pinning thread");
        wait.recv().expect("the interest-pinning thread registered its subscriber");
        // Callsites another test hit first were cached `never`; recompute them.
        tracing::callsite::rebuild_interest_cache();
    });
}
