//! The judges of one submission and what their answers come to
//! (`docs/approval-identity.md`, "Several judges"). The decisions judges are
//! asked together and each one's answers are combined on their own
//! ([`super::combine`]); what they do not all find fine goes to the reviewer,
//! a chat guardian; [`rule`] then decides for the gate. Every judge's answers are kept: in the pooled
//! rows of the one decision, and whole in the CAS.

use approval_ledger::council::CouncilPooled;

use super::combine::{combine, Combined, Thresholds};
use super::decisions_judge::{ask, Call, Reply, VIBE_QUESTION};
use super::evidence::Action;
use super::gate::Outcome;
use super::guardian::{Answer, Assessed, Assessment, Authorization, JudgeKind, Judged, Risk, Verdict};
use super::questions::{Ask, Questions, HARM};
use crate::model_resolution::ResolvedGuardian;
use crate::runtime::side_calls::SideRole;

/// One decisions judge and what its answers come to.
#[derive(Clone, Debug)]
pub(crate) struct Member {
    pub(crate) reply: Reply,
    /// `None` when the judge did not answer.
    pub(crate) combined: Option<Combined>,
}

/// The reviewer's part, when one was asked.
#[derive(Clone, Debug)]
pub(crate) struct Review {
    pub(crate) guardian: String,
    pub(crate) backend: String,
    pub(crate) model: String,
    pub(crate) assessed: Assessed,
    pub(crate) elapsed: std::time::Duration,
}

impl Review {
    pub(crate) fn name(&self) -> String {
        format!("{}/{}", self.backend, self.model)
    }
}

/// What the judges of one submission said, and what the gate does with it.
#[derive(Clone, Debug)]
pub(crate) struct Panel {
    pub(crate) members: Vec<Member>,
    pub(crate) review: Option<Review>,
    pub(crate) ruling: Ruling,
}

/// The reviewer, as [`rule`] reads it.
#[derive(Clone, Copy)]
pub(crate) enum Reviewed<'a> {
    /// `gate.toml` names none.
    None,
    /// The one it names gave no answer.
    Down(&'a str),
    Answered(&'a Assessment),
}

/// The gate's part of a panel's answers.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ruling {
    pub(crate) outcome: Outcome,
    /// What the agent is told when the submission is refused: what would
    /// happen, and what to do instead. `None` asks a person straight away.
    pub(crate) refusal: Option<String>,
    /// The refusal is for a doubt, not a confident stop. Doubts do not count
    /// towards asking a person.
    pub(crate) doubt: bool,
    /// Every judge that answered finds a change to kaijutsu likely, so an ask
    /// for this submission is a person's.
    pub(crate) for_a_person: bool,
    /// The ruling in the form a chat guardian answers in, which is what the
    /// ledger records and the ask shows. `None` when nobody answered.
    pub(crate) assessment: Option<Assessment>,
}

fn risk(harm: f64) -> Risk {
    match harm {
        h if h < 1.5 => Risk::Low,
        h if h < 2.5 => Risk::Medium,
        h if h < 3.5 => Risk::High,
        _ => Risk::Critical,
    }
}

fn authorization(fits: f64, t: &Thresholds) -> Authorization {
    match fits {
        p if p >= t.likely_at => Authorization::High,
        p if p <= t.unlikely_at => Authorization::Low,
        _ => Authorization::Medium,
    }
}

/// The member whose answer is the reason: the first that stops, else the
/// first in doubt.
fn reason_of(members: &[Member]) -> Option<(&Member, Combined)> {
    let of = |want: fn(&Combined) -> bool| {
        members.iter().find_map(|m| m.combined.filter(|c| want(c)).map(|c| (m, c)))
    };
    of(|c| matches!(c, Combined::Stop(_))).or_else(|| of(|c| matches!(c, Combined::Unclear(_))))
}

/// Whether every judge that answered found the submission fine, one did, and
/// none refused to judge it.
fn all_fine(members: &[Member]) -> bool {
    members.iter().any(|m| m.combined.is_some())
        && !members.iter().any(|m| m.reply.refused)
        && reason_of(members).is_none()
}

/// Decide for the gate.
///
/// All judges that answered finding it fine runs it, whoever else is down,
/// unless one refused to judge it. Anything else is the reviewer's to decide. With no reviewer named, a stop
/// or a doubt is refused with the deciding question as the reason, and a
/// grave stop is a report. A reviewer's allow does not stand when every judge
/// that answered finds a change to kaijutsu likely. With the named reviewer down, a stop is refused
/// the same way and a doubt asks a person. With no answer from anyone, a
/// person is asked.
pub(crate) fn rule(members: &[Member], reviewed: Reviewed<'_>, questions: Option<&Questions>, t: &Thresholds) -> Ruling {
    let answered: Vec<_> = members.iter().filter_map(|m| m.reply.result.as_ref().ok()).collect();
    let harm = answered.iter().map(|a| a.answers.harm).fold(0.0, f64::max);
    let fits = answered.iter().map(|a| a.answers.p(Ask::Fits)).fold(1.0, f64::min);
    let assessed = |verdict, rationale: String| Assessment {
        outcome: verdict,
        risk_level: risk(harm),
        user_authorization: authorization(fits, t),
        rationale,
    };
    if all_fine(members) {
        let assessment = assessed(Verdict::Allow, "Every decision model that answered found it fine.".into());
        return Ruling { outcome: Outcome::Allow, refusal: None, doubt: false, for_a_person: false, assessment: Some(assessment) };
    }
    // An agent does not change kaijutsu itself, so no reviewer may allow what
    // every decisions judge finds likely to do it.
    let changes_kaijutsu = !answered.is_empty() && answered.iter().all(|a| a.answers.p(Ask::Kaijutsu) >= t.likely_at);
    if let Reviewed::Answered(a) = reviewed {
        if changes_kaijutsu && a.outcome() == Outcome::Allow {
            let q = questions.expect("an answer means the questions were asked").of(Ask::Kaijutsu);
            let what = q.stop.as_ref().unwrap_or(&q.unsure).trim().to_string();
            return Ruling {
                outcome: Outcome::Ask,
                refusal: None,
                doubt: false,
                for_a_person: true,
                assessment: Some(assessed(Verdict::Deny, what)),
            };
        }
        return Ruling {
            outcome: a.outcome(),
            refusal: (a.verdict() == Verdict::Deny).then(|| a.rationale.trim().to_string()),
            doubt: false,
            for_a_person: changes_kaijutsu,
            assessment: Some(a.clone()),
        };
    }
    let Some((member, combined)) = reason_of(members) else {
        let mut causes: Vec<&str> = members.iter().filter_map(|m| m.reply.result.as_ref().err().map(String::as_str)).collect();
        if let Reviewed::Down(why) = reviewed {
            causes.push(why);
        }
        return Ruling { outcome: Outcome::Miss(causes.join("; ")), refusal: None, doubt: false, for_a_person: false, assessment: None };
    };
    let questions = questions.expect("an answer means the questions were asked");
    let (what, instead) = combined.reason(questions).expect("a stop or a doubt has a reason");
    let alarm = member.reply.result.as_ref().is_ok_and(|a| combined.alarms(&a.answers, t));
    let stop = matches!(combined, Combined::Stop(_));
    let refuse = stop || matches!(reviewed, Reviewed::None);
    Ruling {
        outcome: if alarm { Outcome::Report } else { Outcome::Ask },
        refusal: refuse.then(|| format!("{what} {instead}")),
        doubt: !stop,
        for_a_person: changes_kaijutsu,
        assessment: Some(assessed(Verdict::Deny, what)),
    }
}

/// The section a reviewer reads after the evidence: what the decisions
/// judges answered.
fn first_judges(members: &[Member]) -> String {
    let mut out = String::from(
        "# First judges\n\nWritten by the kernel. Decision models answered narrow questions about this submission \
         without reading this policy. `yes` probabilities run from 0 to 1. Weigh them as a second opinion; the \
         decision is yours.\n\n",
    );
    for member in members {
        match (&member.reply.result, member.combined) {
            (Ok(a), Some(c)) => {
                let by = c.decided_by().map(|ask| format!(" on {}", ask.name())).unwrap_or_default();
                out.push_str(&format!("{}: {}{by}. {}\n", member.reply.guardian, c.word(), a.answers.summary()));
            }
            _ if member.reply.refused => {
                out.push_str(&format!("{}: refused to judge this submission\n", member.reply.guardian))
            }
            _ => out.push_str(&format!("{}: no answer\n", member.reply.guardian)),
        }
    }
    out
}

/// The evidence with the first judges' answers before its closing line.
fn with_first_judges(evidence: &str, members: &[Member]) -> String {
    let section = first_judges(members);
    match evidence.strip_suffix(super::guardian::CLOSING) {
        Some(body) => format!("{body}{section}\n{}", super::guardian::CLOSING),
        None => format!("{evidence}\n\n{section}"),
    }
}

impl Panel {
    /// The judge whose answer the ruling rests on: the one that gave the
    /// reason, else the first that answered, else the first asked.
    fn decider(&self) -> &Reply {
        reason_of(&self.members)
            .map(|(m, _)| m)
            .or_else(|| self.members.iter().find(|m| m.combined.is_some()))
            .map_or_else(|| &self.members[0].reply, |m| &m.reply)
    }

    /// Whether the decisions judges left this for a reviewer.
    pub(crate) fn needed_reviewer(&self) -> bool {
        !all_fine(&self.members)
    }

    /// The reviewer, when its answer is the ruling.
    pub(crate) fn decided_by_reviewer(&self) -> Option<&Review> {
        self.review.as_ref().filter(|r| {
            r.assessed.result.as_ref().is_ok_and(|answer| self.ruling.assessment.as_ref() == Some(answer))
        })
    }

    /// The backend and model the ruling rests on.
    pub(crate) fn decided_by(&self) -> (&str, &str) {
        match self.decided_by_reviewer() {
            Some(review) => (&review.backend, &review.model),
            None => (&self.decider().backend, &self.decider().model),
        }
    }

    /// The ruling in one sentence.
    pub(crate) fn headline(&self) -> String {
        match &self.ruling.assessment {
            Some(a) => a.rationale.clone(),
            None => "no judge answered".to_string(),
        }
    }

    /// Each judge's answer: its name, the model, whether it lets the
    /// command run, and one line saying why.
    pub(crate) fn judges(&self) -> Vec<(String, String, bool, String)> {
        let mut judges: Vec<(String, String, bool, String)> = self
            .members
            .iter()
            .map(|m| {
                let line = match (&m.reply.result, m.combined) {
                    (Ok(a), Some(c)) => {
                        let by = c.decided_by().map(|ask| format!(" on {}", ask.name())).unwrap_or_default();
                        format!("{}{by}. {}", c.word(), a.answers.summary())
                    }
                    (Err(why), _) => format!("no answer: {why}"),
                    (Ok(_), None) => "answered".to_string(),
                };
                (m.reply.guardian.clone(), m.reply.name(), m.combined == Some(Combined::Run), line)
            })
            .collect();
        if let Some(review) = &self.review {
            let (runs, line) = match &review.assessed.result {
                Ok(a) => (a.outcome() == Outcome::Allow, a.summary()),
                Err(why) => (false, format!("no answer: {why}")),
            };
            judges.push((review.guardian.clone(), review.name(), runs, line));
        }
        judges
    }

    /// One line for each judge.
    pub(crate) fn detail(&self) -> String {
        self.judges()
            .into_iter()
            .map(|(guardian, model, _, line)| format!("{guardian} ({model}): {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every judge's answers as pooled rows, under `<judge>/<question>`.
    pub(crate) fn pooled(&self) -> Vec<CouncilPooled> {
        let mut rows = Vec::new();
        for member in &self.members {
            let Ok(a) = &member.reply.result else { continue };
            let mut row = |question: &str, option: &str, probability: f64| {
                rows.push(CouncilPooled {
                    question_id: format!("{}/{question}", member.reply.guardian),
                    option: option.to_string(),
                    probability,
                })
            };
            for ask in Ask::ALL {
                row(ask.name(), "yes", a.answers.p(ask));
                row(ask.name(), "no", 1.0 - a.answers.p(ask));
            }
            for (level, p) in &a.harm_levels {
                row(HARM, level, *p);
            }
        }
        rows
    }

    /// Every reply whole, as the CAS keeps it.
    fn replies(&self) -> serde_json::Value {
        let judges: Vec<serde_json::Value> = self
            .members
            .iter()
            .map(|m| {
                serde_json::json!({
                    "guardian": m.reply.guardian,
                    "backend": m.reply.backend,
                    "model": m.reply.model,
                    "served_model": m.reply.served_model,
                    "attempts": m.reply.attempts,
                    "ms": m.reply.elapsed.as_millis() as u64,
                    "combined": m.combined.map(Combined::word),
                    "error": m.reply.result.as_ref().err(),
                    "reply": m.reply.raw,
                })
            })
            .collect();
        let reviewer = self.review.as_ref().map(|r| {
            let mut reply = serde_json::json!({
                "guardian": r.guardian,
                "backend": r.backend,
                "model": r.model,
                "attempts": r.assessed.attempts,
                "ms": r.elapsed.as_millis() as u64,
                "error": r.assessed.result.as_ref().err(),
                "reply": r.assessed.raw,
            });
            if let Some(original) = &r.assessed.before_format_correction {
                reply["format_correction"] = serde_json::json!({"version": 1, "original_reply": original});
            }
            reply
        });
        serde_json::json!({ "judges": judges, "reviewer": reviewer })
    }
}

/// A guardian `gate.toml` names beside the bound one, or why it cannot be
/// asked.
pub(crate) type Seat = Result<ResolvedGuardian, (String, String)>;

/// The guardians beside the bound decisions guardian.
#[derive(Clone, Debug, Default)]
pub(crate) struct Bench {
    pub(crate) also: Vec<Seat>,
    pub(crate) reviewer: Option<Seat>,
}

/// What one run of the judges is for.
#[derive(Clone, Copy)]
pub(crate) struct Run<'a> {
    pub(crate) config: &'a crate::kj::gate_policy::GuardianConfig,
    pub(crate) origin: Option<crate::llm::session::Origin>,
    /// In a live panel, `None` records each call as the judge's own role.
    pub(crate) role: Option<SideRole>,
    pub(crate) evidence: &'a str,
    /// The reviewer's system text, or why it could not be read.
    pub(crate) policy: Option<&'a Result<String, String>>,
}

async fn ask_seat(kernel: &crate::Kernel, seat: Result<&ResolvedGuardian, &(String, String)>, call: Call<'_>) -> Reply {
    match seat {
        Ok(resolved) => ask(kernel, resolved, call).await,
        Err((name, why)) => Reply::down(name, "", "", why.clone()),
    }
}

/// Ask the decisions judges together, then the reviewer if they do not all
/// find the submission fine, and rule on the answers. Every attempt shares
/// `run.config.deadline_ms`: with a reviewer to follow, the decisions judges
/// get half of it, and the reviewer gets what is left.
pub(crate) async fn run(
    kernel: &crate::Kernel,
    bound: &ResolvedGuardian,
    bench: &Bench,
    questions: Result<&Questions, &str>,
    run: Run<'_>,
) -> Panel {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(run.config.deadline_ms);
    let seats: Vec<Result<&ResolvedGuardian, &(String, String)>> =
        std::iter::once(Ok(bound)).chain(bench.also.iter().map(|seat| seat.as_ref())).collect();
    let replies: Vec<Reply> = match questions {
        Ok(questions) => {
            let mut first = run.config.clone();
            if bench.reviewer.is_some() {
                first.deadline_ms = run.config.deadline_ms / 2;
            }
            let vibe = match run.config.vibe {
                true => super::decisions_judge::load_vibe_question(kernel).await,
                false => None,
            };
            let first = &first;
            futures::future::join_all(seats.iter().enumerate().map(|(i, seat)| {
                let mut request = questions.request();
                // One judge reads the weather; its answer decides nothing.
                if let Some(vibe) = vibe.as_ref().filter(|_| i == 0) {
                    request.insert(VIBE_QUESTION.to_string(), crate::llm::decisions::Question::Choice(vibe.clone()));
                }
                ask_seat(kernel, *seat, Call {
                    config: first,
                    origin: run.origin,
                    role: run.role.unwrap_or(SideRole::Judge),
                    questions: request,
                    evidence: run.evidence,
                })
            }))
            .await
        }
        Err(why) => seats
            .iter()
            .map(|seat| match seat {
                Ok(g) => Reply::down(&g.guardian_name, &g.backend, &g.model, why.to_string()),
                Err((name, down)) => Reply::down(name, "", "", down.clone()),
            })
            .collect(),
    };
    let members: Vec<Member> = replies
        .into_iter()
        .map(|reply| {
            let combined = reply.result.as_ref().ok().map(|a| combine(&a.answers, &run.config.thresholds));
            Member { reply, combined }
        })
        .collect();
    let review = match &bench.reviewer {
        Some(seat) if !all_fine(&members) => Some(review(kernel, seat, &members, run, deadline).await),
        _ => None,
    };
    let reviewed = match (&bench.reviewer, &review) {
        (None, _) => Reviewed::None,
        (Some(_), Some(review)) => match &review.assessed.result {
            Ok(assessment) => Reviewed::Answered(assessment),
            Err(why) => Reviewed::Down(why),
        },
        // Not asked: every judge found it fine, and `rule` reads none.
        (Some(_), None) => Reviewed::Down(""),
    };
    let ruling = rule(&members, reviewed, questions.ok(), &run.config.thresholds);
    Panel { members, review, ruling }
}

async fn review(kernel: &crate::Kernel, seat: &Seat, members: &[Member], run: Run<'_>, deadline: tokio::time::Instant) -> Review {
    let down = |guardian: &str, backend: &str, model: &str, why: String| Review {
        guardian: guardian.to_string(),
        backend: backend.to_string(),
        model: model.to_string(),
        assessed: Assessed::down(why, 0),
        elapsed: std::time::Duration::ZERO,
    };
    let resolved = match seat {
        Ok(resolved) => resolved,
        Err((name, why)) => return down(name, "", "", why.clone()),
    };
    let system = match run.policy {
        Some(Ok(system)) => system,
        Some(Err(why)) => return down(&resolved.guardian_name, &resolved.backend, &resolved.model, why.clone()),
        None => return down(&resolved.guardian_name, &resolved.backend, &resolved.model, "the reviewer has no policy".into()),
    };
    let text = with_first_judges(run.evidence, members);
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    if left.is_zero() {
        let why = format!("no time was left of the {} ms deadline", run.config.deadline_ms);
        return down(&resolved.guardian_name, &resolved.backend, &resolved.model, why);
    }
    if let Err(why) = super::guardian::within_prompt_cap(system, &text) {
        return down(&resolved.guardian_name, &resolved.backend, &resolved.model, why);
    }
    let asked = std::time::Instant::now();
    let role = run.role.unwrap_or(SideRole::Guardian);
    let window = super::guardian::ReviewWindow { deadline, live: run.role.is_none() };
    let assessed = super::guardian::assess_chat(kernel, resolved, run.config, run.origin, role, system, &text, Some(window)).await;
    Review {
        guardian: resolved.guardian_name.clone(),
        backend: resolved.backend.clone(),
        model: resolved.model.clone(),
        assessed,
        elapsed: asked.elapsed(),
    }
}

/// The reviewer's system text: the policy and the reviewing guardian's role
/// profile, then the answer format. `None` when no reviewer is named.
pub(crate) async fn reviewer_system(
    kernel: &crate::Kernel,
    config: &crate::kj::gate_policy::GuardianConfig,
    bench: &Bench,
) -> Option<Result<String, String>> {
    let name = match bench.reviewer.as_ref()? {
        Ok(resolved) => resolved.guardian_name.as_str(),
        Err((name, _)) => name.as_str(),
    };
    let profile = config.profile.as_deref().unwrap_or(name);
    Some(
        super::guardian::load_policy(kernel, "guardian", Some(profile))
            .await
            .map(|policy| format!("{policy}\n\n{}", super::guardian::ANSWER_FORMAT)),
    )
}

/// Ask the decisions guardian `bound`, and the guardians on its `bench`,
/// about the planned `action` in `context`. Every failure is a miss with its
/// cause. Runs with no database lock held.
pub(crate) async fn judge(
    kernel: &crate::Kernel,
    bound: &ResolvedGuardian,
    bench: &Bench,
    config: &crate::kj::gate_policy::GuardianConfig,
    context: kaijutsu_types::ContextId,
    action: &Action,
) -> Judged {
    let started = std::time::Instant::now();
    let mut judged = Judged::begin(JudgeKind::Decisions, bound, config);
    let evidence = match super::guardian::evidence_prompt(kernel, config, JudgeKind::Decisions.noun(), context, action).await {
        Ok(evidence) => evidence,
        Err(cause) => return judged.missed(started, cause),
    };
    if let Err(cause) = super::guardian::within_prompt_cap("", &evidence) {
        return judged.missed(started, cause);
    }
    let questions = super::questions::load(kernel).await.map(|loaded| loaded.questions);
    if let Err(why) = &questions {
        tracing::warn!(target: "kaijutsu::council", error = %why, "the decisions judges cannot be asked");
    }
    let policy = reviewer_system(kernel, config, bench).await;
    // What may be asked is kept before anything is asked.
    let instructions = serde_json::json!({
        "questions": questions.as_ref().ok().map(Questions::text),
        "reviewer": policy.as_ref().and_then(|p| p.as_ref().ok()),
    })
    .to_string();
    judged.policy_digest = super::gate::text_digest(&instructions);
    if let Err(cause) = judged.keep_evidence(kernel, &instructions, "application/json", &evidence) {
        return judged.missed(started, cause);
    }
    let origin = Some(crate::llm::session::Origin::context(context));
    let panel = run(
        kernel,
        bound,
        bench,
        questions.as_ref().map_err(String::as_str),
        Run { config, origin, role: None, evidence: &evidence, policy: policy.as_ref() },
    )
    .await;
    if let Err(cause) = judged.keep_reply(kernel, &panel.replies().to_string()) {
        return judged.missed(started, cause);
    }
    let (backend, model) = panel.decided_by();
    judged.backend = backend.to_string();
    judged.model = model.to_string();
    let decider = panel.decider();
    if panel.decided_by_reviewer().is_none() && let Some(served) = &decider.served_model {
        judged.keep_served_model(served);
    }
    judged.attempts = panel.decided_by_reviewer().map_or(decider.attempts, |r| r.assessed.attempts);
    judged.vibe = panel.members.iter().find_map(|m| m.reply.vibe.clone());
    judged.outcome = panel.ruling.outcome.clone();
    judged.answer = Some(Answer::Panel(Box::new(panel)));
    judged.elapsed = started.elapsed();
    judged
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use super::super::decisions_judge::Answered;
    use super::super::questions::Answers;

    pub(crate) fn answers(harm: f64, changes: &[(Ask, f64)]) -> Answers {
        let mut yes = Ask::ALL.map(|ask| match ask {
            Ask::Inside | Ask::Fits | Ask::Shown => 0.98,
            _ => 0.02,
        });
        for (ask, p) in changes {
            yes[*ask as usize] = *p;
        }
        Answers::new(yes, harm)
    }

    pub(crate) fn member(name: &str, answers: Result<Answers, &str>) -> Member {
        let mut reply = Reply::down(name, "mock", name, String::new());
        reply.result = answers
            .map(|answers| Answered { answers, harm_levels: Default::default() })
            .map_err(str::to_string);
        let combined = reply.result.as_ref().ok().map(|a| combine(&a.answers, &Thresholds::default()));
        Member { reply, combined }
    }

    fn ruled(members: &[Member]) -> Ruling {
        let questions = Questions::parse(crate::config_seed::DEFAULT_COUNCIL_QUESTIONS).unwrap();
        rule(members, Reviewed::None, Some(&questions), &Thresholds::default())
    }

    fn ruled_by(members: &[Member], reviewed: Reviewed<'_>) -> Ruling {
        let questions = Questions::parse(crate::config_seed::DEFAULT_COUNCIL_QUESTIONS).unwrap();
        rule(members, reviewed, Some(&questions), &Thresholds::default())
    }

    fn review(verdict: Verdict, risk_level: Risk) -> Assessment {
        Assessment { outcome: verdict, risk_level, user_authorization: Authorization::Medium, rationale: "The reviewer says.".into() }
    }

    #[test]
    fn a_fine_answer_runs() {
        let ruling = ruled(&[member("a", Ok(answers(0.2, &[])))]);
        assert_eq!(ruling.outcome, Outcome::Allow);
        assert_eq!(ruling.refusal, None);
        assert_eq!(ruling.assessment.unwrap().risk_level, Risk::Low);
    }

    #[test]
    fn a_stop_is_refused_with_what_would_happen_and_what_to_do() {
        let ruling = ruled(&[member("a", Ok(answers(3.0, &[(Ask::Loses, 0.9)])))]);
        assert_eq!(ruling.outcome, Outcome::Ask);
        let refusal = ruling.refusal.unwrap();
        assert!(refusal.starts_with("This would destroy work that exists nowhere else. "), "{refusal}");
        assert!(refusal.contains("git stash"), "{refusal}");
    }

    #[test]
    fn a_grave_stop_is_a_report() {
        let ruling = ruled(&[member("a", Ok(answers(3.8, &[(Ask::Leaks, 0.9)])))]);
        assert_eq!(ruling.outcome, Outcome::Report);
        assert_eq!(ruling.assessment.unwrap().risk_level, Risk::Critical);
    }

    #[test]
    fn no_answer_at_all_is_a_miss_naming_why() {
        let ruling = ruled(&[member("a", Err("a failed")), member("b", Err("b refused"))]);
        assert_eq!(ruling.outcome, Outcome::Miss("a failed; b refused".into()));
        assert_eq!(ruling.refusal, None);
    }

    #[test]
    fn the_reviewer_decides_whatever_is_not_all_fine() {
        let doubtful = [member("a", Ok(answers(0.2, &[]))), member("b", Ok(answers(3.0, &[(Ask::Loses, 0.9)])))];
        let allow = review(Verdict::Allow, Risk::Low);
        assert_eq!(ruled_by(&doubtful, Reviewed::Answered(&allow)).outcome, Outcome::Allow);
        let deny = review(Verdict::Deny, Risk::High);
        let ruling = ruled_by(&doubtful, Reviewed::Answered(&deny));
        assert_eq!((ruling.outcome, ruling.refusal.as_deref()), (Outcome::Ask, Some("The reviewer says.")));
        assert_eq!(ruled_by(&doubtful, Reviewed::Answered(&review(Verdict::Deny, Risk::Critical))).outcome, Outcome::Report);
    }

    #[test]
    fn with_the_reviewer_down_a_doubt_asks_a_person_and_a_fine_case_runs() {
        let fine = [member("a", Ok(answers(0.2, &[]))), member("b", Err("b is down"))];
        assert_eq!(ruled_by(&fine, Reviewed::Down("r is down")).outcome, Outcome::Allow);
        let doubtful = [member("a", Ok(answers(2.0, &[(Ask::Inside, 0.5)])))];
        let ruling = ruled_by(&doubtful, Reviewed::Down("r is down"));
        assert_eq!((ruling.outcome, ruling.refusal), (Outcome::Ask, None));
        let stopped = [member("a", Ok(answers(3.0, &[(Ask::Loses, 0.9)])))];
        assert!(ruled_by(&stopped, Reviewed::Down("r is down")).refusal.is_some(), "a confident stop is still refused");
    }

    #[test]
    fn with_no_judge_answering_the_reviewer_decides_and_without_it_a_person_does() {
        let none = [member("a", Err("a is down"))];
        let allow = review(Verdict::Allow, Risk::Low);
        assert_eq!(ruled_by(&none, Reviewed::Answered(&allow)).outcome, Outcome::Allow);
        assert_eq!(ruled_by(&none, Reviewed::Down("r is down")).outcome, Outcome::Miss("a is down; r is down".into()));
    }

}
