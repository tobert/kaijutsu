//! The decisions judge: a hosted Decisions API on a bound guardian character
//! that judges a shell submission the gate's static rules escalate
//! (`docs/approval-identity.md`, "Questions for a decisions judge").
//!
//! One request asks the whole question set ([`super::questions`]) over the
//! evidence a model judge reads ([`super::guardian::evidence`]). The guardian
//! policy is not sent: the questions carry what the model needs.
//! [`super::combine`] reads the answers. Every failure is a judge that did
//! not answer, and such a judge never allows.

use std::collections::BTreeMap;

use super::questions::{Answers, HARM};
use crate::llm::decisions::{Choice, DecideError, Question};
use crate::runtime::side_calls::{SideCall, SideRole};

/// The name a decisions judge's decision is recorded under, as a council
/// spec's would be.
pub(crate) const SPEC: &str = "decisions";

/// Auxiliary operational-weather question id.
pub(crate) const VIBE_QUESTION: &str = "vibe";

/// Config path for the operational-weather spec under `/config/kernel/`.
pub(crate) const VIBE_SPEC_PATH: &str = "council/vibe.json";

/// Build an optional [`Choice`] question from the `vibe` council spec JSON.
pub(crate) fn vibe_choice_from_spec_json(text: &str) -> Result<Choice, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let spec = nagaya_api::spec::parse_spec(&value, &nagaya_api::spec::SpecRules::default())
        .map_err(|e| format!("invalid council spec: {e:?}"))?;
    let q = spec
        .questions
        .iter()
        .find(|q| q.id == VIBE_QUESTION)
        .ok_or_else(|| format!("spec lacks question {VIBE_QUESTION:?}"))?;
    let nagaya_api::spec::QuestionKind::Choice { options, .. } = &q.kind else {
        return Err(format!("question {VIBE_QUESTION:?} is not a choice"));
    };
    let instructions = if spec.instructions.trim().is_empty() {
        q.instructions.clone()
    } else {
        format!("{}\n\n{}", spec.instructions.trim_end(), q.instructions)
    };
    Ok(Choice::new(
        instructions,
        options.iter().map(|(id, opt)| (id.as_str(), opt.as_str())),
    )
    .optional())
}

/// The council vibe spec text: the operator's `council/vibe.json`, or the
/// embedded default when `/config` is not mounted. `None` means riding is off
/// (the operator removed the file, or it could not be read); a read failure is
/// logged. The text is not yet validated.
pub(crate) async fn load_vibe_spec_json(vfs: Option<&crate::vfs::MountTable>) -> Option<String> {
    use crate::vfs::VfsOps as _;
    let default = || Some(crate::config_seed::DEFAULT_COUNCIL_VIBE.to_string());
    let Some(vfs) = vfs else { return default() };
    let path = kaijutsu_types::paths::config_path(VIBE_SPEC_PATH);
    match vfs.read_all(std::path::Path::new(&path)).await {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(e) => {
                tracing::warn!(target: "kaijutsu::council", path = %path, error = %e, "vibe spec is not UTF-8; riding off");
                None
            }
        },
        Err(crate::vfs::VfsError::NoMountPoint(_)) => default(),
        Err(e) if e.is_not_found() => {
            let root = std::path::Path::new(kaijutsu_types::paths::CONFIG_ROOT);
            if vfs.getattr(root).await.is_ok() { None } else { default() }
        }
        Err(e) => {
            tracing::warn!(target: "kaijutsu::council", path = %path, error = %e, "could not read vibe spec; riding off");
            None
        }
    }
}

pub(crate) async fn load_vibe_question(kernel: &crate::Kernel) -> Option<Choice> {
    let text = load_vibe_spec_json(Some(kernel.vfs().as_ref())).await?;
    match vibe_choice_from_spec_json(&text) {
        Ok(choice) => Some(choice),
        Err(why) => {
            let path = kaijutsu_types::paths::config_path(VIBE_SPEC_PATH);
            tracing::warn!(target: "kaijutsu::council", path = %path, error = %why, "ignoring invalid vibe spec");
            None
        }
    }
}

/// One judge's answers, and the probability of each harm level by its index.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Answered {
    pub(crate) answers: Answers,
    pub(crate) harm_levels: BTreeMap<String, f64>,
}

/// What one decisions judge made of one submission.
#[derive(Clone, Debug)]
pub(crate) struct Reply {
    /// The guardian character asked.
    pub(crate) guardian: String,
    pub(crate) backend: String,
    pub(crate) model: String,
    /// The answers, or why there are none.
    pub(crate) result: Result<Answered, String>,
    /// The model refused a question, or the provider blocked the input, so
    /// this is not an outage.
    pub(crate) refused: bool,
    /// The reply body, when one arrived.
    pub(crate) raw: Option<String>,
    pub(crate) served_model: Option<String>,
    pub(crate) attempts: u32,
    pub(crate) elapsed: std::time::Duration,
    pub(crate) vibe: Option<String>,
}

impl Reply {
    /// The judge as the ask and the record name it: `<backend>/<model>`.
    pub(crate) fn name(&self) -> String {
        format!("{}/{}", self.backend, self.model)
    }

    /// A judge that could not be asked.
    pub(crate) fn down(guardian: &str, backend: &str, model: &str, why: String) -> Self {
        Reply {
            guardian: guardian.to_string(),
            backend: backend.to_string(),
            model: model.to_string(),
            result: Err(why),
            refused: false,
            raw: None,
            served_model: None,
            attempts: 0,
            elapsed: std::time::Duration::ZERO,
            vibe: None,
        }
    }
}

/// What one call of [`ask`] asks, and on whose account.
pub(crate) struct Call<'a> {
    pub(crate) config: &'a crate::kj::gate_policy::GuardianConfig,
    pub(crate) origin: Option<crate::llm::session::Origin>,
    pub(crate) role: SideRole,
    pub(crate) questions: BTreeMap<String, Question>,
    /// The evidence, as one text.
    pub(crate) evidence: &'a str,
}

/// Ask the decisions judge `resolved` the question set over the evidence,
/// within `call.config.deadline_ms`. Runs with no database lock held.
pub(crate) async fn ask(kernel: &crate::Kernel, resolved: &crate::model_resolution::ResolvedGuardian, call: Call<'_>) -> Reply {
    let started = std::time::Instant::now();
    let mut reply = Reply::down(&resolved.guardian_name, &resolved.backend, &resolved.model, String::new());
    let name = reply.name();
    let finish = |mut reply: Reply, result: Result<Answered, String>| {
        reply.result = result;
        reply.elapsed = started.elapsed();
        reply
    };
    let provider = kernel.llm().read().await.get(&resolved.backend);
    let Some(client) = provider.as_deref().and_then(crate::llm::Provider::decisions) else {
        let why = format!("backend {} has no decisions client in the kernel's registry", resolved.backend);
        return finish(reply, Err(why));
    };
    let state = serde_json::Value::String(call.evidence.to_string());
    let context = call.origin.map(|o| o.context);
    let decided = match super::retry::infer(
        call.config, &mut reply.attempts, client.endpoint().map(AsRef::as_ref),
        |left| {
            let request = client.decide_kept(&resolved.model, state.clone(), call.questions.clone(), left, call.origin);
            async {
                let spend = SideCall::begin(kernel.kernel_db(), context, call.role, &resolved.backend, &resolved.model);
                let decided = request.await;
                spend.decided(&decided);
                decided
            }
        },
        |reply| reply.result.as_ref().is_err_and(|e| e.retryable()),
    ).await {
        Ok(decided) => decided,
        Err(why) => return finish(reply, Err(why)),
    };
    reply.raw = decided.raw.map(|raw| raw.to_string());
    // A reply that names its model keeps it even when the answers do not match.
    reply.served_model = decided.served_model;
    let response = match decided.result {
        Ok(response) => response,
        Err(e) => {
            reply.refused = matches!(e, DecideError::Refused { .. } | DecideError::Blocked { .. });
            return finish(reply, Err(format!("{name} failed: {e}")));
        }
    };
    reply.refused = super::questions::Ask::ALL
        .iter()
        .map(|ask| ask.name())
        .chain([HARM])
        .any(|question| matches!(response.answers.get(question), Some(crate::llm::decisions::Answer::Refused)));
    reply.vibe = response
        .answers
        .get(VIBE_QUESTION)
        .and_then(crate::llm::decisions::Answer::as_choice)
        .and_then(|vibe| {
            kaijutsu_types::vibe::format_vibe_glyphs(vibe.probabilities.iter().map(|(k, v)| (k.as_str(), *v)))
        });
    let result = Answers::read(&response)
        .map(|answers| Answered {
            answers,
            harm_levels: response
                .answers
                .get(HARM)
                .and_then(crate::llm::decisions::Answer::as_score)
                .map(|score| score.probabilities.clone())
                .unwrap_or_default(),
        })
        .map_err(|why| format!("{name} failed: {why}"));
    finish(reply, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vibe_spec_parses_into_optional_eight_option_choice() {
        let q = vibe_choice_from_spec_json(crate::config_seed::DEFAULT_COUNCIL_VIBE).unwrap();
        assert!(q.optional);
        assert_eq!(q.options.len(), 8);
        assert!(q.options.contains_key("flow"));
        assert!(q.options.contains_key("tea"));
    }

    #[test]
    fn vibe_json_options_pair_with_the_glyph_table() {
        let q = vibe_choice_from_spec_json(crate::config_seed::DEFAULT_COUNCIL_VIBE).unwrap();
        let spec: Vec<&str> = q.options.keys().map(String::as_str).collect();
        let mut table: Vec<&str> = kaijutsu_types::vibe::VIBE_OPTIONS.iter().map(|(id, _, _)| *id).collect();
        table.sort_unstable();
        let mut spec_sorted = spec.clone();
        spec_sorted.sort_unstable();
        assert_eq!(spec_sorted, table, "vibe.json option ids and VIBE_OPTIONS must match");
    }

    #[tokio::test]
    async fn the_vibe_loader_has_one_set_of_fallbacks() {
        use crate::vfs::{LocalBackend, MountTable};
        // No /config mounted: the embedded default.
        let bare = MountTable::new();
        assert_eq!(
            load_vibe_spec_json(Some(&bare)).await.as_deref(),
            Some(crate::config_seed::DEFAULT_COUNCIL_VIBE)
        );
        assert!(load_vibe_spec_json(None).await.is_some());

        // /config mounted without the file: riding is off.
        let dir = tempfile::tempdir().expect("tempdir");
        let vfs = MountTable::new();
        vfs.mount(kaijutsu_types::paths::CONFIG_ROOT, LocalBackend::new(dir.path())).await;
        assert_eq!(load_vibe_spec_json(Some(&vfs)).await, None);

        // The operator's file is returned as written, valid or not.
        std::fs::create_dir_all(dir.path().join("council")).unwrap();
        std::fs::write(dir.path().join("council/vibe.json"), "{not json").unwrap();
        assert_eq!(load_vibe_spec_json(Some(&vfs)).await.as_deref(), Some("{not json"));
    }
}
