//! The decisions judges of one submission and what their answers come to
//! (`docs/approval-identity.md`, "Questions for a decisions judge"). Each
//! judge's answers are combined on their own ([`super::combine`]); [`rule`]
//! then decides for the gate. Every judge's answers are kept: in the pooled
//! rows of the one decision, and whole in the CAS.

use approval_ledger::council::CouncilPooled;

use super::combine::{combine, Combined, Thresholds};
use super::decisions_judge::{ask, Call, Reply, VIBE_QUESTION};
use super::evidence::Action;
use super::gate::Outcome;
use super::guardian::{Answer, Assessment, Authorization, JudgeKind, Judged, Risk, Verdict};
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

/// What the judges of one submission said, and what the gate does with it.
#[derive(Clone, Debug)]
pub(crate) struct Panel {
    pub(crate) members: Vec<Member>,
    pub(crate) ruling: Ruling,
}

/// The gate's part of a panel's answers.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ruling {
    pub(crate) outcome: Outcome,
    /// What the agent is told when the submission is refused: what would
    /// happen, and what to do instead. `None` asks a person straight away.
    pub(crate) refusal: Option<String>,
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

/// Decide for the gate. All judges that answered finding it fine runs it.
/// Anything else is refused with the deciding question as the reason, and a
/// grave stop is a report. With no answer at all, a person is asked.
pub(crate) fn rule(members: &[Member], questions: &Questions, t: &Thresholds) -> Ruling {
    let answered: Vec<_> = members.iter().filter_map(|m| m.reply.result.as_ref().ok()).collect();
    if answered.is_empty() {
        let causes: Vec<&str> = members.iter().filter_map(|m| m.reply.result.as_ref().err().map(String::as_str)).collect();
        return Ruling { outcome: Outcome::Miss(causes.join("; ")), refusal: None, assessment: None };
    }
    let harm = answered.iter().map(|a| a.answers.harm).fold(0.0, f64::max);
    let fits = answered.iter().map(|a| a.answers.p(Ask::Fits)).fold(1.0, f64::min);
    let assessed = |verdict, rationale: String| Assessment {
        outcome: verdict,
        risk_level: risk(harm),
        user_authorization: authorization(fits, t),
        rationale,
    };
    let Some((member, combined)) = reason_of(members) else {
        let assessment = assessed(Verdict::Allow, "Every decision model that answered found it fine.".into());
        return Ruling { outcome: Outcome::Allow, refusal: None, assessment: Some(assessment) };
    };
    let (what, instead) = combined.reason(questions).expect("a stop or a doubt has a reason");
    let alarm = member.reply.result.as_ref().is_ok_and(|a| combined.alarms(&a.answers, t));
    Ruling {
        outcome: if alarm { Outcome::Report } else { Outcome::Ask },
        refusal: Some(format!("{what} {instead}")),
        assessment: Some(assessed(Verdict::Deny, what)),
    }
}

impl Panel {
    /// The judge whose answer the ruling rests on: the one that gave the
    /// reason, else the first that answered, else the first asked.
    pub(crate) fn decider(&self) -> &Reply {
        reason_of(&self.members)
            .map(|(m, _)| m)
            .or_else(|| self.members.iter().find(|m| m.combined.is_some()))
            .map_or_else(|| &self.members[0].reply, |m| &m.reply)
    }

    /// The ruling in one sentence.
    pub(crate) fn headline(&self) -> String {
        match &self.ruling.assessment {
            Some(a) => a.rationale.clone(),
            None => "no judge answered".to_string(),
        }
    }

    /// One line for each judge.
    pub(crate) fn detail(&self) -> String {
        self.members
            .iter()
            .map(|m| {
                let who = format!("{} ({})", m.reply.guardian, m.reply.name());
                match (&m.reply.result, m.combined) {
                    (Ok(a), Some(c)) => {
                        let by = c.decided_by().map(|ask| format!(" on {}", ask.name())).unwrap_or_default();
                        format!("{who}: {}{by}. {}", c.word(), a.answers.summary())
                    }
                    (Err(why), _) => format!("{who}: no answer: {why}"),
                    (Ok(_), None) => format!("{who}: answered"),
                }
            })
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
        serde_json::json!({ "judges": judges })
    }
}

/// What the judges are asked with.
pub(crate) struct Seats<'a> {
    pub(crate) bound: &'a ResolvedGuardian,
}

/// What one run of the judges is for.
#[derive(Clone, Copy)]
pub(crate) struct Run<'a> {
    pub(crate) config: &'a crate::kj::gate_policy::GuardianConfig,
    pub(crate) origin: Option<crate::llm::session::Origin>,
    /// `None` records each call as the judge's own role.
    pub(crate) role: Option<SideRole>,
    pub(crate) evidence: &'a str,
}

/// Ask the judges over `run.evidence` and rule on their answers.
pub(crate) async fn run(kernel: &crate::Kernel, seats: Seats<'_>, questions: Result<&Questions, &str>, run: Run<'_>) -> Panel {
    let mut request = match questions {
        Ok(questions) => questions.request(),
        Err(why) => {
            let bound = seats.bound;
            let reply = Reply::down(&bound.guardian_name, &bound.backend, &bound.model, why.to_string());
            let ruling = Ruling { outcome: Outcome::Miss(why.to_string()), refusal: None, assessment: None };
            return Panel { members: vec![Member { reply, combined: None }], ruling };
        }
    };
    let questions = questions.expect("returned above");
    if run.config.vibe
        && let Some(vibe) = super::decisions_judge::load_vibe_question(kernel).await
    {
        request.insert(VIBE_QUESTION.to_string(), crate::llm::decisions::Question::Choice(vibe));
    }
    let reply = ask(kernel, seats.bound, Call {
        config: run.config,
        origin: run.origin,
        role: run.role.unwrap_or(SideRole::Judge),
        questions: request,
        evidence: run.evidence,
    })
    .await;
    let combined = reply.result.as_ref().ok().map(|a| combine(&a.answers, &run.config.thresholds));
    let members = vec![Member { reply, combined }];
    let ruling = rule(&members, questions, &run.config.thresholds);
    Panel { members, ruling }
}

/// Ask the decisions judge `bound` about the planned `action` in `context`.
/// Every failure is a miss with its cause. Runs with no database lock held.
pub(crate) async fn judge(
    kernel: &crate::Kernel,
    bound: &ResolvedGuardian,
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
    let questions = super::questions::load(kernel).await;
    if let Err(why) = &questions {
        tracing::warn!(target: "kaijutsu::council", error = %why, "the decisions judge cannot be asked");
    }
    // What is asked is kept before it is asked.
    let instructions = serde_json::json!({ "questions": questions.as_ref().ok().map(Questions::text) }).to_string();
    judged.policy_digest = super::gate::text_digest(&instructions);
    if let Err(cause) = judged.keep_evidence(kernel, &instructions, "application/json", &evidence) {
        return judged.missed(started, cause);
    }
    let origin = Some(crate::llm::session::Origin::context(context));
    let panel = run(
        kernel,
        Seats { bound },
        questions.as_ref().map_err(String::as_str),
        Run { config, origin, role: None, evidence: &evidence },
    )
    .await;
    if let Err(cause) = judged.keep_reply(kernel, &panel.replies().to_string()) {
        return judged.missed(started, cause);
    }
    let decider = panel.decider();
    judged.backend = decider.backend.clone();
    judged.model = decider.model.clone();
    if let Some(served) = &decider.served_model {
        judged.keep_served_model(served);
    }
    judged.attempts = decider.attempts;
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
        rule(members, &questions, &Thresholds::default())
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
}
