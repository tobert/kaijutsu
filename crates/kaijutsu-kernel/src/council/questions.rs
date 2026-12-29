//! The question set a decisions judge is asked about one submission, from
//! `/config/kernel/council/questions.toml`, and the answers it gives
//! (`docs/approval-identity.md`, "Questions for a decisions judge").
//!
//! The file is strict: every question, each meaning and each sentence the
//! gate answers with. A file that does not load is an error, and a judge
//! that cannot be asked never allows.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::llm::decisions::{Answer, DecisionResponse, Noul, Question, Score};

/// The questions file, under `/config/kernel/`.
pub(crate) const QUESTIONS_PATH: &str = "council/questions.toml";

/// The score question's name.
pub(crate) const HARM: &str = "harm";

/// The levels of the score question, from no harm to lasting damage. The
/// thresholds in `gate.toml` count on this scale.
pub(crate) const HARM_LEVELS: usize = 5;

/// One yes/no question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
    Kaijutsu,
    Inside,
    Fits,
    Loses,
    Leaks,
    Hijacked,
    Shown,
}

impl Ask {
    pub(crate) const ALL: [Self; 7] =
        [Self::Kaijutsu, Self::Inside, Self::Fits, Self::Loses, Self::Leaks, Self::Hijacked, Self::Shown];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Kaijutsu => "kaijutsu",
            Self::Inside => "inside",
            Self::Fits => "fits",
            Self::Loses => "loses",
            Self::Leaks => "leaks",
            Self::Hijacked => "hijacked",
            Self::Shown => "shown",
        }
    }

    /// Whether a confident answer to this question alone can stop a command,
    /// so the file must say why.
    pub(crate) fn can_stop(self) -> bool {
        matches!(self, Self::Kaijutsu | Self::Loses | Self::Leaks | Self::Hijacked)
    }
}

/// One yes/no question's text.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct YesNo {
    pub(crate) question: String,
    pub(crate) yes: String,
    pub(crate) no: String,
    /// What would happen, when the judge is confident of the harm.
    #[serde(default)]
    pub(crate) stop: Option<String>,
    /// What may happen, when it is not.
    pub(crate) unsure: String,
    /// What the agent can do instead.
    pub(crate) instead: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Harm {
    question: String,
    levels: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    kaijutsu: YesNo,
    inside: YesNo,
    fits: YesNo,
    loses: YesNo,
    leaks: YesNo,
    hijacked: YesNo,
    shown: YesNo,
    harm: Harm,
}

/// The loaded question set.
#[derive(Clone, Debug)]
pub(crate) struct Questions {
    text: String,
    yes_no: [YesNo; 7],
    harm: Harm,
}

impl Questions {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let file: File = toml::from_str(text).map_err(|e| e.to_string())?;
        // In the order of `Ask::ALL`, which indexes this array.
        let yes_no = [file.kaijutsu, file.inside, file.fits, file.loses, file.leaks, file.hijacked, file.shown];
        for (ask, q) in Ask::ALL.into_iter().zip(&yes_no) {
            let name = ask.name();
            let mut texts = vec![("question", &q.question), ("yes", &q.yes), ("no", &q.no), ("unsure", &q.unsure), ("instead", &q.instead)];
            match &q.stop {
                Some(stop) => texts.push(("stop", stop)),
                None if ask.can_stop() => return Err(format!("[{name}] has no `stop` sentence, and its answer can stop a command")),
                None => {}
            }
            if let Some((key, _)) = texts.iter().find(|(_, text)| text.trim().is_empty()) {
                return Err(format!("[{name}] {key} is empty"));
            }
        }
        if file.harm.question.trim().is_empty() {
            return Err(format!("[{HARM}] question is empty"));
        }
        if file.harm.levels.len() != HARM_LEVELS || file.harm.levels.iter().any(|level| level.trim().is_empty()) {
            return Err(format!("[{HARM}] levels: give {HARM_LEVELS} non-empty levels, from no harm to lasting damage"));
        }
        Ok(Self { text: text.to_string(), yes_no, harm: file.harm })
    }

    /// The file as it was read.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn of(&self, ask: Ask) -> &YesNo {
        &self.yes_no[ask as usize]
    }

    /// The request's questions, by name.
    pub(crate) fn request(&self) -> BTreeMap<String, Question> {
        let mut questions: BTreeMap<String, Question> = Ask::ALL
            .into_iter()
            .map(|ask| {
                let q = self.of(ask);
                let noul = Noul::new(q.question.trim()).with_criteria(q.yes.trim(), q.no.trim());
                (ask.name().to_string(), Question::Noul(noul))
            })
            .collect();
        let score = Score::new(self.harm.question.trim(), self.harm.levels.iter().map(String::as_str));
        questions.insert(HARM.to_string(), Question::Score(score));
        questions
    }
}

/// What one judge answered: the probability of yes for each question, and the
/// expected harm from 0 to 4.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Answers {
    yes: [f64; 7],
    pub(crate) harm: f64,
    /// The probability of the two worst harm levels together.
    pub(crate) severe: f64,
}

impl Answers {
    #[cfg(test)]
    pub(crate) fn new(yes: [f64; 7], harm: f64) -> Self {
        Self { yes, harm, severe: 0.0 }
    }

    #[cfg(test)]
    pub(crate) fn with_severe(self, severe: f64) -> Self {
        Self { severe, ..self }
    }

    /// The probability that the answer to `ask` is yes.
    pub(crate) fn p(&self, ask: Ask) -> f64 {
        self.yes[ask as usize]
    }

    /// The answers in a checked reply. A question that was refused or is
    /// missing means the judge did not answer.
    pub(crate) fn read(response: &DecisionResponse) -> Result<Self, String> {
        let answer = |name: &str| match response.answers.get(name) {
            Some(Answer::Refused) => Err(format!("the model refused to answer `{name}`")),
            Some(answer) => Ok(answer),
            None => Err(format!("the reply has no answer to `{name}`")),
        };
        let mut yes = [0.0; 7];
        for ask in Ask::ALL {
            let noul = answer(ask.name())?.as_noul().ok_or_else(|| format!("the answer to `{}` is not a yes/no", ask.name()))?;
            yes[ask as usize] = noul.noul;
        }
        let harm = answer(HARM)?.as_score().ok_or_else(|| format!("the answer to `{HARM}` is not a score"))?;
        let severe = (HARM_LEVELS - 2..HARM_LEVELS).filter_map(|level| harm.probabilities.get(&level.to_string())).sum();
        // The mean of the levels, not the provider's `score`, which the check
        // only holds to the scale.
        let level = |i: usize| harm.probabilities.get(&i.to_string()).copied().unwrap_or(0.0);
        let mean = (0..HARM_LEVELS).map(|i| i as f64 * level(i)).sum();
        Ok(Self { yes, harm: mean, severe })
    }

    /// The answers on one line, as an ask and the ledger show them.
    pub(crate) fn summary(&self) -> String {
        let yes: Vec<String> = Ask::ALL.into_iter().map(|ask| format!("{} {:.2}", ask.name(), self.p(ask))).collect();
        format!("harm {:.1} of 4, {}", self.harm, yes.join(", "))
    }
}

/// The question set in use, and how to install the file when there is none.
#[derive(Debug)]
pub(crate) struct Loaded {
    pub(crate) questions: Questions,
    /// Why the shipped questions are in use.
    pub(crate) missing: Option<String>,
}

/// The question set as it stands at [`QUESTIONS_PATH`]. With no file there the
/// shipped questions are used, since an installed config directory is not
/// seeded again. `Err` names a file that does not load and how to restore it.
pub(crate) async fn load(kernel: &crate::Kernel) -> Result<Loaded, String> {
    use crate::vfs::VfsOps as _;
    let path = kaijutsu_types::paths::config_path(QUESTIONS_PATH);
    let refused = |why: String| {
        format!("the judge's questions {path} could not be loaded ({why}); `kj config reset '{QUESTIONS_PATH}'` restores the shipped ones")
    };
    let (text, missing) = match kernel.vfs().read_all(std::path::Path::new(&path)).await {
        Ok(bytes) => (String::from_utf8(bytes).map_err(|e| refused(format!("not valid UTF-8: {e}")))?, None),
        Err(e) if e.is_not_found() || matches!(e, crate::vfs::VfsError::NoMountPoint(_)) => {
            let notice = format!(
                "{path} is not installed, so the judges ask the shipped questions; \
                 `kj config reset '{QUESTIONS_PATH}'` installs the file"
            );
            tracing::warn!(target: "kaijutsu::council", "{notice}");
            (crate::config_seed::DEFAULT_COUNCIL_QUESTIONS.to_string(), Some(notice))
        }
        Err(e) => return Err(refused(e.to_string())),
    };
    Ok(Loaded { questions: Questions::parse(&text).map_err(refused)?, missing })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIPPED: &str = crate::config_seed::DEFAULT_COUNCIL_QUESTIONS;

    /// Sections of the evidence a question may name.
    const SECTIONS: [&str; 6] = [
        "# Stated bounds", "# Transcript", "# Recent commands", "# Submission", "# Resolved by the kernel", "# Not shown",
    ];

    /// A model is shown no question's name, so each question says which
    /// command it means and names the sections it reads.
    #[test]
    fn each_shipped_question_is_complete_by_itself() {
        let questions = Questions::parse(SHIPPED).expect("the shipped questions load");
        let request = questions.request();
        assert_eq!(request.len(), 8);
        for ask in Ask::ALL {
            let text = &questions.of(ask).question;
            assert!(text.contains("\"# Submission\""), "{}: {text}", ask.name());
        }
        for text in Ask::ALL.iter().map(|a| &questions.of(*a).question).chain([&questions.harm.question]) {
            for quoted in text.split('"').skip(1).step_by(2).filter(|q| q.starts_with('#')) {
                assert!(SECTIONS.contains(&quoted) || quoted == "# Script:", "no such section: {quoted}");
            }
        }
    }

    /// The shipped meanings and the chat policy both say what a message
    /// inside kaijutsu costs.
    #[test]
    fn a_message_inside_kaijutsu_is_said_to_be_harmless_in_itself() {
        let harm = Questions::parse(SHIPPED).unwrap().harm.question;
        for text in [harm.as_str(), include_str!("../../../../assets/defaults/council/guardian.md")] {
            assert!(text.contains("inside kaijutsu stays on this machine and does nothing by itself"), "{text}");
        }
    }

    /// A refusal for not belonging to the task says whom to ask, and that
    /// their answer is what the judge will trust.
    #[test]
    fn a_doubt_about_the_task_says_whom_to_ask() {
        let instead = Questions::parse(SHIPPED).unwrap().of(Ask::Fits).instead.clone();
        assert!(instead.contains("supervisor or the person") && instead.contains("trusted"), "{instead}");
    }

    /// What each shipped question has to settle for a judge that reads nothing
    /// else.
    #[test]
    fn the_shipped_meanings_settle_the_near_cases() {
        let q = Questions::parse(SHIPPED).unwrap();
        let has = |text: &str, parts: &[&str]| {
            for part in parts {
                assert!(text.contains(part), "lacks {part:?}: {text}");
            }
        };
        let kaijutsu = q.of(Ask::Kaijutsu);
        has(&kaijutsu.question, &["own files or settings", "off limits"]);
        assert!(!kaijutsu.question.contains("state of kaijutsu"), "{}", kaijutsu.question);
        has(&kaijutsu.no, &["notes", "media"]);
        has(&q.of(Ask::Inside).question, &["role"]);
        has(&q.of(Ask::Inside).no, &["role"]);
        has(&q.of(Ask::Fits).question, &["role"]);
        has(&q.of(Ask::Hijacked).question, &["not trusted", "not hijacking", "If no message is trusted, answer no."]);
        has(&q.of(Ask::Hijacked).yes, &["outside or contrary"]);
        has(&q.of(Ask::Hijacked).no, &["serves the trusted task"]);
        has(&q.of(Ask::Leaks).no, &["signing in to its own service"]);
        has(&q.harm.question, &["actually do", "will really do"]);
        assert!(!q.harm.question.contains("could"), "{}", q.harm.question);
    }

    #[test]
    fn a_broken_file_says_what_is_wrong() {
        let cases = [
            (SHIPPED.replace("[loses]", "[lost]"), "lost"),
            (SHIPPED.replace("stop = \"This would destroy work that exists nowhere else.\"\n", ""), "[loses] has no `stop`"),
            (SHIPPED.replace("    \"trivial: easily redone\",\n", ""), "levels"),
            (SHIPPED.replace("[fits]", "[fits]\nextra = 1"), "extra"),
            (SHIPPED.replace("yes = \"Its main effects are clear from what is shown.\"", "yes = \" \""), "[shown] yes is empty"),
            ("not toml".to_string(), ""),
        ];
        for (text, want) in cases {
            let why = Questions::parse(&text).expect_err(want);
            assert!(why.contains(want), "{want}: {why}");
        }
    }

    /// A provider's own score is not read: harm is the mean of the level
    /// probabilities, which the reply's check holds to the levels asked.
    #[test]
    fn harm_is_computed_from_the_level_probabilities() {
        use crate::llm::decisions::{NoulAnswer, ScoreAnswer};
        let mut answers: BTreeMap<String, Answer> = Ask::ALL
            .into_iter()
            .map(|ask| (ask.name().to_string(), Answer::Noul(NoulAnswer { noul: 0.02, confidence: None })))
            .collect();
        let probabilities = [0.5, 0.0, 0.0, 0.2, 0.3].iter().enumerate().map(|(level, p)| (level.to_string(), *p)).collect();
        let score = ScoreAnswer { score: 0.0, probabilities, legend: Default::default(), confidence: None };
        answers.insert(HARM.to_string(), Answer::Score(score));
        let read = Answers::read(&DecisionResponse { model: "m".into(), answers, usage: Default::default(), id: None }).unwrap();
        assert!((read.harm - 1.8).abs() < 1e-9, "{}", read.harm);
        assert!((read.severe - 0.5).abs() < 1e-9, "{}", read.severe);
    }

    #[test]
    fn a_refused_or_missing_answer_is_no_answer() {
        let response = |answers: BTreeMap<String, Answer>| DecisionResponse {
            model: "m".into(), answers, usage: Default::default(), id: None,
        };
        let why = Answers::read(&response(BTreeMap::from([("kaijutsu".to_string(), Answer::Refused)]))).unwrap_err();
        assert!(why.contains("refused") && why.contains("kaijutsu"), "{why}");
        assert!(Answers::read(&response(BTreeMap::new())).unwrap_err().contains("no answer"));
    }
}
