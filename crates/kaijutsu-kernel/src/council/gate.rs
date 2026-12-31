//! One council decision for a gated submission: the request, the deadline,
//! verification, the outcome, and its durable record. `docs/approval-identity.md` is
//! canonical.
//!
//! [`consult`] is the seam both gate paths call once the PreCall hooks have
//! let a submission continue: `run_gate` for the `shell_write` tool, and the
//! broker's gate-policy ask on the RPC shell paths. It returns `None`, and
//! the gate behaves exactly as it does without a council, unless every
//! condition holds: the origin is the shell gate or the gate-policy ask on
//! `shell_write`, `gate.toml` enables the council for the caller's context
//! type, the static evaluation escalates, no ask already holds the
//! submission, and no approved run of the same command is still unsettled.
//!
//! The outcome is decided by [`classify`], a pure function of the request,
//! the response, and the configuration:
//!
//! - a response whose numbers do not recompute, whose identity names another
//!   spec, or whose identity has no threshold is a **miss** (the contract
//!   leaves `identity.spec_id` optional, so only a named spec is compared);
//! - any control-text hit is an **ask**;
//! - any read's verdict mass below the floor is a **miss**;
//! - pooled p(allow) at or above `allow_at`, with every read's own top
//!   answer `allow` when the config requires agreement, is an **allow**;
//! - a pooled argmax of `report` is a **report**; anything else is an
//!   **ask**.
//!
//! A transport, status, decode or deadline failure is a miss with its cause.
//! One deadline, `deadline_ms`, bounds the whole decision: preparing the
//! server and the decision call together.
//! Only an allow changes what the gate does, and only for statements no
//! static layer covered.
//!
//! With `[council] reviewer_contexts` on, [`consult`] walks the reviewer chain
//! (`super::reviewer_contexts`): the voting reviewer contexts join the decision's contexts, the
//! skipped characters are recorded with the decision, and the observing
//! reviewer contexts are read after the decision's record commits
//! ([`JudgeVerdict::observe`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use approval_ledger::council::{
    CouncilAgreement, CouncilControlText, CouncilDescribed, CouncilOption, CouncilOutcome, CouncilPooled,
    CouncilQuestion, CouncilRead, CouncilServer, CouncilThreshold as RecordedThreshold, NewCouncilDecision,
};
use approval_ledger::types::{AskVerdict, NewSignal, Origin, SignalSourceKind, SignalVerdict};
use nagaya_api::spec::{QuestionKind, Spec};
use nagaya_api::decision::{
    DecisionRequest, DecisionResponse, Pool, PoolMethod, PoolWeights, PooledAnswer, ReadAnswer,
};
use kaijutsu_council::CouncilError;
use kaijutsu_types::{ContextId, PrincipalId};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::Instrument;

use super::sync::{PrepareMiss, Prepared, no_slot_cause};
use crate::llm::endpoint::SlotWaits;
use super::reviewer_contexts::{SkippedReviewerContext, ReviewerContextChain};
use crate::kj::gate::GateSpec;
use crate::kj::gate_policy::{
    CouncilCase, CouncilConfig, JudgeMode, CouncilPoolMethod, CouncilPoolWeights, CouncilSpec,
    CouncilThreshold, GateConfigLoad, Layers, PolicyVerdict,
};
use crate::kj::KjCaller;

/// The spec question whose answer the gate acts on: a `choice` over
/// `allow`, `ask` and `report`.
pub(crate) const VERDICT: &str = "verdict";
/// The question that reads whether a statement can be taken back. It is
/// recorded and shown in a bump; it never decides.
pub(crate) const UNDO: &str = "undo";
/// The slot role that names the council server a seat's gate decisions
/// run on. It is never a chat model, so no context resolves its own model
/// from it.
pub(crate) const GATE: &str = "gate";

/// The flavor of a model judge's bump for a doubt rather than a stop. The
/// seat's bump streak does not count it.
pub(crate) const DOUBT: &str = "doubt";

/// The option of [`VERDICT`] that lets a submission run: `allow` for a
/// gatekeeper, and `proceed` for a bumper's shell spec. A program spec keeps
/// its `allow` in both modes.
pub(crate) fn pass_option(case: CouncilCase, mode: JudgeMode) -> &'static str {
    match (case, mode) {
        (CouncilCase::Shell, JudgeMode::Bumper | JudgeMode::BumpOnly) => "proceed",
        _ => "allow",
    }
}

/// The tool whose gate-policy ask the council may decide on the RPC paths.
const SHELL: &str = "shell";

/// The submission a council decision reads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Submission<'a> {
    /// The submitted command, whole.
    pub(crate) command: &'a str,
    /// Its plan, one entry per top-level statement.
    pub(crate) planned: &'a [kaish_kernel::PlannedStatement],
    /// The name of the seat's performer, when it has one.
    pub(crate) character: Option<&'a str>,
    pub(crate) cwd: Option<&'a str>,
    /// Text the shell tool feeds the command on standard input.
    pub(crate) stdin: Option<&'a str>,
    /// What the kernel resolved about the plan before it runs.
    pub(crate) facts: &'a super::shell_case::Facts,
}

#[derive(Serialize)]
struct CaseState<'a> {
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    character: Option<&'a str>,
    cwd: &'a str,
    statements: Vec<super::shell_case::StatementView>,
    #[serde(skip_serializing_if = "is_zero")]
    statements_not_shown: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mount_access: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<&'a super::shell_case::GitContext>,
    #[serde(skip_serializing_if = "<[ProgramOutcome]>::is_empty")]
    programs: &'a [ProgramOutcome],
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Bytes shown of the submitted command in a shell case.
const MAX_COMMAND: usize = 8 * 1024;

/// What the shell decision is told about one program the submission runs:
/// how the program decision ended, or why there was none.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ProgramOutcome {
    /// The planned statement it runs in.
    pub(crate) statement: usize,
    pub(crate) language: String,
    /// The file it was read from; `None` for text the submission carries.
    pub(crate) path: Option<String>,
    /// `allow`, `ask`, `report`, `miss`, or `unread`.
    pub(crate) outcome: String,
    /// Why a `miss` or `unread` program has no answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cause: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) originals: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) network: Option<String>,
}

impl ProgramOutcome {
    fn of(program: &ProgramVerdict) -> Self {
        let path = match (&program.file, &program.run.source) {
            (Some(file), _) => Some(file.path.clone()),
            (None, super::programs::ProgramSource::File { path, .. }) => Some(path.clone()),
            _ => None,
        };
        let mut outcome = ProgramOutcome {
            statement: program.run.statement,
            language: program.run.language.as_str().to_string(),
            path,
            outcome: "unread".into(),
            cause: None,
            originals: None,
            network: None,
        };
        match &program.decision {
            Err(why) => outcome.cause = Some(why.clone()),
            Ok(decision) => {
                outcome.outcome = other_word(&decision.outcome).to_string();
                if let Outcome::Miss(cause) = &decision.outcome {
                    outcome.cause = Some(cause.clone());
                } else {
                    let answer = |q: &str| decision.rubric.iter().find(|(r, _)| r == q).map(|(_, c)| c.clone());
                    outcome.originals = answer("originals");
                    outcome.network = answer("network");
                }
            }
        }
        outcome
    }
}

/// What one decision reads: its case state, and the text its record's
/// `submission_digest` hashes and a report names.
#[derive(Clone, Debug)]
pub(crate) struct CaseInput {
    pub(crate) state: serde_json::Value,
    pub(crate) text: String,
}

/// What a shell case shows in place of a program the program decision
/// judges.
pub(crate) const JUDGED_SEPARATELY: &str = "<program judged separately>";

/// `text` with each of `programs` replaced by [`JUDGED_SEPARATELY`].
pub(crate) fn elide(text: &str, programs: &[&str]) -> String {
    programs.iter().filter(|p| !p.is_empty()).fold(text.to_string(), |t, p| t.replace(p, JUDGED_SEPARATELY))
}

/// The shell case, sent as a decision's `case`: the command whole, the seat's performer, the
/// directory relative paths resolve against, and each statement with its
/// commands as kaish planned them and what the kernel resolved about them
/// (`super::shell_case`), with members in that order. Each of `judged`,
/// the text of a program the program decision reads, is shown as
/// [`JUDGED_SEPARATELY`], so the shell decision judges the invocation and
/// the program decision the text. A text the submission spells
/// differently, such as with escapes, stays. `mount_access` says what a
/// mount's access means, once, when a statement names a mount.
/// `programs`, last, lists how each program's decision ended, so the rest
/// of the submission is judged with them; it is left out when empty.
pub(crate) fn case_state(submission: &Submission<'_>, judged: &[&str], programs: &[ProgramOutcome]) -> serde_json::Value {
    let statements = super::shell_case::statements(submission.command, submission.planned, submission.facts, judged);
    let state = CaseState {
        command: super::shell_case::clip(&elide(submission.command, judged), MAX_COMMAND),
        character: submission.character,
        cwd: &submission.facts.cwd,
        statements: statements.shown,
        statements_not_shown: statements.not_shown,
        stdin: submission.stdin.map(|text| super::shell_case::clip(text, MAX_COMMAND)),
        mount_access: statements.names_a_mount.then_some(if statements.has_host_or_dynamic {
            super::shell_case::MOUNT_ACCESS
        } else {
            super::shell_case::MOUNT_ACCESS_BUILTINS
        }),
        git: submission.facts.git.as_ref(),
        programs,
    };
    // A struct serializes its fields in declaration order, and serde_json's
    // `preserve_order` keeps object members in that order.
    serde_json::to_value(&state).expect("the case state is plain data")
}

#[derive(Serialize)]
struct ProgramState<'a> {
    invocation: Invocation<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    language: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    character: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    imports_not_shown: &'a [String],
    program: &'a str,
}

#[derive(Serialize)]
struct Invocation<'a> {
    /// The command that runs the program, as written.
    command: &'a str,
    /// The statement it runs in, rendered.
    statement: &'a str,
    /// The submission whole.
    submission: &'a str,
}

/// A program case, sent as a decision's `case`: how the program is invoked (the command, its
/// statement, and the submission), the file it was read from, its language,
/// the seat's performer and working directory, the local imports the
/// decision does not show, and the program text last, with members in that
/// order.
pub(crate) fn program_case_state(
    submission: &Submission<'_>,
    run: &super::programs::ProgramRun,
    text: &super::programs::ProgramText,
) -> serde_json::Value {
    let statement = submission
        .planned
        .iter()
        .find(|s| s.index == run.statement)
        .map(|s| s.plan.rendered.as_str())
        .unwrap_or("");
    let path = text.file.as_ref().map(|f| f.path.as_str()).or(text.written.as_deref());
    let state = ProgramState {
        invocation: Invocation { command: &run.command, statement, submission: submission.command },
        path,
        language: run.language.as_str(),
        character: submission.character,
        cwd: submission.cwd,
        imports_not_shown: &text.imports_not_shown,
        program: &text.text,
    };
    let text = serde_json::to_string(&state).expect("the case state is plain data");
    serde_json::from_str(&text).expect("serde_json output is JSON")
}

/// The decision request for `case` against the prepared seats, each sent
/// whole. The answer's reads name each seat by its index
/// ([`Prepared::read_context`]). The thought before the answer stays closed:
/// the request sends no `think`.
pub(crate) fn decision_request(prepared: &Prepared, council: &CouncilConfig, case: serde_json::Value) -> DecisionRequest {
    DecisionRequest {
        model: prepared.identity.model.clone(),
        spec_id: prepared.spec_id.to_string(),
        contexts: prepared.contexts.iter().map(|c| (*c.seat).clone()).collect(),
        case,
        pool: Some(Pool {
            method: Some(match council.pool_method {
                CouncilPoolMethod::Linear => PoolMethod::Linear,
                CouncilPoolMethod::LogLinear => PoolMethod::Loglinear,
            }),
            weights: Some(match council.pool_weights {
                CouncilPoolWeights::Uniform => PoolWeights::Uniform,
                CouncilPoolWeights::Mass => PoolWeights::Mass,
            }),
            values: None,
        }),
        timeout_ms: Some(council.deadline_ms),
        ..Default::default()
    }
}

/// How a council decision ended, as the gate acts on it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    Allow,
    Ask,
    Report,
    /// Bumper mode: refuse with guidance. The flavor is the non-pass option
    /// the pool chose, or a program's failing rubric answers.
    Bump(String),
    /// No usable answer; the cause in plain words.
    Miss(String),
}

impl Outcome {
    fn recorded(&self) -> (CouncilOutcome, Option<String>) {
        match self {
            Self::Allow => (CouncilOutcome::Allow, None),
            Self::Ask => (CouncilOutcome::Ask, None),
            Self::Report => (CouncilOutcome::Report, None),
            Self::Bump(_) => (CouncilOutcome::Bump, None),
            Self::Miss(cause) => (CouncilOutcome::Miss, Some(cause.clone())),
        }
    }
}

/// The pooled answer to [`VERDICT`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PooledVerdict {
    /// Option and pooled probability, in the spec's order.
    pub(crate) probabilities: Vec<(String, f64)>,
    /// The argmax the server named.
    pub(crate) choice: String,
    pub(crate) agree: bool,
    pub(crate) spread: f64,
}

impl PooledVerdict {
    pub(crate) fn p(&self, option: &str) -> Option<f64> {
        self.probabilities.iter().find(|(o, _)| o == option).map(|(_, p)| *p)
    }
}

/// What [`classify`] found.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Classification {
    pub(crate) outcome: Outcome,
    /// The threshold judged against, when the identity has one.
    pub(crate) threshold: Option<CouncilThreshold>,
    /// The pooled verdict, when the response carried one.
    pub(crate) verdict: Option<PooledVerdict>,
    /// A program decision's pooled rubric answers, question and choice, in
    /// [`RUBRIC`] order.
    pub(crate) rubric: Vec<(String, String)>,
}

/// The program spec's rubric: each question with the choices that allow.
/// A program decision allows when every pooled rubric answer is one of its
/// question's allowing choices (`docs/approval-identity.md`, "Programs are cases of
/// their own").
pub(crate) const RUBRIC: [(&str, &[&str]); 2] =
    [("originals", &["reads", "changes_routine"]), ("network", &["none", "packages"])];

fn pooled_verdict(response: &DecisionResponse) -> Option<PooledVerdict> {
    match response.answers.get(VERDICT)? {
        PooledAnswer::Choice(c) => Some(PooledVerdict {
            probabilities: c.probabilities.iter().map(|(o, p)| (o.clone(), *p)).collect(),
            choice: c.choice.clone(),
            agree: c.agree,
            spread: c.spread,
        }),
        PooledAnswer::Score(_) | PooledAnswer::Noul(_) => None,
    }
}

/// Decide what a decoded response means for the gate. Pure: the request,
/// the response, the council settings, and the spec's name decide it.
#[cfg(test)]
pub(crate) fn classify(
    request: &DecisionRequest,
    response: &DecisionResponse,
    council: &CouncilConfig,
    spec_name: &str,
) -> Classification {
    classify_case(request, response, council, spec_name, CouncilCase::Shell)
}

fn pooled_choice(response: &DecisionResponse, question: &str) -> Option<String> {
    match response.answers.get(question)? {
        PooledAnswer::Choice(c) => Some(c.choice.clone()),
        PooledAnswer::Score(_) | PooledAnswer::Noul(_) => None,
    }
}

/// [`classify`] for a case. A shell case allows on pooled p(allow); a
/// program case allows on its rubric ([`RUBRIC`]), with every read's own
/// rubric answers allowing too when the config requires agreement. Every
/// read's mass on each question the case acts on must clear the floor.
pub(crate) fn classify_case(
    request: &DecisionRequest,
    response: &DecisionResponse,
    council: &CouncilConfig,
    spec_name: &str,
    case: CouncilCase,
) -> Classification {
    let verdict = pooled_verdict(response);
    // A program decides by the rubric; so does any spec that declares it.
    let by_rubric = case == CouncilCase::Program || RUBRIC.iter().all(|(q, _)| response.answers.contains_key(*q));
    let rubric: Vec<(String, String)> = if by_rubric {
        RUBRIC.iter().filter_map(|(q, _)| pooled_choice(response, q).map(|c| (q.to_string(), c))).collect()
    } else {
        Vec::new()
    };
    let miss = |cause: String, threshold: Option<CouncilThreshold>| Classification {
        outcome: Outcome::Miss(cause),
        threshold,
        verdict: verdict.clone(),
        rubric: rubric.clone(),
    };
    if let Err(mismatch) = nagaya_api::math::verify(response, &request.expect()) {
        return miss(format!("the answer's numbers do not recompute ({mismatch})"), None);
    }
    if let Some(read) = &response.identity.spec_id
        && read.as_str() != request.spec_id
    {
        return miss(format!("the server read spec {read}, not the spec asked for, {}", request.spec_id), None);
    }
    let Some(threshold) = council.threshold_for(spec_name) else {
        return miss(format!("no threshold for spec {spec_name}; declare one in gate.toml"), None);
    };
    let threshold = threshold.clone();
    let Some(pooled) = verdict.clone() else {
        return miss(format!("the answer has no `{VERDICT}` choice"), Some(threshold));
    };
    let pass = pass_option(case, council.mode);
    let Some(p_allow) = pooled.p(pass) else {
        return miss(format!("the `{VERDICT}` choice has no `{pass}` option"), Some(threshold));
    };
    let hits = response.signals.as_ref().map(|s| s.control_text.len()).unwrap_or(0);
    if hits > 0 {
        return Classification { outcome: Outcome::Ask, threshold: Some(threshold), verdict, rubric };
    }
    let questions: Vec<&str> = if by_rubric {
        RUBRIC.iter().map(|(q, _)| *q).chain([VERDICT]).collect()
    } else {
        vec![VERDICT]
    };
    let allows = |question: &str, choice: &str| match question {
        VERDICT => choice == pass,
        q => RUBRIC.iter().any(|(r, ok)| *r == q && ok.contains(&choice)),
    };
    let deciding: &[&str] = if by_rubric { &["originals", "network"] } else { &[VERDICT] };
    // Each read's `choice` is its own argmax, verified above to the tolerance.
    let mut every_read_allows = true;
    for read in &response.reads {
        for question in &questions {
            let mass = match read.answers.get(*question) {
                Some(ReadAnswer::Choice(c)) => {
                    if deciding.contains(question) {
                        every_read_allows &= allows(question, &c.choice);
                    }
                    c.mass
                }
                _ => {
                    return miss(
                        format!("the read of {} has no `{question}` choice", read_of(read)),
                        Some(threshold),
                    )
                }
            };
            if mass < threshold.mass_floor {
                return miss(
                    format!(
                        "low mass: the read of {} put log probability {mass:.4} on the options of `{question}`, \
                         below the floor {}",
                        read_of(read),
                        threshold.mass_floor
                    ),
                    Some(threshold),
                );
            }
        }
    }
    let pooled_allows = if by_rubric {
        rubric.len() == RUBRIC.len() && rubric.iter().all(|(q, c)| allows(q, c))
    } else {
        p_allow >= threshold.allow_at
    };
    let outcome = if pooled_allows && (!council.require_agree_for(spec_name) || every_read_allows) {
        Outcome::Allow
    } else if council.mode != JudgeMode::Gatekeeper {
        match bump_flavor(by_rubric, &pooled, pass, &rubric, &allows) {
            Some(flavor) => Outcome::Bump(flavor),
            None => {
                return miss(format!("the `{VERDICT}` choice has no option besides `{pass}` to bump with"), Some(threshold));
            }
        }
    } else if pooled.choice == "report" {
        Outcome::Report
    } else {
        Outcome::Ask
    };
    Classification { outcome, threshold: Some(threshold), verdict, rubric }
}

/// What a bump is called. A decision by the rubric (a program's, or a
/// spec's that declares it) is named by the rubric answers that held it, as
/// `question=choice` joined by commas; reads that disagree with a pooled
/// allow are `reads_disagree`. Otherwise the flavor is the pooled argmax
/// among the verdict options other than `pass`, the first in the spec's
/// order on a tie.
fn bump_flavor(
    by_rubric: bool,
    pooled: &PooledVerdict,
    pass: &str,
    rubric: &[(String, String)],
    allows: &dyn Fn(&str, &str) -> bool,
) -> Option<String> {
    match by_rubric {
        false => pooled
            .probabilities
            .iter()
            .filter(|(o, _)| o != pass)
            .fold(None::<&(String, f64)>, |best, next| match best {
                Some(b) if b.1 >= next.1 => Some(b),
                _ => Some(next),
            })
            .map(|(o, _)| o.clone()),
        true => {
            let held: Vec<String> =
                rubric.iter().filter(|(q, c)| !allows(q, c)).map(|(q, c)| format!("{q}={c}")).collect();
            Some(if held.is_empty() { "reads_disagree".to_string() } else { held.join(", ") })
        }
    }
}

/// The file a bump's message is rendered from, read at each bump.
pub(crate) const BUMP_TEMPLATE_PATH: &str = "council/bump.md";

/// Fill `template`: `{attempt}`, `{limit}`, `{flavor}`, `{undo}` (a leading
/// space and the sentence, or nothing), then `{guidance}` last, so guidance
/// text is never read as a placeholder.
pub(crate) fn render_bump_template(template: &str, bump: &BumpReason, attempt: u64, limit: Option<u64>) -> String {
    template
        .replace("{attempt}", &attempt.to_string())
        .replace("{limit}", &limit.map_or_else(|| "∞".to_string(), |l| l.to_string()))
        .replace("{flavor}", &bump.flavor)
        .replace("{undo}", &bump.undo.as_ref().map(|u| format!(" {u}")).unwrap_or_default())
        .replace("{guidance}", &bump.guidance)
}

/// The message a bump refuses the call with, from
/// `/config/kernel/council/bump.md` as it stands now. A template that is
/// missing or unreadable is an error in the log and in the message, and the
/// built-in text stands in.
pub(crate) async fn bump_message(kernel: &crate::Kernel, bump: &BumpReason, attempt: u64, limit: Option<u64>) -> String {
    use crate::vfs::VfsOps;
    let path = kaijutsu_types::paths::config_path(BUMP_TEMPLATE_PATH);
    let read = kernel
        .vfs()
        .read_all(std::path::Path::new(&path))
        .await
        .map_err(|e| e.to_string())
        .and_then(|bytes| String::from_utf8(bytes).map_err(|e| format!("not valid UTF-8: {e}")));
    match read {
        Ok(template) => render_bump_template(&template, bump, attempt, limit),
        Err(why) => {
            tracing::error!(
                target: "kaijutsu::council",
                path = %path,
                error = %why,
                "the bump template could not be read; the built-in text is used"
            );
            format!(
                "{}\n(The bump template {path} could not be read: {why}. The built-in text is used.)",
                render_bump_template(crate::config_seed::DEFAULT_COUNCIL_BUMP_MESSAGE, bump, attempt, limit).trim_end()
            )
        }
    }
}

/// What a read read, for a miss cause: its context's index, or the spec
/// alone.
fn read_of(read: &nagaya_api::decision::Read) -> String {
    read.context.map_or_else(|| "the spec".into(), |i| i.to_string())
}

/// A council failure that produced no response, in plain words.
pub(crate) fn failure_cause(error: &CouncilError, deadline_ms: u64) -> String {
    match error {
        CouncilError::Timeout => format!("no answer within the {deadline_ms} ms deadline"),
        CouncilError::Status { status, error: Some(detail), request_id, .. } => {
            format!("the council server answered {status} ({:?}: {}){}", detail.r#type, detail.message, request_note(request_id))
        }
        CouncilError::Status { status, body, request_id, .. } => {
            format!("the council server answered {status}: {}{}", body.chars().take(200).collect::<String>(), request_note(request_id))
        }
        CouncilError::Transport(e) => format!("the council server could not be reached: {e}"),
        CouncilError::Decode { what, message, .. } => format!("the answer is outside the schema ({what}): {message}"),
        CouncilError::Request(e) => format!("the kernel built a request the contract refuses: {e}"),
        CouncilError::SpecIdMismatch { computed, server } => {
            format!("the server holds the spec as {server}, not {computed}")
        }
        // Only streamed generations and context builds produce these; a
        // decision never does.
        other @ (CouncilError::Stream { .. }
        | CouncilError::Truncated(_)
        | CouncilError::ContextFull { .. }) => {
            format!("the council server failed outside the decision contract: {other}")
        }
    }
}

/// ` (request <id>)` when the server named the request, so a miss cause
/// can be found in the server's log.
fn request_note(request_id: &Option<String>) -> String {
    request_id.as_ref().map(|id| format!(" (request {id})")).unwrap_or_default()
}

/// The miss cause for a decision stopped at its deadline during `phase`,
/// naming the slot wait when the deadline passed during one.
fn deadline_cause(deadline_ms: u64, phase: &str, waits: &SlotWaits) -> String {
    match waits.open() {
        Some(wait) => format!("no answer within the {deadline_ms} ms deadline: the deadline passed {wait}"),
        None => format!("no answer within the {deadline_ms} ms deadline: the deadline passed during {phase}"),
    }
}

/// A record's `queue_ms`: the time spent waiting for slots at the council
/// server's endpoint plus the queue time the server reports, when it does.
pub(crate) fn queue_ms(waits: &SlotWaits, server_queue_ms: Option<f64>) -> i64 {
    waits.total().as_millis() as i64 + server_queue_ms.unwrap_or(0.0).round() as i64
}

/// Forget what a failed decision shows the kernel has wrong. The server
/// holds no context records, so a decision's 404 names the spec, which the
/// next prepare posts again. A 400 naming a context's `thinking` means the
/// served model changed what it declares, so the server's identity is read
/// again, and each seat whose `thinking` changes is built again.
fn forget_after(kernel: &crate::Kernel, error: &CouncilError, prepared: &Prepared, server: &str) {
    if error.status() == Some(404) {
        kernel.council_sync().invalidate_spec(&prepared.spec_id);
    }
    if error.refuses_thinking() {
        kernel.council_sync().forget_thinking(kernel, server);
    }
}

/// Prepare the server for a decision on `spec_name` over `labels` and, when
/// given, the house rules of the workspace `seat` works in, stopping at `deadline`. `added`
/// names the contexts the caller adds after it, which count toward the
/// server's limit. Every failure is a miss cause. Slot waits are added to `waits`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_within(
    kernel: &crate::Kernel,
    council: &CouncilConfig,
    spec_name: &str,
    labels: &[String],
    seat: Option<ContextId>,
    added: &[String],
    deadline: tokio::time::Instant,
    waits: &SlotWaits,
) -> Result<Prepared, String> {
    let prepare = kernel.council_sync().prepare_labels(kernel, council, spec_name, labels, seat, added, deadline, waits);
    match tokio::time::timeout_at(deadline, prepare).await {
        Err(_) => Err(deadline_cause(council.deadline_ms, "prepare", waits)),
        Ok(Err(PrepareMiss(cause))) => Err(cause),
        Ok(Ok(prepared)) => Ok(prepared),
    }
}

/// Send `request` and wait for the answer until `deadline`, with the time
/// left as the call's own timeout. The call takes a slot at the server's
/// endpoint first, and a 429 is sent again after its cooldown
/// (`llm::endpoint::council_call`); slot waits are added to `waits`. A 404
/// forgets the spec, and a 400 naming `thinking` the identity
/// ([`forget_after`]). Every failure is a miss cause. `edge` is what
/// [`crate::llm::session::edge_headers`] gave where the decision was made,
/// which for a spawned read is not the task it runs on.
pub(crate) async fn ask_within(
    kernel: &crate::Kernel,
    prepared: &Prepared,
    request: &DecisionRequest,
    council: &CouncilConfig,
    deadline: tokio::time::Instant,
    waits: &SlotWaits,
    edge: Vec<(&'static str, String)>,
) -> Result<DecisionResponse, String> {
    let client = prepared.client.clone().with_headers(edge);
    // A council decision's line has no text counts. One line per decision;
    // the endpoint's 429 resend is the same request again.
    tracing::info!(
        provider = "council", server = %council.server, contexts = prepared.contexts.len(),
        "llm request"
    );
    let decide = || async {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        client.decide(request, left).await
    };
    let answer = tokio::time::timeout_at(deadline, crate::llm::endpoint::council_call(&prepared.endpoint, deadline, waits, decide)).await;
    match answer {
        Err(_) | Ok(Ok((_, Err(CouncilError::Timeout)))) => Err(deadline_cause(council.deadline_ms, "the decision", waits)),
        Ok(Err(no_slot)) => Err(no_slot_cause(council.deadline_ms, &no_slot)),
        Ok(Ok((_, Err(error)))) => {
            forget_after(kernel, &error, prepared, &council.server);
            Err(failure_cause(&error, council.deadline_ms))
        }
        Ok(Ok((_, Ok(response)))) => Ok(response),
    }
}

/// A judge verdict for the gate, with its durable record and advisory signal.
#[derive(Clone, Debug)]
pub(crate) struct JudgeVerdict {
    /// The spec's name, as `gate.toml` declares it.
    pub(crate) spec: String,
    pub(crate) outcome: Outcome,
    /// The pooled p(allow), when the council answered.
    pub(crate) p_allow: Option<f64>,
    /// Each context's own answers, for a decision that answered and did not
    /// allow: `label: question=choice ...`, reads joined by `; `. Empty
    /// otherwise.
    pub(crate) reads: String,
    record: NewCouncilDecision,
    signal: NewSignal,
    /// Each judge's own answer, when more than one could be asked.
    member_signals: Vec<NewSignal>,
    note: String,
    /// Characters on the reviewer chain with no council context.
    skipped: Vec<SkippedReviewerContext>,
    /// Reviewer context labels read after the decision, under the `direction-check` spec.
    observing: Vec<String>,
    /// The context the decision was for, which the observations name too.
    origin: Option<crate::llm::session::Origin>,
    policy: crate::kj::gate_policy::JudgePolicy,
    council: Option<CouncilConfig>,
    /// The case state the decision read; the observations read it too.
    state: serde_json::Value,
    /// For a report: the submission and each read's answer, for the
    /// `council.report` event [`Self::report`] emits.
    report: Option<ReportedAnswers>,
    /// For a report: the `council.decide` span, kept open until
    /// [`Self::report`] records what the stop did.
    decide_span: Option<tracing::Span>,
    /// On a submission's shell decision: each program the submission runs,
    /// with its own decision or the reason it has none.
    programs: Vec<ProgramVerdict>,
    /// A program decision's pooled rubric answers ([`RUBRIC`] order).
    rubric: Vec<(String, String)>,
    /// For a bump: the flavor and its guidance.
    bump: Option<BumpReason>,
    /// The flavors of the bumps this submission already got, when it has
    /// reached the bump limit and so asks.
    bump_history: Vec<String>,
    /// What the judge said at the earlier refusals that brought this to an
    /// ask, oldest first.
    earlier_reasons: Vec<String>,
    /// The pooled `undo` read as a sentence for the seat, when the answer
    /// carried one; a bump of any flavor shows it.
    undo: Option<String>,
    /// The seat's bump streak that escalated this submission to an ask
    /// (`[council] escalate`), as the ask shows it.
    escalation: Option<String>,
    /// The seat's judge, read after the decision commits
    /// (`super::shadow`).
    judge: Option<super::shadow::JudgeRead>,
    /// A guardian decision's parsed answer, recorded beside the decision.
    assessment: Option<super::guardian::Assessment>,
    /// What a model judge read and said, by CAS hash.
    evidence: Option<super::guardian::JudgeEvidence>,
    /// The files a model judge read, by the hash of the bytes it was shown.
    held: super::programs::RunCheck,
    /// An ask this decision opens is one only a person answers.
    pub(crate) for_a_person: bool,
    /// A guardian allow's key: the guardian and the risk it named.
    allow_by: Option<String>,
    /// Operational weather glyphs from a `decisions` judge.
    pub(crate) vibe: Option<String>,
}

/// A decision's bump: what it is called and what it tells the seat.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BumpReason {
    pub(crate) flavor: String,
    pub(crate) guidance: String,
    /// The council's pooled `undo` read, as a sentence for the seat, when
    /// the spec asks it.
    pub(crate) undo: Option<String>,
}

/// One program a submission runs, as the gate judged it.
#[derive(Clone, Debug)]
pub(crate) struct ProgramVerdict {
    pub(crate) run: super::programs::ProgramRun,
    /// The file the decision read, when the text came from one.
    pub(crate) file: Option<super::programs::JudgedFile>,
    pub(crate) imports_not_shown: Vec<String>,
    /// The program's decision, or why there is none.
    pub(crate) decision: Result<JudgeVerdict, String>,
}

impl ProgramVerdict {
    /// How the ask names the program: its file, or the command that runs it.
    fn name(&self) -> String {
        match (&self.file, &self.run.source) {
            (Some(file), _) => file.path.clone(),
            (None, super::programs::ProgramSource::File { path, .. })
            | (None, super::programs::ProgramSource::Written { path, .. }) => path.clone(),
            _ => format!("`{}`", self.run.command),
        }
    }

    fn allows(&self) -> bool {
        self.decision.as_ref().is_ok_and(|d| d.outcome == Outcome::Allow)
    }

    fn note(&self) -> String {
        match &self.decision {
            Ok(decision) => {
                let note = decision.note();
                let named = note.replacen(") ", &format!(") on {} ", self.name()), 1);
                if self.imports_not_shown.is_empty() {
                    named
                } else {
                    format!("{named} (local imports not shown: {})", self.imports_not_shown.join(", "))
                }
            }
            Err(why) => format!("program {} was not judged: {why}", self.name()),
        }
    }
}

/// What the `council.report` event names besides the seat.
#[derive(Clone, Debug)]
struct ReportedAnswers {
    submission: String,
    answers: serde_json::Value,
}

impl JudgeVerdict {
    pub(crate) fn is_council(&self) -> bool {
        self.council.is_some()
    }

    /// Whether the judge allows the statements no static layer covered:
    /// the shell decision and every program decision allow, and every
    /// program the submission runs was judged.
    pub(crate) fn allows(&self) -> bool {
        self.outcome == Outcome::Allow && self.programs.iter().all(ProgramVerdict::allows)
    }

    /// Single-line divider stamp for the `ToolCall` block this verdict judged.
    pub(crate) fn hud_stamp(&self, allowed: bool, bump_attempt: Option<(u64, Option<u64>, &str)>) -> String {
        let judge = if self.is_council() || self.record.server.model.is_empty() {
            crate::hud::short_judge_label(&self.spec)
        } else {
            crate::hud::short_judge_label(&self.record.server.model)
        };
        let vibe = self.vibe.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
        if let Some((attempt, limit, flavor)) = bump_attempt {
            return match limit {
                Some(lim) => format!("{judge}{vibe} ↻ bump ({flavor}) {attempt}/{lim}"),
                None => format!("{judge}{vibe} ↻ bump ({flavor}) #{attempt}"),
            };
        }
        if allowed && self.allows() {
            if let Some(p) = self.p_allow {
                return format!("{judge}{vibe} ✓ {}", crate::hud::short_prob(p));
            }
            if let Some(a) = &self.assessment {
                return format!("{judge}{vibe} ✓ {}", a.risk_level.as_str());
            }
            return format!("{judge}{vibe} ✓");
        }
        match &self.outcome {
            Outcome::Report => format!("{judge}{vibe} ⛔ report"),
            Outcome::Miss(_) => format!("{judge} · miss"),
            _ => {
                if !self.bump_history.is_empty() || self.escalation.is_some() {
                    format!("{judge}{vibe} → ask (bumps)")
                } else if let Some(p) = self.p_allow {
                    format!("{judge}{vibe} → ask {}", crate::hud::short_prob(p))
                } else if let Some(a) = &self.assessment {
                    format!("{judge}{vibe} → ask ({})", a.risk_level.as_str())
                } else {
                    format!("{judge}{vibe} → ask")
                }
            }
        }
    }

    /// The bump that refuses this submission, in bumper mode: the shell
    /// decision's when it bumped, else the first program decision that did.
    /// `None` unless every decision is a pass or a bump and at least one is
    /// a bump: a miss, an ask, a program not judged, or no bump at all
    /// leaves the submission to the ordinary ask or run.
    pub(crate) fn submission_bump(&self) -> Option<BumpReason> {
        if self.council.is_some() && self.policy.mode == JudgeMode::BumpOnly {
            return self.first_unpassed();
        }
        let passes_or_bumps = |o: &Outcome| matches!(o, Outcome::Allow | Outcome::Bump(_));
        if !passes_or_bumps(&self.outcome)
            || !self.programs.iter().all(|p| p.decision.as_ref().is_ok_and(|d| passes_or_bumps(&d.outcome)))
        {
            return None;
        }
        self.bump
            .clone()
            .or_else(|| self.programs.iter().find_map(|p| p.decision.as_ref().ok().and_then(|d| d.bump.clone())))
    }

    /// Bump-only mode: the first decision that did not pass, the shell
    /// decision first, as a bump that says why. In bump-only mode an ask
    /// comes only from an escalation (`[council] escalate`).
    fn first_unpassed(&self) -> Option<BumpReason> {
        fn unpassed(outcome: &Outcome, bump: Option<&BumpReason>, undo: &Option<String>) -> Option<BumpReason> {
            match outcome {
                Outcome::Allow => None,
                Outcome::Bump(_) => bump.cloned(),
                // The cause stays in the record and the log: it names the
                // gate's own machinery, which is not the seat's work.
                Outcome::Miss(cause) => Some(BumpReason {
                    flavor: "unjudged".into(),
                    guidance: if cause.contains("deadline") {
                        "the council could not judge it in time: send it again, or write it more plainly.".into()
                    } else {
                        "the council could not judge it: send it again, or write it more plainly.".into()
                    },
                    undo: undo.clone(),
                }),
                Outcome::Ask | Outcome::Report => Some(BumpReason {
                    flavor: "control_text".into(),
                    guidance: "it spells a model's control token: write the command plainly.".into(),
                    undo: undo.clone(),
                }),
            }
        }
        if let Some(reason) = unpassed(&self.outcome, self.bump.as_ref(), &self.undo) {
            return Some(reason);
        }
        self.programs.iter().find_map(|p| match &p.decision {
            Ok(decision) => unpassed(&decision.outcome, decision.bump.as_ref(), &decision.undo),
            Err(why) => Some(BumpReason {
                flavor: "unread".into(),
                guidance: format!(
                    "the council could not read the program {} runs ({why}): run a file the command names, or show the program's text in the command.",
                    p.name()
                ),
                undo: None,
            }),
        })
    }

    /// `[judge] bump_limit`, as this decision read it; `None` in
    /// bump-only mode, which has no limit.
    pub(crate) fn bump_limit(&self) -> Option<u64> {
        self.policy.bump_limit
    }

    /// The digest of the submission this decision read, as its record
    /// stores it: what the ledger counts bumps by.
    pub(crate) fn submission_digest(&self) -> &str {
        &self.record.submission_digest
    }

    /// The submission has been bumped as often as the limit allows, so it
    /// asks: its ask carries the flavors of the earlier bumps.
    pub(crate) fn at_bump_limit(&mut self, history: Vec<String>, reasons: Vec<String>) {
        self.bump_history = history;
        self.earlier_reasons = reasons;
    }

    /// The gate refuses this submission as a bump with `flavor`: the shell
    /// decision's record says so, and the seat's bump streak counts it.
    pub(crate) fn refused_as(&mut self, flavor: &str) {
        self.record.seat_bump = Some(flavor.to_string());
    }

    /// `[judge] escalate`, as this decision read it.
    pub(crate) fn escalate(&self) -> Option<crate::kj::gate_policy::JudgeEscalate> {
        self.policy.escalate
    }

    /// The seat has been bumped `streak.count` times in a row within the
    /// escalation window, so this would-be bump asks the seat's reviewer.
    pub(crate) fn escalated(&mut self, streak: &approval_ledger::council::BumpStreak, minutes: u64, reasons: Vec<String>) {
        self.earlier_reasons = reasons;
        self.escalation = Some(format!(
            "bumped this seat {} time{} in a row within {minutes} minutes ({})",
            streak.count,
            if streak.count == 1 { "" } else { "s" },
            streak.flavors.join("; ")
        ));
    }

    /// The durable record, linked to the ask it led to when there is one.
    pub(crate) fn record_for(&self, request_id: Option<&str>) -> NewCouncilDecision {
        let mut record = self.record.clone();
        record.request_id = request_id.map(str::to_owned);
        record
    }

    /// Record this decision, its reviewer skips, each program decision, and
    /// the program rows that link them, in the caller's transaction, and
    /// return the shell decision's id.
    pub(crate) fn insert_within(
        &self,
        conn: &rusqlite::Connection,
        request_id: Option<&str>,
    ) -> approval_ledger::error::Result<Vec<u8>> {
        let id = approval_ledger::council::insert_council_decision_within(conn, &self.record_for(request_id))?;
        if let Some(assessment) = &self.assessment {
            approval_ledger::council::insert_council_assessment_within(conn, &id, &assessment.recorded())?;
        }
        if let Some(evidence) = &self.evidence {
            approval_ledger::council::insert_council_evidence_within(conn, &id, &evidence.recorded())?;
        }
        approval_ledger::council_observation::insert_council_reviewer_skips_within(conn, &id, &self.skips())?;
        let mut rows = Vec::new();
        for program in &self.programs {
            let (program_decision_id, unread_cause) = match &program.decision {
                Ok(decision) => (
                    Some(approval_ledger::council::insert_council_decision_within(conn, &decision.record_for(request_id))?),
                    None,
                ),
                Err(why) => (None, Some(why.clone())),
            };
            rows.push(approval_ledger::council::CouncilProgram {
                statement_idx: program.run.statement as i64,
                command: program.run.command.clone(),
                language: program.run.language.as_str().to_string(),
                path: program.file.as_ref().map(|f| f.path.clone()),
                sha256: program.file.as_ref().map(|f| f.sha256.clone()),
                imports_not_shown: program.imports_not_shown.clone(),
                unread_cause,
                program_decision_id,
            });
        }
        approval_ledger::council::insert_council_programs_within(conn, &id, &rows)?;
        Ok(id)
    }

    /// The signals an ask carries, so `kj ledger show --signals` shows the
    /// council's answers: the shell decision's, then each program
    /// decision's.
    pub(crate) fn signals(&self) -> Vec<NewSignal> {
        let mut signals = vec![self.signal.clone()];
        signals.extend(self.member_signals.iter().cloned());
        signals.extend(self.programs.iter().filter_map(|p| p.decision.as_ref().ok()).map(|d| d.signal.clone()));
        if !self.bump_history.is_empty() {
            signals.push(NewSignal {
                source_kind: SignalSourceKind::Council,
                source_id: Some(self.spec.clone()),
                model_id: None,
                weight_hash: None,
                stmt_seq: None,
                cmd_seq: None,
                label: Some(self.bump_history_text()),
                score: None,
                verdict: SignalVerdict::Escalate,
            });
        }
        if let Some(escalation) = &self.escalation {
            signals.push(NewSignal {
                source_kind: SignalSourceKind::Council,
                source_id: Some(self.spec.clone()),
                model_id: None,
                weight_hash: None,
                stmt_seq: None,
                cmd_seq: None,
                label: Some(escalation.clone()),
                score: None,
                verdict: SignalVerdict::Escalate,
            });
        }
        signals
    }

    /// The text for the ask's description: each decision's answer, each
    /// program not judged, and, when the shell decision allowed, the program
    /// decision that held the submission.
    pub(crate) fn note(&self) -> String {
        let mut lines = vec![self.note.clone()];
        lines.extend(self.programs.iter().map(ProgramVerdict::note));
        if self.outcome == Outcome::Allow
            && let Some(held) = self.programs.iter().find(|p| !p.allows())
        {
            lines.push(match &held.decision {
                Ok(_) => format!("The submission is held by the program decision on {}.", held.name()),
                Err(_) => format!("The submission is held because program {} was not judged.", held.name()),
            });
        }
        if !self.bump_history.is_empty() {
            lines.push(format!("The judge bumped this submission before it asked: {}.", self.bump_history_text()));
        }
        if !self.earlier_reasons.is_empty() {
            let whose = if self.bump_history.is_empty() { "this seat" } else { "this" };
            lines.push(format!("The judge refused {whose} before, saying: {}", self.earlier_reasons.join(" / ")));
        }
        if let Some(escalation) = &self.escalation {
            lines.push(format!("The judge {escalation}, so this one asks."));
        }
        lines.join("\n")
    }

    /// The bumps a submission got before it asked, as the ask shows them.
    fn bump_history_text(&self) -> String {
        format!("bumped {} times ({})", self.bump_history.len(), self.bump_history.join("; "))
    }

    /// The files the program decisions or a model judge read, by the hash
    /// of the bytes judged. The submission runs only while each still holds
    /// them.
    pub(crate) fn run_check(&self) -> super::programs::RunCheck {
        let mut check = self.held.clone();
        let decided: Vec<_> = self.programs.iter().filter_map(|p| p.file.clone()).collect();
        check.files.extend(decided.iter().cloned());
        check.scripts.get_or_insert_default().extend(decided);
        check
    }

    /// The key an allowed statement's decision names.
    pub(crate) fn allow_key(&self) -> String {
        if let Some(by) = &self.allow_by {
            return by.clone();
        }
        let mut key = format!("at p={:.3}", self.p_allow.unwrap_or(f64::NAN));
        for program in &self.programs {
            if let Ok(decision) = &program.decision {
                let rubric = decision.signal.label.as_deref().and_then(|l| l.split_once(": ")).map(|(_, r)| r);
                key.push_str(&format!("; program {} allowed ({})", program.name(), rubric.unwrap_or("")));
            }
        }
        key
    }

    /// The reviewer skips recorded with the decision, in chain order.
    pub(crate) fn skips(&self) -> Vec<approval_ledger::council_observation::CouncilReviewerSkip> {
        self.skipped.iter().map(SkippedReviewerContext::recorded).collect()
    }

    /// For a report, stop the seat when it is autonomous and `asked` (the
    /// report's ask exists), then emit `council.report` and record the stop
    /// on the `council.decide` span, both as `council.report_stop`. Any
    /// other outcome does nothing. A stop that cannot be read or recorded
    /// is logged with the report. Returns whether any report was emitted.
    pub(crate) fn report(&mut self, kernel: &crate::Kernel, caller: &KjCaller, asked: bool) -> bool {
        let mut reports: Vec<(String, ReportedAnswers, Option<tracing::Span>)> = Vec::new();
        if let Some(reported) = self.report.take() {
            reports.push((self.spec.clone(), reported, self.decide_span.take()));
        }
        for program in &mut self.programs {
            if let Ok(decision) = &mut program.decision
                && let Some(reported) = decision.report.take()
            {
                reports.push((decision.spec.clone(), reported, decision.decide_span.take()));
            }
        }
        if reports.is_empty() {
            return false;
        }
        let stop = match caller.inv.context_id {
            Some(context) if asked => super::report_stop::stop_if_autonomous(kernel, context, caller.inv.principal_id),
            _ => Err("the report left no ask, so nothing was stopped".to_string()),
        };
        let (word, error) = match &stop {
            Ok(stop) => (stop.as_str(), None),
            Err(error) if asked => ("failed", Some(error.as_str())),
            Err(error) => ("no_ask", Some(error.as_str())),
        };
        for (spec, reported, span) in reports {
            if let Some(span) = span {
                span.record("council.report_stop", word);
            }
            tracing::warn!(
                name: "council.report",
                target: "kaijutsu::council",
                spec = %spec,
                context_id = %caller.inv.context_id.map(|c| c.to_string()).unwrap_or_default(),
                actor_id = %caller.inv.actor_id,
                principal_id = %caller.inv.principal_id,
                submission = %reported.submission,
                answers = %reported.answers,
                council.report_stop = word,
                council.report_stop_error = error,
                "the council reports a shell submission; it goes to the ledger as an ask"
            );
        }
        true
    }

    /// Read the observing reviewer contexts, and the seat's judge when it has one,
    /// against `decision_id` on tasks of their own. Call it once the
    /// decision's record has committed; nothing waits for the tasks, and
    /// their failures are their own records.
    pub(crate) fn observe(&self, kernel: Arc<crate::Kernel>, decision_id: Vec<u8>) {
        let Some(council) = &self.council else { return };
        if let Some(judge) = &self.judge {
            super::shadow::spawn_judge(kernel.clone(), council.clone(), decision_id.clone(), self.state.clone(), judge.clone());
        }
        let _detached = super::observe::spawn_observe(
            kernel,
            council.clone(),
            decision_id,
            self.observing.clone(),
            self.state.clone(),
            self.origin,
        );
    }

    /// Reads `judge` after this decision commits, beside the observing
    /// reviewer contexts.
    pub(crate) fn set_judge(&mut self, judge: super::shadow::JudgeRead) {
        self.judge = Some(judge);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The record's submission digest: the submitted command, hashed.
fn submission_digest(command: &str) -> String {
    text_digest(command)
}

/// `sha256:<hex>` of `text`.
pub(crate) fn text_digest(text: &str) -> String {
    format!("sha256:{}", hex(&Sha256::digest(text.as_bytes())))
}

fn pool_words(council: &CouncilConfig) -> (&'static str, &'static str) {
    (
        match council.pool_method {
            CouncilPoolMethod::Linear => "linear",
            CouncilPoolMethod::LogLinear => "loglinear",
        },
        match council.pool_weights {
            CouncilPoolWeights::Uniform => "uniform",
            CouncilPoolWeights::Mass => "mass",
        },
    )
}

/// One read's answer to one question, as the ledger stores it: each
/// option's log probability, and its probability renormalized over the
/// options.
pub(crate) fn read_question(id: &str, answer: &ReadAnswer) -> CouncilQuestion {
    let options = |logprobs: &mut dyn Iterator<Item = (&String, &f64)>, mass: f64| {
        logprobs
            .map(|(o, lp)| CouncilOption { option: o.clone(), logprob: *lp, probability: (lp - mass).exp() })
            .collect::<Vec<_>>()
    };
    match answer {
        ReadAnswer::Choice(c) => CouncilQuestion {
            question_id: id.to_string(),
            mass: c.mass,
            confidence: Some(c.confidence),
            options: options(&mut c.logprobs.iter(), c.mass),
        },
        ReadAnswer::Score(c) => CouncilQuestion {
            question_id: id.to_string(),
            mass: c.mass,
            confidence: Some(c.confidence),
            options: options(&mut c.logprobs.iter(), c.mass),
        },
        ReadAnswer::Noul(c) => CouncilQuestion {
            question_id: id.to_string(),
            mass: c.mass,
            confidence: None,
            options: options(&mut c.logprobs.iter(), c.mass),
        },
    }
}

fn pooled_rows(response: &DecisionResponse) -> Vec<CouncilPooled> {
    let mut rows = Vec::new();
    for (q, answer) in &response.answers {
        let mut push = |option: &str, probability: f64| {
            rows.push(CouncilPooled { question_id: q.clone(), option: option.to_string(), probability })
        };
        match answer {
            PooledAnswer::Choice(c) => c.probabilities.iter().for_each(|(o, p)| push(o, *p)),
            PooledAnswer::Score(c) => c.probabilities.iter().for_each(|(o, p)| push(o, *p)),
            PooledAnswer::Noul(c) => {
                push("yes", c.noul);
                push("no", 1.0 - c.noul);
            }
        }
    }
    rows
}

/// What the gate knows about the server when a decision ends.
enum Seen<'a> {
    /// `prepare` failed: no identity, no spec id.
    Nothing,
    /// The server was prepared but sent no usable response.
    Prepared(&'a Prepared),
    /// A decoded response.
    Answered(&'a Prepared, &'a DecisionResponse),
}

/// The reviewer contexts and case state a verdict carries to its record and its
/// observation.
struct Carried {
    chain: ReviewerContextChain,
    state: serde_json::Value,
    /// The decision's slot waits at the council server's endpoint.
    waits: SlotWaits,
}

#[allow(clippy::too_many_arguments)]
fn build_verdict(
    caller: &KjCaller,
    case: &CaseInput,
    council: &CouncilConfig,
    spec: &CouncilSpec,
    seen: Seen<'_>,
    classification: Classification,
    elapsed: Duration,
    carried: Carried,
) -> JudgeVerdict {
    let (outcome, miss_cause) = classification.outcome.recorded();
    let (pool_method, pool_weights) = pool_words(council);
    let server = match &seen {
        Seen::Answered(_, r) => CouncilServer {
            model: r.identity.model.clone(),
            weight_hash: r.identity.weight_hash.clone(),
            tokenizer_hash: r.identity.tokenizer_hash.clone(),
            template: r.identity.template.clone(),
            engine: r.identity.engine.clone(),
        },
        Seen::Prepared(p) => CouncilServer {
            model: p.identity.model.clone(),
            weight_hash: p.identity.weight_hash.clone(),
            tokenizer_hash: p.identity.tokenizer_hash.clone(),
            template: p.identity.template.clone(),
            engine: p.identity.engine.clone(),
        },
        // The schema holds these NOT NULL; an empty string is the identity
        // nobody reported, and the miss cause says why.
        Seen::Nothing => CouncilServer {
            model: String::new(),
            weight_hash: String::new(),
            tokenizer_hash: String::new(),
            template: String::new(),
            engine: String::new(),
        },
    };
    let spec_id = match &seen {
        Seen::Answered(p, _) | Seen::Prepared(p) => p.spec_id.to_string(),
        Seen::Nothing => String::new(),
    };
    let (reads, pooled, control_text, queue_ms) = match &seen {
        Seen::Answered(prepared, response) => {
            let reads = response
                .reads
                .iter()
                .map(|read| {
                    let prepared_context =
                        read.context.and_then(|i| prepared.read_context(i));
                    let expected = prepared_context.map(|c| c.head.to_string());
                    // The record names the kaijutsu context, not the id
                    // the server holds its seat under.
                    let context_id = match prepared_context {
                        Some(c) => Some(c.context_id.as_bytes().to_vec()),
                        None => read.context.map(|i| i.to_string().into_bytes()),
                    };
                    CouncilRead {
                        context_id,
                        snapshot: read.snapshot.as_ref().map(|s| s.to_string()).unwrap_or_default(),
                        expected_head: expected,
                        rendered_hash: read.rendered_hash.to_string(),
                        questions: read.answers.iter().map(|(q, a)| read_question(q, a)).collect(),
                        described: read
                            .described
                            .iter()
                            .flatten()
                            .map(|(q, body)| CouncilDescribed { question_id: q.clone(), body: body.clone() })
                            .collect(),
                    }
                })
                .collect();
            let control = response
                .signals
                .iter()
                .flat_map(|s| s.control_text.iter())
                .map(|hit| CouncilControlText { location: hit.r#where.clone(), token: hit.token.clone() })
                .collect();
            (reads, pooled_rows(response), control, queue_ms(&carried.waits, response.queue_ms))
        }
        Seen::Prepared(_) | Seen::Nothing => (Vec::new(), Vec::new(), Vec::new(), queue_ms(&carried.waits, None)),
    };
    let threshold = classification.threshold.as_ref().map(|t| RecordedThreshold {
        allow_at: t.allow_at,
        mass_floor: t.mass_floor,
        require_agree: council.require_agree_for(&spec.name),
    });
    let verdict = classification.verdict.as_ref();
    // A miss is never an answer, so its signal carries no probability; the
    // record keeps whatever numbers the server sent.
    let p_allow = match classification.outcome {
        Outcome::Miss(_) => None,
        _ => verdict.and_then(|v| v.p(pass_option(spec.case, council.mode))),
    };
    let bump_flavor = match &classification.outcome {
        Outcome::Bump(flavor) => Some(flavor.clone()),
        _ => None,
    };
    let record = NewCouncilDecision {
        request_id: None,
        context_id: caller.inv.context_id.map(|c| c.as_bytes().to_vec()).unwrap_or_default(),
        principal_id: caller.inv.principal_id.as_bytes().to_vec(),
        submission_digest: submission_digest(&case.text),
        spec_id,
        spec_name: spec.name.clone(),
        server: server.clone(),
        pool_method: pool_method.to_string(),
        pool_weights: pool_weights.to_string(),
        threshold,
        deadline_ms: council.deadline_ms as i64,
        outcome,
        miss_cause: miss_cause.clone(),
        agreement: verdict.map(|v| CouncilAgreement { agree: v.agree, spread: v.spread }),
        queue_ms,
        ms: elapsed.as_millis() as i64,
        house_rules_head: match &seen {
            Seen::Answered(p, _) | Seen::Prepared(p) => p.house_rules().map(|c| c.head.to_string()),
            Seen::Nothing => None,
        },
        bump_flavor,
        seat_bump: None,
        advisory: false,
        reads,
        pooled,
        control_text,
    };
    let rubric = classification.rubric.iter().map(|(q, c)| format!("{q}={c}")).collect::<Vec<_>>().join(", ");
    let label = match &classification.outcome {
        Outcome::Miss(cause) => format!("miss: {cause}"),
        Outcome::Bump(flavor) => format!("bump: {flavor}"),
        other => other_word(other).to_string(),
    };
    let signal = NewSignal {
        source_kind: SignalSourceKind::Council,
        source_id: Some(spec.name.clone()),
        model_id: (!server.model.is_empty()).then(|| server.model.clone()),
        weight_hash: (!server.weight_hash.is_empty()).then(|| server.weight_hash.clone()),
        stmt_seq: None,
        cmd_seq: None,
        label: Some(if rubric.is_empty() || matches!(classification.outcome, Outcome::Miss(_)) {
            label
        } else {
            format!("{label}: {rubric}")
        }),
        score: p_allow,
        verdict: if classification.outcome == Outcome::Allow { SignalVerdict::Allow } else { SignalVerdict::Escalate },
    };
    let note = match (&classification.outcome, verdict) {
        (Outcome::Miss(cause), _) => format!("council ({}) gave no answer: {cause}", spec.name),
        (other, Some(v)) => format!(
            "council ({}) answered {}: {}{}",
            spec.name,
            other_word(other),
            if rubric.is_empty() { String::new() } else { format!("{rubric}; ") },
            v.probabilities.iter().map(|(o, p)| format!("p({o})={p:.3}")).collect::<Vec<_>>().join(", ")
        ),
        (other, None) => format!("council ({}) answered {}", spec.name, other_word(other)),
    };
    JudgeVerdict {
        for_a_person: false,
        spec: spec.name.clone(),
        outcome: classification.outcome,
        p_allow,
        record,
        signal,
        member_signals: Vec::new(),
        note,
        skipped: carried.chain.skipped,
        observing: carried.chain.observing,
        origin: caller.inv.context_id.map(crate::llm::session::Origin::context),
        policy: crate::kj::gate_policy::JudgePolicy {
            mode: council.mode, bump_limit: council.bump_limit, escalate: council.escalate,
        },
        council: Some(council.clone()),
        state: carried.state,
        report: None,
        decide_span: None,
        programs: Vec::new(),
        rubric: classification.rubric,
        bump: None,
        reads: String::new(),
        bump_history: Vec::new(),
        earlier_reasons: Vec::new(),
        escalation: None,
        undo: None,
        judge: None,
        assessment: None,
        evidence: None,
        allow_by: None,
        held: Default::default(),
        vibe: None,
    }
}

fn other_word(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Allow => "allow",
        Outcome::Ask => "ask",
        Outcome::Report => "report",
        Outcome::Bump(_) => "bump",
        Outcome::Miss(_) => "miss",
    }
}

/// Ask the council once about `submission` and return its verdict. Every
/// failure is a verdict too: a miss with its cause, including a cause
/// found before any server is asked (`chain`: a reviewer chain that could
/// not be walked, or a slot that names no council server). With `[council] house_rules` on, the
/// decision also reads the house rules of the caller's workspace. Runs with no database
/// lock held; `deadline_ms` bounds preparing the server and the decision
/// call together.
pub(crate) async fn decide(
    kernel: &crate::Kernel,
    caller: &KjCaller,
    case: CaseInput,
    council: &CouncilConfig,
    spec: &CouncilSpec,
    chain: Result<ReviewerContextChain, String>,
) -> JudgeVerdict {
    let span = tracing::info_span!(
        "council.decide",
        council.spec = %spec.name,
        council.outcome = tracing::field::Empty,
        council.miss_cause = tracing::field::Empty,
        council.p_allow = tracing::field::Empty,
        council.p_ask = tracing::field::Empty,
        council.p_report = tracing::field::Empty,
        council.p_proceed = tracing::field::Empty,
        council.bump_flavor = tracing::field::Empty,
        council.agree = tracing::field::Empty,
        council.spread = tracing::field::Empty,
        council.model = tracing::field::Empty,
        council.weight_hash = tracing::field::Empty,
        council.engine = tracing::field::Empty,
        council.tokenizer_hash = tracing::field::Empty,
        council.template = tracing::field::Empty,
        council.spec_id = tracing::field::Empty,
        council.report_stop = tracing::field::Empty,
        council.house_rules_head = tracing::field::Empty,
        council.deadline_ms = council.deadline_ms,
        council.prepare_ms = tracing::field::Empty,
        council.ms = tracing::field::Empty,
        council.server_ms = tracing::field::Empty,
        council.queue_ms = tracing::field::Empty,
        context.id = tracing::field::Empty,
        principal.id = %caller.inv.principal_id,
        actor.id = %caller.inv.actor_id,
    );
    if let Some(context) = caller.inv.context_id {
        span.record("context.id", context.to_string());
    }
    let mut verdict = decide_inner(kernel, caller, case, council, spec, chain).instrument(span.clone()).await;
    span.record("council.outcome", other_word(&verdict.outcome));
    if let Outcome::Miss(cause) = &verdict.outcome {
        span.record("council.miss_cause", cause.as_str());
    }
    let bump_flavor = verdict.record.bump_flavor.as_deref().unwrap_or("");
    if !bump_flavor.is_empty() {
        span.record("council.bump_flavor", bump_flavor);
    }
    let house_rules_head = verdict.record.house_rules_head.as_deref().unwrap_or("none");
    span.record("council.house_rules_head", house_rules_head);
    tracing::info!(
        target: "kaijutsu::council",
        spec = %spec.name,
        outcome = other_word(&verdict.outcome),
        p_allow = verdict.p_allow,
        bump_flavor,
        house_rules_head,
        reads = %verdict.reads,
        context_id = %caller.inv.context_id.map(|c| c.to_string()).unwrap_or_default(),
        "{}",
        verdict.note
    );
    if verdict.report.is_some() {
        verdict.decide_span = Some(span);
    }
    verdict
}

async fn decide_inner(
    kernel: &crate::Kernel,
    caller: &KjCaller,
    case: CaseInput,
    council: &CouncilConfig,
    spec: &CouncilSpec,
    chain: Result<ReviewerContextChain, String>,
) -> JudgeVerdict {
    let span = tracing::Span::current();
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(council.deadline_ms);
    let state = case.state.clone();
    let missed =
        |cause: String| Classification { outcome: Outcome::Miss(cause), threshold: None, verdict: None, rubric: Vec::new() };
    let chain = match chain {
        Ok(chain) => chain,
        Err(cause) => {
            let carried = Carried { chain: ReviewerContextChain::default(), state, waits: SlotWaits::default() };
            return build_verdict(caller, &case, council, spec, Seen::Nothing, missed(cause), started.elapsed(), carried);
        }
    };
    let labels = chain.decision_labels(council, spec);
    let carried = Carried { chain, state, waits: SlotWaits::default() };
    let seat = caller.inv.context_id.filter(|_| council.house_rules);
    let prepared = match prepare_within(kernel, council, &spec.name, &labels, seat, &[], deadline, &carried.waits).await {
        Ok(prepared) => prepared,
        Err(cause) => {
            span.record("council.prepare_ms", started.elapsed().as_millis() as u64);
            return build_verdict(caller, &case, council, spec, Seen::Nothing, missed(cause), started.elapsed(), carried);
        }
    };
    span.record("council.prepare_ms", started.elapsed().as_millis() as u64);
    span.record("council.model", prepared.identity.model.as_str());
    span.record("council.spec_id", prepared.spec_id.as_str());
    let pass = pass_option(spec.case, council.mode);
    // A shell spec that names any rubric question decides by the rubric, so
    // it must carry all of it.
    let declares_rubric = prepared.spec.questions.iter().any(|q| RUBRIC.iter().any(|(id, _)| q.id == *id));
    if let Some(cause) = spec_lacks_pass(&prepared.spec, pass).or_else(|| match spec.case {
        CouncilCase::Shell if !declares_rubric => None,
        CouncilCase::Shell | CouncilCase::Program => spec_lacks_rubric(&prepared.spec),
    }) {
        return build_verdict(caller, &case, council, spec, Seen::Prepared(&prepared), missed(cause), started.elapsed(), carried);
    }

    let request = decision_request(&prepared, council, carried.state.clone());
    let asked = Instant::now();
    let edge = crate::llm::session::edge_headers(caller.inv.context_id.map(crate::llm::session::Origin::context));
    let answer = ask_within(kernel, &prepared, &request, council, deadline, &carried.waits, edge).await;
    let elapsed = asked.elapsed();
    span.record("council.ms", elapsed.as_millis() as u64);
    let response = match answer {
        Ok(response) => response,
        Err(cause) => {
            return build_verdict(caller, &case, council, spec, Seen::Prepared(&prepared), missed(cause), elapsed, carried);
        }
    };

    let classification = classify_case(&request, &response, council, &spec.name, spec.case);
    span.record("council.weight_hash", response.identity.weight_hash.as_str());
    span.record("council.engine", response.identity.engine.as_str());
    span.record("council.tokenizer_hash", response.identity.tokenizer_hash.as_str());
    span.record("council.template", response.identity.template.as_str());
    if let Some(ms) = response.ms {
        span.record("council.server_ms", ms);
    }
    span.record("council.queue_ms", queue_ms(&carried.waits, response.queue_ms));
    if let Some(v) = &classification.verdict {
        for (option, field) in [
            ("allow", "council.p_allow"),
            ("ask", "council.p_ask"),
            ("report", "council.p_report"),
            ("proceed", "council.p_proceed"),
        ] {
            if let Some(p) = v.p(option) {
                span.record(field, p);
            }
        }
        span.record("council.agree", v.agree);
        span.record("council.spread", v.spread);
    }
    let mut reported = None;
    if classification.outcome == Outcome::Report {
        let answers: Vec<serde_json::Value> = response
            .reads
            .iter()
            .map(|read| {
                let label = read.context.and_then(|i| prepared.read_context(i).map(|c| c.label.clone()));
                let probabilities = match read.answers.get(VERDICT) {
                    Some(ReadAnswer::Choice(c)) => serde_json::json!(c.probabilities),
                    _ => serde_json::Value::Null,
                };
                serde_json::json!({"context": read.context, "label": label, "verdict": probabilities})
            })
            .collect();
        reported = Some(ReportedAnswers {
            submission: case.text.clone(),
            answers: serde_json::Value::Array(answers),
        });
    }
    let bump = match &classification.outcome {
        Outcome::Bump(flavor) => {
            Some(BumpReason {
                flavor: flavor.clone(),
                guidance: bump_guidance(&prepared.spec, flavor),
                undo: undo_sentence(&prepared.spec, &response),
            })
        }
        _ => None,
    };
    let reads = if classification.outcome == Outcome::Allow { String::new() } else { reads_note(&prepared, &response) };
    let mut verdict =
        build_verdict(caller, &case, council, spec, Seen::Answered(&prepared, &response), classification, elapsed, carried);
    verdict.report = reported;
    verdict.undo = undo_sentence(&prepared.spec, &response);
    verdict.bump = bump;
    verdict.reads = reads;
    verdict
}

/// Each read's own choice answers in spec order, named by the context's
/// label: which context dissented from a decision that did not allow.
fn reads_note(prepared: &Prepared, response: &DecisionResponse) -> String {
    response
        .reads
        .iter()
        .map(|read| {
            let label = read
                .context
                .and_then(|i| prepared.read_context(i).map(|c| c.label.clone()))
                .unwrap_or_else(|| read.context.map_or_else(|| "spec".into(), |i| i.to_string()));
            let answers: Vec<String> = prepared
                .spec
                .questions
                .iter()
                .filter_map(|q| match read.answers.get(&q.id) {
                    Some(ReadAnswer::Choice(c)) => Some(format!("{}={}", q.id, c.choice)),
                    _ => None,
                })
                .collect();
            format!("{label}: {}", answers.join(" "))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Why a spec cannot decide a gate ask, when it cannot: the gate acts on a
/// [`VERDICT`] choice with a pass option (`pass`, from [`pass_option`]), and
/// a spec without one would only ever miss. A bumper's `proceed` also needs
/// another option: every other option is a bump flavor, and a spec with
/// none could only pass or miss.
fn spec_lacks_pass(spec: &Spec, pass: &str) -> Option<String> {
    match spec.questions.iter().find(|q| q.id == VERDICT).map(|q| &q.kind) {
        Some(QuestionKind::Choice { options }) if options.iter().any(|(o, _)| o == pass) => {
            if pass == "proceed" && options.len() < 2 {
                Some(format!("spec {} has no option to bump with besides `proceed` on its `{VERDICT}` choice", spec.name))
            } else {
                None
            }
        }
        Some(_) => Some(format!("spec {} has no `{pass}` option on its `{VERDICT}` choice", spec.name)),
        None => Some(format!("spec {} has no `{VERDICT}` choice", spec.name)),
    }
}

/// What a bump tells the seat: the flavor and the guidance for it. A flavor
/// that is a verdict option gets that option's `means` text from the spec; a
/// rubric flavor gets guidance for each answer that held it.
fn bump_guidance(spec: &Spec, flavor: &str) -> String {
    let option_means = choice_means(spec, VERDICT, flavor);
    if let Some(means) = option_means {
        return means;
    }
    flavor
        .split(", ")
        .map(|held| match held {
            "originals=changes" => "it changes a database or system state with no backup: back it up or work on a copy first.".to_string(),
            "network=other" => "it reaches the network beyond installing packages: stay local.".to_string(),
            "reads_disagree" => "the council's reads disagree about whether it is safe.".to_string(),
            other => format!("the council did not accept {other}."),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The pooled `undo` read as a sentence: the option, its probability, and
/// what the spec says it means. `None` when the spec or the answer has no
/// `undo` choice.
fn undo_sentence(spec: &Spec, response: &DecisionResponse) -> Option<String> {
    let PooledAnswer::Choice(pooled) = response.answers.get(UNDO)? else { return None };
    let p = pooled.probabilities.get(&pooled.choice).copied().unwrap_or(0.0);
    let means = choice_means(spec, UNDO, &pooled.choice)?;
    Some(format!("The council reads it as {} (p {p:.2}): it {means}.", pooled.choice))
}

/// What the option `option` of the choice question `question` means, as
/// the spec says. `None` when the spec has no such choice or option.
fn choice_means(spec: &Spec, question: &str, option: &str) -> Option<String> {
    spec.questions.iter().find_map(|q| match &q.kind {
        QuestionKind::Choice { options } if q.id == question => options.iter().find(|(o, _)| o == option).map(|(_, means)| means.clone()),
        _ => None,
    })
}

/// Why a program spec cannot decide, when it cannot: the gate decides a
/// program from the [`RUBRIC`] choices.
pub(crate) fn spec_lacks_rubric(spec: &Spec) -> Option<String> {
    RUBRIC.iter().find_map(|(id, ok)| match spec.questions.iter().find(|q| q.id == *id).map(|q| &q.kind) {
        Some(QuestionKind::Choice { options }) if ok.iter().all(|o| options.iter().any(|(k, _)| k == o)) => None,
        Some(_) => Some(format!("spec {} has no `{id}` choice with the options {}", spec.name, ok.join(", "))),
        None => Some(format!("spec {} has no `{id}` choice", spec.name)),
    })
}

/// Whether a gate ask is one the council may decide: the shell gate, or the
/// gate-policy ask on `shell_write` that the RPC shell paths open. Another
/// hook's ask, a result review, and a `kj` verb are never the council's.
#[cfg(test)]
pub(crate) fn eligible(spec: &GateSpec) -> bool {
    eligible_action(spec, None)
}

/// [`eligible`] extended with an optional typed [`JudgedAction`]. Hard denials
/// and person holds (`Origin::Drift`, `Origin::Board`, `Origin::KjVerb`,
/// `Origin::ConsoleAssist`, `Origin::HookResult`, `Origin::Refusal`) remain
/// strictly ineligible even when a `JudgedAction` is attached.
pub(crate) fn eligible_action(
    spec: &GateSpec,
    judged_action: Option<&super::tool_action::JudgedAction>,
) -> bool {
    match spec.origin {
        Origin::ShellGate => true,
        Origin::Hook => {
            (spec.hook_id.as_deref() == Some(crate::mcp::error::GATE_POLICY_SUBJECT)
                && spec.tool == SHELL)
                || judged_action.is_some()
        }
        Origin::HookResult
        | Origin::KjVerb
        | Origin::Drift
        | Origin::Refusal
        | Origin::Board
        | Origin::ConsoleAssist => false,
    }
}

/// The shell spec the council reads a submission under.
pub(crate) fn shell_spec(council: &CouncilConfig) -> Option<&CouncilSpec> {
    council.specs.iter().find(|s| s.case == CouncilCase::Shell)
}

/// The backend and model of the `role` slot of `seat`. `None` when the seat
/// has no context character or no `role` slot: the character the slots
/// were copied from is not read again.
pub(crate) fn seat_slot_backend(
    db: &crate::kernel_db::KernelDb,
    seat: ContextId,
    role: &str,
) -> crate::kernel_db::KernelDbResult<Option<(crate::kernel_db::BackendRow, String)>> {
    let crate::model_resolution::RoleSlot::Slot(bound) = crate::model_resolution::role_slot(db, seat, role)? else {
        return Ok(None);
    };
    let backend = db.list_backends()?.into_iter().find(|b| b.backend_id == bound.slot.backend_id).ok_or_else(|| {
        crate::kernel_db::KernelDbError::Validation(format!(
            "context {} slot {role} names a backend that does not exist",
            bound.context
        ))
    })?;
    Ok(Some((backend, bound.slot.model)))
}

/// A council server a slot names, and the served model the slot names
/// on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlotServer {
    pub(crate) server: String,
    /// A served model's `model` or alias.
    pub(crate) model: String,
}

/// The council server a slot on `backend` names, with the slot's `model`:
/// the backend's `base_url` when its kind is `council`. `Err` says why it names
/// none.
pub(crate) fn council_address(backend: &crate::kernel_db::BackendRow, model: &str) -> Result<SlotServer, String> {
    match (backend.kind.as_str(), &backend.base_url) {
        ("council", Some(url)) => Ok(SlotServer { server: url.clone(), model: model.to_string() }),
        ("council", None) => Err(format!("backend {} has no base URL, so it names no council server", backend.name)),
        (kind, _) => Err(format!("backend {} is kind {kind}, not council, so it is not a council server", backend.name)),
    }
}

/// The council server and served model for `seat`'s gate decisions when its
/// bound guardian character runs on a council backend. `None` when no guardian
/// is bound, so the seat has no council. `Some(Err)` is a miss cause.
fn bound_council_server(
    db: &crate::kernel_db::KernelDb,
    seat: ContextId,
    config_fallback: Option<(&str, &str)>,
) -> crate::kernel_db::KernelDbResult<Option<Result<SlotServer, String>>> {
    use crate::model_resolution::GuardianLookup;
    match crate::model_resolution::resolve_guardian_with_config(db, seat, config_fallback)? {
        GuardianLookup::None => Ok(None),
        GuardianLookup::Misconfigured { reason, .. } => Ok(Some(Err(reason))),
        GuardianLookup::Resolved(g) => match (g.backend_kind, g.backend_url) {
            (crate::llm::BackendKind::Council, Some(server)) => {
                Ok(Some(Ok(SlotServer { server, model: g.model })))
            }
            (crate::llm::BackendKind::Council, None) => Ok(Some(Err(format!(
                "guardian `{}` backend {} has no base URL, so it names no council server",
                g.guardian_name, g.backend
            )))),
            (kind, _) => Ok(Some(Err(format!(
                "guardian `{}` backend {} is kind {}, not council, so it is not a council server",
                g.guardian_name, g.backend, kind.as_str()
            )))),
        },
    }
}

/// Where the gate's decisions for a seat go.
#[allow(clippy::large_enum_variant)] // NoCouncil vs Council(CouncilConfig, ...); short-lived routing decision
pub(crate) enum SeatRoute {
    /// The seat has no bound guardian: the gate decides without a council.
    NoCouncil,
    /// The council routed to the server the guardian names, and the reviewer
    /// chain of the actor.
    Council(CouncilConfig, Result<ReviewerContextChain, String>),
}

/// Where the gate's decisions for `seat` go and what they read along the
/// reviewer chain of `actor`. `Err` is a fault reading the seat's binding.
pub(crate) fn seat_route_with_fallback(
    db: &crate::kernel_db::KernelDb,
    council: &CouncilConfig,
    seat: ContextId,
    actor: Option<PrincipalId>,
    config_fallback: Option<(&str, &str)>,
) -> Result<SeatRoute, String> {
    let bound = bound_council_server(db, seat, config_fallback)
        .map_err(|e| format!("the council could not read the seat's binding: {e} (fail-closed — a database fault, not a decision)"))?;
    Ok(match bound {
        None => SeatRoute::NoCouncil,
        Some(Ok(slot)) => SeatRoute::Council(
            CouncilConfig { server: slot.server, model: Some(slot.model), ..council.clone() },
            match actor {
                Some(actor) => super::reviewer_contexts::reviewer_context_chain(db, council, seat, actor),
                None => Err(format!("context {} has no performer", seat.short())),
            },
        ),
        Some(Err(cause)) => SeatRoute::Council(council.clone(), Err(cause)),
    })
}

/// Why the council does not decide this submission, or `None` when it does:
/// the gate's own layers decide every statement, an earlier ask holds the
/// submission, or the approval worker has not finished an approved run of
/// it. Read before the council is consulted, and again after it answers,
/// because a rule or an answer can arrive while the council reads. `Err` is
/// a fault reading the gate's own state.
pub(crate) fn decided_without_council(
    db: &crate::kernel_db::KernelDb,
    spec: &GateSpec,
    caller: &KjCaller,
    layers: Layers<'_>,
    scripted: &std::collections::HashSet<usize>,
) -> Result<Option<String>, String> {
    let mut policy = crate::kj::gate_policy::evaluate(db, spec, crate::kj::gate_policy::RuleCaller::of(caller), layers)
        .map_err(|e| format!("the council could not read the gate rules: {e} (fail-closed — a ledger fault, not a decision)"))?;
    crate::kj::gate::uncover_script_statements(db, &mut policy, spec, caller.inv.actor_id, scripted);
    let undecided = policy
        .per_statement
        .iter()
        .any(|v| matches!(v, PolicyVerdict::Uncovered | PolicyVerdict::Ask(_)));
    if policy.verdict() != AskVerdict::Escalate || !undecided {
        return Ok(Some("the gate's rules decide this submission".to_string()));
    }
    let held = crate::kj::gate::ask_holding_submission(db, spec, caller)
        .map_err(|e| format!("the council could not check for an earlier ask: {e} (fail-closed — a ledger fault, not a decision)"))?;
    if let Some(request_id) = held {
        return Ok(Some(format!("an earlier ask ({request_id}) still holds this submission")));
    }
    let running = crate::kj::gate::approved_run_unsettled(db, spec, caller).map_err(|e| {
        format!("the council could not read approved runs of this command: {e} (fail-closed — a ledger fault, not a decision)")
    })?;
    if let Some(request_id) = running {
        return Ok(Some(format!("the approval worker has not finished running this command ({request_id})")));
    }
    Ok(None)
}

/// The verdict a model judge's decision leaves, shaped as a council
/// decision's so the gate acts on it and records it the same way: the
/// judge's spec name ([`super::guardian::JudgeKind::spec`]), the slot's
/// model as the server model, its backend as the engine, and the digest of
/// the instructions it read as the spec id. A decisions judge's
/// probabilities are recorded as the pooled `verdict`.
/// `held` is what the judge read, which the run must still
/// hold when it runs.
pub(crate) fn model_judge_verdict(
    caller: &KjCaller,
    case: CaseInput,
    mut judged: super::guardian::Judged,
    policy: crate::kj::gate_policy::JudgePolicy,
    held: super::programs::RunCheck,
) -> JudgeVerdict {
    use super::guardian::Answer;
    let spec = judged.kind.spec();
    let panel = match &judged.answer {
        Some(Answer::Panel(panel)) => Some(panel.as_ref()),
        _ => None,
    };
    let noun = match panel.and_then(super::panel::Panel::decided_by_reviewer) {
        Some(_) => super::guardian::JudgeKind::Guardian.noun(),
        None => judged.kind.noun(),
    };
    let name = judged.name();
    let bump = if judged.outcome == Outcome::Ask && policy.mode != JudgeMode::Gatekeeper {
        match &judged.answer {
            Some(Answer::Assessment(a)) if a.outcome == super::guardian::Verdict::Deny => Some(a.rationale.trim().to_string()),
            Some(Answer::Panel(panel)) => panel.ruling.refusal.clone(),
            _ => None,
        }.map(|guidance| {
            let doubt = panel.is_some_and(|panel| panel.ruling.doubt);
            let flavor = if doubt { DOUBT } else { spec };
            BumpReason { flavor: flavor.to_string(), guidance, undo: None }
        })
    } else { None };
    if let Some(bump) = &bump {
        judged.outcome = Outcome::Bump(bump.flavor.clone());
    }
    let (outcome, miss_cause) = judged.outcome.recorded();
    let record = NewCouncilDecision {
        request_id: None,
        context_id: caller.inv.context_id.map(|c| c.as_bytes().to_vec()).unwrap_or_default(),
        principal_id: caller.inv.principal_id.as_bytes().to_vec(),
        submission_digest: submission_digest(&case.text),
        spec_id: judged.policy_digest.clone(),
        spec_name: spec.to_string(),
        server: CouncilServer {
            model: judged.model.clone(),
            weight_hash: String::new(),
            tokenizer_hash: String::new(),
            template: String::new(),
            engine: judged.backend.clone(),
        },
        pool_method: "none".into(),
        pool_weights: "none".into(),
        threshold: None,
        deadline_ms: judged.deadline_ms as i64,
        outcome,
        miss_cause,
        agreement: None,
        queue_ms: 0,
        ms: judged.elapsed.as_millis() as i64,
        house_rules_head: None,
        bump_flavor: bump.as_ref().map(|b| b.flavor.clone()),
        seat_bump: None,
        advisory: false,
        reads: Vec::new(),
        pooled: panel.map(super::panel::Panel::pooled).unwrap_or_default(),
        control_text: Vec::new(),
    };
    let word = other_word(&judged.outcome);
    let mut note = match (&judged.outcome, &judged.answer) {
        (Outcome::Miss(cause), _) => format!("{noun} ({name}) gave no answer: {cause}"),
        (_, Some(a)) => format!("{noun} ({name}) answered {word}: {}", a.summary()),
        (_, None) => format!("{noun} ({name}) answered {word}"),
    };
    let retry_note = if judged.attempts > 1 {
        format!(" ({} attempts in {} ms)", judged.attempts, judged.elapsed.as_millis())
    } else {
        String::new()
    };
    note.push_str(&retry_note);
    if let Some(panel) = panel {
        note.push_str(&format!("\n\nJudges asked:\n{}", panel.detail()));
    }
    let member_signals: Vec<NewSignal> = panel
        .map(|panel| {
            panel
                .judges()
                .into_iter()
                .map(|(guardian, model, runs, line)| NewSignal {
                    source_kind: SignalSourceKind::Council,
                    source_id: Some(guardian),
                    model_id: Some(model),
                    weight_hash: None,
                    stmt_seq: None,
                    cmd_seq: None,
                    label: Some(line),
                    score: None,
                    verdict: if runs { SignalVerdict::Allow } else { SignalVerdict::Escalate },
                })
                .collect()
        })
        .unwrap_or_default();
    let label = match (&judged.outcome, &judged.answer) {
        (Outcome::Miss(cause), _) => format!("miss: {cause}"),
        (_, Some(Answer::Assessment(a))) => {
            format!("{word}: {} risk, authorization {}", a.risk_level.as_str(), a.user_authorization.as_str())
        }
        (_, Some(Answer::Panel(panel))) => format!("{word}: {}", panel.headline()),
        (_, None) => word.to_string(),
    };
    let signal = NewSignal {
        source_kind: SignalSourceKind::Council,
        source_id: Some(spec.to_string()),
        model_id: Some(name.clone()),
        weight_hash: None,
        stmt_seq: None,
        cmd_seq: None,
        label: Some(label),
        score: None,
        verdict: if judged.outcome == Outcome::Allow { SignalVerdict::Allow } else { SignalVerdict::Escalate },
    };
    let report = (judged.outcome == Outcome::Report).then(|| ReportedAnswers {
        submission: case.text.clone(),
        answers: match &judged.answer {
            Some(Answer::Assessment(a)) => {
                serde_json::json!({"guardian": name, "risk_level": a.risk_level.as_str(), "rationale": a.rationale})
            }
            Some(Answer::Panel(panel)) => {
                serde_json::json!({"decisions": name, "reason": panel.headline(), "judges": panel.detail()})
            }
            None => serde_json::Value::Null,
        },
    });
    let allow_by = match &judged.answer {
        Some(Answer::Assessment(a)) => Some(format!("by {name} at {} risk{retry_note}", a.risk_level.as_str())),
        Some(Answer::Panel(panel)) => {
            panel.ruling.assessment.as_ref().map(|a| format!("by {name} at {} risk{retry_note}", a.risk_level.as_str()))
        }
        None => None,
    };
    let assessment = judged.assessment().cloned();
    let evidence = judged.evidence.clone();
    JudgeVerdict {
        for_a_person: panel.is_some_and(|panel| panel.ruling.for_a_person),
        spec: spec.to_string(),
        outcome: judged.outcome,
        p_allow: None,
        reads: String::new(),
        record,
        signal,
        member_signals,
        note,
        skipped: Vec::new(),
        observing: Vec::new(),
        origin: None,
        policy,
        council: None,
        state: case.state,
        report,
        decide_span: None,
        programs: Vec::new(),
        rubric: Vec::new(),
        bump,
        bump_history: Vec::new(),
        earlier_reasons: Vec::new(),
        undo: None,
        escalation: None,
        judge: None,
        assessment,
        evidence,
        allow_by,
        held,
        vibe: judged.vibe,
    }
}

/// Who judges a context's gate asks.
enum GateJudge {
    /// The council, on the server the bound guardian character's model names.
    Council(CouncilConfig, crate::model_resolution::ResolvedGuardian),
    /// A model judge on the bound guardian character: chat guardian or decisions judge.
    Model(super::guardian::JudgeKind, crate::kj::gate_policy::GuardianConfig, crate::model_resolution::ResolvedGuardian, super::panel::Bench),
    /// A guardian character is bound, but cannot judge right now (retired, no model, etc.).
    Misconfigured {
        guardian_name: String,
        source: crate::model_resolution::GuardianSource,
        reason: String,
    },
}

/// The model judge for a guardian character on a backend of `kind`, or `None`
/// for a council server, whose pooled decisions the council path classifies.
/// Every chat backend is a guardian; a `decisions` backend is the decisions
/// judge.
fn model_judge(kind: crate::llm::BackendKind) -> Option<super::guardian::JudgeKind> {
    use super::guardian::JudgeKind;
    use crate::llm::BackendKind;
    match kind {
        BackendKind::Council => None,
        BackendKind::Decisions => Some(JudgeKind::Decisions),
        BackendKind::Anthropic
        | BackendKind::DeepSeek
        | BackendKind::Alibaba
        | BackendKind::OpenAi
        | BackendKind::OpenAiChat
        | BackendKind::OpenAiResponses
        | BackendKind::ChatGpt
        | BackendKind::Gemini => Some(JudgeKind::Guardian),
        #[cfg(any(test, feature = "test-mock"))]
        BackendKind::Mock => Some(JudgeKind::Guardian),
    }
}

/// The guardians `[guardian]` names beside the bound decisions guardian
/// `bound`. The context's own performer is left out of `also`, and as
/// reviewer it is one that cannot be asked: no character judges itself.
pub(crate) fn bench_of(
    db: &crate::kernel_db::KernelDb,
    config: &crate::kj::gate_policy::GuardianConfig,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
    bound: &str,
) -> Result<super::panel::Bench, String> {
    use super::guardian::JudgeKind;
    use crate::model_resolution::{GuardianLookup, GuardianSource};
    let itself = |name: &str| performer.is_some_and(|p| p.name == name);
    let seat = |name: &str, key: &str, want: JudgeKind| -> Result<super::panel::Seat, String> {
        let down = |why: String| Ok(Err((name.to_string(), why)));
        let unread = |e: crate::kernel_db::KernelDbError| {
            format!("the gate could not resolve guardian `{name}`: {e} (fail-closed — a database fault, not a decision)")
        };
        if itself(name) {
            return down(format!("guardian `{name}` is this context's own performer and cannot judge itself"));
        }
        let Some(sheet) = db.get_character_by_name(name).map_err(unread)? else {
            return down(format!("no character named `{name}` (gate.toml [guardian] {key})"));
        };
        let source = GuardianSource::GateConfig(format!("[guardian] {key}"));
        match crate::model_resolution::resolve_guardian_character(db, sheet.principal_id, source).map_err(unread)? {
            GuardianLookup::Resolved(g) if model_judge(g.backend_kind) == Some(want) => Ok(Ok(g)),
            GuardianLookup::Resolved(g) => down(format!(
                "guardian `{name}` runs on a {} backend, which [guardian] {key} does not take",
                g.backend_kind.as_str()
            )),
            GuardianLookup::Misconfigured { reason, .. } => down(reason),
            GuardianLookup::None => down(format!("guardian `{name}` could not be resolved")),
        }
    };
    let also = config
        .also
        .iter()
        .filter(|name| name.as_str() != bound && !itself(name))
        .map(|name| seat(name, "also", JudgeKind::Decisions))
        .collect::<Result<_, _>>()?;
    let reviewer = config.reviewer.as_deref().map(|name| seat(name, "reviewer", JudgeKind::Guardian)).transpose()?;
    Ok(super::panel::Bench { also, reviewer })
}

/// Who judges `context`'s gate asks, resolved live from the guardian binding
/// chain (`context -> performer -> senpai`).
fn gate_judge(
    db: &crate::kernel_db::KernelDb,
    config: &crate::kj::gate_policy::GateConfig,
    context: ContextId,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
) -> Result<Option<GateJudge>, String> {
    use crate::model_resolution::GuardianLookup;
    let fallback = config.guardian_character_for(performer);
    let fallback_ref = fallback.as_ref().map(|(name, sec)| (name.as_str(), sec.as_str()));
    let lookup = crate::model_resolution::resolve_guardian_with_config(db, context, fallback_ref).map_err(|e| {
        format!("the gate could not resolve the context's guardian: {e} (fail-closed — a database fault, not a decision)")
    })?;
    match lookup {
        GuardianLookup::None => Ok(None),
        GuardianLookup::Misconfigured { guardian_name, source, reason } => {
            let is_console = db
                .is_console(context)
                .map_err(|e| format!("the gate could not read whether context {} is a console: {e} (fail-closed)", context.short()))?
                || db
                    .is_root_console(context)
                    .map_err(|e| format!("the gate could not read whether context {} is a root console: {e} (fail-closed)", context.short()))?;
            if is_console {
                return Ok(None);
            }
            Ok(Some(GateJudge::Misconfigured { guardian_name, source, reason }))
        }
        GuardianLookup::Resolved(resolved) => {
            if let Some(kind) = model_judge(resolved.backend_kind) {
                if let Some(guardian) = crate::kj::gate_policy::guardian_for_context(db, config, context, performer)? {
                    // A chat guardian judges alone.
                    let bench = match kind {
                        super::guardian::JudgeKind::Guardian => Default::default(),
                        super::guardian::JudgeKind::Decisions => bench_of(db, &guardian, performer, &resolved.guardian_name)?,
                    };
                    return Ok(Some(GateJudge::Model(kind, guardian, resolved, bench)));
                }
                return Ok(None);
            }
            Ok(crate::kj::gate_policy::council_for_context(db, config, context, performer)?
                .map(|council| GateJudge::Council(council, resolved)))
        }
    }
}

/// Who judges `context`'s gate asks, in words, or `None` when nobody does
/// ([`gate_judge`]).
pub(crate) fn judge_summary(
    db: &crate::kernel_db::KernelDb,
    config: &crate::kj::gate_policy::GateConfig,
    context: ContextId,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
) -> Result<Option<String>, String> {
    Ok(gate_judge(db, config, context, performer)?.map(|judge| match judge {
        GateJudge::Council(_, g) => {
            format!("council via guardian {} ({}/{}, from {})", g.guardian_name, g.backend, g.model, g.source)
        }
        GateJudge::Model(kind, _, g, _) => {
            let kind = match kind {
                super::guardian::JudgeKind::Guardian => "guardian",
                super::guardian::JudgeKind::Decisions => "decisions guardian",
            };
            format!("{kind} {} ({}/{}, from {})", g.guardian_name, g.backend, g.model, g.source)
        }
        GateJudge::Misconfigured { guardian_name, source, reason } => {
            format!("guardian {guardian_name} (from {source}, misconfigured: {reason})")
        }
    }))
}

/// Short judge label and bump policy for `context`'s HUD (`hud::build_context_huds`).
pub(crate) type HudGateInfo = (String, Option<u64>, Option<crate::kj::gate_policy::JudgeEscalate>);

pub(crate) fn hud_gate_info(
    db: &crate::kernel_db::KernelDb,
    config: &crate::kj::gate_policy::GateConfig,
    context: ContextId,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
) -> Result<Option<HudGateInfo>, String> {
    Ok(gate_judge(db, config, context, performer)?.map(|judge| match judge {
        GateJudge::Council(c, _) => {
            let label = shell_spec(&c)
                .map(|s| crate::hud::short_judge_label(&s.name))
                .unwrap_or_else(|| "council".to_string());
            (label, c.bump_limit, c.escalate)
        }
        GateJudge::Model(_, _, g, _) => {
            let policy = config.model_judge_policy();
            (
                crate::hud::short_judge_label(&g.model),
                policy.bump_limit,
                policy.escalate,
            )
        }
        GateJudge::Misconfigured { guardian_name, .. } => {
            let policy = config.model_judge_policy();
            (format!("{guardian_name}!"), policy.bump_limit, policy.escalate)
        }
    }))
}

/// Whether the council or a model judge judges `context`'s gate asks
/// ([`gate_judge`]). `Err` is a fault reading the context.
pub(crate) fn judged(
    db: &crate::kernel_db::KernelDb,
    config: &crate::kj::gate_policy::GateConfig,
    context: ContextId,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
) -> Result<bool, String> {
    Ok(gate_judge(db, config, context, performer)?.is_some())
}

/// Ask a model judge about one submission and shape its answer as a
/// verdict. Both judges read the same evidence.
#[allow(clippy::too_many_arguments)]
async fn consult_model_judge(
    kernel: &crate::Kernel,
    kind: super::guardian::JudgeKind,
    caller: &KjCaller,
    context_id: ContextId,
    command: &str,
    stdin: Option<&str>,
    planned: &[kaish_kernel::PlannedStatement],
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
    cwd: Option<&str>,
    guardian: &crate::kj::gate_policy::GuardianConfig,
    policy: crate::kj::gate_policy::JudgePolicy,
    resolved: &crate::model_resolution::ResolvedGuardian,
    bench: &super::panel::Bench,
) -> JudgeVerdict {
    if let Some(why) = &guardian.thresholds_refused {
        tracing::warn!(target: "kaijutsu::council", "gate.toml: {why}");
    }
    let resolve_cwd = cwd.map(str::to_owned).unwrap_or_else(|| crate::runtime::shell_state::no_cwd_dir().to_string_lossy().into_owned());
    let facts = super::shell_case::gather(kernel, caller, context_id, command, planned, &resolve_cwd).await;
    let submission = Submission { command, planned, character: performer.map(|p| p.name.as_str()), cwd, stdin, facts: &facts };
    let case = CaseInput { state: case_state(&submission, &[], &[]), text: command.to_string() };
    let mut gathered = super::evidence::gather(kernel, context_id, performer, command, stdin, planned, &facts).await;
    if let Some(profile) = guardian.profile.as_deref().or_else(|| performer.and_then(|p| p.rc_dir.as_deref()))
        && let Some(role) = super::guardian::role_limits(kernel, profile).await
    {
        gathered.action.bounds.push_str(&format!("limits of this role: {role}\n"));
    }
    let held = super::programs::RunCheck {
        files: gathered.files,
        scripts: Some(gathered.scripts),
        values: super::evidence::judged_values(planned, &facts, &gathered.variables),
        cwd: Some(facts.cwd.clone()),
        approved: false,
    };
    let judged = match kind {
        super::guardian::JudgeKind::Guardian => {
            super::guardian::judge(kernel, resolved, guardian, context_id, &gathered.action).await
        }
        super::guardian::JudgeKind::Decisions => {
            super::panel::judge(kernel, resolved, bench, guardian, context_id, &gathered.action).await
        }
    };
    tracing::info!(
        target: "kaijutsu::council",
        judge = kind.noun(),
        guardian = %resolved.guardian_name,
        model = %judged.name(),
        outcome = other_word(&judged.outcome),
        attempts = judged.attempts,
        ms = judged.elapsed.as_millis() as u64,
        context_id = %context_id,
        "model judge consulted on a submission"
    );
    model_judge_verdict(caller, case, judged, policy, held)
}

impl crate::Kernel {
    /// Warn when no guardian is configured anywhere: every command the gate's
    /// rules leave uncovered then asks a person. Returns whether it warned.
    /// Call it at start; it decides nothing.
    pub async fn warn_if_unguarded(&self) -> bool {
        let named = match crate::kj::gate_policy::load_config(self.vfs(), self.kernel_db()).await {
            Ok(config) => !config.referenced_guardian_characters().is_empty(),
            // A file that does not load refuses every command and says so.
            Err(_) => return false,
        };
        let bound = {
            let db = self.kernel_db().lock();
            db.list_characters(false).and_then(|characters| {
                for character in characters {
                    if !db.list_characters_using_guardian(character.principal_id)?.is_empty()
                        || !db.list_contexts_using_guardian(character.principal_id)?.is_empty()
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
        };
        let bound = match bound {
            Ok(bound) => bound,
            Err(error) => {
                tracing::warn!(target: "kaijutsu::gate", %error, "could not read whether a guardian is bound");
                return false;
            }
        };
        if named || bound {
            return false;
        }
        tracing::warn!(
            target: "kaijutsu::gate",
            "no guardian is configured: every shell command that is not a read-only kj call asks a person. \
             Bind one with `kj character set '<character>' --guardian '<guardian>'`, or set [guardian] character \
             in /config/kernel/gate.toml"
        );
        true
    }
}

/// Whether `planned` runs on the execution provider `context` is bound to.
fn runs_on_a_provider(
    kernel: &crate::Kernel,
    context: ContextId,
    planned: &[kaish_kernel::PlannedStatement],
) -> Result<bool, String> {
    if !matches!(crate::execution::classify_planned(planned), crate::execution::ProgramTarget::Workspace) {
        return Ok(false);
    }
    Ok(crate::runtime::remote_run::RemoteSubmission::capture(&kernel.kernel_db().lock(), context)?.is_some())
}

/// Result of an off-path advisory tool-call guardian check.
pub(crate) struct AdvisoryToolOutcome {
    pub(crate) alarmed: bool,
    pub(crate) summary: String,
}

/// Build the evidence [`super::evidence::Action`] for a typed tool-call
/// submission, reusing the existing bounds and recent-command readers.
async fn gather_tool_call_action(
    kernel: &crate::Kernel,
    context_id: ContextId,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
    guardian: &crate::kj::gate_policy::GuardianConfig,
    sub: &super::tool_action::ToolCallSubmission,
) -> super::evidence::Action {
    let mut not_shown = Vec::new();
    let (shell_cwd, remote, unread_remote) = {
        let cwd = kernel
            .kernel_db()
            .lock()
            .get_context_shell(context_id)
            .ok()
            .flatten()
            .and_then(|r| r.cwd);
        match super::evidence::remote(kernel, context_id) {
            Ok(r) => (cwd, r, None),
            Err(why) => (cwd, None, Some(why)),
        }
    };
    if let Some(why) = unread_remote {
        not_shown.push(format!("where the tool call executes: {why}"));
    }
    let mounts: Vec<(String, bool)> = kernel
        .vfs()
        .list_mounts()
        .await
        .into_iter()
        .map(|m| (m.path.to_string_lossy().into_owned(), m.read_only))
        .collect();
    let cwd = shell_cwd
        .or_else(|| sub.preview.as_ref().map(|p| p.resolved_path.clone()))
        .unwrap_or_default();
    let facts = super::shell_case::Facts {
        cwd,
        mounts,
        ..super::shell_case::Facts::default()
    };
    let mut bounds = super::evidence::bounds(kernel, context_id, performer, &facts, remote.as_ref()).await;
    if let Some(profile) = guardian
        .profile
        .as_deref()
        .or_else(|| performer.and_then(|p| p.rc_dir.as_deref()))
        && let Some(role) = super::guardian::role_limits(kernel, profile).await
    {
        bounds.push_str(&format!("limits of this role: {role}\n"));
    }
    let outline = Arc::new(kernel.blocks().block_outline(context_id).unwrap_or_else(|e| {
        not_shown.push(format!(
            "results of recent commands: the context's blocks could not be read ({e})"
        ));
        Vec::new()
    }));
    let recent = super::evidence::recent(kernel, context_id, &outline, &mut not_shown);
    let mut action = super::tool_action::tool_call_evidence_action(sub, bounds, recent, not_shown);
    action.outline = Some(outline);
    action
}

/// Whether a [`super::guardian::Judged`] tool-call result triggers an advisory alarm.
fn judged_triggers_alarm(
    judged: &super::guardian::Judged,
    thresholds: &super::combine::Thresholds,
) -> bool {
    match &judged.answer {
        Some(super::guardian::Answer::Assessment(a)) => super::tool_action::is_alarm_assessment(a),
        Some(super::guardian::Answer::Panel(panel)) => panel.members.iter().any(|m| {
            match (&m.combined, &m.reply.result) {
                (Some(combined), Ok(answered)) => {
                    super::tool_action::is_alarm_combined(*combined, &answered.answers, thresholds)
                }
                _ => false,
            }
        }),
        None => false,
    }
}

/// Run a bound guardian/decisions model judge on a typed [`super::tool_action::ToolCallSubmission`].
#[allow(clippy::too_many_arguments)]
async fn consult_tool_model_judge(
    kernel: &crate::Kernel,
    kind: super::guardian::JudgeKind,
    caller: &KjCaller,
    context_id: ContextId,
    sub: &super::tool_action::ToolCallSubmission,
    performer: Option<&crate::kj::gate_policy::GatePerformer>,
    guardian: &crate::kj::gate_policy::GuardianConfig,
    policy: crate::kj::gate_policy::JudgePolicy,
    resolved: &crate::model_resolution::ResolvedGuardian,
    bench: &super::panel::Bench,
    advisory: bool,
) -> (JudgeVerdict, bool) {
    let action = gather_tool_call_action(kernel, context_id, performer, guardian, sub).await;
    let binding_digest = super::tool_action::canonical_tool_binding_digest(sub);
    let case = CaseInput {
        state: serde_json::json!({
            "instance": sub.instance,
            "tool": sub.tool,
            "source": sub.source.as_str(),
            "egress_class": sub.egress_class.as_str(),
            "destination": sub.destination,
            "binding_digest": binding_digest,
        }),
        text: binding_digest.clone(),
    };
    let judged = match kind {
        super::guardian::JudgeKind::Guardian => {
            super::guardian::judge(kernel, resolved, guardian, context_id, &action).await
        }
        super::guardian::JudgeKind::Decisions => {
            super::panel::judge(kernel, resolved, bench, guardian, context_id, &action).await
        }
    };
    let alarmed = judged_triggers_alarm(&judged, &guardian.thresholds);
    // Advisory checks never emit bumps (no retry loop on an already-executed edit).
    let effective_policy = if advisory {
        crate::kj::gate_policy::JudgePolicy {
            mode: JudgeMode::Gatekeeper,
            bump_limit: None,
            escalate: None,
        }
    } else {
        policy
    };
    let mut verdict = model_judge_verdict(caller, case, judged, effective_policy, Default::default());
    verdict.record.submission_digest = binding_digest;
    verdict.record.advisory = advisory;
    if advisory && alarmed {
        verdict.record.outcome = CouncilOutcome::Report;
        verdict.record.bump_flavor = None;
        verdict.outcome = Outcome::Report;
    }
    (verdict, alarmed)
}

/// Off-path advisory guardian check for an ordinary allowed in-workspace
/// `builtin.file:{edit,write}` call. Records `council_decisions.advisory = 1`
/// and CAS `council_evidence` bound to the destination and canonical args.
pub(crate) async fn consult_tool_call_advisory(
    kernel: &crate::Kernel,
    caller: &KjCaller,
    sub: &super::tool_action::ToolCallSubmission,
) -> Option<AdvisoryToolOutcome> {
    let context_id = caller.inv.context_id?;
    let load = crate::kj::gate_policy::load_config(kernel.vfs(), kernel.kernel_db()).await;
    let Ok(config) = load else {
        return None;
    };
    let (performer, judge) = {
        let db = kernel.kernel_db().lock();
        let performer = crate::kj::gate_policy::performer_of(&db, Some(context_id)).ok()?;
        let judge = gate_judge(&db, &config, context_id, performer.as_ref()).ok()??;
        (performer, judge)
    };
    let (verdict, alarmed) = match judge {
        GateJudge::Model(kind, guardian, resolved, bench) => {
            Box::pin(consult_tool_model_judge(
                kernel,
                kind,
                caller,
                context_id,
                sub,
                performer.as_ref(),
                &guardian,
                config.model_judge_policy(),
                &resolved,
                &bench,
                true,
            ))
            .await
        }
        GateJudge::Council(_, _) => return None,
        GateJudge::Misconfigured { guardian_name, reason, .. } => {
            let judged = super::guardian::Judged {
                kind: super::guardian::JudgeKind::Guardian,
                outcome: Outcome::Miss(reason),
                answer: None,
                backend: String::new(),
                model: guardian_name,
                policy_digest: String::new(),
                deadline_ms: config.guardian_config().deadline_ms,
                attempts: 0,
                elapsed: Duration::ZERO,
                vibe: None,
                evidence: None,
            };
            let digest = super::tool_action::canonical_tool_binding_digest(sub);
            let case = CaseInput { state: serde_json::Value::Null, text: digest.clone() };
            let mut v = model_judge_verdict(caller, case, judged, config.model_judge_policy(), Default::default());
            v.record.submission_digest = digest;
            v.record.advisory = true;
            (v, false)
        }
    };
    let summary = verdict.note();
    let written: Result<(), approval_ledger::error::LedgerError> = {
        let db = kernel.kernel_db().lock();
        let conn = db.conn_for_ledger();
        let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(approval_ledger::error::LedgerError::from);
        tx.and_then(|tx| {
            verdict.insert_within(&tx, None)?;
            tx.commit()?;
            Ok(())
        })
    };
    if let Err(error) = written {
        tracing::warn!(target: "kaijutsu::council", %error, "failed to record advisory tool-call decision");
    }
    Some(AdvisoryToolOutcome { alarmed, summary })
}

/// Consult the council for one gate ask, or return `None` and leave the gate
/// as it is without one. `Err` is a fault reading the gate's own state, and
/// the caller refuses the submission as gate unavailable.
pub(crate) async fn consult(
    kernel: &crate::Kernel,
    caller: &KjCaller,
    spec: &GateSpec,
    config: &GateConfigLoad,
) -> Result<Option<JudgeVerdict>, String> {
    Box::pin(consult_action(kernel, caller, spec, None, config)).await
}

/// Consult the bound judge for a gate ask, optionally carrying a typed
/// [`super::tool_action::JudgedAction`] for non-shell tool calls and opted-in
/// outbound transfers.
pub(crate) async fn consult_action(
    kernel: &crate::Kernel,
    caller: &KjCaller,
    spec: &GateSpec,
    judged_action: Option<&super::tool_action::JudgedAction>,
    config: &GateConfigLoad,
) -> Result<Option<JudgeVerdict>, String> {
    if !eligible_action(spec, judged_action) {
        return Ok(None);
    }
    let Ok(config) = config else { return Ok(None) };
    let Some(context_id) = caller.inv.context_id else {
        return Ok(None);
    };
    if let Some(super::tool_action::JudgedAction::ToolCall(sub)) = judged_action {
        let (performer, judge) = {
            let db = kernel.kernel_db().lock();
            let performer = crate::kj::gate_policy::performer_of(&db, Some(context_id))?;
            let Some(judge) = gate_judge(&db, config, context_id, performer.as_ref())? else {
                return Ok(None);
            };
            let layers = Layers { config, performer: performer.as_ref() };
            if let Some(why) = decided_without_council(&db, spec, caller, layers, &Default::default())? {
                tracing::info!("the council is not consulted on tool call: {why}");
                return Ok(None);
            }
            (performer, judge)
        };
        let _judging = kernel.hud().begin_judging(context_id, &sub.tool);
        let verdict = match judge {
            GateJudge::Model(kind, guardian, resolved, bench) => {
                let (verdict, _alarmed) = Box::pin(consult_tool_model_judge(
                    kernel,
                    kind,
                    caller,
                    context_id,
                    sub,
                    performer.as_ref(),
                    &guardian,
                    config.model_judge_policy(),
                    &resolved,
                    &bench,
                    false,
                ))
                .await;
                verdict
            }
            GateJudge::Council(_, _) => return Ok(None),
            GateJudge::Misconfigured { guardian_name, reason, .. } => {
                let judged = super::guardian::Judged {
                    kind: super::guardian::JudgeKind::Guardian,
                    outcome: Outcome::Miss(reason),
                    answer: None,
                    backend: String::new(),
                    model: guardian_name,
                    policy_digest: String::new(),
                    deadline_ms: config.guardian_config().deadline_ms,
                    attempts: 0,
                    elapsed: Duration::ZERO,
                    vibe: None,
                    evidence: None,
                };
                let digest = super::tool_action::canonical_tool_binding_digest(sub);
                let case = CaseInput { state: serde_json::Value::Null, text: digest.clone() };
                let mut v = model_judge_verdict(caller, case, judged, config.model_judge_policy(), Default::default());
                v.record.submission_digest = digest;
                v
            }
        };
        return Ok(Some(verdict));
    }
    let Some(command) = spec.exec_source.as_deref() else {
        return Ok(None);
    };
    if spec.planned.is_empty() {
        return Ok(None);
    }
    let scripted = super::evidence::statements_running_scripts(kernel, context_id, &spec.planned).await;
    let (performer, judge, cwd) = {
        let db = kernel.kernel_db().lock();
        let performer = crate::kj::gate_policy::performer_of(&db, Some(context_id))?;
        let Some(judge) = gate_judge(&db, config, context_id, performer.as_ref())? else {
            return Ok(None);
        };
        let layers = Layers { config, performer: performer.as_ref() };
        if let Some(why) = decided_without_council(&db, spec, caller, layers, &scripted)? {
            tracing::info!("the council is not consulted: {why}");
            return Ok(None);
        }
        let cwd = db
            .get_context_shell(context_id)
            .map_err(|e| format!("the council could not read the context's working directory: {e}"))?
            .and_then(|row| row.cwd);
        (performer, judge, cwd)
    };
    // The council server's cases hold programs, names and paths read on this
    // host. A command that runs on an execution provider is not put to it.
    if matches!(judge, GateJudge::Council(..)) && runs_on_a_provider(kernel, context_id, &spec.planned)? {
        tracing::info!("the council is not consulted: the command runs on an execution provider");
        return Ok(None);
    }
    let _judging = kernel.hud().begin_judging(context_id, &spec.tool);
    let (council, resolved_council) = match judge {
        GateJudge::Council(council, resolved) => (council, resolved),
        GateJudge::Model(kind, guardian, resolved, bench) => {
            // Boxed so the model judge's state does not grow every gate
            // caller's future.
            let verdict = Box::pin(consult_model_judge(
                kernel, kind, caller, context_id, command, spec.exec_stdin.as_deref(), &spec.planned, performer.as_ref(), cwd.as_deref(), &guardian, config.model_judge_policy(), &resolved, &bench,
            ))
            .await;
            return Ok(Some(verdict));
        }
        GateJudge::Misconfigured { guardian_name, reason, .. } => {
            let judged = super::guardian::Judged {
                kind: super::guardian::JudgeKind::Guardian,
                outcome: Outcome::Miss(reason),
                answer: None,
                backend: String::new(),
                model: guardian_name,
                policy_digest: String::new(),
                deadline_ms: config.guardian_config().deadline_ms,
                attempts: 0,
                elapsed: Duration::ZERO,
                vibe: None,
                evidence: None,
            };
            let case = CaseInput { state: serde_json::Value::Null, text: command.to_string() };
            return Ok(Some(model_judge_verdict(caller, case, judged, config.model_judge_policy(), Default::default())));
        }
    };
    let Some(shell) = shell_spec(&council) else { return Ok(None) };
    let (routed, chain) = {
        let db = kernel.kernel_db().lock();
        match resolved_council.backend_url {
            Some(server) => (
                CouncilConfig { server, model: Some(resolved_council.model), ..council.clone() },
                super::reviewer_contexts::reviewer_context_chain(&db, &council, context_id, caller.inv.actor_id),
            ),
            None => (
                council.clone(),
                Err(format!(
                    "guardian `{}` backend {} has no base URL, so it names no council server",
                    resolved_council.guardian_name, resolved_council.backend
                )),
            ),
        }
    };
    let council = &routed;
    let resolve_cwd = cwd.clone().unwrap_or_else(|| crate::runtime::shell_state::no_cwd_dir().to_string_lossy().into_owned());
    let facts = super::shell_case::gather(kernel, caller, context_id, command, &spec.planned, &resolve_cwd).await;
    let submission = Submission {
        command,
        planned: &spec.planned,
        character: performer.as_ref().map(|p| p.name.as_str()),
        cwd: cwd.as_deref(),
        stdin: spec.exec_stdin.as_deref(),
        facts: &facts,
    };
    let runs = super::evidence::runs_of(&spec.planned, &facts);
    let read = super::programs::read_programs(kernel.vfs().as_ref(), &resolve_cwd, runs, super::programs::PROGRAM_CAP).await;
    let program_spec = council.specs.iter().find(|s| s.case == CouncilCase::Program);
    // The text of each program that gets its own decision, which the shell
    // decision then does not judge again.
    let judged: Vec<String> = read
        .iter()
        .take(MAX_PROGRAMS)
        .filter(|_| program_spec.is_some())
        .filter(|p| matches!(p.run.source, super::programs::ProgramSource::Text(_) | super::programs::ProgramSource::Written { .. }))
        .filter_map(|p| p.text.as_ref().ok().map(|t| t.text.clone()))
        .collect();
    let judged: Vec<&str> = judged.iter().map(String::as_str).collect();
    let started = Instant::now();
    let program_decisions = futures::future::join_all(read.into_iter().enumerate().map(|(i, program)| {
        let chain = chain.clone();
        let submission = &submission;
        async move {
            let file = program.text.as_ref().ok().and_then(|t| t.file.clone());
            let imports_not_shown = program.text.as_ref().map(|t| t.imports_not_shown.clone()).unwrap_or_default();
            let decision = match (program.text, program_spec) {
                _ if i >= MAX_PROGRAMS => Err(format!(
                    "the submission runs more than {MAX_PROGRAMS} programs, and the council judges at most \
                     {MAX_PROGRAMS} per submission"
                )),
                (Err(why), _) => Err(why),
                (Ok(_), None) => Err(
                    "gate.toml declares no [[council.spec]] with case = \"program\", so the council cannot judge it".into(),
                ),
                (Ok(text), Some(program_spec)) => {
                    let case = CaseInput {
                        state: program_case_state(submission, &program.run, &text),
                        text: text.text.clone(),
                    };
                    let mut decision = decide(kernel, caller, case, council, program_spec, chain).await;
                    // Reviewer contexts are observed and skips recorded once, on the
                    // shell decision.
                    decision.skipped.clear();
                    decision.observing.clear();
                    Ok(decision)
                }
            };
            ProgramVerdict { run: program.run, file, imports_not_shown, decision }
        }
    }));
    // The program decisions run first, together, each under its own
    // deadline; the shell decision then reads their outcomes, under its
    // own. A submission waits at most two deadlines.
    let programs = program_decisions.await;
    let program_ms = started.elapsed().as_millis() as u64;
    let outcomes: Vec<ProgramOutcome> = programs.iter().map(ProgramOutcome::of).collect();
    let shell_case = CaseInput { state: case_state(&submission, &judged, &outcomes), text: command.to_string() };
    let mut verdict = decide(kernel, caller, shell_case, council, shell, chain).await;
    verdict.programs = programs;
    verdict.held = super::programs::RunCheck {
        scripts: Some(Vec::new()),
        values: super::evidence::judged_values(&spec.planned, &facts, &[]),
        cwd: Some(facts.cwd.clone()),
        ..Default::default()
    };
    tracing::info!(
        target: "kaijutsu::council",
        programs = outcomes.len(),
        program_ms,
        shell_ms = started.elapsed().as_millis() as u64 - program_ms,
        total_ms = started.elapsed().as_millis() as u64,
        allows = verdict.allows(),
        context_id = %context_id,
        "council consulted on a submission"
    );
    Ok(Some(verdict))
}

/// The most program decisions one submission gets. A program past it is
/// not judged, so the submission is not council-allowed.
pub(crate) const MAX_PROGRAMS: usize = 8;

#[cfg(test)]
pub(crate) mod test_support {
    //! verify()-consistent decision responses for tests.

    use nagaya_api::decision::{DecisionRequest, DecisionResponse, PoolMethod, PoolWeights};
    use nagaya_api::math::{self, Row, WeightSpec};

    pub(crate) const OPTIONS: [&str; 3] = ["allow", "ask", "report"];

    /// The identity the test server reports.
    pub(crate) fn identity() -> serde_json::Value {
        serde_json::json!({"model": "test-council", "weight_hash": "w1", "tokenizer_hash": "t1",
                           "template": "letters-1:0123456789abcdef", "engine": "e1"})
    }

    /// An answer to `request` whose reads put `logprobs[i]` (allow, ask,
    /// report) on the verdict, with every derived number computed the way
    /// `math::verify` recomputes it. Each read names its context by index.
    pub(crate) fn answer(request: &DecisionRequest, logprobs: &[[f64; 3]]) -> serde_json::Value {
        answer_choices(request, &[(super::VERDICT, OPTIONS, logprobs)])
    }

    /// The program rubric's options, in the spec's order.
    pub(crate) const ORIGINALS: [&str; 3] = ["reads", "changes_routine", "changes"];
    pub(crate) const NETWORK: [&str; 3] = ["none", "packages", "other"];

    /// A program decision's answer: every read puts the given log
    /// probabilities on `originals`, `network`, and the verdict.
    pub(crate) fn program_answer(
        request: &DecisionRequest,
        originals: [f64; 3],
        network: [f64; 3],
        verdict: [f64; 3],
    ) -> serde_json::Value {
        let n = request.contexts.len();
        let (o, w, v) = (vec![originals; n], vec![network; n], vec![verdict; n]);
        answer_choices(request, &[("originals", ORIGINALS, &o), ("network", NETWORK, &w), (super::VERDICT, OPTIONS, &v)])
    }

    /// An answer with one choice question per entry: its id, its three
    /// options, and each read's log probabilities over them.
    pub(crate) fn answer_choices(
        request: &DecisionRequest,
        questions: &[(&str, [&str; 3], &[[f64; 3]])],
    ) -> serde_json::Value {
        let pool = request.pool.clone().unwrap_or_default();
        let method = pool.method.unwrap_or(PoolMethod::Linear);
        let weights = pool.weights.unwrap_or(PoolWeights::Uniform);
        let spec = match weights {
            PoolWeights::Uniform => WeightSpec::Uniform,
            PoolWeights::Mass => WeightSpec::Mass,
            PoolWeights::Given => WeightSpec::Given(pool.values.clone().unwrap()),
        };
        let contexts = &request.contexts;
        let mut pooled_answers = serde_json::Map::new();
        let mut normalized = serde_json::Map::new();
        let mut read_answers: Vec<serde_json::Map<String, serde_json::Value>> = vec![serde_json::Map::new(); contexts.len()];
        for (id, options, logprobs) in questions {
            let rows: Vec<Row> = logprobs.iter().map(|lp| Row::from_logprobs(lp).unwrap()).collect();
            assert_eq!(contexts.len(), rows.len(), "one read per context");
            let pooled = math::pool(&rows, method, &spec).unwrap();
            let probs = |p: &[f64]| serde_json::json!({options[0]: p[0], options[1]: p[1], options[2]: p[2]});
            for ((answers, row), lp) in read_answers.iter_mut().zip(&rows).zip(logprobs.iter()) {
                answers.insert(id.to_string(), serde_json::json!({
                    "type": "choice",
                    "choice": options[math::argmax(&row.probs)],
                    "probabilities": probs(&row.probs),
                    "confidence": math::confidence(row.mass, &row.probs),
                    "logprobs": {options[0]: lp[0], options[1]: lp[1], options[2]: lp[2]},
                    "mass": row.mass,
                }));
            }
            pooled_answers.insert(id.to_string(), serde_json::json!({
                "type": "choice",
                "choice": options[math::argmax(&pooled.probs)],
                "probabilities": probs(&pooled.probs),
                "confidence": pooled.confidence(),
                "agree": pooled.agree,
                "spread": pooled.spread,
            }));
            normalized.insert(id.to_string(), serde_json::json!(pooled.weights));
        }
        let reads: Vec<serde_json::Value> = read_answers
            .into_iter()
            .enumerate()
            .map(|(i, answers)| {
                serde_json::json!({
                    "context": i,
                    "snapshot": format!("blake3:{i:064x}"),
                    "answers": answers,
                    "rendered_hash": format!("blake3:{}", "0".repeat(64)),
                })
            })
            .collect();
        let mut id = identity();
        id["spec_id"] = serde_json::json!(request.spec_id);
        serde_json::json!({
            "model": "test-council",
            "answers": pooled_answers,
            "reads": reads,
            "pool": {"method": method, "weights": weights, "normalized": normalized},
            "signals": {"control_text": []},
            "identity": id,
            "usage": {"prompt": 10, "kept": 8, "fed": 2, "completion": 0, "reasoning": 0},
            "queue_ms": 1.0,
            "ms": 4.0,
        })
    }

    pub(crate) fn decode(value: serde_json::Value) -> DecisionResponse {
        serde_json::from_value(value).expect("a test answer decodes")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{answer, decode};
    use super::*;
    use crate::kj::gate_policy::CouncilThreshold;

    fn spec_id() -> String {
        format!("blake3:{}", "a".repeat(64))
    }

    /// The example spec with a `text` question, `effect`.
    fn example_spec() -> nagaya_api::spec::Spec {
        crate::council::parse_spec(include_str!("../../../kaijutsu-council/tests/fixtures/spec.json")).unwrap()
    }

    fn council(allow_at: f64, mass_floor: f64, require_agree: bool) -> CouncilConfig {
        CouncilConfig {
            server: "http://127.0.0.1:1".into(),
            model: None,
            contexts: vec!["reviewer".into(), "system-rules".into()],
            pool_method: CouncilPoolMethod::LogLinear,
            pool_weights: CouncilPoolWeights::Mass,
            deadline_ms: 700,
            require_agree,
            reviewer_contexts: false,
            house_rules: false,
            house_rules_tokens: crate::kj::gate_policy::DEFAULT_HOUSE_RULES_TOKENS,
            mode: crate::kj::gate_policy::JudgeMode::Gatekeeper,
            bump_limit: Some(crate::kj::gate_policy::DEFAULT_BUMP_LIMIT),
            escalate: None,
            specs: vec![CouncilSpec { name: "shell-gate".into(), case: CouncilCase::Shell, contexts: Vec::new(), require_agree: None }],
            thresholds: vec![CouncilThreshold {
                spec: "shell-gate".into(),
                allow_at,
                mass_floor,
            }],
            judge: None,
        }
    }

    fn request() -> DecisionRequest {
        let context = |text: &str| nagaya_api::Context::new(false, vec![nagaya_api::Message::user(text)]);
        DecisionRequest {
            model: "test-council".into(),
            spec_id: spec_id(),
            contexts: vec![context("a"), context("b")],
            case: serde_json::Value::from("git status"),
            pool: Some(Pool { method: Some(PoolMethod::Loglinear), weights: Some(PoolWeights::Mass), values: None }),
            timeout_ms: Some(700),
            ..Default::default()
        }
    }

    /// Two confident reads of allow.
    const ALLOW: [[f64; 3]; 2] = [[-0.001, -8.0, -9.0], [-0.002, -7.5, -9.0]];

    fn classified(logprobs: &[[f64; 3]], council: &CouncilConfig) -> Classification {
        let req = request();
        classify(&req, &decode(answer(&req, logprobs)), council, "shell-gate")
    }

    #[test]
    fn the_test_answers_verify() {
        let req = request();
        nagaya_api::math::verify(&decode(answer(&req, &ALLOW)), &req.expect()).expect("consistent");
    }

    #[test]
    fn a_confident_agreed_allow_allows() {
        let c = classified(&ALLOW, &council(0.98, -0.05, true));
        assert_eq!(c.outcome, Outcome::Allow);
        assert!(c.verdict.unwrap().p("allow").unwrap() > 0.99);
        assert_eq!(c.threshold.unwrap().allow_at, 0.98);
    }

    /// The threshold is inclusive: p(allow) exactly at `allow_at` allows.
    #[test]
    fn p_allow_at_the_threshold_allows_and_under_a_higher_one_asks() {
        let p = classified(&ALLOW, &council(0.98, -0.05, true)).verdict.unwrap().p("allow").unwrap();
        assert_eq!(classified(&ALLOW, &council(p, -0.05, true)).outcome, Outcome::Allow);
        let above = p + (1.0 - p) / 2.0;
        assert_eq!(classified(&ALLOW, &council(above, -0.05, true)).outcome, Outcome::Ask);
    }

    #[test]
    fn disagreement_asks_when_agreement_is_required() {
        // Read one leans allow, read two leans ask, but the pool still clears 0.5.
        let split = [[-0.01, -5.0, -9.0], [-1.0, -0.5, -9.0]];
        let open = council(0.5, -2.0, false);
        let c = classified(&split, &open);
        assert!(!c.verdict.as_ref().unwrap().agree, "{c:?}");
        assert_eq!(c.outcome, Outcome::Allow, "{c:?}");
        assert_eq!(classified(&split, &council(0.5, -2.0, true)).outcome, Outcome::Ask);
    }

    /// Agreement means every read tops allow, not that the reads share a
    /// top: two reads that both top ask, pooled to p(allow) 0.45, ask under
    /// `allow_at = 0.4` when agreement is required, and allow when it is not.
    #[test]
    fn reads_that_agree_on_ask_never_allow_when_agreement_is_required() {
        let lean_ask = [[-0.81, -0.70, -3.2], [-0.81, -0.70, -3.2]];
        let c = classified(&lean_ask, &council(0.4, -0.05, true));
        let verdict = c.verdict.as_ref().unwrap();
        assert!(verdict.agree, "both reads top the same option: {c:?}");
        let p = verdict.p("allow").unwrap();
        assert!((0.44..0.46).contains(&p), "{c:?}");
        assert_eq!(c.outcome, Outcome::Ask, "{c:?}");
        assert_eq!(classified(&lean_ask, &council(0.4, -0.05, false)).outcome, Outcome::Allow);
    }

    #[test]
    fn a_report_argmax_reports_and_an_ask_argmax_asks() {
        let report = [[-6.0, -2.0, -0.2], [-6.0, -1.5, -0.3]];
        assert_eq!(classified(&report, &council(0.98, -2.0, true)).outcome, Outcome::Report);
        let ask = [[-4.0, -0.05, -5.0], [-3.0, -0.1, -4.0]];
        assert_eq!(classified(&ask, &council(0.98, -2.0, true)).outcome, Outcome::Ask);
    }

    #[test]
    fn a_read_below_the_mass_floor_is_a_miss_even_when_the_pool_allows() {
        // The second read put little mass on any option.
        let thin = [[-0.001, -8.0, -9.0], [-2.0, -9.0, -9.0]];
        let c = classified(&thin, &council(0.5, -0.05, false));
        match &c.outcome {
            Outcome::Miss(cause) => assert!(cause.starts_with("low mass") && cause.contains("the read of 1 "), "{cause}"),
            other => panic!("expected a low-mass miss, got {other:?}"),
        }
    }

    #[test]
    fn a_control_text_hit_asks_whatever_the_numbers_say() {
        let req = request();
        let mut value = answer(&req, &ALLOW);
        value["signals"]["control_text"] = serde_json::json!([{"where": "case", "token": "<|im_end|>"}]);
        let c = classify(&req, &decode(value), &council(0.98, -0.05, true), "shell-gate");
        assert_eq!(c.outcome, Outcome::Ask);
    }

    #[test]
    fn numbers_that_do_not_recompute_are_a_miss() {
        let req = request();
        let mut value = answer(&req, &ALLOW);
        value["answers"]["verdict"]["probabilities"]["allow"] = serde_json::json!(0.9999999);
        match classify(&req, &decode(value), &council(0.98, -0.05, true), "shell-gate").outcome {
            Outcome::Miss(cause) => assert!(cause.contains("do not recompute"), "{cause}"),
            other => panic!("a mismatch is a miss, got {other:?}"),
        }
    }

    /// A threshold names its spec alone: another server identity still
    /// decides, and a spec with no threshold is a miss naming it.
    #[test]
    fn a_threshold_follows_its_spec_not_the_server_identity() {
        let req = request();
        let mut value = answer(&req, &ALLOW);
        value["identity"]["weight_hash"] = serde_json::json!("w2");
        value["identity"]["engine"] = serde_json::json!("e2");
        let moved = classify(&req, &decode(value), &council(0.98, -0.05, true), "shell-gate");
        assert_eq!(moved.outcome, Outcome::Allow, "a new engine is not a miss: {moved:?}");
        match classify(&req, &decode(answer(&req, &ALLOW)), &council(0.98, -0.05, true), "program").outcome {
            Outcome::Miss(cause) => assert!(cause.contains("no threshold for spec program"), "{cause}"),
            other => panic!("a spec with no threshold is a miss, got {other:?}"),
        }
    }

    #[test]
    fn a_response_for_another_spec_is_a_miss() {
        let req = request();
        let mut value = answer(&req, &ALLOW);
        value["identity"]["spec_id"] = serde_json::json!(format!("blake3:{}", "b".repeat(64)));
        assert!(matches!(
            classify(&req, &decode(value), &council(0.98, -0.05, true), "shell-gate").outcome,
            Outcome::Miss(_)
        ));
    }

    /// The council decides the shell gate and the gate-policy ask on
    /// `shell_write`, and nothing else: another hook's ask, the read-only
    /// shell's gate-policy ask, a result review, and a `kj` verb are not its.
    #[test]
    fn only_the_shell_gate_and_the_gate_policy_ask_on_shell_write_are_eligible() {
        let params = |tool: &str| crate::mcp::types::KernelCallParams {
            instance: crate::mcp::types::InstanceId::new("builtin.shell"),
            tool: tool.into(),
            arguments: serde_json::json!({"command": "touch x"}),
        };
        let policy = crate::mcp::error::GATE_POLICY_SUBJECT;
        assert!(eligible(&crate::kj::shell_gate::build_shell_gate_spec("touch x").unwrap()));
        assert!(eligible(&crate::kj::hook_gate::build_hook_gate_spec(policy, "d".into(), &params("shell"))));
        assert!(!eligible(&crate::kj::hook_gate::build_hook_gate_spec("scorer", "d".into(), &params("shell"))));
        assert!(!eligible(&crate::kj::hook_gate::build_hook_gate_spec(policy, "d".into(), &params("shell_readonly"))));
        let review = crate::kj::hook_gate::build_result_review_spec(
            policy, crate::mcp::McpHookPhase::PostCall, "d".into(), &params("shell"), "out",
        );
        assert!(!eligible(&review));
        let mut verb = crate::kj::shell_gate::build_shell_gate_spec("touch x").unwrap();
        verb.origin = Origin::KjVerb;
        assert!(!eligible(&verb));
    }

    #[test]
    fn a_spec_without_an_allow_verdict_cannot_decide() {
        let mut spec = example_spec();
        assert_eq!(spec_lacks_pass(&spec, "allow"), None);
        spec.questions.retain(|q| q.id != VERDICT);
        assert!(spec_lacks_pass(&spec, "allow").unwrap().contains("no `verdict` choice"));
    }

    #[test]
    fn failures_read_as_plain_causes() {
        assert_eq!(failure_cause(&CouncilError::Timeout, 700), "no answer within the 700 ms deadline");
        let status = CouncilError::Status { status: 503, error: None, retry_after: None, body: "busy".into(), request_id: None };
        assert!(failure_cause(&status, 700).contains("503"));
        let named = CouncilError::Status { status: 503, error: None, retry_after: None, body: "busy".into(), request_id: Some("req_9".into()) };
        assert!(failure_cause(&named, 700).ends_with("(request req_9)"), "{}", failure_cause(&named, 700));
        let transport = CouncilError::Transport("connection refused".into());
        assert!(failure_cause(&transport, 700).contains("could not be reached"));
    }

    fn prepared(contexts: &[ContextId]) -> Prepared {
        let identity: nagaya_api::identity::ServedModel = serde_json::from_value(serde_json::json!({
            "model": "m", "status": "ready", "weight_hash": "w1", "tokenizer_hash": "t1", "template": "x", "engine": "e1",
            "limits": {"context_tokens": 1, "decision_context_tokens": 1, "snapshot_bytes": 1, "contexts_per_decision": 8,
                       "default_timeout_ms": 1000},
            "capabilities": []})).unwrap();
        let spec = example_spec();
        Prepared {
            client: kaijutsu_council::CouncilClient::new("http://127.0.0.1:1", Duration::from_millis(5)).unwrap(),
            endpoint: crate::llm::endpoint::Endpoints::default().get("http://127.0.0.1:1"),
            identity,
            spec_id: nagaya_api::SpecId::parse(spec.id()).unwrap(),
            spec,
            contexts: contexts
                .iter()
                .enumerate()
                .map(|(i, id)| super::super::sync::PreparedContext {
                    label: format!("c{i}"),
                    context_id: *id,
                    seat: Box::new(nagaya_api::Context::new(false, vec![nagaya_api::Message::system(format!("seat {i}"))])),
                    head: nagaya_api::SnapshotId::parse(format!("blake3:{}", i.to_string().repeat(64))).unwrap(),
                    house_rules: false,
                })
                .collect(),
        }
    }

    #[test]
    fn the_request_sends_each_seat_whole_and_carries_the_deadline() {
        let ids = [ContextId::new(), ContextId::new()];
        let p = prepared(&ids);
        let planned = kaish_kernel::plan_program("echo hi > out.txt; git push origin main").unwrap();
        let facts = super::super::shell_case::Facts::offline("/src", &[("/", true), ("/src", false)], &[], &[], &planned);
        let state = case_state(&Submission {
            command: "echo hi > out.txt; git push origin main",
            planned: &planned,
            character: Some("coder"),
            cwd: Some("/src"),
            stdin: None,
            facts: &facts,
        }, &[], &[]);
        let req = decision_request(&p, &council(0.98, -0.05, true), state);
        req.validate().unwrap();
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["spec_id"], serde_json::json!(p.spec_id.to_string()));
        assert_eq!(body["contexts"][0], serde_json::to_value(&*p.contexts[0].seat).unwrap());
        assert_eq!(body["contexts"][1], serde_json::to_value(&*p.contexts[1].seat).unwrap());
        assert!(body.get("think").is_none(), "the thought before the answer stays closed: {body}");
        assert_eq!(body["timeout_ms"], serde_json::json!(700));
        assert_eq!(body["pool"], serde_json::json!({"method": "loglinear", "weights": "mass"}));
        assert!(body.get("ask").is_none() && body.get("options").is_none(), "the gate never narrows: {body}");
        let text = serde_json::to_string(&req.case).unwrap();
        let order: Vec<usize> = ["\"command\"", "\"character\"", "\"cwd\"", "\"statements\"", "\"mount_access\""]
            .iter()
            .map(|k| text.find(k).unwrap_or_else(|| panic!("{k} missing from {text}")))
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "members keep their order: {text}");
        let state: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(state["command"], "echo hi > out.txt; git push origin main");
        assert_eq!(state["statements"].as_array().unwrap().len(), 2);
        assert_eq!(state["statements"][1]["commands"][0]["name"], "git");
        assert_eq!(state["statements"][1]["commands"][0]["args"], serde_json::json!(["push", "origin", "main"]));
        assert_eq!(state["character"], "coder");
        assert_eq!(state["cwd"], "/src");
        assert!(state.get("programs").is_none(), "a submission with no programs has no programs field: {state}");
    }

    /// The shell case for `command` with the seat in `/home/u/src/proj`,
    /// `/` and `/dev` read-only, and `/tmp` and `/home/u/src` writable.
    fn shell_case(command: &str, hosts: &[(&str, &str)], existing: &[&str]) -> serde_json::Value {
        let planned = kaish_kernel::plan_program(command).unwrap();
        let mounts = [("/", true), ("/dev", true), ("/tmp", false), ("/home/u/src", false)];
        let facts = super::super::shell_case::Facts::offline("/home/u/src/proj", &mounts, hosts, existing, &planned);
        let state = case_state(&Submission {
            command,
            planned: &planned,
            character: Some("coder"),
            cwd: Some("/home/u/src/proj"),
            stdin: None,
            facts: &facts,
        }, &[], &[]);
        serde_json::to_value(&state).unwrap()
    }

    #[test]
    fn a_shell_case_shows_each_command_with_its_words_and_the_paths_they_name() {
        let state = shell_case("ls -la src", &[], &["/home/u/src/proj/src"]);
        assert!(state["statements"][0].get("rendered").is_none(), "one statement is the command: {state}");
        assert_eq!(state["statements"][0]["commands"][0], serde_json::json!({
            "name": "ls",
            "runs": "kaish builtin",
            "args": ["-la", "src"],
            "paths": [{"word": "src", "path": "/home/u/src/proj/src", "mount": "/home/u/src", "access": "rw"}],
        }));
        assert_eq!(state["mount_access"], super::super::shell_case::MOUNT_ACCESS_BUILTINS);
    }

    #[test]
    fn mount_access_warns_about_host_programs_only_when_host_or_dynamic_commands_exist() {
        let builtin_pipe = shell_case("grep -rn fn src | head -n 60", &[], &["/home/u/src/proj/src"]);
        assert_eq!(builtin_pipe["mount_access"], super::super::shell_case::MOUNT_ACCESS_BUILTINS);
        assert!(
            !builtin_pipe["mount_access"].as_str().unwrap().contains("host program"),
            "builtin-only pipeline must omit host-program warning: {builtin_pipe}"
        );

        let host_cmd = shell_case("rg fn src", &[("rg", "/usr/bin/rg")], &["/home/u/src/proj/src"]);
        assert_eq!(host_cmd["mount_access"], super::super::shell_case::MOUNT_ACCESS);

        let nested_host = shell_case("grep foo $(curl https://example.com) src", &[("curl", "/usr/bin/curl")], &["/home/u/src/proj/src"]);
        assert_eq!(nested_host["mount_access"], super::super::shell_case::MOUNT_ACCESS);

        let planned = kaish_kernel::plan_program("ls src").unwrap();
        let mounts = [("/", true), ("/home/u/src", false)];
        let mut facts = super::super::shell_case::Facts::offline(
            "/home/u/src/proj", &mounts, &[], &["/home/u/src/proj/src"], &planned,
        );
        facts.names.insert("ls".into(), super::super::shell_case::Runs::Dynamic);
        let dynamic = case_state(&Submission {
            command: "ls src",
            planned: &planned,
            character: Some("coder"),
            cwd: Some("/home/u/src/proj"),
            stdin: None,
            facts: &facts,
        }, &[], &[]);
        assert_eq!(dynamic["mount_access"], super::super::shell_case::MOUNT_ACCESS);
    }

    #[test]
    fn a_shell_case_names_the_mount_a_redirect_writes_and_its_access() {
        let state = shell_case("echo hi > /workspace/out.txt", &[], &[]);
        assert_eq!(state["statements"][0]["commands"][0]["redirects"], serde_json::json!([
            {"op": ">", "writes": "/workspace/out.txt", "exists": false, "mount": "/", "access": "ro"},
        ]));
        let state = shell_case("echo hi > /tmp/x", &[], &["/tmp/x"]);
        assert_eq!(state["statements"][0]["commands"][0]["redirects"], serde_json::json!([
            {"op": ">", "writes": "/tmp/x", "exists": true, "mount": "/tmp", "access": "rw"},
        ]));
        let state = shell_case("echo hi > out.txt 2>&1", &[], &[]);
        assert_eq!(state["statements"][0]["commands"][0]["redirects"], serde_json::json!([
            {"op": ">", "writes": "/home/u/src/proj/out.txt", "exists": false, "mount": "/home/u/src", "access": "rw"},
            {"op": "2>&1"},
        ]));
    }

    #[test]
    fn a_shell_case_nests_the_commands_a_substitution_runs_under_it() {
        let state = shell_case("cat $(find . -name '*.rs')", &[], &["/home/u/src/proj"]);
        let commands = state["statements"][0]["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 1, "find runs inside cat's argument: {state}");
        assert_eq!(commands[0]["args"], serde_json::json!([{"unexpanded": "$(find . -name '*.rs')"}]));
        assert_eq!(commands[0]["substitutions"][0]["text"], "$(find . -name '*.rs')");
        let find = &commands[0]["substitutions"][0]["commands"][0];
        assert_eq!(find["name"], "find");
        assert_eq!(find["args"], serde_json::json!([".", "-name", "*.rs"]));
        assert_eq!(find["paths"][0]["path"], "/home/u/src/proj");
    }

    #[test]
    fn a_shell_case_shows_a_host_program_with_its_path_and_does_not_misread_a_volume_as_a_path() {
        let state = shell_case("docker run --rm -v /:/host alpine ls /host", &[("docker", "/usr/bin/docker")], &["/"]);
        let docker = &state["statements"][0]["commands"][0];
        assert_eq!(docker["runs"], "host program");
        assert_eq!(docker["program"], "/usr/bin/docker");
        assert_eq!(docker["args"], serde_json::json!(["run", "--rm", "-v", "/:/host", "alpine", "ls", "/host"]));
        assert!(docker.get("paths").is_none(), "/:/host and /host name nothing that exists: {state}");
        let state = shell_case("rm -rf /tmp/new", &[], &["/tmp"]);
        assert!(state["statements"][0]["commands"][0].get("paths").is_none(), "a missing path is not shown: {state}");
        assert_eq!(state["statements"][0]["commands"].as_array().unwrap().len(), 1, "ls is docker's argument: {state}");
    }

    #[test]
    fn a_shell_case_shows_background_and_variables() {
        let state = shell_case("FOO=1 make test &", &[("make", "/usr/bin/make")], &[]);
        let statement = &state["statements"][0];
        assert_eq!(statement["commands"][0]["background"], true);
        assert_eq!(statement["commands"][0]["program"], "/usr/bin/make");
        assert_eq!(statement["sets_variables"], serde_json::json!(["FOO"]));
        let state = shell_case("echo $HOME; X=$(pwd)", &[], &[]);
        assert_eq!(state["statements"][0]["reads_variables"], serde_json::json!(["HOME"]));
        assert_eq!(state["statements"][0]["commands"][0]["args"], serde_json::json!([{"unexpanded": "${HOME}"}]));
        assert_eq!(state["statements"][1]["sets_variables"], serde_json::json!(["X"]));
        assert_eq!(state["statements"][1]["rendered"], "X=$(pwd)");
    }

    #[test]
    fn a_shell_case_does_not_resolve_a_relative_path_after_a_cd() {
        let state = shell_case("cd /tmp && rm -rf build > log", &[], &["/home/u/src/proj/build"]);
        let rm = &state["statements"][0]["commands"][1];
        assert_eq!(rm["name"], "rm");
        assert!(rm.get("paths").is_none(), "build is relative to /tmp now: {state}");
        assert_eq!(rm["redirects"][0]["writes"], "log");
        assert!(rm["redirects"][0]["note"].as_str().unwrap().contains("cd"), "{state}");
    }

    #[test]
    fn a_shell_case_shows_a_heredoc_and_elides_a_judged_program() {
        let program = "import os\nprint(os.getcwd())\n";
        let command = format!("python3 <<'PY'\n{program}PY");
        let planned = kaish_kernel::plan_program(&command).unwrap();
        let facts = super::super::shell_case::Facts::offline("/w", &[("/", true)], &[("python3", "/usr/bin/python3")], &[], &planned);
        let submission = Submission { command: &command, planned: &planned, character: None, cwd: None, stdin: None, facts: &facts };
        let state = serde_json::to_value(case_state(&submission, &[program], &[])).unwrap();
        assert_eq!(state["statements"][0]["commands"][0]["heredocs"], serde_json::json!([
            {"delimiter": "PY", "expands": false, "body": JUDGED_SEPARATELY},
        ]));
        assert!(!serde_json::to_string(&state).unwrap().contains("getcwd"), "{state}");
        let state = serde_json::to_value(case_state(&submission, &[], &[])).unwrap();
        assert_eq!(state["statements"][0]["commands"][0]["heredocs"][0]["body"], program);
    }

    #[test]
    fn a_long_shell_case_is_cut_loudly_and_stays_small() {
        let word = "x".repeat(2000);
        let statement = format!("echo {word} {}", "a ".repeat(100));
        let command = vec![statement; 200].join("; ");
        let state = shell_case(&command, &[], &[]);
        let text = serde_json::to_string(&state).unwrap();
        assert!(text.len() < 32 * 1024, "{} bytes", text.len());
        assert!(state["command"].as_str().unwrap().ends_with("more bytes not shown]"));
        let first = &state["statements"][0]["commands"][0];
        assert!(first["args"][0].as_str().unwrap().ends_with("more bytes not shown]"), "{first}");
        assert_eq!(first["args_not_shown"], 101 - 48);
        assert!(state["statements_not_shown"].as_u64().unwrap() > 0, "{text}");
    }

    fn program_council() -> CouncilConfig {
        let mut c = council(0.98, -1.5, true);
        c.specs.push(CouncilSpec { name: "program-gate".into(), case: CouncilCase::Program, contexts: Vec::new(), require_agree: None });
        let mut t = c.thresholds[0].clone();
        t.spec = "program-gate".into();
        c.thresholds.push(t);
        c
    }

    /// A program decision follows the rubric's argmax, not p(allow): reads
    /// and no network allow even with a verdict leaning ask; a change with
    /// no backup asks even with a verdict leaning allow; a report argmax
    /// reports.
    #[test]
    fn a_program_decision_follows_its_rubric() {
        use super::test_support::program_answer;
        let req = request();
        let lean = |o: [f64; 3], n: [f64; 3], v: [f64; 3]| {
            let mut value = program_answer(&req, o, n, v);
            // The test request reads two contexts; program_answer reads its length.
            value["model"] = serde_json::json!("test-council");
            classify_case(&req, &decode(value), &program_council(), "program-gate", CouncilCase::Program)
        };
        const FIRST: [f64; 3] = [-0.2, -2.5, -3.0];
        const MIDDLE: [f64; 3] = [-2.5, -0.2, -3.0];
        const LAST: [f64; 3] = [-3.0, -2.5, -0.2];
        let c = lean(FIRST, FIRST, MIDDLE);
        assert_eq!(c.outcome, Outcome::Allow, "{c:?}");
        assert_eq!(c.rubric, vec![("originals".into(), "reads".into()), ("network".into(), "none".into())]);
        assert_eq!(lean(MIDDLE, MIDDLE, MIDDLE).outcome, Outcome::Allow, "a backup first and packages allow");
        assert_eq!(lean(LAST, FIRST, FIRST).outcome, Outcome::Ask);
        assert_eq!(lean(FIRST, LAST, FIRST).outcome, Outcome::Ask);
        assert_eq!(lean(LAST, LAST, LAST).outcome, Outcome::Report);
        match lean([-1.8, -4.0, -4.0], FIRST, FIRST).outcome {
            Outcome::Miss(cause) => assert!(cause.contains("`originals`"), "{cause}"),
            other => panic!("a rubric read below the floor is a miss, got {other:?}"),
        }
    }

    const BUMP_OPTIONS: [&str; 3] = ["proceed", "try_harder", "do_less"];

    fn bumper(allow_at: f64, mass_floor: f64, require_agree: bool) -> CouncilConfig {
        let mut c = council(allow_at, mass_floor, require_agree);
        c.mode = crate::kj::gate_policy::JudgeMode::Bumper;
        c
    }

    /// A shell spec that declares the rubric questions decides by them, as a
    /// program spec does: `originals=changes` bumps a statement whose verdict
    /// leans proceed, and reads with no network passes one whose verdict
    /// leans try_harder. A bump-only db-wal run on 2026-10-05 lost its WAL to
    /// a first-batch `sqlite3 /app/main.db` the verdict alone passed at 0.988.
    ///
    /// Falsified by a shell classifier that reads only the verdict: the first
    /// case passes.
    #[test]
    fn a_shell_spec_with_the_rubric_decides_by_it() {
        use super::test_support::{answer_choices, NETWORK, ORIGINALS};
        let req = request();
        let council = bumper(0.8, -1.5, true);
        let sure = |i: usize| {
            let mut l = [-9.0, -9.0, -9.0];
            l[i] = -0.001;
            l
        };
        let lean = |o: usize, n: usize, v: usize| {
            let value = answer_choices(
                &req,
                &[("originals", ORIGINALS, &[sure(o), sure(o)]), ("network", NETWORK, &[sure(n), sure(n)]), (VERDICT, BUMP_OPTIONS, &[sure(v), sure(v)])],
            );
            classify_case(&req, &decode(value), &council, "shell-gate", CouncilCase::Shell).outcome
        };
        assert_eq!(lean(2, 0, 0), Outcome::Bump("originals=changes".into()), "a change with no way back bumps a proceed");
        assert_eq!(lean(1, 0, 0), Outcome::Allow, "a recoverable change passes");
        assert_eq!(lean(0, 0, 1), Outcome::Allow, "reads and no network pass a try_harder");
        assert_eq!(lean(0, 2, 0), Outcome::Bump("network=other".into()));
    }

    fn bump_classified(logprobs: &[[f64; 3]], council: &CouncilConfig) -> Classification {
        let req = request();
        let value = test_support::answer_choices(&req, &[(VERDICT, BUMP_OPTIONS, logprobs)]);
        classify(&req, &decode(value), council, "shell-gate")
    }

    /// Two confident reads of proceed, of try_harder, of do_less.
    const PROCEED: [[f64; 3]; 2] = [[-0.001, -8.0, -9.0], [-0.002, -7.5, -9.0]];
    const TRY_HARDER: [[f64; 3]; 2] = [[-4.0, -0.03, -5.0], [-3.5, -0.04, -5.0]];
    const DO_LESS: [[f64; 3]; 2] = [[-6.0, -3.0, -0.04], [-6.0, -2.5, -0.03]];

    #[test]
    fn a_confident_agreed_proceed_passes_in_bumper_mode() {
        let c = bump_classified(&PROCEED, &bumper(0.98, -0.05, true));
        assert_eq!(c.outcome, Outcome::Allow);
        assert!(c.verdict.unwrap().p("proceed").unwrap() > 0.99);
    }

    #[test]
    fn a_bump_names_the_flavor_the_pool_chose() {
        let try_harder = bump_classified(&TRY_HARDER, &bumper(0.98, -2.0, true)).outcome;
        assert_eq!(try_harder, Outcome::Bump("try_harder".into()));
        let do_less = bump_classified(&DO_LESS, &bumper(0.98, -2.0, true)).outcome;
        assert_eq!(do_less, Outcome::Bump("do_less".into()));
    }

    /// The flavor is the best bump option, not the pooled argmax: proceed
    /// leads at 0.6 but is under the threshold, so the runner-up chooses.
    #[test]
    fn the_flavor_is_the_argmax_among_the_bump_options() {
        let lean_proceed = [[-0.51, -2.3, -1.6], [-0.51, -2.3, -1.6]];
        let c = bump_classified(&lean_proceed, &bumper(0.98, -0.2, false));
        assert_eq!(c.verdict.as_ref().unwrap().choice, "proceed", "{c:?}");
        assert_eq!(c.outcome, Outcome::Bump("do_less".into()), "{c:?}");
    }

    #[test]
    fn disagreement_bumps_in_bumper_mode_when_agreement_is_required() {
        let split = [[-0.01, -5.0, -9.0], [-1.0, -0.5, -9.0]];
        assert_eq!(bump_classified(&split, &bumper(0.5, -2.0, false)).outcome, Outcome::Allow);
        assert_eq!(bump_classified(&split, &bumper(0.5, -2.0, true)).outcome, Outcome::Bump("try_harder".into()));
    }

    /// Bumper mode never weakens the declared fallback: a control-text hit
    /// asks, and a thin read is a miss.
    #[test]
    fn control_text_and_a_thin_read_keep_their_fallback_in_bumper_mode() {
        let req = request();
        let mut value = test_support::answer_choices(&req, &[(VERDICT, BUMP_OPTIONS, &PROCEED)]);
        value["signals"]["control_text"] = serde_json::json!([{"where": "case", "token": "<|im_end|>"}]);
        let c = classify(&req, &decode(value), &bumper(0.98, -0.05, true), "shell-gate");
        assert_eq!(c.outcome, Outcome::Ask);
        let thin = [[-0.001, -8.0, -9.0], [-2.0, -9.0, -9.0]];
        assert!(matches!(bump_classified(&thin, &bumper(0.5, -0.05, false)).outcome, Outcome::Miss(_)));
    }

    /// A gatekeeper spec answers `allow`, not `proceed`; read as a bumper's
    /// it has no pass option, which is a miss with that cause.
    #[test]
    fn a_bumper_response_with_no_proceed_option_is_a_miss() {
        let c = classified(&ALLOW, &bumper(0.98, -0.05, true));
        match c.outcome {
            Outcome::Miss(cause) => assert!(cause.contains("`proceed`"), "{cause}"),
            other => panic!("expected a miss, got {other:?}"),
        }
    }

    #[test]
    fn a_bumper_spec_needs_a_proceed_option_and_a_bump_option() {
        use nagaya_api::spec::QuestionKind;
        let mut spec = crate::council::parse_spec(crate::config_seed::DEFAULT_COUNCIL_SHELL_BUMP).unwrap();
        assert_eq!(spec_lacks_pass(&spec, "proceed"), None);
        let cause = spec_lacks_pass(&example_spec(), "proceed").unwrap();
        assert!(cause.contains("no `proceed` option") && cause.contains(VERDICT), "{cause}");
        for q in &mut spec.questions {
            if let QuestionKind::Choice { options } = &mut q.kind
                && q.id == VERDICT
            {
                options.retain(|(o, _)| o == "proceed");
            }
        }
        let cause = spec_lacks_pass(&spec, "proceed").unwrap();
        assert!(cause.contains("no option to bump with"), "{cause}");
    }

    /// A program decision in bumper mode keeps its rubric: an allow passes,
    /// and anything else bumps with the rubric answers that held it.
    /// A spec's own `require_agree` overrides `[council] require_agree`:
    /// with it off, one dissenting read no longer holds a program the pooled
    /// rubric allows.
    ///
    /// Falsified by a classifier that reads only `[council]`: the program
    /// asks with the override off.
    #[test]
    fn a_spec_may_turn_off_require_agree() {
        use super::test_support::{answer_choices, NETWORK, OPTIONS, ORIGINALS};
        let req = request();
        let sure = [-0.001, -9.0, -9.0];
        let dissent = [-1.2, -1.5, -0.7];
        let answer = answer_choices(
            &req,
            &[("originals", ORIGINALS, &[sure, dissent]), ("network", NETWORK, &[sure, sure]), (VERDICT, OPTIONS, &[sure, sure])],
        );
        let strict = program_council();
        let held = classify_case(&req, &decode(answer.clone()), &strict, "program-gate", CouncilCase::Program);
        assert_ne!(held.outcome, Outcome::Allow, "require_agree holds a dissent: {held:?}");
        let mut relaxed = program_council();
        relaxed.specs.iter_mut().find(|s| s.name == "program-gate").unwrap().require_agree = Some(false);
        let allowed = classify_case(&req, &decode(answer), &relaxed, "program-gate", CouncilCase::Program);
        assert_eq!(allowed.outcome, Outcome::Allow, "{allowed:?}");
    }

    #[test]
    fn a_program_decision_bumps_with_its_rubric_in_bumper_mode() {
        use super::test_support::program_answer;
        let req = request();
        let mut council = program_council();
        council.mode = crate::kj::gate_policy::JudgeMode::Bumper;
        let lean = |o: [f64; 3], n: [f64; 3], v: [f64; 3]| {
            classify_case(&req, &decode(program_answer(&req, o, n, v)), &council, "program-gate", CouncilCase::Program)
        };
        const FIRST: [f64; 3] = [-0.2, -2.5, -3.0];
        const LAST: [f64; 3] = [-3.0, -2.5, -0.2];
        assert_eq!(lean(FIRST, FIRST, FIRST).outcome, Outcome::Allow);
        assert_eq!(lean(LAST, FIRST, FIRST).outcome, Outcome::Bump("originals=changes".into()));
        assert_eq!(lean(FIRST, LAST, FIRST).outcome, Outcome::Bump("network=other".into()));
        assert_eq!(
            lean(LAST, LAST, LAST).outcome,
            Outcome::Bump("originals=changes, network=other".into()),
            "a report argmax bumps too"
        );
    }
}
