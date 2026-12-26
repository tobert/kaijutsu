//! Preset subcommands: list, show, save, remove. A preset holds fork filters
//! (`kj fork --preset`); it names no model.

use clap::{Parser, Subcommand};
use kaijutsu_types::{ContentType, PresetId};

use crate::kernel_db::PresetRow;

use super::{clap_help_for, KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "preset",
    about = "Manage fork presets",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct PresetArgs {
    #[command(subcommand)]
    command: PresetCommand,
}

#[derive(Subcommand, Debug)]
enum PresetCommand {
    /// List all presets.
    #[command(alias = "ls")]
    List,
    /// Show details for a preset.
    Show {
        /// Preset label to inspect
        label: String,
    },
    /// Create or update a preset.
    Save {
        /// Preset label (resolver key)
        label: String,
        /// Description text
        #[arg(long, alias = "description")]
        desc: Option<String>,
    },
    /// Remove a preset (latched).
    #[command(alias = "rm")]
    Remove {
        /// Preset label to delete
        label: String,
    },
    /// Restore the reserved factory presets (full/window/spawn) to their
    /// embedded defaults.
    Reseed,
}

impl KjDispatcher {
    pub(crate) fn dispatch_preset(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() {
            return clap_help_for::<PresetArgs>();
        }
        let parsed = match super::try_parse_cached::<PresetArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj preset: {e}"));
            }
        };

        // Preset mutation is operator authority; list/show stay ungated.
        if matches!(
            parsed.command,
            PresetCommand::Save { .. } | PresetCommand::Remove { .. } | PresetCommand::Reseed
        ) && let Err(denied) =
            self.require_cap(caller, crate::mcp::Capability::Operator, "preset")
        {
            return denied;
        }

        match parsed.command {
            PresetCommand::List => self.preset_list(),
            PresetCommand::Show { label } => self.preset_show(&label),
            PresetCommand::Save { label, desc } => self.preset_save(&label, desc, caller),
            PresetCommand::Remove { label } => self.preset_remove(&label),
            PresetCommand::Reseed => self.preset_reseed(caller),
        }
    }

    fn preset_list(&self) -> KjResult {
        let db = self.kernel_db().lock();
        match db.list_presets() {
            Ok(presets) => {
                // Iteration handles: preset labels are the resolver key
                // (`get_preset_by_label`) and they're required (non-nullable
                // in the schema), so labels are the canonical full handle —
                // no truncation occurs here.
                let labels = serde_json::Value::Array(
                    presets
                        .iter()
                        .map(|p| serde_json::Value::String(p.label.clone()))
                        .collect(),
                );
                if presets.is_empty() {
                    return KjResult::ok_with_data("(no presets)".to_string(), labels);
                }
                let lines: Vec<String> = presets
                    .iter()
                    .map(|p| {
                        let desc = p
                            .description
                            .as_deref()
                            .map(|d| format!("  — {d}"))
                            .unwrap_or_default();
                        format!("  {:<20}{}", p.label, desc)
                    })
                    .collect();
                KjResult::ok_with_data(lines.join("\n"), labels)
            }
            Err(e) => KjResult::Err(format!("kj preset list: {e}")),
        }
    }

    fn preset_show(&self, label: &str) -> KjResult {
        let db = self.kernel_db().lock();
        match db.get_preset_by_label(label) {
            Ok(Some(p)) => {
                let mut lines = vec![format!("Preset: {}", p.label)];
                if let Some(desc) = &p.description {
                    lines.push(format!("Description: {desc}"));
                }
                KjResult::ok(lines.join("\n"))
            }
            Ok(None) => KjResult::Err(format!("kj preset show: '{}' not found", label)),
            Err(e) => KjResult::Err(format!("kj preset show: {e}")),
        }
    }

    /// `kj preset save <label> [--desc text]`
    fn preset_save(&self, label: &str, desc: Option<String>, caller: &KjCaller) -> KjResult {
        if crate::seed_presets::is_reserved_preset_label(label) {
            return KjResult::Err(format!(
                "kj preset save: '{label}' is a reserved factory preset; \
                 use `kj preset reseed` to restore it"
            ));
        }

        let db = self.kernel_db().lock();

        // Check if preset already exists → update
        match db.get_preset_by_label(label) {
            Ok(Some(existing)) => {
                let updated = PresetRow {
                    preset_id: existing.preset_id,
                    label: label.to_string(),
                    description: desc.or(existing.description),
                    created_at: existing.created_at,
                    created_by: existing.created_by,
                };
                match db.update_preset(&updated) {
                    Ok(()) => KjResult::ok(format!("updated preset '{}'", label)),
                    Err(e) => KjResult::Err(format!("kj preset save: {e}")),
                }
            }
            Ok(None) => {
                let row = PresetRow {
                    preset_id: PresetId::new(),
                    label: label.to_string(),
                    description: desc,
                    created_at: kaijutsu_types::now_millis() as i64,
                    created_by: caller.inv.principal_id,
                };
                match db.insert_preset(&row) {
                    Ok(()) => KjResult::ok(format!("created preset '{}'", label)),
                    Err(e) => KjResult::Err(format!("kj preset save: {e}")),
                }
            }
            Err(e) => KjResult::Err(format!("kj preset save: {e}")),
        }
    }

    /// `kj preset reseed` — restore the reserved factory presets.
    fn preset_reseed(&self, caller: &KjCaller) -> KjResult {
        let mut db = self.kernel_db().lock();
        match crate::seed_presets::reseed_factory_presets(&mut db, caller.inv.principal_id) {
            Ok(n) => KjResult::ok(format!(
                "reseeded {n} factory presets (full, window, spawn)"
            )),
            Err(e) => KjResult::Err(format!("kj preset reseed: {e}")),
        }
    }

    /// `kj preset remove <label>` — delete a preset. `Destroy`-classed
    /// (`kj/effect.rs`); the dispatcher latches an unconfirmed call
    /// before this handler runs.
    fn preset_remove(&self, label: &str) -> KjResult {
        if crate::seed_presets::is_reserved_preset_label(label) {
            return KjResult::Err(format!(
                "kj preset remove: '{label}' is a reserved factory preset and cannot be removed"
            ));
        }

        let db = self.kernel_db().lock();

        let preset = match db.get_preset_by_label(label) {
            Ok(Some(p)) => p,
            Ok(None) => return KjResult::Err(format!("kj preset remove: '{}' not found", label)),
            Err(e) => return KjResult::Err(format!("kj preset remove: {e}")),
        };

        match db.delete_preset(preset.preset_id) {
            Ok(true) => KjResult::ok(format!("deleted preset '{}'", label)),
            Ok(false) => KjResult::Err(format!("kj preset remove: '{}' not found", label)),
            Err(e) => KjResult::Err(format!("kj preset remove: {e}")),
        }
    }
}

// Verb class: kj/effect.rs
use super::effect::{Classify, Effect};

impl Classify for PresetArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for PresetCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::List | Self::Show { .. } => Effect::Read,
            Self::Save { .. } | Self::Reseed => Effect::Write,
            Self::Remove { .. } => Effect::Destroy,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use kaijutsu_types::PrincipalId;

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[tokio::test]
    async fn preset_list_empty() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d.dispatch(&[s("preset"), s("list")], &c).await;
        assert!(result.is_ok());
        assert_eq!(result.message(), "(no presets)");
    }

    /// `kj preset list` populates `.data` with the labels (the resolver
    /// key) so kaish for-loops iterate by label.
    #[tokio::test]
    async fn preset_list_emits_label_array() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        d.dispatch(&[s("preset"), s("save"), s("fast")], &c).await;
        d.dispatch(&[s("preset"), s("save"), s("slow")], &c).await;

        let result = d.dispatch(&[s("preset"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let labels: Vec<&str> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                assert!(labels.contains(&"fast"), "got: {labels:?}");
                assert!(labels.contains(&"slow"), "got: {labels:?}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn preset_show_not_found() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("preset"), s("show"), s("nonexistent")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("not found"));
    }

    #[tokio::test]
    async fn preset_save_rejects_reserved_label() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("ctx"), None, PrincipalId::new());
        let c = performer_caller(&d, ctx);
        let result = d
            .dispatch(&[s("preset"), s("save"), s("window")], &c)
            .await;
        assert!(!result.is_ok(), "saving over a factory preset must fail");
        assert!(result.message().contains("reserved"), "got: {}", result.message());
    }

    #[tokio::test]
    async fn preset_remove_rejects_reserved_label() {
        // Confirmed: an unconfirmed call latches before the handler (and its
        // reserved-label check) ever runs — `Destroy` always latches
        // (`kj/effect.rs`, slice 3).
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("ctx"), None, PrincipalId::new());
        let c = confirmed_caller(ctx);
        let result = d.dispatch(&[s("preset"), s("remove"), s("spawn")], &c).await;
        assert!(!result.is_ok(), "removing a factory preset must fail");
        assert!(result.message().contains("reserved"), "got: {}", result.message());
    }

    #[tokio::test]
    async fn preset_reseed_creates_the_three_factory_presets() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("ctx"), None, PrincipalId::new());
        let c = performer_caller(&d, ctx);

        // The test dispatcher doesn't run the rpc init hook, so they start absent.
        let before = d.dispatch(&[s("preset"), s("list")], &c).await;
        assert_eq!(before.message(), "(no presets)");

        let reseed = d.dispatch(&[s("preset"), s("reseed")], &c).await;
        assert!(reseed.is_ok(), "got: {}", reseed.message());

        let list = d.dispatch(&[s("preset"), s("list")], &c).await;
        match list {
            KjResult::Ok { data: Some(v), .. } => {
                let labels: Vec<&str> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                for expected in ["full", "window", "spawn"] {
                    assert!(labels.contains(&expected), "missing {expected}; got {labels:?}");
                }
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn preset_save_and_list() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        let result = d
            .dispatch(&[s("preset"), s("save"), s("fast"), s("--desc"), s("Fast preset")], &c)
            .await;
        assert!(result.is_ok(), "save failed: {}", result.message());
        assert!(result.message().contains("created"));

        let result = d.dispatch(&[s("preset"), s("list")], &c).await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("fast") && result.message().contains("Fast preset"),
            "msg: {}",
            result.message()
        );

        let result = d.dispatch(&[s("preset"), s("show"), s("fast")], &c).await;
        assert!(result.is_ok());
        assert!(result.message().contains("Description: Fast preset"), "msg: {}", result.message());
    }
    /// A preset names no model: `--cast` and `--system-prompt` are gone from
    /// `kj preset save`.
    ///
    /// Falsified by restoring either flag.
    #[tokio::test]
    async fn preset_save_takes_no_cast_or_system_prompt() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("ctx"), None, PrincipalId::new());
        let c = performer_caller(&d, ctx);

        for flag in ["--cast", "--system-prompt"] {
            let result = d.dispatch(&[s("preset"), s("save"), s("fast"), s(flag), s("x")], &c).await;
            assert!(!result.is_ok(), "{flag} must be refused");
            assert!(result.message().contains("unexpected argument"), "{flag}: {}", result.message());
        }
        assert!(d.kernel_db().lock().get_preset_by_label("fast").unwrap().is_none(), "a refusal saves nothing");
    }
    #[tokio::test]
    async fn preset_save_update() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        d.dispatch(&[s("preset"), s("save"), s("p"), s("--desc"), s("first")], &c).await;
        let result = d.dispatch(&[s("preset"), s("save"), s("p"), s("--desc"), s("second")], &c).await;
        assert!(result.is_ok(), "update failed: {}", result.message());
        assert!(result.message().contains("updated"));

        let shown = d.dispatch(&[s("preset"), s("show"), s("p")], &c).await;
        assert!(shown.message().contains("Description: second"), "got: {}", shown.message());
    }
    #[tokio::test]
    async fn preset_remove_requires_latch() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        d.dispatch(&[s("preset"), s("save"), s("doomed")], &c).await;

        let result = d
            .dispatch(&[s("preset"), s("remove"), s("doomed")], &c)
            .await;
        assert!(result.is_latch(), "expected latch, got: {:?}", result);
    }

    #[tokio::test]
    async fn preset_remove_confirmed() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        d.dispatch(&[s("preset"), s("save"), s("doomed")], &c).await;

        let c = confirmed_caller(ctx);
        let result = d
            .dispatch(&[s("preset"), s("remove"), s("doomed")], &c)
            .await;
        assert!(result.is_ok(), "remove failed: {}", result.message());
        assert!(result.message().contains("deleted"));

        // Verify gone
        let result = d.dispatch(&[s("preset"), s("show"), s("doomed")], &c).await;
        assert!(!result.is_ok());
    }

    /// A caller who may not remove is told so, and is not asked to confirm.
    #[tokio::test]
    async fn preset_remove_checks_the_capability_before_the_latch() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("house"), None, PrincipalId::new());
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::House);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        let c = performer_caller(&d, ctx);

        let result = d.dispatch(&[s("preset"), s("remove"), s("any")], &c).await;
        assert!(!result.is_latch(), "asked to confirm: {result:?}");
        assert!(result.message().contains("'operator' capability"), "{result:?}");
    }
}
