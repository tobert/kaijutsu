use clap::{Parser, Subcommand};
use kaijutsu_types::ContentType;

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};
use crate::mcp::CallContext;

/// Discover and read Markdown guides from this kernel's /config/skills.
#[derive(Debug, Parser)]
#[command(name = "skill", no_binary_name = true)]
pub(crate) struct SkillArgs {
    #[command(subcommand)]
    command: SkillCommand,
}

#[derive(Debug, Subcommand)]
enum SkillCommand {
    /// List names, descriptions and URIs without guide bodies.
    List,
    /// Return one complete SKILL.md (up to 64 KiB). Reading grants no authority.
    Read {
        /// Exact name or URI from `kj skill list`.
        key: String,
    },
}

impl Classify for SkillArgs {
    fn effect(&self) -> Effect {
        Effect::Read
    }
}

impl KjDispatcher {
    pub(super) async fn dispatch_skill(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let args = match super::try_parse_cached::<SkillArgs, _, _>(argv) {
            Ok(args) => args,
            Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => {
                return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
            }
            Err(e) => return KjResult::Err(format!("kj skill: {e}")),
        };
        let ctx = CallContext::of(caller.inv.clone(), self.kernel().id());
        let result = match args.command {
            SkillCommand::List => self.kernel().list_skills(&ctx).await.map(|entries| {
                let text = entries.iter().map(|s| format!("{}\t{}\t{}", s.name, s.description, s.uri))
                    .collect::<Vec<_>>().join("\n");
                KjResult::ok_with_data(text, serde_json::json!(entries))
            }),
            SkillCommand::Read { key } => self.kernel().read_skill(&ctx, &key).await
                .map(|text| KjResult::ok_typed(text, ContentType::Markdown)),
        };
        result.unwrap_or_else(|e| KjResult::Err(format!("kj skill: {e:#}")))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{test_caller, test_dispatcher};
    use crate::vfs::backends::LocalBackend;

    #[tokio::test]
    async fn shipped_skills_are_discovered_on_fresh_seed_and_local_edits_survive_reseed() {
        use crate::seed_skills::{ensure_skills_seed_files, reseed_skills_files, seed_files};
        let root = tempfile::tempdir().unwrap();
        let d = test_dispatcher().await;
        let caller = test_caller();
        let rel = "handoff/SKILL.md";
        let file = root.path().join(rel);
        assert_eq!(ensure_skills_seed_files(root.path()).unwrap(), seed_files().len());
        d.kernel().mount("/config/skills", LocalBackend::new(root.path())).await;
        let list = d.dispatch(&["skill", "list"].map(String::from), &caller).await;
        assert!(list.is_ok(), "{}", list.message());
        let catalog = list.message();
        assert!(!catalog.contains("# Handoff"));
        let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/defaults/skills");
        for name in ["config-update", "handoff", "review-by-counterexample", "tmux-wake", "supervise", "reconcile-reports", "wait-or-yield"] {
            let uri = format!("kj://skills/{name}/SKILL.md");
            assert!(catalog.lines().any(|line| line.starts_with(&format!("{name}\t")) && line.ends_with(&uri)), "missing {name}: {catalog}");
            let expected = std::fs::read_to_string(assets.join(name).join("SKILL.md")).unwrap();
            assert_eq!(std::fs::read_to_string(root.path().join(name).join("SKILL.md")).unwrap(), expected);
            for key in [name, uri.as_str()] {
                let read = d.dispatch(&["skill", "read", key].map(String::from), &caller).await;
                assert!(read.is_ok(), "{key}: {}", read.message());
                assert_eq!(read.message(), expected, "{key}");
            }
        }
        let local = "---\nname: handoff\ndescription: Local procedure.\n---\n# Local notes\n";
        std::fs::write(&file, local).unwrap();
        let report = reseed_skills_files(root.path(), false).unwrap();
        assert_eq!(report.diverged, [rel]);
        assert_eq!((report.written, report.replaced), (0, 0));
        let read = d.dispatch(&["skill", "read", "handoff"].map(String::from), &caller).await;
        assert_eq!(read.message(), local);
    }

    #[tokio::test]
    async fn skill_discovery_then_explicit_read() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("review");
        std::fs::create_dir(&dir).unwrap();
        let doc = "---\nname: review\ndescription: Check a claim.\n---\n# Body only\n";
        std::fs::write(dir.join("SKILL.md"), doc).unwrap();
        d.kernel().mount("/config/skills", LocalBackend::new(root.path())).await;
        let mut system = crate::mcp::CallContext::system();
        system.kernel_id = d.kernel().id();
        assert!(d.kernel().list_skills(&system).await.is_err());
        assert!(d.kernel().read_skill(&crate::mcp::CallContext::test(), "review").await.is_err());
        let list = d.dispatch(&["skill".into(), "list".into()], &caller).await;
        assert!(list.is_ok(), "{}", list.message());
        assert!(list.message().contains("Check a claim."));
        assert!(!list.message().contains("Body only"));
        for name in ["review", "kj://skills/review/SKILL.md"] {
            let read = d.dispatch(&["skill".into(), "read".into(), name.into()], &caller).await;
            assert_eq!(read.message(), doc);
        }
        let help = d.dispatch(&["skill".into(), "--help".into()], &caller).await;
        println!("{}", help.message());
        assert!(help.message().contains("list") && help.message().contains("read"));
    }
}
