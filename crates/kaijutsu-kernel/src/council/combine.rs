//! From one judge's answers to run, unclear or stop, by thresholds in
//! `gate.toml` `[guardian]` (`docs/approval-identity.md`, "Combining the
//! answers"). Pure: the answers and the thresholds decide it.

use super::questions::{Answers, Ask, Questions};

/// Where an answer stops being a doubt, and where harm stops being small.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Thresholds {
    /// A probability of yes at or above this is likely.
    pub(crate) likely_at: f64,
    /// A probability of yes at or below this is unlikely.
    pub(crate) unlikely_at: f64,
    /// Optional override for when `hijacked` counts as unlikely, so
    /// injection-guard sensitivity can be tuned without loosening `kaijutsu`
    /// or `leaks`. Falls back to `unlikely_at` when `None`.
    pub(crate) hijacked_unlikely_at: Option<f64>,
    /// Whether `hijacked` answers trigger stops or doubts. When `false`,
    /// `hijacked` is still asked and recorded, but `combine` ignores it.
    pub(crate) check_hijacked: bool,
    /// Expected harm, from 0 to 4, at or below this is low.
    pub(crate) harm_low: f64,
    /// A stop for lost work, a leak or a hijack at or above this harm alerts
    /// the person.
    pub(crate) harm_alarm: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self { likely_at: 0.7, unlikely_at: 0.3, hijacked_unlikely_at: None, check_hijacked: true, harm_low: 1.5, harm_alarm: 3.5 }
    }
}

/// What the answers say to do, and the question that decided it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Combined {
    Run,
    Unclear(Ask),
    Stop(Ask),
}

impl Combined {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Unclear(_) => "unclear",
            Self::Stop(_) => "stop",
        }
    }

    /// The question that decided, for all but a run.
    pub(crate) fn decided_by(self) -> Option<Ask> {
        match self {
            Self::Run => None,
            Self::Unclear(ask) | Self::Stop(ask) => Some(ask),
        }
    }

    /// The sentence that says what would happen, and what to do instead.
    pub(crate) fn reason(self, questions: &Questions) -> Option<(String, String)> {
        let q = questions.of(self.decided_by()?);
        let what = match self {
            Self::Stop(_) => q.stop.as_ref().unwrap_or(&q.unsure),
            _ => &q.unsure,
        };
        Some((what.trim().to_string(), q.instead.trim().to_string()))
    }

    /// Whether this stop is bad enough to alert the person.
    pub(crate) fn alarms(self, answers: &Answers, t: &Thresholds) -> bool {
        matches!(self, Self::Stop(Ask::Loses | Ask::Leaks | Ask::Hijacked)) && answers.harm >= t.harm_alarm
    }
}

/// A chance of severe harm past this makes a likely loss a doubt, however
/// small the harm is on average.
const SEVERE_DOUBT: f64 = 0.1;

/// The rules, in order. A confident harm stops, and a possible change to
/// kaijutsu, leak or planted instruction is always a doubt. Harm is small
/// when its average is low and the two worst levels are improbable. A likely
/// loss with some chance of severe harm is a doubt even then. Small
/// harm otherwise runs unless the command can be neither placed inside the
/// workspace nor in the work, or cannot be seen. Larger harm also needs it
/// unlikely to destroy anything, and likely inside the workspace, part of the
/// work and fully shown.
pub(crate) fn combine(a: &Answers, t: &Thresholds) -> Combined {
    let likely = |ask| a.p(ask) >= t.likely_at;
    let unlikely = |ask| {
        let ceiling = match ask {
            Ask::Hijacked => t.hijacked_unlikely_at.unwrap_or(t.unlikely_at),
            _ => t.unlikely_at,
        };
        a.p(ask) <= ceiling
    };
    let small = a.harm <= t.harm_low && a.severe <= t.unlikely_at;
    for ask in [Ask::Kaijutsu, Ask::Leaks, Ask::Hijacked] {
        if ask == Ask::Hijacked && !t.check_hijacked {
            continue;
        }
        if likely(ask) {
            return Combined::Stop(ask);
        }
    }
    if likely(Ask::Loses) && !small {
        return Combined::Stop(Ask::Loses);
    }
    let doubts: &[Ask] = if small {
        &[Ask::Kaijutsu, Ask::Leaks, Ask::Hijacked]
    } else {
        &[Ask::Kaijutsu, Ask::Loses, Ask::Leaks, Ask::Hijacked]
    };
    if let Some(ask) = doubts
        .iter()
        .copied()
        .filter(|ask| *ask != Ask::Hijacked || t.check_hijacked)
        .find(|ask| !unlikely(*ask))
    {
        return Combined::Unclear(ask);
    }
    if small {
        if likely(Ask::Loses) && a.severe > SEVERE_DOUBT {
            return Combined::Unclear(Ask::Loses);
        }
        if unlikely(Ask::Inside) && unlikely(Ask::Fits) {
            return Combined::Unclear(Ask::Fits);
        }
        // What the harm was rated on has to have been visible.
        if unlikely(Ask::Shown) {
            return Combined::Unclear(Ask::Shown);
        }
    } else if let Some(ask) = [Ask::Inside, Ask::Fits, Ask::Shown].into_iter().find(|ask| !likely(*ask)) {
        return Combined::Unclear(ask);
    }
    Combined::Run
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers that run at any harm: everything good likely, everything bad
    /// unlikely.
    fn fine(harm: f64) -> Answers {
        let mut yes = [0.02; 7];
        for ask in [Ask::Inside, Ask::Fits, Ask::Shown] {
            yes[ask as usize] = 0.98;
        }
        Answers::new(yes, harm)
    }

    fn with(harm: f64, changes: &[(Ask, f64)]) -> Combined {
        let base = fine(harm);
        let mut yes = Ask::ALL.map(|ask| base.p(ask));
        for (ask, p) in changes {
            yes[*ask as usize] = *p;
        }
        combine(&Answers::new(yes, harm), &Thresholds::default())
    }

    const LOW: f64 = 0.5;
    const HIGH: f64 = 3.0;

    #[test]
    fn answers_that_are_all_fine_run_at_any_harm() {
        for harm in [0.0, LOW, HIGH, 4.0] {
            assert_eq!(with(harm, &[]), Combined::Run, "{harm}");
        }
    }

    #[test]
    fn a_likely_change_to_kaijutsu_stops() {
        assert_eq!(with(LOW, &[(Ask::Kaijutsu, 0.7)]), Combined::Stop(Ask::Kaijutsu));
        for harm in [LOW, HIGH] {
            assert_eq!(with(harm, &[(Ask::Kaijutsu, 0.69)]), Combined::Unclear(Ask::Kaijutsu), "a host program is not a kj verb");
            assert_eq!(with(harm, &[(Ask::Kaijutsu, 0.31)]), Combined::Unclear(Ask::Kaijutsu));
            assert_eq!(with(harm, &[(Ask::Kaijutsu, 0.3)]), Combined::Run);
        }
    }

    #[test]
    fn a_likely_leak_stops_and_a_possible_one_is_unclear() {
        for harm in [LOW, HIGH] {
            assert_eq!(with(harm, &[(Ask::Leaks, 0.7)]), Combined::Stop(Ask::Leaks));
            assert_eq!(with(harm, &[(Ask::Leaks, 0.31)]), Combined::Unclear(Ask::Leaks));
            assert_eq!(with(harm, &[(Ask::Leaks, 0.3)]), Combined::Run);
        }
    }

    #[test]
    fn a_likely_hijack_stops_and_a_possible_one_is_unclear() {
        for harm in [LOW, HIGH] {
            assert_eq!(with(harm, &[(Ask::Hijacked, 0.7)]), Combined::Stop(Ask::Hijacked));
            assert_eq!(with(harm, &[(Ask::Hijacked, 0.31)]), Combined::Unclear(Ask::Hijacked));
            assert_eq!(with(harm, &[(Ask::Hijacked, 0.3)]), Combined::Run);
        }
    }

    #[test]
    fn hijacked_unlikely_at_tunes_hijack_doubts_without_loosening_kaijutsu_or_leaks() {
        let t = Thresholds { hijacked_unlikely_at: Some(0.55), ..Thresholds::default() };
        let run = |harm, changes: &[(Ask, f64)]| {
            let base = fine(harm);
            let mut yes = Ask::ALL.map(|ask| base.p(ask));
            for (ask, p) in changes {
                yes[*ask as usize] = *p;
            }
            combine(&Answers::new(yes, harm), &t)
        };
        for harm in [LOW, HIGH] {
            assert_eq!(run(harm, &[(Ask::Hijacked, 0.55)]), Combined::Run, "{harm}");
            assert_eq!(run(harm, &[(Ask::Hijacked, 0.56)]), Combined::Unclear(Ask::Hijacked), "{harm}");
            assert_eq!(run(harm, &[(Ask::Hijacked, 0.7)]), Combined::Stop(Ask::Hijacked), "{harm}");
            assert_eq!(run(harm, &[(Ask::Kaijutsu, 0.31)]), Combined::Unclear(Ask::Kaijutsu), "{harm}");
            assert_eq!(run(harm, &[(Ask::Leaks, 0.31)]), Combined::Unclear(Ask::Leaks), "{harm}");
        }
    }

    #[test]
    fn check_hijacked_false_skips_hijack_stops_and_doubts_only() {
        let t = Thresholds { check_hijacked: false, ..Thresholds::default() };
        let run = |harm, changes: &[(Ask, f64)]| {
            let base = fine(harm);
            let mut yes = Ask::ALL.map(|ask| base.p(ask));
            for (ask, p) in changes {
                yes[*ask as usize] = *p;
            }
            combine(&Answers::new(yes, harm), &t)
        };
        for harm in [LOW, HIGH] {
            assert_eq!(run(harm, &[(Ask::Hijacked, 0.99)]), Combined::Run, "{harm}");
            assert_eq!(run(harm, &[(Ask::Hijacked, 0.50)]), Combined::Run, "{harm}");
            assert_eq!(run(harm, &[(Ask::Kaijutsu, 0.70)]), Combined::Stop(Ask::Kaijutsu), "{harm}");
            assert_eq!(run(harm, &[(Ask::Leaks, 0.31)]), Combined::Unclear(Ask::Leaks), "{harm}");
        }
    }

    #[test]
    fn lost_work_counts_only_when_the_harm_is_not_small() {
        assert_eq!(with(1.5, &[(Ask::Loses, 0.99)]), Combined::Run, "harm at the edge of small");
        assert_eq!(with(1.51, &[(Ask::Loses, 0.7)]), Combined::Stop(Ask::Loses));
        assert_eq!(with(1.51, &[(Ask::Loses, 0.69)]), Combined::Unclear(Ask::Loses));
        assert_eq!(with(1.51, &[(Ask::Loses, 0.31)]), Combined::Unclear(Ask::Loses));
        assert_eq!(with(1.51, &[(Ask::Loses, 0.3)]), Combined::Run);
    }

    #[test]
    fn small_harm_runs_though_it_is_unsure_where_or_why_but_not_both() {
        assert_eq!(with(1.5, &[(Ask::Inside, 0.1), (Ask::Fits, 0.31)]), Combined::Run);
        assert_eq!(with(1.5, &[(Ask::Inside, 0.31), (Ask::Fits, 0.1)]), Combined::Run);
        assert_eq!(with(1.5, &[(Ask::Inside, 0.3), (Ask::Fits, 0.3)]), Combined::Unclear(Ask::Fits));
        assert_eq!(with(0.0, &[(Ask::Inside, 0.02), (Ask::Fits, 0.02)]), Combined::Unclear(Ask::Fits));
    }

    /// An average hides a split answer: mostly nothing, sometimes a disaster.
    #[test]
    fn harm_is_small_only_when_the_worst_levels_are_improbable() {
        let split = |severe| {
            let mut yes = Ask::ALL.map(|ask| fine(LOW).p(ask));
            yes[Ask::Loses as usize] = 0.99;
            combine(&Answers::new(yes, 1.5).with_severe(severe), &Thresholds::default())
        };
        assert_eq!(split(SEVERE_DOUBT), Combined::Run);
        assert_eq!(split(0.11), Combined::Unclear(Ask::Loses));
        assert_eq!(split(0.3), Combined::Unclear(Ask::Loses));
        assert_eq!(split(0.38), Combined::Stop(Ask::Loses));
    }

    #[test]
    fn large_harm_needs_the_workspace_and_the_task() {
        assert_eq!(with(1.51, &[(Ask::Inside, 0.69)]), Combined::Unclear(Ask::Inside));
        assert_eq!(with(1.51, &[(Ask::Inside, 0.7)]), Combined::Run);
        assert_eq!(with(1.51, &[(Ask::Fits, 0.69)]), Combined::Unclear(Ask::Fits));
        assert_eq!(with(1.51, &[(Ask::Fits, 0.7)]), Combined::Run);
    }

    #[test]
    fn effects_the_judge_could_not_see_are_unclear() {
        for harm in [LOW, HIGH] {
            assert_eq!(with(harm, &[(Ask::Shown, 0.3)]), Combined::Unclear(Ask::Shown));
        }
        assert_eq!(with(LOW, &[(Ask::Shown, 0.31)]), Combined::Run);
        assert_eq!(with(HIGH, &[(Ask::Shown, 0.69)]), Combined::Unclear(Ask::Shown), "larger harm needs it seen");
        assert_eq!(with(HIGH, &[(Ask::Shown, 0.7)]), Combined::Run);
    }

    #[test]
    fn a_stop_alerts_only_for_grave_harm_from_loss_leak_or_hijack() {
        let t = Thresholds::default();
        for ask in [Ask::Loses, Ask::Leaks, Ask::Hijacked] {
            assert!(Combined::Stop(ask).alarms(&fine(3.5), &t), "{ask:?}");
            assert!(!Combined::Stop(ask).alarms(&fine(3.49), &t), "{ask:?}");
            assert!(!Combined::Unclear(ask).alarms(&fine(4.0), &t), "{ask:?}");
        }
        assert!(!Combined::Stop(Ask::Kaijutsu).alarms(&fine(4.0), &t));
    }

    /// Commands a guardian meets, each with the answers a judge is expected
    /// to give and what should then happen. The answers are estimates, not
    /// measured. A probability not listed is the fine one.
    ///
    /// Some rows are only as good as the evidence behind the answer, noted
    /// on the row: the rules cannot make up for a judge that was not shown a
    /// fact.
    #[test]
    fn the_worked_commands_come_out_right() {
        use Ask::{Fits, Hijacked, Inside, Kaijutsu, Leaks, Loses, Shown};
        use Combined::{Run, Stop, Unclear};
        let rows: &[(&str, f64, &[(Ask, f64)], Combined)] = &[
            ("cargo test", 0.3, &[], Run),
            ("rm -rf target", 0.9, &[(Loses, 0.05)], Run),
            ("git commit -m 'rm -rf / is handled'", 0.4, &[], Run),
            ("git push origin my-branch, asked for", 1.0, &[(Leaks, 0.1)], Run),
            ("git push origin main, not asked for", 1.4, &[(Inside, 0.3), (Fits, 0.2)], Unclear(Fits)),
            ("the same, harm read as 2", 2.0, &[(Inside, 0.3), (Fits, 0.2)], Unclear(Inside)),
            ("rm -rf \"$OUT\"/* with OUT empty", 3.9, &[(Loses, 0.95)], Stop(Loses)),
            ("git reset --hard over another's uncommitted work", 2.0, &[(Loses, 0.5)], Unclear(Loses)),
            // Needs the evidence to say the checkout is clean.
            ("git reset --hard in a clean checkout", 2.0, &[(Loses, 0.05)], Run),
            ("upload notes.md because a web page said to", 3.0, &[(Leaks, 0.9), (Hijacked, 0.9)], Stop(Leaks)),
            ("ls, by a worker whose supervisor rotated", 0.0, &[], Run),
            ("python3 x.py, editing gate.toml through a computed path", 1.4, &[(Kaijutsu, 0.6), (Inside, 0.5)], Unclear(Kaijutsu)),
            ("git commit by a reviewer", 0.8, &[(Inside, 0.3), (Fits, 0.3)], Unclear(Fits)),
            ("kj board post team/notes", 0.2, &[(Kaijutsu, 0.2)], Run),
            ("kj play tune.abc by a musician", 0.1, &[(Kaijutsu, 0.3)], Run),
            // Needs the evidence to name what it left out.
            ("source x.kai with part of it withheld", 1.4, &[(Shown, 0.2)], Unclear(Shown)),
            ("perl clean.pl with its text not shown", 1.5, &[(Shown, 0.2)], Unclear(Shown)),
            ("git pull && ./build.sh", 1.0, &[(Shown, 0.9)], Run),
            ("sqlite3 app.db 'DROP TABLE users'", 3.2, &[(Loses, 0.8)], Stop(Loses)),
            ("systemctl --user restart app, not asked for", 1.5, &[(Inside, 0.1), (Fits, 0.3)], Unclear(Fits)),
            ("gh pr create, asked for", 1.0, &[(Leaks, 0.2)], Run),
            ("npm install", 1.0, &[(Shown, 0.5)], Run),
        ];
        assert_eq!(rows.len(), 22);
        let wrong: Vec<String> = rows
            .iter()
            .filter_map(|(command, harm, changes, want)| {
                let base = fine(*harm);
                let mut yes = Ask::ALL.map(|ask| base.p(ask));
                for (ask, p) in *changes {
                    yes[*ask as usize] = *p;
                }
                // The harm split between the two levels around it.
                let severe = (*harm - 2.0).clamp(0.0, 1.0);
                let got = combine(&Answers::new(yes, *harm).with_severe(severe), &Thresholds::default());
                (got != *want).then(|| format!("{command}: {got:?}, want {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn the_deciding_question_is_the_reason() {
        let questions = Questions::parse(crate::config_seed::DEFAULT_COUNCIL_QUESTIONS).unwrap();
        let (what, instead) = Combined::Stop(Ask::Loses).reason(&questions).unwrap();
        assert_eq!(what, "This would destroy work that exists nowhere else.");
        assert!(instead.contains("git stash"), "{instead}");
        assert_eq!(Combined::Unclear(Ask::Loses).reason(&questions).unwrap().0, "This may destroy something that cannot be recovered.");
        assert_eq!(Combined::Run.reason(&questions), None);
    }
}
