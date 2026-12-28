//! `kj config` — read config files, and restore one to its shipped default.
//!
//! Config files (`theme.toml`, `mcp.toml`, `gate.toml`) live at `/config/kernel`
//! (`docs/config-namespace.md`), with per-client overrides at
//! `/config/client`.
//!
//! **There is no write verb here, deliberately.** Config is a file: a person
//! writes it with the ordinary file tools, or opens it with `kj vi <path>` /
//! the `vi` builtin. Every `/config` tree is read-only to characters
//! (`vfs::config_writes`); a person grants one paths in the host-only
//! `rc/<character>/config-writes.toml`, and `reset` meets the same reach.
//!
//! What survives is what has no file-tool equivalent: `list`, `show`, and
//! `reset` — restoring a file to the default embedded in the binary, which is
//! the reseed tool Amy asked to keep.
//!
//! Model configuration is **not** here. It is SQL-native — `kj backend`,
//! `kj character slot`, `kj alias` over `kernel_db` tables — and `models.toml` was
//! demolished along with its config document. The write-time provider-type check
//! this module used to carry moved with it: the closed set now lives in
//! `BackendKind`, enforced by `kj backend set` and a SQL CHECK.

use clap::{Parser, Subcommand};
use kaijutsu_types::ContentType;
use kaijutsu_types::paths::{CLIENT_DEFAULT_DIR, CLIENT_ROOT, CONFIG_ROOT};

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "config",
    about = "Read or reset files under /config/kernel and /config/client. Edit them with the file tools or `kj vi`. For model configuration, see `kj backend`, `kj character slot`, and `kj alias`.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Subcommand, Debug)]
enum ConfigCommand {
    /// List the config files the kernel currently holds.
    #[command(alias = "ls")]
    List,
    /// Print one config file's content.
    #[command(alias = "cat")]
    Show {
        /// Config file name (e.g. theme.toml or council/guardian.md) or full /config/kernel or /config/client path
        path: String,
        /// Emit exactly the stored content — no path/length header, no code
        /// fence. Round-trips byte-identical through the file tools.
        #[arg(long)]
        raw: bool,
    },
    // `set` and `edit` are deliberately absent. Config is a file: write it with
    // the ordinary file tools, or open it with `kj vi <path>` / the `vi`
    // builtin, exactly as you would any other file. Config is not a special
    // category owed its own write verbs (Amy, 2026-08-15). `show --raw` still
    // round-trips byte-identical, now into `builtin.file:write` rather than
    // into a verb that existed only because `/config/kernel` used to be
    // unreachable from the file tools.
    /// Restore a config file to its embedded default. Errors if the path ships
    /// no built-in seed — there is nothing to reset it to.
    Reset {
        /// Config file name (e.g. theme.toml or council/guardian.md) or full /config/kernel or /config/client path
        path: String,
    },
}

/// Canonicalize a user-supplied config arg to its `/config/kernel/<name>` or
/// `/config/client/<id>/<file>` path. Accepts a bare name (`theme.toml`), a
/// nested one (`council/guardian.md`), or an already-full path. Rejects empty
/// segments, `.`, and `..`, so a name never leaves its config root.
pub fn config_canonical(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    // Per-client config namespace: hierarchical, always exactly two segments —
    // `<root>/default/<file>` (the shared client default) or
    // `<root>/<client-id>/<file>` (one client's override). The `default/`
    // segment is a real path component (see `CLIENT_DEFAULT_DIR`), so there is
    // no flat one-segment form any more: a bare `<root>/<file>` no longer names
    // anything a client reads.
    if trimmed == CLIENT_ROOT || trimmed.starts_with(&format!("{CLIENT_ROOT}/")) {
        let rest = trimmed
            .strip_prefix(&format!("{CLIENT_ROOT}/"))
            .unwrap_or("")
            .trim_matches('/');
        if rest.is_empty() {
            return Err(format!(
                "missing config file name under {CLIENT_ROOT} (e.g. {CLIENT_DEFAULT_DIR}/metronome.toml)"
            ));
        }
        let segments: Vec<&str> = rest.split('/').collect();
        if segments.len() != 2 || segments.iter().any(|s| s.is_empty() || *s == ".." || *s == ".") {
            return Err(format!(
                "invalid client config path '{path}': expected \
                 {CLIENT_ROOT}/{CLIENT_DEFAULT_DIR}/<file> or {CLIENT_ROOT}/<client-id>/<file>"
            ));
        }
        return Ok(format!("{CLIENT_ROOT}/{rest}"));
    }
    // Kernel-global config: names under /config/kernel, nested ones included
    // (the council's specs and the guardian policy live in `council/`).
    let name = trimmed
        .strip_prefix(&format!("{CONFIG_ROOT}/"))
        .unwrap_or(trimmed)
        .trim_start_matches('/');
    if name.is_empty() {
        return Err("missing config file name (e.g. theme.toml)".to_string());
    }
    if name.split('/').any(|segment| segment.is_empty() || segment == "." || segment == "..") {
        return Err(format!(
            "invalid config path '{path}': each segment of a name under {CONFIG_ROOT} is a plain name, never empty, `.` or `..`"
        ));
    }
    Ok(format!("{CONFIG_ROOT}/{name}"))
}

impl KjDispatcher {
    pub(crate) async fn dispatch_config(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<ConfigArgs>("config", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };
        if !matches!(parsed.command, ConfigCommand::List | ConfigCommand::Show { .. })
            && let Err(denied) = self.require_non_catalog_entry(caller, "config")
        {
            return denied;
        }
        // A `reset` meets the caller's `/config` reach (`vfs::config_writes`)
        // like any other write: a person's, a granted path or the rc
        // lifecycle.
        //
        // A `reset` writes straight to the host file, bypassing the
        // FileDocumentCache shadow that backs kaish `cat`/file tools —
        // capture the canonical path so we can refresh the shadow after a
        // success.
        let write_path = match &parsed.command {
            ConfigCommand::Reset { path } => config_canonical(path).ok(),
            _ => None,
        };
        let result = match parsed.command {
            ConfigCommand::List => self.config_list().await,
            ConfigCommand::Show { path, raw } => self.config_show(&path, raw).await,
            ConfigCommand::Reset { path } => self.config_reset(&path, caller).await,
        };
        if let Some(canonical) = write_path
            && let KjResult::Ok { message, .. } = &result
            && let Err(refusal) = self.kernel().invalidate_config_file_cache(&canonical).await
        {
            // The host file was reset and the buffer over it was not, so this
            // is not a clean success.
            return KjResult::Err(format!(
                "{message}\n\
                 kj config reset: the host file was written, but the buffer open over it was \
                 not refreshed: {refusal}."
            ));
        }
        result
    }

    /// Read a config file's content from the VFS. `Ok(None)` for an absent file
    /// (NotFound / no mount); `Err` for a real backend failure or non-UTF-8
    /// content — never masked as "not found".
    async fn read_config_content(&self, canonical: &str) -> Result<Option<String>, String> {
        use crate::vfs::{VfsError, VfsOps};
        let bytes = match self
            .kernel()
            .vfs()
            .read_all(std::path::Path::new(canonical))
            .await
        {
            Ok(b) => b,
            Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| format!("not valid UTF-8: {e}"))
    }

    /// Write `content` straight through the VFS to the host file mounted at
    /// `canonical`, bypassing the `FileDocumentCache` mirror kaish `cat` and
    /// the file tools read through — the caller must invalidate that shadow.
    async fn write_config_content(&self, canonical: &str, content: &str) -> Result<(), String> {
        use crate::vfs::VfsOps;
        self.kernel()
            .vfs()
            .write_all(std::path::Path::new(canonical), content.as_bytes())
            .await
            .map_err(|e| e.to_string())
    }

    async fn config_list(&self) -> KjResult {
        use crate::vfs::{VfsError, VfsOps};
        // readdir a directory, mapping "absent" (no mount, nothing seeded yet)
        // to an empty listing rather than an error.
        async fn dir_entries(
            vfs: &crate::vfs::MountTable,
            dir: &str,
        ) -> Result<Vec<crate::vfs::DirEntry>, String> {
            match vfs.readdir(std::path::Path::new(dir)).await {
                Ok(e) => Ok(e),
                Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => Ok(Vec::new()),
                Err(e) => Err(format!("readdir {dir}: {e}")),
            }
        }

        let vfs = self.kernel().vfs();
        let config_entries = match dir_entries(vfs, CONFIG_ROOT).await {
            Ok(e) => e,
            Err(e) => return KjResult::Err(format!("kj config list: {e}")),
        };
        let mut names: Vec<String> = config_entries
            .into_iter()
            .filter(|e| e.kind.is_file())
            .map(|e| e.name)
            .collect();

        // Per-client config namespace (config_canonical's "always two segments"
        // shape): the shared default lives at /config/client/default/<file>,
        // one override level at /config/client/<client-id>/<file>. Listed as
        // full paths (not bare names) since `kj config show` needs the
        // CLIENT_ROOT prefix to disambiguate them from /config/kernel names.
        let client_top = match dir_entries(vfs, CLIENT_ROOT).await {
            Ok(e) => e,
            Err(e) => return KjResult::Err(format!("kj config list: {e}")),
        };
        for entry in client_top {
            if entry.kind.is_file() {
                names.push(format!("{CLIENT_ROOT}/{}", entry.name));
            } else if entry.kind.is_dir() {
                let client_dir = format!("{CLIENT_ROOT}/{}", entry.name);
                let client_files = match dir_entries(vfs, &client_dir).await {
                    Ok(e) => e,
                    Err(e) => return KjResult::Err(format!("kj config list: {e}")),
                };
                for file in client_files.into_iter().filter(|e| e.kind.is_file()) {
                    names.push(format!("{client_dir}/{}", file.name));
                }
            }
        }
        names.sort();

        // Iteration handles accepted by `kj config show/set`: bare names for
        // /config/kernel, full /config/client/... paths for the per-client namespace.
        let data = serde_json::Value::Array(
            names
                .iter()
                .cloned()
                .map(serde_json::Value::String)
                .collect(),
        );
        if names.is_empty() {
            return KjResult::ok_with_data("(no config files)".to_string(), data);
        }
        let lines: Vec<String> = names.iter().map(|n| format!("  {n}")).collect();
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    async fn config_show(&self, path: &str, raw: bool) -> KjResult {
        let canonical = match config_canonical(path) {
            Ok(c) => c,
            Err(e) => return KjResult::Err(format!("kj config show: {e}")),
        };
        let content = match self.read_config_content(&canonical).await {
            Ok(Some(c)) => c,
            Ok(None) => return KjResult::Err(format!("kj config show: '{canonical}' not found")),
            Err(e) => return KjResult::Err(format!("kj config show: '{canonical}': {e}")),
        };

        if raw {
            // Exactly the stored content — no header, no fence, no trimming,
            // and no trailing-newline invention.
            return KjResult::ok(content);
        }

        let name = canonical.rsplit('/').next().unwrap_or(&canonical);
        let record = serde_json::json!({
            "path": canonical,
            "name": name,
            "content_length": content.len(),
            "content": content,
        });
        // Fence with the extension so .md renders as markdown and .toml as a
        // config block in surfaces that highlight it.
        let ext = name.rsplit('.').next().unwrap_or("");
        let out = format!(
            "path:    {canonical}\nlength:  {} bytes\n\n```{ext}\n{content}\n```\n",
            content.len(),
        );
        KjResult::ok_typed_with_data(out, ContentType::Markdown, record)
    }

    async fn config_reset(&self, path: &str, caller: &KjCaller) -> KjResult {
        let canonical = match config_canonical(path) {
            Ok(c) => c,
            Err(e) => return KjResult::Err(format!("kj config reset: {e}")),
        };
        let writes = self.config_writes(caller);
        if let Err(e) = writes.check(self.kernel().vfs(), std::path::Path::new(&canonical), crate::vfs::Reach::Follow).await {
            return KjResult::Err(format!("kj config reset: {e}"));
        }
        let Some(body) = crate::config_seed::config_seed_body(&canonical) else {
            return KjResult::Err(format!(
                "kj config reset: '{canonical}' has no built-in default (nothing to reset to)"
            ));
        };
        if let Err(e) = self.write_config_content(&canonical, body).await {
            return KjResult::Err(format!("kj config reset: {e}"));
        }
        KjResult::ok(format!(
            "reset config '{canonical}' to its embedded default"
        ))
    }
}

// Verb class: kj/effect.rs
impl Classify for ConfigArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for ConfigCommand {
    fn effect(&self) -> Effect {
        match self {
            ConfigCommand::List | ConfigCommand::Show { .. } => Effect::Read,
            ConfigCommand::Reset { .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::KjResult;
    use crate::kj::test_helpers::*;

    #[test]
    fn canonical_accepts_bare_full_and_nested_names_and_rejects_escapes() {
        assert_eq!(
            config_canonical("theme.toml").unwrap(),
            "/config/kernel/theme.toml"
        );
        assert_eq!(
            config_canonical("/config/kernel/mcp.toml").unwrap(),
            "/config/kernel/mcp.toml"
        );
        assert_eq!(config_canonical("council/guardian.md").unwrap(), "/config/kernel/council/guardian.md");
        assert_eq!(config_canonical("/config/kernel/a/b.toml").unwrap(), "/config/kernel/a/b.toml");
        for bad in ["../secret", "council/../gate.toml", "a//b.toml", "./theme.toml", "council/"] {
            assert!(config_canonical(bad).is_err(), "{bad}");
        }
        assert!(config_canonical("").is_err());
    }

    #[test]
    fn canonical_accepts_the_hierarchical_client_namespace() {
        // Shared client default: a real `default/` segment, not a flat file.
        assert_eq!(
            config_canonical("/config/client/default/metronome.toml").unwrap(),
            "/config/client/default/metronome.toml"
        );
        // One client's override: the same shape, one segment is a client id.
        assert_eq!(
            config_canonical("/config/client/abc-123/metronome.toml").unwrap(),
            "/config/client/abc-123/metronome.toml"
        );
        // A bare one-segment path — the pre-`default/` flat shape — no longer
        // names anything a client reads, so it is rejected rather than
        // silently accepted as an orphaned path.
        assert!(config_canonical("/config/client/metronome.toml").is_err());
        // Deeper nesting, parent escapes, and a bare mount root are rejected.
        assert!(config_canonical("/config/client/a/b/c.toml").is_err());
        assert!(config_canonical("/config/client/../secret").is_err());
        assert!(config_canonical("/config/client").is_err(), "needs a file name");
        assert!(config_canonical("/config/client/").is_err());
    }

    /// `kj config show theme.toml` round-trips the seeded default.
    #[tokio::test]
    async fn show_round_trips_seeded_theme() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("config"), s("show"), s("theme.toml")], &c)
            .await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let obj = v.as_object().expect("show emits an object");
                assert_eq!(obj["path"].as_str(), Some("/config/kernel/theme.toml"));
                assert!(
                    obj["content"].as_str().is_some_and(|s| !s.is_empty()),
                    "seeded content present"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// `kj config list` emits the seeded file names as a JSON array.
    #[tokio::test]
    async fn list_emits_seeded_names() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d.dispatch(&[s("config"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let names: Vec<&str> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                assert!(names.contains(&"theme.toml"), "names: {names:?}");
                assert!(names.contains(&"mcp.toml"), "names: {names:?}");
                assert!(names.contains(&"gate.toml"), "names: {names:?}");
                assert!(!names.contains(&"system.md"), "names: {names:?}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// `kj config list` also surfaces the per-client namespace at
    /// `/config/client` — the shared metronome default under `default/`, plus
    /// a per-client override written under a client id — not just
    /// `/config/kernel`.
    #[tokio::test]
    async fn list_also_surfaces_client_namespace() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        // A per-client override, written the way anything writes config now.
        d.write_config_content("/config/client/abc-123/metronome.toml", "enabled = false")
            .await
            .expect("client override is writable");

        let result = d.dispatch(&[s("config"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let names: Vec<&str> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                // /config/kernel entries are still there, as bare names.
                assert!(names.contains(&"theme.toml"), "names: {names:?}");
                // The shared client default, seeded under the `default/` segment.
                assert!(
                    names.contains(&"/config/client/default/metronome.toml"),
                    "names: {names:?}"
                );
                // The per-client override, one nesting level down.
                assert!(
                    names.contains(&"/config/client/abc-123/metronome.toml"),
                    "names: {names:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// A write then `show` reflects the new content via the live backend.
    #[tokio::test]
    async fn a_write_then_show_reflects_new_content() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.write_config_content("/config/kernel/theme.toml", "bg = \"#000000\"")
            .await
            .expect("theme is writable");

        let show = d
            .dispatch(&[s("config"), s("show"), s("theme.toml")], &c)
            .await;
        match show {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["content"].as_str(), Some("bg = \"#000000\""));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// `kj config show --raw` emits exactly the stored content — no
    /// path/length header, no code fence — so it round-trips byte-identical
    /// back through a write instead of storing the decoration.
    #[tokio::test]
    async fn show_raw_round_trips_byte_identical() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let body = "bg = \"#123456\"\nfg = \"#abcdef\"\n";
        d.write_config_content("/config/kernel/theme.toml", body)
            .await
            .expect("theme is writable");

        let raw = d
            .dispatch(&[s("config"), s("show"), s("theme.toml"), s("--raw")], &c)
            .await;
        let raw_message = match raw {
            KjResult::Ok { message, .. } => message,
            other => panic!("expected Ok, got {other:?}"),
        };
        assert_eq!(raw_message, body, "raw output must be exactly the content");

        // Round-trip: write it right back using the raw output as the body.
        d.write_config_content("/config/kernel/theme.toml", &raw_message)
            .await
            .expect("round-trip write");

        let show = d
            .dispatch(&[s("config"), s("show"), s("theme.toml")], &c)
            .await;
        match show {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["content"].as_str(), Some(body));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// `kj config reset` restores a file to its embedded default after an edit.
    #[tokio::test]
    async fn reset_restores_embedded_default() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.write_config_content("/config/kernel/theme.toml", "# clobbered")
            .await
            .expect("clobber the theme");
        // Prove the clobber landed — otherwise `reset` would be "restoring" a
        // file that was already the default and this test would pass on air.
        let clobbered = d
            .dispatch(&[s("config"), s("show"), s("theme.toml"), s("--raw")], &c)
            .await;
        match clobbered {
            KjResult::Ok { ref message, .. } => {
                assert_eq!(message, "# clobbered", "the clobber must actually land")
            }
            ref other => panic!("expected Ok, got {other:?}"),
        }

        let reset = d
            .dispatch(&[s("config"), s("reset"), s("theme.toml")], &c)
            .await;
        assert!(
            matches!(reset, KjResult::Ok { .. }),
            "reset failed: {reset:?}"
        );

        let show = d
            .dispatch(&[s("config"), s("show"), s("theme.toml")], &c)
            .await;
        match show {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(
                    v["content"].as_str(),
                    Some(crate::config_seed::DEFAULT_THEME),
                    "reset should restore the embedded default"
                );
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// `kj config reset` writes `/config` within the caller's reach: a
    /// character with no grant is refused and the file is kept; a person
    /// resets; a character granted the path resets it and only it. Give the
    /// character `house` to distinguish verb access from path access.
    ///
    /// Falsified by dropping the reach check from `config_reset`.
    #[tokio::test]
    async fn reset_meets_the_callers_config_reach() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        let actor = d.kernel_db().lock().get_character_by_name(TEST_PERFORMER).unwrap().unwrap().principal_id;
        let ctx = register_context(&d, None, None, actor);
        let character = performer_caller_as(&d, ctx, actor);
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::House);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            root: true,
            ..character_row(test_reviewer_principal(), "ann")
        }).unwrap();
        let person = KjCaller { privileged: false, ..test_caller().with_actor(test_reviewer_principal(), Some(test_reviewer_principal())) };
        for path in ["/config/kernel/theme.toml", "/config/kernel/gate.toml"] {
            d.write_config_content(path, "# clobbered").await.unwrap();
        }

        let refused = d.dispatch(&[s("config"), s("reset"), s("theme.toml")], &character).await;
        let KjResult::Err(message) = refused else { panic!("a character's reset: {refused:?}") };
        assert!(message.contains(&format!("read-only for {TEST_PERFORMER}")), "{message}");
        assert!(message.contains("config-writes.toml"), "names the grant: {message}");
        assert_eq!(d.read_config_content("/config/kernel/theme.toml").await.unwrap().as_deref(), Some("# clobbered"));

        // As `register_builtin_mcp_servers` does in a running kernel.
        d.kernel_db().lock().set_authority(std::sync::Arc::new(crate::authority::AuthorityService::from_mounts(d.kernel().vfs().clone())));
        let rc_host = d.kernel().vfs().real_path(std::path::Path::new("/config/rc")).await.unwrap().unwrap();
        std::fs::create_dir_all(rc_host.join(TEST_PERFORMER)).unwrap();
        std::fs::write(rc_host.join(TEST_PERFORMER).join("config-writes.toml"),
            "version = 1\nwrite = [\"/config/kernel/theme.toml\"]\n").unwrap();
        let granted = d.dispatch(&[s("config"), s("reset"), s("theme.toml")], &character).await;
        assert!(granted.is_ok(), "the granted path: {granted:?}");
        assert_eq!(d.read_config_content("/config/kernel/theme.toml").await.unwrap().as_deref(), Some(crate::config_seed::DEFAULT_THEME));
        let outside = d.dispatch(&[s("config"), s("reset"), s("gate.toml")], &character).await;
        assert!(!outside.is_ok(), "outside the grant: {outside:?}");
        assert_eq!(d.read_config_content("/config/kernel/gate.toml").await.unwrap().as_deref(), Some("# clobbered"));

        let reset = d.dispatch(&[s("config"), s("reset"), s("gate.toml")], &person).await;
        assert!(reset.is_ok(), "the person's reset: {reset:?}");
        assert_ne!(d.read_config_content("/config/kernel/gate.toml").await.unwrap().as_deref(), Some("# clobbered"));
    }

    /// `kj config reset` on a path an editor session holds with nothing
    /// unsaved gives the session the default, as any other writer's edit.
    ///
    /// Falsified by refusing every pinned path in
    /// `FileDocumentCache::refresh_after_direct_write`.
    #[tokio::test]
    async fn reset_on_a_path_an_editor_session_holds_unedited_refreshes_it() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let path = "/config/kernel/theme.toml";
        d.write_config_content(path, "# clobbered").await.unwrap();
        let (id, _) = d.kernel().editor_open(path).await.unwrap();

        let reset = d.dispatch(&[s("config"), s("reset"), s("theme.toml")], &c).await;
        assert!(matches!(reset, KjResult::Ok { .. }), "nothing unsaved to refuse for: {reset:?}");
        let target = crate::editor::resolve_editor_target(path, d.kernel().file_cache()).await.unwrap();
        // The server runs this from the block feed.
        d.kernel().editor_reconcile_block(target.context_id, target.block_id);
        let shown = d.kernel().editor_state(id).unwrap().text;
        assert_eq!(shown, crate::config_seed::DEFAULT_THEME.strip_suffix('\n').unwrap_or(crate::config_seed::DEFAULT_THEME));
    }

    /// `kj config reset` on a path whose editor session has unsaved text
    /// writes the default and fails, naming the session. The unsaved text
    /// stays in the session, and `:w` refuses to put it over the default.
    ///
    /// Falsified by discarding the `Err` of `invalidate_config_file_cache` in
    /// the dispatcher: the verb then reports plain success.
    #[tokio::test]
    async fn reset_under_unsaved_editor_text_keeps_it_and_says_so() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let path = "/config/kernel/theme.toml";
        d.write_config_content(path, "# clobbered").await.unwrap();
        let (id, _) = d.kernel().editor_open(path).await.unwrap();
        d.kernel().editor_keys(id, "iMINE<Esc>", c.inv.actor_id).await.unwrap();

        let refused = d.dispatch(&[s("config"), s("reset"), s("theme.toml")], &c).await;
        let KjResult::Err(message) = refused else { panic!("a kept buffer is not a clean success: {refused:?}") };
        assert!(message.contains("the host file was written"), "{message}");
        assert!(message.contains(&format!("editor session {}", id.as_u64())), "names the session: {message}");
        assert!(message.contains("unsaved changes") && message.contains(":w!"), "says what to do: {message}");
        assert_eq!(
            d.read_config_content(path).await.unwrap().as_deref(),
            Some(crate::config_seed::DEFAULT_THEME),
            "the host file holds the default"
        );
        assert_eq!(d.kernel().editor_state(id).unwrap().text, "MINE# clobbered", "the unsaved text is kept");

        let saved = d.kernel().editor_keys(id, ":w<CR>", c.inv.actor_id).await.unwrap();
        assert!(saved.dirty && saved.message.is_some(), "`:w` refuses: {saved:?}");
        assert_eq!(
            d.read_config_content(path).await.unwrap().as_deref(),
            Some(crate::config_seed::DEFAULT_THEME),
            "the refused `:w` wrote nothing"
        );

        // Both steps the refusal names for dropping the text.
        d.kernel().editor_keys(id, ":q!<CR>", c.inv.actor_id).await.unwrap();
        let discarded = d.dispatch(&[s("swap"), s("discard"), s(path)], &c).await;
        assert!(discarded.is_ok(), "{discarded:?}");
        assert_eq!(
            d.kernel().file_cache().try_read_content(path).await.unwrap(),
            crate::config_seed::DEFAULT_THEME
        );
    }

    /// `kj config reset council/guardian.md` restores the guardian policy,
    /// which the guardian's miss names when the file is gone.
    ///
    /// Falsified by a flat-only config namespace, which refuses the name.
    #[tokio::test]
    async fn reset_restores_a_nested_seed_file() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.write_config_content("/config/kernel/council/guardian.md", "# clobbered").await.expect("clobber the policy");
        let reset = d.dispatch(&[s("config"), s("reset"), s("council/guardian.md")], &c).await;
        assert!(matches!(reset, KjResult::Ok { .. }), "reset failed: {reset:?}");
        match d.dispatch(&[s("config"), s("show"), s("council/guardian.md"), s("--raw")], &c).await {
            KjResult::Ok { message, .. } => assert_eq!(message, crate::config_seed::DEFAULT_GUARDIAN_POLICY),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// `kj config reset` on an unknown file errors instead of silently no-oping.
    #[tokio::test]
    async fn reset_unknown_file_errors() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("config"), s("reset"), s("nonesuch.toml")], &c)
            .await;
        match result {
            KjResult::Err(msg) => assert!(msg.contains("no built-in default"), "msg: {msg}"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    // ── Fix 2 (2026-06-30 config papercuts): `kj config set` validates
    /// A config file is written with the ordinary file tools, and `show` sees
    /// it immediately — the claim that made `kj config set` deletable.
    ///
    /// A path guard used to refuse every write under `/etc`, so this write was
    /// impossible and the verb was the only door. Config left `/etc` entirely
    /// (`docs/config-namespace.md`) and the guard went with it; the assertion
    /// is that the door is now the same one every other file uses.
    #[tokio::test]
    async fn a_file_tool_write_reaches_config_and_show_sees_it() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let body = "bg = \"#0d0d0d\"\n";

        // Write it the way a file tool does — straight through the VFS.
        d.write_config_content("/config/kernel/theme.toml", body)
            .await
            .expect("config is writable through the VFS");

        let show = d
            .dispatch(&[s("config"), s("show"), s("theme.toml"), s("--raw")], &c)
            .await;
        match show {
            KjResult::Ok { message, .. } => assert_eq!(
                message, body,
                "show --raw returns exactly what was written"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }
}
