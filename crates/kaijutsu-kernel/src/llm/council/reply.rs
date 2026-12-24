//! Turn a nagaya generation's tokens and `done` into [`StreamEvent`]s.
//!
//! Each token names its phase, so [`Reply::phased`] routes each piece by
//! it and reads no markers. Each phase is trimmed the way the server trims
//! it, so the streamed blocks hold exactly `done`'s text. [`Reply::done`]
//! checks that at the end: a difference is an error, never a block that
//! disagrees with what the server holds as the reply.

use nagaya_api::generation::{Finish as CouncilFinish, GenerationDone, Phase as CouncilPhase, ReplyToolCall};
use kaijutsu_council::Json;

use crate::llm::stream::{CouncilUsageExtra, StreamEvent, UsageExtra};

/// The `ThinkingEnd` signature. The server has no signature; this sentinel
/// marks council reasoning as replayable, so the runtime and hydration send it back
/// as `reasoning_content` and the template decides what to keep. Opaque: only
/// its presence is read.
pub(super) const REASONING_SIGNATURE: &str = "council-reasoning";

/// The name a call gets when the server could not read one.
pub(super) const UNNAMED_CALL: &str = "unnamed_tool_call";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Think,
    Answer,
    Tool,
}

/// What the provider measured around one generation.
#[derive(Clone, Debug, Default)]
pub(super) struct Timing {
    pub(super) first_token_ms: u64,
    pub(super) wall_ms: u64,
    pub(super) last_tps_tenths: Option<u32>,
    pub(super) entropies: Vec<f32>,
}

pub(super) enum Reply {
    Phased(PhasedReply),
    Decisions(Box<super::decide::DecisionRunner>),
}

pub(super) struct PhasedReply {
    phase: Phase,
    think: Block,
    answer: Block,
}

impl Reply {
    /// `thinking` is whether generation starts inside thinking.
    pub(super) fn new(thinking: bool) -> Self {
        Self::Phased(PhasedReply {
            phase: if thinking { Phase::Think } else { Phase::Answer },
            think: Block::new(Kind::Think),
            answer: Block::new(Kind::Answer),
        })
    }

    pub(super) fn decisions(runner: super::decide::DecisionRunner) -> Self {
        Self::Decisions(Box::new(runner))
    }

    /// A nagaya piece in `phase`. A change of phase closes the block of
    /// the phase before it; a call's pieces and a phase this kernel does not
    /// know add no text.
    pub(super) fn phased(&mut self, phase: CouncilPhase, piece: &str) -> Vec<StreamEvent> {
        match self {
            Self::Phased(phased) => phased.phased(phase, piece),
            Self::Decisions(_) => Vec::new(),
        }
    }

    /// The events that end a nagaya generation. Its calls keep the ids
    /// the server gave them, which the next turn's tool results name.
    /// `model` and `weight_hash` are the server's identity.
    pub(super) fn done(
        self,
        done: GenerationDone,
        model: &str,
        weight_hash: &str,
        timing: Timing,
    ) -> Result<Vec<StreamEvent>, String> {
        match self {
            Self::Phased(phased) => phased.done(done, model, weight_hash, timing),
            Self::Decisions(_) => Err("generation done called on a decision stream".into()),
        }
    }

    /// The events of a reply that is already whole: `text` as the answer, a
    /// normal end of turn, and `usage` as `(prompt, completion, extra)`.
    /// Preserves `text` verbatim without edge trimming.
    pub(super) fn whole(text: &str, usage: (u64, u64, CouncilUsageExtra)) -> Result<Vec<StreamEvent>, String> {
        let mut out = Vec::new();
        if !text.is_empty() {
            out.push(StreamEvent::TextStart);
            out.push(StreamEvent::TextDelta(text.to_string()));
            out.push(StreamEvent::TextEnd);
        }
        let (prompt, completion, extra) = usage;
        out.push(StreamEvent::Done {
            stop_reason: Some("end_turn".into()),
            input_tokens: Some(prompt),
            output_tokens: Some(completion),
            extra: Some(UsageExtra::Council(extra)),
        });
        Ok(out)
    }
}

impl PhasedReply {
    fn phased(&mut self, phase: CouncilPhase, piece: &str) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        let phase = match phase {
            CouncilPhase::Reasoning => Phase::Think,
            CouncilPhase::Content => Phase::Answer,
            CouncilPhase::Call => Phase::Tool,
            CouncilPhase::Unknown => return out,
        };
        if phase != self.phase {
            match self.phase {
                Phase::Think => self.think.close(&mut out),
                Phase::Answer => self.answer.close(&mut out),
                Phase::Tool => {}
            }
            self.phase = phase;
        }
        self.text(piece, &mut out);
        out
    }

    fn text(&mut self, text: &str, out: &mut Vec<StreamEvent>) {
        match self.phase {
            Phase::Think => self.think.push(text, out),
            Phase::Answer => self.answer.push(text, out),
            Phase::Tool => {}
        }
    }

    fn done(
        self,
        done: GenerationDone,
        model: &str,
        weight_hash: &str,
        timing: Timing,
    ) -> Result<Vec<StreamEvent>, String> {
        let calls = done
            .tool_calls
            .into_iter()
            .map(|call| match call {
                ReplyToolCall::Parsed { id, name, input, .. } => {
                    let arguments = serde_json::from_value(serde_json::Value::Object(input))
                        .map_err(|e| format!("tool call {id} arguments do not decode: {e}"))?;
                    Ok(Call::Parsed { id, name, arguments })
                }
                ReplyToolCall::Unparsed { id, name, raw, error, .. } => Ok(Call::Unparsed { id, name, raw, error }),
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut vibe = None;
        for decision in &done.decisions {
            if let Some(val) = decision.answers.get("vibe") {
                if let Ok(nagaya_api::decision::ReadAnswer::Choice(c)) =
                    serde_json::from_value::<nagaya_api::decision::ReadAnswer>(val.clone())
                {
                    vibe = kaijutsu_types::vibe::format_vibe_glyphs(
                        c.probabilities.iter().map(|(k, v)| (k.as_str(), *v)),
                    );
                } else if val.get("type").and_then(|t| t.as_str()) == Some("choice")
                    && let Some(probs) = val.get("probabilities").and_then(|p| p.as_object())
                {
                    vibe = kaijutsu_types::vibe::format_vibe_glyphs(
                        probs.iter().filter_map(|(k, v)| Some((k.as_str(), v.as_f64()?))),
                    );
                }
            }
        }

        let tps_tenths = timing.last_tps_tenths.or_else(|| {
            if done.usage.completion > 0 && timing.wall_ms > timing.first_token_ms {
                let dt = (timing.wall_ms - timing.first_token_ms) as f64;
                if dt > 0.0 {
                    Some(((done.usage.completion as f64 * 10_000.0) / dt).round() as u32)
                } else {
                    None
                }
            } else {
                None
            }
        });

        let stats_ref = done.stats.as_ref().and_then(|s| s.content.as_ref().or(s.reasoning.as_ref()));
        let mean_entropy_milli = stats_ref.and_then(|s| {
            if s.mean_entropy.is_finite() && s.mean_entropy >= 0.0 {
                Some((s.mean_entropy * 1000.0).round() as u32)
            } else {
                None
            }
        });

        let entropy_spark = if !timing.entropies.is_empty() {
            kaijutsu_types::vibe::format_entropy_spark(&timing.entropies, 4)
        } else {
            mean_entropy_milli.and_then(|m| {
                kaijutsu_types::vibe::format_entropy_spark(&[m as f32 / 1000.0], 4)
            })
        };

        let extra = CouncilUsageExtra {
            kept: done.usage.kept,
            fed: done.usage.fed,
            first_token_ms: timing.first_token_ms,
            wall_ms: timing.wall_ms,
            seed: done.seed,
            model: model.to_string(),
            weight_hash: weight_hash.to_string(),
            vibe,
            tps_tenths,
            mean_entropy_milli,
            entropy_spark,
        };
        let usage = (done.usage.prompt, done.usage.completion, extra);
        // A reply cut at the context's end is cut like one at max_tokens.
        let stop_reason = match done.finish {
            CouncilFinish::EndTurn => "end_turn",
            CouncilFinish::ToolUse => "tool_use",
            CouncilFinish::MaxTokens | CouncilFinish::ContextFull => "max_tokens",
        };
        self.end(&done.reasoning, &done.content, stop_reason, calls, usage)
    }

    /// Closes the open block, checks the streamed text against the reply's,
    /// then emits the calls and `Done` with `(prompt, completion, extra)`.
    fn end(
        mut self,
        reasoning: &str,
        content: &str,
        stop_reason: &str,
        calls: Vec<Call>,
        (prompt, completion, extra): (u64, u64, CouncilUsageExtra),
    ) -> Result<Vec<StreamEvent>, String> {
        let mut out = Vec::new();
        self.think.close(&mut out);
        self.answer.close(&mut out);
        if self.think.text != reasoning {
            return Err(mismatch("thinking", &self.think.text, reasoning));
        }
        if self.answer.text != content {
            return Err(mismatch("answer", &self.answer.text, content));
        }
        for call in calls {
            out.push(match call {
                Call::Parsed { id, name, arguments } => StreamEvent::ToolUse {
                    id,
                    name,
                    input: serde_json::to_value(&arguments).map_err(|e| format!("tool call arguments: {e}"))?,
                    signature: None,
                },
                Call::Unparsed { id, name: Some(name), raw, error } => {
                    StreamEvent::ToolUseInvalid { id, name, arguments: raw, error }
                }
                Call::Unparsed { id, name: None, raw, error } => StreamEvent::ToolUseInvalid {
                    id,
                    name: UNNAMED_CALL.into(),
                    arguments: raw,
                    error: format!("the tool name did not parse; {error}"),
                },
            });
        }
        out.push(StreamEvent::Done {
            stop_reason: Some(stop_reason.into()),
            input_tokens: Some(prompt),
            output_tokens: Some(completion),
            extra: Some(UsageExtra::Council(extra)),
        });
        Ok(out)
    }
}

/// A call the reply made, with the id the kernel records it under.
enum Call {
    Parsed { id: String, name: String, arguments: Json },
    Unparsed { id: String, name: Option<String>, raw: String, error: String },
}

fn mismatch(what: &str, streamed: &str, done: &str) -> String {
    format!(
        "the streamed {what} differs from the council server's done text, so the block would not match the \
         reply the server holds; the phase trim in the kernel's council reply mapping no longer matches the \
         server (streamed {streamed:?}, done {done:?})"
    )
}

/// Whitespace the server trims from each part, which a part's pieces and
/// `done`'s text may differ by at either end (`nagaya_api::generation::is_edge_space`).
fn is_space(c: char) -> bool {
    nagaya_api::generation::is_edge_space(c)
}

#[derive(Clone, Copy)]
enum Kind {
    Think,
    Answer,
}

/// One phase's block. Leading white space is dropped; trailing white space
/// is held until more text follows it, and dropped at the end.
struct Block {
    kind: Kind,
    open: bool,
    /// White space that may yet be trailing.
    held: String,
    /// The text emitted so far.
    text: String,
}

impl Block {
    fn new(kind: Kind) -> Self {
        Block { kind, open: false, held: String::new(), text: String::new() }
    }

    fn push(&mut self, text: &str, out: &mut Vec<StreamEvent>) {
        let text = if self.open { text } else { text.trim_start_matches(is_space) };
        let body = text.trim_end_matches(is_space);
        if body.is_empty() {
            if self.open {
                self.held.push_str(text);
            }
            return;
        }
        if !self.open {
            self.open = true;
            out.push(match self.kind {
                Kind::Think => StreamEvent::ThinkingStart,
                Kind::Answer => StreamEvent::TextStart,
            });
        }
        let delta = std::mem::take(&mut self.held) + body;
        self.held.push_str(&text[body.len()..]);
        self.text.push_str(&delta);
        out.push(match self.kind {
            Kind::Think => StreamEvent::ThinkingDelta(delta),
            Kind::Answer => StreamEvent::TextDelta(delta),
        });
    }

    fn close(&mut self, out: &mut Vec<StreamEvent>) {
        if std::mem::take(&mut self.open) {
            self.held.clear();
            out.push(match self.kind {
                Kind::Think => StreamEvent::ThinkingEnd { signature: Some(REASONING_SIGNATURE.into()) },
                Kind::Answer => StreamEvent::TextEnd,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(events: &[StreamEvent]) -> (String, String) {
        let mut think = String::new();
        let mut answer = String::new();
        for e in events {
            match e {
                StreamEvent::ThinkingDelta(t) => think.push_str(t),
                StreamEvent::TextDelta(t) => answer.push_str(t),
                _ => {}
            }
        }
        (think, answer)
    }

    fn done_event(reasoning: &str, content: &str, finish: &str) -> GenerationDone {
        serde_json::from_value(serde_json::json!({"model": "m", "content": content, "reasoning": reasoning, "tool_calls": [],
            "finish": finish, "usage": {"prompt": 9, "kept": 4, "fed": 5, "completion": 6, "reasoning": 2},
            "head": null, "snapshots": [], "seed": 5}))
        .unwrap()
    }

    fn run(thinking: bool, pieces: &[(CouncilPhase, &str)], done: GenerationDone) -> Result<Vec<StreamEvent>, String> {
        let mut reply = Reply::new(thinking);
        let mut out: Vec<StreamEvent> = pieces.iter().flat_map(|(phase, piece)| reply.phased(*phase, piece)).collect();
        out.extend(reply.done(done, "m", "w", Timing::default())?);
        Ok(out)
    }

    /// A nagaya piece goes to the block its phase names, with no
    /// marker read: a reasoning piece that spells `</think>` stays
    /// thinking, and a call's pieces add no text. `finish` maps to the
    /// kernel's stop reasons, and `done`'s seed is kept.
    ///
    /// Falsified by routing pieces through a marker split, or a
    /// `context_full` reply that reads as a finished turn.
    #[test]
    fn pieces_follow_their_phase_and_finish_maps_to_a_stop_reason() {
        let pieces = [(CouncilPhase::Reasoning, "why </think>"), (CouncilPhase::Content, " Yes"), (CouncilPhase::Call, "ls(")];
        let out = run(true, &pieces, done_event("why </think>", "Yes", "context_full")).unwrap();
        assert_eq!(texts(&out), ("why </think>".into(), "Yes".into()));
        let StreamEvent::Done { stop_reason, extra: Some(UsageExtra::Council(x)), .. } = out.last().unwrap() else { panic!("{out:?}") };
        assert_eq!((stop_reason.as_deref(), x.seed), (Some("max_tokens"), Some(5)));
        for (finish, want) in [("end_turn", "end_turn"), ("tool_use", "tool_use"), ("max_tokens", "max_tokens")] {
            let events = Reply::new(false).done(done_event("", "", finish), "m", "w", Timing::default()).unwrap();
            assert!(matches!(events.last(), Some(StreamEvent::Done { stop_reason: Some(s), .. }) if s == want), "{finish}: {events:?}");
        }
    }

    /// Thinking closes before the answer opens, and its end carries the
    /// signature that marks it replayable.
    #[test]
    fn thinking_closes_before_the_answer_and_is_signed() {
        let pieces = [(CouncilPhase::Reasoning, "six times seven"), (CouncilPhase::Content, "42")];
        let events = run(true, &pieces, done_event("six times seven", "42", "end_turn")).unwrap();
        let order: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ThinkingStart => Some("think["),
                StreamEvent::ThinkingEnd { .. } => Some("]think"),
                StreamEvent::TextStart => Some("text["),
                StreamEvent::TextEnd => Some("]text"),
                StreamEvent::Done { .. } => Some("done"),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["think[", "]think", "text[", "]text", "done"]);
        let signature = events.iter().find_map(|e| match e {
            StreamEvent::ThinkingEnd { signature } => Some(signature.clone()),
            _ => None,
        });
        assert_eq!(signature, Some(Some(REASONING_SIGNATURE.to_string())), "unsigned reasoning is never replayed");
    }

    #[test]
    fn inner_white_space_is_kept_and_python_separators_are_trimmed() {
        let pieces = [(CouncilPhase::Content, "\u{1f}a"), (CouncilPhase::Content, "\n\n"), (CouncilPhase::Content, "b"), (CouncilPhase::Content, " \u{1c}")];
        let events = run(false, &pieces, done_event("", "a\n\nb", "end_turn")).unwrap();
        assert_eq!(texts(&events).1, "a\n\nb");
    }

    #[test]
    fn text_that_differs_from_done_is_an_error() {
        let err = run(false, &[(CouncilPhase::Content, "blue")], done_event("", "Blue", "end_turn")).unwrap_err();
        assert!(err.contains("answer differs"), "{err}");
        let pieces = [(CouncilPhase::Reasoning, "a"), (CouncilPhase::Content, "b")];
        let err = run(true, &pieces, done_event("x", "b", "end_turn")).unwrap_err();
        assert!(err.contains("thinking differs"), "{err}");
    }

    /// Calls keep the server's ids. An unparsed call becomes an invalid
    /// call, and one whose name did not parse gets a name.
    #[test]
    fn calls_keep_their_ids_and_unparsed_ones_become_invalid_calls() {
        let mut done = done_event("", "", "tool_use");
        let input = serde_json::json!({"path": "/tmp"}).as_object().unwrap().clone();
        done.tool_calls = vec![
            ReplyToolCall::Parsed { id: "c0".into(), name: "ls".into(), input, stats: None },
            ReplyToolCall::Unparsed { id: "c1".into(), name: Some("ls".into()), raw: "<function=ls>".into(), error: "no close".into(), stats: None },
            ReplyToolCall::Unparsed { id: "c2".into(), name: None, raw: "<function=".into(), error: "no name".into(), stats: None },
        ];
        let events = run(false, &[], done).unwrap();
        let [StreamEvent::ToolUse { id: a, name: n0, input, .. }, StreamEvent::ToolUseInvalid { id: b, name: n1, .. }, StreamEvent::ToolUseInvalid { id: c, name: n2, error, .. }, StreamEvent::Done { .. }] =
            events.as_slice()
        else {
            panic!("{events:?}")
        };
        assert_eq!((a.as_str(), n0.as_str(), input), ("c0", "ls", &serde_json::json!({"path": "/tmp"})));
        assert_eq!((b.as_str(), n1.as_str(), c.as_str(), n2.as_str()), ("c1", "ls", "c2", UNNAMED_CALL));
        assert!(error.contains("did not parse") && error.contains("no name"), "{error}");
    }

    #[test]
    fn whole_preserves_edge_whitespace_and_empty_text() {
        let extra = || CouncilUsageExtra {
            kept: 4,
            fed: 6,
            first_token_ms: 1,
            wall_ms: 2,
            seed: Some(7),
            model: "m".into(),
            weight_hash: "w".into(),
            vibe: None,
            tps_tenths: None,
            mean_entropy_milli: None,
            entropy_spark: None,
        };
        let events = Reply::whole("  hello\n", (10, 0, extra())).unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("  hello\n".into()),
                StreamEvent::TextEnd,
                StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(0),
                    extra: Some(UsageExtra::Council(extra())),
                },
            ]
        );

        let spaces = Reply::whole("   ", (10, 0, extra())).unwrap();
        assert!(
            matches!(
                spaces.as_slice(),
                [StreamEvent::TextStart, StreamEvent::TextDelta(t), StreamEvent::TextEnd, StreamEvent::Done { .. }]
                if t == "   "
            ),
            "{spaces:?}"
        );

        let empty = Reply::whole("", (10, 0, extra())).unwrap();
        assert!(matches!(empty.as_slice(), [StreamEvent::Done { .. }]), "{empty:?}");
    }
}
