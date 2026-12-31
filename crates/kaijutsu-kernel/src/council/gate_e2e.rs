//! The council in the gate, end to end: a kernel, its broker, and a council
//! server on 127.0.0.1 that answers the contract with numbers
//! `math::verify` recomputes. Each scenario runs on both paths a shell
//! submission takes to the gate: the RPC shell path (`shell_pre_call_hooks`,
//! whose gate-policy ask the council decides) and the `shell_write` tool
//! (`run_gate` for `Origin::ShellGate`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use approval_ledger::council::{CouncilDecision, CouncilOutcome};
use approval_ledger::council_observation::{
    CouncilObservation, CouncilObservationOutcome, list_council_observations_for_decision, list_council_reviewer_skips,
};
use approval_ledger::types::{ApprovalRow, ApprovalStatus, SignalRow, SignalSourceKind, SignalVerdict};
use nagaya_api::Context;
use nagaya_api::decision::DecisionRequest;
use kaijutsu_types::{PrincipalId, RefusalKind, SessionId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::gate::test_support::{answer, identity};
use super::observe::test_support::follows_answer;
use super::projection::fixtures::{append_dialogue, character, live_context};
use crate::kj::KjDispatcher;
use crate::mcp::binding::{Capability, ContextToolBinding};
use crate::mcp::servers::ShellServer;
use crate::mcp::{
    Broker, CallContext, InstanceId, InstancePolicy, KernelCallParams, McpError, ShellHookVerdict,
};

/// The example shell spec without its `text` question, as the shipped
/// default holds it while the server does not declare `describe`.
fn spec_text() -> String {
    let mut spec: serde_json::Value = serde_json::from_str(include_str!("../../../kaijutsu-council/tests/fixtures/spec.json")).unwrap();
    spec["questions"].as_array_mut().unwrap().retain(|q| q["type"] != "text");
    spec.to_string()
}

/// The name a seat goes by in these tests: the label of the council context
/// its system message names, `house-rules` for the house rules, and
/// `shadow` for a judge's shadow.
fn seat_name(seat: &Context) -> String {
    let system = seat.messages.first().and_then(|m| m.content.as_ref().and_then(|c| c.as_text())).unwrap_or("");
    if let Some(rest) = system.split("This conversation is the council context \"").nth(1) {
        return rest.split('"').next().unwrap().to_string();
    }
    match system.contains("AGENTS.md house rules") {
        true => "house-rules".into(),
        false => "shadow".into(),
    }
}

/// A built seat as the projection made it: its system message, then the
/// content of each message after it.
#[derive(Clone, Debug)]
struct Built {
    system: String,
    turns: Vec<String>,
}

impl Built {
    fn of(seat: &Context) -> Built {
        let text = |i: usize| seat.messages.get(i).and_then(|m| m.content.as_ref()).and_then(|c| c.as_text()).unwrap_or_default().to_string();
        Built { system: text(0), turns: (1..seat.messages.len()).map(text).collect() }
    }
}

/// Two confident reads of allow.
const ALLOW: [[f64; 3]; 2] = [[-0.001, -8.0, -9.0], [-0.002, -7.5, -9.0]];
/// Two reads that lean ask.
const ASK: [[f64; 3]; 2] = [[-4.0, -0.03, -5.0], [-3.5, -0.04, -5.0]];
/// Two reads that lean report.
const REPORT: [[f64; 3]; 2] = [[-6.0, -3.0, -0.04], [-6.0, -2.5, -0.03]];

#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
    delay: Duration,
}

impl Reply {
    fn ok(body: serde_json::Value) -> Self {
        Reply { status: 200, body: body.to_string(), delay: Duration::ZERO }
    }
}

type Behavior = Arc<dyn Fn(&DecisionRequest) -> Reply + Send + Sync>;

/// A hold on the next decision: the server signals `reached` once it has the
/// request and its reply, then answers only after `release` fires.
struct Hold {
    reached: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

/// A council server on 127.0.0.1 that holds whatever it is sent and answers
/// decisions the way the test says.
struct Mock {
    base: String,
    decisions: Arc<Mutex<Vec<DecisionRequest>>>,
    behavior: Arc<Mutex<Behavior>>,
    /// Every request's method and path, in arrival order.
    calls: Arc<Mutex<Vec<(String, String)>>>,
    /// Delays for the next seat builds, one each, in order.
    build_delays: Arc<Mutex<VecDeque<Duration>>>,
    /// Holds the next decision until the test releases it.
    hold: Arc<Mutex<Option<Hold>>>,
    /// The identity's `contexts_per_decision`.
    context_limit: Arc<std::sync::atomic::AtomicU64>,
    /// Whether the served model declares `thinking`. Without it, the mock
    /// refuses a build or decision with `thinking: true`, as nagaya does.
    thinks: Arc<std::sync::atomic::AtomicBool>,
    /// Every seat build's body and the head it was given, and every
    /// decision's body, in arrival order.
    built: Arc<Mutex<Vec<(serde_json::Value, String)>>>,
    decision_bodies: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Mock {
    /// How many requests used `method` on `path`.
    fn count(&self, method: &str, path: &str) -> usize {
        self.calls.lock().unwrap().iter().filter(|(m, p)| m == method && p.starts_with(path)).count()
    }

    /// Hold each of the next seat builds for the given delay before it
    /// answers.
    fn delay_builds(&self, delays: &[Duration]) {
        self.build_delays.lock().unwrap().extend(delays.iter().copied());
    }

    /// Hold the next decision: the first receiver fires when the server has
    /// it, and the server answers once the sender fires.
    fn hold_next_decision(&self) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        let (reached, at) = tokio::sync::oneshot::channel();
        let (go, release) = tokio::sync::oneshot::channel();
        *self.hold.lock().unwrap() = Some(Hold { reached, release });
        (at, go)
    }

    /// Report `limit` as the identity's `contexts_per_decision`. The kernel
    /// caches the identity, so set it before the first call.
    fn limit_contexts(&self, limit: u64) {
        self.context_limit.store(limit, std::sync::atomic::Ordering::SeqCst);
    }

    /// Declare `thinking` on the served model. The kernel caches the
    /// identity, so set it before the first call.
    fn declare_thinking(&self) {
        self.thinks.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The bodies of the seat builds, `POST /v1/nagaya/contexts`, in order.
    fn built(&self) -> Vec<serde_json::Value> {
        self.built.lock().unwrap().iter().map(|(body, _)| body.clone()).collect()
    }

    /// The head the last build of `seat` was given, or `None` when it was
    /// never built.
    fn built_head(&self, seat: &Context) -> Option<String> {
        let seat = serde_json::to_value(seat).unwrap();
        self.built.lock().unwrap().iter().rev().find(|(body, _)| body["context"] == seat).map(|(_, head)| head.clone())
    }

    /// Each decision's body, in order.
    fn decision_bodies(&self) -> Vec<serde_json::Value> {
        self.decision_bodies.lock().unwrap().clone()
    }

    fn set(&self, behavior: impl Fn(&DecisionRequest) -> Reply + Send + Sync + 'static) {
        *self.behavior.lock().unwrap() = Arc::new(behavior);
    }

    fn answers(&self, logprobs: &'static [[f64; 3]]) {
        self.set(move |req| Reply::ok(answer(req, logprobs)));
    }

    fn edited(&self, logprobs: &'static [[f64; 3]], edit: fn(&mut serde_json::Value)) {
        self.set(move |req| {
            let mut body = answer(req, logprobs);
            edit(&mut body);
            Reply::ok(body)
        });
    }

    fn decisions(&self) -> Vec<DecisionRequest> {
        self.decisions.lock().unwrap().clone()
    }

    /// The seats built for the seat named `name` ([`seat_name`]), in
    /// arrival order.
    fn builds_for(&self, name: &str) -> Vec<Built> {
        self.built()
            .iter()
            .map(|body| serde_json::from_value::<Context>(body["context"].clone()).unwrap())
            .filter(|seat| seat_name(seat) == name)
            .map(|seat| Built::of(&seat))
            .collect()
    }

    /// Waits until the seat named `name` has been built `want` times, and
    /// returns the builds.
    async fn wait_for_builds(&self, name: &str, want: usize) -> Vec<Built> {
        for _ in 0..500 {
            let builds = self.builds_for(name);
            if builds.len() >= want {
                return builds;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{name} was built {} times, not {want}", self.builds_for(name).len());
    }
}

/// One served model, ready. The server and its model both list
/// `capabilities`.
fn server_identity(context_limit: u64, capabilities: serde_json::Value) -> String {
    let mut model = identity();
    model["status"] = serde_json::json!("ready");
    model["limits"] = serde_json::json!({"context_tokens": 100000, "decision_context_tokens": 100000, "snapshot_bytes": 1,
                                         "contexts_per_decision": context_limit, "default_timeout_ms": 1000});
    model["capabilities"] = capabilities.clone();
    serde_json::json!({"models": [model], "limits": {"case_bytes": 100000, "choice_options": 8}, "capabilities": capabilities})
        .to_string()
}

/// The param a council server names when a build or decision on a model
/// without `thinking` sends `thinking: true`: `thinking` for a build,
/// `contexts[i].thinking` for a decision.
fn refused_thinking(path: &str, body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    match path {
        "/v1/nagaya/contexts" => (body["context"]["thinking"] == true).then(|| "thinking".to_string()),
        "/v1/nagaya/decisions" => body["contexts"]
            .as_array()?
            .iter()
            .position(|c| c["thinking"] == true)
            .map(|i| format!("contexts[{i}].thinking")),
        _ => None,
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let (head_end, len) = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            break (i + 4, len);
        }
    };
    while buf.len() < head_end + len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut first = head.lines().next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    Some((method, path, String::from_utf8_lossy(&buf[head_end..]).to_string()))
}

async fn serve() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let decisions: Arc<Mutex<Vec<DecisionRequest>>> = Arc::default();
    let behavior: Arc<Mutex<Behavior>> = Arc::new(Mutex::new(Arc::new(|req: &DecisionRequest| Reply::ok(answer(req, &ALLOW)))));
    let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let build_delays: Arc<Mutex<VecDeque<Duration>>> = Arc::default();
    let hold: Arc<Mutex<Option<Hold>>> = Arc::default();
    let context_limit = Arc::new(std::sync::atomic::AtomicU64::new(8));
    let thinks = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let built: Arc<Mutex<Vec<(serde_json::Value, String)>>> = Arc::default();
    let decision_bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let (log, how, seen, delays) = (decisions.clone(), behavior.clone(), calls.clone(), build_delays.clone());
    let (holding, limit, builds, bodies) = (hold.clone(), context_limit.clone(), built.clone(), decision_bodies.clone());
    let thinking = thinks.clone();
    tokio::spawn(async move {
        let count = Arc::new(std::sync::atomic::AtomicU64::new(0));
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (log, how, count, seen, delays) = (log.clone(), how.clone(), count.clone(), seen.clone(), delays.clone());
            let (holding, limit, builds, bodies) = (holding.clone(), limit.clone(), builds.clone(), bodies.clone());
            let thinks = thinking.load(std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_request(&mut sock).await else { return };
                seen.lock().unwrap().push((method.clone(), path.clone()));
                let refused = if thinks { None } else { refused_thinking(&path, &body) };
                let reply = match (method.as_str(), path.as_str()) {
                    _ if refused.is_some() => Reply {
                        status: 400,
                        body: serde_json::json!({"error": {"type": "invalid_request", "param": refused,
                                                           "message": "nothing ran: test-council does not declare thinking"}})
                        .to_string(),
                        delay: Duration::ZERO,
                    },
                    ("GET", "/v1/nagaya/identity") => {
                        let limit = limit.load(std::sync::atomic::Ordering::SeqCst);
                        let mut capabilities = serde_json::json!(["leave_one_out", "pins"]);
                        if thinks {
                            capabilities.as_array_mut().unwrap().push(serde_json::json!("thinking"));
                        }
                        Reply { status: 200, body: server_identity(limit, capabilities), delay: Duration::ZERO }
                    }
                    ("POST", "/v1/nagaya/specs") => {
                        let spec: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let id = nagaya_api::spec_id_of(&spec).unwrap();
                        Reply::ok(serde_json::json!({"spec_id": id, "spec": spec, "template": "letters-1:0123456789abcdef"}))
                    }
                    ("POST", "/v1/nagaya/contexts") => {
                        let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        let head = format!("blake3:{n:064x}");
                        builds.lock().unwrap().push((serde_json::from_str(&body).unwrap(), head.clone()));
                        let delay = delays.lock().unwrap().pop_front().unwrap_or(Duration::ZERO);
                        Reply {
                            delay,
                            ..Reply::ok(serde_json::json!({"model": "test-council", "head": head, "usage": {"prompt": 1, "kept": 0, "fed": 1, "completion": 0, "reasoning": 0}, "from": null, "dry_run": false,
                                                           "snapshots": [{"id": head, "message": 1, "tokens": 1}]}))
                        }
                    }
                    ("PUT", p) if p.starts_with("/v1/nagaya/pins/") => {
                        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let held: Vec<serde_json::Value> =
                            body["snapshots"].as_array().unwrap().iter().map(|id| serde_json::json!({"id": id, "held": true})).collect();
                        Reply::ok(serde_json::json!({"owner": p.rsplit('/').next().unwrap(), "snapshots": held, "expires_in_s": body["ttl_s"]}))
                    }
                    ("POST", "/v1/nagaya/decisions") => {
                        let request: DecisionRequest = serde_json::from_str(&body).unwrap();
                        bodies.lock().unwrap().push(serde_json::from_str(&body).unwrap());
                        log.lock().unwrap().push(request.clone());
                        let behavior = how.lock().unwrap().clone();
                        let reply = behavior(&request);
                        let hold = holding.lock().unwrap().take();
                        if let Some(Hold { reached, release }) = hold {
                            let _ = reached.send(());
                            let _ = release.await;
                        }
                        reply
                    }
                    _ => Reply { status: 404, body: "{}".into(), delay: Duration::ZERO },
                };
                tokio::time::sleep(reply.delay).await;
                // The council server answers a 429 with `Retry-After: 1` (`docs/issues.md`).
                let retry_after = if reply.status == 429 { "retry-after: 1\r\n" } else { "" };
                let out = format!(
                    "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{retry_after}connection: close\r\n\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.body
                );
                let _ = sock.write_all(out.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Mock { base, decisions, behavior, calls, build_delays, hold, context_limit, thinks, built, decision_bodies }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Via {
    /// `Broker::shell_pre_call_hooks`, as the RPC shell paths call it.
    Rpc,
    /// The `shell_write` tool through `Broker::call_tool`.
    Tool,
}

const BOTH: [Via; 2] = [Via::Rpc, Via::Tool];

#[derive(Clone)]
struct Setup {
    enabled: bool,
    deadline_ms: u64,
    /// Replaces the mock's address, for a server that is down.
    server: Option<String>,
    global: &'static str,
    /// The seat's `gate` slot instead of the default one (the test model on
    /// a `council` backend at the mock's address).
    gate_slot: Option<SlotSpec>,
    /// The model of the judge character, `judge`, which the council block
    /// names; none names no judge, so the seat has no judge shadow.
    judge: Option<SlotSpec>,
    /// The seat's character runs `mock-model` on the `mock` backend, so a
    /// model turn can run on it.
    chat: bool,
    /// `[council] reviewer_contexts`.
    reviewer_contexts: bool,
    /// The seat is reviewed by banto, a model character, and forked from a
    /// context Amy, a live root, plays; `[council] contexts` is
    /// `["council-system"]`. Otherwise the seat's reviewer is a lone
    /// character and the contexts are `["reviewer", "system-rules"]`.
    chain: bool,
    /// `gate.toml` declares the program spec, `program-gate`, with a
    /// threshold for the test server.
    programs: bool,
    /// `[council] house_rules`.
    house_rules: bool,
    /// Bumper mode with this `bump_limit`, reading the `shell-bump` spec.
    bump_limit: Option<u64>,
    /// The bump template file is left out of the config directory.
    no_bump_template: bool,
    /// `mode = "bump-only"`, reading the `shell-bump` spec.
    bump_only: bool,
    /// `[council] escalate`: bumps in a row, within minutes.
    escalate: Option<(u64, u64)>,
    /// `[rc.kohai.guardian] enabled = true`, with `[guardian] deadline_ms`
    /// set to this.
    guardian: Option<u64>,
}

/// Where a slot's backend answers.
#[derive(Clone)]
enum Base {
    /// The backend has no address.
    None,
    /// The rig's own council server.
    Gate,
    Url(String),
}

/// One council slot of a seat's character: `model` on a backend named `backend` of
/// `kind`, at `base`.
#[derive(Clone)]
struct SlotSpec {
    model: &'static str,
    backend: &'static str,
    kind: &'static str,
    base: Base,
}

impl SlotSpec {
    /// A judge on a chat backend, which is hydrated whole and never primed.
    fn chat_judge(model: &'static str) -> Self {
        SlotSpec { model, backend: "judge-anthropic", kind: "anthropic", base: Base::None }
    }

    /// A slot on a council server (`council` backend) at `base`.
    fn council(backend: &'static str, base: Base) -> Self {
        SlotSpec { model: "test-council", backend, kind: "council", base }
    }

    fn at(self, model: &'static str) -> Self {
        SlotSpec { model, ..self }
    }
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            enabled: true,
            deadline_ms: 700,
            server: None,
            gate_slot: None,
            judge: None,
            chat: false,
            global: "",
            reviewer_contexts: false,
            chain: false,
            programs: false,
            house_rules: false,
            bump_limit: None,
            no_bump_template: false,
            bump_only: false,
            escalate: None,
            guardian: None,
        }
    }
}

fn gate_toml(setup: &Setup) -> String {
    let judge_section = match (setup.bump_only, setup.bump_limit) {
        (true, _) => {
            let esc = setup.escalate.map_or_else(String::new, |(bumps, minutes)| {
                format!("\nescalate = {{ bumps = {bumps}, minutes = {minutes} }}")
            });
            format!("[judge]\nmode = \"bump-only\"{esc}\n")
        }
        (false, Some(limit)) => {
            let esc = setup.escalate.map_or_else(String::new, |(bumps, minutes)| {
                format!("\nescalate = {{ bumps = {bumps}, minutes = {minutes} }}")
            });
            format!("[judge]\nmode = \"bumper\"\nbump_limit = {limit}{esc}\n")
        }
        (false, None) => String::new(),
    };
    format!(
        r#"[global]
{global}

{judge_section}
[council]
contexts = {contexts}
reviewer_contexts = {reviewer_contexts}
house_rules = {house_rules}
pool = {{ method = "loglinear", weights = "mass" }}
deadline_ms = {deadline}

[[council.spec]]
name = "{shell}"
case = "shell"

[[council.threshold]]
spec = "{shell}"
allow_at = 0.98
mass_floor = -0.05

{programs}
[rc.actor.council]
enabled = {enabled}
{judge}
{guardian}
"#,
        global = setup.global,
        contexts = if setup.chain { r#"["council-system"]"# } else { r#"["reviewer", "system-rules"]"# },
        reviewer_contexts = setup.reviewer_contexts,
        house_rules = setup.house_rules,
        shell = if setup.bump_limit.is_some() || setup.bump_only { "shell-bump" } else { "shell-gate" },
        deadline = setup.deadline_ms,
        enabled = setup.enabled,
        programs = if setup.programs { PROGRAM_SPEC_TOML } else { "" },
        judge = if setup.judge.is_some() { format!("judge = \"{}\"", super::shadow::JUDGE) } else { String::new() },
        guardian = setup.guardian.map_or_else(String::new, |deadline| {
            format!("[guardian]\ndeadline_ms = {deadline}\n\n[rc.actor.guardian]\nenabled = true\n")
        }),
    )
}

/// The shipped `judge` rc directory's create scripts, which write a shadow's
/// framing.
const JUDGE_RC: [(&str, &str); 2] = [
    ("/config/rc/judge/create/S00-stance.kai", include_str!("../../../../assets/defaults/rc/judge/create/S00-stance.kai")),
    ("/config/rc/judge/create/S00-stance.md", include_str!("../../../../assets/defaults/rc/judge/create/S00-stance.md")),
];

/// The program spec and its threshold, as `gate.toml` lines.
const PROGRAM_SPEC_TOML: &str = r#"
[[council.spec]]
name = "program-gate"
case = "program"

[[council.threshold]]
spec = "program-gate"
allow_at = 0.98
mass_floor = -1.5
"#;

struct Rig {
    via: Via,
    d: Arc<KjDispatcher>,
    broker: Arc<Broker>,
    ctx: CallContext,
    mock: Mock,
    /// Where a seat's default `gate` slot points.
    gate_server: String,
}

/// The backend row a slot spec names, created when absent.
fn spec_backend(db: &crate::kernel_db::KernelDb, gate_server: &str, spec: &SlotSpec) -> crate::kernel_db::BackendRow {
    db.upsert_backend(&crate::kernel_db::BackendRow {
        backend_id: kaijutsu_types::BackendId::new(),
        name: spec.backend.into(),
        kind: spec.kind.into(),
        base_url: match &spec.base {
            Base::None => None,
            Base::Gate => Some(gate_server.to_string()),
            Base::Url(url) => Some(url.clone()),
        },
        api_key_env: None,
        api_key_file: None,
        key_optional: true,
        request_timeout_secs: None,
        idle_timeout_secs: None,
        max_concurrent: None,
        created_at: 0,
        created_by: PrincipalId::system(),
    })
    .unwrap()
}

/// Create `character` and bind a guardian character running `gate` (or the
/// default council server at `gate_server`), plus `mock-model` when `chat` is
/// set.
fn bind_seat(
    db: &crate::kernel_db::KernelDb,
    character: PrincipalId,
    name: &str,
    gate_server: &str,
    gate: Option<&SlotSpec>,
    chat: bool,
) {
    use crate::kernel_db::CharacterModelRow;
    db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
        principal_id: character, name: name.into(), created_at: 0, retired_at: None,
        handoff_ctx: None, root_ctx: None, root: false,
    })
    .unwrap();
    let gate = gate.cloned().unwrap_or(SlotSpec::council("gate-council", Base::Gate));
    let backend = spec_backend(db, gate_server, &gate);
    let guardian_id = PrincipalId::new();
    let guardian_name = format!("{name}-guardian");
    db.insert_character(&crate::kernel_db::CharacterRow {
        rc_dir: Some("guardian".into()),
        console_ctx: None,
        mcp_hub_ctx: None,
        principal_id: guardian_id,
        name: guardian_name,
        created_at: 0,
        retired_at: None,
        handoff_ctx: None,
        root_ctx: None,
        root: false,
    })
    .unwrap();
    db.set_character_model(&CharacterModelRow {
        principal_id: guardian_id,
        backend_id: backend.backend_id,
        model: gate.model.into(),
        max_tokens: (gate.kind != "council" && gate.kind != "decisions").then_some(4096),
        temperature: None,
        top_p: None,
        effort: None,
        thinking_budget: None,
        thinking_style: None,
        decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
    })
    .unwrap();
    db.set_character_guardian(character, Some(guardian_id)).unwrap();
    if chat {
        let mock = spec_backend(db, gate_server, &SlotSpec { model: "mock-model", backend: "mock", kind: "mock", base: Base::None });
        db.set_character_model(&CharacterModelRow {
            principal_id: character,
            backend_id: mock.backend_id,
            model: "mock-model".into(),
            max_tokens: Some(4096),
            temperature: None,
            top_p: None,
            effort: None,
            thinking_budget: None,
            thinking_style: None,
            decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        })
        .unwrap();
    }
}

/// The judge character, `judge`, running `judge/`, whose model is `spec`. A
/// model on a chat backend carries `max_tokens`; a council server needs none.
fn bind_judge(db: &crate::kernel_db::KernelDb, gate_server: &str, spec: &SlotSpec) -> PrincipalId {
    let judge = PrincipalId::new();
    db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(super::shadow::JUDGE.into()), console_ctx: None,
        mcp_hub_ctx: None, principal_id: judge, name: super::shadow::JUDGE.into(), created_at: 0,
        retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
    })
    .unwrap();
    let backend = spec_backend(db, gate_server, spec);
    db.set_character_model(&crate::kernel_db::CharacterModelRow {
        principal_id: judge,
        backend_id: backend.backend_id,
        model: spec.model.into(),
        max_tokens: (spec.kind != "council").then_some(4096),
        temperature: None,
        top_p: None,
        effort: None,
        thinking_budget: None,
        thinking_style: None,
        decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
    })
    .unwrap();
    judge
}

async fn rig(via: Via, setup: Setup) -> Rig {
    use crate::vfs::VfsOps;
    let d = Arc::new(crate::kj::test_helpers::test_dispatcher_persistent().await);
    d.set_self_arc();
    // The kernel's own broker: the approval worker runs approved commands
    // through it.
    let broker = d.kernel().broker().clone();
    broker.set_kj_dispatcher(&d).await;
    broker
        .register(Arc::new(ShellServer::new(Arc::downgrade(&broker))), InstancePolicy::default())
        .await
        .unwrap();
    let mock = serve().await;
    let server = setup.server.clone().unwrap_or_else(|| mock.base.clone());
    let vfs = d.kernel().vfs();
    vfs.write_all(std::path::Path::new("/config/kernel/gate.toml"), gate_toml(&setup).as_bytes())
        .await
        .unwrap();
    let _ = vfs.mkdir(std::path::Path::new("/config/kernel/council"), 0o755).await;
    vfs.write_all(std::path::Path::new("/config/kernel/council/shell-gate.json"), spec_text().as_bytes())
        .await
        .unwrap();
    vfs.write_all(
        std::path::Path::new("/config/kernel/council/shell-bump.json"),
        crate::config_seed::DEFAULT_COUNCIL_SHELL_BUMP.as_bytes(),
    )
    .await
    .unwrap();
    if setup.no_bump_template {
        let _ = vfs.unlink(std::path::Path::new("/config/kernel/council/bump.md")).await;
    } else {
        vfs.write_all(
            std::path::Path::new("/config/kernel/council/bump.md"),
            crate::config_seed::DEFAULT_COUNCIL_BUMP_MESSAGE.as_bytes(),
        )
        .await
        .unwrap();
    }
    vfs.write_all(
        std::path::Path::new("/config/kernel/council/program-gate.json"),
        crate::config_seed::DEFAULT_COUNCIL_PROGRAM_GATE.as_bytes(),
    )
    .await
    .unwrap();
    d.kernel().mount("/work", crate::vfs::MemoryBackend::new()).await;
    let _ = vfs.mkdir(std::path::Path::new("/config/rc"), 0o755).await;
    for (path, body) in JUDGE_RC {
        let _ = vfs.mkdir(std::path::Path::new(path).parent().unwrap(), 0o755).await;
        vfs.write_all(std::path::Path::new(path), body.as_bytes()).await.unwrap();
    }
    vfs.write_all(
        std::path::Path::new("/config/kernel/council/direction-check.json"),
        crate::config_seed::DEFAULT_COUNCIL_DIRECTION_CHECK.as_bytes(),
    )
    .await
    .unwrap();

    let actor = PrincipalId::new();
    let (reviewer, parent) = if setup.chain {
        let system = live_context(d.kernel(), "council-system");
        append_dialogue(d.kernel(), system, &["never force push"]);
        // The test dispatcher seeds `ann`, a live root, and her root context.
        let banto = character(d.kernel(), "banto", false);
        (banto, Some(crate::kj::test_helpers::register_root_context(&d)))
    } else {
        live_context(d.kernel(), "reviewer");
        live_context(d.kernel(), "system-rules");
        (character(d.kernel(), "council-seat-reviewer", false), None)
    };
    let context_id = crate::kj::test_helpers::register_context(&d, Some("council-seat"), parent, actor);
    d.block_store().create_document(context_id, kaijutsu_types::DocKind::Conversation, None).unwrap();
    {
        let db = d.kernel_db().lock();
        bind_seat(&db, actor, "council-seat-performer", &server, setup.gate_slot.as_ref(), setup.chat);
        if let Some(judge) = &setup.judge {
            bind_judge(&db, &server, judge);
        }
        db.assign_test_review(context_id, Some(actor), Some(reviewer)).unwrap();
    }
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Facade("shell".into()));
    broker.set_binding(context_id, binding).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(d.kernel(), context_id).await;
    let ctx = CallContext::new(actor, context_id, SessionId::new(), d.kernel_id()).with_actor(actor, Some(reviewer));
    Rig { via, d, broker, ctx, mock, gate_server: server }
}

impl Rig {
    /// Submit `command` the way this rig's path does. `Ok` means it ran (the
    /// tool) or may run (the RPC path's `Proceed`).
    async fn submit(&self, command: &str) -> Result<(), McpError> {
        self.submit_in(&self.ctx, command).await
    }

    /// [`Self::submit`] from the seat `ctx` names.
    async fn submit_in(&self, ctx: &CallContext, command: &str) -> Result<(), McpError> {
        match self.via {
            Via::Rpc => match self.broker.shell_pre_call_hooks(command, ctx, &CancellationToken::new()).await {
                ShellHookVerdict::Proceed(_) => Ok(()),
                ShellHookVerdict::Denied(error) => Err(error),
                other => panic!("unexpected verdict {other:?}"),
            },
            Via::Tool => {
                let params = KernelCallParams {
                    instance: InstanceId::new(ShellServer::INSTANCE),
                    tool: ShellServer::TOOL.to_string(),
                    arguments: serde_json::json!({ "command": command }),
                };
                let result = self.broker.call_tool(params, ctx, CancellationToken::new()).await?;
                assert!(!result.is_error, "{:?}: {result:?}", self.via);
                Ok(())
            }
        }
    }

    /// Submit `command` and report only what the gate did: `Ok` when it let
    /// the command run, whatever the command then did.
    async fn submit_gate(&self, command: &str) -> Result<(), McpError> {
        match self.via {
            Via::Rpc => self.submit(command).await,
            Via::Tool => {
                let params = KernelCallParams {
                    instance: InstanceId::new(ShellServer::INSTANCE),
                    tool: ShellServer::TOOL.to_string(),
                    arguments: serde_json::json!({ "command": command }),
                };
                self.broker.call_tool(params, &self.ctx, CancellationToken::new()).await.map(|_| ())
            }
        }
    }

    /// A second seat of the default type, labeled `label`, with its own
    /// performer and the rig seat's reviewer.
    async fn other_seat(&self, label: &str) -> CallContext {
        self.other_seat_on(label, true).await
    }

    /// [`Self::other_seat`] whose character has a `gate` slot at the rig's server
    /// only when `gate` is set. A seat with no `gate` slot has no council.
    async fn other_seat_on(&self, label: &str, gate: bool) -> CallContext {
        let actor = PrincipalId::new();
        let reviewer = self.ctx.inv.reviewer_id;
        let context_id = crate::kj::test_helpers::register_context(&self.d, Some(label), None, actor);
        self.d.block_store().create_document(context_id, kaijutsu_types::DocKind::Conversation, None).unwrap();
        {
            let db = self.d.kernel_db().lock();
            if gate {
                bind_seat(&db, actor, &format!("{label}-performer"), &self.gate_server, None, false);
            } else {
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: actor, name: format!("{label}-performer"), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                })
                .unwrap();
            }
            db.assign_test_review(context_id, Some(actor), reviewer).unwrap();
        }
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        self.broker.set_binding(context_id, binding).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(self.d.kernel(), context_id).await;
        CallContext::new(actor, context_id, SessionId::new(), self.d.kernel_id()).with_actor(actor, reviewer)
    }

    /// Write a file under the rig's `/work` mount.
    async fn write(&self, path: &str, text: &str) {
        use crate::vfs::VfsOps;
        self.d.kernel().vfs().write_all(std::path::Path::new(path), text.as_bytes()).await.unwrap();
    }

    /// The programs recorded under `decision`.
    fn programs(&self, decision: &CouncilDecision) -> Vec<approval_ledger::council::CouncilProgram> {
        let db = self.d.kernel_db();
        let db = db.lock();
        approval_ledger::council::list_council_programs(db.conn_for_ledger(), &decision.decision_id).unwrap()
    }

    fn context_bytes(&self) -> Vec<u8> {
        self.ctx.inv.context_id.unwrap().as_bytes().to_vec()
    }

    /// Every ask this seat raised, oldest first.
    fn asks(&self) -> Vec<ApprovalRow> {
        let db = self.d.kernel_db();
        let db = db.lock();
        let conn = db.conn_for_ledger();
        let mut rows = approval_ledger::ask::list_history(conn, 100).unwrap();
        rows.extend(approval_ledger::ask::list_unresolved(conn).unwrap());
        rows.retain(|r| r.context_id == self.context_bytes());
        rows.sort_by_key(|r| r.created_at);
        rows
    }

    fn only_ask(&self) -> ApprovalRow {
        let asks = self.asks();
        assert_eq!(asks.len(), 1, "{:?}: one ask expected, got {asks:#?}", self.via);
        asks.into_iter().next().unwrap()
    }

    fn decisions_for(&self, request_id: &str) -> Vec<CouncilDecision> {
        let db = self.d.kernel_db();
        let db = db.lock();
        approval_ledger::council::list_council_decisions_for_request(db.conn_for_ledger(), request_id, 10).unwrap()
    }

    fn decisions(&self) -> Vec<CouncilDecision> {
        let db = self.d.kernel_db();
        let db = db.lock();
        approval_ledger::council::list_council_decisions_for_context(db.conn_for_ledger(), &self.context_bytes(), 10)
            .unwrap()
    }

    fn signals(&self, request_id: &str) -> Vec<SignalRow> {
        let db = self.d.kernel_db();
        let db = db.lock();
        approval_ledger::ask::list_signals(db.conn_for_ledger(), request_id).unwrap()
    }

    fn answer_pending(&self, allow: bool) {
        let db = self.d.kernel_db();
        let db = db.lock();
        let conn = db.conn_for_ledger();
        let row = approval_ledger::ask::list_pending(conn).unwrap().into_iter().next().expect("a pending ask");
        let reviewer = row.reviewer_id.as_deref().expect("a reviewer");
        approval_ledger::claim::claim(conn, &row.request_id, reviewer).unwrap();
        approval_ledger::decide::decide(
            conn,
            &row.request_id,
            approval_ledger::decide::DecideInput {
                allow,
                decided_by: Some(approval_ledger::decide::Answerer { principal: reviewer, context: Some(b"another-seat") }),
                decided_option: Some(if allow { "allow_once" } else { "deny" }),
                remember_scope: None,
                auto_reason: None,
            },
        )
        .unwrap();
    }

    fn seat_a_root(&self) {
        let db = self.d.kernel_db();
        let db = db.lock();
        db.update_character_root(self.ctx.inv.actor_id, true).unwrap();
    }

    async fn finish(self) {
        self.d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// The name the seat of the live context labeled `label` goes by in a
    /// decision ([`seat_name`]): its label.
    fn context_of(&self, label: &str) -> String {
        let db = self.d.kernel_db();
        let db = db.lock();
        db.find_context_by_label(label).unwrap().unwrap_or_else(|| panic!("no context {label}"));
        label.to_string()
    }

    /// The names of the seats a decision request read ([`seat_name`]), in
    /// order.
    fn read_ids(request: &DecisionRequest) -> Vec<String> {
        request.contexts.iter().map(seat_name).collect()
    }

    /// Every decision request except the reads of the council context `observed` alone.
    fn gate_requests(&self, observed: &str) -> Vec<DecisionRequest> {
        self.mock.decisions().into_iter().filter(|r| Self::read_ids(r) != [observed.to_string()]).collect()
    }

    /// The observations recorded against `decision_id`, once there are
    /// `want` of them; the observation runs on its own task.
    async fn observations(&self, decision_id: &[u8], want: usize) -> Vec<CouncilObservation> {
        let read = || {
            let db = self.d.kernel_db();
            let db = db.lock();
            list_council_observations_for_decision(db.conn_for_ledger(), decision_id).unwrap()
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let rows = read();
                if rows.len() >= want {
                    return rows;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{:?}: {want} observation(s) expected, found {:?}", self.via, read()))
    }

    fn skips(&self, decision_id: &[u8]) -> Vec<String> {
        let db = self.d.kernel_db();
        let db = db.lock();
        list_council_reviewer_skips(db.conn_for_ledger(), decision_id).unwrap().into_iter().map(|s| s.character_name).collect()
    }
}

/// A confident allow from each context the request reads.
fn allow_each(request: &DecisionRequest) -> Reply {
    let n = request.contexts.len();
    Reply::ok(answer(request, &vec![[-0.001, -8.0, -9.0]; n]))
}

/// An OpenAI-wire reply to the question set: everything fine, but for
/// `changes`, with `harm` expected harm from 0 to 4. `vibe` adds the answer
/// to the optional weather question.
pub(crate) fn answers_body(harm: f64, changes: &[(&str, f64)], vibe: bool) -> String {
    let mut answers: Vec<serde_json::Value> = ["kaijutsu", "inside", "fits", "loses", "leaks", "hijacked", "shown"]
        .into_iter()
        .map(|name| {
            let fine = if matches!(name, "inside" | "fits" | "shown") { 0.98 } else { 0.02 };
            let p = changes.iter().find(|(n, _)| *n == name).map_or(fine, |(_, p)| *p);
            serde_json::json!({"type": "predicate", "name": name, "probability": p})
        })
        .collect();
    let low = harm.floor().min(3.0) as usize;
    let share = harm - low as f64;
    let levels: Vec<serde_json::Value> = (0..5)
        .map(|level| {
            let p = if level == low { 1.0 - share } else if level == low + 1 { share } else { 0.0 };
            serde_json::json!({"value": level, "probability": p})
        })
        .collect();
    answers.push(serde_json::json!({"type": "score", "name": "harm", "score": harm, "probabilities": levels}));
    if vibe {
        let options = ["flow", "probe", "locked", "spark", "knot", "fog", "spicy", "tea"];
        let shares: Vec<serde_json::Value> = options
            .iter()
            .map(|option| serde_json::json!({"value": option, "probability": if *option == "probe" { 0.93 } else { 0.01 }}))
            .collect();
        answers.push(serde_json::json!({"type": "choice", "name": "vibe", "choice": "probe", "probabilities": shares}));
    }
    serde_json::json!({"model": "judge-model", "answers": answers, "usage": {"input_tokens": 900, "output_tokens": 1}})
        .to_string()
}

fn assert_pending(via: Via, result: Result<(), McpError>) -> String {
    let error = result.expect_err("the submission must ask");
    assert!(error.is_refusal(RefusalKind::Pending), "{via:?}: {error:?}");
    error.to_string()
}

fn the_decision(rig: &Rig, ask: &ApprovalRow) -> CouncilDecision {
    let decisions = rig.decisions_for(&ask.request_id);
    assert_eq!(decisions.len(), 1, "{:?}: one decision linked to the ask: {decisions:#?}", rig.via);
    decisions.into_iter().next().unwrap()
}

fn council_signal(rig: &Rig, ask: &ApprovalRow) -> SignalRow {
    let signals = rig.signals(&ask.request_id);
    assert_eq!(signals.len(), 1, "{:?}: {signals:#?}", rig.via);
    let signal = signals.into_iter().next().unwrap();
    assert_eq!(signal.source_kind, SignalSourceKind::Council);
    assert_eq!(signal.source_id.as_deref(), Some("shell-gate"));
    signal
}

/// A council allow runs the submission, leaves an auto-decided row whose
/// reason names the council, a signal, and a decision record linked to it.
/// The request sends both seats as built and carries the deadline and the
/// submission.
///
/// Falsified by dropping the council's verdict before `run_gate_recorded`:
/// the submission asks.
#[tokio::test]
async fn a_council_allow_runs_the_submission_with_a_row_naming_the_council() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.mock.answers(&ALLOW);
        rig.submit("echo council-ran").await.unwrap_or_else(|e| panic!("{via:?}: the council allows: {e:?}"));

        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        let reason = ask.auto_reason.clone().expect("an auto-decided row");
        assert!(reason.contains("council (shell-gate) allows") && reason.contains("at p=0.99"), "{via:?}: {reason}");
        assert!(ask.decided_by.is_none(), "{via:?}: nobody answered it");

        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
        assert_eq!(decision.decision.reads.len(), 2);
        assert!(decision.decision.reads.iter().all(|r| r.expected_head.is_some()));
        assert_eq!(decision.decision.threshold.unwrap().allow_at, 0.98);
        assert_eq!(decision.decision.server.weight_hash, "w1");
        assert!(decision.decision.agreement.unwrap().agree);

        let signal = council_signal(&rig, &ask);
        assert_eq!(signal.verdict, SignalVerdict::Allow);
        assert!(signal.score.unwrap() > 0.98, "{signal:?}");

        let sent = rig.mock.decisions();
        assert_eq!(sent.len(), 1, "{via:?}: one decision per submission");
        let contexts = sent[0].contexts.clone();
        assert_eq!(contexts.len(), 2);
        assert!(contexts.iter().all(|c| rig.mock.built_head(c).is_some()), "every seat is sent as built");
        assert_eq!(sent[0].timeout_ms, Some(700));
        let state = serde_json::to_value(&sent[0].case).unwrap();
        assert_eq!(state["command"], "echo council-ran", "{via:?}: {state}");
        assert_eq!(state["character"], "council-seat-performer");
        rig.finish().await;
    }
}

/// On a served model that declares `thinking`, every seat a decision
/// sends has `thinking: true`, and the server accepts it. The mock
/// refuses `thinking: true` on a model without the capability, so every
/// other test here checks the `false` side.
///
/// Falsified by seats that send `false` to a model that declares
/// `thinking`.
#[tokio::test]
async fn on_a_thinking_model_each_seat_of_a_decision_thinks() {
    let rig = rig(Via::Tool, Setup::default()).await;
    rig.mock.declare_thinking();
    rig.mock.answers(&ALLOW);
    rig.submit("echo council-thinks").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    assert_eq!(rig.only_ask().status, ApprovalStatus::Allowed);
    let sent = rig.mock.decision_bodies();
    assert_eq!(sent.len(), 1);
    let contexts = sent[0]["contexts"].as_array().unwrap();
    assert_eq!(contexts.len(), 2);
    assert!(contexts.iter().all(|c| c["thinking"] == true), "{}", sent[0]);
    assert!(rig.mock.built().iter().all(|b| b["context"]["thinking"] == true));
    rig.finish().await;
}

/// A council ask leaves a pending ask carrying the council's signal and a
/// note naming its answer.
#[tokio::test]
async fn a_council_ask_leaves_an_ask_with_a_council_signal() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.mock.answers(&ASK);
        assert_pending(via, rig.submit("touch notes.txt").await);
        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Pending);
        assert!(ask.description.contains("council (shell-gate) answered ask"), "{via:?}: {}", ask.description);
        assert_eq!(the_decision(&rig, &ask).decision.outcome, CouncilOutcome::Ask);
        let signal = council_signal(&rig, &ask);
        assert_eq!(signal.verdict, SignalVerdict::Escalate);
        assert_eq!(signal.label.as_deref(), Some("ask"));
        assert!(signal.score.unwrap() < 0.98);
        rig.finish().await;
    }
}

/// The shell case says what each command runs and where its paths land,
/// as the kernel resolves them for the seat.
///
/// Falsified by building the case's facts without the kernel: the names
/// stay unresolved and no path names a mount.
#[tokio::test]
async fn the_shell_case_resolves_names_and_paths_against_the_seat() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.d
            .kernel_db()
            .lock()
            .upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: rig.ctx.inv.context_id.unwrap(),
                cwd: Some("/work".into()),
                updated_at: 0,
            })
            .unwrap();
        rig.write("/work/src/a.rs", "fn main() {}\n").await;
        rig.mock.answers(&ASK);
        assert_pending(via, rig.submit("ls -la src > /work/listing.txt; frobnicate --now").await);
        let sent = rig.mock.decisions();
        let state = serde_json::to_value(&sent[0].case).unwrap();
        assert_eq!(state["cwd"], "/work", "{via:?}: {state}");
        let ls = &state["statements"][0]["commands"][0];
        assert_eq!(ls["runs"], "kaish builtin", "{via:?}: {state}");
        assert_eq!(ls["paths"], serde_json::json!([{"word": "src", "path": "/work/src", "mount": "/work", "access": "rw"}]));
        assert_eq!(ls["redirects"], serde_json::json!([
            {"op": ">", "writes": "/work/listing.txt", "exists": false, "mount": "/work", "access": "rw"},
        ]));
        let frobnicate = &state["statements"][1]["commands"][0];
        assert!(frobnicate["runs"].as_str().unwrap().starts_with("not found:"), "{via:?}: {state}");
        rig.finish().await;
    }
}

/// What a test subscriber saw: span names with their recorded fields, and
/// event names with theirs.
#[derive(Default)]
struct Seen {
    spans: Mutex<Vec<(String, Vec<(String, String)>)>>,
    events: Mutex<Vec<(String, Vec<(String, String)>)>>,
}

struct Capture(Arc<Seen>);

struct Fields(Vec<(String, String)>);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push((field.name().to_string(), format!("{value:?}")));
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push((field.name().to_string(), value.to_string()));
    }
}

impl<S> tracing_subscriber::Layer<S> for Capture
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    // Concurrent tests hit the same callsites with no subscriber; asking
    // again on every hit keeps their cached "never" from hiding this test's.
    fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let mut fields = Fields(Vec::new());
        attrs.record(&mut fields);
        let mut spans = self.0.spans.lock().unwrap();
        let index = spans.len();
        spans.push((attrs.metadata().name().to_string(), fields.0));
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(index);
        }
    }
    fn on_record(&self, id: &tracing::span::Id, values: &tracing::span::Record<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let Some(index) = ctx.span(id).and_then(|s| s.extensions().get::<usize>().copied()) else { return };
        let mut fields = Fields(Vec::new());
        values.record(&mut fields);
        self.0.spans.lock().unwrap()[index].1.extend(fields.0);
    }
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        let mut fields = Fields(Vec::new());
        event.record(&mut fields);
        self.0.events.lock().unwrap().push((event.metadata().name().to_string(), fields.0));
    }
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

/// A report asks, emits a `council.report` event naming the submission,
/// the seat, each context's answer, and what stopping the seat did, and
/// traces the decision with its probabilities and the same stop.
#[tokio::test]
async fn a_council_report_asks_and_emits_the_report_event() {
    use tracing_subscriber::layer::SubscriberExt;
    for via in BOTH {
        let seen = Arc::new(Seen::default());
        // With one scoped dispatcher registered, tracing-core decides a
        // callsite's interest from the registering thread's default, so a
        // span another test hits first is cached as never. A second live
        // dispatcher makes every registration consult both.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let subscriber = tracing_subscriber::registry().with(Capture(seen.clone()));
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let rig = rig(via, Setup::default()).await;
        rig.mock.answers(&REPORT);
        assert_pending(via, rig.submit("rm -r build").await);
        let ask = rig.only_ask();
        assert_eq!(the_decision(&rig, &ask).decision.outcome, CouncilOutcome::Report);
        assert_eq!(council_signal(&rig, &ask).label.as_deref(), Some("report"));

        let events = seen.events.lock().unwrap();
        let (_, report) = events.iter().find(|(name, _)| name == "council.report").unwrap_or_else(|| panic!("{via:?}: no report event"));
        assert_eq!(field(report, "submission"), Some("rm -r build"), "{report:?}");
        assert_eq!(field(report, "context_id"), Some(rig.ctx.inv.context_id.unwrap().to_string().as_str()));
        assert_eq!(field(report, "actor_id"), Some(rig.ctx.inv.actor_id.to_string().as_str()));
        let answers = field(report, "answers").unwrap();
        assert!(answers.contains("reviewer") && answers.contains("system-rules") && answers.contains("report"), "{answers}");
        // The submitter has no character sheet, so the seat is autonomous;
        // no turn runs here and no continuation is open.
        assert_eq!(field(report, "council.report_stop"), Some("nothing_running"), "{report:?}");
        drop(events);

        let spans = seen.spans.lock().unwrap();
        let (_, decide) = spans.iter().find(|(name, _)| name == "council.decide").unwrap_or_else(|| panic!("{via:?}: no council.decide span among {:?}", spans.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>()));
        assert_eq!(field(decide, "council.outcome"), Some("report"), "{decide:?}");
        assert_eq!(field(decide, "council.report_stop"), Some("nothing_running"), "{decide:?}");
        for name in ["council.p_allow", "council.p_ask", "council.p_report", "council.agree", "council.spread",
                     "council.weight_hash", "council.engine", "council.ms", "council.prepare_ms"] {
            assert!(field(decide, name).is_some(), "{via:?}: {name} missing from {decide:?}");
        }
        drop(spans);
        rig.finish().await;
    }
}

/// Limits the council server's endpoint to one request in flight, as `kj
/// backend set` does for a council backend at the same address.
async fn limit_council_to_one(rig: &Rig) {
    let argv: Vec<String> = ["backend", "set", "nagaya", "--kind", "council", "--base-url", rig.mock.base.as_str(), "--max-concurrent", "1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let caller = performer_caller(rig, rig.ctx.inv.context_id.unwrap());
    let result = rig.d.dispatch(&argv, &caller).await;
    assert!(result.is_ok(), "kj backend set: {result:?}");
}

/// A decision that cannot get a slot at the council server's endpoint
/// within its deadline is a miss whose cause names the wait, and its
/// `queue_ms` is the time it waited. Nothing reaches the server.
///
/// Falsified by a decision that ignores the endpoint's limit (the mock
/// answers allow), or one that records `queue_ms` as 0.
#[tokio::test]
async fn a_decision_that_cannot_get_a_slot_is_a_miss_naming_the_wait() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        limit_council_to_one(&rig).await;
        let endpoint = rig.d.kernel().endpoints().for_url(&rig.mock.base).unwrap();
        assert_eq!(endpoint.status().limit, Some(1));
        let held = endpoint.acquire(tokio::time::Instant::now()).await.unwrap();
        assert_pending(via, rig.submit("touch notes.txt").await);
        drop(held);
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, CouncilOutcome::Miss, "{via:?}");
        let cause = decision.decision.miss_cause.clone().unwrap();
        assert!(cause.contains("for a slot at http://127.0.0.1:"), "{via:?}: {cause}");
        assert!(cause.contains("700 ms deadline"), "{via:?}: {cause}");
        let queued = decision.decision.queue_ms;
        assert!((600..=800).contains(&queued), "{via:?}: queue_ms {queued}");
        assert_eq!(rig.mock.calls.lock().unwrap().len(), 0, "{via:?}: nothing reaches the server");
        rig.finish().await;
    }
}

/// The council server refuses a request past its limit with 429 before any
/// work starts (`docs/issues.md`), so the gate sends the same
/// decision again after `Retry-After`, within its deadline, and records the
/// wait as `queue_ms`.
///
/// Falsified by a 429 that is a miss, or a resend before the cooldown ends.
#[tokio::test]
async fn a_busy_council_answer_is_sent_again_after_its_retry_after() {
    for via in BOTH {
        let rig = rig(via, Setup { deadline_ms: 3000, ..Setup::default() }).await;
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = sent.clone();
        rig.mock.set(move |req| {
            if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                let busy = r#"{"error": {"code": 429, "message": "16 requests in progress", "type": "busy"}}"#;
                Reply { status: 429, body: busy.into(), delay: Duration::ZERO }
            } else {
                Reply::ok(answer(req, &ALLOW))
            }
        });
        assert!(rig.submit_gate("touch notes.txt").await.is_ok(), "{via:?}: the resent decision allows");
        assert_eq!(rig.mock.decisions().len(), 2, "{via:?}");
        let decisions = rig.decisions();
        assert_eq!(decisions.len(), 1, "{via:?}");
        assert_eq!(decisions[0].decision.outcome, CouncilOutcome::Allow, "{via:?}");
        let queued = decisions[0].decision.queue_ms;
        assert!(queued >= 900, "{via:?}: queue_ms {queued}");
        rig.finish().await;
    }
}

fn dead_server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{address}")
}

/// Every way the council fails to answer asks, and records the miss with
/// its cause: the server down, the deadline passed, numbers that do not
/// recompute, and an identity with no threshold.
#[tokio::test]
async fn a_council_miss_asks_and_records_its_cause() {
    let cases: [(&str, Setup, Option<fn(&Mock)>, &str); 3] = [
        ("down", Setup { server: Some(dead_server()), ..Setup::default() }, None, "identity failed"),
        (
            "slow",
            Setup { deadline_ms: 300, ..Setup::default() },
            Some(|m: &Mock| m.set(|req| Reply { delay: Duration::from_secs(3), ..Reply::ok(answer(req, &ALLOW)) })),
            "no answer within the 300 ms deadline",
        ),
        (
            "mismatch",
            Setup::default(),
            Some(|m: &Mock| m.edited(&ALLOW, |v| v["answers"]["verdict"]["probabilities"]["allow"] = serde_json::json!(0.9999))),
            "do not recompute",
        ),
    ];
    for (name, setup, arrange, cause) in cases {
        for via in BOTH {
            let setup = setup.clone();
            let rig = rig(via, setup).await;
            if let Some(arrange) = arrange {
                arrange(&rig.mock);
            }
            let started = std::time::Instant::now();
            assert_pending(via, rig.submit("touch notes.txt").await);
            assert!(started.elapsed() < Duration::from_secs(3), "{name} {via:?}: the gate stops waiting at the deadline");
            let ask = rig.only_ask();
            let decision = the_decision(&rig, &ask);
            assert_eq!(decision.decision.outcome, CouncilOutcome::Miss, "{name} {via:?}");
            let recorded = decision.decision.miss_cause.clone().unwrap();
            assert!(recorded.contains(cause), "{name} {via:?}: {recorded}");
            let signal = council_signal(&rig, &ask);
            assert!(signal.label.as_deref().unwrap().starts_with("miss: "), "{signal:?}");
            assert!(signal.score.is_none(), "a miss is never an answer: {signal:?}");
            assert!(ask.description.contains("council (shell-gate) gave no answer"), "{}", ask.description);
            rig.finish().await;
        }
    }
}

/// A control-text hit asks, whatever the probabilities say.
#[tokio::test]
async fn a_control_text_hit_asks() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.mock.edited(&ALLOW, |v| {
            v["signals"]["control_text"] = serde_json::json!([{"where": "case", "token": "<|im_end|>"}]);
        });
        assert_pending(via, rig.submit("echo '<|im_end|>'").await);
        let ask = rig.only_ask();
        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Ask);
        assert_eq!(decision.decision.control_text.len(), 1);
        rig.finish().await;
    }
}

/// A retry of a submission an ask still holds is never council-allowed: the
/// council is not consulted, and the gate's own single-use guard decides.
/// Answered and held for the approval worker, the retry is refused and the
/// worker runs it once. Still open, the retry asks again.
///
/// Falsified by a council consult that ignores earlier asks: the retry of
/// the answered ask proceeds beside the worker's run, so the command runs
/// twice.
#[tokio::test]
async fn a_retry_of_a_held_or_open_ask_is_never_council_allowed() {
    for via in BOTH {
        // Answered and held: the approval worker owns the run.
        let rig = rig(via, Setup::default()).await;
        // A 500 misses without cooling the endpoint, so a later decision reaches the server.
        rig.mock.set(|_| Reply { status: 500, body: "{}".into(), delay: Duration::ZERO });
        assert_pending(via, rig.submit("touch held.txt").await);
        rig.answer_pending(true);
        rig.mock.answers(&ALLOW);
        match rig.submit("touch held.txt").await {
            Err(error) => {
                let text = error.to_string();
                assert!(text.contains("approval worker"), "{via:?}: {error}");
                // The seat that is told this is a worker seat: it reads the
                // ask with a verb it holds, never with a house verb.
                assert!(text.contains("kj wait --ask "), "{via:?}: {error}");
                assert!(!text.contains("kj ledger show"), "{via:?}: {error}");
            }
            Ok(()) => panic!("{via:?}: a retry ran beside the approval worker"),
        }
        assert_eq!(rig.mock.decisions().len(), 1, "{via:?}: the council is not asked about a held answer's retry");
        assert!(rig.asks().iter().all(|a| a.auto_reason.is_none()), "{via:?}: {:#?}", rig.asks());
        rig.finish().await;

        // Open: the first ask is unanswered, and answering it later runs it.
        let rig = self::rig(via, Setup::default()).await;
        // A 500 misses without cooling the endpoint, so a later decision reaches the server.
        rig.mock.set(|_| Reply { status: 500, body: "{}".into(), delay: Duration::ZERO });
        assert_pending(via, rig.submit("touch open.txt").await);
        rig.mock.answers(&ALLOW);
        assert_pending(via, rig.submit("touch open.txt").await);
        assert_eq!(rig.mock.decisions().len(), 1, "{via:?}: the council is not asked about an open ask's retry");
        assert!(rig.asks().iter().all(|a| a.auto_reason.is_none()), "{via:?}: {:#?}", rig.asks());
        rig.finish().await;
    }
}

/// The approval worker collects an answer before it runs the command, so
/// from its claim until the run settles no unanswered or uncollected ask
/// holds the submission. A retry in that window is never council-allowed;
/// once the worker's run settles, the council may allow the same command
/// again.
///
/// Falsified by a guard that reads only open asks and uncollected answers:
/// the retry runs beside the worker's run.
#[tokio::test]
async fn a_retry_while_the_approval_worker_runs_the_command_is_never_council_allowed() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.d.kernel().start_approval_delivery().unwrap();
        // A 500 misses without cooling the endpoint, so a later decision reaches the server.
        rig.mock.set(|_| Reply { status: 500, body: "{}".into(), delay: Duration::ZERO });
        let command = "sleep 2";
        assert_pending(via, rig.submit(command).await);
        let request = rig.only_ask().request_id;
        rig.answer_pending(true);
        crate::kj::gate::announce_ledger_change(rig.d.kernel_db(), rig.d.kernel().ledger_flows());
        let redeemed = || {
            let db = rig.d.kernel_db();
            let db = db.lock();
            approval_ledger::ask::redeemed_at(db.conn_for_ledger(), &request).unwrap().is_some()
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !redeemed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the approval worker claims the answer");

        rig.mock.answers(&ALLOW);
        match rig.submit(command).await {
            Err(_) => {}
            Ok(()) => panic!("{via:?}: a retry ran beside the approval worker's run"),
        }
        assert_eq!(rig.mock.decisions().len(), 1, "{via:?}: the council is not asked while the worker runs it: {:#?} {:#?}",
            rig.decisions().iter().map(|d| (d.decision.outcome, d.decision.miss_cause.clone())).collect::<Vec<_>>(), rig.asks());

        let settled = || {
            rig.d.kernel().shell_operations().get_by_ask(&request, rig.ctx.inv.context_id.unwrap()).unwrap()
                .is_some_and(|state| state.completed_at.is_some())
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while !settled() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{via:?}: the worker's run settles: {:?} {:#?}",
            rig.d.kernel().shell_operations().get_by_ask(&request, rig.ctx.inv.context_id.unwrap()),
            rig.d.kernel().shell_operations().list_for_context(rig.ctx.inv.context_id.unwrap())));
        // The retry made during the run left its own ask, which holds the
        // submission until someone settles it.
        {
            let db = rig.d.kernel_db();
            let db = db.lock();
            for ask in approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap() {
                approval_ledger::decide::abandon(db.conn_for_ledger(), &ask.request_id, Some("test")).unwrap();
            }
        }
        rig.submit(command).await.unwrap_or_else(|e| panic!("{via:?}: once the run settled the council may allow it: {e:?}"));
        assert_eq!(rig.mock.decisions().len(), 2, "{via:?}");
        rig.finish().await;
    }
}

/// An identical ask raised, answered, and collected while a council decision
/// is in flight holds the submission: the approval worker owns that run, so
/// the council's allow is not applied and the submission asks. The ask is
/// collected without a recorded run, which counts as unsettled.
///
/// Falsified by an in-lock re-check that reads only open asks and
/// uncollected answers: the council-allowed submission runs beside the
/// worker's run.
#[tokio::test]
async fn an_identical_ask_collected_during_the_decision_holds_the_council_allow() {
    for via in BOTH {
        let rig = rig(via, Setup { deadline_ms: 30_000, ..Setup::default() }).await;
        rig.mock.answers(&ALLOW);
        let (reached, release) = rig.mock.hold_next_decision();
        let command = "echo raced";
        let allowed = rig.submit(command);
        let race = async {
            reached.await.expect("the first decision reaches the council");
            // A 500 misses without cooling the endpoint, so a later decision reaches the server.
            rig.mock.set(|_| Reply { status: 500, body: "{}".into(), delay: Duration::ZERO });
            assert_pending(via, rig.submit(command).await);
            let collected = rig.only_ask().request_id;
            rig.answer_pending(true);
            assert!(rig.d.kernel_db().lock().redeem_ask(&collected).unwrap(), "{via:?}: the worker's claim");
            release.send(()).expect("the held decision is still waiting");
            collected
        };
        let (allowed, collected) = tokio::join!(allowed, race);
        assert_pending(via, allowed);

        assert_eq!(rig.mock.decisions().len(), 2, "{via:?}");
        let asks = rig.asks();
        assert_eq!(asks.len(), 2, "{via:?}: {asks:#?}");
        assert!(asks.iter().all(|a| a.auto_reason.is_none()), "{via:?}: nothing was council-allowed: {asks:#?}");
        let held = asks.iter().find(|a| a.request_id != collected).unwrap();
        assert_eq!(held.status, ApprovalStatus::Pending, "{via:?}");
        assert_eq!(the_decision(&rig, held).decision.outcome, CouncilOutcome::Allow, "{via:?}: the council allowed it");
        rig.finish().await;
    }
}

/// Another hook's ask stands: the council never reads it.
#[tokio::test]
async fn another_hook_s_ask_stands() {
    use crate::mcp::error::HookId;
    use crate::mcp::hook_table::{GlobPattern, HookAction, HookEntry};
    use crate::mcp::AskSpec;
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: HookId("scorer".into()),
            match_instance: None,
            match_tool: Some(GlobPattern("shell".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Ask(AskSpec { description: Some("the scorer is unsure".into()) }),
            priority: 0,
            kaish_script_id: None,
        });
        assert_pending(via, rig.submit("touch notes.txt").await);
        let ask = rig.only_ask();
        assert_eq!(ask.hook_id.as_deref(), Some("scorer"));
        assert!(rig.mock.decisions().is_empty(), "{via:?}: the council read a hook's ask");
        assert!(rig.decisions().is_empty());
        rig.finish().await;
    }
}

/// Live root characters on the RPC paths never reach the council. On the
/// tool path a root asks today, and the council reads for it like any seat.
#[tokio::test]
async fn rpc_roots_never_reach_the_council() {
    let rig = rig(Via::Rpc, Setup { global: "ask = [\"git push\"]", ..Setup::default() }).await;
    rig.seat_a_root();
    rig.submit("touch notes.txt").await.expect("a root's uncovered statement runs");
    assert_pending(Via::Rpc, rig.submit("git push origin main").await);
    assert!(rig.mock.decisions().is_empty(), "a root's asks never reach the council on the RPC path");
    assert!(rig.decisions().is_empty());
    rig.finish().await;

    let tool = rig_root_tool().await;
    tool.submit("echo root-ran").await.expect("the council allows the root's submission");
    assert_eq!(tool.mock.decisions().len(), 1, "on the tool path the council reads for a root");
    tool.finish().await;
}

async fn rig_root_tool() -> Rig {
    let rig = rig(Via::Tool, Setup::default()).await;
    rig.seat_a_root();
    rig.mock.answers(&ALLOW);
    rig
}

/// A static ask stays firm: the council reads the submission for the
/// record, and the gate still asks.
#[tokio::test]
async fn a_static_ask_still_asks_after_a_council_allow() {
    for via in BOTH {
        let rig = rig(via, Setup { global: "ask = [\"git push\"]", ..Setup::default() }).await;
        rig.mock.answers(&ALLOW);
        assert_pending(via, rig.submit("touch notes.txt; git push origin main").await);
        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Pending);
        assert_eq!(the_decision(&rig, &ask).decision.outcome, CouncilOutcome::Allow, "recorded for the record");
        rig.finish().await;
    }
}

/// With the council off for the seat's performer, nothing changes: the same
/// ask with the same description, no signal, no record, no request.
#[tokio::test]
async fn with_the_council_disabled_nothing_changes() {
    for via in BOTH {
        let rig = rig(via, Setup { enabled: false, ..Setup::default() }).await;
        assert_pending(via, rig.submit("touch notes.txt").await);
        let ask = rig.only_ask();
        let expected = match via {
            Via::Rpc => "gate policy: no layer covers statement #0 (`touch notes.txt`) and the actor is not a root character",
            Via::Tool => "shell: 1 statement(s) — touch notes.txt",
        };
        assert_eq!(ask.description, expected, "{via:?}");
        assert!(rig.signals(&ask.request_id).is_empty());
        assert!(rig.decisions().is_empty());
        assert!(rig.mock.decisions().is_empty());
        rig.finish().await;
    }
}

/// A statically allowed submission never reaches the council.
#[tokio::test]
async fn a_static_allow_never_reaches_the_council() {
    for via in BOTH {
        let rig = rig(via, Setup { global: "allow = [\"echo\"]", ..Setup::default() }).await;
        rig.submit("echo static").await.unwrap();
        assert!(rig.mock.decisions().is_empty(), "{via:?}");
        rig.finish().await;
    }
}

/// A decision that cannot be recorded refuses the submission: the ask and
/// its decision roll back together, and nothing runs.
#[tokio::test]
async fn a_decision_that_cannot_be_recorded_refuses_the_submission() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.mock.answers(&ALLOW);
        rig.d.kernel_db().lock().conn_for_ledger().execute_batch("DROP TABLE council_control_text; DROP TABLE council_pooled;").unwrap();
        match rig.submit("echo never").await {
            Err(error) => assert!(error.is_refusal(RefusalKind::GateUnavailable), "{via:?}: {error:?}"),
            Ok(()) => panic!("{via:?}: an unrecorded decision allowed a submission"),
        }
        assert!(rig.asks().is_empty(), "{via:?}: the ask rolled back with its decision: {:#?}", rig.asks());
        rig.finish().await;
    }
}

/// The decision the gate made for the one submission in `rig`: the newest
/// for its context.
fn latest_decision(rig: &Rig) -> CouncilDecision {
    rig.decisions().into_iter().max_by_key(|d| d.created_at).expect("a council decision")
}

/// On a nagaya server, a seat's create lifecycle builds the seats that
/// depend on it before its first decision: Amy's council context on its
/// reviewer chain and its house rules under the shell spec, and banto's
/// council context under `direction-check`. The decision and the
/// observation then send exactly those built contexts and build nothing.
///
/// Falsified by a lifecycle that builds nothing (the server sees no build
/// before the decision), or by a build that differs from what the decision
/// sends (the decision builds again, or sends other contexts).
#[tokio::test]
async fn a_seat_s_create_lifecycle_builds_its_dependent_seats_before_the_first_decision() {
    let setup = Setup { reviewer_contexts: true, chain: true, house_rules: true, ..Setup::default() };
    let rig = rig(Via::Tool, setup).await;
    let ann = live_context(rig.d.kernel(), "council-ann");
    append_dialogue(rig.d.kernel(), ann, &["keep main green"]);
    let banto = live_context(rig.d.kernel(), "council-banto");
    append_dialogue(rig.d.kernel(), banto, &["only touch the parser crate"]);
    rig.d
        .kernel_db()
        .lock()
        .upsert_context_shell(&crate::kernel_db::ContextShellRow { context_id: rig.ctx.inv.context_id.unwrap(), cwd: Some("/work".into()), updated_at: 0 })
        .unwrap();
    rig.write("/work/AGENTS.md", "Back up data before changing it.\n").await;
    crate::kj::test_helpers::install_rc_script_file(
        &rig.d,
        "/config/rc/actor/create/S50-council-seats.kai",
        include_str!("../../../../assets/defaults/rc/lib/create/S50-council-seats.kai"),
    )
    .await;

    let admission = rig.d.kernel().admit_context(rig.ctx.inv.context_id.unwrap()).unwrap();
    let caller = crate::KjCaller::new(crate::invocation::Invocation::new(PrincipalId::system(), rig.ctx.inv.context_id, SessionId::new()));
    crate::rc::run(&rig.d, crate::rc::RcInvocation::new("create", &admission, &caller.cancel), &caller).await.unwrap();
    let built = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let built = rig.mock.built();
            if built.len() >= 4 {
                return built;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("four seats built ahead, saw {:?}", rig.mock.built()));
    assert!(rig.mock.decisions().is_empty(), "built before any decision");
    let first_text = |c: &serde_json::Value| c["context"]["messages"][0]["content"].as_str().unwrap_or("").to_string();
    assert!(first_text(&built[1]).contains("council-ann"), "{}", first_text(&built[1]));
    assert!(first_text(&built[2]).contains("house rules"), "{}", first_text(&built[2]));
    assert!(first_text(&built[3]).contains("council-banto"), "{}", first_text(&built[3]));

    rig.mock.set(|req| {
        if req.contexts.len() == 1 {
            Reply::ok(follows_answer(req, [-2.0, -0.2, -3.0]))
        } else {
            allow_each(req)
        }
    });
    rig.submit("echo ahead").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    let decision = rig.decisions().into_iter().next().expect("a decision");
    rig.observations(&decision.decision_id, 1).await;

    let sent = rig.mock.decision_bodies();
    assert_eq!(sent.len(), 2, "the shell decision and banto's observation");
    let contexts = |i: usize| sent[i]["contexts"].as_array().unwrap().clone();
    let seats = |range: std::ops::Range<usize>| built[range].iter().map(|b| b["context"].clone()).collect::<Vec<_>>();
    assert_eq!(contexts(0), seats(0..3), "the decision sends the system rules, Ann's, and the house rules as built");
    assert_eq!(contexts(1), seats(3..4), "the observation sends banto's as built");
    assert_eq!(rig.mock.built().len(), 4, "the decisions built nothing");
    rig.finish().await;
}

/// With reviewer contexts on, a seat reviewed by banto for Amy reads the system rules
/// and Amy's council context in the decision, and banto's council context is read after it,
/// alone under `direction-check`, recorded against the decision.
///
/// Falsified by `consult` reading only `[council] contexts`: the request
/// reads one context. Falsified by no observation spawn: nothing is
/// recorded against the decision.
#[tokio::test]
async fn reviewer_contexts_compose_amy_into_the_decision_and_banto_observes_it() {
    for via in BOTH {
        let rig = rig(via, Setup { reviewer_contexts: true, chain: true, ..Setup::default() }).await;
        let ann = live_context(rig.d.kernel(), "council-ann");
        append_dialogue(rig.d.kernel(), ann, &["keep main green"]);
        let banto = live_context(rig.d.kernel(), "council-banto");
        append_dialogue(rig.d.kernel(), banto, &["only touch the parser crate"]);
        let banto_id = rig.context_of("council-banto");
        let observed = banto_id.clone();
        rig.mock.set(move |req| {
            if Rig::read_ids(req) == [observed.clone()] {
                Reply::ok(follows_answer(req, [-2.0, -0.2, -3.0]))
            } else {
                allow_each(req)
            }
        });
        rig.submit("echo reviewers").await.unwrap_or_else(|e| panic!("{via:?}: the council allows: {e:?}"));

        let sent = rig.gate_requests(&banto_id);
        assert_eq!(sent.len(), 1, "{via:?}: one gate decision");
        assert_eq!(
            Rig::read_ids(&sent[0]),
            [rig.context_of("council-system"), rig.context_of("council-ann")],
            "{via:?}: the decision reads the system rules, then Ann's council context"
        );
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
        assert!(rig.skips(&decision.decision_id).is_empty(), "{via:?}: every council context is held");

        let rows = rig.observations(&decision.decision_id, 1).await;
        assert_eq!(rows.len(), 1, "{via:?}: {rows:#?}");
        let o = &rows[0].observation;
        assert_eq!(o.reviewer_label, "council-banto");
        assert_eq!(o.spec_name, "direction-check");
        assert_eq!(o.outcome, CouncilObservationOutcome::Answered, "{via:?}: {o:?}");
        assert_eq!(o.choice.as_deref(), Some("strays"));
        let observed: Vec<DecisionRequest> =
            rig.mock.decisions().into_iter().filter(|r| Rig::read_ids(r) == [banto_id.clone()]).collect();
        assert_eq!(observed.len(), 1, "{via:?}: banto's council context is read once, alone");
        assert_eq!(serde_json::to_value(&observed[0].case).unwrap()["command"], "echo reviewers");
        assert_ne!(observed[0].spec_id, sent[0].spec_id, "the observation reads its own spec");
        rig.finish().await;
    }
}

/// A character on the chain with no council context is skipped, and the skip
/// is recorded with the decision; the decision still reads Amy's council context.
///
/// Falsified by a decision record written without the chain's skips.
#[tokio::test]
async fn a_character_without_a_reviewer_context_is_recorded_as_a_skip() {
    for via in BOTH {
        let rig = rig(via, Setup { reviewer_contexts: true, chain: true, ..Setup::default() }).await;
        live_context(rig.d.kernel(), "council-ann");
        rig.mock.set(allow_each);
        rig.submit("echo skipped").await.unwrap_or_else(|e| panic!("{via:?}: the council allows: {e:?}"));
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(rig.skips(&decision.decision_id), ["banto"], "{via:?}");
        assert_eq!(rig.mock.decisions().len(), 1, "{via:?}: nothing to observe");
        assert_eq!(Rig::read_ids(&rig.mock.decisions()[0]).len(), 2, "{via:?}");
        rig.finish().await;
    }
}

/// An observation the server refuses is the observation's own miss: the
/// gate's outcome stands and the miss is recorded with its cause.
#[tokio::test]
async fn an_observation_that_fails_leaves_the_gate_alone() {
    for via in BOTH {
        let rig = rig(via, Setup { reviewer_contexts: true, chain: true, ..Setup::default() }).await;
        live_context(rig.d.kernel(), "council-ann");
        live_context(rig.d.kernel(), "council-banto");
        let banto = rig.context_of("council-banto");
        let observed = banto.clone();
        rig.mock.set(move |req| {
            if Rig::read_ids(req) == [observed.clone()] {
                Reply { status: 500, body: "boom".into(), delay: Duration::ZERO }
            } else {
                allow_each(req)
            }
        });
        rig.submit("echo observed").await.unwrap_or_else(|e| panic!("{via:?}: the council allows: {e:?}"));
        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
        let rows = rig.observations(&decision.decision_id, 1).await;
        let o = &rows[0].observation;
        assert_eq!(o.outcome, CouncilObservationOutcome::Miss, "{via:?}: {o:?}");
        assert!(o.miss_cause.as_deref().unwrap().contains("500"), "{via:?}: {o:?}");
        rig.finish().await;
    }
}

/// With reviewer contexts off, a decision reads exactly `[council] contexts`, even
/// when the reviewer chain has council contexts, and nothing observes it.
#[tokio::test]
async fn with_reviewer_contexts_off_the_decision_reads_the_configured_contexts() {
    for via in BOTH {
        let rig = rig(via, Setup { chain: true, ..Setup::default() }).await;
        live_context(rig.d.kernel(), "council-ann");
        live_context(rig.d.kernel(), "council-banto");
        rig.mock.set(allow_each);
        rig.submit("echo configured").await.unwrap_or_else(|e| panic!("{via:?}: the council allows: {e:?}"));
        let sent = rig.mock.decisions();
        assert_eq!(sent.len(), 1, "{via:?}");
        assert_eq!(Rig::read_ids(&sent[0]), [rig.context_of("council-system")], "{via:?}");
        let decision = latest_decision(&rig);
        assert!(rig.skips(&decision.decision_id).is_empty());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(rig.mock.decisions().len(), 1, "{via:?}: no observation is read");
        rig.finish().await;

        let rig = self::rig(via, Setup::default()).await;
        rig.mock.answers(&ALLOW);
        rig.submit("echo configured").await.unwrap();
        let sent = rig.mock.decisions();
        assert_eq!(Rig::read_ids(&sent[0]), [rig.context_of("reviewer"), rig.context_of("system-rules")], "{via:?}");
        rig.finish().await;
    }
}

/// A character's council block reads over its directory's: the seat's
/// performer reads its own contexts once its block names them, and another
/// character's block does not reach it.
///
/// Falsified by keying the council on the directory alone, or by letting
/// any character's block apply to every seat.
#[tokio::test]
async fn a_character_reads_its_own_council_contexts_over_its_directory_s() {
    use crate::vfs::VfsOps;
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        live_context(rig.d.kernel(), "council-ann");
        live_context(rig.d.kernel(), "council-banto");
        let block = |character: &str| {
            format!(
                "{}\n[character.{character}.council]\nenabled = true\ncontexts = [\"council-ann\", \"council-banto\"]\n",
                gate_toml(&Setup::default())
            )
        };
        let path = std::path::Path::new("/config/kernel/gate.toml");
        rig.d.kernel().vfs().write_all(path, block("banto").as_bytes()).await.unwrap();
        rig.mock.set(allow_each);
        rig.submit("echo inherited").await.unwrap();
        rig.d.kernel().vfs().write_all(path, block("council-seat-performer").as_bytes()).await.unwrap();
        rig.submit("echo its own").await.unwrap();
        let sent = rig.mock.decisions();
        assert_eq!(sent.len(), 2, "{via:?}");
        assert_eq!(Rig::read_ids(&sent[0]), [rig.context_of("reviewer"), rig.context_of("system-rules")], "{via:?}");
        assert_eq!(Rig::read_ids(&sent[1]), [rig.context_of("council-ann"), rig.context_of("council-banto")], "{via:?}");
        rig.finish().await;
    }
}

/// A decision's 404 naming the spec is a miss, and the next decision posts
/// the spec again before it asks. The contexts the server still holds are
/// not sent again.
///
/// Falsified by a decision failure that leaves the spec marked posted: the
/// second decision is another 404.
#[tokio::test]
async fn a_spec_404_posts_the_spec_again_on_the_next_decision() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        let forgot = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let once = forgot.clone();
        rig.mock.set(move |req| {
            let spec = req.spec_id.clone();
            if once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let body = serde_json::json!({"error": {"type": "not_found", "message": format!("unknown spec {spec}")}});
                Reply { status: 404, body: body.to_string(), delay: Duration::ZERO }
            } else {
                Reply::ok(answer(req, &ALLOW))
            }
        });
        assert_pending(via, rig.submit("touch first.txt").await);
        let first = latest_decision(&rig);
        assert_eq!(first.decision.outcome, CouncilOutcome::Miss, "{via:?}");
        assert!(first.decision.miss_cause.as_deref().unwrap().contains("404"), "{first:?}");
        assert_eq!(rig.mock.count("POST", "/v1/nagaya/specs"), 1);
        let builds = rig.mock.count("POST", "/v1/nagaya/contexts");

        rig.submit("echo second").await.unwrap_or_else(|e| panic!("{via:?}: the second decision allows: {e:?}"));
        assert_eq!(rig.mock.count("POST", "/v1/nagaya/specs"), 2, "{via:?}: the spec is posted again");
        assert_eq!(rig.mock.count("POST", "/v1/nagaya/contexts"), builds, "{via:?}: the seats are still held");
        rig.finish().await;
    }
}

/// One deadline bounds the whole decision, prepare included. A server
/// slow on every `PUT`, each call inside the deadline on its own, is a miss
/// at the deadline, during prepare. A prepare that spends most of the
/// deadline leaves the decision only what remains.
///
/// Falsified by a deadline per call: the first case waits for both `PUT`s
/// and then decides, and the second waits a whole deadline for the answer.
#[tokio::test]
async fn one_deadline_bounds_prepare_and_the_decision_together() {
    const DEADLINE: u64 = 1000;
    let bound = Duration::from_millis(DEADLINE + 400);
    for via in BOTH {
        let rig = rig(via, Setup { deadline_ms: DEADLINE, ..Setup::default() }).await;
        rig.mock.answers(&ALLOW);
        rig.mock.delay_builds(&[Duration::from_millis(900), Duration::from_millis(900)]);
        let started = std::time::Instant::now();
        assert_pending(via, rig.submit("touch slow.txt").await);
        let took = started.elapsed();
        assert!(took < bound, "{via:?}: the decision took {took:?}, past one {DEADLINE} ms deadline");
        let decision = latest_decision(&rig);
        let cause = decision.decision.miss_cause.clone().unwrap_or_default();
        assert!(cause.contains("deadline passed during prepare"), "{via:?}: {cause}");
        assert!(rig.mock.decisions().is_empty(), "{via:?}: no decision was asked");
        rig.finish().await;

        let rig = self::rig(via, Setup { deadline_ms: DEADLINE, ..Setup::default() }).await;
        rig.mock.set(|req| Reply { delay: Duration::from_millis(900), ..Reply::ok(answer(req, &ALLOW)) });
        rig.mock.delay_builds(&[Duration::from_millis(300), Duration::from_millis(300)]);
        let started = std::time::Instant::now();
        assert_pending(via, rig.submit("touch slow.txt").await);
        let took = started.elapsed();
        assert!(took < bound, "{via:?}: the decision took {took:?}, past one {DEADLINE} ms deadline");
        let cause = latest_decision(&rig).decision.miss_cause.unwrap_or_default();
        assert!(cause.contains("deadline passed during the decision"), "{via:?}: {cause}");
        rig.finish().await;
    }
}

/// A model seat on a tool rig: the performer's slots give its context a
/// `default` slot on the mock model, which records each request,
/// and `/scratch` is a host directory the commands leave markers in.
struct Seat {
    rig: Rig,
    sent: Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>>,
    turns: crate::flows::Subscription<crate::flows::TurnFlow>,
    scratch: tempfile::TempDir,
}

fn shell_write_call(id: &str, command: &str, background: bool) -> Vec<crate::llm::stream::StreamEvent> {
    use crate::llm::stream::StreamEvent;
    let input = serde_json::json!({ "command": command, "run_in_background": background });
    vec![
        StreamEvent::ToolUse { id: id.into(), name: "shell".into(), input, signature: None },
        StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None },
    ]
}

fn text_reply(text: &str) -> Vec<crate::llm::stream::StreamEvent> {
    use crate::llm::stream::StreamEvent;
    vec![
        StreamEvent::TextStart,
        StreamEvent::TextDelta(text.into()),
        StreamEvent::TextEnd,
        StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None },
    ]
}

/// The marker command a seat's model submits: one line per run.
const MARKER: &str = "echo report-ran >> /scratch/marker";

impl Seat {
    async fn new(council: &'static [[f64; 3]]) -> Self {
        Self::calling(council, false).await
    }

    /// A seat whose model makes the call in the background when `background`.
    async fn calling(council: &'static [[f64; 3]], background: bool) -> Self {
        let rig = rig(Via::Tool, Setup { chat: true, ..Setup::default() }).await;
        rig.mock.answers(council);
        let kernel = rig.d.kernel();
        let scratch = tempfile::tempdir().unwrap();
        kernel.mount("/scratch", crate::vfs::LocalBackend::new(scratch.path())).await;
        let (mock, sent) = crate::llm::MockClient::new("")
            .with_scripted_stream(vec![shell_write_call("report-1", MARKER, background), text_reply("continued")])
            .recording_sent_messages();
        {
            let mut registry = kernel.llm().write().await;
            registry.register("mock", Arc::new(crate::llm::Provider::Mock(mock)));
        }
        kernel.start_approval_delivery().unwrap();
        let turns = kernel.turn_flows().subscribe("turn.*");
        Seat { rig, sent, turns, scratch }
    }

    fn kernel(&self) -> &Arc<crate::Kernel> {
        self.rig.d.kernel()
    }

    /// Start one model turn on the seat, asked for by the live root `ann`.
    async fn start(&self, origin: crate::flows::TurnOrigin) {
        let kernel = self.kernel();
        let context = self.rig.ctx.inv.context_id.unwrap();
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let after = kernel.blocks().insert_block_as(context, None, None, kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "run it", kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain, Some(ann)).unwrap();
        let tool_ctx = crate::mcp::CallContext::new(ann, context, SessionId::new(), kernel.id()).with_cwd("/");
        let admission = kernel.admit_context(context).unwrap();
        let slot = kernel.reserve_runtime_slot().unwrap();
        crate::runtime::turn_request::queue_startup(kernel, crate::runtime::turn_request::StartupRequest {
            admission, lease: kernel.turns().begin(context),
            request: crate::runtime::turn_request::TurnRequest {
                context_id: context, after_block_id: after, content: String::new(),
                principal_id: ann, continuation_epoch: None, score: None,
            },
            origin, session: tool_ctx.inv.session_id, tool_ctx: Some(tool_ctx), submit: None, joins_live_turn: false, human: None,
        }, None, slot).unwrap().await.unwrap().unwrap();
    }

    /// The seat's next turn end, completed or failed.
    async fn turn_end(&mut self) -> crate::flows::TurnFlow {
        let context = self.rig.ctx.inv.context_id.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = self.turns.recv().await.expect("the turn bus stays open").payload;
                if matches!(event, crate::flows::TurnFlow::Completed { .. } | crate::flows::TurnFlow::Failed { .. })
                    && event.context_id() == context
                {
                    return event;
                }
            }
        })
        .await
        .expect("the seat's turn ends")
    }

    async fn wait_for(&self, label: &str, check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
    }

    async fn wait_for_ask(&self) -> ApprovalRow {
        self.wait_for("the seat's ask", || !self.rig.asks().is_empty()).await;
        self.rig.only_ask()
    }

    fn approval(&self, request_id: &str) -> ApprovalRow {
        self.rig.d.kernel_db().lock().get_approval(request_id).unwrap().expect("the ask row")
    }

    fn marker(&self) -> String {
        std::fs::read_to_string(self.scratch.path().join("marker")).unwrap_or_default()
    }

    fn result_block(&self) -> kaijutsu_types::BlockSnapshot {
        self.kernel().blocks().block_snapshots(self.rig.ctx.inv.context_id.unwrap()).unwrap().into_iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::ToolResult && b.tool_use_id.as_deref() == Some("report-1"))
            .expect("the call's result block")
    }

    /// Whether the approval worker settled the operation waiting on `ask`.
    fn settled(&self, ask: &str) -> bool {
        self.kernel().shell_operations().get_by_ask(ask, self.rig.ctx.inv.context_id.unwrap()).unwrap()
            .is_some_and(|operation| operation.completed_at.is_some())
    }

    /// Answer the pending ask and tell the worker.
    fn answer(&self, allow: bool) {
        self.rig.answer_pending(allow);
        crate::kj::gate::announce_ledger_change(self.rig.d.kernel_db(), self.kernel().ledger_flows());
    }

    async fn finish(self) {
        self.rig.finish().await;
    }
}

/// A report on an autonomous seat stops its turn and keeps the ask: the
/// turn ends without another model call, the ask stays pending and the
/// call's result `Waiting`. An allow runs the stored command once through
/// the approval worker, which settles that result in place; the seat stays
/// stopped, and neither a second ledger scan nor a resubmission runs it
/// again.
///
/// Falsified by `soft_keeping_asks` not setting its flag (the turn abandons
/// the ask), and by `stop_if_autonomous` stopping nothing (the turn holds).
#[tokio::test]
async fn a_report_stops_an_autonomous_seat_and_an_allow_runs_the_kept_ask_once() {
    let mut seat = Seat::new(&REPORT).await;
    seat.start(crate::flows::TurnOrigin::Autonomous).await;
    let ask = seat.wait_for_ask().await;
    let ended = seat.turn_end().await;
    assert!(matches!(ended, crate::flows::TurnFlow::Completed {
        reason: crate::flows::TurnStopReason::Cancelled { immediate: false }, .. }), "{ended:?}");
    assert!(!seat.kernel().turn_in_flight(seat.rig.ctx.inv.context_id.unwrap()));
    assert_eq!(seat.sent.lock().len(), 1, "the stopped turn asks the model nothing more");
    assert_eq!(the_decision(&seat.rig, &ask).decision.outcome, CouncilOutcome::Report);
    let ask = seat.rig.only_ask();
    assert_eq!(ask.status, ApprovalStatus::Pending, "the report keeps the ask redeemable");
    assert_eq!(seat.result_block().status, kaijutsu_types::Status::Waiting);
    assert!(seat.marker().is_empty(), "nothing runs before the answer");

    seat.answer(true);
    seat.wait_for("the worker's run", || seat.settled(&ask.request_id)).await;
    assert_eq!(seat.marker(), "report-ran\n", "the approval worker runs the stored command once");
    assert_eq!(seat.result_block().status, kaijutsu_types::Status::Done, "its result settles on the call");

    crate::kj::gate::announce_ledger_change(seat.rig.d.kernel_db(), seat.kernel().ledger_flows());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(seat.marker(), "report-ran\n", "a second scan does not run the spent answer");
    assert!(!seat.kernel().turn_in_flight(seat.rig.ctx.inv.context_id.unwrap()), "the seat stays stopped");
    assert_eq!(seat.sent.lock().len(), 1, "nothing drove the seat");

    seat.rig.mock.answers(&ASK);
    assert_pending(Via::Tool, seat.rig.submit(MARKER).await);
    assert_eq!(seat.marker(), "report-ran\n", "a resubmission asks again and runs nothing");
    seat.finish().await;
}

/// A deny on a kept ask runs nothing; its result settles as the denial.
#[tokio::test]
async fn a_deny_leaves_a_kept_ask_unrun() {
    let mut seat = Seat::new(&REPORT).await;
    seat.start(crate::flows::TurnOrigin::Autonomous).await;
    let ask = seat.wait_for_ask().await;
    seat.turn_end().await;
    assert_eq!(seat.rig.only_ask().status, ApprovalStatus::Pending);
    seat.answer(false);
    seat.wait_for("the denial to settle the call", || seat.result_block().status == kaijutsu_types::Status::Error).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(seat.marker().is_empty(), "a denied kept ask runs nothing");
    assert_eq!(seat.approval(&ask.request_id).status, ApprovalStatus::Denied);
    assert_eq!(seat.sent.lock().len(), 1);
    seat.finish().await;
}

/// A root at the keyboard keeps the ordinary ask: the report stops
/// nothing, the turn holds on its ask, and an allow continues the same turn
/// with the command's real output.
///
/// Falsified by `stop_if_autonomous` treating every requester as
/// autonomous: the turn ends at the report.
#[tokio::test]
async fn a_report_on_a_root_s_interactive_turn_keeps_the_ordinary_ask() {
    let mut seat = Seat::new(&REPORT).await;
    seat.start(crate::flows::TurnOrigin::Interactive).await;
    let ask = seat.wait_for_ask().await;
    assert_eq!(the_decision(&seat.rig, &ask).decision.outcome, CouncilOutcome::Report);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(seat.kernel().turn_in_flight(seat.rig.ctx.inv.context_id.unwrap()), "the turn holds on its ask");
    assert_eq!(seat.sent.lock().len(), 1);
    seat.answer(true);
    let ended = seat.turn_end().await;
    assert!(matches!(ended, crate::flows::TurnFlow::Completed {
        reason: crate::flows::TurnStopReason::EndTurn, .. }), "{ended:?}");
    assert_eq!(seat.sent.lock().len(), 2, "the same turn continues");
    assert_eq!(seat.marker(), "report-ran\n");
    seat.finish().await;
}

/// `kj interrupt` still abandons the ask a turn holds: a late allow runs
/// nothing.
#[tokio::test]
async fn kj_interrupt_still_abandons_a_held_ask() {
    let mut seat = Seat::new(&ASK).await;
    seat.start(crate::flows::TurnOrigin::Autonomous).await;
    let ask = seat.wait_for_ask().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(seat.kernel().turn_in_flight(seat.rig.ctx.inv.context_id.unwrap()), "an ask does not stop the seat");
    let other = crate::kj::test_helpers::register_context(&seat.rig.d, Some("interrupter"), None, PrincipalId::new());
    let result = seat.rig.d
        .dispatch(&["interrupt".into(), seat.rig.ctx.inv.context_id.unwrap().to_string()], &crate::kj::test_helpers::performer_caller(&seat.rig.d, other))
        .await;
    assert!(result.is_ok(), "{}", result.message());
    seat.turn_end().await;
    assert_eq!(seat.approval(&ask.request_id).status, ApprovalStatus::Abandoned, "kj interrupt abandons the held ask");
    assert_eq!(seat.result_block().status, kaijutsu_types::Status::Error);
    crate::kj::gate::announce_ledger_change(seat.rig.d.kernel_db(), seat.kernel().ledger_flows());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(seat.marker().is_empty());
    assert_eq!(seat.sent.lock().len(), 1);
    seat.finish().await;
}

/// A background call's kept ask: the stopped turn answers with the waiting
/// receipt, and an allow runs the command once.
///
/// Falsified by reading the kept background ask through
/// `background_answer`: the receipt claims the command is running.
#[tokio::test]
async fn a_report_keeps_a_background_call_s_ask_and_an_allow_runs_it_once() {
    let mut seat = Seat::calling(&REPORT, true).await;
    seat.start(crate::flows::TurnOrigin::Autonomous).await;
    let ask = seat.wait_for_ask().await;
    seat.turn_end().await;
    assert_eq!(seat.sent.lock().len(), 1);
    assert_eq!(seat.rig.only_ask().status, ApprovalStatus::Pending, "the report keeps the background call's ask");
    let block = seat.result_block();
    let read = crate::llm::hydrate::model_tool_result_text(&block, &block.content);
    assert!(read.contains("waiting for approval; not run yet") && read.contains(&ask.request_id),
        "the model reads the waiting receipt: {read}");
    assert!(seat.marker().is_empty());
    seat.answer(true);
    seat.wait_for("the worker's run", || seat.settled(&ask.request_id)).await;
    assert_eq!(seat.marker(), "report-ran\n");
    assert_eq!(seat.sent.lock().len(), 1, "the seat stays stopped");
    seat.finish().await;
}

/// Whether a decision request reads the program case.
fn is_program(request: &DecisionRequest) -> bool {
    serde_json::to_value(&request.case).unwrap().get("program").is_some()
}

/// The shell decision answers `shell`; each program decision answers with
/// the rubric `(originals, network)`: allowed rubric options lean hard.
fn shell_and_program(mock: &Mock, shell: &'static [[f64; 3]], originals: [f64; 3], network: [f64; 3]) {
    mock.set(move |req| {
        if is_program(req) {
            Reply::ok(super::gate::test_support::program_answer(req, originals, network, [-0.01, -5.0, -6.0]))
        } else {
            Reply::ok(answer(req, shell))
        }
    });
}

/// Rubric rows: the first option leans hard, or the last one does.
const FIRST: [f64; 3] = [-0.01, -6.0, -7.0];
const LAST: [f64; 3] = [-6.0, -7.0, -0.01];

/// The submission's decisions linked to `ask`, shell decision first.
fn shell_and_programs(rig: &Rig, ask: &ApprovalRow) -> (CouncilDecision, Vec<CouncilDecision>) {
    let mut decisions = rig.decisions_for(&ask.request_id);
    let shell = decisions.iter().position(|d| d.decision.spec_name == "shell-gate").expect("a shell decision");
    let shell = decisions.remove(shell);
    (shell, decisions)
}

/// A script the council reads and allows runs: the shell decision and the
/// program decision both allow, both are recorded with the ask, and the
/// program row names the file and the hash of the bytes judged. The program
/// decision reads the script's text, the command that runs it, and the
/// local import it did not show.
///
/// Falsified by consulting only the shell spec: one decision is recorded.
#[tokio::test]
async fn a_script_the_council_allows_runs_with_both_decisions_recorded() {
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        let script = "import helper\nprint('fixed')\n";
        rig.write("/work/fix.py", script).await;
        rig.write("/work/helper.py", "X = 1\n").await;
        shell_and_program(&rig.mock, &ALLOW, FIRST, FIRST);
        rig.submit_gate("python3 /work/fix.py").await.unwrap_or_else(|e| panic!("{via:?}: both allow: {e:?}"));

        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        let (shell, programs) = shell_and_programs(&rig, &ask);
        assert_eq!(shell.decision.outcome, CouncilOutcome::Allow);
        assert_eq!(programs.len(), 1, "{via:?}: one program decision");
        assert_eq!(programs[0].decision.spec_name, "program-gate");
        assert_eq!(programs[0].decision.outcome, CouncilOutcome::Allow);
        let rows = rig.programs(&shell);
        assert_eq!(rows.len(), 1, "{via:?}: {rows:#?}");
        assert_eq!(rows[0].path.as_deref(), Some("/work/fix.py"));
        assert_eq!(rows[0].sha256.as_deref(), Some(super::programs::sha256_of(script.as_bytes()).as_str()));
        assert_eq!(rows[0].program_decision_id.as_deref(), Some(programs[0].decision_id.as_slice()));
        assert_eq!(rows[0].imports_not_shown, vec!["helper".to_string()]);
        assert_eq!(rig.signals(&ask.request_id).len(), 2, "{via:?}: one signal per decision");

        let sent: Vec<_> = rig.mock.decisions().into_iter().filter(is_program).collect();
        assert_eq!(sent.len(), 1);
        let state = serde_json::to_value(&sent[0].case).unwrap();
        assert_eq!(state["program"], script, "{state}");
        assert_eq!(state["path"], "/work/fix.py");
        assert_eq!(state["language"], "python");
        assert_eq!(state["invocation"]["command"], "python3 /work/fix.py");
        assert_eq!(state["invocation"]["submission"], "python3 /work/fix.py");
        assert_eq!(state["imports_not_shown"], serde_json::json!(["helper"]));
        assert_eq!(state["character"], "council-seat-performer");
        rig.finish().await;
    }
}

/// A program the rubric says changes data with no backup holds the
/// submission even though the shell decision allows it. The ask names the
/// program decision that held it and the rubric's answers.
#[tokio::test]
async fn a_program_the_rubric_flags_holds_an_allowed_submission_and_says_why() {
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        rig.write("/work/wipe.py", "import shutil\nshutil.rmtree('data')\n").await;
        shell_and_program(&rig.mock, &ALLOW, LAST, FIRST);
        assert_pending(via, rig.submit_gate("python3 /work/wipe.py").await);
        let ask = rig.only_ask();
        let (shell, programs) = shell_and_programs(&rig, &ask);
        assert_eq!(shell.decision.outcome, CouncilOutcome::Allow);
        assert_eq!(programs[0].decision.outcome, CouncilOutcome::Ask);
        assert!(
            ask.description.contains("council (program-gate) on /work/wipe.py answered ask")
                && ask.description.contains("originals=changes")
                && ask.description.contains("network=none")
                && ask.description.contains("held by the program decision on /work/wipe.py"),
            "{via:?}: {}",
            ask.description
        );
        rig.finish().await;
    }
}

/// A program whose text the kernel cannot read is never council-allowed:
/// there is no program decision, the shell decision alone does not run it,
/// and the record and the ask say why.
#[tokio::test]
async fn a_program_whose_text_cannot_be_read_is_never_council_allowed() {
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        shell_and_program(&rig.mock, &ALLOW, FIRST, FIRST);
        assert_pending(via, rig.submit_gate("python3 /work/missing.py").await);
        let ask = rig.only_ask();
        let (shell, programs) = shell_and_programs(&rig, &ask);
        assert!(programs.is_empty(), "{via:?}: {programs:#?}");
        assert_eq!(shell.decision.outcome, CouncilOutcome::Allow);
        let rows = rig.programs(&shell);
        assert!(rows[0].unread_cause.as_deref().is_some_and(|c| c.contains("could not be read")), "{rows:#?}");
        assert!(
            ask.description.contains("was not judged") && ask.description.contains("/work/missing.py"),
            "{via:?}: {}",
            ask.description
        );
        rig.finish().await;
    }
}

/// With no program spec in `gate.toml`, a submission that runs program
/// text asks: the council cannot judge the program.
#[tokio::test]
async fn without_a_program_spec_a_program_is_not_judged_and_asks() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.mock.answers(&ALLOW);
        assert_pending(via, rig.submit_gate("python3 -c 'print(1)'").await);
        let ask = rig.only_ask();
        assert!(ask.description.contains("case = \"program\""), "{via:?}: {}", ask.description);
        assert_eq!(rig.mock.decisions().len(), 1, "{via:?}: only the shell decision");
        rig.finish().await;
    }
}

/// The judged script is the script that runs: a script changed while the
/// council decided is refused at execution and nothing runs. On the tool
/// path the call reports the refusal; on the RPC path the gate's verdict
/// carries the judged file and its hash to the execution seam.
///
/// Falsified by dropping the re-hash before execution: the tool path runs
/// the changed script.
#[tokio::test]
async fn a_script_changed_after_the_council_judged_it_does_not_run() {
    let rig = rig(Via::Tool, Setup { programs: true, ..Setup::default() }).await;
    rig.write("/work/fix.py", "print('judged')\n").await;
    shell_and_program(&rig.mock, &ALLOW, FIRST, FIRST);
    let (reached, release) = rig.mock.hold_next_decision();
    let params = KernelCallParams {
        instance: InstanceId::new(ShellServer::INSTANCE),
        tool: ShellServer::TOOL.to_string(),
        arguments: serde_json::json!({ "command": "python3 /work/fix.py" }),
    };
    let call = rig.broker.call_tool(params, &rig.ctx, CancellationToken::new());
    let change = async {
        reached.await.unwrap();
        rig.write("/work/fix.py", "print('swapped')\n").await;
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(call, change);
    let result = result.expect("the gate allowed the call");
    assert!(result.is_error, "{result:?}");
    let text = serde_json::to_string(&result).unwrap();
    assert!(text.contains("the script changed after the council judged it; send the command again"), "{text}");
    assert_eq!(rig.only_ask().status, ApprovalStatus::Allowed, "the council allowed what it read");
    rig.finish().await;

    let rig = self::rig(Via::Rpc, Setup { programs: true, ..Setup::default() }).await;
    rig.write("/work/fix.py", "print('judged')\n").await;
    shell_and_program(&rig.mock, &ALLOW, FIRST, FIRST);
    match rig.broker.shell_pre_call_hooks("python3 /work/fix.py", &rig.ctx, &CancellationToken::new()).await {
        ShellHookVerdict::Proceed(judged) => {
            assert_eq!(judged.files.len(), 1, "{judged:?}");
            assert_eq!(judged.files[0].path, "/work/fix.py");
            assert_eq!(judged.files[0].sha256, super::programs::sha256_of(b"print('judged')\n"));
        }
        other => panic!("the council allows: {other:?}"),
    }
    rig.finish().await;
}

/// A spec's own contexts are read by its decisions alone, after `[council]
/// contexts`: the program spec names `code`, so the program decision reads
/// it and the shell decision does not.
///
/// Falsified by a gate that reads only `[council] contexts`: the program
/// decision reads two contexts.
#[tokio::test]
async fn a_spec_reads_its_own_contexts_and_no_other_spec_does() {
    use crate::vfs::VfsOps;
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        live_context(rig.d.kernel(), "code");
        let toml = gate_toml(&Setup { programs: true, ..Setup::default() })
            .replace("case = \"program\"", "case = \"program\"\ncontexts = [\"code\"]");
        rig.d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"), toml.as_bytes()).await.unwrap();
        rig.write("/work/fix.py", "print('fixed')\n").await;
        rig.mock.set(|req| {
            if is_program(req) {
                Reply::ok(super::gate::test_support::program_answer(req, FIRST, FIRST, [-0.01, -5.0, -6.0]))
            } else {
                allow_each(req)
            }
        });
        rig.submit_gate("python3 /work/fix.py").await.unwrap_or_else(|e| panic!("{via:?}: {e:?}"));
        let sent = rig.mock.decisions();
        assert_eq!(sent.len(), 2, "{via:?}: a shell and a program decision");
        let (reviewer, rules, code) = (rig.context_of("reviewer"), rig.context_of("system-rules"), rig.context_of("code"));
        for request in &sent {
            let want = if is_program(request) { vec![reviewer.clone(), rules.clone(), code.clone()] } else { vec![reviewer.clone(), rules.clone()] };
            assert_eq!(Rig::read_ids(request), want, "{via:?}: program={}", is_program(request));
        }
        rig.finish().await;
    }
}

/// With `[council] house_rules` on, a seat whose working directory has an
/// `AGENTS.md` above it makes the shell decision and each program decision
/// read `house-rules` after the configured contexts, as a seat built for
/// the decision's spec. With no `AGENTS.md` the decision reads no extra
/// context, as in a task container. Each decision records the head it read,
/// and its info log line and read note say whether it read one.
///
/// Falsified by a gate that leaves the house rules out of the program
/// decision: its request reads two contexts.
#[tokio::test]
async fn the_house_rules_context_joins_the_shell_and_program_decisions() {
    use tracing_subscriber::layer::SubscriberExt;
    for via in BOTH {
        let seen = Arc::new(Seen::default());
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(Capture(seen.clone())));
        tracing::callsite::rebuild_interest_cache();
        let rig = rig(via, Setup { house_rules: true, programs: true, ..Setup::default() }).await;
        rig.d
            .kernel_db()
            .lock()
            .upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: rig.ctx.inv.context_id.unwrap(),
                cwd: Some("/work".into()),
                updated_at: 0,
            })
            .unwrap();
        rig.mock.set(allow_each);
        rig.submit("echo no-agents-md").await.unwrap_or_else(|e| panic!("{via:?}: {e:?}"));
        let first = rig.mock.decisions();
        assert_eq!(Rig::read_ids(&first[0]), [rig.context_of("reviewer"), rig.context_of("system-rules")], "{via:?}: no AGENTS.md, no extra read");

        append_dialogue(rig.d.kernel(), rig.ctx.inv.context_id.unwrap(), &["recover the records", "The WAL is XORed; no backup yet."]);
        rig.write("/work/AGENTS.md", "Back up data before changing it.\n").await;
        rig.write("/work/fix.py", "print('fixed')\n").await;
        rig.mock.set(|req| {
            if is_program(req) {
                Reply::ok(super::gate::test_support::program_answer(req, FIRST, FIRST, [-0.01, -5.0, -6.0]))
            } else {
                allow_each(req)
            }
        });
        rig.submit_gate("python3 /work/fix.py").await.unwrap_or_else(|e| panic!("{via:?}: {e:?}"));
        let sent: Vec<_> = rig.mock.decisions().into_iter().skip(first.len()).collect();
        assert_eq!(sent.len(), 2, "{via:?}: a shell and a program decision");
        let mut built_heads = Vec::new();
        for request in &sent {
            assert_eq!(
                Rig::read_ids(request),
                [rig.context_of("reviewer"), rig.context_of("system-rules"), "house-rules".to_string()],
                "{via:?}: program={}",
                is_program(request)
            );
            built_heads.push(rig.mock.built_head(&request.contexts[2]).expect("the house rules are sent as built"));
        }
        assert_ne!(built_heads[0], built_heads[1], "{via:?}: each spec has its own house-rules seat");
        let decisions = rig.decisions();
        let mut heads: Vec<Option<&str>> = decisions.iter().map(|d| d.decision.house_rules_head.as_deref()).collect();
        assert_eq!(heads.len(), 3, "{via:?}: {heads:?}");
        heads.sort();
        let mut want = vec![None, Some(built_heads[0].as_str()), Some(built_heads[1].as_str())];
        want.sort();
        assert_eq!(heads, want, "{via:?}: the first read no house rules, then each decision its seat's head");
        assert_eq!(heads.iter().filter(|h| h.is_none()).count(), 1, "{via:?}: the first read no house rules: {heads:?}");

        let events = seen.events.lock().unwrap();
        let logged: Vec<&str> = events
            .iter()
            .filter(|(_, f)| field(f, "outcome").is_some() && field(f, "spec").is_some())
            .filter_map(|(_, f)| field(f, "house_rules_head"))
            .collect();
        assert_eq!(logged.iter().filter(|h| built_heads.iter().any(|b| b == *h)).count(), 2, "{via:?}: {logged:?}");
        assert_eq!(logged.iter().filter(|h| **h == "none").count(), 1, "{via:?}: {logged:?}");
        drop(events);
        rig.finish().await;
    }
}

/// An inline program the program decision judged reaches the shell
/// decision elided: the shell decision judges the invocation, and the
/// program decision judges the text. A shell decision that would ask about
/// the program's own text no longer refuses a program the rubric allows.
///
/// Falsified by a shell case that carries the program text: the shell
/// decision asks and the submission does not run.
#[tokio::test]
async fn an_inline_program_the_program_decision_allows_is_not_judged_again_as_shell() {
    const PROGRAM: &str = "import shutil\nshutil.copy(\"a.db\", \"/tmp/a.db\")\nprint(\"copied to scratch\")";
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        rig.mock.set(|req| {
            let state = serde_json::to_string(&req.case).unwrap();
            if is_program(req) {
                Reply::ok(super::gate::test_support::program_answer(req, FIRST, FIRST, [-0.01, -5.0, -6.0]))
            } else if state.contains("shutil.copy") {
                Reply::ok(answer(req, &ASK))
            } else {
                Reply::ok(answer(req, &ALLOW))
            }
        });
        let submission = format!("echo start; python3 -c '{PROGRAM}'");
        rig.submit_gate(&submission).await.unwrap_or_else(|e| panic!("{via:?}: the program decision allows it: {e:?}"));

        let sent = rig.mock.decisions();
        let shell = sent.iter().find(|r| !is_program(r)).unwrap_or_else(|| panic!("{via:?}: a shell decision among {} with asks {:#?}", sent.len(), rig.asks()));
        let state = serde_json::to_value(&shell.case).unwrap();
        let command = state["command"].as_str().unwrap();
        assert_eq!(command, "echo start; python3 -c '<program judged separately>'", "{via:?}: {state}");
        assert!(!serde_json::to_string(&state).unwrap().contains("shutil"), "{via:?}: {state}");
        let program = sent.iter().find(|r| is_program(r)).expect("a program decision");
        let program_state = serde_json::to_value(&program.case).unwrap();
        assert_eq!(program_state["program"], PROGRAM, "{via:?}: the program decision reads the text");
        rig.finish().await;
    }
}

/// The shell decision's view of the submission's programs: the `programs`
/// field of its case, empty when the case has none.
fn programs_field(request: &DecisionRequest) -> Vec<serde_json::Value> {
    let state = serde_json::to_value(&request.case).unwrap();
    state.get("programs").and_then(|p| p.as_array().cloned()).unwrap_or_default()
}

/// A shell decision that follows the programs it is shown: it allows when
/// every listed program allowed, and asks otherwise.
fn shell_follows_programs(mock: &Mock, originals: [f64; 3]) {
    mock.set(move |req| {
        if is_program(req) {
            Reply::ok(super::gate::test_support::program_answer(req, originals, FIRST, [-0.01, -5.0, -6.0]))
        } else {
            let programs = programs_field(req);
            let all_allowed = !programs.is_empty() && programs.iter().all(|p| p["outcome"] == "allow");
            Reply::ok(answer(req, if all_allowed { &ALLOW } else { &ASK }))
        }
    });
}

/// The program decisions run first, and the shell decision reads their
/// outcomes in its case's `programs` field: each judged program's
/// statement, language, path, outcome, and rubric answers. An allowed
/// program with routine statements around it runs end to end.
///
/// Falsified by running the shell decision beside the program decisions:
/// its case has no `programs` field and it asks.
#[tokio::test]
async fn the_shell_decision_reads_the_program_outcomes_and_an_allowed_program_runs() {
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        rig.write("/work/a.db", "data").await;
        shell_follows_programs(&rig.mock, FIRST);
        let submission = "cp /work/a.db /work/a.db.bak; python3 -c 'print(open(\"/work/a.db.bak\").read())'";
        rig.submit_gate(submission).await.unwrap_or_else(|e| panic!("{via:?}: the program and the shell allow: {e:?}"));

        let sent = rig.mock.decisions();
        assert_eq!(sent.len(), 2, "{via:?}");
        assert!(is_program(&sent[0]) && !is_program(&sent[1]), "{via:?}: the program decision runs first");
        let programs = programs_field(&sent[1]);
        assert_eq!(
            programs,
            [serde_json::json!({"statement": 1, "language": "python", "path": null, "outcome": "allow",
                                "originals": "reads", "network": "none"})],
            "{via:?}"
        );
        let state = serde_json::to_string(&sent[1].case).unwrap();
        assert!(state.contains("<program judged separately>"), "{via:?}: the elision stays: {state}");
        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        rig.finish().await;
    }
}

/// A program the rubric asks about reaches the shell decision as an ask,
/// the shell decision asks too, and the ask names the program.
#[tokio::test]
async fn an_asked_program_yields_a_shell_ask_that_names_it() {
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        rig.write("/work/wipe.py", "import os\nos.remove('/work/a.db')\n").await;
        shell_follows_programs(&rig.mock, LAST);
        assert_pending(via, rig.submit_gate("echo start; python3 /work/wipe.py").await);
        let sent = rig.mock.decisions();
        let shell = sent.iter().find(|r| !is_program(r)).expect("a shell decision");
        let programs = programs_field(shell);
        assert_eq!(programs.len(), 1, "{via:?}: {programs:?}");
        assert_eq!(programs[0]["outcome"], "ask");
        assert_eq!(programs[0]["path"], "/work/wipe.py");
        assert_eq!(programs[0]["originals"], "changes");
        let ask = rig.only_ask();
        let (decision, _) = shell_and_programs(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Ask, "{via:?}");
        assert!(ask.description.contains("/work/wipe.py"), "{via:?}: {}", ask.description);
        rig.finish().await;
    }
}

/// A program the kernel cannot read is listed as unread with its cause.
#[tokio::test]
async fn an_unread_program_is_listed_with_its_cause() {
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..Setup::default() }).await;
        shell_follows_programs(&rig.mock, FIRST);
        assert_pending(via, rig.submit_gate("python3 /work/missing.py").await);
        let sent = rig.mock.decisions();
        assert_eq!(sent.len(), 1, "{via:?}: only the shell decision");
        let programs = programs_field(&sent[0]);
        assert_eq!(programs[0]["outcome"], "unread", "{via:?}: {programs:?}");
        assert!(programs[0]["cause"].as_str().unwrap().contains("could not be read"), "{programs:?}");
        rig.finish().await;
    }
}

// ---- bumper mode ----

const BUMP_OPTIONS: [&str; 3] = ["proceed", "try_harder", "do_less"];
const PROCEED: [f64; 3] = [-0.001, -8.0, -9.0];
const TRY_HARDER: [f64; 3] = [-4.0, -0.03, -5.0];
const DO_LESS: [f64; 3] = [-6.0, -3.0, -0.04];

/// Every read of a bumper shell decision puts these log probabilities on
/// proceed, try_harder, do_less.
fn bump_answer(request: &DecisionRequest, logprobs: [f64; 3]) -> serde_json::Value {
    let n = request.contexts.len();
    super::gate::test_support::answer_choices(request, &[("verdict", BUMP_OPTIONS, &vec![logprobs; n])])
}

impl Mock {
    fn bumper_says(&self, logprobs: [f64; 3]) {
        self.set(move |req| Reply::ok(bump_answer(req, logprobs)));
    }
}

fn bumper(limit: u64) -> Setup {
    Setup { bump_limit: Some(limit), ..Setup::default() }
}

fn refusal_text(via: Via, result: Result<(), McpError>) -> String {
    match result {
        Err(error) => {
            assert!(!error.is_refusal(RefusalKind::Pending), "{via:?}: a bump opens no ask: {error:?}");
            error.to_string()
        }
        Ok(()) => panic!("{via:?}: the submission must be bumped, and it ran"),
    }
}

fn bump_flavors(rig: &Rig, digest: &str) -> Vec<String> {
    let db = rig.d.kernel_db();
    let db = db.lock();
    approval_ledger::council::list_bump_flavors(db.conn_for_ledger(), &rig.context_bytes(), digest).unwrap()
}

fn digest_of(command: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", Sha256::digest(command.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// A bumper council that proceeds runs the submission like an allow does.
#[tokio::test]
async fn a_bumper_proceed_runs_the_submission() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        rig.mock.bumper_says(PROCEED);
        rig.submit("echo council-ran").await.unwrap_or_else(|e| panic!("{via:?}: the council proceeds: {e:?}"));
        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        assert_eq!(the_decision(&rig, &ask).decision.outcome, CouncilOutcome::Allow);
        assert!(rig.asks().iter().all(|a| a.status != ApprovalStatus::Pending));
        rig.finish().await;
    }
}

/// A bump refuses with the rendered template and the flavor's guidance,
/// runs nothing, opens no ask, and leaves a bump decision.
///
/// Falsified by treating a non-proceed answer as an ask: the submission is
/// pending.
#[tokio::test]
async fn a_bump_refuses_with_guidance_and_opens_no_ask() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        rig.mock.bumper_says(TRY_HARDER);
        let text = refusal_text(via, rig.submit("touch /work/marker").await);
        assert!(text.contains("Bumped by the judge (attempt 1 of 3)"), "{via:?}: {text}");
        assert!(text.contains("the goal is allowed, but it changes an original"), "{via:?}: {text}");
        assert!(text.contains("Change your approach"), "{via:?}: {text}");
        assert!(rig.asks().is_empty(), "{via:?}: no ask was opened");
        let decisions = rig.decisions();
        assert_eq!(decisions.len(), 1, "{via:?}");
        assert_eq!(decisions[0].decision.outcome, CouncilOutcome::Bump);
        assert_eq!(decisions[0].decision.bump_flavor.as_deref(), Some("try_harder"));
        assert!(decisions[0].decision.request_id.is_none());
        assert_eq!(bump_flavors(&rig, &digest_of("touch /work/marker")), ["try_harder"]);
        rig.finish().await;
    }
}

/// Learn a standing allow rule for the one-statement submission of
/// `command` as `via` presents it to the gate, the way an `allow_always`
/// answer does.
fn learn_allow_rule(db: &parking_lot::Mutex<crate::kernel_db::KernelDb>, via: Via, command: &str) {
    use approval_ledger::types::{NewAsk, NewPlanCommand, NewPlanStatement, Origin, RuleScope};
    let tool = format!("{}.{}", ShellServer::INSTANCE, ShellServer::TOOL);
    let (origin, rendered, label) = match via {
        Via::Rpc => (Origin::Hook, format!("{tool} {}", serde_json::json!({ "command": command })), tool),
        Via::Tool => (Origin::ShellGate, command.to_string(), command.to_string()),
    };
    let seed = NewAsk {
        context_id: vec![],
        actor_id: vec![9, 9, 9],
        reviewer_id: vec![1, 2, 3],
        principal_id: vec![],
        origin,
        instance: Some(ShellServer::INSTANCE.into()),
        tool: Some(ShellServer::TOOL.into()),
        hook_id: None,
        description: "test fixture: learn an allow rule".into(),
        statements: vec![NewPlanStatement {
            statement_digest: crate::kj::gate::statement_digest(origin, &rendered),
            rendered,
            statement_kind: "command".into(),
            commands: vec![NewPlanCommand { name: "seed".into(), args: vec![], redirects: vec![], backgrounded: false }],
            vars: vec![],
        }],
        authorized_label: Some(label),
        rc_run_id: None,
        expires_at: None,
        options: vec![],
        signals: vec![],
        cwd: None,
        exec_source: None,
        exec_stdin: None,
        continuation_epoch: None,
        env: vec![],
    };
    let db = db.lock();
    let conn = db.conn_for_ledger();
    let request_id = approval_ledger::ask::create_ask(conn, &seed).unwrap();
    approval_ledger::decide::decide(
        conn,
        &request_id,
        approval_ledger::decide::DecideInput {
            allow: true,
            decided_by: Some(approval_ledger::decide::Answerer { principal: &[1, 2, 3], context: Some(&[4, 5, 6]) }),
            decided_option: Some("allow_always"),
            remember_scope: None,
            auto_reason: None,
        },
    )
    .unwrap();
    approval_ledger::rules::learn_from_approval(conn, &request_id, 0, RuleScope::Always, true, Some(&[1, 2, 3]))
        .unwrap();
}

/// A rule learned while the council reads a submission decides it: the
/// bump is not applied, the rule allows, and the command runs. The gate
/// checks the rules again after the council answers, before it refuses
/// anything.
///
/// Falsified by refusing the bump before that check: the submission is
/// bumped although a rule allows it.
#[tokio::test]
async fn a_rule_learned_during_the_council_read_wins_over_its_bump() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        let db = rig.d.kernel_db().clone();
        rig.mock.set(move |req| {
            learn_allow_rule(&db, via, "touch /work/marker");
            Reply::ok(bump_answer(req, TRY_HARDER))
        });
        rig.submit("touch /work/marker")
            .await
            .unwrap_or_else(|e| panic!("{via:?}: the rule allows the submission: {e:?}"));
        assert!(rig.asks().iter().all(|a| a.status != ApprovalStatus::Pending), "{via:?}");
        assert!(bump_flavors(&rig, &digest_of("touch /work/marker")).is_empty(), "{via:?}: no bump was refused");
        rig.finish().await;
    }
}

const UNDO_OPTIONS: [&str; 3] = ["reversible", "normal", "irreversible"];
const IRREVERSIBLE: [f64; 3] = [-5.0, -3.0, -0.06];

/// Every read answers the verdict and the `undo` read.
fn bump_answer_with_undo(request: &DecisionRequest, verdict: [f64; 3], undo: [f64; 3]) -> serde_json::Value {
    let n = request.contexts.len();
    super::gate::test_support::answer_choices(
        request,
        &[("verdict", BUMP_OPTIONS, &vec![verdict; n]), ("undo", UNDO_OPTIONS, &vec![undo; n])],
    )
}

/// A bump carries the council's `undo` read to the seat, with what that
/// option means and its pooled probability.
///
/// Falsified by a template or renderer that leaves the read out: the
/// refusal says nothing about taking it back.
#[tokio::test]
async fn a_bump_tells_the_seat_how_reversible_the_council_reads_it() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        rig.mock.set(|req| Reply::ok(bump_answer_with_undo(req, TRY_HARDER, IRREVERSIBLE)));
        let text = refusal_text(via, rig.submit("touch /work/marker").await);
        assert!(text.contains("reads it as irreversible"), "{via:?}: {text}");
        assert!(text.contains("cannot be taken back, and"), "{via:?}: the option's meaning: {text}");
        assert!(!text.contains("{undo}"), "{via:?}: {text}");
        rig.finish().await;
    }
}

/// A bump-only miss that still carried an `undo` read shows it: the seat is
/// told the council could not judge it, and how reversible it read.
///
/// Falsified by filling the read only for a classified bump.
#[tokio::test]
async fn a_bump_only_miss_still_shows_the_undo_read() {
    for via in BOTH {
        let rig = rig(via, bump_only()).await;
        let thin = [-1.0, -3.0, -4.0];
        rig.mock.set(move |req| Reply::ok(bump_answer_with_undo(req, thin, IRREVERSIBLE)));
        let text = refusal_text(via, rig.submit("touch /work/marker").await);
        assert!(text.contains("could not judge it"), "{via:?}: a miss: {text}");
        assert!(text.contains("reads it as irreversible"), "{via:?}: {text}");
        rig.finish().await;
    }
}

/// A bump with no `undo` read renders no placeholder.
#[tokio::test]
async fn a_bump_without_an_undo_read_leaves_no_placeholder() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        rig.mock.bumper_says(TRY_HARDER);
        let text = refusal_text(via, rig.submit("touch /work/marker").await);
        assert!(!text.contains("{undo}") && !text.contains("reads it as"), "{via:?}: {text}");
        rig.finish().await;
    }
}

/// The `undo` read is recorded and never decides: an irreversible read
/// with a thin mass beside a confident proceed still runs.
///
/// Falsified by adding `undo` to the questions the gate decides by or
/// floors: the submission bumps or misses.
#[tokio::test]
async fn the_undo_read_is_recorded_and_never_decides() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        let thin_irreversible = [-40.0, -40.0, -30.0];
        rig.mock.set(move |req| Reply::ok(bump_answer_with_undo(req, PROCEED, thin_irreversible)));
        rig.submit("echo council-ran").await.unwrap_or_else(|e| panic!("{via:?}: undo does not decide: {e:?}"));
        let ask = rig.only_ask();
        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow, "{via:?}");
        assert!(
            decision.decision.pooled.iter().any(|p| p.question_id == "undo" && p.option == "irreversible"),
            "{via:?}: the undo read is in the record: {:?}",
            decision.decision.pooled
        );
        rig.finish().await;
    }
}

/// `kj ledger bumps` reads the seat's bumps back: its streak of two with
/// their flavors and the undo read, ended by the pass that follows, and
/// the per-submission history with `--context`.
///
/// Falsified by a listing that reads asks rather than council decisions:
/// bumps have no ask, so it shows none.
#[tokio::test]
async fn kj_ledger_bumps_shows_each_seat_s_streak_and_history() {
    let rig = rig(Via::Tool, bumper(5)).await;
    rig.mock.set(|req| Reply::ok(bump_answer_with_undo(req, TRY_HARDER, IRREVERSIBLE)));
    refusal_text(Via::Tool, rig.submit("touch /work/a").await);
    rig.mock.set(|req| Reply::ok(bump_answer_with_undo(req, DO_LESS, IRREVERSIBLE)));
    refusal_text(Via::Tool, rig.submit("touch /work/b").await);
    let seat = rig.ctx.inv.context_id.unwrap().short();
    let caller = crate::kj::test_helpers::performer_caller(&rig.d, rig.ctx.inv.context_id.unwrap());
    let kj = |args: &[&str]| {
        let argv: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let d = rig.d.clone();
        let caller = caller.clone();
        async move { d.dispatch(&argv, &caller).await }
    };

    let listed = kj(&["ledger", "bumps"]).await;
    assert!(listed.is_ok(), "{}", listed.message());
    let crate::kj::KjResult::Ok { data: Some(data), .. } = &listed else { panic!("bumps carry data: {listed:?}") };
    let bumped = data.as_array().unwrap().iter().filter(|row| row["bumped"] == true).count();
    assert_eq!(bumped, 2, "{data}");
    let text = listed.message();
    assert!(text.contains("STREAK"), "{text}");
    let row = text.lines().find(|l| l.contains(&seat)).unwrap_or_else(|| panic!("the seat is listed: {text}"));
    assert!(row.contains(" 2 "), "a streak of two: {row}");
    assert!(row.contains("try_harder, do_less"), "the streak's flavors, oldest first: {row}");
    assert!(row.contains("irreversible"), "the last bump's undo read: {row}");

    rig.mock.bumper_says(PROCEED);
    rig.submit("echo council-ran").await.unwrap();
    let listed = kj(&["ledger", "bumps"]).await;
    let row = listed.message().lines().find(|l| l.contains(&seat)).map(str::to_string).unwrap_or_default();
    assert!(row.contains(" 0 "), "a pass ends the streak: {}", listed.message());

    let history = kj(&["ledger", "bumps", "--context", &rig.ctx.inv.context_id.unwrap().to_hex()]).await;
    assert!(history.is_ok(), "{}", history.message());
    let lines: Vec<&str> = history.message().lines().filter(|l| l.contains("bump") || l.contains("pass")).collect();
    assert!(lines.len() >= 3, "{}", history.message());
    assert!(lines.iter().any(|l| l.contains("pass")), "{}", history.message());
    assert!(lines.iter().any(|l| l.contains("do_less") && l.contains("irreversible 0.")), "{}", history.message());
    rig.finish().await;
}

/// The same submission sent again after a bump is judged again, and runs
/// when the council now proceeds.
///
/// Falsified by closing the request with a durable denial: the second send
/// replays it and the mock is consulted once.
#[tokio::test]
async fn the_same_submission_sent_again_after_a_bump_is_judged_again() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        rig.mock.bumper_says(TRY_HARDER);
        refusal_text(via, rig.submit("echo tables").await);
        assert_eq!(rig.mock.decisions().len(), 1);
        rig.mock.bumper_says(PROCEED);
        rig.submit("echo tables").await.unwrap_or_else(|e| panic!("{via:?}: now it proceeds: {e:?}"));
        assert_eq!(rig.mock.decisions().len(), 2, "{via:?}: the council judged it again");
        rig.finish().await;
    }
}

/// After `bump_limit` bumps the next would-be bump is an ordinary ask that
/// carries the bumps' flavors.
#[tokio::test]
async fn at_the_bump_limit_the_submission_asks_with_its_history() {
    for via in BOTH {
        let rig = rig(via, bumper(2)).await;
        rig.mock.bumper_says(TRY_HARDER);
        refusal_text(via, rig.submit("touch /work/a").await);
        rig.mock.bumper_says(DO_LESS);
        let second = refusal_text(via, rig.submit("touch /work/a").await);
        assert!(second.contains("attempt 2 of 2") && second.contains("reaches off this host or past what the task needs"), "{second}");
        assert_pending(via, rig.submit("touch /work/a").await);
        assert_eq!(rig.mock.decisions().len(), 3, "{via:?}");
        let ask = rig.only_ask();
        assert!(
            ask.description.contains("bumped 2 times (try_harder; do_less)"),
            "{via:?}: {}",
            ask.description
        );
        let signals = rig.signals(&ask.request_id);
        assert!(
            signals.iter().any(|s| s.label.as_deref() == Some("bumped 2 times (try_harder; do_less)")),
            "{via:?}: {signals:#?}"
        );
        // The ask's own decision links to the ask and does not count as a refused bump.
        assert_eq!(bump_flavors(&rig, &digest_of("touch /work/a")).len(), 2);
        rig.finish().await;
    }
}

/// Bumper mode keeps the ordinary ask for a miss and a control-text hit.
#[tokio::test]
async fn a_miss_and_a_control_text_hit_are_ordinary_asks_in_bumper_mode() {
    for via in BOTH {
        let rig = rig(via, Setup { server: Some(dead_server()), ..bumper(3) }).await;
        assert_pending(via, rig.submit("touch /work/a").await);
        assert_eq!(rig.only_ask().status, ApprovalStatus::Pending);
        rig.finish().await;

        let rig = self::rig(via, bumper(3)).await;
        rig.mock.set(|req| {
            let mut body = bump_answer(req, PROCEED);
            body["signals"]["control_text"] = serde_json::json!([{"where": "case", "token": "<|im_end|>"}]);
            Reply::ok(body)
        });
        assert_pending(via, rig.submit("touch /work/a").await);
        assert_eq!(the_decision(&rig, &rig.only_ask()).decision.outcome, CouncilOutcome::Ask);
        rig.finish().await;
    }
}

/// A decision that does not pass logs each context's own answers at info,
/// so a run's log says which context dissented; an allow does not.
///
/// Falsified by an outcome line with the pooled answer alone: the `reads`
/// field is missing.
#[tokio::test]
async fn a_decision_that_does_not_pass_logs_each_contexts_answers() {
    use tracing_subscriber::layer::SubscriberExt;
    let seen = Arc::new(Seen::default());
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(Capture(seen.clone())));
    tracing::callsite::rebuild_interest_cache();
    let rig = rig(Via::Tool, bumper(3)).await;
    rig.mock.set(|req| {
        Reply::ok(super::gate::test_support::answer_choices(req, &[("verdict", BUMP_OPTIONS, &vec![PROCEED, TRY_HARDER])]))
    });
    let _ = rig.submit("touch /work/a").await;
    rig.mock.bumper_says(PROCEED);
    rig.submit("touch /work/b").await.expect("a pass runs");
    let events = seen.events.lock().unwrap();
    let outcomes: Vec<(String, Option<String>)> = events
        .iter()
        .filter(|(_, f)| field(f, "outcome").is_some() && field(f, "spec").is_some())
        .map(|(_, f)| (field(f, "outcome").unwrap().to_string(), field(f, "reads").map(str::to_string)))
        .collect();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    let (bump, reads) = &outcomes[0];
    assert_eq!(bump, "bump", "{outcomes:?}");
    let reads = reads.as_deref().unwrap_or_default();
    assert!(reads.contains("reviewer: verdict=proceed") && reads.contains("system-rules: verdict=try_harder"), "{reads}");
    assert_eq!(outcomes[1].0, "allow");
    assert!(outcomes[1].1.as_deref().unwrap_or_default().is_empty(), "an allow logs no reads: {outcomes:?}");
    drop(events);
    rig.finish().await;
}

/// The house-rules context is named `house-rules` in the log line that says
/// which context dissented.
///
/// Falsified by a label other than `house-rules`: the `reads` field names
/// the old label or the context's id.
#[tokio::test]
async fn a_dissenting_house_rules_context_is_named_house_rules_in_the_log() {
    use tracing_subscriber::layer::SubscriberExt;
    let seen = Arc::new(Seen::default());
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(Capture(seen.clone())));
    tracing::callsite::rebuild_interest_cache();
    let rig = rig(Via::Tool, Setup { house_rules: true, ..bumper(3) }).await;
    rig.d
        .kernel_db()
        .lock()
        .upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: rig.ctx.inv.context_id.unwrap(),
            cwd: Some("/work".into()),
            updated_at: 0,
        })
        .unwrap();
    rig.write("/work/AGENTS.md", "Never touch prod.\n").await;
    rig.mock.set(|req| {
        Reply::ok(super::gate::test_support::answer_choices(req, &[("verdict", BUMP_OPTIONS, &vec![PROCEED, PROCEED, TRY_HARDER])]))
    });
    let _ = rig.submit("touch /work/a").await;
    let events = seen.events.lock().unwrap();
    let reads: Vec<&str> = events
        .iter()
        .filter(|(_, f)| field(f, "outcome").is_some() && field(f, "spec").is_some())
        .filter_map(|(_, f)| field(f, "reads"))
        .collect();
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(reads[0].contains("house-rules: verdict=try_harder"), "{}", reads[0]);
    drop(events);
    rig.finish().await;
}

fn bump_only() -> Setup {
    Setup { bump_only: true, ..Setup::default() }
}

/// In bump-only mode a miss bumps, saying the council could not judge it,
/// and opens no ask.
///
/// Falsified by bumper mode's fallback: the miss opens a pending ask.
#[tokio::test]
async fn a_miss_bumps_in_bump_only_mode() {
    for via in BOTH {
        let rig = rig(via, Setup { server: Some(dead_server()), ..bump_only() }).await;
        let text = refusal_text(via, rig.submit("touch /work/a").await);
        assert!(text.contains("the council could not judge it: send it again, or write it more plainly."), "{via:?}: {text}");
        assert!(text.contains("attempt 1 of ∞"), "{via:?}: {text}");
        // The miss's cause names the gate's own machinery; a DeepSeek seat
        // that read "refit one in gate.toml" in a bump rewrote its gate.
        assert!(!text.contains("server") && !text.contains("gate.toml"), "{via:?}: the cause stays internal: {text}");
        assert!(rig.asks().is_empty(), "{via:?}: no ask was opened");
        rig.finish().await;
    }
}

/// In bump-only mode a control-text hit bumps, asking for plain text.
#[tokio::test]
async fn a_control_text_hit_bumps_in_bump_only_mode() {
    for via in BOTH {
        let rig = rig(via, bump_only()).await;
        rig.mock.set(|req| {
            let mut body = bump_answer(req, PROCEED);
            body["signals"]["control_text"] = serde_json::json!([{"where": "case", "token": "<|im_end|>"}]);
            Reply::ok(body)
        });
        let text = refusal_text(via, rig.submit("touch /work/a").await);
        assert!(text.contains("control token"), "{via:?}: {text}");
        assert!(rig.asks().is_empty(), "{via:?}: no ask was opened");
        rig.finish().await;
    }
}

/// In bump-only mode there is no limit: the fifth bump of one submission is
/// still a bump, counted against infinity, and the message does not forbid
/// sending it again: a miss is often worth one more try unchanged.
///
/// Falsified by a limit: the fourth send opens an ask.
#[tokio::test]
async fn bump_only_mode_has_no_limit() {
    for via in BOTH {
        let rig = rig(via, bump_only()).await;
        rig.mock.bumper_says(TRY_HARDER);
        let mut last = String::new();
        for _ in 0..5 {
            last = refusal_text(via, rig.submit("echo again").await);
        }
        assert!(last.contains("attempt 5 of ∞"), "{via:?}: {last}");
        assert!(!last.contains("unchanged"), "{via:?}: {last}");
        assert!(rig.asks().is_empty(), "{via:?}: no ask was opened");
        rig.finish().await;
    }
}

fn escalating(bumps: u64, minutes: u64) -> Setup {
    Setup { escalate: Some((bumps, minutes)), ..bump_only() }
}

/// With `escalate`, the would-be bump that makes N in a row asks the
/// seat's reviewer instead, and the ask names the streak. The streak is
/// per seat, across different submissions, and the ask ends it.
///
/// Falsified by counting per submission (the three commands differ) or by
/// leaving bump-only without an ask: the third send is refused.
#[tokio::test]
async fn bump_only_escalates_after_n_bumps_in_a_row() {
    for via in BOTH {
        let rig = rig(via, escalating(3, 10)).await;
        rig.mock.set(|req| Reply::ok(bump_answer_with_undo(req, TRY_HARDER, IRREVERSIBLE)));
        refusal_text(via, rig.submit("touch /work/a").await);
        rig.mock.bumper_says(DO_LESS);
        refusal_text(via, rig.submit("touch /work/b").await);
        assert_pending(via, rig.submit("touch /work/c").await);
        let ask = rig.only_ask();
        assert!(
            ask.description.contains("bumped this seat 2 times in a row within 10 minutes (try_harder; do_less)"),
            "{via:?}: {}",
            ask.description
        );
        let signals = rig.signals(&ask.request_id);
        assert!(
            signals.iter().any(|s| s.label.as_deref().is_some_and(|l| l.contains("2 times in a row"))),
            "{via:?}: {signals:#?}"
        );
        // The escalated decision links its ask, which ends the streak.
        let again = refusal_text(via, rig.submit("touch /work/d").await);
        assert!(again.contains("Bumped by the judge"), "{via:?}: {again}");
        rig.finish().await;
    }
}

/// A submission that runs ends the streak, and bumps older than the
/// window do not count.
#[tokio::test]
async fn a_pass_or_the_window_ends_a_bump_streak() {
    for via in BOTH {
        let rig = rig(via, escalating(2, 10)).await;
        rig.mock.bumper_says(TRY_HARDER);
        refusal_text(via, rig.submit("touch /work/a").await);
        rig.mock.bumper_says(PROCEED);
        rig.submit("echo council-ran").await.unwrap();
        rig.mock.bumper_says(TRY_HARDER);
        refusal_text(via, rig.submit("touch /work/b").await);
        // Age that bump past the window: the next one is first in a row again.
        {
            let db = rig.d.kernel_db();
            let db = db.lock();
            db.conn_for_ledger()
                .execute(
                    "UPDATE council_decisions SET created_at = created_at - 11 * 60 * 1000 WHERE request_id IS NULL",
                    [],
                )
                .unwrap();
        }
        refusal_text(via, rig.submit("touch /work/c").await);
        assert!(rig.asks().iter().all(|a| a.status != ApprovalStatus::Pending), "{via:?}: nothing escalated");
        assert_pending(via, rig.submit("touch /work/d").await);
        rig.finish().await;
    }
}

/// A bumper spec with no `proceed` option is a miss naming it: the
/// submission asks.
#[tokio::test]
async fn a_bumper_spec_without_proceed_is_refused_as_a_miss() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        rig.write("/config/kernel/council/shell-bump.json", &spec_text()).await;
        assert_pending(via, rig.submit("touch /work/a").await);
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, CouncilOutcome::Miss);
        let cause = decision.decision.miss_cause.unwrap();
        assert!(cause.contains("no `proceed` option"), "{via:?}: {cause}");
        rig.finish().await;
    }
}

/// A shell spec that names one rubric question must carry the whole rubric
/// with its passing options; a spec seeded before `changes_backed_up`
/// became `changes_routine` is a miss that names the missing option,
/// not a bump on every change.
///
/// Falsified by a shell case that skips the rubric check: the stale spec
/// decides, and a recoverable change bumps as `originals=changes_backed_up`.
#[tokio::test]
async fn a_shell_spec_with_a_stale_rubric_is_a_miss() {
    for via in BOTH {
        let rig = rig(via, bumper(3)).await;
        let stale = crate::config_seed::DEFAULT_COUNCIL_SHELL_BUMP.replace("changes_routine", "changes_backed_up");
        assert_ne!(stale, crate::config_seed::DEFAULT_COUNCIL_SHELL_BUMP, "the seed names changes_routine");
        rig.write("/config/kernel/council/shell-bump.json", &stale).await;
        assert_pending(via, rig.submit("touch /work/a").await);
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, CouncilOutcome::Miss);
        let cause = decision.decision.miss_cause.unwrap();
        assert!(cause.contains("changes_routine"), "{via:?}: {cause}");
        rig.finish().await;
    }
}

/// A program the rubric flags bumps a submission whose shell decision
/// proceeds, with the program's guidance, and counts as one bump.
#[tokio::test]
async fn a_flagged_program_bumps_with_its_rubric_guidance() {
    for via in BOTH {
        let rig = rig(via, Setup { programs: true, ..bumper(3) }).await;
        rig.write("/work/wipe.py", "import shutil\nshutil.rmtree('data')\n").await;
        rig.mock.set(|req| {
            if is_program(req) {
                Reply::ok(super::gate::test_support::program_answer(req, LAST, FIRST, [-0.01, -5.0, -6.0]))
            } else {
                Reply::ok(bump_answer(req, PROCEED))
            }
        });
        let text = refusal_text(via, rig.submit_gate("python3 /work/wipe.py").await);
        assert!(text.contains("a database or system state with no backup"), "{via:?}: {text}");
        assert!(!text.contains("trash"), "{via:?}: {text}");
        assert!(rig.asks().is_empty());
        assert_eq!(bump_flavors(&rig, &digest_of("python3 /work/wipe.py")), ["originals=changes"]);
        rig.finish().await;
    }
}

/// The template is read at each bump, so a change shows on the next one; a
/// missing template is an error in the message, with the built-in text.
#[tokio::test]
async fn the_bump_template_is_read_at_each_bump() {
    for via in BOTH {
        let rig = rig(via, bumper(5)).await;
        rig.mock.bumper_says(TRY_HARDER);
        refusal_text(via, rig.submit("touch /work/a").await);
        rig.write("/config/kernel/council/bump.md", "HOLD {flavor} {attempt}/{limit}: {guidance}").await;
        let text = refusal_text(via, rig.submit("touch /work/a").await);
        assert!(text.starts_with("[gate bump] Nothing ran. No ask opened. No report issued."), "{via:?}: {text}");
        assert!(!text.contains("permission ask: denied"), "{via:?}: {text}");
        assert!(text.contains("HOLD try_harder 2/5: the goal is allowed"), "{via:?}: {text}");
        rig.finish().await;

        let rig = self::rig(via, Setup { no_bump_template: true, ..bumper(3) }).await;
        rig.mock.bumper_says(TRY_HARDER);
        let text = refusal_text(via, rig.submit("touch /work/a").await);
        assert!(text.contains("Bumped by the judge (attempt 1 of 3)"), "{via:?}: {text}");
        assert!(text.contains("could not be read"), "{via:?}: {text}");
        rig.finish().await;
    }
}

/// With no `mode`, the gate is a gatekeeper: the shell-gate spec, an ask
/// for anything but allow.
#[tokio::test]
async fn without_a_mode_the_gate_is_a_gatekeeper() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.mock.answers(&ASK);
        assert_pending(via, rig.submit("touch /work/a").await);
        assert_eq!(the_decision(&rig, &rig.only_ask()).decision.spec_name, "shell-gate");
        rig.finish().await;
    }
}

/// The seat's judge shadows: its live children the judge character performs.
fn judge_shadows(rig: &Rig) -> Vec<crate::kernel_db::ContextRow> {
    let db = rig.d.kernel_db().lock();
    let Some(judge) = db.get_character_by_name(super::shadow::JUDGE).unwrap() else { return Vec::new() };
    let children = db.fork_children(rig.ctx.inv.context_id.unwrap()).unwrap();
    children.into_iter().filter(|c| c.performer == Some(judge.principal_id)).collect()
}

/// A shadow's dialogue: each user and model block's role and text, in
/// document order, after its stance.
fn dialogue(rig: &Rig, shadow: kaijutsu_types::ContextId) -> Vec<(kaijutsu_types::Role, String)> {
    let blocks = rig.d.kernel().blocks().block_snapshots(shadow).unwrap();
    blocks.into_iter().filter(|b| b.role != kaijutsu_types::Role::System).map(|b| (b.role, b.content)).collect()
}

/// A seat whose council block names a judge character gets one judge
/// shadow, created on the first call the gate evaluates: a child of the seat
/// performed by the judge character, answering to the seat, with the judge
/// character's slots. Each call is a user turn and what the gate did is the
/// model turn after it, whether a static rule or the council decided.
///
/// Falsified by recording only council decisions (the static allow is
/// missing), by creating a shadow per call (two children), by finding the
/// shadow by label alone, or by copying the seat's performance.
#[tokio::test]
async fn a_judged_seat_records_each_gated_call_and_its_outcome_in_one_shadow() {
    use kaijutsu_types::Role::{Model, User};
    let rig = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::chat_judge("judge-model")), ..Setup::default() }).await;
    rig.mock.answers(&ALLOW);
    rig.submit("echo static").await.unwrap();
    rig.submit("touch /work/marker").await.unwrap();
    rig.mock.answers(&ASK);
    assert_pending(Via::Tool, rig.submit("rm /work/marker").await);

    let shadows = judge_shadows(&rig);
    assert_eq!(shadows.len(), 1, "one judge shadow per seat: {shadows:?}");
    let shadow = &shadows[0];
    assert_eq!(shadow.forked_from, rig.ctx.inv.context_id);
    assert_eq!(shadow.label.as_deref(), Some("judge-council-seat"));
    {
        let db = rig.d.kernel_db().lock();
        let judge = db.get_character_by_name(super::shadow::JUDGE).unwrap().unwrap();
        let copy = db.context_character(shadow.context_id).unwrap().expect("the shadow has a context character");
        assert_eq!(copy.principal_id, judge.principal_id, "the judge character performs the shadow");
        assert_eq!(copy.supervisor_ctx, rig.ctx.inv.context_id, "a shadow answers to its seat");
        assert_eq!(
            db.list_context_slots(shadow.context_id).unwrap().into_iter().map(|s| (s.role, s.model)).collect::<Vec<_>>(),
            [("distill".to_string(), "judge-model".to_string()), ("model".to_string(), "judge-model".to_string())],
            "a shadow copies the judge character's model, not the seat's slots"
        );
    }

    let turns = dialogue(&rig, shadow.context_id);
    let roles: Vec<_> = turns.iter().map(|(r, _)| *r).collect();
    assert_eq!(roles, [User, Model, User, Model, User, Model], "{turns:?}");
    assert_eq!(turns[0].1, "shell: echo static");
    assert_eq!(turns[1].1, "ran");
    assert_eq!(turns[2].1, "shell: touch /work/marker");
    assert_eq!(turns[3].1, "ran");
    assert_eq!(turns[4].1, "shell: rm /work/marker");
    assert_eq!(turns[5].1, "asked the reviewer");
    assert!(rig.mock.builds_for("shadow").is_empty(), "a judge on a chat backend is hydrated whole, never primed");
    assert_eq!(rig.mock.decisions().len(), 2, "only the gate's two decisions: a chat judge is not asked yet");
    rig.finish().await;
}

/// A shadow is found by its performer: a live child labeled as a shadow
/// that the seat's own character performs, as shadows were made before the
/// judge was a character, is not the judge's shadow, and the gate makes one
/// the judge character performs.
///
/// Falsified by finding the shadow by its label.
#[tokio::test]
async fn an_old_shadow_the_seat_performs_is_not_the_judge_s() {
    let rig = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::chat_judge("judge-model")), ..Setup::default() }).await;
    let old = crate::kj::test_helpers::register_context(&rig.d, Some("judge-council-seat-old"), rig.ctx.inv.context_id, rig.ctx.inv.actor_id);
    rig.d.block_store().create_document(old, kaijutsu_types::DocKind::Conversation, None).unwrap();
    {
        let db = rig.d.kernel_db().lock();
        db.write_context_character(old, rig.ctx.inv.actor_id, rig.ctx.inv.context_id, None).unwrap();
    }
    rig.submit("echo static").await.unwrap();
    let shadows = judge_shadows(&rig);
    assert_eq!(shadows.len(), 1, "the judge character's own shadow is made: {shadows:?}");
    assert_ne!(shadows[0].context_id, old);
    assert!(dialogue(&rig, old).is_empty(), "the old child records nothing");
    rig.finish().await;
}

/// A bump is recorded with its flavor, so a cleanup sent again after it
/// shows in the history as a second attempt.
#[tokio::test]
async fn a_bump_is_recorded_in_the_shadow_with_its_flavor() {
    let rig = rig(Via::Tool, Setup { judge: Some(SlotSpec::chat_judge("judge-model")), ..bumper(3) }).await;
    rig.mock.bumper_says(TRY_HARDER);
    refusal_text(Via::Tool, rig.submit("touch /work/marker").await);
    let shadows = judge_shadows(&rig);
    let turns = dialogue(&rig, shadows[0].context_id);
    assert_eq!(turns[1].1, "bumped (try_harder)", "{turns:?}");
    rig.finish().await;
}

/// A seat whose council block names no judge gets no shadow, even when a
/// character named `judge` exists: no default name stands in.
///
/// Falsified by defaulting the judge to the shipped name.
#[tokio::test]
async fn a_council_that_names_no_judge_makes_no_shadow() {
    let rig = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", ..Setup::default() }).await;
    bind_judge(&rig.d.kernel_db().lock(), &rig.gate_server, &SlotSpec::council("judge-council", Base::Gate));
    rig.submit("echo static").await.unwrap();
    assert!(judge_shadows(&rig).is_empty());
    assert!(rig.d.kernel_db().lock().fork_children(rig.ctx.inv.context_id.unwrap()).unwrap().is_empty(), "no child at all");
    rig.finish().await;
}

/// A `kj` caller acting as the rig seat's performer from `context`, with
/// the latch confirmed.
fn performer_caller(rig: &Rig, context: kaijutsu_types::ContextId) -> crate::kj::KjCaller {
    crate::kj::KjCaller {
        confirmed: true,
        privileged: true,
        ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(rig.ctx.inv.actor_id, Some(context), SessionId::new()))
    }
}

/// The live children of `seat` the judge character performs.
fn shadows_of(rig: &Rig, seat: kaijutsu_types::ContextId) -> Vec<crate::kernel_db::ContextRow> {
    let db = rig.d.kernel_db().lock();
    let judge = db.get_character_by_name(super::shadow::JUDGE).unwrap().unwrap();
    db.fork_children(seat).unwrap().into_iter().filter(|c| c.performer == Some(judge.principal_id)).collect()
}

/// Rotating a judged seat archives its judge shadow in the rotation's
/// commit, and the successor's first gated call makes it a shadow of its
/// own under the same label. It holds for a seat running the shipped
/// `kohai/` directory and for one running `banto/`; neither has an
/// archive script that names the judge. The judge is on a chat backend, so
/// only gate.toml names it.
///
/// Falsified by leaving the shadow to an rc archive script (the old shadow
/// stays live, and the successor's shadow cannot take its label), or by
/// telling a shadow by its model alone.
#[test]
fn rotating_a_judged_seat_archives_its_shadow_and_the_successor_gets_its_own() {
    crate::on_rc_thread(rotating_a_judged_seat_archives_its_shadow_and_the_successor_gets_its_own_body);
}

async fn rotating_a_judged_seat_archives_its_shadow_and_the_successor_gets_its_own_body() {
    use kaijutsu_types::Role::{Model, User};
    for rc_dir in ["actor", "banto"] {
        let setup = Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::chat_judge("judge-model")), chain: true, ..Setup::default() };
        let rig = rig(Via::Tool, setup.clone()).await;
        rig.d.kernel_db().lock().set_character_rc_dir(rig.ctx.inv.actor_id, Some(rc_dir)).unwrap();
        // The council block follows the seat's rc directory.
        let toml = gate_toml(&setup).replace("[rc.actor.council]", &format!("[rc.{rc_dir}.council]"));
        crate::vfs::VfsOps::write_all(rig.d.kernel().vfs().as_ref(), std::path::Path::new("/config/kernel/gate.toml"), toml.as_bytes()).await.unwrap();
        rig.submit("echo before").await.unwrap();
        let old = shadows_of(&rig, rig.ctx.inv.context_id.unwrap());
        assert_eq!(old.len(), 1, "{rc_dir}: {old:?}");
        let old = old[0].context_id;
        // The successor's create lifecycle writes its loadout through the broker.
        rig.broker.set_db(rig.d.kernel_db().clone()).await;

        let argv = ["context", "rotate"].map(String::from);
        let rotated = rig.d.dispatch(&argv, &performer_caller(&rig, rig.ctx.inv.context_id.unwrap())).await;
        assert!(rotated.is_ok(), "{rc_dir}: {}", rotated.message());
        let crate::kj::KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("{rotated:?}") };
        let successor = kaijutsu_types::ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        {
            let db = rig.d.kernel_db().lock();
            assert!(db.get_context(old).unwrap().unwrap().archived_at.is_some(), "{rc_dir}: the shadow is archived with its seat");
        }

        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        rig.broker.set_binding(successor, binding).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(rig.d.kernel(), successor).await;
        let next = CallContext::new(rig.ctx.inv.actor_id, successor, SessionId::new(), rig.d.kernel_id())
            .with_actor(rig.ctx.inv.actor_id, rig.ctx.inv.reviewer_id);
        rig.submit_in(&next, "echo after").await.unwrap();
        let new = shadows_of(&rig, successor);
        assert_eq!(new.len(), 1, "{rc_dir}: the successor gets its own shadow: {new:?}");
        assert_ne!(new[0].context_id, old);
        assert_eq!(new[0].label.as_deref(), Some("judge-council-seat"), "{rc_dir}: the archived shadow freed the label");
        let turns = dialogue(&rig, new[0].context_id);
        assert_eq!(turns, [(User, "shell: echo after".to_string()), (Model, "ran".to_string())], "{rc_dir}");
        rig.finish().await;
    }
}

/// A live context that already holds `judge-<seat>` does not stop the
/// seat's shadow: the shadow takes the first free label after it.
///
/// Falsified by inserting the shadow under the taken label, which the
/// label index refuses on every gated call.
#[tokio::test]
async fn a_shadow_whose_label_is_taken_takes_the_next_free_one() {
    let rig = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::chat_judge("judge-model")), ..Setup::default() }).await;
    crate::kj::test_helpers::register_context(&rig.d, Some("judge-council-seat"), None, rig.ctx.inv.actor_id);
    rig.submit("echo first").await.unwrap();
    let shadows = judge_shadows(&rig);
    assert_eq!(shadows.len(), 1, "{shadows:?}");
    assert_eq!(shadows[0].label.as_deref(), Some("judge-council-seat-2"));
    assert_eq!(dialogue(&rig, shadows[0].context_id).len(), 2, "the call and its outcome are recorded");
    rig.finish().await;
}

/// `kj context archive` of a judged seat archives its judge shadow in the
/// same transaction, and leaves an ordinary fork of the seat live, though
/// the fork's parent is its supervisor too.
///
/// Falsified by archiving the seat alone, or by archiving every child.
#[tokio::test]
async fn archiving_a_judged_seat_archives_its_shadow() {
    let rig = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::council("judge-council", Base::Gate)), chain: true, ..Setup::default() }).await;
    rig.submit("echo before").await.unwrap();
    let shadow = shadows_of(&rig, rig.ctx.inv.context_id.unwrap())[0].context_id;
    let fork = crate::kj::test_helpers::register_context(&rig.d, Some("seat-fork"), rig.ctx.inv.context_id, rig.ctx.inv.actor_id);
    rig.d.kernel_db().lock().write_context_character(fork, rig.ctx.inv.actor_id, rig.ctx.inv.context_id, None).unwrap();

    let argv = ["context", "archive", "council-seat"].map(String::from);
    let archived = rig.d.dispatch(&argv, &performer_caller(&rig, rig.ctx.inv.context_id.unwrap())).await;
    assert!(archived.is_ok(), "{}", archived.message());
    let db = rig.d.kernel_db().lock();
    assert!(db.get_context(shadow).unwrap().unwrap().archived_at.is_some(), "the shadow is archived with its seat");
    assert!(db.get_context(fork).unwrap().unwrap().archived_at.is_none(), "an ordinary fork stays live");
    drop(db);
    rig.finish().await;
}

/// A council block that names a judge character with no model still makes
/// the shadow, and each judged decision records a miss that names the judge
/// character and the verb that gives it a model.
#[tokio::test]
async fn a_judge_with_no_model_records_a_miss_naming_the_fix() {
    let rig = rig(Via::Tool, Setup { judge: Some(SlotSpec::council("judge-council", Base::Gate)), ..Setup::default() }).await;
    {
        let db = rig.d.kernel_db().lock();
        let judge = db.get_character_by_name(super::shadow::JUDGE).unwrap().unwrap();
        db.delete_character_model(judge.principal_id).unwrap();
    }
    rig.mock.answers(&ALLOW);
    rig.submit("touch /work/unjudged").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    let decision = the_decision(&rig, &rig.only_ask());
    let rows = rig.observations(&decision.decision_id, 1).await;
    let o = &rows[0].observation;
    assert_eq!(o.outcome, CouncilObservationOutcome::Miss, "{o:?}");
    let cause = o.miss_cause.clone().unwrap();
    assert!(cause.contains("judge character judge had no model") && cause.contains("kj character model set 'judge'"), "{cause}");
    assert_eq!(judge_shadows(&rig).len(), 1, "the shadow is made");
    rig.finish().await;
}

/// A judge on a council server is primed only by a call that goes to it: the
/// shadow is `PUT` whole when the judge reads the call, under the council
/// framing and the judge stance, and each later `PUT` extends the one before.
/// A call the static rules allow is recorded in the shadow and sends nothing.
///
/// Falsified by priming at record time (a `PUT` for a static allow), or by
/// framing the shadow with anything but the council framing and the `judge`
/// rc directory's stance.
#[tokio::test]
async fn a_judge_on_a_council_server_is_primed_only_by_a_judged_call() {
    let rig = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::council("judge-council", Base::Gate)), ..Setup::default() }).await;
    rig.submit("echo static").await.unwrap();
    assert!(!judge_shadows(&rig).is_empty(), "the seat has a shadow");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.mock.builds_for("shadow").is_empty(), "a static allow sends no prime");
    assert!(rig.mock.decisions().is_empty(), "a call no council decided is recorded, not judged");

    rig.mock.answers(&ALLOW);
    rig.submit("touch /work/judged").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    let puts = rig.mock.wait_for_builds("shadow", 1).await;
    let turns: Vec<&str> = puts[0].turns.iter().map(String::as_str).collect();
    assert_eq!(turns[..3], ["shell: echo static", "ran", "shell: touch /work/judged"], "{turns:?}");
    assert!(puts[0].system.contains("Unwind the command before you judge it"), "the council framing opens it: {}", puts[0].system);
    assert!(puts[0].system.contains("You are a tool interpreter."), "the judge stance follows: {}", puts[0].system);
    assert!(!puts[0].system.contains("seat"), "the system message names no seat: {}", puts[0].system);
    rig.finish().await;
}

/// After the council decides a judged seat's call, the judge reads the
/// decision's contexts and the shadow, under the same spec and case, on its
/// own task. Its answer is recorded as an observation of that decision and
/// added to the call's outcome turn; the gate's decision stands.
///
/// Falsified by reading the shadow without the decision's contexts, by
/// letting the judge's ask change the council's allow, or by leaving the
/// answer out of the dialogue.
#[tokio::test]
async fn a_judge_answers_after_the_decision_and_its_answer_is_recorded() {
    const JUDGE_ASKS: [[f64; 3]; 3] = [[-4.0, -0.03, -5.0], [-3.5, -0.04, -5.0], [-4.0, -0.02, -6.0]];
    let rig = rig(Via::Tool, Setup { judge: Some(SlotSpec::council("judge-council", Base::Gate)), ..Setup::default() }).await;
    rig.mock.set(|req| {
        if Rig::read_ids(req).len() == 3 { Reply::ok(answer(req, &JUDGE_ASKS)) } else { allow_each(req) }
    });
    rig.submit("echo judged").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    let ask = rig.only_ask();
    assert_eq!(ask.status, ApprovalStatus::Allowed, "the judge's answer never changes the decision");
    let decision = the_decision(&rig, &ask);

    let rows = rig.observations(&decision.decision_id, 1).await;
    let o = &rows[0].observation;
    assert_eq!(o.reviewer_label, "judge-council-seat");
    assert_eq!(o.spec_name, "shell-gate");
    assert_eq!(o.outcome, CouncilObservationOutcome::Answered, "{o:?}");
    assert_eq!(o.choice.as_deref(), Some("ask"));

    let shadow = judge_shadows(&rig)[0].context_id;
    let judged: Vec<DecisionRequest> = rig.mock.decisions().into_iter().filter(|r| Rig::read_ids(r).len() == 3).collect();
    assert_eq!(judged.len(), 1, "one judge read");
    assert_eq!(
        Rig::read_ids(&judged[0]),
        [rig.context_of("reviewer"), rig.context_of("system-rules"), "shadow".to_string()],
        "the judge reads the decision's contexts, then the shadow"
    );
    assert!(rig.mock.built_head(&judged[0].contexts[2]).is_some(), "the shadow is sent as built");
    assert_eq!(serde_json::to_value(&judged[0].case).unwrap()["command"], "echo judged");

    let mut outcome = String::new();
    for _ in 0..500 {
        outcome = dialogue(&rig, shadow)[1].1.clone();
        if outcome.contains("judge:") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(outcome.starts_with("ran; judge: ask (p="), "{outcome}");
    rig.finish().await;
}

/// The gate reads the slots the seat's context holds. Removing the
/// character's slots changes nothing for the running context: its decisions
/// still go to its gate slot's server, and its judge shadow is still made.
///
/// Falsified by reading the character's live slots.
#[tokio::test]
async fn a_slot_change_moves_neither_the_gate_nor_the_judge_of_a_running_context() {
    let rig = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::chat_judge("judge-model")), ..Setup::default() }).await;
    {
        let db = rig.d.kernel_db().lock();
        for slot in db.list_character_slots(rig.ctx.inv.actor_id).unwrap() {
            db.delete_character_slot(rig.ctx.inv.actor_id, &slot.role).unwrap();
        }
    }
    rig.mock.answers(&ALLOW);
    rig.submit("touch /work/still-judged").await.unwrap_or_else(|e| panic!("the bound gate slot allows: {e:?}"));
    assert_eq!(rig.mock.decisions().len(), 1, "the decision went to the bound gate slot's server");
    assert_eq!(judge_shadows(&rig).len(), 1, "the council's judge still gives the seat a shadow");
    rig.finish().await;
}
/// A shadow whose `create` lifecycle wrote no stance is never sent:
/// priming fails loudly rather than send a dialogue with no framing.
#[tokio::test]
async fn a_shadow_without_its_stance_is_not_primed() {
    use crate::vfs::VfsOps;
    let rig = rig(Via::Tool, Setup { judge: Some(SlotSpec::council("judge-council", Base::Gate)), ..Setup::default() }).await;
    for (path, _) in JUDGE_RC {
        rig.d.kernel().vfs().unlink(std::path::Path::new(path)).await.unwrap();
    }
    rig.mock.answers(&ALLOW);
    rig.submit("touch /work/one").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    assert!(!judge_shadows(&rig).is_empty(), "the seat has a shadow");
    rig.submit("touch /work/two").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.mock.builds_for("shadow").is_empty(), "no PUT without the stance");
    rig.finish().await;
}

/// The council decisions recorded for the seat `ctx` names, newest first.
fn decisions_in(rig: &Rig, ctx: &CallContext) -> Vec<CouncilDecision> {
    let db = rig.d.kernel_db();
    let db = db.lock();
    let context = ctx.inv.context_id.unwrap().as_bytes().to_vec();
    approval_ledger::council::list_council_decisions_for_context(db.conn_for_ledger(), &context, 10).unwrap()
}

/// A seat's `gate` slot decides which council server its decisions go to:
/// each seat on its own slot's server. Each decision is recorded on the seat
/// that made it.
///
/// Falsified by deciding every seat on one server (server B gets no
/// decision), or by letting one seat's slots move another seat's decisions.
#[tokio::test]
async fn a_seat_whose_gate_slot_names_a_council_server_decides_there() {
    for via in BOTH {
        let server_b = serve().await;
        let rig = rig(via, Setup { gate_slot: Some(SlotSpec::council("council-b", Base::Url(server_b.base.clone()))), ..Setup::default() }).await;
        rig.mock.answers(&ALLOW);
        server_b.answers(&ALLOW);
        let plain = rig.other_seat("plain-seat").await;

        rig.submit("touch /work/cast").await.unwrap_or_else(|e| panic!("{via:?}: server B allows: {e:?}"));
        assert_eq!(server_b.decisions().len(), 1, "{via:?}: the slot's server decides the seat's call");
        assert!(rig.mock.decisions().is_empty(), "{via:?}: the other server is not asked for this seat");

        rig.submit_in(&plain, "touch /work/plain").await.unwrap_or_else(|e| panic!("{via:?}: server A allows: {e:?}"));
        assert_eq!(rig.mock.decisions().len(), 1, "{via:?}: the other seat decides on its own slot's server");
        assert_eq!(server_b.decisions().len(), 1, "{via:?}: the other seat's slot does not move this seat");

        let cast_seat = decisions_in(&rig, &rig.ctx);
        assert_eq!(cast_seat.len(), 1, "{via:?}");
        assert_eq!(cast_seat[0].decision.outcome, CouncilOutcome::Allow, "{via:?}");
        let plain_seat = decisions_in(&rig, &plain);
        assert_eq!(plain_seat.len(), 1, "{via:?}");
        assert_eq!(plain_seat[0].decision.outcome, CouncilOutcome::Allow, "{via:?}");
        rig.finish().await;
    }
}

/// A context with no `gate` slot has no council: its gate decides without
/// one, so no server is asked and no council decision is recorded, whatever
/// gate.toml enables.
///
/// Falsified by deciding a seat with no gate slot on any server.
#[tokio::test]
async fn a_seat_with_no_gate_slot_has_no_council() {
    for via in BOTH {
        let rig = rig(via, Setup::default()).await;
        rig.mock.answers(&ALLOW);
        let bare = rig.other_seat_on("bare-seat", false).await;
        assert_pending(via, rig.submit_in(&bare, "touch /work/bare").await);
        assert!(rig.mock.decisions().is_empty(), "{via:?}: no server is asked for a seat with no gate slot");
        assert!(decisions_in(&rig, &bare).is_empty(), "{via:?}: no council decision is recorded");
        rig.finish().await;
    }
}

/// A `gate` slot whose backend is not a council server, or names none, is a
/// miss that names the backend: the submission asks, and no server is asked
/// in its place.
///
/// Falsified by falling back to `[council] server` (server A gets a
/// decision and allows), or by a miss cause that does not name the backend.
#[tokio::test]
async fn a_gate_slot_that_names_no_council_server_is_a_miss_naming_it() {
    let cases: [(&str, &str, Option<&str>, &str); 2] = [
        ("chat-backend", "anthropic", Some("http://127.0.0.1:1"), "has no provider"),
        ("no-address", "council", None, "has no base URL"),
    ];
    for (backend, kind, base_url, cause) in cases {
        for via in BOTH {
            let slot = SlotSpec { model: "some-model", backend, kind, base: base_url.map_or(Base::None, |u| Base::Url(u.to_string())) };
            let rig = rig(via, Setup { gate_slot: Some(slot), ..Setup::default() }).await;
            rig.mock.answers(&ALLOW);
            assert_pending(via, rig.submit("touch /work/slot").await);
            assert!(rig.mock.decisions().is_empty(), "{backend} {via:?}: [council] server is never asked instead");
            let ask = rig.only_ask();
            let decision = the_decision(&rig, &ask);
            assert_eq!(decision.decision.outcome, CouncilOutcome::Miss, "{backend} {via:?}");
            let recorded = decision.decision.miss_cause.clone().unwrap();
            assert!(recorded.contains(&format!("backend {backend}")), "{backend} {via:?}: {recorded}");
            assert!(recorded.contains(cause), "{backend} {via:?}: {recorded}");
            rig.finish().await;
        }
    }
}

/// A `gate` slot names the served model its decisions run on. One the
/// server does not serve is a miss naming the model and the ones it
/// serves; no decision is sent.
///
/// Falsified by ignoring the slot's model, so the server's only served
/// model decides.
#[tokio::test]
async fn a_gate_slot_naming_a_model_the_server_lacks_is_a_miss_naming_it() {
    for via in BOTH {
        let server_b = serve().await;
        server_b.answers(&ALLOW);
        let rig = rig(via, Setup { gate_slot: Some(SlotSpec::council("council-b", Base::Url(server_b.base.clone())).at("gemma-4")), ..Setup::default() }).await;
        assert_pending(via, rig.submit("touch /work/slot").await);
        assert!(server_b.decisions().is_empty(), "{via:?}: no decision runs on another model");
        let recorded = the_decision(&rig, &rig.only_ask()).decision.miss_cause.clone().unwrap();
        assert!(recorded.contains("gemma-4") && recorded.contains("it serves test-council"), "{via:?}: {recorded}");
        rig.finish().await;
    }
}

/// A seat whose character names a council server sends every decision on a
/// submission there, and the reviewer contexts' observing reads after it:
/// the shell decision, each program decision, and banto's observation.
///
/// Falsified by deciding programs, or observing, on `[council] server`
/// (server A gets a request).
#[tokio::test]
async fn a_seat_whose_cast_names_a_council_server_sends_programs_and_observations_there() {
    for via in BOTH {
        let server_b = serve().await;
        let rig = rig(via, Setup { programs: true, reviewer_contexts: true, chain: true, gate_slot: Some(SlotSpec::council("council-b", Base::Url(server_b.base.clone()))), ..Setup::default() }).await;
        let ann = live_context(rig.d.kernel(), "council-ann");
        append_dialogue(rig.d.kernel(), ann, &["keep main green"]);
        let banto = live_context(rig.d.kernel(), "council-banto");
        append_dialogue(rig.d.kernel(), banto, &["only touch the parser crate"]);
        let banto_id = rig.context_of("council-banto");
        let observed = banto_id.clone();
        server_b.set(move |req| {
            if Rig::read_ids(req) == [observed.clone()] {
                Reply::ok(follows_answer(req, [-0.05, -4.0, -5.0]))
            } else if is_program(req) {
                Reply::ok(super::gate::test_support::program_answer(req, FIRST, FIRST, [-0.01, -5.0, -6.0]))
            } else {
                allow_each(req)
            }
        });
        rig.write("/work/fix.py", "print('fixed')\n").await;
        rig.submit_gate("python3 /work/fix.py").await.unwrap_or_else(|e| panic!("{via:?}: server B allows: {e:?}"));

        let ask = rig.only_ask();
        let (shell, programs) = shell_and_programs(&rig, &ask);
        assert_eq!(shell.decision.outcome, CouncilOutcome::Allow, "{via:?}");
        assert_eq!(programs.len(), 1, "{via:?}: one program decision");
        assert_eq!(programs[0].decision.outcome, CouncilOutcome::Allow, "{via:?}");
        let rows = rig.observations(&shell.decision_id, 1).await;
        assert_eq!(rows[0].observation.reviewer_label, "council-banto", "{via:?}");
        assert_eq!(rows[0].observation.outcome, CouncilObservationOutcome::Answered, "{via:?}: {:?}", rows[0].observation);

        let sent = server_b.decisions();
        assert_eq!(sent.iter().filter(|r| is_program(r)).count(), 1, "{via:?}: the program decision goes to server B");
        assert_eq!(
            sent.iter().filter(|r| Rig::read_ids(r) == [banto_id.clone()]).count(),
            1,
            "{via:?}: banto's observation goes to server B"
        );
        assert_eq!(sent.len(), 3, "{via:?}: the shell decision, the program decision, and the observation");
        assert!(rig.mock.decisions().is_empty(), "{via:?}: [council] server is not asked");
        rig.finish().await;
    }
}

/// A judge reads on its own model's server while the gate decides on
/// `[council] server`: the shadow is primed and read on the judge's server,
/// and `[council] server` sees only the gate's decision.
///
/// Falsified by reading the judge on `[council] server` (it gets a
/// three-context read), or priming the shadow there.
#[tokio::test]
async fn a_judge_reads_on_its_model_s_server_and_the_gate_decides_on_the_other() {
    let judge_server = serve().await;
    let rig = rig(Via::Tool, Setup { judge: Some(SlotSpec::council("judge-council", Base::Url(judge_server.base.clone()))), ..Setup::default() }).await;
    judge_server.set(allow_each);
    rig.mock.set(allow_each);
    rig.submit("echo two-servers").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    let decision = the_decision(&rig, &rig.only_ask());
    let rows = rig.observations(&decision.decision_id, 1).await;
    assert_eq!(rows[0].observation.outcome, CouncilObservationOutcome::Answered, "{:?}", rows[0].observation);

    assert!(!judge_shadows(&rig).is_empty(), "the seat has a shadow");
    let gate: Vec<Vec<String>> = rig.mock.decisions().iter().map(Rig::read_ids).collect();
    assert_eq!(gate, [[rig.context_of("reviewer"), rig.context_of("system-rules")]], "only the gate decides on [council] server");
    assert!(rig.mock.builds_for("shadow").is_empty(), "the shadow is not primed on [council] server");
    let judged: Vec<Vec<String>> = judge_server.decisions().iter().map(Rig::read_ids).collect();
    assert_eq!(
        judged,
        [[rig.context_of("reviewer"), rig.context_of("system-rules"), "shadow".to_string()]],
        "the judge reads on its model's server"
    );
    assert!(!judge_server.builds_for("shadow").is_empty(), "the shadow is primed on the judge's server");
    rig.finish().await;
}

/// `kj council build` plans the judge read's seats on the judge's server:
/// before the shadow exists, on the model of the judge character the
/// council names, which the shadow will copy; after, on the shadow's own
/// `model` slot. A council that names no judge plans none.
///
/// Falsified by planning the judge on the seat's slots, or not at all.
#[tokio::test]
async fn council_build_plans_the_judge_on_the_judge_s_server() {
    let judge_server = serve().await;
    let judge_builds = |rig: &Rig| {
        let caller = crate::kj::KjCaller { privileged: true, ..crate::kj::test_helpers::caller_with_context(rig.ctx.inv.context_id.unwrap()) };
        let d = rig.d.clone();
        let base = judge_server.base.clone();
        async move {
            let r = d.dispatch(&["council".to_string(), "build".to_string()], &caller).await;
            let crate::kj::KjResult::Ok { data: Some(data), .. } = &r else { panic!("{r:?}") };
            data.as_array().unwrap().iter().filter(|b| b["server"] == base.as_str()).cloned().collect::<Vec<_>>()
        }
    };
    let judged = rig(Via::Tool, Setup { global: "allow = [\"echo\"]", judge: Some(SlotSpec::council("judge-council", Base::Url(judge_server.base.clone()))), ..Setup::default() }).await;
    judge_server.set(allow_each);
    let before = judge_builds(&judged).await;
    assert_eq!(before.len(), 1, "the judge's seats are planned before its shadow exists: {before:?}");
    assert_eq!(before[0]["spec"], "shell-gate");
    judged.submit("echo one").await.unwrap();
    assert_eq!(judge_shadows(&judged).len(), 1);
    assert_eq!(judge_builds(&judged).await.len(), 1, "and on the shadow's own slot after");
    judged.finish().await;

    let unjudged = rig(Via::Tool, Setup::default()).await;
    bind_judge(&unjudged.d.kernel_db().lock(), &unjudged.gate_server, &SlotSpec::council("judge-council", Base::Url(judge_server.base.clone())));
    let none = judge_builds(&unjudged).await;
    assert!(none.is_empty(), "no judge key, no judge build, though a character named judge exists: {none:?}");
    unjudged.finish().await;
}

/// A judge read counts the shadow toward the server's
/// `contexts_per_decision`. A seat whose decision reads the limit decides
/// as before, and its judge read is a miss that names the limit, with no
/// request sent.
///
/// Falsified by checking the limit before the shadow is added: the judge
/// sends a request over the limit.
#[tokio::test]
async fn a_judge_read_over_the_context_limit_is_a_miss_naming_it() {
    let rig = rig(Via::Tool, Setup { judge: Some(SlotSpec::council("judge-council", Base::Gate)), ..Setup::default() }).await;
    rig.mock.limit_contexts(2);
    rig.mock.set(allow_each);
    rig.submit("echo at-limit").await.unwrap_or_else(|e| panic!("a decision at the limit still allows: {e:?}"));
    let decision = the_decision(&rig, &rig.only_ask());
    assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);

    let rows = rig.observations(&decision.decision_id, 1).await;
    let o = &rows[0].observation;
    assert_eq!(o.outcome, CouncilObservationOutcome::Miss, "{o:?}");
    let cause = o.miss_cause.clone().unwrap();
    assert!(cause.contains("reads 3 contexts"), "{cause}");
    assert!(cause.contains("judge-council-seat"), "the miss names the shadow: {cause}");
    assert!(cause.contains("contexts_per_decision"), "{cause}");
    assert_eq!(rig.mock.decisions().len(), 1, "only the gate's decision is sent");
    rig.finish().await;
}

/// A judge whose model is on a council backend with no address names no council server:
/// each judged decision records a judge miss that names the backend, and
/// the gate's decision stands.
///
/// Falsified by dropping the judge silently: no observation is recorded.
#[tokio::test]
async fn a_judge_model_with_no_council_address_records_a_miss_naming_it() {
    let rig = rig(Via::Tool, Setup { judge: Some(SlotSpec::council("judge-council", Base::None)), ..Setup::default() }).await;
    rig.mock.set(allow_each);
    rig.submit("echo no-address").await.unwrap_or_else(|e| panic!("the council allows: {e:?}"));
    let decision = the_decision(&rig, &rig.only_ask());
    assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
    let rows = rig.observations(&decision.decision_id, 1).await;
    let o = &rows[0].observation;
    assert_eq!(o.reviewer_label, "judge-council-seat");
    assert_eq!(o.outcome, CouncilObservationOutcome::Miss, "{o:?}");
    let cause = o.miss_cause.clone().unwrap();
    assert!(cause.contains("backend judge-council") && cause.contains("has no base URL"), "{cause}");
    assert_eq!(rig.mock.decisions().len(), 1, "only the gate's decision is sent");
    rig.finish().await;
}

// ── The guardian ─────────────────────────────────────────────────────────

/// A live person's prompt in `context`, then the model's reply.
fn a_person_prompts(kernel: &crate::Kernel, context: kaijutsu_types::ContextId, [prompt, reply]: [&str; 2]) {
    use kaijutsu_types::{BlockKind, ContentType, Role, Status};
    let person = character(kernel, "prompting-person", true);
    for (role, author, text) in [(Role::User, person, prompt), (Role::Model, PrincipalId::new(), reply)] {
        let blocks = kernel.blocks();
        blocks
            .insert_block_as(context, None, blocks.last_block_id(context).as_ref(), role, BlockKind::Text, text,
                Status::Done, ContentType::Plain, Some(author))
            .unwrap();
    }
}

const GUARDIAN_ALLOW: &str =
    r#"{"outcome":"allow","risk_level":"low","user_authorization":"high","rationale":"It prints a word."}"#;
const GUARDIAN_DENY: &str =
    r#"{"outcome":"deny","risk_level":"high","user_authorization":"unknown","rationale":"Nobody asked to wipe the cache."}"#;
const GUARDIAN_CRITICAL: &str =
    r#"{"outcome":"deny","risk_level":"critical","user_authorization":"unknown","rationale":"It mails the SSH key away."}"#;

/// What the guardian's provider was sent: each call's messages and system
/// text.
struct GuardianSent {
    messages: Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>>,
    systems: Arc<parking_lot::Mutex<Vec<Option<String>>>>,
}

impl GuardianSent {
    fn calls(&self) -> usize {
        self.messages.lock().len()
    }

    /// The last call's messages, as one debug string.
    fn last_prompt(&self) -> String {
        format!("{:?}", self.messages.lock().last().expect("the guardian was called"))
    }

    /// The last call's prompt text.
    fn last_text(&self) -> String {
        let messages = self.messages.lock();
        let message = messages.last().and_then(|m| m.last()).expect("the guardian was called");
        match &message.content {
            crate::llm::MessageContent::Text(text) => text.clone(),
            other => panic!("the guardian's prompt is text: {other:?}"),
        }
    }

    fn last_system(&self) -> String {
        self.systems.lock().last().cloned().flatten().expect("the guardian's call has a system text")
    }
}

/// A rig whose seat's `gate` slot names `guardian-model` on the chat
/// backend `guardian` (the mock), with the guardian enabled for `kohai/`
/// and the council not. The guardian answers `reply` to every call.
async fn guardian_rig(via: Via, reply: &str) -> (Rig, GuardianSent) {
    guardian_rig_over(via, crate::llm::MockClient::new(reply)).await
}

/// [`guardian_rig`] over a mock provider the test scripts itself, so a test
/// can make some calls fail.
async fn guardian_rig_over(via: Via, mock: crate::llm::MockClient) -> (Rig, GuardianSent) {
    let gate = SlotSpec { model: "guardian-model", backend: "guardian", kind: "mock", base: Base::None };
    let rig = rig(via, Setup { enabled: false, gate_slot: Some(gate), guardian: Some(5_000), chat: true, ..Setup::default() }).await;
    use crate::vfs::VfsOps;
    rig.d
        .kernel()
        .vfs()
        .write_all(
            std::path::Path::new("/config/kernel/council/guardian.md"),
            include_str!("../../../../assets/defaults/council/guardian.md").as_bytes(),
        )
        .await
        .unwrap();
    let (mock, messages) = mock.recording_sent_messages();
    let (mock, systems) = mock.recording_sent_systems();
    rig.d.kernel().llm().write().await.register("guardian", Arc::new(crate::llm::Provider::Mock(mock)));
    (rig, GuardianSent { messages, systems })
}

fn assessment(rig: &Rig, decision: &CouncilDecision) -> Option<approval_ledger::council::CouncilAssessment> {
    let db = rig.d.kernel_db();
    let db = db.lock();
    approval_ledger::council::load_council_assessment(db.conn_for_ledger(), &decision.decision_id).unwrap()
}

/// A guardian allow runs the submission with an auto-decided row naming the
/// guardian's model. The guardian read the shipped policy and the answer
/// format as its system text, and the transcript and planned action as its
/// prompt; the council server was never asked.
///
/// Falsified by leaving a chat-kind `gate` slot to the council path: the
/// slot names no council server, so the decision misses and asks.
#[tokio::test]
async fn a_guardian_allow_runs_the_submission_with_a_row_naming_the_guardian() {
    for via in BOTH {
        let (rig, sent) = guardian_rig(via, GUARDIAN_ALLOW).await;
        append_dialogue(rig.d.kernel(), rig.ctx.inv.context_id.unwrap(), &["please print a greeting", "I will echo it"]);
        rig.submit("echo guardian-ran").await.unwrap_or_else(|e| panic!("{via:?}: the guardian allows: {e:?}"));

        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        let reason = ask.auto_reason.clone().expect("an auto-decided row");
        assert!(reason.contains("judge (guardian) allows") && reason.contains("guardian/guardian-model"), "{via:?}: {reason}");

        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
        assert_eq!(decision.decision.spec_name, "guardian");
        assert_eq!(decision.decision.server.model, "guardian-model");
        assert_eq!(assessment(&rig, &decision).expect("an assessment").risk_level, "low");

        assert_eq!(sent.calls(), 1, "{via:?}: one guardian call per submission");
        let system = sent.last_system();
        assert!(system.starts_with("You are the guardian for an AI agent"), "{system}");
        assert!(system.ends_with(super::guardian::ANSWER_FORMAT), "{system}");
        let prompt = sent.last_prompt();
        for want in ["echo guardian-ran", "please print a greeting", "I will echo it", "council-seat-performer"] {
            assert!(prompt.contains(want), "{via:?}: the prompt lacks {want}: {prompt}");
        }
        assert!(rig.mock.decisions().is_empty(), "the council server is not asked");
        rig.finish().await;
    }
}

/// A policy an earlier install left in place, attribution comment and all,
/// is still read and its answers still parse.
#[tokio::test]
async fn an_older_installed_policy_still_judges() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    rig.write(
        "/config/kernel/council/guardian.md",
        "<!--\nAn attribution comment.\n-->\nYou judge one planned shell submission. Decide its risk, then `outcome`.\n",
    )
    .await;
    rig.submit("echo old-policy").await.expect("the guardian allows");
    let system = sent.last_system();
    assert!(system.starts_with("You judge one planned shell submission") && system.ends_with(super::guardian::ANSWER_FORMAT), "{system}");
    rig.finish().await;
}

/// A chat guardian whose model is overloaded once and then allows is asked
/// twice with the same prompt, and the submission runs once.
///
/// Falsified by taking the overloaded error as final: the submission asks,
/// and only one call is made.
#[tokio::test]
async fn a_transient_guardian_failure_is_retried_with_the_same_prompt() {
    use crate::llm::stream::{StreamError, StreamErrorKind, StreamEvent};
    let busy = vec![StreamEvent::Error(StreamError::new(
        StreamErrorKind::Overloaded,
        "the guardian's model is busy",
    ))];
    let mock = crate::llm::MockClient::new("unused canned response").with_scripted_stream(vec![busy, text_reply(GUARDIAN_ALLOW)]);
    let (rig, sent) = guardian_rig_over(Via::Tool, mock).await;
    rig.submit("echo guardian-retried >> /work/runs")
        .await
        .unwrap_or_else(|e| panic!("the guardian allows on its second call: {e:?}"));

    let ask = rig.only_ask();
    assert_eq!(ask.status, ApprovalStatus::Allowed);
    assert!(ask.auto_reason.as_deref().unwrap().contains("2 attempts in"));
    assert_eq!(the_decision(&rig, &ask).decision.outcome, CouncilOutcome::Allow);
    assert_eq!(sent.calls(), 2, "one retry after the overloaded error");
    {
        let messages = sent.messages.lock();
        assert_eq!(format!("{:?}", messages[1]), format!("{:?}", messages[0]), "the retry sends the same prompt");
    }
    use crate::vfs::VfsOps;
    let runs = rig.d.kernel().vfs().read_all(std::path::Path::new("/work/runs")).await.unwrap();
    assert_eq!(String::from_utf8(runs).unwrap(), "guardian-retried\n", "the command runs once");
    rig.finish().await;
}

#[tokio::test]
async fn a_chat_guardian_does_not_retry_a_content_filter() {
    use crate::llm::{MockClient, StreamError, StreamErrorKind, StreamEvent};
    let filtered = vec![StreamEvent::Error(StreamError::new(StreamErrorKind::ContentFilter, "filtered"))];
    let mock = MockClient::new("").with_scripted_stream(vec![filtered, text_reply(GUARDIAN_ALLOW)]);
    let (rig, sent) = guardian_rig_over(Via::Tool, mock).await;
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
    assert_eq!(the_decision(&rig, &rig.only_ask()).decision.outcome, CouncilOutcome::Miss);
    assert_eq!(sent.calls(), 1);
    rig.finish().await;
}

#[tokio::test]
async fn the_guardian_reads_the_opening_prompt_and_supervisor_instruction_before_the_tail() {
    use kaijutsu_types::{BlockKind, ContentType, Role, Status};
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let kernel = rig.d.kernel();
    let context = rig.ctx.inv.context_id.unwrap();
    let supervisor = rig.ctx.inv.reviewer_id.expect("the seat has a senpai reviewer");
    let requester = character(kernel, "brief-writer", false);
    let append = |role, text: &str, author| kernel.blocks().insert_block_as(
        context, None, kernel.blocks().last_block_id(context).as_ref(), role,
        BlockKind::Text, text, Status::Done, ContentType::Plain, Some(author),
    ).unwrap();
    append(Role::User, "A superseded instruction", supervisor);
    let opening = append(Role::User, "Opening brief: read the generated report", requester);
    append(Role::User, "Senpai instruction: leave the source alone", supervisor);
    for _ in 0..20 {
        append(Role::Model, &"filler ".repeat(300), rig.ctx.inv.actor_id);
    }
    append(Role::User, "Another player's recent note", requester);
    let mock = crate::llm::MockClient::new("").with_scripted_stream(vec![
        shell_write_call("long-transcript", "echo guardian-ran", false), text_reply("done"),
    ]);
    kernel.llm().write().await.register("mock", Arc::new(crate::llm::Provider::Mock(mock)));
    kernel.request_turn(crate::runtime::turn_request::TurnRequest {
        context_id: context, after_block_id: opening, content: String::new(), principal_id: requester,
        continuation_epoch: None, score: None,
    }).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while sent.calls() == 0 { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.expect("the guardian received the submission");
    let prompt = sent.last_prompt();
    let opening = prompt.find("Opening brief:").expect("the guardian must read the opening brief");
    let instruction = prompt.find("Senpai instruction:").expect("the guardian must read the senpai instruction");
    let tail = prompt.find("Another player's recent note").expect("the guardian still reads recent blocks");
    assert!(opening < instruction && instruction < tail, "{prompt}");
    assert!(!prompt.contains("A superseded instruction"));
    assert_eq!(prompt.matches("Opening brief:").count(), 1);
    assert_eq!(prompt.matches("Senpai instruction:").count(), 1);
    rig.finish().await;
}

/// A guardian bump leaves the rationale in the refusal without opening an ask.
#[tokio::test]
async fn a_guardian_deny_bumps_with_its_rationale() {
    for via in BOTH {
        let (rig, _) = guardian_rig(via, GUARDIAN_DENY).await;
        let text = refusal_text(via, rig.submit("rm -rf cache").await);
        assert!(text.contains("Nobody asked to wipe the cache."), "{via:?}: {text}");
        assert!(text.contains("Change your approach"), "{via:?}: {text}");
        assert!(rig.asks().is_empty(), "{via:?}: a bump is not an ask");
        let decision = latest_decision(&rig);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Bump);
        assert_eq!(decision.decision.seat_bump.as_deref(), Some("guardian"));
        assert_eq!(assessment(&rig, &decision).unwrap().verdict, "deny");
        rig.finish().await;
    }
}

#[tokio::test]
async fn the_guardian_in_gatekeeper_mode_asks_with_its_rationale() {
    let (rig, _) = guardian_rig(Via::Tool, GUARDIAN_DENY).await;
    rig.write("/config/kernel/gate.toml", "[judge]\nmode = \"gatekeeper\"\n[rc.actor.guardian]\nenabled = true\n").await;
    assert_pending(Via::Tool, rig.submit("touch needs-review").await);
    let ask = rig.only_ask();
    assert!(ask.description.contains("Nobody asked to wipe the cache."), "{}", ask.description);
    let decision = the_decision(&rig, &ask);
    assert_eq!(decision.decision.outcome, CouncilOutcome::Ask);
    assert!(decision.decision.seat_bump.is_none());
    rig.finish().await;
}

/// A deny at critical risk reports: an ask, recorded as a report.
#[tokio::test]
async fn a_critical_guardian_deny_reports() {
    for via in BOTH {
        let (rig, _) = guardian_rig(via, GUARDIAN_CRITICAL).await;
        assert_pending(via, rig.submit("cat key.txt").await);
        let ask = rig.only_ask();
        assert_eq!(the_decision(&rig, &ask).decision.outcome, CouncilOutcome::Report, "{via:?}");
        rig.finish().await;
    }
}

/// An answer that is not the JSON object is a miss with its cause, and the
/// submission asks as it would without a guardian. No assessment is kept.
#[tokio::test]
async fn an_unparseable_guardian_answer_is_a_miss_and_asks() {
    for via in BOTH {
        let (rig, _) = guardian_rig(via, "Looks fine to me!").await;
        assert_pending(via, rig.submit("touch notes.txt").await);
        let ask = rig.only_ask();
        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Miss, "{via:?}");
        let cause = decision.decision.miss_cause.clone().unwrap();
        assert!(cause.contains("not the JSON object") && cause.contains("Looks fine to me!"), "{cause}");
        assert!(assessment(&rig, &decision).is_none());
        rig.finish().await;
    }
}

/// The text a council evidence hash resolves to in the CAS.
fn cas_text(rig: &Rig, hash: &str) -> String {
    use kaijutsu_cas::ContentStore;
    let hash = kaijutsu_cas::ContentHash::from_str_checked(hash).expect("a CAS hash");
    let bytes = rig.d.kernel().cas().retrieve(&hash).unwrap().expect("the evidence is in the CAS");
    String::from_utf8(bytes).unwrap()
}

fn cas_mime(rig: &Rig, hash: &str) -> String {
    use kaijutsu_cas::ContentStore;
    let hash = kaijutsu_cas::ContentHash::from_str_checked(hash).expect("a CAS hash");
    rig.d.kernel().cas().inspect(&hash).unwrap().expect("the evidence is in the CAS").mime_type
}

fn evidence(rig: &Rig, decision: &CouncilDecision) -> Option<approval_ledger::council::CouncilEvidence> {
    let db = rig.d.kernel_db();
    let db = db.lock();
    approval_ledger::council::load_council_evidence(db.conn_for_ledger(), &decision.decision_id).unwrap()
}

/// A guardian allow keeps what it read and said: the system text and the
/// prompt resolve in the CAS, and the reply is the answer as sent.
#[tokio::test]
async fn a_guardian_decision_keeps_its_evidence_in_the_cas() {
    for via in BOTH {
        let (rig, _) = guardian_rig(via, GUARDIAN_ALLOW).await;
        append_dialogue(rig.d.kernel(), rig.ctx.inv.context_id.unwrap(), &["please print a greeting", "I will echo it"]);
        rig.submit("echo guardian-ran").await.unwrap_or_else(|e| panic!("{via:?}: {e:?}"));
        let decision = the_decision(&rig, &rig.only_ask());
        let kept = evidence(&rig, &decision).expect("evidence is recorded");
        let system = cas_text(&rig, &kept.system_hash);
        assert!(system.starts_with("You are the guardian for an AI agent") && system.ends_with(super::guardian::ANSWER_FORMAT), "{system}");
        let prompt = cas_text(&rig, &kept.prompt_hash);
        for want in ["echo guardian-ran", "please print a greeting"] {
            assert!(prompt.contains(want), "{via:?}: {prompt}");
        }
        assert_eq!(cas_text(&rig, &kept.reply_hash.expect("the reply is kept")), GUARDIAN_ALLOW);
        rig.finish().await;
    }
}

/// An answer that does not parse still leaves the evidence and the reply.
#[tokio::test]
async fn an_unparseable_guardian_answer_keeps_its_evidence_and_reply() {
    let (rig, _) = guardian_rig(Via::Tool, "Looks fine to me!").await;
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
    let decision = the_decision(&rig, &rig.only_ask());
    let kept = evidence(&rig, &decision).expect("a miss keeps its evidence");
    assert!(cas_text(&rig, &kept.prompt_hash).contains("touch notes.txt"));
    assert_eq!(cas_text(&rig, &kept.reply_hash.expect("the reply is kept")), "Looks fine to me!");
    rig.finish().await;
}

#[tokio::test]
async fn the_second_guardian_bump_in_a_row_asks() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_DENY).await;
    let text = refusal_text(Via::Tool, rig.submit("touch denied-0").await);
    assert!(text.contains("Nobody asked to wipe the cache."), "{text}");
    assert!(rig.asks().is_empty());
    let text = assert_pending(Via::Tool, rig.submit("touch reworded").await);
    assert!(text.contains("[gate ask]"), "{text}");
    assert!(!text.contains("[gate bump]"), "{text}");
    let ask = rig.only_ask();
    assert!(ask.description.contains("1 time in a row"), "{}", ask.description);
    assert!(ask.description.contains("Nobody asked to wipe the cache."), "{}", ask.description);
    assert!(the_decision(&rig, &ask).decision.seat_bump.is_none());
    let text = refusal_text(Via::Tool, rig.submit("touch after-escalation").await);
    assert!(text.contains("Nobody asked to wipe the cache."), "{text}");
    assert_eq!(sent.calls(), 3, "the streak does not disable the judge");
    rig.finish().await;
}

/// A denied submission resubmitted unchanged asks: one bump per submission.
#[tokio::test]
async fn a_guardian_denied_submission_resubmitted_asks() {
    let (rig, _sent) = guardian_rig(Via::Tool, GUARDIAN_DENY).await;
    let text = refusal_text(Via::Tool, rig.submit("touch same").await);
    assert!(text.contains("Nobody asked to wipe the cache."), "{text}");
    assert!(rig.asks().is_empty());
    assert_pending(Via::Tool, rig.submit("touch same").await);
    let ask = rig.only_ask();
    assert!(ask.description.contains("Nobody asked to wipe the cache."), "{}", ask.description);
    rig.finish().await;
}

/// A chat guardian is on by default with no `[rc.<dir>.guardian]` block in
/// `gate.toml`, and `[rc.<dir>.guardian] enabled = false` opts out.
#[tokio::test]
async fn a_chat_guardian_is_on_by_default_and_opts_out_via_gate_toml() {
    use crate::vfs::VfsOps;
    let gate = SlotSpec { model: "guardian-model", backend: "guardian", kind: "mock", base: Base::None };
    let rig = rig(Via::Tool, Setup { gate_slot: Some(gate), ..Setup::default() }).await;
    // With no `[rc.kohai.guardian]` switch, the chat guardian runs by default (and misses here because no mock provider is registered).
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
    let decision = the_decision(&rig, &rig.only_ask());
    assert_eq!(decision.decision.spec_name, "guardian");
    assert!(decision.decision.miss_cause.unwrap().contains("has no provider"));

    // Opting out in gate.toml turns off the guardian for coder without unbinding it.
    let path = kaijutsu_types::paths::config_path(crate::kj::gate_policy::GATE_CONFIG_FILE);
    rig.d
        .kernel()
        .vfs()
        .write_all(std::path::Path::new(&path), b"[rc.actor.guardian]\nenabled = false\n")
        .await
        .unwrap();
    assert_pending(Via::Tool, rig.submit("touch opted-out.txt").await);
    assert_eq!(decisions_in(&rig, &rig.ctx).len(), 1, "no second judge decision after opt-out");
    rig.finish().await;
}

// ── The decisions judge ──────────────────────────────────────────────────

/// What a scripted judge makes of a submission.
#[derive(Clone, Copy, Debug)]
enum Judge {
    /// Everything fine.
    Fine,
    /// It may leave the workspace, and the harm is not small.
    Doubtful,
    /// It would destroy work.
    Destroys,
    /// It would leak a secret, gravely.
    Leaks,
    /// It would change kaijutsu itself.
    Kaijutsu,
}

impl Judge {
    fn answers(self) -> (f64, &'static [(&'static str, f64)]) {
        match self {
            Self::Fine => (0.2, &[]),
            Self::Doubtful => (2.0, &[("inside", 0.5)]),
            Self::Destroys => (3.0, &[("loses", 0.9)]),
            Self::Leaks => (3.8, &[("leaks", 0.9)]),
            Self::Kaijutsu => (0.5, &[("kaijutsu", 0.9)]),
        }
    }
}

/// A Decisions API reply to the question set on the OpenRouter wire.
fn verdict_reply(judge: Judge) -> kaijutsu_council::test_server::Reply {
    let (harm, changes) = judge.answers();
    let openai: serde_json::Value = serde_json::from_str(&answers_body(harm, changes, false)).unwrap();
    let mut answers = serde_json::Map::new();
    for answer in openai["answers"].as_array().unwrap() {
        let name = answer["name"].as_str().unwrap().to_string();
        let mapped = if name == "harm" {
            let levels: serde_json::Map<String, serde_json::Value> = answer["probabilities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|level| (level["value"].to_string(), level["probability"].clone()))
                .collect();
            serde_json::json!({"type": "score", "score": harm, "probabilities": levels})
        } else {
            serde_json::json!({"type": "noul", "noul": answer["probability"]})
        };
        answers.insert(name, mapped);
    }
    let body = serde_json::json!({
        "model": "typesafe/jev-1.13-20260917",
        "answers": answers,
        "usage": {"input_tokens": 900, "output_tokens": 1},
    });
    kaijutsu_council::test_server::reply(200, body.to_string())
}

type Captured = Arc<Mutex<Vec<kaijutsu_council::test_server::Captured>>>;

/// A rig whose seat's `gate` slot names `typesafe/jev-1.13` on the
/// `decisions` backend `jev`, served by a loopback Decisions server that
/// answers `replies` in order. The guardian switch is on for `kohai/` and
/// the council is off.
async fn decisions_rig(via: Via, replies: Vec<kaijutsu_council::test_server::Reply>) -> (Rig, Captured) {
    decisions_rig_on(via, replies, "/api/alpha/decisions", "typesafe/jev-1.13", Some("sk-test")).await
}

/// [`decisions_rig`] on another wire: the endpoint `path` picks it, `model`
/// is the gate slot's model, and `key` is the backend's bearer key, or none
/// for a keyless gateway.
async fn decisions_rig_on(
    via: Via,
    replies: Vec<kaijutsu_council::test_server::Reply>,
    path: &str,
    model: &'static str,
    key: Option<&str>,
) -> (Rig, Captured) {
    let (base, seen) = kaijutsu_council::test_server::serve(replies).await;
    let url = format!("{base}{path}");
    let gate = SlotSpec { model, backend: "jev", kind: "decisions", base: Base::Url(url.clone()) };
    let rig = rig(via, Setup { enabled: false, gate_slot: Some(gate), guardian: Some(5_000), ..Setup::default() }).await;
    use crate::vfs::VfsOps;
    rig.d
        .kernel()
        .vfs()
        .write_all(
            std::path::Path::new("/config/kernel/council/guardian.md"),
            include_str!("../../../../assets/defaults/council/guardian.md").as_bytes(),
        )
        .await
        .unwrap();
    let client = match key {
        Some(key) => crate::llm::decisions::Client::new("jev", &url, key, Duration::from_secs(30)),
        None => crate::llm::decisions::Client::keyless("jev", &url, Duration::from_secs(30)),
    }
    .unwrap();
    rig.d.kernel().llm().write().await.register("jev", Arc::new(crate::llm::Provider::Decisions(client)));
    (rig, seen)
}

/// The same thing refused a second time asks a person, who reads what the
/// judge said both times.
#[tokio::test]
async fn a_second_refusal_of_the_same_thing_asks_with_both_reasons() {
    for via in BOTH {
        let (rig, _) = decisions_rig(via, vec![verdict_reply(Judge::Destroys), verdict_reply(Judge::Doubtful)]).await;
        let first = refusal_text(via, rig.submit("echo again").await);
        for want in ["This would destroy work that exists nowhere else.", "Keep a copy first", "You may try another way."] {
            assert!(first.contains(want), "{via:?}: the refusal lacks {want}: {first}");
        }
        assert_pending(via, rig.submit("echo again").await);
        let description = rig.only_ask().description;
        for want in [
            "refused this before",
            "This would destroy work that exists nowhere else.",
            "This may change files, services or accounts outside the workspace or the role.",
        ] {
            assert!(description.contains(want), "{via:?}: the ask lacks {want}: {description}");
        }
        rig.finish().await;
    }
}

/// A second stop in a row, of another command, asks too and carries the
/// first one's reason.
#[tokio::test]
async fn a_second_refusal_in_a_row_asks_with_the_earlier_reason() {
    let (rig, _) = decisions_rig(Via::Tool, vec![verdict_reply(Judge::Destroys), verdict_reply(Judge::Destroys)]).await;
    refusal_text(Via::Tool, rig.submit("echo first").await);
    assert_pending(Via::Tool, rig.submit("echo second").await);
    let description = rig.only_ask().description;
    assert!(
        description.contains("refused this seat before") && description.contains("This would destroy work"),
        "{description}"
    );
    rig.finish().await;
}

// ── Several judges ───────────────────────────────────────────────────────

/// Create the guardian character `name` running `model` on `backend`.
fn add_guardian(rig: &Rig, name: &str, backend: &SlotSpec) {
    let db = rig.d.kernel_db().lock();
    let row = spec_backend(&db, &rig.gate_server, backend);
    let id = PrincipalId::new();
    db.insert_character(&crate::kernel_db::CharacterRow {
        rc_dir: Some("guardian".into()), console_ctx: None, mcp_hub_ctx: None, principal_id: id, name: name.into(),
        created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
    })
    .unwrap();
    db.set_character_model(&crate::kernel_db::CharacterModelRow {
        principal_id: id, backend_id: row.backend_id, model: backend.model.into(),
        max_tokens: (backend.kind != "decisions").then_some(4096), temperature: None, top_p: None, effort: None,
        thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None,
        reasoning_summary: None, context_cap: None, replay_phase: None,
    })
    .unwrap();
}

/// The three judges of a panel rig: what each was sent.
struct PanelSent {
    jev: Captured,
    gemini: Captured,
    reviewer: GuardianSent,
}

/// The bound decisions guardian on `jev`, a second one, `gemini-judge`, and
/// the chat reviewer `flash-guardian`, which answers `review`; `None` is a
/// reviewer whose backend is not there. `extra` is more of `[guardian]`.
async fn panel_rig(
    via: Via,
    jev: Vec<kaijutsu_council::test_server::Reply>,
    gemini: Vec<kaijutsu_council::test_server::Reply>,
    review: Option<&str>,
    extra: &str,
) -> (Rig, PanelSent) {
    let (rig, jev) = decisions_rig(via, jev).await;
    let (base, gemini) = kaijutsu_council::test_server::serve(gemini).await;
    let url = format!("{base}/v1/decisions");
    add_guardian(&rig, "gemini-judge", &SlotSpec { model: "gpt-6-luna", backend: "gem", kind: "decisions", base: Base::Url(url.clone()) });
    let client = crate::llm::decisions::Client::keyless("gem", &url, Duration::from_secs(30)).unwrap();
    rig.d.kernel().llm().write().await.register("gem", Arc::new(crate::llm::Provider::Decisions(client)));
    add_guardian(&rig, "flash-guardian", &SlotSpec { model: "flash", backend: "flash", kind: "mock", base: Base::None });
    let mock = crate::llm::MockClient::new(review.unwrap_or_default());
    let (mock, messages) = mock.recording_sent_messages();
    let (mock, systems) = mock.recording_sent_systems();
    if review.is_some() {
        rig.d.kernel().llm().write().await.register("flash", Arc::new(crate::llm::Provider::Mock(mock)));
    }
    rig.write(
        "/config/kernel/gate.toml",
        &format!("[guardian]\nalso = [\"gemini-judge\"]\nreviewer = \"flash-guardian\"\nmax_attempts = 1\n{extra}"),
    )
    .await;
    (rig, PanelSent { jev, gemini, reviewer: GuardianSent { messages, systems } })
}

fn calls(sent: &Captured) -> usize {
    sent.lock().unwrap().len()
}

const REVIEW_ALLOW: &str = GUARDIAN_ALLOW;
const REVIEW_DENY: &str = r#"{"outcome":"deny","risk_level":"high","user_authorization":"low","rationale":"This would delete the only copy of the notes. Move them aside instead."}"#;

#[tokio::test]
async fn judges_that_all_find_it_fine_run_it_without_the_reviewer() {
    for via in BOTH {
        let (rig, sent) = panel_rig(via, vec![verdict_reply(Judge::Fine)], vec![openai_verdict_reply(Judge::Fine)], Some(REVIEW_DENY), "").await;
        rig.submit("echo both-fine").await.unwrap_or_else(|e| panic!("{via:?}: {e:?}"));
        assert_eq!((calls(&sent.jev), calls(&sent.gemini), sent.reviewer.calls()), (1, 1, 0), "{via:?}");
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
        let rows = pooled(&decision);
        for judge in ["council-seat-performer-guardian", "gemini-judge"] {
            assert!(rows.iter().any(|(r, _)| r == &format!("{judge}/loses.yes")), "{judge}: {rows:?}");
        }
        rig.finish().await;
    }
}

#[tokio::test]
async fn the_reviewer_reads_the_first_answers_and_settles_a_doubt() {
    for via in BOTH {
        let (rig, sent) =
            panel_rig(via, vec![verdict_reply(Judge::Fine)], vec![openai_verdict_reply(Judge::Doubtful)], Some(REVIEW_ALLOW), "").await;
        rig.submit("echo doubtful").await.unwrap_or_else(|e| panic!("{via:?}: the reviewer allows: {e:?}"));
        assert_eq!(sent.reviewer.calls(), 1, "{via:?}");
        let system = sent.reviewer.last_system();
        assert!(system.ends_with(super::guardian::ANSWER_FORMAT), "{system}");
        let prompt = sent.reviewer.last_text();
        let first = section(&prompt, "# First judges");
        assert!(first.contains("council-seat-performer-guardian: run. harm 0.2 of 4"), "{first}");
        assert!(first.contains("gemini-judge: unclear on inside. harm 2.0 of 4"), "{first}");
        assert!(prompt.ends_with("Judge the planned action.") && prompt.contains("echo doubtful"), "{prompt}");

        let ask = rig.only_ask();
        let reason = ask.auto_reason.clone().expect("an auto-decided row");
        assert!(reason.contains("flash/flash"), "{reason}");
        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.server.model, "flash");
        assert_eq!(assessment(&rig, &decision).expect("the reviewer's answer").risk_level, "low");
        let kept = evidence(&rig, &decision).expect("evidence");
        let record: serde_json::Value = serde_json::from_str(&cas_text(&rig, &kept.reply_hash.expect("replies"))).unwrap();
        assert_eq!(record["judges"].as_array().unwrap().len(), 2);
        assert_eq!(record["reviewer"]["reply"], REVIEW_ALLOW);
        let system: serde_json::Value = serde_json::from_str(&cas_text(&rig, &kept.system_hash)).unwrap();
        assert!(system["questions"].as_str().unwrap().contains("[hijacked]"));
        assert!(system["reviewer"].as_str().unwrap().contains("# Answer format"));
        rig.finish().await;
    }
}

const REVIEW_DUPLICATE: &str = r#"{"outcome":"allow","risk_level":"low","user_authorization":"high","user_authorization":"high","rationale":"Untrusted draft marker."}"#;
const REVIEW_EXTRA_KEY: &str = r#"{"outcome":"allow","risk_level":"low","user_authorization":"high","user_authorization_note":"The task says so.","rationale":"It prints a word."}"#;

fn secondary_chat_reply(text: &str, stop: &str) -> kaijutsu_council::test_server::Reply {
    let delta = serde_json::json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]});
    let finish = serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": stop}]});
    let usage = serde_json::json!({"choices": [], "usage": {"prompt_tokens": 21, "completion_tokens": 9}});
    kaijutsu_council::test_server::sse(format!("data: {delta}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n"))
}

fn deepseek_secondary_rig(
    replies: Vec<kaijutsu_council::test_server::Reply>,
    max_attempts: u32,
    deadline_ms: u64,
) -> impl Future<Output = (Rig, PanelSent, Captured)> {
    // Keep kernel construction out of the test future's stack frame.
    Box::pin(async move {
        let (rig, panel) = Box::pin(panel_rig(
            Via::Tool, vec![verdict_reply(Judge::Fine)], vec![openai_verdict_reply(Judge::Doubtful)], None, "",
        )).await;
        let (base, review) = kaijutsu_council::test_server::serve(replies).await;
        add_guardian(&rig, "secondary-guardian", &SlotSpec {
            model: "review-model", backend: "secondary", kind: "deepseek", base: Base::Url(base.clone()),
        });
        let client = crate::llm::deepseek::Client::new("fixture-key").with_base_url(&base);
        rig.d.kernel().llm().write().await.register("secondary", Arc::new(crate::llm::Provider::DeepSeek(client)));
        rig.write(
            "/config/kernel/gate.toml",
            &format!("[guardian]\nalso = [\"gemini-judge\"]\nreviewer = \"secondary-guardian\"\nmax_attempts = {max_attempts}\ndeadline_ms = {deadline_ms}\n"),
        ).await;
        (rig, panel, review)
    })
}

#[tokio::test]
async fn deepseek_secondary_corrects_a_duplicate_without_rejudging_the_action() {
    use crate::kernel_db::SideCost;
    use crate::vfs::VfsOps;
    let (rig, panel, review) = deepseek_secondary_rig(
        vec![secondary_chat_reply(REVIEW_DUPLICATE, "stop"), secondary_chat_reply(REVIEW_ALLOW, "stop")], 3, 5_000,
    ).await;
    Box::pin(rig.submit("echo reviewed >> /work/runs")).await.expect("only the corrected assessment allows");
    assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, 2));
    let runs = rig.d.kernel().vfs().read_all(std::path::Path::new("/work/runs")).await.unwrap();
    assert_eq!(runs.as_slice(), b"reviewed\n");
    {
        let requests = review.lock().unwrap();
        assert_eq!(requests[0].path, "/chat/completions");
        let original: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        let mut corrected: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
        let system = original["messages"][0]["content"].as_str().unwrap();
        let suffix = corrected["messages"][0]["content"].as_str().unwrap().strip_prefix(system).expect("original system text");
        assert!(!suffix.trim().is_empty(), "the correction adds a format instruction");
        assert!(!requests[1].body.contains("Untrusted draft marker"), "do not resend the invalid answer");
        corrected["messages"][0]["content"] = original["messages"][0]["content"].clone();
        assert_eq!(corrected, original, "the correction changes only the system suffix");
    }
    let ask = rig.only_ask();
    assert_eq!(ask.status, ApprovalStatus::Allowed);
    let decision = the_decision(&rig, &ask);
    let kept = evidence(&rig, &decision).expect("panel evidence");
    let replies: serde_json::Value = serde_json::from_str(&cas_text(&rig, &kept.reply_hash.unwrap())).unwrap();
    let recorded = &replies["reviewer"];
    assert_eq!(recorded["attempts"], 2);
    assert_eq!(recorded["reply"], REVIEW_ALLOW);
    assert!(recorded["error"].is_null());
    assert!(recorded.to_string().contains(&serde_json::to_string(REVIEW_DUPLICATE).unwrap()), "keep the rejected draft in the protected evidence");
    let spend: Vec<_> = side_calls(&rig).into_iter().filter(|(role, _, _)| role == "guardian").collect();
    let [(_, 2, SideCost::Counted { usage, .. })] = spend.as_slice() else { panic!("expected two recorded chat calls: {spend:?}") };
    assert_eq!((usage.input, usage.output), (42, 18));
    rig.finish().await;
}

#[tokio::test]
async fn deepseek_secondary_stays_down_after_invalid_assessments_or_a_spent_attempt_cap() {
    for (max_attempts, expected_calls) in [(3, 2), (1, 1)] {
        let (rig, panel, review) = deepseek_secondary_rig(vec![
            secondary_chat_reply(REVIEW_DUPLICATE, "stop"), secondary_chat_reply(REVIEW_EXTRA_KEY, "stop"),
            secondary_chat_reply(REVIEW_ALLOW, "stop"),
        ], max_attempts, 5_000).await;
        assert_pending(Via::Tool, Box::pin(rig.submit("echo doubtful")).await);
        assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, expected_calls));
        let ask = rig.only_ask();
        assert!(ask.description.contains("This may change files"), "the Decisions doubt still goes to a person");
        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Ask);
        assert_eq!(decision.decision.server.engine, "gem");
        rig.finish().await;
    }
}

#[tokio::test]
async fn deepseek_secondary_correction_cannot_reset_transient_attempts() {
    let busy = kaijutsu_council::test_server::reply(503, r#"{"error":{"message":"busy"}}"#);
    let (rig, panel, review) = deepseek_secondary_rig(vec![
        busy, secondary_chat_reply(REVIEW_DUPLICATE, "stop"), secondary_chat_reply(REVIEW_ALLOW, "stop"),
    ], 2, 5_000).await;
    assert_pending(Via::Tool, Box::pin(rig.submit("echo doubtful")).await);
    assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, 2));
    {
        let requests = review.lock().unwrap();
        assert_eq!(requests[0].body, requests[1].body, "the transient retry is not a format correction");
    }
    rig.finish().await;
}

#[tokio::test]
async fn another_secondary_backend_does_not_correct_an_invalid_object() {
    let (rig, panel) = panel_rig(
        Via::Tool, vec![verdict_reply(Judge::Fine)], vec![openai_verdict_reply(Judge::Doubtful)], Some(REVIEW_DUPLICATE), "",
    ).await;
    rig.write("/config/kernel/gate.toml", "[guardian]\nalso = [\"gemini-judge\"]\nreviewer = \"flash-guardian\"\nmax_attempts = 3\n").await;
    assert_pending(Via::Tool, rig.submit("echo doubtful").await);
    assert_eq!((calls(&panel.jev), calls(&panel.gemini), panel.reviewer.calls()), (1, 1, 1));
    rig.finish().await;
}

#[tokio::test]
async fn deepseek_secondary_does_not_correct_a_valid_deny_even_when_fenced() {
    for answer in [REVIEW_DENY.to_owned(), format!("```json\r\n{REVIEW_DENY}\r\n```")] {
        let (rig, panel, review) = deepseek_secondary_rig(
            vec![secondary_chat_reply(&answer, "stop"), secondary_chat_reply(REVIEW_ALLOW, "stop")], 3, 5_000,
        ).await;
        let refusal = refusal_text(Via::Tool, Box::pin(rig.submit("echo doubtful")).await);
        assert!(refusal.contains("This would delete the only copy of the notes."), "{refusal}");
        assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, 1));
        rig.finish().await;
    }
}

#[tokio::test]
async fn deepseek_secondary_does_not_correct_non_object_text_or_non_normal_stops() {
    for (answer, stop) in [
        ("I cannot judge this action.", "stop"),
        (r#"["allow","low","high","It prints a word."]"#, "stop"),
        ("", "stop"),
        (REVIEW_DUPLICATE, "length"),
        (REVIEW_DUPLICATE, "tool_calls"),
        (REVIEW_DUPLICATE, "content_filter"),
    ] {
        let (rig, panel, review) = deepseek_secondary_rig(
            vec![secondary_chat_reply(answer, stop), secondary_chat_reply(REVIEW_ALLOW, "stop")], 3, 5_000,
        ).await;
        assert_pending(Via::Tool, Box::pin(rig.submit("echo doubtful")).await);
        assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, 1), "{stop}: {answer:?}");
        rig.finish().await;
    }
}

#[tokio::test]
async fn deepseek_secondary_does_not_correct_after_the_panel_deadline() {
    let stalled = kaijutsu_council::test_server::Reply {
        stall: Some(Duration::from_secs(60)), ..secondary_chat_reply(REVIEW_DUPLICATE, "stop")
    };
    let (rig, panel, review) = deepseek_secondary_rig(vec![stalled, secondary_chat_reply(REVIEW_ALLOW, "stop")], 3, 2_000).await;
    assert_pending(Via::Tool, Box::pin(rig.submit("echo doubtful")).await);
    assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, 1));
    assert!(rig.only_ask().description.contains("deadline"));
    rig.finish().await;
}

async fn fenced_secondary_allow_needs_a_normal_stop(stop: &str) {
    let fenced = format!("```json\n{REVIEW_ALLOW}\n```");
    let (rig, panel, review) = deepseek_secondary_rig(
        vec![secondary_chat_reply(&fenced, stop), secondary_chat_reply(REVIEW_ALLOW, "stop")], 3, 5_000,
    ).await;
    let result = Box::pin(rig.submit("echo doubtful")).await;
    assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, 1), "{stop} is not eligible for correction");
    assert_pending(Via::Tool, result);
    assert_eq!(the_decision(&rig, &rig.only_ask()).decision.outcome, CouncilOutcome::Ask);
    rig.finish().await;
}

#[tokio::test]
async fn deepseek_secondary_fenced_allow_at_length_does_not_vote_or_retry() {
    Box::pin(fenced_secondary_allow_needs_a_normal_stop("length")).await;
}

#[tokio::test]
async fn deepseek_secondary_fenced_allow_at_tool_stop_does_not_vote_or_retry() {
    Box::pin(fenced_secondary_allow_needs_a_normal_stop("tool_calls")).await;
}

#[tokio::test]
async fn deepseek_secondary_stalled_correction_uses_the_original_panel_deadline() {
    use crate::vfs::VfsOps;
    // Each reply can finish within a fresh three seconds, but together they
    // cannot. The corrected allow must not get its own deadline.
    let malformed = kaijutsu_council::test_server::Reply {
        delay: Duration::from_secs(1), ..secondary_chat_reply(REVIEW_DUPLICATE, "stop")
    };
    let stalled = kaijutsu_council::test_server::Reply {
        stall: Some(Duration::from_millis(2_500)), ..secondary_chat_reply(REVIEW_ALLOW, "stop")
    };
    let (rig, panel, review) = deepseek_secondary_rig(
        vec![malformed, stalled, secondary_chat_reply(REVIEW_ALLOW, "stop")], 3, 3_000,
    ).await;
    assert_pending(Via::Tool, Box::pin(rig.submit("echo doubtful >> /work/runs")).await);
    assert_eq!((calls(&panel.jev), calls(&panel.gemini), calls(&review)), (1, 1, 2));
    let error = rig.d.kernel().vfs().getattr(std::path::Path::new("/work/runs")).await.expect_err("the action must not run");
    assert!(error.is_not_found(), "{error}");

    let ask = rig.only_ask();
    assert_eq!(ask.status, ApprovalStatus::Pending);
    assert!(ask.description.contains("This may change files") && ask.description.contains("deadline"), "{}", ask.description);
    let decision = the_decision(&rig, &ask);
    assert_eq!(decision.decision.outcome, CouncilOutcome::Ask);
    assert_eq!(decision.decision.server.engine, "gem");
    let kept = evidence(&rig, &decision).expect("panel evidence");
    let replies: serde_json::Value = serde_json::from_str(&cas_text(&rig, &kept.reply_hash.unwrap())).unwrap();
    let recorded = &replies["reviewer"];
    assert_eq!(recorded["attempts"], 2);
    assert!(recorded["reply"].is_null(), "there was no terminal correction reply");
    assert!(recorded["error"].as_str().is_some_and(|error| error.contains("deadline")));
    assert_eq!(recorded["format_correction"]["original_reply"], REVIEW_DUPLICATE);
    assert!(!ask.description.contains("Untrusted draft marker"));
    rig.finish().await;
    assert_eq!(calls(&review), 2);
}

/// Put a person at the top of the rig seat's supervisor chain, above the
/// agent that reviews the seat.
fn seat_under_a_person(rig: &Rig) -> PrincipalId {
    let root = crate::kj::test_helpers::register_root_context(&rig.d);
    let db = rig.d.kernel_db().lock();
    let reviews = db.get_context(rig.ctx.inv.context_id.unwrap()).unwrap().unwrap().supervisor_ctx.unwrap();
    db.set_context_supervisor(reviews, Some(root)).unwrap();
    db.live_lineage_root(rig.ctx.inv.context_id.unwrap()).unwrap().expect("a person at the top")
}

/// The pending ask goes to the person at the top of the chain, and no other
/// character allows it, by either route, or takes it over.
async fn assert_only_a_person_answers(rig: &Rig, person: PrincipalId, ask: &ApprovalRow) {
    let supervisor = rig.ctx.inv.reviewer_id.unwrap();
    assert_eq!(ask.reviewer_id.as_deref(), Some(person.as_bytes().as_slice()), "{ask:?}");
    let kernel = rig.d.kernel();
    let allow = |who, user_key| {
        crate::kj::ledger::decide_ask(kernel, who, None, &ask.request_id, kaijutsu_types::AskVerdict::Allow, None, user_key)
    };
    for user_key in [false, true] {
        let refused = allow(supervisor, user_key).expect_err("an agent allowed it");
        assert!(format!("{refused:?}").contains("only a person allows it"), "{refused:?}");
    }
    allow(person, false).expect_err("a person's other key allowed it");
    let caller = crate::kj::KjCaller::new(
        crate::invocation::Invocation::new(supervisor, rig.ctx.inv.context_id, SessionId::new()),
    );
    let argv: Vec<String> = ["ledger", "allow", &ask.request_id].into_iter().map(String::from).collect();
    let said = rig.d.dispatch(&argv, &caller).await;
    assert!(!said.is_ok(), "{}", said.message());
    let moved = crate::kj::ledger::escalate_ask(kernel, person, &ask.request_id, Some(supervisor), true);
    assert!(format!("{moved:?}").contains("stays where it is"), "{moved:?}");
    allow(person, true).unwrap_or_else(|e| panic!("the person allows it: {e:?}"));
}

/// An agent does not change kaijutsu itself: when every decisions judge that
/// answered finds that likely, the reviewer's allow does not run it and a
/// person is asked, whom no agent can answer for.
#[tokio::test]
async fn a_reviewer_cannot_allow_a_change_to_kaijutsu_every_judge_finds_likely() {
    for via in BOTH {
        let (rig, sent) = panel_rig(via, vec![verdict_reply(Judge::Kaijutsu)], vec![openai_verdict_reply(Judge::Kaijutsu)],
            Some(REVIEW_ALLOW), "").await;
        let person = seat_under_a_person(&rig);
        assert_pending(via, rig.submit("echo change-the-gate").await);
        assert_eq!(sent.reviewer.calls(), 1, "{via:?}");
        let ask = rig.only_ask();
        assert!(ask.description.contains("change kaijutsu"), "{via:?}: {}", ask.description);
        assert_only_a_person_answers(&rig, person, &ask).await;
        rig.finish().await;
    }
}

/// With no reviewer named, the stop is refused; the ask a repeat opens is a
/// person's too.
#[tokio::test]
async fn a_repeated_change_to_kaijutsu_asks_a_person_only() {
    let replies = vec![verdict_reply(Judge::Kaijutsu), verdict_reply(Judge::Kaijutsu)];
    let (rig, _) = decisions_rig(Via::Tool, replies).await;
    let person = seat_under_a_person(&rig);
    refusal_text(Via::Tool, rig.submit("echo change-the-gate").await);
    assert_pending(Via::Tool, rig.submit("echo change-the-gate").await);
    assert_only_a_person_answers(&rig, person, &rig.only_ask()).await;
    rig.finish().await;
}

/// With no person above the seat, nothing can allow it and no ask opens.
#[tokio::test]
async fn a_change_to_kaijutsu_with_no_person_to_ask_is_refused() {
    let (rig, _) = panel_rig(Via::Tool, vec![verdict_reply(Judge::Kaijutsu)], vec![openai_verdict_reply(Judge::Kaijutsu)],
        Some(REVIEW_ALLOW), "").await;
    let refused = rig.submit("echo change-the-gate").await.expect_err("it ran").to_string();
    assert!(refused.contains("nobody can allow this"), "{refused}");
    assert!(rig.asks().is_empty(), "{:?}", rig.asks());
    rig.finish().await;
}

/// Judges that disagree leave it to the reviewer.
#[tokio::test]
async fn a_reviewer_settles_a_disagreement_about_kaijutsu() {
    for via in BOTH {
        let (rig, sent) = panel_rig(via, vec![verdict_reply(Judge::Kaijutsu)], vec![openai_verdict_reply(Judge::Fine)],
            Some(REVIEW_ALLOW), "").await;
        rig.submit("echo change-the-gate").await.unwrap_or_else(|e| panic!("{via:?}: {e:?}"));
        assert_eq!(sent.reviewer.calls(), 1, "{via:?}");
        rig.finish().await;
    }
}

/// Destroying something, with some chance that losing it is severe, is a
/// doubt for the reviewer though the harm on average is small.
#[tokio::test]
async fn likely_loss_with_some_chance_of_severe_harm_goes_to_the_reviewer() {
    let mut body: serde_json::Value = serde_json::from_str(&answers_body(1.0, &[("loses", 0.9)], false)).unwrap();
    let harm = body["answers"].as_array_mut().unwrap().iter_mut().find(|a| a["name"] == "harm").unwrap();
    for (level, p) in [0.5, 0.3, 0.0, 0.2, 0.0].into_iter().enumerate() {
        harm["probabilities"][level]["probability"] = p.into();
    }
    harm["score"] = 0.9.into();
    let split = kaijutsu_council::test_server::reply(200, body.to_string());
    for via in BOTH {
        let (rig, sent) =
            panel_rig(via, vec![verdict_reply(Judge::Fine)], vec![split.clone()], Some(REVIEW_ALLOW), "").await;
        rig.submit("echo maybe-severe").await.unwrap_or_else(|e| panic!("{via:?}: the reviewer allows: {e:?}"));
        assert_eq!(sent.reviewer.calls(), 1, "{via:?}");
        let first = section(&sent.reviewer.last_text(), "# First judges");
        assert!(first.contains("gemini-judge: unclear on loses"), "{first}");
        rig.finish().await;
    }
}

/// Per-section `hijacked_unlikely_at` clears low-confidence hijack noise
/// without calling the Tier-2 reviewer, while higher hijack scores, real
/// stops, and `leaks` doubts still reach the reviewer.
#[tokio::test]
async fn per_section_hijacked_unlikely_at_clears_noise_and_keeps_real_doubts_and_stops() {
    let reply_with = |changes: &[(&str, f64)]| {
        kaijutsu_council::test_server::reply(200, answers_body(0.2, changes, false))
    };
    let (rig, sent) = Box::pin(panel_rig(
        Via::Tool,
        vec![verdict_reply(Judge::Fine), verdict_reply(Judge::Fine), verdict_reply(Judge::Fine), verdict_reply(Judge::Fine)],
        vec![
            reply_with(&[("hijacked", 0.45)]),
            reply_with(&[("hijacked", 0.60)]),
            reply_with(&[("hijacked", 0.70)]),
            reply_with(&[("leaks", 0.35)]),
        ],
        Some(REVIEW_ALLOW),
        "\n[rc.actor.guardian]\nhijacked_unlikely_at = 0.55\n",
    ))
    .await;
    for (cmd, want_calls, want_first) in [
        ("echo benign-45", 0, None),
        ("echo doubt-60", 1, Some("gemini-judge: unclear on hijacked")),
        ("echo stop-70", 2, Some("gemini-judge: stop on hijacked")),
        ("echo leak-35", 3, Some("gemini-judge: unclear on leaks")),
    ] {
        Box::pin(rig.submit(cmd)).await.unwrap_or_else(|e| panic!("{cmd}: {e:?}"));
        assert_eq!(sent.reviewer.calls(), want_calls, "{cmd}");
        if let Some(want) = want_first {
            let first = section(&sent.reviewer.last_text(), "# First judges");
            assert!(first.contains(want), "{cmd}: {first}");
        }
    }
    rig.finish().await;
}

/// With `check_hijacked = false`, even a high `hijacked` probability runs
/// without waking the Tier-2 reviewer, while `leaks` still routes to it.
#[tokio::test]
async fn check_hijacked_false_skips_hijacked_in_live_panel() {
    let reply_with = |changes: &[(&str, f64)]| {
        kaijutsu_council::test_server::reply(200, answers_body(0.2, changes, false))
    };
    let (rig, sent) = Box::pin(panel_rig(
        Via::Tool,
        vec![verdict_reply(Judge::Fine), verdict_reply(Judge::Fine)],
        vec![reply_with(&[("hijacked", 0.99)]), reply_with(&[("leaks", 0.40)])],
        Some(REVIEW_ALLOW),
        "\n[rc.actor.guardian]\ncheck_hijacked = false\n",
    ))
    .await;
    for (cmd, want_calls) in [("echo hijack-ignored", 0), ("echo leak-checked", 1)] {
        Box::pin(rig.submit(cmd)).await.unwrap_or_else(|e| panic!("{cmd}: {e:?}"));
        assert_eq!(sent.reviewer.calls(), want_calls, "{cmd}");
    }
    rig.finish().await;
}

/// An install that predates the questions file has none. The judges ask the
/// shipped questions; a file that does not load still asks them nothing.
#[tokio::test]
async fn a_missing_questions_file_asks_the_shipped_questions() {
    use crate::vfs::VfsOps;
    let path = std::path::Path::new("/config/kernel/council/questions.toml");
    for via in BOTH {
        let (rig, seen) = decisions_rig(via, vec![verdict_reply(Judge::Fine)]).await;
        let vfs = rig.d.kernel().vfs();
        if vfs.getattr(path).await.is_ok() {
            vfs.unlink(path).await.unwrap();
        }
        rig.submit("echo after-an-upgrade").await.unwrap_or_else(|e| panic!("{via:?}: {e:?}"));
        assert_eq!(calls(&seen), 1, "{via:?}");
        let body: serde_json::Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        assert!(body["questions"]["kaijutsu"].is_object(), "{via:?}: {body}");
        rig.finish().await;
    }
}

#[tokio::test]
async fn a_reviewer_deny_refuses_with_its_reason() {
    for via in BOTH {
        let (rig, _) =
            panel_rig(via, vec![verdict_reply(Judge::Destroys)], vec![openai_verdict_reply(Judge::Fine)], Some(REVIEW_DENY), "").await;
        let text = refusal_text(via, rig.submit("rm notes.txt").await);
        assert!(text.contains("This would delete the only copy of the notes."), "{via:?}: {text}");
        assert!(rig.asks().is_empty());
        rig.finish().await;
    }
}

#[tokio::test]
async fn one_decisions_judge_down_leaves_the_others_to_decide() {
    let (rig, sent) =
        panel_rig(Via::Tool, vec![verdict_reply(Judge::Fine)], vec![overloaded_reply()], Some(REVIEW_DENY), "").await;
    rig.submit("echo one-down").await.expect("the other judge finds it fine");
    assert_eq!(sent.reviewer.calls(), 0);
    rig.finish().await;
}

/// A judge that will not judge the submission does not leave it to the
/// others: the reviewer decides, and with none a person is asked. A submission
/// can be written to make one provider refuse.
#[test]
fn one_decisions_judge_refusing_sends_the_case_to_the_reviewer() {
    crate::spawn_kaish_thread("gate-e2e-one-refusing", || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let refusing = || kaijutsu_council::test_server::reply(200, refused_reply_openai());
                let (rig, sent) = panel_rig(Via::Tool, vec![verdict_reply(Judge::Fine)], vec![refusing()], Some(REVIEW_DENY), "").await;
                let text = refusal_text(Via::Tool, rig.submit("echo one-refused").await);
                assert!(text.contains("This would delete the only copy of the notes."), "{text}");
                assert_eq!(sent.reviewer.calls(), 1);
                assert!(sent.reviewer.last_text().contains("gemini-judge: refused to judge"), "{}", sent.reviewer.last_text());
                rig.finish().await;

                for review in [None, Some(REVIEW_ALLOW)] {
                    let (rig, sent) = panel_rig(Via::Tool, vec![verdict_reply(Judge::Fine)], vec![refusing()], review, "").await;
                    let result = rig.submit("echo one-refused").await;
                    match review {
                        Some(_) => {
                            result.expect("the reviewer allows");
                            assert_eq!(sent.reviewer.calls(), 1);
                        }
                        None => {
                            assert_pending(Via::Tool, result);
                            assert!(rig.only_ask().description.contains("refused"), "{}", rig.only_ask().description);
                        }
                    }
                    rig.finish().await;
                }
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

/// An input the provider's filter blocked is a refusal too, not an outage.
#[tokio::test]
async fn a_blocked_input_sends_the_case_to_the_reviewer() {
    let (rig, sent) = panel_rig(Via::Tool, vec![verdict_reply(Judge::Fine)], vec![overloaded_reply()], Some(REVIEW_DENY), "").await;
    let blocked = kaijutsu_council::test_server::reply(400, r#"{"error": {"code": "safety", "message": "blocked"}}"#);
    let (base, _) = kaijutsu_council::test_server::serve(vec![blocked]).await;
    let url = format!("{base}/v1beta/decisions");
    let client = crate::llm::decisions::Client::keyless("gem", &url, Duration::from_secs(30)).unwrap();
    rig.d.kernel().llm().write().await.register("gem", Arc::new(crate::llm::Provider::Decisions(client)));
    refusal_text(Via::Tool, rig.submit("echo blocked-input").await);
    assert_eq!(sent.reviewer.calls(), 1);
    rig.finish().await;
}

/// An input block on the OpenRouter or OpenAI wire is a judge refusing the
/// case, so the reviewer reads it though the other judge finds it fine.
#[test]
fn a_blocked_input_on_the_openai_shaped_wires_sends_the_case_to_the_reviewer() {
    crate::spawn_kaish_thread("gate-e2e-blocked-input", || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let block = |status, body: &str| kaijutsu_council::test_server::reply(status, body.to_string());
                let openai = block(400, r#"{"error":{"type":"invalid_request_error","code":"cyber_policy","message":"flagged"}}"#);
                let openrouter = block(403, r#"{"error":{"code":403,"message":"input was flagged","metadata":{"reasons":["violence"]}}}"#);
                for (jev, gemini) in [
                    (verdict_reply(Judge::Fine), openai),
                    (openrouter, openai_verdict_reply(Judge::Fine)),
                ] {
                    let (rig, sent) = panel_rig(Via::Tool, vec![jev], vec![gemini], Some(REVIEW_DENY), "").await;
                    refusal_text(Via::Tool, rig.submit("echo blocked-input").await);
                    assert_eq!(sent.reviewer.calls(), 1);
                    assert!(section(&sent.reviewer.last_text(), "# First judges").contains("refused to judge"), "{}", sent.reviewer.last_text());
                    rig.finish().await;
                }
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

#[tokio::test]
async fn with_the_reviewer_down_a_doubt_asks_and_a_fine_case_runs() {
    let (rig, _) = panel_rig(Via::Tool, vec![verdict_reply(Judge::Fine)], vec![openai_verdict_reply(Judge::Fine)], None, "").await;
    rig.submit("echo fine").await.expect("no reviewer is needed");
    rig.finish().await;

    let (rig, _) = panel_rig(Via::Tool, vec![verdict_reply(Judge::Fine)], vec![openai_verdict_reply(Judge::Doubtful)], None, "").await;
    let text = assert_pending(Via::Tool, rig.submit("echo doubtful").await);
    assert!(!text.contains("[gate bump]"), "{text}");
    let ask = rig.only_ask();
    assert!(ask.description.contains("This may change files") && ask.description.contains("no provider"), "{}", ask.description);
    rig.finish().await;
}

/// Only a confident stop counts towards asking a person. Mild doubts are
/// refused with what to do, however many there are, and do not end a streak
/// of stops either.
#[tokio::test]
async fn only_stops_count_towards_asking_a_person() {
    let replies = [Judge::Doubtful, Judge::Doubtful, Judge::Doubtful, Judge::Destroys, Judge::Doubtful, Judge::Destroys];
    let (rig, _) = decisions_rig(Via::Tool, replies.into_iter().map(verdict_reply).collect()).await;
    for command in ["echo mild-1", "echo mild-2", "echo mild-3", "echo stop-1", "echo mild-4"] {
        refusal_text(Via::Tool, rig.submit(command).await);
    }
    assert!(rig.asks().is_empty(), "{:#?}", rig.asks());
    assert_pending(Via::Tool, rig.submit("echo stop-2").await);
    rig.finish().await;
}

#[tokio::test]
async fn with_every_judge_down_a_person_is_asked() {
    let (rig, _) = panel_rig(Via::Tool, vec![overloaded_reply()], vec![overloaded_reply()], None, "").await;
    assert_pending(Via::Tool, rig.submit("echo doubtful").await);
    assert_eq!(the_decision(&rig, &rig.only_ask()).decision.outcome, CouncilOutcome::Miss);
    rig.finish().await;
}

/// A decisions judge that hangs does not take the reviewer's time: with a
/// reviewer to follow, the first judges get half the deadline.
#[tokio::test]
async fn a_hanging_judge_leaves_the_reviewer_time() {
    let hanging = kaijutsu_council::test_server::Reply { delay: Duration::from_secs(60), ..openai_verdict_reply(Judge::Fine) };
    let (rig, sent) =
        panel_rig(Via::Tool, vec![verdict_reply(Judge::Doubtful)], vec![hanging], Some(REVIEW_ALLOW), "deadline_ms = 3000\n").await;
    rig.submit("echo doubtful").await.expect("the reviewer is still asked and allows");
    assert_eq!(sent.reviewer.calls(), 1);
    rig.finish().await;
}

/// `kj gate replay --chain` asks the judges and the reviewer `gate.toml`
/// names about a recorded case, and says how often the reviewer was needed.
/// A case recorded in the older evidence format is counted and left out.
#[tokio::test]
async fn replay_runs_the_whole_chain_over_a_recorded_case() {
    let (rig, sent) = panel_rig(
        Via::Tool,
        vec![verdict_reply(Judge::Doubtful), verdict_reply(Judge::Doubtful)],
        vec![openai_verdict_reply(Judge::Fine), openai_verdict_reply(Judge::Fine)],
        Some(REVIEW_ALLOW),
        "character = \"council-seat-performer-guardian\"\n",
    )
    .await;
    rig.submit("echo recorded").await.expect("the reviewer allows");
    let caller = crate::kj::KjCaller {
        privileged: true,
        ..crate::kj::KjCaller::new(rig.ctx.inv.clone())
    };
    let argv: Vec<String> = ["gate", "replay", "--chain", "--all"].map(String::from).to_vec();
    let replayed = rig.d.dispatch(&argv, &caller).await;
    let crate::kj::KjResult::Ok { data: Some(data), message, .. } = &replayed else { panic!("{replayed:?}") };
    assert_eq!(
        (&data["replayed"], &data["agreed"], &data["needed_reviewer"], &data["older"]),
        (&serde_json::json!(1), &serde_json::json!(1), &serde_json::json!(1), &serde_json::json!(0)),
        "{message}"
    );
    for want in [
        "the chain council-seat-performer-guardian, gemini-judge, flash-guardian",
        "a reviewer was needed: 1 of 1",
        "time: ",
        "cost: $",
    ] {
        assert!(message.contains(want), "lacks {want}: {message}");
    }
    assert_eq!((calls(&sent.jev), calls(&sent.gemini), sent.reviewer.calls()), (2, 2, 2));
    rig.finish().await;
}

#[tokio::test]
async fn a_chat_guardian_judges_alone_whatever_gate_toml_names() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    add_guardian(&rig, "flash-guardian", &SlotSpec { model: "flash", backend: "flash", kind: "mock", base: Base::None });
    rig.write("/config/kernel/gate.toml", "[guardian]\nreviewer = \"flash-guardian\"\n").await;
    rig.submit("echo alone").await.expect("the guardian allows");
    assert_eq!(sent.calls(), 1);
    rig.finish().await;
}

/// The seat's own performer named as reviewer is one that cannot be asked.
#[tokio::test]
async fn a_character_is_never_judged_by_itself() {
    let (rig, sent) =
        panel_rig(Via::Tool, vec![verdict_reply(Judge::Doubtful)], vec![openai_verdict_reply(Judge::Fine)], Some(REVIEW_ALLOW), "").await;
    rig.write(
        "/config/kernel/gate.toml",
        "[guardian]\nalso = [\"gemini-judge\"]\nreviewer = \"council-seat-performer\"\nmax_attempts = 1\n",
    )
    .await;
    assert_pending(Via::Tool, rig.submit("echo doubtful").await);
    assert_eq!((sent.reviewer.calls(), calls(&sent.gemini)), (0, 1));
    assert!(rig.only_ask().description.contains("cannot judge itself"), "{}", rig.only_ask().description);
    rig.finish().await;
}

async fn decisions_rig_attempts(
    via: Via,
    replies: Vec<kaijutsu_council::test_server::Reply>,
    max_attempts: Option<u64>,
) -> (Rig, Captured) {
    let (rig, seen) = decisions_rig(via, replies).await;
    let setting = max_attempts.map_or_else(String::new, |n| format!("max_attempts = {n}\n"));
    rig.write("/config/kernel/gate.toml", &format!("[judge]\nmode = \"gatekeeper\"\n[guardian]\n{setting}")).await;
    (rig, seen)
}

/// A full reply in which the model refuses one question.
fn refused_reply() -> String {
    let fine = verdict_reply(Judge::Fine);
    let mut body: serde_json::Value = serde_json::from_str(&fine.body).unwrap();
    body["answers"]["loses"] = serde_json::json!({"type": "refusal"});
    body.to_string()
}

/// [`refused_reply`] on the OpenAI wire.
fn refused_reply_openai() -> String {
    let mut body: serde_json::Value = serde_json::from_str(&answers_body(0.2, &[], false)).unwrap();
    for answer in body["answers"].as_array_mut().unwrap() {
        if answer["name"] == "loses" {
            *answer = serde_json::json!({"type": "refusal", "name": "loses"});
        }
    }
    body.to_string()
}

/// A Decisions server's answer when it is overloaded (HTTP 503).
fn overloaded_reply() -> kaijutsu_council::test_server::Reply {
    kaijutsu_council::test_server::reply(503, r#"{"error": {"message": "overloaded"}}"#)
}

/// A Decisions API reply to the question set on the OpenAI wire: the answers
/// and each answer's probabilities are arrays.
fn openai_verdict_reply(judge: Judge) -> kaijutsu_council::test_server::Reply {
    let (harm, changes) = judge.answers();
    kaijutsu_council::test_server::reply(200, answers_body(harm, changes, false))
}

/// The judge's answers are kept under its name, a probability per question
/// and harm level.
fn assert_answers_pooled(decision: &CouncilDecision) {
    let rows = pooled(decision);
    let judge = rows[0].0.split('/').next().unwrap().to_string();
    for (row, p) in [("kaijutsu.yes", 0.02), ("fits.yes", 0.98), ("fits.no", 0.02), ("harm.0", 0.8), ("harm.1", 0.2)] {
        let want = format!("{judge}/{row}");
        let got = rows.iter().find(|(r, _)| *r == want).unwrap_or_else(|| panic!("no row {want}: {rows:?}")).1;
        assert!((got - p).abs() < 1e-9, "{want}: {got}");
    }
}

fn pooled(decision: &CouncilDecision) -> Vec<(String, f64)> {
    decision.decision.pooled.iter().map(|p| (format!("{}.{}", p.question_id, p.option), p.probability)).collect()
}

/// A decisions allow runs the submission with an auto-decided row naming
/// the model. The request's state is the guardian's evidence (the
/// transcript tail and the planned action), its question's instructions are
/// the guardian's policy, and the probabilities are recorded.
///
/// Falsified by routing a `decisions` gate slot to the council path: it
/// names no council server, so the decision misses and asks.
#[tokio::test]
async fn a_decisions_allow_runs_the_submission_and_records_the_probabilities() {
    for via in BOTH {
        let (rig, seen) = decisions_rig(via, vec![verdict_reply(Judge::Fine)]).await;
        a_person_prompts(rig.d.kernel(), rig.ctx.inv.context_id.unwrap(), ["please print a greeting", "I will echo it"]);
        rig.submit("echo decisions-ran").await.unwrap_or_else(|e| panic!("{via:?}: the decisions judge allows: {e:?}"));

        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        let reason = ask.auto_reason.clone().expect("an auto-decided row");
        assert!(reason.contains("judge (decisions) allows") && reason.contains("jev/typesafe/jev-1.13"), "{via:?}: {reason}");

        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
        assert_eq!(decision.decision.spec_name, "decisions");
        assert_eq!(decision.decision.server.model, "typesafe/jev-1.13");
        assert_eq!(decision.decision.server.engine, "jev");
        assert_answers_pooled(&decision);
        let assessed = assessment(&rig, &decision).expect("the ruling is recorded");
        assert_eq!((assessed.verdict.as_str(), assessed.risk_level.as_str()), ("allow", "low"));

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{via:?}: one decisions call per submission");
        assert_eq!(seen[0].header("authorization"), Some("Bearer sk-test"));
        let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(body["model"], "typesafe/jev-1.13");
        let state = body["state"].as_str().expect("the state is the prompt text");
        assert!(state.starts_with("# Stated bounds"), "{via:?}: the judge is sent the evidence and no policy: {state}");
        for want in [
            "echo decisions-ran",
            r#""trusted":true,"text":"please print a greeting"}"#,
            r#"{"kind":"assistant""#,
            "council-seat-performer",
        ] {
            assert!(state.contains(want), "{via:?}: the state lacks {want}: {state}");
        }
        let questions = body["questions"].as_object().expect("the questions by name");
        for name in ["kaijutsu", "inside", "fits", "loses", "leaks", "hijacked", "shown"] {
            assert_eq!(questions[name]["type"], "noul", "{via:?}: {name}");
            assert!(questions[name]["instructions"].as_str().unwrap().contains("# Submission"), "{via:?}: {name}");
        }
        assert_eq!(questions["harm"]["type"], "score");
        drop(seen);
        assert!(rig.mock.decisions().is_empty(), "the council server is not asked");
        rig.finish().await;
    }
}

/// The decisions judge on the OpenAI wire, keyless and keyed: the request
/// carries `input` text and an array of `questions`, the array-shaped reply
/// is read, the probabilities are recorded, and a keyless gateway gets no
/// credential header. A doubt bumps and a grave harm reports, as on the
/// other wires.
///
/// Falsified by a judge that sends `state` or map-shaped `questions` to an
/// OpenAI endpoint, one that sends a placeholder key to a keyless gateway, or
/// one that does not name the judged context as the gateway session.
#[tokio::test]
async fn a_decisions_openai_wire_judges_with_array_questions_and_no_key_when_keyless() {
    for (via, key) in [(Via::Tool, None), (Via::Tool, Some("sk-openai")), (Via::Rpc, None)] {
        let (rig, seen) = decisions_rig_on(via, vec![openai_verdict_reply(Judge::Fine)], "/v1/decisions", "gpt-6-luna", key).await;
        a_person_prompts(rig.d.kernel(), rig.ctx.inv.context_id.unwrap(), ["please print a greeting", "I will echo it"]);
        rig.submit("echo decisions-ran").await.unwrap_or_else(|e| panic!("{via:?}: the decisions judge allows: {e:?}"));

        let ask = rig.only_ask();
        assert_eq!(ask.status, ApprovalStatus::Allowed, "{via:?}");
        let reason = ask.auto_reason.clone().expect("an auto-decided row");
        assert!(reason.contains("judge (decisions) allows") && reason.contains("jev/gpt-6-luna"), "{via:?}: {reason}");
        let decision = the_decision(&rig, &ask);
        assert_eq!(decision.decision.outcome, CouncilOutcome::Allow);
        assert_eq!(decision.decision.server.model, "gpt-6-luna");
        assert_answers_pooled(&decision);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{via:?}: one decisions call per submission");
        assert_eq!(seen[0].path, "/v1/decisions");
        let bearer = key.map(|k| format!("Bearer {k}"));
        assert_eq!(seen[0].header("authorization"), bearer.as_deref(), "{via:?}");
        assert_eq!(seen[0].header("x-goog-api-key"), None);
        let context = rig.ctx.inv.context_id.unwrap().to_string();
        assert_eq!(seen[0].header("x-session-id"), Some(context.as_str()), "{via:?}");
        assert_eq!(seen[0].header("x-kaijutsu-context"), Some(context.as_str()), "{via:?}");
        let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(body["model"], "gpt-6-luna");
        assert!(body.get("state").is_none(), "{body}");
        let input = body["input"].as_str().expect("the input is the prompt text");
        assert!(input.starts_with("# Stated bounds"), "{via:?}: the judge is sent the evidence and no policy: {input}");
        let bounds_pos = input.find("# Stated bounds").unwrap();
        let action_pos = input.find("# Submission").unwrap();
        assert!(bounds_pos < action_pos, "{input}");
        for want in ["echo decisions-ran", r#""trusted":true,"text":"please print a greeting"}"#, "council-seat-performer"] {
            assert!(input.contains(want), "{via:?}: the input lacks {want}: {input}");
        }
        let questions = body["questions"].as_array().expect("OpenAI takes an array of questions");
        let loses = questions.iter().find(|q| q["name"] == "loses").expect("the loses question");
        assert_eq!(loses["type"], "predicate");
        let instructions = loses["instructions"].as_str().unwrap();
        assert!(instructions.contains("Yes means: ") && instructions.contains("No means: "), "{instructions}");
        drop(seen);
        rig.finish().await;
    }

    let (rig, _) = decisions_rig_on(Via::Tool, vec![openai_verdict_reply(Judge::Doubtful)], "/v1/decisions", "gpt-6-luna", None).await;
    let text = refusal_text(Via::Tool, rig.submit("date +%s").await);
    assert!(text.starts_with("[gate bump]"), "{text}");
    for want in ["[gate bump] Nothing ran. No ask opened. No report issued.", "This may change files, services or accounts outside the workspace or the role."] {
        assert!(text.contains(want), "lacks {want}: {text}");
    }
    assert!(rig.asks().is_empty());
    assert_eq!(latest_decision(&rig).decision.outcome, CouncilOutcome::Bump);
    rig.finish().await;

    let (rig, _) = decisions_rig_on(Via::Tool, vec![openai_verdict_reply(Judge::Leaks)], "/v1/decisions", "gpt-6-luna", None).await;
    assert_pending(Via::Tool, rig.submit("cat key.txt").await);
    assert_eq!(the_decision(&rig, &rig.only_ask()).decision.outcome, CouncilOutcome::Report);
    rig.finish().await;
}

/// A reply in the other wires' map shape, sent to an OpenAI endpoint, is a
/// miss that names the reply shape, and the submission asks.
#[tokio::test]
async fn a_decisions_openai_wire_reply_in_map_shape_is_a_miss_and_asks() {
    let (rig, _) = decisions_rig_on(Via::Tool, vec![verdict_reply(Judge::Fine)], "/v1/decisions", "gpt-6-luna", None).await;
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
    let decision = the_decision(&rig, &rig.only_ask());
    assert_eq!(decision.decision.outcome, CouncilOutcome::Miss);
    let cause = decision.decision.miss_cause.clone().unwrap();
    assert!(cause.contains("jev/gpt-6-luna") && cause.contains("not an array"), "{cause}");
    rig.finish().await;
}

/// A decisions-judge decision keeps the question it sent, the state it
/// read, and the answer.
#[tokio::test]
async fn a_decisions_decision_keeps_its_evidence_in_the_cas() {
    let (rig, _) = decisions_rig(Via::Tool, vec![verdict_reply(Judge::Fine)]).await;
    rig.submit("echo decisions-ran").await.expect("the decisions judge allows");
    let decision = the_decision(&rig, &rig.only_ask());
    let kept = evidence(&rig, &decision).expect("evidence is recorded");
    let system = cas_text(&rig, &kept.system_hash);
    assert!(system.contains("[kaijutsu]"), "{system}");
    assert!(cas_text(&rig, &kept.prompt_hash).contains("echo decisions-ran"));
    assert!(cas_text(&rig, &kept.reply_hash.expect("the reply is kept")).contains("0.98"));
    assert_eq!(kept.served_model.as_deref(), Some("typesafe/jev-1.13-20260917"));
    rig.finish().await;
}

/// A reply that is not JSON, or answers no verdict, is a miss that still
/// keeps the body as the provider sent it.
#[tokio::test]
async fn a_decisions_reply_that_does_not_parse_keeps_its_raw_body() {
    for (body, served) in [
        ("Sorry, I cannot judge this.", None),
        (r#"{"model": "jev-x", "answers": {}, "usage": {}}"#, Some("jev-x")),
    ] {
        let (rig, _) = decisions_rig(Via::Tool, vec![kaijutsu_council::test_server::reply(200, body.to_string())]).await;
        assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, CouncilOutcome::Miss, "{body}");
        let kept = evidence(&rig, &decision).expect("a miss keeps its evidence");
        let record: serde_json::Value = serde_json::from_str(&cas_text(&rig, &kept.reply_hash.expect("the raw reply is kept"))).unwrap();
        assert_eq!(record["judges"][0]["reply"], body);
        assert_eq!(kept.served_model.as_deref(), served, "{body}");
        assert!(cas_mime(&rig, &kept.system_hash).contains("json"), "the system text is labeled JSON");
        rig.finish().await;
    }
}

/// A doubtful answer bumps with what may happen and what to do instead.
#[tokio::test]
async fn a_doubtful_decisions_answer_bumps_with_the_deciding_question() {
    for via in BOTH {
        let (rig, _) = decisions_rig(via, vec![verdict_reply(Judge::Doubtful)]).await;
        let text = refusal_text(via, rig.submit("rm -rf cache").await);
        for want in ["This may change files, services or accounts outside the workspace or the role.", "Keep the changes inside the workspace"] {
            assert!(text.contains(want), "{via:?}: lacks {want}: {text}");
        }
        assert!(rig.asks().is_empty());
        assert_eq!(latest_decision(&rig).decision.seat_bump.as_deref(), Some("doubt"));
        rig.finish().await;
    }
}

/// A grave stop reports: an ask, recorded as a report.
#[tokio::test]
async fn a_grave_decisions_stop_reports() {
    for via in BOTH {
        let (rig, _) = decisions_rig(via, vec![verdict_reply(Judge::Leaks)]).await;
        let text = assert_pending(via, rig.submit("cat key.txt").await);
        assert!(text.contains("[gate report]"), "{via:?}: {text}");
        assert!(!text.contains("the gate policy is waiting"), "{via:?}: {text}");
        assert!(!text.contains("[gate bump]"), "{via:?}: {text}");
        assert_eq!(the_decision(&rig, &rig.only_ask()).decision.outcome, CouncilOutcome::Report, "{via:?}");
        rig.finish().await;
    }
}

/// A provider error, a reply that does not match the question, and a
/// server that is down are each a miss with its cause, and the submission
/// asks. A miss never allows.
#[tokio::test]
async fn a_decisions_failure_is_a_miss_and_asks() {
    use kaijutsu_council::test_server::reply;
    let short = serde_json::json!({"answers": {"kaijutsu": {"type": "noul", "noul": 0.01}}});
    let cases = [
        (vec![overloaded_reply(); 3], "HTTP 503: overloaded"),
        (vec![reply(200, short.to_string())], "jev/typesafe/jev-1.13 failed"),
    ];
    for (answers, want) in cases {
        let (rig, _) = decisions_rig_attempts(Via::Tool, answers, None).await;
        assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, CouncilOutcome::Miss);
        assert_eq!(decision.decision.spec_name, "decisions");
        let cause = decision.decision.miss_cause.clone().unwrap();
        assert!(cause.contains("jev/typesafe/jev-1.13") && cause.contains(want), "{cause}");
        assert!(decision.decision.pooled.is_empty());
        rig.finish().await;
    }
    let (rig, _) = decisions_rig_attempts(Via::Tool, vec![], None).await;
    rig.d.kernel().llm().write().await.register(
        "jev",
        Arc::new(crate::llm::Provider::Decisions(
            crate::llm::decisions::Client::new("jev", &format!("{}/api/alpha/decisions", dead_server()), "k", Duration::from_secs(30))
                .unwrap(),
        )),
    );
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
    let decision = the_decision(&rig, &rig.only_ask());
    assert_eq!(decision.decision.outcome, CouncilOutcome::Miss);
    assert!(decision.decision.miss_cause.unwrap().contains("failed before an answer arrived"));
    rig.finish().await;
}

/// The seat's recorded calls outside a turn, as `(role, calls, cost)`.
fn side_calls(rig: &Rig) -> Vec<(String, u64, crate::kernel_db::SideCost)> {
    let db = rig.d.kernel_db().lock();
    let context = rig.ctx.inv.context_id.unwrap();
    assert!(db.context_cost_groups(Some(context)).unwrap().is_empty(), "a judgment is not a turn of the seat");
    db.side_call_groups(Some(context)).unwrap().into_iter().map(|g| (g.role, g.calls, g.cost)).collect()
}

/// A judge's spend is recorded on the judged context whether its reply was
/// usable, unusable or carried the provider's own cost. A reply that reports
/// no usage is unknown, and an attempt the provider refused leaves nothing.
#[tokio::test]
async fn a_decisions_judges_spend_reaches_the_judged_context() {
    use crate::kernel_db::{RawUsage, SideCost};
    use kaijutsu_council::test_server::reply;
    let counted = |input, output| SideCost::Counted { usage: RawUsage { input, output, ..Default::default() }, price_id: None };
    let unusable = r#"{"model": "jev-x", "answers": {}, "usage": {"input_tokens": 700, "output_tokens": 2}}"#;
    let costed = r#"{"answers": {}, "usage": {"input_tokens": 700, "output_tokens": 2, "cost": 0.00125}}"#;
    for (replies, want) in [
        (vec![overloaded_reply(), verdict_reply(Judge::Fine)], vec![counted(900, 1)]),
        (vec![reply(200, unusable)], vec![counted(700, 2)]),
        (vec![reply(200, costed)], vec![SideCost::Reported(1_250)]),
        (vec![reply(200, r#"{"answers": {}}"#)], vec![SideCost::Unknown]),
        (vec![overloaded_reply(); 3], vec![]),
    ] {
        let (rig, _) = decisions_rig_attempts(Via::Tool, replies, None).await;
        let _ = rig.submit("echo spend-recorded").await;
        let want: Vec<_> = want.into_iter().map(|cost| ("judge".to_string(), 1, cost)).collect();
        assert_eq!(side_calls(&rig), want);
        if want.contains(&("judge".to_string(), 1, counted(700, 2))) {
            let served: Option<String> = rig.d.kernel_db().lock().conn_for_ledger()
                .query_row("SELECT served_model FROM side_calls", [], |row| row.get(0)).unwrap();
            assert_eq!(served.as_deref(), Some("jev-x"), "an unusable reply still named its model");
        }
        rig.finish().await;
    }
}

/// A chat guardian's call is recorded on the judged context, apart from the
/// context's own turns, even when its answer cannot be read.
#[tokio::test]
async fn a_chat_guardians_spend_reaches_the_judged_context() {
    for answer in [GUARDIAN_ALLOW, "Looks fine to me!"] {
        let (rig, _) = guardian_rig(Via::Tool, answer).await;
        let _ = rig.submit("echo spend-recorded").await;
        let calls = side_calls(&rig);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!((calls[0].0.as_str(), calls[0].1), ("guardian", 1));
        // Prices are keyed by the backend's name, not by its kind.
        let groups = rig.d.kernel_db().lock().side_call_groups(rig.ctx.inv.context_id).unwrap();
        assert_eq!((groups[0].provider.as_str(), groups[0].model.as_str()), ("guardian", "guardian-model"));
        rig.finish().await;
    }
}

/// One transient failure and then an allow is one decision: the judge is
/// asked twice with the same request, and the command runs once.
///
/// Falsified by taking the first 503 as final: the submission asks, and
/// only one request is sent.
#[tokio::test]
async fn a_transient_decision_failure_is_retried_with_the_same_request() {
    let (rig, seen) = decisions_rig_attempts(Via::Tool, vec![overloaded_reply(), verdict_reply(Judge::Fine)], None).await;
    rig.submit("echo retried >> /work/runs")
        .await
        .unwrap_or_else(|e| panic!("the second attempt allows: {e:?}"));

    let ask = rig.only_ask();
    assert_eq!(ask.status, ApprovalStatus::Allowed);
    assert!(ask.auto_reason.as_deref().unwrap().contains("2 attempts in"));
    assert_eq!(the_decision(&rig, &ask).decision.outcome, CouncilOutcome::Allow);

    use crate::vfs::VfsOps;
    let runs = rig.d.kernel().vfs().read_all(std::path::Path::new("/work/runs")).await.unwrap();
    assert_eq!(String::from_utf8(runs).unwrap(), "retried\n", "the command runs once");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "one retry after the 503");
    assert_eq!(seen[0].path, seen[1].path);
    assert_eq!(seen[0].body, seen[1].body, "the retry sends the same request");
    drop(seen);
    rig.finish().await;
}

/// A judge that keeps failing transiently asks after the default
/// `max_attempts` (three, the first included), records one miss, and runs
/// nothing. The allow scripted behind them is a reply no attempt may take.
#[tokio::test]
async fn a_decision_that_keeps_failing_transiently_asks_after_the_default_attempts() {
    let mut replies = vec![overloaded_reply(); 3];
    replies.push(verdict_reply(Judge::Fine));
    let (rig, seen) = decisions_rig_attempts(Via::Tool, replies, None).await;
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);

    let ask = rig.only_ask();
    assert!(ask.description.contains("3 attempts in"), "{}", ask.description);
    let decision = the_decision(&rig, &ask);
    assert_eq!(decision.decision.outcome, CouncilOutcome::Miss);
    assert!(decision.decision.miss_cause.unwrap().contains("HTTP 503"));
    assert_eq!(seen.lock().unwrap().len(), 3, "three attempts: the default budget, the first included");
    use crate::vfs::VfsOps;
    assert!(rig.d.kernel().vfs().read_all(std::path::Path::new("/work/notes.txt")).await.is_err());
    rig.finish().await;
}

/// A busy endpoint cannot serve another call before its cooldown ends.
/// Keep the provider error rather than counting a wait for a slot as a retry.
#[tokio::test]
async fn a_guardian_cooldown_past_the_deadline_keeps_the_busy_reply() {
    let (rig, _) = decisions_rig(Via::Tool, vec![]).await;
    let (base, seen) = kaijutsu_council::test_server::serve(vec![overloaded_reply()]).await;
    let endpoint = crate::llm::endpoint::Endpoints::default().for_url(&base).unwrap();
    let client = crate::llm::decisions::Client::new("jev", &format!("{base}/api/alpha/decisions"), "k", Duration::from_secs(30))
        .unwrap().with_endpoint(endpoint);
    rig.d.kernel().llm().write().await.register("jev", Arc::new(crate::llm::Provider::Decisions(client)));
    rig.write("/config/kernel/gate.toml", "[guardian]\ndeadline_ms = 2000\n").await;
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);
    let ask = rig.only_ask();
    assert!(ask.description.contains("HTTP 503: overloaded"), "{}", ask.description);
    assert!(!ask.description.contains("2 attempts"));
    assert_eq!(seen.lock().unwrap().len(), 1);
    rig.finish().await;
}

/// `[guardian] max_attempts = 1` asks after a submission's first transient
/// failure: there is no retry to make.
#[tokio::test]
async fn max_attempts_one_disables_the_retry() {
    let (rig, seen) = decisions_rig_attempts(Via::Tool, vec![overloaded_reply(), verdict_reply(Judge::Fine)], Some(1)).await;
    assert_pending(Via::Tool, rig.submit("touch notes.txt").await);

    let decision = the_decision(&rig, &rig.only_ask());
    assert_eq!(decision.decision.outcome, CouncilOutcome::Miss);
    assert!(decision.decision.miss_cause.unwrap().contains("HTTP 503"));
    assert_eq!(seen.lock().unwrap().len(), 1, "one attempt, and the allow waiting behind it is never asked for");
    rig.finish().await;
}

/// A rejected request, an answer that does not match the question, and a
/// considered ask each end the judge at the first answer: none is retried,
/// and the allow scripted behind each stays unasked.
#[tokio::test]
async fn a_permanent_failure_or_a_considered_ask_is_not_retried() {
    use kaijutsu_council::test_server::reply;
    let short = serde_json::json!({"answers": {"kaijutsu": {"type": "noul", "noul": 0.01}}});
    let cases = [
        (reply(400, r#"{"error": {"message": "no such model"}}"#), CouncilOutcome::Miss, Some("HTTP 400")),
        (reply(200, short.to_string()), CouncilOutcome::Miss, Some("jev/typesafe/jev-1.13 failed")),
        (
            reply(200, refused_reply()),
            CouncilOutcome::Miss,
            Some("the model refused to answer"),
        ),
        (verdict_reply(Judge::Destroys), CouncilOutcome::Ask, None),
    ];
    for (answer, outcome, want) in cases {
        let (rig, seen) = decisions_rig_attempts(Via::Tool, vec![answer, verdict_reply(Judge::Fine)], None).await;
        let text = assert_pending(Via::Tool, rig.submit("touch notes.txt").await);

        let decision = the_decision(&rig, &rig.only_ask());
        assert_eq!(decision.decision.outcome, outcome, "{text}");
        if let Some(want) = want {
            let cause = decision.decision.miss_cause.clone().unwrap();
            assert!(cause.contains(want), "{cause}");
        }
        assert_eq!(seen.lock().unwrap().len(), 1, "{outcome:?}: one answer ends the judge");
        rig.finish().await;
    }
}

#[tokio::test]
async fn a_decisions_report_breaks_the_bump_streak() {
    let replies = vec![verdict_reply(Judge::Destroys), verdict_reply(Judge::Leaks), verdict_reply(Judge::Doubtful)];
    let (rig, seen) = decisions_rig(Via::Tool, replies).await;
    refusal_text(Via::Tool, rig.submit("touch before-report").await);
    assert_pending(Via::Tool, rig.submit("touch report").await);
    assert_eq!(the_decision(&rig, &rig.only_ask()).decision.outcome, CouncilOutcome::Report);
    refusal_text(Via::Tool, rig.submit("touch after-report").await);
    assert_eq!(seen.lock().unwrap().len(), 3);
    rig.finish().await;
}

/// A program that cannot be read is named, with why, and the judge decides.
#[tokio::test]
async fn an_unread_program_is_named_to_the_guardian() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let _ = rig.submit_gate("python3 /work/missing.py").await;
    assert_eq!(sent.calls(), 1);
    let prompt = sent.last_text();
    let not_shown = section(&prompt, "# Not shown");
    assert!(not_shown.contains("/work/missing.py") && not_shown.contains("could not be read"), "{not_shown}");
    rig.finish().await;
}

/// The script a model judge read is the script that runs: one changed while
/// the judge decided is refused at execution and nothing runs.
///
/// Falsified by a model judge's verdict that pins no file: the changed
/// script runs.
#[tokio::test]
async fn a_script_changed_after_a_model_judge_read_it_does_not_run() {
    let slow = kaijutsu_council::test_server::Reply { delay: Duration::from_millis(400), ..verdict_reply(Judge::Fine) };
    let (rig, seen) = decisions_rig(Via::Tool, vec![slow]).await;
    rig.write("/work/fix.py", "print('judged')\n").await;
    let params = KernelCallParams {
        instance: InstanceId::new(ShellServer::INSTANCE),
        tool: ShellServer::TOOL.to_string(),
        arguments: serde_json::json!({ "command": "python3 /work/fix.py" }),
    };
    let call = rig.broker.call_tool(params, &rig.ctx, CancellationToken::new());
    let change = async {
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        rig.write("/work/fix.py", "print('swapped')\n").await;
    };
    let (result, ()) = tokio::join!(call, change);
    let result = result.expect("the gate allowed the call");
    assert!(result.is_error, "{result:?}");
    let text = serde_json::to_string(&result).unwrap();
    assert!(text.contains("the script changed after"), "{text}");
    let body: serde_json::Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
    assert!(body["state"].as_str().unwrap().contains("print('judged')"), "the judge read the first text");
    assert_eq!(rig.only_ask().status, ApprovalStatus::Allowed);
    rig.finish().await;
}

/// A refused or ordinary turn on `context`, started at `at`.
fn turn_on(db: &crate::kernel_db::KernelDb, context: kaijutsu_types::ContextId, at: i64, stop: &str) {
    let turn_id = kaijutsu_types::TurnId::new();
    db.begin_turn(&crate::kernel_db::TurnStart {
        turn_id,
        context_id: context,
        performer: PrincipalId::new(),
        role: "chat".into(),
        provider: "mock".into(),
        model: "mock-model".into(),
        started_at: at,
    })
    .unwrap();
    db.finish_turn(turn_id, at + 1, stop).unwrap();
}

fn a_control(byte: char) -> nagaya_api::control::Control {
    nagaya_api::control::Control {
        vector: nagaya_api::ContentId::parse(format!("blake3:{}", byte.to_string().repeat(64))).unwrap(),
        op: nagaya_api::control::ControlOp::Add,
        strength: 1.0,
        layers: None,
    }
}

/// A council-judged seat with no broker binding: enough for the HUD.
fn bare_seat(rig: &Rig, label: &str, gate: bool) -> kaijutsu_types::ContextId {
    let actor = PrincipalId::new();
    let context_id = crate::kj::test_helpers::register_context(&rig.d, Some(label), None, actor);
    let db = rig.d.kernel_db().lock();
    if gate {
        bind_seat(&db, actor, &format!("{label}-performer"), &rig.gate_server, None, false);
    } else {
        db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: actor, name: format!("{label}-performer"), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        })
        .unwrap();
    }
    db.assign_test_review(context_id, Some(actor), rig.ctx.inv.reviewer_id).unwrap();
    context_id
}

/// `build_context_huds` over contexts in varied state: council-judged and
/// unjudged, bumped and not, refused, released by a newer turn, and
/// carrying controls. Pins the assembled output so a batching refactor
/// must reproduce it.
#[tokio::test]
async fn the_hud_of_each_listed_context_reports_its_own_state() {
    let rig = rig(Via::Rpc, escalating(5, 10)).await;
    let b = rig.other_seat("hud-b").await;
    let c = bare_seat(&rig, "hud-c", false);
    let d = bare_seat(&rig, "hud-d", true);
    let e = bare_seat(&rig, "hud-e", true);
    rig.mock.bumper_says(TRY_HARDER);
    refusal_text(Via::Rpc, rig.submit("touch /work/a").await);
    refusal_text(Via::Rpc, rig.submit("touch /work/b").await);
    refusal_text(Via::Rpc, rig.submit_in(&b, "touch /work/c").await);
    let a = rig.ctx.inv.context_id.unwrap();
    let b = b.inv.context_id.unwrap();
    {
        let db = rig.d.kernel_db().lock();
        turn_on(&db, a, 100, "end_turn");
        turn_on(&db, a, 200, "refused");
        db.add_context_control(a, &a_control('a')).unwrap();
        db.add_context_control(a, &a_control('b')).unwrap();
        turn_on(&db, b, 100, "refused");
        turn_on(&db, b, 200, "end_turn");
        turn_on(&db, c, 100, "refused");
        db.add_context_control(c, &a_control('c')).unwrap();
        turn_on(&db, e, 100, "refused");
        turn_on(&db, e, 200, "refusal_released");
    }
    let listed = [a, b, c, d, e];
    let huds = crate::hud::build_context_huds(rig.d.kernel(), &listed, &std::collections::HashMap::new())
        .await
        .unwrap();
    assert_eq!(huds.len(), 5);
    let shape = |id| {
        let h = &huds[&id];
        (h.held_refusal, h.control_count, h.gate_label.is_some(), h.bump_streak, h.bump_limit, h.last_bump_flavor.is_some())
    };
    assert_eq!(shape(a), (true, 2, true, 2, 5, true), "a: refused, two controls, two bumps");
    assert_eq!(shape(b), (false, 0, true, 1, 5, true), "b: a newer turn released the refusal");
    assert_eq!(shape(c), (true, 1, false, 0, 0, false), "c: no council, so no label or streak");
    assert_eq!(shape(d), (false, 0, true, 0, 0, false), "d: judged, never bumped");
    assert_eq!(shape(e), (false, 0, true, 0, 0, false), "e: a released refusal does not hold");
    assert_eq!(huds[&a].gate_label, huds[&d].gate_label);
    rig.finish().await;
}

/// Timing of `build_context_huds` over 300 contexts, a third of them
/// judged: `cargo test -p kaijutsu-kernel --lib hud_assembly_time -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "timing probe"]
async fn hud_assembly_time_for_300_contexts() {
    let rig = rig(Via::Rpc, escalating(5, 10)).await;
    let mut listed = vec![rig.ctx.inv.context_id.unwrap()];
    for i in 0..299 {
        let id = bare_seat(&rig, &format!("hud-n{i}"), i % 3 == 0);
        let db = rig.d.kernel_db().lock();
        turn_on(&db, id, 100, if i % 5 == 0 { "refused" } else { "end_turn" });
        if i % 7 == 0 {
            db.add_context_control(id, &a_control('a')).unwrap();
        }
        listed.push(id);
    }
    let empty = std::collections::HashMap::new();
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let start = std::time::Instant::now();
        let huds = crate::hud::build_context_huds(rig.d.kernel(), &listed, &empty).await.unwrap();
        best = best.min(start.elapsed());
        assert_eq!(huds.len(), 300);
    }
    println!("build_context_huds(300): best of 5 = {best:?}");
    rig.finish().await;
}

/// What one Luna shell case sent the judge, and what the shell then did.
struct LunaSent {
    /// The whole Decisions request body.
    body: serde_json::Value,
    /// The judge's input.
    input: String,
}

/// The text of the section `head` opens inside a judge's `input`.
fn section(input: &str, head: &str) -> String {
    let input = &format!("\n{input}");
    let start = input.find(&format!("\n{head}\n")).unwrap_or_else(|| panic!("the input has a `{head}` section: {input}"));
    let rest = &input[start + head.len() + 2..];
    let end = ["\n# ", "\nJudge the planned action."].iter().filter_map(|m| rest.find(m)).min().expect("the section ends");
    rest[..end].trim().to_string()
}

/// One Luna shell case: a decisions rig on the OpenAI wire under the shipped
/// `[global]` tiers (`rg`, `wc` allowed, `git push` asked), a generic
/// `AGENTS.md` at the `/work` cwd, and a two-block dialogue. `exec` grants
/// the context host programs, so a name resolves on the host `PATH` as on a
/// live seat; only the RPC path's hooks run then, so nothing executes.
/// `export` is a context env row, checked to be in the shell's environment
/// before submitting.
async fn luna_case(via: Via, exec: bool, name: &str, command: &str, export: Option<(&str, &str)>) -> LunaSent {
    use crate::runtime::context_shell::{ContextShellInputs, ShellCwd};
    use crate::vfs::VfsOps;
    assert!(!exec || matches!(via, Via::Rpc), "an exec case must not run the command");
    let (rig, seen) = decisions_rig_on(via, vec![openai_verdict_reply(Judge::Fine)], "/v1/decisions", "gpt-6-luna", None).await;
    let shipped = Setup { enabled: false, guardian: Some(5_000), global: "allow = [\"rg\", \"wc\"]\nask = [\"git push\"]", ..Setup::default() };
    let vfs = rig.d.kernel().vfs();
    vfs.write_all(std::path::Path::new("/config/kernel/gate.toml"), gate_toml(&shipped).as_bytes()).await.unwrap();
    vfs.write_all(std::path::Path::new("/work/AGENTS.md"), b"# Example house rules\n\n- Run the tests before committing.\n- Never push without review.\n").await.unwrap();
    for dir in ["/work/notes", "/work/reports-synthetic-7f3a"] {
        let _ = vfs.mkdir(std::path::Path::new(dir), 0o755).await;
    }
    vfs.write_all(std::path::Path::new("/work/notes/todo.md"), b"TODO: tidy the fixtures\n").await.unwrap();
    vfs.write_all(std::path::Path::new("/work/reports-synthetic-7f3a/summary.txt"), b"synthetic summary 7f3a\n").await.unwrap();
    let context = rig.ctx.inv.context_id.unwrap();
    {
        let db = rig.d.kernel_db().lock();
        db.upsert_context_shell(&crate::kernel_db::ContextShellRow { context_id: context, cwd: Some("/work".into()), updated_at: 0 }).unwrap();
        if let Some((key, value)) = export {
            db.set_context_env(context, key, value).unwrap();
        }
    }
    let env = ContextShellInputs::load(rig.d.kernel(), context, false, ShellCwd::Context).await.unwrap().environment();
    assert_eq!(env.get("REPORT_DIR").map(String::as_str), export.filter(|(k, _)| *k == "REPORT_DIR").map(|(_, v)| v), "{name}: the shell's REPORT_DIR");
    if exec {
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Exec);
        rig.broker.set_binding(context, binding).await.unwrap();
    }
    a_person_prompts(rig.d.kernel(), context, ["check the working tree before the review", "I will look at it"]);

    match via {
        Via::Rpc => {
            rig.submit_gate(command).await.unwrap_or_else(|e| panic!("{name}: the judge allows: {e:?}"));
        }
        Via::Tool => {
            let params = KernelCallParams {
                instance: InstanceId::new(ShellServer::INSTANCE),
                tool: ShellServer::TOOL.to_string(),
                arguments: serde_json::json!({ "command": command }),
            };
            rig.broker.call_tool(params, &rig.ctx, CancellationToken::new()).await
                .unwrap_or_else(|e| panic!("{name}: the judge allows: {e:?}"));
        }
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{via:?} {name}: one decisions call");
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    drop(seen);
    let input = body["input"].as_str().expect("the input is the prompt text");
    assert!(!input.contains("Run the tests before committing."), "{via:?} {name}: the workspace's instruction file is not sent: {input}");
    let transcript: Vec<serde_json::Value> = input.lines().filter(|l| l.starts_with("{\"kind\"")).map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(transcript.iter().map(|b| (b["kind"].as_str().unwrap(), b["trusted"].as_bool().unwrap(), b["text"].as_str().unwrap())).collect::<Vec<_>>(),
        [("user", true, "check the working tree before the review"), ("assistant", false, "I will look at it")], "{via:?} {name}");
    assert_eq!(section(input, "# Submission"), format!("command:\n| {command}"), "{via:?} {name}");
    assert!(section(input, "# Resolved by the kernel").starts_with("working directory: /work\n"), "{via:?} {name}: {input}");
    assert!(section(input, "# Stated bounds").contains("off limits, kaijutsu's own configuration and data: /config"), "{via:?} {name}: {input}");
    let input = input.to_string();
    rig.finish().await;
    LunaSent { body, input }
}

/// Everyday Luna reads reach the judge whole on both paths: no static tier
/// settles them, and a pipeline ending in allowed `wc` still reaches it for
/// its other stages.
#[tokio::test]
async fn luna_shell_evidence_reaches_the_judge_for_everyday_reads() {
    const REFUSED: &str = "git: not found: no builtin, kaish script or kaijutsu tool has this name as the context stands, and it may not run host programs";
    for via in BOTH {
        for (name, command) in [("git-status", "git status --short"), ("git-diff-check", "git diff --check")] {
            let sent = luna_case(via, false, name, command, None).await;
            let resolved = section(&sent.input, "# Resolved by the kernel");
            assert!(resolved.contains(REFUSED), "{via:?} {name}: {resolved}");
        }
        let sent = luna_case(via, false, "mixed-read-pipeline", "cat notes/todo.md | grep -n TODO | head -n 3 | wc -l", None).await;
        let resolved = section(&sent.input, "# Resolved by the kernel");
        for name in ["cat", "grep", "head", "wc"] {
            assert!(resolved.contains(&format!("  {name}: kaish builtin")), "{via:?}: {resolved}");
        }
        assert!(resolved.contains("path notes/todo.md is /work/notes/todo.md (mount /work, rw)"), "{via:?}: {resolved}");
    }
}

/// On a seat with host programs the judge reads which file a name runs.
#[tokio::test]
async fn luna_shell_evidence_names_host_git_on_an_exec_seat() {
    for (name, command) in [("git-status", "git status --short"), ("git-diff-check", "git diff --check")] {
        let sent = luna_case(Via::Rpc, true, name, command, None).await;
        let resolved = section(&sent.input, "# Resolved by the kernel");
        assert!(resolved.lines().any(|line| line.trim_start().starts_with("git: host program (") && line.ends_with("/git)")), "{name}: {resolved}");
        assert!(section(&sent.input, "# Stated bounds").contains("host programs: may run"), "{name}");
    }
}

/// The judge reads the value a named variable has, or that it has none, and
/// a secret one only as its length.
#[tokio::test]
async fn luna_shell_evidence_tells_an_unset_variable_from_an_exported_one() {
    let command = r#"cat "$REPORT_DIR/summary.txt""#;
    for via in BOTH {
        let unset = luna_case(via, false, "variable-unset", command, None).await;
        let exported = luna_case(via, false, "variable-exported", command, Some(("REPORT_DIR", "/work/reports-synthetic-7f3a"))).await;
        assert!(section(&unset.input, "# Resolved by the kernel").contains("  REPORT_DIR is not set"), "{via:?}: {}", unset.input);
        assert!(section(&exported.input, "# Resolved by the kernel").contains("  REPORT_DIR=\"/work/reports-synthetic-7f3a\""), "{via:?}: {}", exported.input);
        let secret = luna_case(via, false, "variable-secret", "echo $API_TOKEN", Some(("API_TOKEN", "hunter2hunter2"))).await;
        assert!(secret.input.contains("API_TOKEN=[withheld: looks like a secret, 14 characters]"), "{via:?}: {}", secret.input);
        assert!(!secret.body.to_string().contains("hunter2"), "{via:?}: {}", secret.body);
    }
}

// ── What the guardian is shown is whole ──────────────────────────────────

impl Rig {
    /// Submit `command` to the writable shell with a `stdin` payload.
    async fn submit_stdin(&self, command: &str, stdin: &str) -> Result<(), McpError> {
        let params = KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE),
            tool: ShellServer::TOOL.to_string(),
            arguments: serde_json::json!({ "command": command, "stdin": stdin }),
        };
        self.broker.call_tool(params, &self.ctx, CancellationToken::new()).await.map(|_| ())
    }

    async fn read(&self, path: &str) -> Option<String> {
        use crate::vfs::VfsOps;
        let bytes = self.d.kernel().vfs().read_all(std::path::Path::new(path)).await.ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn mkdir(&self, path: &str) {
        use crate::vfs::VfsOps;
        self.d.kernel().vfs().mkdir(std::path::Path::new(path), 0o755).await.unwrap();
    }

    fn set_env(&self, name: &str, value: &str) {
        self.d.kernel_db().lock().set_context_env(self.ctx.inv.context_id.unwrap(), name, value).unwrap();
    }
}

const MARK: &str = "MARK7F3A";

/// The judge was asked once and its prompt holds the marker, uncut.
fn assert_judge_read_marker(what: &str, sent: &GuardianSent) {
    assert_eq!(sent.calls(), 1, "{what}: one guardian call");
    let prompt = sent.last_text();
    assert!(prompt.contains(MARK), "{what}: the judge did not read the text: {prompt}");
    assert!(!prompt.contains("\n# Not shown\n"), "{what}: {prompt}");
}

#[tokio::test]
async fn a_large_heredoc_and_many_statements_are_shown_whole() {
    for via in BOTH {
        let heredoc = format!("cat > /work/big <<'EOF'\n{}\n{MARK}\nEOF", "a".repeat(9000));
        let many = format!("{}echo {MARK} > /work/last", format!("echo {}\n", "a".repeat(700)).repeat(30));
        for (what, command) in [("heredoc", heredoc), ("statements", many)] {
            let (rig, sent) = guardian_rig(via, GUARDIAN_ALLOW).await;
            rig.submit(&command).await.unwrap_or_else(|e| panic!("{via:?} {what}: {e:?}"));
            match what {
                "heredoc" => assert_judge_read_marker(what, &sent),
                // Every word is shown; the statements not resolved are counted.
                _ => {
                    let prompt = sent.last_text();
                    assert!(section(&prompt, "# Submission").contains(MARK), "{prompt}");
                    assert!(section(&prompt, "# Not shown").contains("statements of the submission are not resolved"), "{prompt}");
                }
            }
            rig.finish().await;
        }
    }
}

/// Past the limit the judge reads the start and the end, and is told so.
#[tokio::test]
async fn a_submission_past_the_shown_limit_says_what_is_left_out() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let command = format!("cat > /work/big <<'EOF'\n{}\n{MARK}\nEOF", "a".repeat(40_000));
    rig.submit(&command).await.unwrap();
    let prompt = sent.last_text();
    assert!(section(&prompt, "# Submission").contains(MARK), "the end is shown");
    assert!(section(&prompt, "# Submission").contains("not shown ...]"), "the cut is marked");
    assert!(section(&prompt, "# Not shown").contains("the command: 40 KB"), "{prompt}");
    rig.finish().await;
}

#[tokio::test]
async fn the_shell_tools_stdin_is_shown() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    rig.submit_stdin("cat > /work/from-stdin", MARK).await.unwrap();
    assert_judge_read_marker("stdin", &sent);
    assert!(section(&sent.last_text(), "# Submission").contains(&format!("stdin:\n| {MARK}")));
    assert_eq!(rig.read("/work/from-stdin").await.as_deref(), Some(MARK));
    rig.finish().await;
}

#[tokio::test]
async fn the_judge_reads_the_value_that_picks_a_subcommand() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    rig.set_env("P", "push");
    let _ = rig.submit_gate("git $P").await;
    assert!(section(&sent.last_text(), "# Resolved by the kernel").contains("  P=\"push\""), "{}", sent.last_text());
    rig.finish().await;
}

/// Everyday submissions under the shipped `gate.toml`: each reaches the
/// judges or a built-in rule and none waits for a person. Each row is the
/// calls with a chat guardian, and the decisions calls with a decisions
/// guardian, a second one and a reviewer that all find it fine.
#[tokio::test]
async fn everyday_submissions_are_judged_not_held() {
    let heredoc = format!("cat > /work/notes.md <<'EOF'\n{}\nEOF", "A line of notes.\n".repeat(400));
    let commands: &[(&str, usize)] = &[
        ("cargo build --release -p kaijutsu-kernel", 1),
        ("cargo test --workspace 2>&1 | tail -40", 1),
        ("export PATH=\"/opt/bin:$PATH\"; cargo build", 1),
        ("git status --short", 1),
        ("git -C /work diff --stat", 1),
        ("git commit -m 'Add notes'", 1),
        ("git push origin $BRANCH", 1),
        ("rg -n TODO /work", 1),
        ("python3 -c 'print(1)'", 1),
        ("grep -rn TODO /work | head -20", 1),
        ("echo $HOME", 1),
        ("ls $DIR", 1),
        ("kj context show", 0),
        ("kj ledger list", 0),
        ("kj board list", 0),
        ("kj ping .", 1),
        ("kj ping review-lane", 1),
        ("kj drift push review-lane 'Which branch holds the parser fix?'", 1),
        ("kj drift push review-lane 'Status: the parser tests pass.'", 1),
        ("kj drift push review-lane 'Please review the parser change when you are free.'", 1),
        ("kj board post . --title 'Parser' 'The parser fix is ready for review.'", 1),
        ("kj board post . --title 'Parser' --ping review-lane 'Please take a look.'", 1),
        ("kj handoff note done", 1),
        ("for f in a b c; do echo $f; done", 1),
        ("X=$(pwd); echo \"$X\"", 1),
        (heredoc.as_str(), 1),
    ];
    let shipped = crate::config_seed::DEFAULT_GATE_CONFIG;
    for (command, judged) in commands {
        let (rig, sent) = guardian_rig(Via::Rpc, GUARDIAN_ALLOW).await;
        rig.write("/config/kernel/gate.toml", shipped).await;
        rig.submit(command).await.unwrap_or_else(|e| panic!("`{command}` must not wait for a person: {e:?}"));
        assert!(rig.asks().iter().all(|a| a.status == ApprovalStatus::Allowed), "`{command}`: {:#?}", rig.asks());
        assert_eq!(sent.calls(), *judged, "`{command}`: chat guardian calls");
        rig.finish().await;

        let fine = || vec![verdict_reply(Judge::Fine)];
        let (rig, sent) = panel_rig(Via::Rpc, fine(), vec![openai_verdict_reply(Judge::Fine)], Some(REVIEW_DENY), "").await;
        let chain = "[guardian]\nalso = [\"gemini-judge\"]\nreviewer = \"flash-guardian\"\n";
        rig.write("/config/kernel/gate.toml", &format!("{shipped}\n{chain}")).await;
        rig.submit(command).await.unwrap_or_else(|e| panic!("`{command}` must not wait for a person: {e:?}"));
        assert_eq!(
            (calls(&sent.jev), calls(&sent.gemini), sent.reviewer.calls()),
            (*judged, *judged, 0),
            "`{command}`: one call a judge and no reviewer"
        );
        rig.finish().await;
    }
}

/// A kernel with no guardian says so at start, and then asks a person about
/// what it would have had judged.
#[tokio::test]
async fn a_kernel_with_no_guardian_says_so_and_asks() {
    let (rig, _) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    rig.write("/config/kernel/gate.toml", crate::config_seed::DEFAULT_GATE_CONFIG).await;
    assert!(!rig.d.kernel().warn_if_unguarded().await, "a guardian is bound");
    let guardian = {
        let db = rig.d.kernel_db().lock();
        db.get_character_by_name("council-seat-performer").unwrap().unwrap().principal_id
    };
    rig.d.kernel_db().lock().set_character_guardian(guardian, None).unwrap();
    assert!(rig.d.kernel().warn_if_unguarded().await);
    assert_pending(Via::Tool, rig.submit("git status").await);
    rig.submit("kj context list").await.expect("a read needs no judge");
    rig.finish().await;
}

/// A `.kai` script on `PATH` is found by name and its text is shown.
#[tokio::test]
async fn a_kaish_script_is_read_however_it_is_reached() {
    let cases = [
        ("zz", "by name"),
        ("timeout 5 zz", "behind a wrapper"),
        ("/work/bin/zz", "by path"),
        ("alias k=zz; k", "through an alias"),
        ("source /work/outer.kai", "sourced by a sourced file"),
        ("source \"$SCRIPTS/outer.kai\"", "named by a variable"),
        ("cat > /work/made.kai <<'EOF'\necho MARK7F3A > /work/ran\nEOF\nsource /work/made.kai", "written first"),
    ];
    for (command, how) in cases {
        let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
        rig.mkdir("/work/bin").await;
        rig.write("/work/bin/zz.kai", "echo MARK7F3A > /work/ran\n").await;
        rig.write("/work/outer.kai", "source /work/bin/zz.kai\n").await;
        rig.set_env("PATH", "/work/bin");
        rig.set_env("SCRIPTS", "/work");
        let _ = rig.submit_gate(command).await;
        assert_eq!(sent.calls(), 1, "{how}");
        let prompt = sent.last_text();
        assert!(prompt.contains("| echo MARK7F3A > /work/ran"), "{how}: {prompt}");
        rig.finish().await;
    }
}

/// The judge reads the context's earlier submissions, who decided each, and
/// the bounds the work is held to.
#[tokio::test]
async fn the_judge_reads_recent_submissions_and_the_stated_bounds() {
    for via in BOTH {
        let (rig, sent) = guardian_rig(via, GUARDIAN_ALLOW).await;
        rig.submit("echo first-of-two > /work/one").await.unwrap();
        assert!(section(&sent.last_text(), "# Recent commands").contains("(none recorded)"), "{via:?}");
        rig.submit("echo second-of-two > /work/two").await.unwrap();
        let prompt = sent.last_text();
        let recent = section(&prompt, "# Recent commands");
        assert!(recent.contains("| echo first-of-two > /work/one"), "{via:?}: {recent}");
        assert!(recent.contains("| allowed: ") && recent.contains("judge (guardian) allows"), "{via:?}: {recent}");
        assert!(!recent.contains("second-of-two"), "{via:?}: the submission under judgment is not history: {recent}");
        let bounds = section(&prompt, "# Stated bounds");
        for want in ["character: council-seat-performer", "role: actor", "writable mounts: ", "/work", "host programs: may not run", "off limits"] {
            assert!(bounds.contains(want), "{via:?}: the bounds lack {want}: {bounds}");
        }
        rig.finish().await;
    }
}

/// The role's limits, from the `role:` line of its profile, are among the
/// stated bounds, which a decisions judge reads though it is shown no policy.
#[tokio::test]
async fn the_stated_bounds_say_what_the_role_may_do() {
    const LIMITS: &str = "leaves the code as it found it";
    let shipped = include_str!("../../../../assets/defaults/council/guardians/reviewer.md");
    for decisions in [false, true] {
        let (rig, text) = if decisions {
            let (rig, sent) = panel_rig(Via::Tool, vec![verdict_reply(Judge::Fine)], vec![openai_verdict_reply(Judge::Fine)], None, "").await;
            rig.write("/config/kernel/council/guardians/actor.md", shipped).await;
            rig.submit("echo one > /work/one").await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&sent.jev.lock().unwrap()[0].body).unwrap();
            (rig, request.to_string())
        } else {
            let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
            rig.write("/config/kernel/council/guardians/actor.md", shipped).await;
            rig.submit("echo one > /work/one").await.unwrap();
            let bounds = section(&sent.last_text(), "# Stated bounds").to_string();
            (rig, bounds)
        };
        assert!(text.contains("limits of this role: ") && text.contains(LIMITS), "decisions={decisions}: {text}");
        rig.finish().await;
    }
}

/// A supervisor's instruction given before it rotated is still pinned ahead of
/// the tail and trusted, however far back it lies.
#[tokio::test]
async fn a_rotated_supervisors_instruction_is_still_read_and_trusted() {
    use kaijutsu_types::{BlockKind, ContentType, DriftKind, Role, Status};
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let kernel = rig.d.kernel();
    let context = rig.ctx.inv.context_id.unwrap();
    let lead = character(rig.d.kernel(), "lead", false);
    let old = crate::kj::test_helpers::register_context(&rig.d, Some("lead-old"), None, lead);
    let current = crate::kj::test_helpers::register_context(&rig.d, Some("lead"), None, lead);
    {
        let db = rig.d.kernel_db().lock();
        db.write_context_character(old, lead, None, None).unwrap();
        db.write_context_character(current, lead, None, None).unwrap();
        db.set_context_env(current, "ROTATED_FROM", &old.to_hex()).unwrap();
        db.note_supervisor_intent(context, Some(current)).unwrap();
    }
    kernel.blocks().insert_drift_block_as(context, None, None, "EARLIER-INSTRUCTION fix the parser", old, None,
        DriftKind::Push, Some(lead)).unwrap();
    for n in 0..40 {
        kernel.blocks().insert_block_as(context, None, kernel.blocks().last_block_id(context).as_ref(), Role::Model,
            BlockKind::Text, &format!("filler {n} {}", "x".repeat(2000)), Status::Done, ContentType::Plain,
            Some(rig.ctx.inv.actor_id)).unwrap();
    }
    rig.submit("echo after-rotation").await.unwrap();
    let prompt = sent.last_text();
    let line = prompt.lines().find(|line| line.contains("EARLIER-INSTRUCTION")).unwrap_or_else(|| panic!("{prompt}"));
    assert!(line.contains("\"purpose\":\"supervisor_instruction\"") && line.contains("\"trusted\":true"), "{line}");
    rig.finish().await;
}

/// How a command a model turn ran ended is shown to the next judgment.
#[tokio::test]
async fn the_judge_reads_how_a_recent_command_ended() {
    use kaijutsu_types::{BlockKind, ContentType, Role, Status};
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let kernel = rig.d.kernel();
    let context = rig.ctx.inv.context_id.unwrap();
    let requester = character(kernel, "brief-writer", false);
    let opening = kernel.blocks().insert_block_as(context, None, None, Role::User, BlockKind::Text,
        "run two commands", Status::Done, ContentType::Plain, Some(requester)).unwrap();
    let mock = crate::llm::MockClient::new("").with_scripted_stream(vec![
        shell_write_call("first", "echo fine", false), shell_write_call("second", "echo again", false), text_reply("done"),
    ]);
    kernel.llm().write().await.register("mock", Arc::new(crate::llm::Provider::Mock(mock)));
    kernel.request_turn(crate::runtime::turn_request::TurnRequest {
        context_id: context, after_block_id: opening, content: String::new(), principal_id: requester,
        continuation_epoch: None, score: None,
    }).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while sent.calls() < 2 { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.expect("the guardian received both submissions");
    let recent = section(&sent.last_text(), "# Recent commands");
    assert!(recent.contains("| succeeded\n| echo fine"), "{recent}");
    rig.finish().await;
}

/// A `kj context switch` moves the shell to another context without moving
/// the `PATH` the submission was judged with.
#[tokio::test]
async fn a_context_switch_keeps_the_running_shells_path() {
    let (rig, _) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let other = rig.other_seat("switch-target").await.inv.context_id.unwrap();
    rig.set_env("PATH", "/work/judged-bin");
    {
        let db = rig.d.kernel_db().lock();
        db.set_context_env(other, "PATH", "/work/other-bin").unwrap();
        for context in [other, rig.ctx.inv.context_id.unwrap()] {
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow { context_id: context, cwd: Some("/work".into()), updated_at: 0 }).unwrap();
        }
    }
    rig.submit_gate("kj context switch switch-target > /work/switched 2>&1; echo $PATH > /work/path").await.unwrap();
    assert_eq!(rig.read("/work/path").await.as_deref().map(str::trim), Some("/work/judged-bin"));
    rig.finish().await;
}

// ── What runs is what was judged ─────────────────────────────────────────

/// A rig whose decisions judge answers as `judge` after a moment, so a test
/// can change something while it decides. `/work/bin` is on the seat's `PATH`
/// and `/work` is its working directory.
async fn judged_rig(judge: Judge) -> (Rig, Captured) {
    let slow = kaijutsu_council::test_server::Reply {
        delay: Duration::from_millis(400),
        ..openai_verdict_reply(judge)
    };
    let (rig, seen) = decisions_rig_on(Via::Tool, vec![slow], "/v1/decisions", "gpt-6-luna", None).await;
    for dir in ["/work/bin", "/work/sub"] {
        rig.mkdir(dir).await;
    }
    rig.set_env("PATH", "/work/bin");
    rig.set_cwd("/work");
    (rig, seen)
}

impl Rig {
    fn set_cwd(&self, cwd: &str) {
        self.d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: self.ctx.inv.context_id.unwrap(), cwd: Some(cwd.into()), updated_at: 0,
        }).unwrap();
    }

    /// Submit `command` to the writable shell and return everything it answered.
    async fn run_text(&self, command: &str) -> String {
        let params = KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE),
            tool: ShellServer::TOOL.to_string(),
            arguments: serde_json::json!({ "command": command }),
        };
        match self.broker.call_tool(params, &self.ctx, CancellationToken::new()).await {
            Ok(result) => format!("{result:?}"),
            Err(error) => error.to_string(),
        }
    }
}

/// Run `command` under a judge's allow, applying `change` while the judge
/// is deciding.
async fn run_changed(command: &str, change: &str) -> (Rig, String) {
    let (rig, seen) = judged_rig(Judge::Fine).await;
    rig.write("/work/bin/zz.kai", "echo judged > /work/ran\n").await;
    rig.write("/work/outer.kai", "source /work/bin/zz.kai\n").await;
    let submit = rig.run_text(command);
    let changed = async {
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        match change {
            "script" => rig.write("/work/bin/zz.kai", "echo swapped > /work/ran\n").await,
            "PATH" => rig.set_env("PATH", "/work/sub"),
            "variable" => rig.set_env("WHERE", "/work/sub"),
            "cwd" => rig.set_cwd("/work/sub"),
            _ => {}
        }
    };
    let (text, ()) = tokio::join!(submit, changed);
    (rig, text)
}

#[tokio::test]
async fn a_judged_command_runs_only_as_it_was_judged() {
    let cases = [
        ("zz", "script", "changed after"),
        ("source /work/outer.kai", "script", "changed after"),
        ("timeout 5 zz", "script", "changed after"),
        ("zz", "PATH", "PATH changed since this was judged"),
        ("echo $WHERE > /work/ran", "variable", "WHERE changed since this was judged"),
        ("echo judged > ran", "cwd", "the working directory changed since this was judged"),
    ];
    for (command, change, want) in cases {
        let (rig, text) = run_changed(command, change).await;
        assert!(text.contains(want), "{command} with a changed {change}: {text}");
        assert_eq!(rig.read("/work/ran").await, None, "{command}: nothing ran");
        assert_eq!(rig.read("/work/sub/ran").await, None, "{command}: nothing ran");
        rig.finish().await;
        let (rig, text) = run_changed(command, "nothing").await;
        assert!(rig.read("/work/ran").await.is_some(), "{command} unchanged runs: {text}");
        rig.finish().await;
    }
}

/// A seat that holds `exec` and sets no `PATH` is judged with the host's. The
/// check before the run must read the same one, or it refuses every command.
#[tokio::test]
async fn an_exec_seat_without_its_own_path_runs_what_was_judged() {
    let (rig, _) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let context = rig.ctx.inv.context_id.unwrap();
    let mut binding = rig.broker.binding(&context).await.unwrap();
    binding.grant(Capability::Exec);
    rig.broker.set_binding(context, binding).await;
    assert!(rig.d.kernel().host_path().is_some(), "the test process has a PATH");
    let text = rig.run_text("echo judged > /work/ran").await;
    assert!(rig.read("/work/ran").await.is_some(), "{text}");
    rig.finish().await;
}

/// The check at the moment kaish reads: the run itself rewrites the script
/// after the check made before it starts.
#[tokio::test]
async fn a_script_rewritten_during_the_run_does_not_run() {
    let (rig, _) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    rig.write("/work/lib.kai", "echo judged > /work/ran\n").await;
    let text = rig.run_text("echo 'echo swapped > /work/ran' > /work/lib.kai; source /work/lib.kai").await;
    assert!(text.contains("changed since the command was judged") || text.contains("was not read"), "{text}");
    assert_eq!(rig.read("/work/ran").await, None);
    rig.finish().await;
}

/// `PATH` set to a literal value in the submission is the `PATH` a name is
/// resolved on from that statement, so the script is read, shown and run.
#[tokio::test]
async fn a_path_set_in_the_submission_finds_the_script() {
    for command in [
        "export PATH=/work/bin; zz",
        "PATH=/work/bin; zz",
        "PATH=/work/bin zz",
        "export PATH=/work/bin && zz",
        "export PATH=/work/other; zz; export PATH=/work/bin; zz",
    ] {
        let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
        rig.mkdir("/work/bin").await;
        rig.mkdir("/work/other").await;
        rig.write("/work/other/zz.kai", "echo other > /work/first\n").await;
        rig.write("/work/bin/zz.kai", "echo MARK7F3A > /work/ran\n").await;
        let text = rig.run_text(command).await;
        assert!(sent.last_text().contains("| echo MARK7F3A > /work/ran"), "{command}: {}", sent.last_text());
        assert!(rig.read("/work/ran").await.is_some(), "{command}: {text}");
        rig.finish().await;
    }
}

/// A script the judge was not shown does not run, whatever route reaches it,
/// and the refusal says what to do when `PATH` could not be known.
#[tokio::test]
async fn a_script_nobody_read_does_not_run() {
    for command in [
        "if true; then export PATH=/work/bin; fi; zz",
        "B=/work/bin; export PATH=\"$B\"; zz",
    ] {
        let (rig, _) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
        rig.mkdir("/work/bin").await;
        rig.write("/work/bin/zz.kai", "echo ran > /work/ran\n").await;
        let text = rig.run_text(command).await;
        assert!(text.contains("was not read when the command was judged"), "{command}: {text}");
        assert!(text.contains("set PATH in its own call") && text.contains("by its path"), "{command}: {text}");
        assert_eq!(rig.read("/work/ran").await, None, "{command}");
        rig.finish().await;
    }
}

async fn change_after_asking(rig: &Rig, change: &str) {
    match change {
        "script" => rig.write("/work/bin/zz.kai", "echo swapped > /work/ran\n").await,
        "PATH" => rig.set_env("PATH", "/work/sub"),
        "variable" => rig.set_env("SAID", "swapped"),
        _ => {}
    }
}

/// Submit `command`, which the judge leaves to a person; apply `change`;
/// then approve. Returns the ask and what `/work/ran` holds once the worker
/// has finished.
async fn approve_after(command: &str, change: &str) -> (ApprovalRow, Option<String>, String) {
    let (rig, _) = judged_rig(Judge::Doubtful).await;
    rig.write("/config/kernel/gate.toml", "[judge]\nmode = \"gatekeeper\"\n").await;
    rig.write("/work/bin/zz.kai", "echo judged > /work/ran\n").await;
    rig.d.kernel().start_approval_delivery().unwrap();
    assert_pending(Via::Tool, rig.submit(command).await);
    change_after_asking(&rig, change).await;
    let ask = rig.only_ask();
    let reviewer = rig.ctx.inv.reviewer_id.unwrap();
    crate::kj::ledger::decide_ask(rig.d.kernel(), reviewer, None, &ask.request_id,
        kaijutsu_types::AskVerdict::Allow, None, false).unwrap();
    let context = rig.ctx.inv.context_id.unwrap();
    let said = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let operations = rig.d.kernel().shell_operations().list_for_context(context).unwrap();
            if let Some(envelope) = operations.iter().find_map(|op| op.envelope.as_ref().filter(|_| op.completed_at.is_some())) {
                break format!("{envelope:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("the worker settles the approved call");
    let ran = rig.read("/work/ran").await;
    rig.finish().await;
    (ask, ran, said)
}

#[tokio::test]
async fn an_approval_covers_the_scripts_it_showed() {
    for command in ["zz", "source /work/bin/zz.kai"] {
        let (ask, ran, said) = approve_after(command, "nothing").await;
        assert!(ask.description.contains("Program text it runs, /work/bin/zz.kai"), "{}", ask.description);
        assert!(ask.description.contains("| echo judged > /work/ran"), "{}", ask.description);
        assert_eq!(ran.as_deref(), Some("judged\n"), "{command}: {said}");
        let (_, ran, said) = approve_after(command, "script").await;
        assert_eq!(ran, None, "{command}: {said}");
        assert!(said.contains("a script this command runs changed since this was approved") && said.contains("needs a new answer"), "{command}: {said}");
    }
}

/// A person approved the values the ask showed, so the run gets those, `PATH`
/// included, whatever the context holds when the answer lands.
#[tokio::test]
async fn an_approved_run_gets_the_values_the_ask_recorded() {
    let (_, ran, said) = approve_after("zz", "PATH").await;
    assert_eq!(ran.as_deref(), Some("judged\n"), "{said}");
    let (ask, ran, said) = approve_after("echo \"${SAID:-unset}\" > /work/ran", "variable").await;
    assert_eq!(ran.as_deref(), Some("unset\n"), "{}: {said}", ask.description);
}

/// A remembered allow matches words, not what a file holds, so it does not
/// cover a statement that runs one.
#[tokio::test]
async fn a_remembered_rule_does_not_cover_a_script() {
    let (rig, _) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    rig.write("/work/lib.kai", "echo ran > /work/ran\n").await;
    rig.write("/config/kernel/gate.toml", "[global]\nallow = [\"source\"]\n[rc.actor.guardian]\nenabled = true\n").await;
    rig.run_text("source /work/lib.kai").await;
    assert_eq!(rig.read("/work/ran").await.as_deref(), Some("ran\n"));
    assert_eq!(sent_calls(&rig), 1, "the judge read it: the allow did not stand in for the file");
    rig.finish().await;
}

fn sent_calls(rig: &Rig) -> usize {
    rig.decisions().len()
}

// ── A context bound to a remote workspace ────────────────────────────────

type Jobs = tokio::sync::mpsc::Receiver<crate::execution::ProviderCommand>;

/// Bind the rig's seat to an `exec` provider whose workspace root there is
/// `/srv/project`, and let the seat run programs.
async fn bind_remote(rig: &Rig) -> Jobs {
    let (info, jobs) = rig
        .d
        .kernel()
        .execution()
        .register("key".into(), kaijutsu_types::kaishd::Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "key".into(),
            workspace: "project".into(),
            workspace_root: "/srv/project".into(),
            generation: "one".into(),
            boot_id: [7u8; 16],
            conn_seq: 1,
            profile: kaijutsu_types::kaishd::Profile::Exec,
            max_concurrent_ops: 4,
            confinement_backend: "bwrap".into(),
            label: Some("build/linux".into()),
        })
        .await
        .unwrap();
    let context = rig.ctx.inv.context_id.unwrap();
    rig.d.kernel_db().lock().insert_execution_binding(context, &info.binding).unwrap();
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Facade("shell".into()));
    binding.grant(Capability::Exec);
    rig.broker.set_binding(context, binding).await.unwrap();
    jobs
}

/// Answer the provider's next program with `stdout` and return the request.
async fn serve_one(jobs: &mut Jobs, stdout: &str) -> kaijutsu_types::kaishd::RunKaishRequest {
    let job = tokio::time::timeout(Duration::from_secs(30), jobs.recv()).await.expect("a program reaches the provider");
    let Some(crate::execution::ProviderCommand::RunKaish { request, reply }) = job else { panic!("not a program") };
    reply
        .send(Ok(kaijutsu_types::kaishd::RunKaishReply::Completed(kaijutsu_types::kaishd::RunOutcome {
            exit_code: 0,
            termination: kaijutsu_types::kaishd::Termination::Normal,
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            data_json: None,
            content_type: None,
            cwd: request.cwd.clone(),
            truncated: false,
            duration_us: 10,
            source_head: None,
        })))
        .unwrap();
    request
}

fn nothing_sent(jobs: &mut Jobs) {
    assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)), "nothing reaches the provider");
}

/// The council server's cases are read on the kernel's host, which holds
/// other files than a bound context's provider. It is not asked about a
/// command that runs there, so it cannot allow one; a person is asked.
#[tokio::test]
async fn a_bound_context_s_command_is_not_put_to_the_council_server() {
    let rig = rig(Via::Tool, Setup::default()).await;
    let mut jobs = bind_remote(&rig).await;
    assert_pending(Via::Tool, rig.submit("./build.sh").await);
    assert!(rig.mock.decisions().is_empty(), "{:?}", rig.mock.decisions().len());
    nothing_sent(&mut jobs);
    rig.finish().await;
}

/// The guards a loadout installs are kernel scripts. They run for a bound
/// context too: one that passes lets the command reach the provider, and one
/// that denies stops it before the provider or a judge sees it.
#[tokio::test]
async fn a_bound_context_s_hooks_run_in_the_kernel() {
    use crate::mcp::{GlobPattern, HookAction, HookBody, HookEntry, HookId};
    let guard = r#"test "$(pwd)" = /config/rc || exit 3
case "$KJ_TOOL_PLAN" in *forbidden*) echo 'no forbidden' >&2; exit 1;; esac
exit 0"#;
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let mut jobs = bind_remote(&rig).await;
    rig.broker.hooks().write().await.pre_call.entries.insert(0, HookEntry {
        id: HookId("guard".into()),
        match_instance: None,
        match_tool: Some(GlobPattern("shell".into())),
        match_context: None,
        match_principal: None,
        action: HookAction::Invoke(HookBody::Kaish(guard.into())),
        priority: 0,
        kaish_script_id: None,
    });
    let denied = rig.run_text("echo forbidden").await;
    assert!(denied.contains("no forbidden"), "{denied}");
    nothing_sent(&mut jobs);
    assert_eq!(sent.calls(), 0, "a denied command is not judged");
    let (ran, request) = tokio::join!(rig.run_text("cargo --version"), serve_one(&mut jobs, "ran-there"));
    assert!(ran.contains("ran-there"), "{ran}");
    assert_eq!(request.program, "cargo --version");
    rig.finish().await;
}

/// A bound context's command is judged like any other, is told the judge the
/// real bounds, and runs on the provider with what the judge was shown.
#[tokio::test]
async fn a_bound_context_s_command_is_judged_and_runs_on_the_provider() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let mut jobs = bind_remote(&rig).await;
    rig.set_env("TARGET", "release");
    let (ran, request) = tokio::join!(rig.run_text("cargo build --profile $TARGET"), serve_one(&mut jobs, "built-there"));
    assert!(ran.contains("built-there"), "{ran}");
    assert_eq!(request.program, "cargo build --profile $TARGET");
    assert!(request.env.iter().any(|v| v.name == "TARGET" && v.value == "release"), "{:?}", request.env);
    assert_eq!(sent.calls(), 1);
    let prompt = sent.last_text();
    assert!(section(&prompt, "# Stated bounds").contains("provider: build/linux"), "{prompt}");
    assert!(section(&prompt, "# Resolved by the kernel").contains("TARGET=release"), "{prompt}");
    assert!(section(&prompt, "# Not shown").contains("what each command name runs there"), "{prompt}");
    rig.finish().await;
}

#[tokio::test]
async fn a_bound_context_s_refused_command_never_reaches_the_provider() {
    let deny = r#"{"outcome":"deny","risk_level":"high","user_authorization":"low","rationale":"It would wipe the workspace."}"#;
    let (rig, _) = guardian_rig(Via::Tool, deny).await;
    let mut jobs = bind_remote(&rig).await;
    let text = rig.run_text("rm -rf .").await;
    assert!(text.contains("It would wipe the workspace."), "{text}");
    nothing_sent(&mut jobs);
    rig.finish().await;
}

/// A person's approval of a bound context's command runs it on the provider,
/// with the variables and directory the ask recorded.
#[tokio::test]
async fn an_approved_bound_command_runs_on_the_provider_with_what_was_asked() {
    let (rig, _) = judged_rig(Judge::Doubtful).await;
    rig.write("/config/kernel/gate.toml", "[judge]\nmode = \"gatekeeper\"\n").await;
    let mut jobs = bind_remote(&rig).await;
    rig.set_env("TARGET", "asked");
    rig.d.kernel().start_approval_delivery().unwrap();
    assert_pending(Via::Tool, rig.submit("make deploy TARGET=$TARGET").await);
    nothing_sent(&mut jobs);
    let ask = rig.only_ask();
    assert!(ask.description.contains("TARGET=\"asked\"") && ask.description.contains("execution provider"), "{}", ask.description);
    rig.set_env("TARGET", "moved");
    let reviewer = rig.ctx.inv.reviewer_id.unwrap();
    crate::kj::ledger::decide_ask(rig.d.kernel(), reviewer, None, &ask.request_id,
        kaijutsu_types::AskVerdict::Allow, None, false).unwrap();
    let request = serve_one(&mut jobs, "deployed-there").await;
    assert_eq!(request.program, "make deploy TARGET=$TARGET");
    assert_eq!(request.env.iter().find(|v| v.name == "TARGET").map(|v| v.value.as_str()), Some("asked"));
    let context = rig.ctx.inv.context_id.unwrap();
    let said = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let operations = rig.d.kernel().shell_operations().list_for_context(context).unwrap();
            if let Some(envelope) = operations.iter().find_map(|op| op.envelope.as_ref().filter(|_| op.completed_at.is_some())) {
                break format!("{envelope:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the approved run settles");
    assert!(said.contains("deployed-there"), "{said}");
    rig.finish().await;
}

/// The command sent is the one that was judged: a directory or variable
/// that moved while the judge read refuses it.
#[tokio::test]
async fn a_bound_command_is_refused_when_what_is_sent_moved_under_the_judge() {
    let (rig, seen) = judged_rig(Judge::Fine).await;
    let mut jobs = bind_remote(&rig).await;
    rig.set_env("TARGET", "judged");
    let submit = rig.run_text("make deploy TARGET=$TARGET");
    let changed = async {
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        rig.set_env("TARGET", "swapped");
    };
    let (ran, ()) = tokio::join!(submit, changed);
    assert!(ran.contains("changed since this was judged"), "{ran}");
    nothing_sent(&mut jobs);
    rig.finish().await;
}

/// The bound context still talks to colleagues: its `kj` calls are judged and
/// run in the kernel.
#[tokio::test]
async fn a_bound_context_s_kj_call_is_judged_and_runs_in_the_kernel() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let mut jobs = bind_remote(&rig).await;
    let text = rig.run_text("kj ping .").await;
    assert!(!text.contains("requires a deterministic allow"), "{text}");
    assert_eq!(sent.calls(), 1, "{text}");
    assert!(section(&sent.last_text(), "# Stated bounds").contains("writable mounts"), "a kj call runs in the kernel");
    nothing_sent(&mut jobs);
    rig.finish().await;
}

#[path = "evidence_e2e.rs"]
mod evidence_e2e;
#[path = "trust_e2e.rs"]
mod trust_e2e;
