use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity};

struct Event {
    name: &'static str,
    id: Option<String>,
    admission: Option<&'static str>,
    outcome: &'static str,
    duration: Duration,
}

/// Never wait for disk during registration or a request. On exit give the
/// writer a bounded opportunity to drain, even if the sink has stalled.
pub(crate) struct Audit {
    sender: Option<SyncSender<Event>>,
    drained: parking_lot::Mutex<Receiver<()>>,
}

impl Audit {
    pub(crate) fn from_env() -> Option<Self> {
        if std::env::var("OTEL_SDK_DISABLED").is_ok_and(|s| s.eq_ignore_ascii_case("true")) {
            return None;
        }
        let dir = std::env::var_os(kaijutsu_telemetry::FILE_DIR_ENV).filter(|d| !d.is_empty())?;
        Self::open(dir.into())
    }

    pub(crate) fn open(dir: PathBuf) -> Option<Self> {
        let (sender, events) = mpsc::sync_channel::<Event>(128);
        let (done, drained) = mpsc::channel();
        std::thread::Builder::new()
            .spawn(move || {
                let provider = kaijutsu_telemetry::file_logger_provider(&dir, "kaijutsu-kaishd");
                let logger = provider.logger("kaijutsu-kaishd");
                for event in events {
                    let mut record = logger.create_log_record();
                    record.set_severity_number(Severity::Info);
                    record.set_body(AnyValue::from(event.name));
                    record.add_attribute("outcome", event.outcome);
                    record.add_attribute("duration_us", event.duration.as_micros() as i64);
                    if let Some(admission) = event.admission {
                        record.add_attribute("admission", admission);
                    }
                    if let Some(id) = event.id {
                        record.add_attribute("request.id", id);
                    }
                    logger.emit(record);
                }
                let _ = provider.shutdown();
                let _ = done.send(());
            })
            .ok()?;
        Some(Self {
            sender: Some(sender),
            drained: parking_lot::Mutex::new(drained),
        })
    }

    fn emit(&self, event: Event) {
        if let Some(sender) = &self.sender {
            let _ = sender.try_send(event);
        }
    }

    pub(crate) fn registration(&self, start: Instant, ready: bool) {
        self.emit(Event {
            name: "kaishd.registration",
            id: None,
            admission: None,
            outcome: if ready { "success" } else { "failed" },
            duration: start.elapsed(),
        });
    }

    pub(crate) fn request(&self, start: Instant, id: &str, admitted: bool, success: bool) {
        // Accept both 32-digit hex IDs and canonical 36-char hyphenated UUIDv7 IDs.
        let valid_hex = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
        let valid_uuid = uuid::Uuid::parse_str(id).is_ok();
        self.emit(Event {
            name: "kaishd.request",
            id: (valid_hex || valid_uuid).then(|| id.to_owned()),
            admission: Some(if admitted { "admitted" } else { "refused" }),
            outcome: if success { "success" } else { "failed" },
            duration: start.elapsed(),
        });
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        drop(self.sender.take());
        let _ = self.drained.lock().recv_timeout(Duration::from_secs(1));
    }
}
