//! Pure fixture for console bootstrap: inspect -> typed plan -> apply -> verify.
//! New first-run path only; legacy bootstrap defaults untouched. Public references
//! only: no private keys/credential values in status, actions or previews. A owns
//! approval; `apply_selected` applies one chosen action under the offline lock
//! after fresh checks. Tests use None/scripted models only, no real credentials,
//! and no legacy provider/key fallback.

pub const SYNTHETIC_HOST_PIN: &str = "SHA256:synthetic-host-pin";
pub const SYNTHETIC_IDENTITY: &str = "SHA256:synthetic-console-key";

#[derive(Clone, Debug, PartialEq, Eq)] pub struct DedicatedIdentity { pub fingerprint: String }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct BackendSpec { pub name: String, pub kind: String, pub model: String, pub credential: Option<String> }
#[derive(Clone, Debug, PartialEq, Eq)] pub enum ModelChoice { None, Selected(BackendSpec) }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct Request { pub root: String, pub observed_host_pin: Option<String>, pub identity: Option<DedicatedIdentity>, pub model: ModelChoice }
/// Host-side public references only. No private material or MCP keys live here.
#[derive(Clone, Debug, Default, PartialEq, Eq)] pub struct Profile { pub host_pin: Option<String>, pub identity: Option<DedicatedIdentity> }
/// Only User is sufficient for the root console; SpecializedMcp stays separate,
/// and pre-existing Unknown keys never promote, overwrite, or assist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum KeyRole { User, SpecializedMcp, Unknown }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct KeyBinding { pub fingerprint: String, pub principal: String, pub role: KeyRole }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct Character { pub name: String, pub principal: String, pub root: bool, pub retired: bool, pub seat: bool }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct Backend { pub name: String, pub kind: String, pub model: String, pub credential: Option<String> }
#[derive(Clone, Debug, Default, PartialEq, Eq)] pub struct Facts { pub characters: Vec<Character>, pub keys: Vec<KeyBinding>, pub backends: Vec<Backend>, pub found_credentials: Vec<String> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum Step { Pin, Identity, Root, Model, Roster }
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum StepState { Pending, Complete, NoModel, Blocked }
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocker {
    PinMismatch { recorded: String, observed: String }, IdentityMismatch { recorded: String, offered: String },
    Observation(String), AnotherRoot(String), Retired(String), KeyBoundElsewhere(String), CredentialMissing(String), ExistingBackendDiffers(String),
}
#[derive(Clone, Debug, PartialEq, Eq)] pub enum ModelStatus { NoModel, Selected { spec: BackendSpec, found: bool, configured: bool } }
#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum Readiness { NeedsSetup, ReadyNoModel, Ready }
/// Typed first-run status offered to A (enforcement) and B (rendering).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub host_pin: Option<String>, pub identity: Option<String>, pub root: Option<(String, String)>,
    pub roster: Option<String>, pub model: ModelStatus, pub steps: [(Step, StepState); 5],
    pub blockers: Vec<Blocker>, pub notes: Vec<String>, pub readiness: Readiness,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionKind {
    PinHost { pin: String }, RecordIdentity { fingerprint: String }, EnsureRoot { name: String, key_fingerprint: String },
    ConfigureBackend { spec: BackendSpec }, EnsureMinimumRoster { console: String },
}
#[derive(Clone, Debug, PartialEq, Eq)] pub struct Action { pub id: String, pub kind: ActionKind, pub requires_review: bool, pub preview: Vec<String> }
#[derive(Clone, Debug, PartialEq, Eq)] pub enum Refusal { PinMismatch { recorded: String, observed: String }, IdentityMismatch { recorded: String, offered: String }, Blocked(Vec<Blocker>) }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct Plan { pub status: Status, pub actions: Vec<Action>, pub refusal: Option<Refusal> }

fn valid_fp(v: &str) -> bool {
    v.strip_prefix("SHA256:").is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_graphic() && c != ':'))
}
fn valid_name(v: &str) -> bool {
    !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}
fn backend_matches(row: &Backend, spec: &BackendSpec) -> bool {
    row.name == spec.name && row.kind == spec.kind && row.model == spec.model && row.credential == spec.credential
}
fn action(id: String, kind: ActionKind, preview: Vec<String>) -> Action {
    Action { id, kind, requires_review: true, preview }
}

/// Inspect pure facts. Never writes, probes the network, or reads secrets.
pub fn inspect(profile: &Profile, request: &Request, facts: &Facts) -> Status {
    let (mut blockers, mut notes) = (Vec::new(), Vec::new());
    if !valid_name(&request.root) { blockers.push(Blocker::Observation("invalid root console name".into())); }
    let observed = match &request.observed_host_pin {
        Some(pin) if valid_fp(pin) => Some(pin.clone()),
        Some(_) => { blockers.push(Blocker::Observation("host observation is not a SHA256 fingerprint".into())); None }
        None => { blockers.push(Blocker::Observation("host observation missing; not pinning a guessed value".into())); None }
    };
    let mut pin_state = StepState::Blocked;
    if let Some(observed) = &observed {
        match &profile.host_pin {
            Some(rec) if rec == observed => pin_state = StepState::Complete,
            Some(rec) => blockers.push(Blocker::PinMismatch { recorded: rec.clone(), observed: observed.clone() }),
            None => pin_state = StepState::Pending,
        }
    }
    let offered = match &request.identity {
        Some(id) if valid_fp(&id.fingerprint) => Some(id.clone()),
        Some(_) => { blockers.push(Blocker::Observation("identity observation is not a SHA256 fingerprint".into())); None }
        None => { blockers.push(Blocker::Observation("identity observation missing; not guessing a key".into())); None }
    };
    let mut identity_state = StepState::Blocked;
    let effective_identity = match (&profile.identity, &offered) {
        (Some(rec), Some(off)) if rec.fingerprint == off.fingerprint => { identity_state = StepState::Complete; Some(rec.clone()) }
        (Some(rec), Some(off)) => { blockers.push(Blocker::IdentityMismatch { recorded: rec.fingerprint.clone(), offered: off.fingerprint.clone() }); None }
        (None, Some(off)) => { identity_state = StepState::Pending; Some(off.clone()) }
        _ => None,
    };
    let (mut root, mut root_state) = (None, StepState::Blocked);
    if let Some(identity) = &effective_identity {
        root_state = StepState::Pending;
        let key_fp = &identity.fingerprint;
        let others: Vec<String> = facts.characters.iter().filter(|c| c.root && !c.retired && c.name != request.root).map(|c| c.name.clone()).collect();
        let target = facts.characters.iter().find(|c| c.name == request.root);
        let binding = facts.keys.iter().find(|k| &k.fingerprint == key_fp);
        if !others.is_empty() { blockers.push(Blocker::AnotherRoot(others.join(", "))); root_state = StepState::Blocked; }
        else if target.is_some_and(|c| c.retired) { blockers.push(Blocker::Retired(request.root.clone())); root_state = StepState::Blocked; }
        else if let Some(b) = binding {
            let eligible = target.is_some_and(|c| c.principal == b.principal && b.role == KeyRole::User);
            if !eligible {
                let owner = facts.characters.iter().find(|c| c.principal == b.principal).map(|c| c.name.clone()).unwrap_or_else(|| b.principal.clone());
                blockers.push(Blocker::KeyBoundElsewhere(owner)); root_state = StepState::Blocked;
            } else if target.is_some_and(|c| c.root) {
                root_state = StepState::Complete; root = Some((request.root.clone(), key_fp.clone()));
            }
        }
    }
    if !facts.keys.iter().any(|k| k.role == KeyRole::SpecializedMcp) {
        notes.push("user key is sufficient for the console; separate MCP keys are recommended".into());
    }
    let mut extras: Vec<String> = facts.characters.iter().filter(|c| c.name != request.root).map(|c| c.name.clone()).collect();
    extras.sort();
    if !extras.is_empty() {
        notes.push(format!("existing characters left as they are: {} (minimum roster adds only the console)", extras.join(", ")));
    }
    let roster_ready = facts.characters.iter().any(|c| c.name == request.root && c.root && !c.retired && c.seat);
    let roster = roster_ready.then(|| request.root.clone());
    let roster_state = if roster_ready { StepState::Complete } else if root_state == StepState::Blocked { StepState::Blocked } else { StepState::Pending };
    let (model, model_state) = match &request.model {
        ModelChoice::None => {
            notes.push("no model selected: console stays usable with an explicit shell; choose a model later".into());
            (ModelStatus::NoModel, StepState::NoModel)
        }
        ModelChoice::Selected(spec) => {
            let mut blocked = false;
            if !valid_name(&spec.name) || !valid_name(&spec.kind) || !valid_name(&spec.model) {
                blockers.push(Blocker::Observation("invalid backend specification".into())); blocked = true;
            }
            let found = match &spec.credential {
                None => { notes.push(format!("backend '{}' is keyless; no credential needed", spec.name)); true }
                Some(r) if facts.found_credentials.contains(r) => { notes.push(format!("credential reference {r} found locally · not tested")); true }
                Some(r) => { blockers.push(Blocker::CredentialMissing(r.clone())); blocked = true; false }
            };
            let configured = match facts.backends.iter().find(|b| b.name == spec.name) {
                Some(row) if backend_matches(row, spec) => true,
                Some(_) => { blockers.push(Blocker::ExistingBackendDiffers(spec.name.clone())); blocked = true; false }
                None => false,
            };
            let state = if blocked { StepState::Blocked } else if configured { StepState::Complete } else { StepState::Pending };
            (ModelStatus::Selected { spec: spec.clone(), found, configured }, state)
        }
    };
    let steps = [(Step::Pin, pin_state), (Step::Identity, identity_state), (Step::Root, root_state), (Step::Model, model_state), (Step::Roster, roster_state)];
    let required = [pin_state, identity_state, root_state, roster_state].iter().all(|s| *s == StepState::Complete);
    let readiness = if !blockers.is_empty() || !required { Readiness::NeedsSetup }
        else if model_state == StepState::Complete { Readiness::Ready }
        else if model_state == StepState::NoModel { Readiness::ReadyNoModel } else { Readiness::NeedsSetup };
    Status { host_pin: profile.host_pin.clone(), identity: profile.identity.as_ref().map(|i| i.fingerprint.clone()),
        root, roster, model, steps, blockers, notes, readiness }
}

/// Typed actions for pending steps. Any blocker refuses the whole plan with no
/// actions, so a refusal cannot cause a partial write.
pub fn plan(profile: &Profile, request: &Request, facts: &Facts) -> Plan {
    let status = inspect(profile, request, facts);
    let refusal = if status.blockers.is_empty() { None }
        else if let Some(Blocker::PinMismatch { recorded, observed }) = status.blockers.iter().find(|b| matches!(b, Blocker::PinMismatch { .. })) {
            Some(Refusal::PinMismatch { recorded: recorded.clone(), observed: observed.clone() })
        } else if let Some(Blocker::IdentityMismatch { recorded, offered }) = status.blockers.iter().find(|b| matches!(b, Blocker::IdentityMismatch { .. })) {
            Some(Refusal::IdentityMismatch { recorded: recorded.clone(), offered: offered.clone() })
        } else { Some(Refusal::Blocked(status.blockers.clone())) };
    if refusal.is_some() { return Plan { status, actions: Vec::new(), refusal }; }
    let mut actions = Vec::new();
    if status.host_pin.is_none() {
        let pin = request.observed_host_pin.clone().expect("validated observation");
        actions.push(action("pin-host".into(), ActionKind::PinHost { pin: pin.clone() },
            vec![format!("record host pin {pin} in the local profile (public fingerprint only)")]));
    }
    if status.identity.is_none() {
        let fp = request.identity.as_ref().expect("validated identity").fingerprint.clone();
        actions.push(action(format!("record-identity:{fp}"), ActionKind::RecordIdentity { fingerprint: fp.clone() },
            vec![format!("record dedicated public identity {fp} in the local profile")]));
    }
    if status.root.is_none() {
        let key = status.identity.clone().or_else(|| request.identity.as_ref().map(|i| i.fingerprint.clone())).expect("validated identity");
        actions.push(action(format!("ensure-root:{}", request.root), ActionKind::EnsureRoot { name: request.root.clone(), key_fingerprint: key.clone() },
            vec![format!("init --as {} --key <public key {key}>", request.root)]));
    }
    if let ModelStatus::Selected { spec, configured: false, .. } = &status.model {
        let mut set = format!("kj backend set {} --kind {}", spec.name, spec.kind);
        match &spec.credential { Some(r) => set.push_str(&format!(" --api-key-ref {r}")), None => set.push_str(" --key-optional") }
        actions.push(action(format!("configure-backend:{}", spec.name), ActionKind::ConfigureBackend { spec: spec.clone() },
            vec![set, format!("kj backend model set {} {}", spec.name, spec.model)]));
    }
    if status.roster.is_none() {
        actions.push(action(format!("roster-minimum:{}", request.root), ActionKind::EnsureMinimumRoster { console: request.root.clone() },
            vec![format!("ensure minimum roster: console '{}' only; existing characters stay", request.root)]));
    }
    Plan { status, actions, refusal: None }
}

/// Synthetic mock state under an exclusive offline-lock flag.
#[derive(Clone, Debug, Default)]
pub struct MockState { pub profile: Profile, pub facts: Facts, pub locked: bool, pub mutations: Vec<String> }

impl MockState {
    fn require_lock(&self) -> Result<(), String> { if self.locked { Ok(()) } else { Err("offline lock not held".into()) } }
    fn lock(&mut self) -> Result<(), String> {
        if self.locked { return Err("offline lock already held".into()); } self.locked = true; Ok(())
    }
    fn unlock(&mut self) -> Result<(), String> {
        if !self.locked { return Err("offline lock not held".into()); } self.locked = false; Ok(())
    }
    fn set_host_pin(&mut self, pin: &str) -> Result<bool, String> {
        self.require_lock()?;
        match &self.profile.host_pin {
            Some(same) if same == pin => Ok(false), Some(_) => Err("host pin recorded differently".into()),
            None => { self.profile.host_pin = Some(pin.into()); self.mutations.push("set_host_pin".into()); Ok(true) }
        }
    }
    fn set_identity(&mut self, fp: &str) -> Result<bool, String> {
        self.require_lock()?;
        match &self.profile.identity {
            Some(same) if same.fingerprint == fp => Ok(false), Some(_) => Err("identity recorded differently".into()),
            None => { self.profile.identity = Some(DedicatedIdentity { fingerprint: fp.into() }); self.mutations.push("set_identity".into()); Ok(true) }
        }
    }
    fn ensure_root(&mut self, name: &str, key_fp: &str) -> Result<bool, String> {
        self.require_lock()?;
        if let Some(other) = self.facts.characters.iter().find(|c| c.root && !c.retired && c.name != name) {
            return Err(format!("another live root exists: {}", other.name));
        }
        let target = self.facts.characters.iter().position(|c| c.name == name);
        if target.is_some_and(|i| self.facts.characters[i].retired) { return Err(format!("character '{name}' is retired")); }
        let binding = self.facts.keys.iter().position(|k| k.fingerprint == key_fp);
        if let Some(i) = binding {
            let eligible = target.is_some_and(|t| self.facts.characters[t].principal == self.facts.keys[i].principal && self.facts.keys[i].role == KeyRole::User);
            if !eligible { return Err("key is bound elsewhere or not user-eligible; not relinking".into()); }
        }
        if target.is_some_and(|i| self.facts.characters[i].root) && binding.is_some() { return Ok(false); }
        let principal = match target {
            Some(i) => { self.facts.characters[i].root = true; self.facts.characters[i].principal.clone() }
            None => { let p = format!("principal:{name}"); self.facts.characters.push(Character { name: name.into(), principal: p.clone(), root: true, retired: false, seat: false }); p }
        };
        if binding.is_none() { self.facts.keys.push(KeyBinding { fingerprint: key_fp.into(), principal, role: KeyRole::User }); }
        self.mutations.push(format!("ensure_root:{name}")); Ok(true)
    }
    fn configure_backend(&mut self, spec: &BackendSpec) -> Result<bool, String> {
        self.require_lock()?;
        if let Some(existing) = self.facts.backends.iter().find(|b| b.name == spec.name) {
            return if backend_matches(existing, spec) { Ok(false) } else { Err("backend exists with different settings".into()) };
        }
        self.facts.backends.push(Backend { name: spec.name.clone(), kind: spec.kind.clone(), model: spec.model.clone(), credential: spec.credential.clone() });
        self.mutations.push(format!("configure_backend:{}", spec.name)); Ok(true)
    }
    fn ensure_minimum_roster(&mut self, console: &str) -> Result<bool, String> {
        self.require_lock()?;
        let Some(row) = self.facts.characters.iter_mut().find(|c| c.name == console) else { return Err(format!("root console '{console}' must exist")); };
        if !row.root { return Err(format!("'{console}' is not root")); }
        if row.seat { return Ok(false); }
        row.seat = true; self.mutations.push(format!("ensure_minimum_roster:{console}")); Ok(true)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum ApplyOutcome { Applied, AlreadySatisfied }
#[derive(Clone, Debug, PartialEq, Eq)] pub enum ApplyError { Refused(Refusal), StaleAction(String), Backend(String), NotVerified(Status) }
#[derive(Clone, Debug, PartialEq, Eq)] pub struct ApplyReport { pub action_id: String, pub outcome: ApplyOutcome, pub status: Status }

fn satisfied(status: &Status, kind: &ActionKind) -> bool {
    match kind {
        ActionKind::PinHost { pin } => status.host_pin.as_deref() == Some(pin),
        ActionKind::RecordIdentity { fingerprint } => status.identity.as_deref() == Some(fingerprint),
        ActionKind::EnsureRoot { name, key_fingerprint } => status.root.as_ref() == Some(&(name.clone(), key_fingerprint.clone())),
        ActionKind::ConfigureBackend { spec } => matches!(&status.model, ModelStatus::Selected { spec: s, configured: true, .. } if s == spec),
        ActionKind::EnsureMinimumRoster { console } => status.roster.as_deref() == Some(console),
    }
}

/// Apply one explicitly selected action under the offline lock, then verify.
/// Fresh checks stop a stale action applying to a changed pin/identity/profile.
pub fn apply_selected(state: &mut MockState, request: &Request, action: &Action) -> Result<ApplyReport, ApplyError> {
    if !action.requires_review { return Err(ApplyError::StaleAction(action.id.clone())); }
    if let Some(refusal) = plan(&state.profile, request, &state.facts).refusal { return Err(ApplyError::Refused(refusal)); }
    state.lock().map_err(ApplyError::Backend)?;
    let result = (|| {
        let fresh = plan(&state.profile, request, &state.facts);
        if let Some(refusal) = fresh.refusal { return Err(ApplyError::Refused(refusal)); }
        if !fresh.actions.iter().any(|planned| planned == action) {
            if satisfied(&fresh.status, &action.kind) { return Ok(ApplyReport { action_id: action.id.clone(), outcome: ApplyOutcome::AlreadySatisfied, status: fresh.status }); }
            return Err(ApplyError::StaleAction(action.id.clone()));
        }
        let applied = match &action.kind {
            ActionKind::PinHost { pin } => state.set_host_pin(pin),
            ActionKind::RecordIdentity { fingerprint } => state.set_identity(fingerprint),
            ActionKind::EnsureRoot { name, key_fingerprint } => state.ensure_root(name, key_fingerprint),
            ActionKind::ConfigureBackend { spec } => state.configure_backend(spec),
            ActionKind::EnsureMinimumRoster { console } => state.ensure_minimum_roster(console),
        }.map_err(ApplyError::Backend)?;
        let after = plan(&state.profile, request, &state.facts);
        if after.refusal.is_some() || !satisfied(&after.status, &action.kind) { return Err(ApplyError::NotVerified(after.status)); }
        Ok(ApplyReport { action_id: action.id.clone(), outcome: if applied { ApplyOutcome::Applied } else { ApplyOutcome::AlreadySatisfied }, status: after.status })
    })();
    let unlock = state.unlock();
    result.and_then(|report| { unlock.map_err(ApplyError::Backend)?; Ok(report) })
}

/// Minimal typed fixture for A/B: synthetic identity and scripted model only.
pub mod fixture {
    use super::*;
    pub fn request_no_model() -> Request {
        Request { root: "console".into(), observed_host_pin: Some(SYNTHETIC_HOST_PIN.into()),
            identity: Some(DedicatedIdentity { fingerprint: SYNTHETIC_IDENTITY.into() }), model: ModelChoice::None }
    }
    pub fn request_scripted() -> Request {
        Request { model: ModelChoice::Selected(BackendSpec { name: "scripted".into(), kind: "mock".into(), model: "scripted-test".into(), credential: None }), ..request_no_model() }
    }
    pub fn status_no_model() -> Status { inspect(&Profile::default(), &request_no_model(), &Facts::default()) }
    pub fn plan_no_model() -> Plan { plan(&Profile::default(), &request_no_model(), &Facts::default()) }
    pub fn configuration_action() -> Action {
        plan(&Profile::default(), &request_scripted(), &Facts::default()).actions.into_iter()
            .find(|a| matches!(a.kind, ActionKind::ConfigureBackend { .. })).expect("scripted plan configures its backend")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Owned temp home: create_dir is exclusive; Drop removes only this owned dir.
    struct TempHome { path: PathBuf }
    impl TempHome {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            for _ in 0..128 {
                let path = std::env::temp_dir().join(format!("kj-c2-{}-{label}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create owned temp home: {e}"),
                }
            }
            panic!("could not allocate unique temp home");
        }
        fn path(&self) -> &Path { &self.path }
    }
    impl Drop for TempHome { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.path); } }

    fn snapshot(home: &TempHome) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(home.path()).unwrap()
            .map(|e| { let e = e.unwrap(); (e.file_name().to_string_lossy().into_owned(), fs::read(e.path()).unwrap()) }).collect();
        files.sort(); files
    }
    fn apply_next(state: &mut MockState, request: &Request) -> Option<ApplyReport> {
        let planned = plan(&state.profile, request, &state.facts);
        assert!(planned.refusal.is_none(), "{:?}", planned.refusal);
        let action = planned.actions.first()?.clone();
        let report = apply_selected(state, request, &action).unwrap();
        assert_eq!(report.outcome, ApplyOutcome::Applied, "{}", action.id);
        Some(report)
    }
    fn apply_all(state: &mut MockState, request: &Request) -> Status {
        let mut guard = 0;
        while apply_next(state, request).is_some() { guard += 1; assert!(guard < 16); }
        assert!(!state.locked, "offline lock released");
        plan(&state.profile, request, &state.facts).status
    }

    #[test]
    fn no_model_is_minimal_resumable_and_not_required() {
        let home = TempHome::new("no-model");
        let mut state = MockState::default();
        let request = fixture::request_no_model();
        let before = snapshot(&home);
        let initial = plan(&state.profile, &request, &state.facts);
        assert_eq!(snapshot(&home), before, "inspect/plan never write");
        assert!(state.mutations.is_empty() && initial.status.model == ModelStatus::NoModel);
        assert_eq!(initial.status.readiness, Readiness::NeedsSetup);
        assert_eq!(initial.actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["pin-host", "record-identity:SHA256:synthetic-console-key", "ensure-root:console", "roster-minimum:console"]);
        assert!(initial.actions.iter().all(|a| a.requires_review));
        for line in initial.actions.iter().flat_map(|a| &a.preview) {
            assert!(!line.contains("PRIVATE"));
            for shipped in ["senpai", "kohai", "banto", "judge"] { assert!(!line.contains(shipped), "no shipped roster: {line}"); }
        }
        (0..3).for_each(|_| { apply_next(&mut state, &request).unwrap(); });
        assert_eq!(plan(&state.profile, &request, &state.facts).actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["roster-minimum:console"]);
        assert_eq!(apply_selected(&mut state, &request, &initial.actions[0]).unwrap().outcome, ApplyOutcome::AlreadySatisfied);
        let status = apply_all(&mut state, &request);
        assert_eq!((status.readiness, status.steps[3]), (Readiness::ReadyNoModel, (Step::Model, StepState::NoModel)));
        assert_eq!(status.root, Some(("console".into(), SYNTHETIC_IDENTITY.into())));
        assert_eq!((state.facts.characters.len(), state.facts.keys.len(), state.facts.keys[0].role), (1, 1, KeyRole::User));
        assert!(plan(&state.profile, &request, &state.facts).actions.is_empty());
        assert_eq!(snapshot(&home), before);
        assert_eq!(fixture::status_no_model().readiness, Readiness::NeedsSetup);
        assert!(fixture::configuration_action().requires_review);
    }

    #[test]
    fn scripted_missing_credential_never_leaks_or_falls_back() {
        let home = TempHome::new("scripted");
        let secret = "sk-synthetic-DO-NOT-LEAK";
        fs::write(home.path().join("fake-secret.txt"), format!("{secret}\n")).unwrap();
        let before = snapshot(&home);
        let mut state = MockState::default();
        let request = fixture::request_scripted();
        let initial = plan(&state.profile, &request, &state.facts);
        let configure = initial.actions.iter().find(|a| matches!(a.kind, ActionKind::ConfigureBackend { .. })).unwrap();
        assert_eq!(configure.preview, ["kj backend set scripted --kind mock --key-optional", "kj backend model set scripted scripted-test"]);
        let rendered = format!("{:?} {:?}", initial.status, initial.actions);
        assert!(!rendered.contains(secret) && !rendered.contains("fake-secret.txt"));
        let status = apply_all(&mut state, &request);
        assert_eq!((status.readiness, state.facts.backends[0].credential.as_ref(), state.facts.characters.len()), (Readiness::Ready, None, 1));
        assert_eq!(snapshot(&home), before);
        let facts = Facts { found_credentials: vec!["SYNTHETIC_OTHER".into()], ..Facts::default() };
        let missing = Request {
            model: ModelChoice::Selected(BackendSpec { name: "scripted".into(), kind: "mock".into(), model: "scripted-test".into(), credential: Some("SYNTHETIC_SELECTED".into()) }),
            ..fixture::request_no_model()
        };
        let planned = plan(&state.profile, &missing, &facts);
        assert!(planned.actions.is_empty() && matches!(planned.refusal, Some(Refusal::Blocked(_))));
        assert!(planned.status.blockers.iter().any(|b| matches!(b, Blocker::CredentialMissing(r) if r == "SYNTHETIC_SELECTED")));
        assert!(!planned.status.notes.iter().any(|n| n.contains("no model selected") || n.contains("SYNTHETIC_OTHER")));
        let mut untouched = MockState::default();
        assert!(matches!(apply_selected(&mut untouched, &missing, &fixture::configuration_action()).unwrap_err(), ApplyError::Refused(Refusal::Blocked(_))));
        assert!(untouched.mutations.is_empty() && !untouched.locked);
        assert_eq!(snapshot(&home), before);
    }

    #[test]
    fn mismatched_pin_identity_stale_and_missing_observations_do_not_mutate() {
        let home = TempHome::new("mismatch");
        fs::write(home.path().join("host.txt"), b"synthetic marker\n").unwrap();
        let before = snapshot(&home);
        let mut state = MockState {
            profile: Profile { host_pin: Some("SHA256:recorded-host-pin".into()), identity: Some(DedicatedIdentity { fingerprint: SYNTHETIC_IDENTITY.into() }) },
            ..MockState::default()
        };
        let request = Request { observed_host_pin: Some("SHA256:different-host-pin".into()), ..fixture::request_no_model() };
        let planned = plan(&state.profile, &request, &state.facts);
        assert!(matches!(planned.refusal, Some(Refusal::PinMismatch { .. })) && planned.actions.is_empty());
        let stale = fixture::plan_no_model().actions[0].clone();
        assert!(matches!(apply_selected(&mut state, &request, &stale).unwrap_err(), ApplyError::Refused(Refusal::PinMismatch { .. })));
        assert_eq!(snapshot(&home), before);
        assert!(state.mutations.is_empty() && state.profile.host_pin.as_deref() == Some("SHA256:recorded-host-pin"));
        let mut state2 = MockState::default();
        let initial = plan(&state2.profile, &fixture::request_no_model(), &state2.facts);
        let old_root = initial.actions.iter().find(|a| matches!(a.kind, ActionKind::EnsureRoot { .. })).unwrap().clone();
        state2.profile = Profile { host_pin: Some(SYNTHETIC_HOST_PIN.into()), identity: Some(DedicatedIdentity { fingerprint: "SHA256:changed-identity".into() }) };
        let changed = Request { identity: Some(DedicatedIdentity { fingerprint: "SHA256:changed-identity".into() }), ..fixture::request_no_model() };
        assert!(matches!(apply_selected(&mut state2, &changed, &old_root).unwrap_err(), ApplyError::StaleAction(ref id) if id == "ensure-root:console"));
        assert!(matches!(apply_selected(&mut state2, &fixture::request_no_model(), &old_root).unwrap_err(), ApplyError::Refused(Refusal::IdentityMismatch { .. })));
        assert!(state2.mutations.is_empty());
        for request in [Request { observed_host_pin: None, ..fixture::request_no_model() }, Request { identity: None, ..fixture::request_no_model() }] {
            let planned = plan(&state2.profile, &request, &state2.facts);
            assert!(planned.actions.is_empty() && planned.status.blockers.iter().any(|b| matches!(b, Blocker::Observation(_))));
            assert!(matches!(apply_selected(&mut state2, &request, &old_root).unwrap_err(), ApplyError::Refused(_)));
        }
        assert_eq!(snapshot(&home), before);
    }

    #[test]
    fn resume_after_split_root_key_binding_partitions_user_mcp_and_unknown() {
        let home = TempHome::new("split-resume");
        let facts = Facts {
            characters: vec![Character { name: "console".into(), principal: "principal:console".into(), root: true, retired: false, seat: false }],
            keys: vec![
                KeyBinding { fingerprint: "SHA256:separate-mcp-key".into(), principal: "principal:console".into(), role: KeyRole::SpecializedMcp },
                KeyBinding { fingerprint: "SHA256:legacy-unknown-key".into(), principal: "principal:console".into(), role: KeyRole::Unknown },
            ],
            ..Facts::default()
        };
        let mut state = MockState {
            profile: Profile { host_pin: Some(SYNTHETIC_HOST_PIN.into()), identity: Some(DedicatedIdentity { fingerprint: SYNTHETIC_IDENTITY.into() }) },
            facts, ..MockState::default()
        };
        let request = fixture::request_no_model();
        let before = snapshot(&home);
        let planned = plan(&state.profile, &request, &state.facts);
        assert_eq!(planned.actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["ensure-root:console", "roster-minimum:console"]);
        assert_eq!(planned.status.root, None, "split root/key binding resumes when user key is missing");
        let status = apply_all(&mut state, &request);
        assert_eq!((status.readiness, status.root), (Readiness::ReadyNoModel, Some(("console".into(), SYNTHETIC_IDENTITY.into()))));
        assert_eq!((state.facts.characters.len(), state.facts.keys.len()), (1, 3));
        let roles: Vec<KeyRole> = state.facts.keys.iter().map(|k| k.role).collect();
        assert!(roles.contains(&KeyRole::User) && roles.contains(&KeyRole::SpecializedMcp) && roles.contains(&KeyRole::Unknown));
        let user = state.facts.keys.iter().find(|k| k.role == KeyRole::User).unwrap();
        assert_eq!((user.fingerprint.as_str(), user.principal.as_str()), (SYNTHETIC_IDENTITY, "principal:console"));
        assert_eq!(snapshot(&home), before);
        // Existing Unknown binding with the offered fingerprint blocks; never promotes or overwrites.
        let mut unknown = MockState::default();
        unknown.facts.characters = vec![Character { name: "console".into(), principal: "principal:console".into(), root: true, retired: false, seat: false }];
        unknown.facts.keys = vec![KeyBinding { fingerprint: SYNTHETIC_IDENTITY.into(), principal: "principal:console".into(), role: KeyRole::Unknown }];
        let planned = plan(&unknown.profile, &request, &unknown.facts);
        assert!(planned.actions.is_empty() && planned.status.blockers.iter().any(|b| matches!(b, Blocker::KeyBoundElsewhere(_))));
        let before_unknown = unknown.facts.clone();
        assert!(matches!(apply_selected(&mut unknown, &request, &fixture::plan_no_model().actions[0]).unwrap_err(), ApplyError::Refused(_)));
        assert_eq!(unknown.facts, before_unknown);
        assert!(unknown.mutations.is_empty());
    }
}
