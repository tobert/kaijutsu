//! Keeps the policy's PCM devices open as they come and go.
//!
//! Every [`SCAN_INTERVAL`] the supervisor reads the sound-card listing and
//! reconciles it against [`DevicePolicy`]:
//!
//! - a wanted input that is present and closed is opened, and retried with
//!   backoff while it refuses;
//! - an open input whose stream errored, or that has delivered nothing for
//!   [`REOPEN_STALLED_AFTER`], is closed and reopened as a new generation;
//! - an input that vanished from the listing, or that the policy no longer
//!   wants, is closed;
//! - a card that came back under a new index is reopened at that index;
//! - the output the policy prefers among those present is handed to the
//!   scheduler, which opens and reopens it ([`crate::audio_sched`]).
//!
//! Until the first policy arrives nothing is opened, so a device the policy
//! excludes is never opened briefly at start.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::audio_sched::{OutputControl, STABLE_AFTER, reopen_delay};
use crate::devices::{DevicePolicy, OutputTarget, PcmEndpoint};

/// The input waits because the output on its card is not open yet.
/// The system output may land on any card, so while it is not open every
/// duplex input waits: playback must start before capture on a shared card.
fn output_waits(output: &crate::audio_sched::OutputStatus, chosen: Option<&str>, endpoint: &PcmEndpoint) -> bool {
    // The chosen system output counts before the scheduler has reported it.
    let device = output.device.as_deref().or(chosen.filter(|key| *key == crate::devices::SYSTEM_OUTPUT));
    output.state != "open"
        && (device.and_then(|key| key.rsplit_once(':')).is_some_and(|(card, _)| card == endpoint.card_id)
            || (device == Some(crate::devices::SYSTEM_OUTPUT) && endpoint.playback))
}
use crate::pcm_history::{PcmHistoryStore, PcmSourceState};
pub(crate) use crate::pcm_in::OpenState;

/// How often the listing is read. A rack switched on is playing within about
/// this long plus the device's own open time.
pub(crate) const SCAN_INTERVAL: Duration = Duration::from_millis(500);

/// An input with no frames for this long is reopened. Longer than the
/// health watch's 1 s stall bound, so a short hiccup only logs.
pub(crate) const REOPEN_STALLED_AFTER: Duration = Duration::from_secs(3);

/// A running input capture.
pub(crate) trait InputWorker: Send {
    /// Poll the open; the supervisor never blocks on one.
    fn open_state(&mut self, now: Instant) -> OpenState;
    /// The worker has exited (its stream errored).
    fn finished(&self) -> bool;
    fn shutdown(&mut self);
}

impl InputWorker for crate::pcm_in::PcmInputHandle {
    fn open_state(&mut self, now: Instant) -> OpenState { crate::pcm_in::PcmInputHandle::open_state(self, now) }
    fn finished(&self) -> bool { crate::pcm_in::PcmInputHandle::finished(self) }
    fn shutdown(&mut self) { crate::pcm_in::PcmInputHandle::shutdown(self) }
}

/// Reopens without a single frame after which an input is reported wedged:
/// some USB devices stop capturing until power-cycled, and no reopen helps.
pub(crate) const WEDGED_AFTER: u32 = 3;

/// Opens `endpoint` and retains it under the address given.
pub(crate) type InputOpener =
    Box<dyn FnMut(&PcmEndpoint, &str) -> Result<Box<dyn InputWorker>, String> + Send>;

/// The PCM store address of an endpoint's capture: `pcm:<card id>:<device>`.
pub(crate) fn input_address(endpoint: &PcmEndpoint) -> String {
    format!("pcm:{}", endpoint.key())
}

struct InputSlot {
    endpoint: PcmEndpoint,
    worker: Option<Box<dyn InputWorker>>,
    /// When the current worker's open completed; `None` while it opens.
    opened_at: Option<Instant>,
    /// Reopens for no first frame since the input last delivered.
    silent_reopens: u32,
    attempts: u32,
    retry_at: Instant,
    error: Option<String>,
}

impl InputSlot {
    /// Poll an open in progress. True once it is open; false while it opens
    /// or after it failed, which moves the worker to `draining` and backs off.
    fn poll_open(&mut self, key: &str, now: Instant, draining: &mut Draining) -> bool {
        let Some(worker) = &mut self.worker else { return false };
        match worker.open_state(now) {
            OpenState::Opening => false,
            OpenState::Open => {
                tracing::info!(device = key, id = self.endpoint.cpal_id(), "music input open");
                self.opened_at = Some(now);
                self.error = None;
                true
            }
            OpenState::Failed(error) => {
                if let Some(worker) = self.worker.take() {
                    drain(draining, &self.endpoint.card_id, worker);
                }
                self.attempts = self.attempts.saturating_add(1);
                let delay = reopen_delay(self.attempts);
                self.retry_at = now + delay;
                if self.attempts == 1 || self.attempts.is_multiple_of(5) {
                    tracing::warn!(device = key, attempts = self.attempts, retry_in_ms = delay.as_millis() as u64, "music input {key}: {error}");
                }
                self.error = Some(error);
                false
            }
        }
    }
}

/// Workers told to stop but not yet exited, by card. A timed-out open is
/// detached, not joined, so its thread may still be inside ALSA and could
/// still take the device; its card is not clear for playback until it exits.
type Draining = Vec<(String, Box<dyn InputWorker>)>;

/// Stop `worker`; keep it in `draining` until its thread has exited.
fn drain(draining: &mut Draining, card: &str, mut worker: Box<dyn InputWorker>) {
    worker.shutdown();
    if !worker.finished() {
        draining.push((card.to_string(), worker));
    }
}

/// Where the policy came from, for inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PolicySource {
    /// Not read yet: nothing is opened.
    Pending,
    /// No `audio.toml` exists; the built-in defaults apply.
    Default,
    /// Read from this config path.
    Config(String),
}

/// One device in the inventory's `devices` list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct DeviceReport {
    pub key: String,
    pub name: String,
    pub driver: String,
    pub capture: bool,
    pub playback: bool,
    /// Why the input is or is not captured: `included by '<pattern>'`,
    /// `excluded by '<pattern>'`, `not included`, `no capture`.
    pub input: String,
    /// `open`, `opening`, `retrying` or `closed`; absent when not wanted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_error: Option<String>,
    /// This is the output the policy chose.
    pub output: bool,
}

/// The supervisor's view, published for inventory each step.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DevicesReport {
    pub policy: PolicySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_error: Option<String>,
    pub devices: Vec<DeviceReport>,
    pub output: crate::audio_sched::OutputStatus,
}

impl Default for DevicesReport {
    fn default() -> Self {
        Self { policy: PolicySource::Pending, policy_error: None, scan_error: None, devices: Vec::new(), output: Default::default() }
    }
}

/// The policy as last read, shared between the config reader and the
/// supervisor. A read that fails to parse keeps the previous policy.
pub(crate) struct PolicySlot {
    inner: Mutex<(Option<DevicePolicy>, PolicySource, Option<String>)>,
    /// The MIDI half, pushed to the MIDI listener whenever a policy is set.
    midi_exclude: Arc<crate::devices::MidiExclude>,
}

impl PolicySlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new((None, PolicySource::Pending, None)), midi_exclude: Default::default() })
    }

    /// The retention the policy in force asks for, once one is read.
    pub(crate) fn retention(&self) -> Option<crate::devices::RetentionPolicy> {
        self.inner.lock().expect("policy lock poisoned").0.as_ref().map(|p| p.retention)
    }

    pub(crate) fn midi_exclude(&self) -> Arc<crate::devices::MidiExclude> {
        self.midi_exclude.clone()
    }

    pub(crate) fn set(&self, policy: DevicePolicy, source: PolicySource) {
        self.midi_exclude.set(policy.midi.exclude.clone());
        let mut inner = self.inner.lock().expect("policy lock poisoned");
        if inner.1 != source || inner.0.as_ref() != Some(&policy) {
            match &source {
                PolicySource::Config(path) => tracing::info!(?policy, "device policy from {path}"),
                _ => tracing::info!(?policy, "device policy: built-in defaults (no audio.toml)"),
            }
        }
        *inner = (Some(policy), source, None);
    }

    /// Record a bad or unreadable `audio.toml` without dropping the policy in
    /// force. True when the error is new, so the caller logs it once.
    pub(crate) fn refuse(&self, error: String) -> bool {
        let slot = &mut self.inner.lock().expect("policy lock poisoned").2;
        let new = slot.as_deref() != Some(error.as_str());
        *slot = Some(error);
        new
    }

    fn get(&self) -> (Option<DevicePolicy>, PolicySource, Option<String>) {
        self.inner.lock().expect("policy lock poisoned").clone()
    }
}

pub(crate) struct DeviceSupervisor {
    policy: Arc<PolicySlot>,
    pcm: Arc<Mutex<PcmHistoryStore>>,
    /// `None` when playback is disabled.
    output: Option<Arc<OutputControl>>,
    open_input: InputOpener,
    inputs: BTreeMap<String, InputSlot>,
    draining: Draining,
    report: Arc<Mutex<DevicesReport>>,
}

impl DeviceSupervisor {
    pub(crate) fn new(
        policy: Arc<PolicySlot>,
        pcm: Arc<Mutex<PcmHistoryStore>>,
        output: Option<Arc<OutputControl>>,
        open_input: InputOpener,
        report: Arc<Mutex<DevicesReport>>,
    ) -> Self {
        Self { policy, pcm, output, open_input, inputs: BTreeMap::new(), draining: Vec::new(), report }
    }

    /// One reconcile against the listing just read.
    pub(crate) fn step(&mut self, listing: Result<Vec<PcmEndpoint>, String>, now: Instant) {
        let (policy, source, policy_error) = self.policy.get();
        self.draining.retain(|(_, worker)| !worker.finished());
        let (present, scan_error) = match listing {
            Ok(present) => (present, None),
            // Keep what is open: a failed read says nothing about the devices.
            Err(error) => (self.inputs.values().map(|slot| slot.endpoint.clone()).collect(), Some(error)),
        };
        let Some(policy) = policy else {
            self.publish(None, &present, source, policy_error, scan_error);
            return;
        };
        // The PCM history keeps `retention.pcm` of each input. The rings are
        // resized in place, so a change keeps what they hold.
        let pcm_limits = crate::pcm_history::PcmHistoryLimits::for_retention(policy.retention.pcm());
        {
            let mut store = self.pcm.lock().expect("PCM observation lock poisoned");
            if store.limits() != pcm_limits {
                match store.set_limits(pcm_limits) {
                    Ok(()) => tracing::info!(seconds = pcm_limits.retention.as_secs(), source_bytes = pcm_limits.source_bytes, "PCM retention changed"),
                    Err(error) => tracing::warn!("PCM retention not applied: {error}"),
                }
            }
        }
        // With no listing, the output stays as it is.
        if let Some(output) = &self.output
            && scan_error.is_none()
        {
            output.want(policy.choose_output(&present));
        }
        // A card's playback starts before its capture: inputs on the output's
        // card wait for the output to be open, and are closed while it is not.
        let output_card = self.output.as_ref().and_then(|o| {
            let target = o.wanted()?;
            // The system output's card is not known, so it gates every
            // playback-capable input (card "*").
            let card = match &target {
                OutputTarget::Device(endpoint) => endpoint.card_id.clone(),
                OutputTarget::System => "*".to_string(),
            };
            Some((card, o.is_open(&target), target))
        });
        let wanted: BTreeMap<String, &PcmEndpoint> =
            policy.wanted_inputs(&present).into_iter().map(|e| (e.key(), e)).collect();

        let gone: Vec<String> = self.inputs.keys().filter(|key| !wanted.contains_key(*key)).cloned().collect();
        for key in gone {
            let mut slot = self.inputs.remove(&key).expect("key listed");
            if let Some(worker) = slot.worker.take() {
                let why = if present.iter().any(|e| e.key() == key) { "no longer wanted" } else { "device gone" };
                tracing::info!(device = key, "music input closed: {why}");
                drain(&mut self.draining, &slot.endpoint.card_id, worker);
            }
        }

        for (key, endpoint) in wanted {
            let slot = self.inputs.entry(key.clone()).or_insert_with(|| InputSlot {
                endpoint: endpoint.clone(), worker: None, opened_at: None, silent_reopens: 0, attempts: 0, retry_at: now, error: None,
            });
            if slot.endpoint != *endpoint {
                // Same card, new index: the open stream is on the old one.
                if let Some(worker) = slot.worker.take() {
                    tracing::info!(device = key, from = slot.endpoint.card_index, to = endpoint.card_index, "music input card renumbered; reopening");
                    drain(&mut self.draining, &slot.endpoint.card_id, worker);
                }
                slot.endpoint = endpoint.clone();
                slot.attempts = 0;
                slot.retry_at = now;
            }
            let address = input_address(endpoint);
            let output_first = output_card.as_ref().is_some_and(|(card, open, _)| {
                (*card == endpoint.card_id || (card == "*" && endpoint.playback)) && !open
            });
            if output_first {
                if let Some(worker) = slot.worker.take() {
                    tracing::info!(device = key, "music input closed while its card's output opens");
                    drain(&mut self.draining, &slot.endpoint.card_id, worker);
                    slot.opened_at = None;
                }
                continue;
            }
            if slot.worker.is_some() && slot.opened_at.is_none() && !slot.poll_open(&key, now, &mut self.draining) {
                continue;
            }
            if let Some(worker) = &mut slot.worker {
                let health = self.pcm.lock().expect("PCM observation lock poisoned").source_health(&address, now);
                let mut silent = false;
                let failed = if worker.finished() {
                    Some(health.and_then(|h| h.error).unwrap_or_else(|| "capture stopped".into()))
                } else {
                    match health {
                        Some(h) if matches!(h.state, PcmSourceState::Stalled | PcmSourceState::NoFirstFrame)
                            && h.idle >= REOPEN_STALLED_AFTER => {
                            silent = h.state == PcmSourceState::NoFirstFrame;
                            Some(h.error.unwrap_or_else(|| "not delivering".into()))
                        }
                        Some(h) if h.state == PcmSourceState::Flowing => {
                            slot.silent_reopens = 0;
                            // An input that dies soon after it opens keeps
                            // backing off; one that stayed up starts over.
                            if slot.opened_at.is_some_and(|at| now.saturating_duration_since(at) >= STABLE_AFTER) {
                                slot.attempts = 0;
                            }
                            None
                        }
                        _ => None,
                    }
                };
                if let Some(error) = failed {
                    if silent {
                        slot.silent_reopens = slot.silent_reopens.saturating_add(1);
                    }
                    if slot.silent_reopens == WEDGED_AFTER {
                        tracing::error!(device = key, "music input {key} has delivered no frames after {WEDGED_AFTER} reopens; it may need a power cycle");
                    } else if slot.silent_reopens < WEDGED_AFTER {
                        tracing::warn!(device = key, "music input failed: {error}; reopening");
                    }
                    let worker = slot.worker.take().expect("worker present");
                    drain(&mut self.draining, &slot.endpoint.card_id, worker);
                    slot.attempts = slot.attempts.saturating_add(1);
                    slot.retry_at = now + reopen_delay(slot.attempts);
                    slot.error = Some(error);
                    slot.opened_at = None;
                }
            }
            if slot.worker.is_none() && now >= slot.retry_at {
                match (self.open_input)(endpoint, &address) {
                    Ok(worker) => {
                        // Opening: polled now, and by later steps until it settles.
                        slot.worker = Some(worker);
                        slot.opened_at = None;
                        slot.poll_open(&key, now, &mut self.draining);
                    }
                    Err(error) => {
                        slot.attempts = slot.attempts.saturating_add(1);
                        let delay = reopen_delay(slot.attempts);
                        slot.retry_at = now + delay;
                        if slot.attempts == 1 || slot.attempts.is_multiple_of(5) {
                            tracing::warn!(device = key, attempts = slot.attempts, retry_in_ms = delay.as_millis() as u64, "{error}");
                        }
                        slot.error = Some(error);
                    }
                }
            }
        }
        if let (Some(output), Some((card, false, target))) = (&self.output, &output_card)
            && !self.inputs.values().any(|slot| slot.worker.is_some() && slot.endpoint.card_id == *card)
            && !self.draining.iter().any(|(draining, _)| draining == card)
        {
            output.set_card_clear(target.clone());
        }
        self.publish(Some(&policy), &present, source, policy_error, scan_error);
    }

    fn publish(&self, policy: Option<&DevicePolicy>, present: &[PcmEndpoint], source: PolicySource, policy_error: Option<String>, scan_error: Option<String>) {
        let output = self.output.as_ref().map(|o| o.status()).unwrap_or_default();
        let chosen = self.output.as_ref().and_then(|o| o.wanted()).map(|t| t.key());
        let devices = present.iter().map(|endpoint| {
            let key = endpoint.key();
            let input = match policy.map(|p| p.input_verdict(endpoint)) {
                None => "policy pending".to_string(),
                Some(Ok(pattern)) => format!("included by '{pattern}'"),
                Some(Err(why)) => why,
            };
            let slot = self.inputs.get(&key);
            DeviceReport {
                name: endpoint.display(),
                driver: endpoint.driver.clone(),
                capture: endpoint.capture,
                playback: endpoint.playback,
                input,
                input_state: slot.map(|s| match (&s.worker, &s.error) {
                    _ if s.silent_reopens >= WEDGED_AFTER && s.opened_at.is_none() => "wedged",
                    (Some(_), _) if s.opened_at.is_none() => "opening",
                    (Some(_), _) => "open",
                    _ if output_waits(&output, chosen.as_deref(), &s.endpoint) => "waiting for output",
                    (None, Some(_)) => "retrying",
                    (None, None) => "opening",
                }),
                input_attempts: slot.map(|s| s.attempts).filter(|n| *n > 0),
                input_error: slot.and_then(|s| match (&s.worker, &s.error) {
                    (None, _) if output_waits(&output, chosen.as_deref(), &s.endpoint) => output.error.as_ref()
                        .map(|e| format!("waiting for this card's output, which failed: {e}")),
                    (_, error) if s.silent_reopens >= WEDGED_AFTER => Some(format!(
                        "no frames after {} reopens ({}); power-cycle the device",
                        s.silent_reopens, error.as_deref().unwrap_or("not delivering"))),
                    (_, error) => error.clone(),
                }),
                output: chosen.as_deref() == Some(key.as_str()),
                key,
            }
        }).collect();
        *self.report.lock().expect("devices report lock poisoned") =
            DevicesReport { policy: source, policy_error, scan_error, devices, output };
    }

    pub(crate) fn shutdown(&mut self) {
        for (_, mut slot) in std::mem::take(&mut self.inputs) {
            if let Some(mut worker) = slot.worker.take() { worker.shutdown(); }
        }
        if let Some(output) = &self.output { output.want(None); }
    }
}

/// The supervisor's thread. Dropping it stops the thread, which closes every
/// device it opened.
pub(crate) struct SupervisorThread {
    stop: Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SupervisorThread {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            tracing::error!("device supervisor panicked");
        }
    }
}

/// Run the supervisor on its own thread, at normal priority, until dropped.
pub(crate) fn spawn(mut supervisor: DeviceSupervisor) -> Result<SupervisorThread, String> {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = stop.clone();
    let join = std::thread::Builder::new().name("kaijutsu-audio-devices".into()).spawn(move || {
        while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
            supervisor.step(crate::devices::scan(), Instant::now());
            std::thread::sleep(SCAN_INTERVAL);
        }
        supervisor.shutdown();
    }).map_err(|e| e.to_string())?;
    Ok(SupervisorThread { stop, join: Some(join) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::parse_asound;
    use std::sync::atomic::{AtomicBool, Ordering};

    const CARDS: &str = " 3 [Generic_1      ]: HDA-Intel - HD-Audio Generic
                      HD-Audio Generic at 0xde180000 irq 158
 6 [bluebox        ]: USB-Audio - 1010music bluebox
                      1010music 1010music bluebox at usb-0000:16:00.0-1, full speed
";
    const PCM: &str = "03-00: ALC1220 Analog : ALC1220 Analog : playback 1 : capture 1
06-00: USB Audio : USB Audio : playback 1 : capture 1
";

    fn rack_on() -> Vec<PcmEndpoint> { parse_asound(CARDS, PCM) }
    fn rack_off() -> Vec<PcmEndpoint> { rack_on().into_iter().filter(|e| e.card_id != "bluebox").collect() }

    struct FakeWorker { finished: Arc<AtomicBool>, shut: Arc<AtomicBool>, open: Arc<Mutex<OpenState>> }
    impl InputWorker for FakeWorker {
        fn open_state(&mut self, _now: Instant) -> OpenState { self.open.lock().unwrap().clone() }
        fn finished(&self) -> bool { self.finished.load(Ordering::SeqCst) }
        // A fake thread exits as soon as it is told to stop.
        fn shutdown(&mut self) { self.shut.store(true, Ordering::SeqCst); self.finished.store(true, Ordering::SeqCst); }
    }

    /// cpal id, address, and the worker's `finished` and `shut` flags.
    type Opened = (String, String, Arc<AtomicBool>, Arc<AtomicBool>);

    /// Records opens; refuses while `refuse` is set; hands out each worker's
    /// `finished` and `shut` flags.
    #[derive(Clone)]
    struct Opens {
        /// What each new worker's open reports until a test changes it.
        open: Arc<Mutex<OpenState>>,
        refuse: Arc<AtomicBool>,
        log: Arc<Mutex<Vec<Opened>>>,
    }

    impl Opens {
        fn opener(&self) -> InputOpener {
            let opens = self.clone();
            Box::new(move |endpoint: &PcmEndpoint, address: &str| {
                if opens.refuse.load(Ordering::SeqCst) {
                    return Err(format!("{} busy", endpoint.key()));
                }
                let (finished, shut) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
                opens.log.lock().unwrap().push((endpoint.cpal_id(), address.to_string(), finished.clone(), shut.clone()));
                Ok(Box::new(FakeWorker { finished, shut, open: opens.open.clone() }) as Box<dyn InputWorker>)
            })
        }
        fn count(&self) -> usize { self.log.lock().unwrap().len() }
        fn set_open(&self, state: OpenState) { *self.open.lock().unwrap() = state; }
        fn last(&self) -> Opened { self.log.lock().unwrap().last().unwrap().clone() }
    }

    impl Default for Opens {
        fn default() -> Self {
            Self { open: Arc::new(Mutex::new(OpenState::Open)), refuse: Default::default(), log: Default::default() }
        }
    }

    struct Rig {
        sup: DeviceSupervisor,
        opens: Opens,
        policy: Arc<PolicySlot>,
        output: Arc<OutputControl>,
        report: Arc<Mutex<DevicesReport>>,
        pcm: Arc<Mutex<PcmHistoryStore>>,
    }

    fn rig(policy: Option<&str>) -> Rig {
        rig_with(policy, !policy.is_some_and(|body| body.contains("prefer")))
    }

    fn rig_with(policy: Option<&str>, system_open: bool) -> Rig {
        let opens = Opens::default();
        let slot = PolicySlot::new();
        if let Some(body) = policy {
            slot.set(DevicePolicy::parse(body).unwrap(), PolicySource::Config("/config/client/default/audio.toml".into()));
        }
        let output = OutputControl::new();
        // The default policy sounds on the system output; tests that are not
        // about output ordering start with it open, as it is a moment after
        // start-up. Policies that name an output start with it closed.
        if system_open {
            output.want(Some(OutputTarget::System));
            output.mark_open_for_test();
        }
        let report = Arc::new(Mutex::new(DevicesReport::default()));
        let pcm = Arc::new(Mutex::new(PcmHistoryStore::default()));
        let sup = DeviceSupervisor::new(slot.clone(), pcm.clone(), Some(output.clone()), opens.opener(), report.clone());
        Rig { sup, opens, policy: slot, output, report, pcm }
    }

    fn device<'a>(report: &'a DevicesReport, key: &str) -> &'a DeviceReport {
        report.devices.iter().find(|d| d.key == key).unwrap()
    }

    #[test]
    fn nothing_opens_before_the_policy_is_read() {
        let mut r = rig_with(None, false);
        r.sup.step(Ok(rack_on()), Instant::now());
        assert_eq!(r.opens.count(), 0);
        assert_eq!(r.output.status().device, None);
        let report = r.report.lock().unwrap().clone();
        assert_eq!(report.policy, PolicySource::Pending);
        assert_eq!(device(&report, "bluebox:0").input, "policy pending");
        r.policy.set(DevicePolicy::default(), PolicySource::Default);
        r.sup.step(Ok(rack_on()), Instant::now());
        assert_eq!(r.opens.count(), 0, "the default policy's system output is not open yet");
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), Instant::now());
        assert_eq!(r.opens.count(), 1);
    }

    #[test]
    fn starting_with_the_rack_off_then_switching_it_on() {
        let mut r = rig(Some("[pcm.output]\nprefer = [\"bluebox\"]\n"));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_off()), t0);
        assert_eq!(r.opens.count(), 0, "the onboard codec is not included by default");
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert_eq!(r.opens.count(), 0, "the bluebox's playback must start before its capture");
        assert!(r.output.card_clear_for(&r.output.wanted().unwrap()), "the scheduler may open the output");
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 2);
        assert_eq!(r.opens.count(), 1);
        let (id, address, _, _) = r.opens.last();
        assert_eq!(id, "alsa:plughw:CARD=6,DEV=0");
        assert_eq!(address, "pcm:bluebox:0");
        let report = r.report.lock().unwrap().clone();
        let bluebox = device(&report, "bluebox:0");
        assert_eq!(bluebox.input, "included by 'usb-audio'");
        assert_eq!(bluebox.input_state, Some("open"));
        assert!(bluebox.output, "the preferred output is wanted from the scheduler");
        assert_eq!(device(&report, "Generic_1:0").input, "not included");
    }

    #[test]
    fn switching_the_rack_off_closes_the_input_and_releases_the_output() {
        let mut r = rig(Some("[pcm.output]\nprefer = [\"bluebox\"]\n"));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), t0);
        let (_, _, _, shut) = r.opens.last();
        assert_eq!(r.output.wanted().map(|t| t.key()), Some("bluebox:0".into()));
        r.sup.step(Ok(rack_off()), t0 + SCAN_INTERVAL);
        assert!(shut.load(Ordering::SeqCst));
        assert_eq!(r.output.wanted(), None, "no listed preference is present, so nothing sounds");
        // Back on: opened again once the output is, with no backoff left over.
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 2);
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 2);
        assert_eq!(r.opens.count(), 2);
    }

    #[test]
    fn a_renumbered_card_is_reopened_at_its_new_index() {
        let mut r = rig(Some(""));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        let (_, _, _, first_shut) = r.opens.last();
        let moved = parse_asound(&CARDS.replace(" 6 [bluebox", " 7 [bluebox"), &PCM.replace("06-00", "07-00"));
        r.sup.step(Ok(moved.clone()), t0 + SCAN_INTERVAL);
        assert!(first_shut.load(Ordering::SeqCst));
        r.sup.step(Ok(moved), t0 + SCAN_INTERVAL * 2);
        let (id, address, _, _) = r.opens.last();
        assert_eq!((id.as_str(), address.as_str()), ("alsa:plughw:CARD=7,DEV=0", "pcm:bluebox:0"));
    }

    #[test]
    fn a_refused_open_is_retried_with_backoff() {
        let mut r = rig(Some(""));
        r.opens.refuse.store(true, Ordering::SeqCst);
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        let report = r.report.lock().unwrap().clone();
        let bluebox = device(&report, "bluebox:0");
        assert_eq!(bluebox.input_state, Some("retrying"));
        assert_eq!(bluebox.input_error.as_deref(), Some("bluebox:0 busy"));
        assert_eq!(bluebox.input_attempts, Some(1));
        r.opens.refuse.store(false, Ordering::SeqCst);
        r.sup.step(Ok(rack_on()), t0 + Duration::from_millis(100));
        assert_eq!(r.opens.count(), 0, "still inside the backoff");
        r.sup.step(Ok(rack_on()), t0 + reopen_delay(1));
        assert_eq!(r.opens.count(), 1);
    }

    #[test]
    fn a_stream_that_errored_is_reopened() {
        let mut r = rig(Some(""));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        let (_, _, finished, _) = r.opens.last();
        finished.store(true, Ordering::SeqCst);
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert_eq!(r.opens.count(), 1, "the reopen waits out its backoff");
        assert_eq!(device(&r.report.lock().unwrap(), "bluebox:0").input_state, Some("retrying"));
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL + reopen_delay(1));
        assert_eq!(r.opens.count(), 2);
    }

    #[test]
    fn a_stalled_stream_is_reopened_after_the_bound() {
        let mut r = rig(Some(""));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        // The fake worker registers no watch; stand in for the real one.
        let format = kaijutsu_audio::PcmFormat { sample_rate: 48_000, channels: 2, sample_format: kaijutsu_audio::PcmSampleFormat::F32 };
        {
            let mut store = r.pcm.lock().unwrap();
            store.watch_started("pcm:bluebox:0", format, t0).unwrap();
            store.note_stream_playing("pcm:bluebox:0", t0);
        }
        r.sup.step(Ok(rack_on()), t0 + Duration::from_secs(2) + Duration::from_millis(500));
        assert_eq!(r.opens.count(), 1, "no first frame yet, but under the reopen bound");
        let (_, _, _, shut) = r.opens.last();
        r.sup.step(Ok(rack_on()), t0 + REOPEN_STALLED_AFTER + Duration::from_millis(1));
        assert!(shut.load(Ordering::SeqCst));
        let report = r.report.lock().unwrap().clone();
        assert!(device(&report, "bluebox:0").input_error.as_deref().is_some_and(|e| e.contains("no frames")), "{report:?}");
    }

    #[test]
    fn a_policy_change_closes_what_it_now_excludes() {
        let mut r = rig(Some(""));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        let (_, _, _, shut) = r.opens.last();
        r.policy.set(DevicePolicy::parse("[pcm.inputs]\nexclude = [\"bluebox\"]\n").unwrap(), PolicySource::Default);
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert!(shut.load(Ordering::SeqCst));
        assert_eq!(device(&r.report.lock().unwrap(), "bluebox:0").input, "excluded by 'bluebox'");
    }

    #[test]
    fn setting_a_policy_pushes_its_midi_exclusions() {
        let r = rig(None);
        let exclude = r.policy.midi_exclude();
        assert_eq!(exclude.hit("KeyStep Pro", "KeyStep Pro MIDI 1"), None);
        r.policy.set(DevicePolicy::parse("[midi]\nexclude = [\"keystep\"]\n").unwrap(), PolicySource::Default);
        assert_eq!(exclude.hit("KeyStep Pro", "KeyStep Pro MIDI 1").as_deref(), Some("keystep"));
        r.policy.set(DevicePolicy::default(), PolicySource::Default);
        assert_eq!(exclude.hit("KeyStep Pro", "KeyStep Pro MIDI 1"), None);
    }

    #[test]
    fn a_failed_listing_read_keeps_what_is_open() {
        // HDMI is a playback-only output and not an input: a rebuilt listing
        // of open inputs alone would lose it.
        let mut r = rig(Some("[pcm.output]\nprefer = [\"hdmi\"]\n"));
        let cards = format!("{CARDS} 0 [PCH            ]: HDA-Intel - HDA Intel PCH\n                      HDA Intel PCH at 0xde800000 irq 160\n");
        let pcm = format!("{PCM}00-03: HDMI 0 : HDMI 0 : playback 1\n");
        let t0 = Instant::now();
        r.sup.step(Ok(parse_asound(&cards, &pcm)), t0);
        assert_eq!(r.output.wanted().map(|t| t.key()), Some("PCH:3".into()));
        let (_, _, _, shut) = r.opens.last();
        r.sup.step(Err("cannot read /proc/asound/cards".into()), t0 + SCAN_INTERVAL);
        assert!(!shut.load(Ordering::SeqCst));
        assert_eq!(r.output.wanted().map(|t| t.key()), Some("PCH:3".into()), "the output is left alone too");
        assert!(r.report.lock().unwrap().scan_error.is_some());
    }

    #[test]
    fn an_input_that_dies_soon_after_opening_keeps_backing_off() {
        let mut r = rig(Some(""));
        let format = kaijutsu_audio::PcmFormat { sample_rate: 48_000, channels: 2, sample_format: kaijutsu_audio::PcmSampleFormat::F32 };
        let mut now = Instant::now();
        for expected in 1..=3u32 {
            r.sup.step(Ok(rack_on()), now);
            let (_, _, finished, _) = r.opens.last();
            {
                // Delivering, as a real worker would after its first block.
                let mut store = r.pcm.lock().unwrap();
                store.watch_started("pcm:bluebox:0", format, now).unwrap();
                store.note_stream_playing("pcm:bluebox:0", now);
                store.note_block_received("pcm:bluebox:0", now);
            }
            r.sup.step(Ok(rack_on()), now + Duration::from_millis(10));
            assert_eq!(device(&r.report.lock().unwrap(), "bluebox:0").input_error, None, "a fresh open clears the old error");
            finished.store(true, Ordering::SeqCst);
            r.pcm.lock().unwrap().watch_stopped("pcm:bluebox:0", now, Some("stream error".into()));
            r.sup.step(Ok(rack_on()), now + Duration::from_millis(20));
            let report = r.report.lock().unwrap().clone();
            assert_eq!(device(&report, "bluebox:0").input_attempts, Some(expected));
            now += Duration::from_millis(20) + reopen_delay(expected);
        }
    }

    #[test]
    fn a_system_output_gates_every_duplex_capture_until_it_is_open() {
        // The system default may land on any card, so playback could start on
        // a captured card after its capture opened: the known wedge. Until
        // the system output is open, duplex inputs stay closed.
        let mut r = rig(Some("[pcm.output]\nprefer = [\"system\"]\n"));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        assert_eq!(r.opens.count(), 0, "capture waits for the system output");
        assert_eq!(device(&r.report.lock().unwrap(), "bluebox:0").input_state, Some("waiting for output"));
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert_eq!(r.opens.count(), 1);
        let (_, _, _, shut) = r.opens.last();
        // The system output drops and has to reopen: capture closes first.
        r.output.set_state_for_test("waiting");
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 2);
        assert!(shut.load(Ordering::SeqCst), "capture closes so playback can start first");
    }

    #[test]
    fn an_output_reopening_on_the_inputs_card_closes_them_first() {
        let mut r = rig(Some("[pcm.output]\nprefer = [\"bluebox\"]\n"));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), t0);
        let (_, _, _, shut) = r.opens.last();
        assert!(!shut.load(Ordering::SeqCst));
        // The scheduler lost the stream and is waiting to reopen it.
        r.output.set_state_for_test("waiting");
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert!(shut.load(Ordering::SeqCst), "capture closes so playback can start first");
        assert!(r.output.card_clear_for(&r.output.wanted().unwrap()));
        assert_eq!(device(&r.report.lock().unwrap(), "bluebox:0").input_state, Some("waiting for output"));
    }

    #[test]
    fn a_renumbered_output_card_reopens_its_playback_before_capture() {
        let mut r = rig(Some("[pcm.output]\nprefer = [\"bluebox\"]\n"));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), t0);
        assert_eq!(r.opens.count(), 1);
        // Card 6 comes back as card 7. The scheduler still holds the card-6
        // stream (state "open"), but that is not the output now wanted.
        let moved = parse_asound(&CARDS.replace(" 6 [bluebox", " 7 [bluebox"), &PCM.replace("06-00", "07-00"));
        r.sup.step(Ok(moved), t0 + SCAN_INTERVAL);
        assert_eq!(r.opens.count(), 1, "capture at the new index waits for playback there");
    }

    #[test]
    fn a_detached_open_on_the_output_card_holds_the_clear_until_it_exits() {
        let mut r = rig(Some("[pcm.output]\nprefer = [\"bluebox\"]\n"));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        r.output.mark_open_for_test();
        r.sup.step(Ok(rack_on()), t0);
        // The output is lost; the input's thread ignores the stop (stuck in
        // an ALSA open), so it drains instead of exiting.
        let (_, _, finished, shut) = r.opens.last();
        r.sup.draining.clear();
        r.output.set_state_for_test("waiting");
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert!(shut.load(Ordering::SeqCst));
        finished.store(false, Ordering::SeqCst);
        // Put it back as a still-running detached worker.
        r.sup.draining.push(("bluebox".into(), Box::new(FakeWorker {
            finished: finished.clone(), shut: shut.clone(), open: Arc::new(Mutex::new(OpenState::Open)),
        })));
        r.output.want(None);
        r.output.want(Some(OutputTarget::Device(rack_on().into_iter().find(|e| e.card_id == "bluebox").unwrap())));
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 2);
        assert!(!r.output.card_clear_for(&r.output.wanted().unwrap()), "the stuck open could still take the card");
        finished.store(true, Ordering::SeqCst);
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 3);
        assert!(r.output.card_clear_for(&r.output.wanted().unwrap()));
    }

    #[test]
    fn inputs_on_other_cards_do_not_wait() {
        let mut r = rig(Some("[pcm.inputs]\ninclude = [\"*\"]\n[pcm.output]\nprefer = [\"bluebox\"]\n"));
        r.sup.step(Ok(rack_on()), Instant::now());
        let opened: Vec<String> = r.opens.log.lock().unwrap().iter().map(|o| o.1.clone()).collect();
        assert_eq!(opened, ["pcm:Generic_1:0"], "the onboard input opens; the bluebox's waits for its output");
    }

    #[test]
    fn a_slow_open_blocks_nothing_and_a_failed_one_backs_off() {
        let mut r = rig(Some("[pcm.inputs]\ninclude = [\"*\"]\n"));
        r.opens.set_open(OpenState::Opening);
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        assert_eq!(r.opens.count(), 2, "both inputs start opening in one step");
        assert_eq!(device(&r.report.lock().unwrap(), "bluebox:0").input_state, Some("opening"));
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert_eq!(r.opens.count(), 2, "an open in progress is polled, not restarted");
        r.opens.set_open(OpenState::Failed("did not open within 5 s".into()));
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 2);
        let report = r.report.lock().unwrap().clone();
        let bluebox = device(&report, "bluebox:0");
        assert_eq!(bluebox.input_state, Some("retrying"));
        assert_eq!(bluebox.input_error.as_deref(), Some("did not open within 5 s"));
        r.opens.set_open(OpenState::Open);
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL * 2 + reopen_delay(1));
        assert_eq!(r.opens.count(), 4);
        assert_eq!(device(&r.report.lock().unwrap(), "bluebox:0").input_state, Some("open"));
    }

    #[test]
    fn an_input_that_never_delivers_is_reported_wedged() {
        let mut r = rig(Some(""));
        let format = kaijutsu_audio::PcmFormat { sample_rate: 48_000, channels: 2, sample_format: kaijutsu_audio::PcmSampleFormat::F32 };
        let mut now = Instant::now();
        for _ in 0..WEDGED_AFTER {
            r.sup.step(Ok(rack_on()), now);
            {
                let mut store = r.pcm.lock().unwrap();
                let _ = store.watch_started("pcm:bluebox:0", format, now);
                store.note_stream_playing("pcm:bluebox:0", now);
            }
            now += REOPEN_STALLED_AFTER + Duration::from_millis(1);
            r.sup.step(Ok(rack_on()), now);
            r.pcm.lock().unwrap().watch_stopped("pcm:bluebox:0", now, None);
            now += reopen_delay(WEDGED_AFTER) + Duration::from_millis(1);
        }
        let report = r.report.lock().unwrap().clone();
        let bluebox = device(&report, "bluebox:0");
        assert_eq!(bluebox.input_state, Some("wedged"), "{report:?}");
        assert!(bluebox.input_error.as_deref().is_some_and(|e| e.contains("power-cycle")), "{report:?}");
    }

    #[test]
    fn pcm_retention_follows_the_policy_without_reopening_inputs() {
        let mut r = rig(Some(""));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        assert_eq!(r.pcm.lock().unwrap().limits().retention.as_secs(), 300, "five minutes by default");
        assert!(r.pcm.lock().unwrap().limits().source_bytes >= 300 * 384_000, "room for 5 min of 48 kHz stereo f32");
        let (_, _, _, shut) = r.opens.last();
        r.policy.set(DevicePolicy::parse("[retention]\npcm_minutes = 15\n").unwrap(), PolicySource::Default);
        r.sup.step(Ok(rack_on()), t0 + SCAN_INTERVAL);
        assert_eq!(r.pcm.lock().unwrap().limits().retention.as_secs(), 900);
        assert!(!shut.load(Ordering::SeqCst), "rings resize in place; the input keeps its history");
        assert_eq!(r.opens.count(), 1);
    }

    #[test]
    fn a_failed_listing_read_never_closes_inputs() {
        let mut r = rig(Some(""));
        let t0 = Instant::now();
        r.sup.step(Ok(rack_on()), t0);
        let (_, _, _, shut) = r.opens.last();
        r.sup.step(Err("cannot read /proc/asound/pcm".into()), t0 + SCAN_INTERVAL);
        assert!(!shut.load(Ordering::SeqCst));
    }
}
