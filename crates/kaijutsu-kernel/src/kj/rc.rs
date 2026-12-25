//! Run-control (rc) subcommands: add, list, plan, rm, show, skip.
//!
//! Validates canonical paths `/config/rc/<rc_dir>/<verb>/[S]XX-name.{kai,md}`
//! (`parse_rc_path`) and reports seed status via `kj rc list`. Rc files are
//! plain host files edited directly or reseeded via `kaijutsu-server rc reseed`.

use clap::{Parser, Subcommand};
use kaijutsu_types::ContentType;
use kaijutsu_types::paths;
use regex::Regex;
use std::sync::OnceLock;

use crate::rc::{RcPathParts, parse_rc_path};

use super::effect::{Classify, Effect};
use super::{clap_help_for, KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "rc",
    about = "Rc scripts (.kai) and companion data (.md) at /config/rc/<dir>/<verb>/[S]XX-name.{kai,md}",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct RcArgs {
    #[command(subcommand)]
    command: RcCommand,
}

#[derive(Subcommand, Debug)]
enum RcCommand {
    /// Install a script (.kai) or data file (.md) from --content or stdin.
    /// Scripts sort lexically without the optional S. Keep only one spelling;
    /// remove duplicates by exact path with `kj rc rm`. Companion paths are
    /// literal: check scripts deriving a .md path from $0 before renaming.
    Add {
        /// Canonical path: /config/rc/<dir>/<verb>/[S]XX-name.{kai,md}
        path: String,
        /// File content. Reads stdin when omitted; explicit content takes precedence.
        #[arg(long, allow_hyphen_values = true)]
        content: Option<String>,
    },
    /// List scripts, Markdown data, and hook bodies with their seed status.
    /// Status is in-sync, differs from seed, no seed, not installed, or dangling.
    /// Markdown entries are marked [data] and never execute.
    /// `kaijutsu-server rc reseed` installs missing defaults; --force also
    /// restores differing files. A dangling
    /// link needs its target restored.
    #[command(alias = "ls")]
    List {
        /// Filter by rc directory, the one a character's `--rc` names (`lib`
        /// selects the shared bodies)
        #[arg(long = "dir", value_name = "DIR")]
        dir_filter: Option<String>,
        /// Filter by verb (create|fork|attach|drift|tick|rotate|submit|archive), or `hooks`
        #[arg(long = "verb")]
        verb_filter: Option<String>,
    },
    /// Explain the ordered lifecycle scripts for a character or rc directory.
    /// Read-only, best-effort static plan. No scripts run. Link targets show
    /// one lexical hop. The create flag counts candidates only. Inspection
    /// can miss nested sources and cannot predict runtime decisions.
    Plan {
        /// Character name, or rc directory name under /config/rc/
        name: String,
        /// Lifecycle verb (create|fork|attach|drift|tick|rotate|submit|archive|done).
        /// Omit to plan all verbs that have scripts.
        verb: Option<String>,
        /// Treat NAME as an rc directory under /config/rc/ without checking characters first
        #[arg(long)]
        dir: bool,
    },
    /// Remove a script or data file.
    #[command(alias = "remove")]
    Rm {
        /// Canonical rc path to remove
        path: String,
    },
    /// Show a script, Markdown data file, or hook body with its metadata.
    #[command(alias = "cat")]
    Show {
        /// Canonical rc path, or a hook body path, to show
        path: String,
    },
    /// Mark the active rc script as conditionally skipped (`[ skip ]`).
    /// Only valid inside an rc lifecycle script; exiting with code 77 also
    /// marks a script skipped.
    Skip {
        /// Optional reason why the script skipped its work
        reason: Option<String>,
    },
}

/// Staleness classification for `kj rc list`'s per-entry seed comparison
/// (indicator only — nothing here writes anything; `kaijutsu-server rc
/// reseed` is the pull).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RcSeedStatus {
    /// The live script's body (or symlink target) matches its embedded seed
    /// exactly.
    InSync,
    /// A seed ships for this path, but the live script has drifted from it
    /// (edited, or a link/file shape mismatch).
    Differs,
    /// No embedded seed ships for this path — a live-only, user-authored
    /// script. Nothing to compare against, so it's neither in-sync nor
    /// differing.
    NoSeed,
    /// A seed ships for this path and nothing is live at it. The kernel owns
    /// `/config/rc` and seeds the namespace only when it is entirely empty, so a
    /// script added to the embedded set after this kernel was first seeded
    /// never lands on its own. `kaijutsu-server rc reseed` installs it; a path
    /// you deliberately removed keeps reporting this until you do.
    NotInstalled,
    /// The live entry is a symlink whose target cannot be read. This outranks
    /// every seed comparison because it is the more urgent fact: the lifecycle
    /// loader rejects unreadable scripts and explicit data reads fail.
    /// A dangling link fails every run that reads it. The repair is restoring the
    /// **target**, not the link — the link itself is fine.
    Dangling,
}

impl RcSeedStatus {
    /// Human-readable marker appended to a `kj rc list` line.
    fn as_str(&self) -> &'static str {
        match self {
            RcSeedStatus::InSync => "in-sync",
            RcSeedStatus::Differs => "differs from seed",
            RcSeedStatus::NoSeed => "no seed",
            RcSeedStatus::NotInstalled => "not installed",
            RcSeedStatus::Dangling => "dangling — target missing",
        }
    }
}

/// The bucket and slot a hook body lives in: `/config/rc/lib/hooks/<name>.kai`.
/// A hook body is not a lifecycle script (no verb, no sort key); the hook
/// table reads it fresh at every fire (`HookBody::KaishPath`), and it ships
/// as a seed, so `kj rc list` and `kj rc show` address it beside the scripts.
const HOOK_BUCKET: &str = "lib";
const HOOK_SLOT: &str = "hooks";

fn hook_body_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"^{}/{HOOK_BUCKET}/{HOOK_SLOT}/([a-z][a-z0-9_-]*)\.kai$",
            paths::RC_ROOT
        ))
        .expect("hook body regex compiles")
    })
}

/// What an rc path names: a lifecycle script, companion data, or a hook body.
pub enum RcEntry {
    Script(RcPathParts),
    Data(RcPathParts),
    HookBody { name: String },
}

impl RcEntry {
    fn kind(&self) -> &'static str {
        match self {
            Self::Script(_) => "script",
            Self::Data(_) => "data",
            Self::HookBody { .. } => "hook",
        }
    }

    fn rc_dir(&self) -> &str {
        match self {
            Self::Script(p) | Self::Data(p) => &p.rc_dir,
            Self::HookBody { .. } => HOOK_BUCKET,
        }
    }

    fn verb(&self) -> &str {
        match self {
            Self::Script(p) | Self::Data(p) => &p.verb,
            Self::HookBody { .. } => HOOK_SLOT,
        }
    }

    fn sort_key(&self) -> Option<&str> {
        match self {
            Self::Script(p) | Self::Data(p) => Some(&p.sort_key),
            Self::HookBody { .. } => None,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Script(p) | Self::Data(p) => &p.name,
            Self::HookBody { name } => name,
        }
    }

    fn extension(&self) -> &str {
        match self {
            Self::Script(p) | Self::Data(p) => &p.extension,
            Self::HookBody { .. } => "kai",
        }
    }
}

/// Split a path `kj rc list` and `kj rc show` address: a canonical script or
/// Markdown data path ([`parse_rc_path`]), or a hook body path. The error is the script
/// path's, extended with the hook form.
pub fn parse_rc_entry(path: &str) -> Result<RcEntry, String> {
    if let Some(caps) = hook_body_regex().captures(path) {
        return Ok(RcEntry::HookBody {
            name: caps[1].to_string(),
        });
    }
    parse_rc_path(path).map(|parts| {
        if parts.extension == "md" { RcEntry::Data(parts) } else { RcEntry::Script(parts) }
    }).map_err(|e| {
        format!(
            "{e}\n- or a hook body: {}/{HOOK_BUCKET}/{HOOK_SLOT}/<name>.kai",
            paths::RC_ROOT
        )
    })
}

impl KjDispatcher {
    pub(crate) async fn dispatch_rc(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() {
            return clap_help_for::<RcArgs>();
        }
        let parsed = match super::try_parse_cached::<RcArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj rc: {e}"));
            }
        };
        // `add` and `rm` are the sanctioned route for rc scripts: whoever
        // holds the verb writes `/config/rc` past the performer's `/config`
        // reach (`vfs::config_writes`), but only at a canonical script path
        // (`parse_rc_path`), never another tree or a host-only grant file.
        // An rc write goes to the host file, not the FileDocumentCache shadow
        // that backs kaish `cat` and the file tools — capture the path so we
        // can drop that stale shadow after a successful write.
        let write_path = match &parsed.command {
            RcCommand::Add { path, .. } | RcCommand::Rm { path } => Some(path.clone()),
            _ => None,
        };
        let result = match parsed.command {
            RcCommand::Add { path, content } => {
                self.rc_add(&path, content.as_deref(), caller).await
            }
            RcCommand::List {
                dir_filter,
                verb_filter,
            } => {
                self.rc_list(dir_filter.as_deref(), verb_filter.as_deref())
                    .await
            }
            RcCommand::Plan { name, verb, dir } => {
                self.rc_plan(&name, verb.as_deref(), dir).await
            }
            RcCommand::Rm { path } => self.rc_rm(&path).await,
            RcCommand::Show { path } => self.rc_show(&path).await,
            RcCommand::Skip { reason } => self.rc_skip(reason.as_deref(), caller),
        };
        if let Some(path) = write_path
            && let KjResult::Ok { message, .. } = &result
            && let Err(refusal) = self.kernel().invalidate_config_file_cache(&path)
        {
            // The host file changed and the cached copy did not, so this is
            // not a clean success. Closing the session releases the hold but
            // does not refresh the copy, and neither verb can run again on the
            // same path (`add` finds it present, `rm` finds it gone).
            return KjResult::Err(format!(
                "{message}\n\
                 kj rc: the host file changed, but its cached copy was not refreshed, so reads \
                 still serve the old text: {refusal}. The copy refreshes when it is next \
                 invalidated or the kernel restarts."
            ));
        }
        result
    }

    async fn rc_add(&self, path: &str, content: Option<&str>, _caller: &KjCaller) -> KjResult {
        let parts = match parse_rc_path(path) {
            Ok(p) => p,
            Err(e) => return KjResult::Err(format!("kj rc add: {e}")),
        };

        let content = match content {
            Some(c) => c,
            None => {
                return KjResult::Err(
                    "kj rc add: missing content\nusage: kj rc add '<path>' --content '<body>'"
                        .to_string(),
                );
            }
        };

        // `add` installs; it never replaces. Replacing is `rm` then `add`, or
        // a person's own file write; `/config` is read-only to characters
        // (`vfs::config_writes`), so the verbs come first.
        if self.rc_exists(path).await {
            return KjResult::Err(format!(
                "kj rc add: '{path}' already exists\n\
                 `kj rc rm '{path}'` first, then add it again; a person can also rewrite it in place with `vi '{path}'`"
            ));
        }
        if let Some(alias) = crate::rc::script_alias(path)
            && self.rc_exists(&alias).await
        {
            return KjResult::Err(format!("kj rc add: '{alias}' already names this script; remove it first"));
        }
        if let Err(e) = self.write_rc_file(path, content).await {
            return KjResult::Err(format!("kj rc add: {e}"));
        }
        KjResult::ok(format!(
            "installed rc script '{}' (dir={}, verb={}, sort={}, name={})",
            path, parts.rc_dir, parts.verb, parts.sort_key, parts.name
        ))
    }

    /// Write `content` to the rc script at `path` straight through the VFS to
    /// whatever backend is mounted at `/config/rc` — a host file in
    /// production. No FileDocumentCache mirror sits in the way; dispatch
    /// (`load_scripts`) reads the same file through the same VFS.
    async fn write_rc_file(&self, path: &str, content: &str) -> Result<(), String> {
        use crate::vfs::VfsOps;
        self.kernel()
            .vfs()
            .write_all(std::path::Path::new(path), content.as_bytes())
            .await
            .map_err(|e| e.to_string())
    }

    /// Whether an rc script exists at `path` (a file, not a virtual directory).
    async fn rc_exists(&self, path: &str) -> bool {
        use crate::vfs::VfsOps;
        self.kernel()
            .vfs()
            .getattr(std::path::Path::new(path))
            .await
            // A symlinked (composed) script counts as present: `rm`/`add`-clobber
            // and `reset`-replace must see it, not treat it as absent.
            .map(|a| a.is_file() || a.is_symlink())
            .unwrap_or(false)
    }

    /// Read an rc script's content from the VFS. `Ok(None)` for an absent
    /// script (NotFound / no mount); `Err` for a real backend failure or
    /// non-UTF-8 content — never masked as "not found".
    async fn read_rc_content(&self, path: &str) -> Result<Option<String>, String> {
        use crate::vfs::{VfsError, VfsOps};
        let bytes = match self
            .kernel()
            .vfs()
            .read_all(std::path::Path::new(path))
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

    /// The raw symlink target at `path`, or `None` when the path is not a link
    /// (regular file, absent, or unmounted). Used to annotate `kj rc list`/`show`
    /// so init.d-style composed links read as links, not opaque files.
    async fn rc_link_target(&self, path: &str) -> Option<String> {
        use crate::vfs::VfsOps;
        self.kernel()
            .vfs()
            .readlink(std::path::Path::new(path))
            .await
            .ok()
            .map(|t| t.to_string_lossy().into_owned())
    }

    /// Build the `(path, live_link, seed_status)` triple for every rc path
    /// this kernel knows about — every live path under `/config/rc` (`dir_filter`/
    /// `verb_filter` narrow the walk, as `kj rc list` does) plus every embedded
    /// seed with nothing live at its path (reported as [`RcSeedStatus::NotInstalled`]
    /// rather than silently omitted — the anti-join `kj rc list` has always
    /// done).
    async fn rc_status_rows(
        &self,
        dir_filter: Option<&str>,
        verb_filter: Option<&str>,
    ) -> Result<Vec<(String, Option<String>, RcSeedStatus)>, String> {
        let mut paths = self.walk_rc_paths().await?;
        let matches_filters = |p: &str| {
            let entry = match parse_rc_entry(p) {
                Ok(entry) => entry,
                Err(_) => return false, // stray non-canonical file
            };
            dir_filter.is_none_or(|t| entry.rc_dir() == t)
                && verb_filter.is_none_or(|v| entry.verb() == v)
        };
        paths.retain(|p| matches_filters(p));

        // Anti-join: a seed that ships in this binary with nothing live at its
        // path. The namespace is seeded only when it is entirely empty, so a
        // script added to the embedded set after this kernel was first seeded
        // never lands on its own and is otherwise invisible here — the listing
        // walks live paths, and a path with nothing at it has no entry to walk.
        // Reporting it is the whole point: `kaijutsu-server rc reseed` is the
        // install.
        let live: std::collections::HashSet<&str> = paths.iter().map(|p| p.as_str()).collect();
        let missing: Vec<String> = crate::seed_scripts::seed_files()
            .into_iter()
            .map(|(p, _)| p)
            .filter(|p| !live.contains(p.as_str()) && matches_filters(p))
            .filter(|p| !crate::rc::script_alias(p).is_some_and(|alias| live.contains(alias.as_str())))
            .collect();

        // One pass: resolve each live path's symlink target (if any) and its
        // seed staleness.
        let mut rows: Vec<(String, Option<String>, RcSeedStatus)> =
            Vec::with_capacity(paths.len() + missing.len());
        for p in &paths {
            let link = self.rc_link_target(p).await;
            let status = self.rc_seed_status(p, link.as_deref()).await;
            rows.push((p.clone(), link, status));
        }
        // Not-installed rows have no live link to resolve and skip the
        // body comparison — there is no body.
        rows.extend(
            missing
                .into_iter()
                .map(|p| (p, None, RcSeedStatus::NotInstalled)),
        );
        fn order(path: &str) -> (&str, &str, &str) {
            let (dir, name) = path.rsplit_once('/').expect("validated rc path");
            (dir, crate::rc::script_key(name), name)
        }
        rows.sort_by(|a, b| order(&a.0).cmp(&order(&b.0)));
        Ok(rows)
    }

    async fn rc_list(&self, dir_filter: Option<&str>, verb_filter: Option<&str>) -> KjResult {
        let rows = match self.rc_status_rows(dir_filter, verb_filter).await {
            Ok(r) => r,
            Err(e) => return KjResult::Err(format!("kj rc list: {e}")),
        };

        if rows.is_empty() {
            return KjResult::ok_with_data(
                "(no rc scripts)".to_string(),
                serde_json::Value::Array(Vec::new()),
            );
        }

        // `data` stays an array of full path strings (the resolver keys for
        // `kj rc rm`/`show`) per the kj structured-data convention
        // (`project_kj_structured_data.md`: list commands emit an array of
        // identifier strings so `for x in $(kj …)` iterates handles) — the
        // per-entry seed status rides the `[marker]` on each line below
        // instead. A not-installed row has nothing live to resolve to, so
        // it's excluded here same as before.
        let data = serde_json::Value::Array(
            rows.iter()
                .filter(|(_, _, status)| *status != RcSeedStatus::NotInstalled)
                .map(|(p, _, _)| serde_json::Value::String(p.clone()))
                .collect(),
        );

        let mut lines = Vec::with_capacity(rows.len());
        for (p, link, status) in &rows {
            let data_label = if p.ends_with(".md") { " [data]" } else { "" };
            let marker = format!(" [{}]{data_label}", status.as_str());
            match link {
                Some(target) => lines.push(format!("  {p} → {target}{marker}")),
                None => lines.push(format!("  {p}{marker}")),
            }
        }
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    /// Compare a live rc script at `path` against its embedded seed, without
    /// touching anything — an indicator only (`kaijutsu-server rc reseed` is
    /// the pull; live is truth by design). `live_link` is the raw
    /// symlink target at `path` (the caller already resolved it for the `→
    /// target` annotation, so this reuses it instead of re-issuing the same
    /// VFS readlink).
    ///
    /// A seed whose body is itself a link-target path
    /// Compare a live rc script against its embedded seed (`seed_link_target`
    /// compares link targets; others compare literal bodies; mismatches are `Differs`).
    async fn rc_seed_status(&self, path: &str, live_link: Option<&str>) -> RcSeedStatus {
        // A link that resolves to nothing outranks every seed comparison, and
        // is checked before the seed lookup so a user-authored link reports it
        // too. Comparing target strings alone cannot see this: the link matches
        // its seed exactly and still breaks every lifecycle run through it.
        // `Ok(None)` is the absent-target signal; `Err` is a read fault, which
        // is a different problem and is left to the comparison below.
        if live_link.is_some()
            && matches!(self.read_rc_content(path).await, Ok(None))
        {
            return RcSeedStatus::Dangling;
        }
        let Some(seed) = crate::seed_scripts::seed_body(path).or_else(|| {
            crate::rc::script_alias(path).and_then(|alias| crate::seed_scripts::seed_body(&alias))
        }) else {
            return RcSeedStatus::NoSeed;
        };
        let known: std::collections::HashSet<String> = crate::seed_scripts::seed_files()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        let expected_link = crate::seed_scripts::seed_link_target(path, seed, &known);

        // `expected_link` is the seed body verbatim — always an absolute
        // `/config/rc` path. `live_link` is whatever the real on-disk
        // symlink carries, which for a properly reseeded tree is
        // host-relative (`reseed_rc_files` writes relative targets so the
        // tree stays valid wherever it's mounted or copied). Canonicalize
        // both to the same absolute coordinate before comparing, or a
        // relative live symlink would never match its own seed.
        let live_absolute = live_link.map(|l| crate::seed_scripts::canonical_link_target(path, l));

        match (expected_link.as_deref(), live_absolute.as_deref()) {
            (Some(want), Some(got)) => {
                if want == got {
                    RcSeedStatus::InSync
                } else {
                    RcSeedStatus::Differs
                }
            }
            // Seed wants a symlink but live is a real file (or absent) — or
            // vice versa: a mismatched shape is a divergence, not a partial
            // match.
            (Some(_), None) | (None, Some(_)) => RcSeedStatus::Differs,
            (None, None) => match self.read_rc_content(path).await {
                Ok(Some(body)) if body == seed => RcSeedStatus::InSync,
                Ok(_) | Err(_) => RcSeedStatus::Differs,
            },
        }
    }

    /// Walk the `/config/rc` tree (`<type>/<verb>/[S]XX-name.ext`) and return all
    /// canonical script paths. A missing tree yields an empty list.
    async fn walk_rc_paths(&self) -> Result<Vec<String>, String> {
        let vfs = self.kernel().vfs();
        let mut out = Vec::new();
        for type_e in rc_readdir_tolerant(vfs, paths::RC_ROOT)
            .await?
            .into_iter()
            .filter(|e| e.kind.is_dir())
        {
            let type_dir = format!("{}/{}", paths::RC_ROOT, type_e.name);
            for verb_e in rc_readdir_tolerant(vfs, &type_dir)
                .await?
                .into_iter()
                .filter(|e| e.kind.is_dir())
            {
                let verb_dir = paths::rc_dir(&type_e.name, &verb_e.name);
                for file_e in rc_readdir_tolerant(vfs, &verb_dir)
                    .await?
                    .into_iter()
                    // Include symlinks: init.d-style composed scripts are links.
                    .filter(|e| e.kind.is_file() || e.kind.is_symlink())
                {
                    if file_e.name.ends_with(".kai") || file_e.name.ends_with(".md") {
                        out.push(paths::rc_script_path(&type_e.name, &verb_e.name, &file_e.name));
                    }
                }
            }
        }
        Ok(out)
    }

    async fn rc_show(&self, path: &str) -> KjResult {
        let entry = match parse_rc_entry(path) {
            Ok(entry) => entry,
            Err(e) => return KjResult::Err(format!("kj rc show: {e}")),
        };
        // Read straight from the kernel-owned backend. NotFound = absent script;
        // any other VfsError is a real backend failure (surfaced, not masked as
        // "not found").
        let content = match self.read_rc_content(path).await {
            Ok(Some(c)) => c,
            Ok(None) => return KjResult::Err(format!("kj rc show: '{path}' not found")),
            Err(e) => return KjResult::Err(format!("kj rc show: '{path}': {e}")),
        };

        // When `path` is a symlink, `content` above is the *followed target's*
        // body (read_all follows links). Surface the link relationship too.
        let symlink_target = self.rc_link_target(path).await;

        // Metadata is derived from the canonical path; provenance lives in
        // the kernel block, not here.
        let record = serde_json::json!({
            "path": path,
            "kind": entry.kind(),
            "rc_dir": entry.rc_dir(),
            "verb": entry.verb(),
            "sort_key": entry.sort_key(),
            "name": entry.name(),
            "extension": entry.extension(),
            "symlink": symlink_target,
            "content_length": content.len(),
            "content": content,
        });

        // A symlink gets an explicit `→ target` header line; the fenced content
        // below is what the link resolves to.
        let link_line = match &symlink_target {
            Some(t) => format!("symlink:    → {t}\n"),
            None => String::new(),
        };
        // A hook body has no sort key; the line is omitted rather than
        // printed empty.
        let sort_line = match entry.sort_key() {
            Some(k) => format!("sort_key:   {k}\n"),
            None => String::new(),
        };
        // Fence content with the extension so .md renders as markdown and
        // .kai displays as a shell-ish block in surfaces that highlight it.
        let out = format!(
            "path:       {}\nkind:       {}\ndir:        {}\nverb:       {}\n{}name:       {}\nextension:  {}\n{}length:     {} bytes\n\n```{}\n{}\n```\n",
            path,
            entry.kind(),
            entry.rc_dir(),
            entry.verb(),
            sort_line,
            entry.name(),
            entry.extension(),
            link_line,
            content.len(),
            entry.extension(),
            content,
        );
        KjResult::ok_typed_with_data(out, ContentType::Markdown, record)
    }

    async fn rc_plan(&self, name: &str, verb: Option<&str>, dir_only: bool) -> KjResult {
        match crate::rc::plan::build_plan(self, name, verb, dir_only).await {
            Ok(plan) => KjResult::ok_with_data(plan.render_text(), plan.to_json()),
            Err(e) => KjResult::Err(format!("kj rc plan: {e}")),
        }
    }

    async fn rc_rm(&self, path: &str) -> KjResult {
        use crate::vfs::VfsOps;

        // `rm` removes only what `add` installs: an rc script or its Markdown
        // data, never another `/config` file or a host-only grant.
        if let Err(e) = parse_rc_path(path) {
            return KjResult::Err(format!("kj rc rm: {e}"));
        }
        if !self.rc_exists(path).await {
            return KjResult::Err(format!("kj rc rm: '{path}' not found"));
        }
        // Delete the file straight through the VFS (no cache mirror).
        if let Err(e) = self.kernel().vfs().unlink(std::path::Path::new(path)).await {
            return KjResult::Err(format!("kj rc rm: unlink '{path}': {e}"));
        }
        KjResult::ok(format!("removed rc script '{path}'"))
    }
}

/// Read a directory's entries, treating "the tree isn't mounted" or "the
/// directory doesn't exist" as an empty listing rather than an error — an rc
/// tree that hasn't been seeded yet is a valid state, not a fault.
async fn rc_readdir_tolerant(
    vfs: &crate::vfs::MountTable,
    dir: &str,
) -> Result<Vec<crate::vfs::DirEntry>, String> {
    use crate::vfs::{VfsError, VfsOps};
    match vfs.readdir(std::path::Path::new(dir)).await {
        Ok(e) => Ok(e),
        Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => Ok(Vec::new()),
        Err(e) => Err(format!("readdir {dir}: {e}")),
    }
}

/// The rc directories under `/config/rc`: the directory names one level
/// below `RC_ROOT`, sorted. `lib` holds shared scripts linked into other
/// directories; no character runs it, so it is excluded here.
pub async fn known_rc_dirs(vfs: &crate::vfs::MountTable) -> Result<Vec<String>, String> {
    let mut dirs: Vec<String> = rc_readdir_tolerant(vfs, paths::RC_ROOT)
        .await?
        .into_iter()
        .filter(|e| e.kind.is_dir())
        .map(|e| e.name)
        .filter(|name| name != "lib")
        .collect();
    dirs.sort();
    Ok(dirs)
}

// Verb class: kj/effect.rs
impl Classify for RcArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for RcCommand {
    fn effect(&self) -> Effect {
        match self {
            RcCommand::List { .. } | RcCommand::Plan { .. } | RcCommand::Show { .. } => Effect::Read,
            RcCommand::Add { .. } | RcCommand::Rm { .. } | RcCommand::Skip { .. } => Effect::Write,
        }
    }
}

impl super::KjDispatcher {
    fn rc_skip(&self, reason: Option<&str>, caller: &KjCaller) -> KjResult {
        if caller.inv.rc_depth == 0 {
            return KjResult::Err("kj rc skip: only valid inside an rc lifecycle script".to_string());
        }
        let Some(ctx) = caller.inv.context_id else {
            return KjResult::Err("kj rc skip: caller has no context".to_string());
        };
        let reason = reason.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        self.kernel().rc_settlements().mark_active_skip(ctx, reason.clone());
        match reason {
            Some(r) => KjResult::ok(format!("skipped: {r}")),
            None => KjResult::ok("skipped"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `musician/chairs/` is data a create script reads, not a lifecycle
    /// directory: `kj rc list` does not list its files, and the seed set
    /// still carries them for reseed.
    #[tokio::test]
    async fn rc_list_skips_the_chairs_directory_that_the_seed_set_carries() {
        use crate::kj::test_helpers::*;
        let d = test_dispatcher_rc().await;
        let listed = d.dispatch(&["rc", "list", "--dir", "musician"].map(String::from), &test_caller()).await;
        assert!(listed.is_ok(), "{}", listed.message());
        assert!(listed.message().contains("/config/rc/musician/create/S05-chair.kai"), "{}", listed.message());
        assert!(!listed.message().contains("/chairs/"), "{}", listed.message());
        let seeds: Vec<String> = crate::seed_scripts::seed_files().into_iter().map(|(p, _)| p).collect();
        for chair in ["bass", "drums"] {
            assert!(seeds.contains(&format!("/config/rc/musician/chairs/{chair}.md")), "{chair} ships as a seed");
        }
    }

    #[tokio::test]
    async fn markdown_data_is_distinct_from_executable_scripts() {
        use crate::kj::test_helpers::*;
        let d = test_dispatcher_rc().await;
        let caller = test_caller();
        let path = "/config/rc/actor/create/S00-stance.md";
        let shown = d.dispatch(&["rc", "show", path].map(String::from), &caller).await;
        assert!(shown.is_ok(), "{}", shown.message());
        assert!(shown.message().contains("kind:       data"));
        let listed = d.dispatch(&["rc", "list", "--dir", "actor"].map(String::from), &caller).await;
        assert!(listed.is_ok(), "{}", listed.message());
        assert!(listed.message().contains(&format!("{path} [in-sync] [data]")));
        assert!(matches!(parse_rc_entry(path).unwrap(), RcEntry::Data(_)));
        assert!(!crate::rc::is_rc_script_filename("S00-stance.md"));
        assert!(crate::rc::is_rc_script_filename("S00-stance.kai"));
    }

    /// `lib/recipes/` holds scripts a player runs on demand, not lifecycle
    /// verbs: `kj rc list` shows no `recipes` bucket, with or without
    /// `--dir lib`, and the recipe is no rc path.
    #[tokio::test]
    async fn rc_list_does_not_treat_recipes_as_lifecycle_verbs() {
        use crate::kj::test_helpers::*;
        let recipe = "/config/rc/lib/recipes/pair.kai";
        assert!(crate::seed_scripts::seed_body(recipe).is_some(), "the pair recipe ships");
        let d = test_dispatcher_rc().await;
        let caller = test_caller();
        for args in [&["rc", "list"][..], &["rc", "list", "--dir", "lib"][..]] {
            let argv: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let listed = d.dispatch(&argv, &caller).await;
            assert!(listed.is_ok(), "{args:?}: {}", listed.message());
            assert!(!listed.message().contains("recipes"), "{args:?}: {}", listed.message());
        }
        assert!(parse_rc_entry(recipe).is_err());
        let dirs = known_rc_dirs(d.kernel().vfs()).await.unwrap();
        assert!(!dirs.iter().any(|d| d == "lib" || d == "recipes"), "{dirs:?}");
    }

    #[test]
    fn path_valid_canonical_forms() {
        for (path, expected_type, expected_verb, expected_ext) in [
            ("/config/rc/planner/create/S00-prompt.md", "planner", "create", "md"),
            ("/config/rc/actor/fork/S05-record.kai", "actor", "fork", "kai"),
            ("/config/rc/test_v2/attach/S100-many.md", "test_v2", "attach", "md"),
            ("/config/rc/long-name-here/drift/S0-noop.kai", "long-name-here", "drift", "kai"),
        ] {
            let parts = parse_rc_path(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(parts.rc_dir, expected_type, "dir for {path}");
            assert_eq!(parts.verb, expected_verb, "verb for {path}");
            assert_eq!(parts.extension, expected_ext, "ext for {path}");
        }
    }

    #[test]
    fn path_rejects_uppercase() {
        assert!(parse_rc_path("/config/rc/Planner/create/S00-foo.md").is_err());
        assert!(parse_rc_path("/config/rc/planner/create/S00-Foo.md").is_err());
    }

    #[test]
    fn path_rejects_unknown_verb() {
        assert!(parse_rc_path("/config/rc/planner/spawn/S00-foo.md").is_err());
        assert!(parse_rc_path("/config/rc/planner/destroy/S00-foo.kai").is_err());
    }

    #[test]
    fn path_rejects_unknown_extension() {
        assert!(parse_rc_path("/config/rc/planner/create/S00-foo.sh").is_err());
        assert!(parse_rc_path("/config/rc/planner/create/S00-foo.txt").is_err());
    }

    #[test]
    fn path_requires_digits_not_the_s_prefix() {
        assert!(parse_rc_path("/config/rc/planner/create/00-foo.md").is_ok());
        assert!(parse_rc_path("/config/rc/planner/create/foo.md").is_err());
    }

    #[test]
    fn path_rejects_wrong_root() {
        assert!(parse_rc_path("/rc/planner/create/S00-foo.md").is_err());
        assert!(parse_rc_path("/config/init/planner/create/S00-foo.md").is_err());
    }

    #[test]
    fn attach_and_drift_install_paths_validate() {
        // Reserved-verb scripts validate now; lifecycle dispatch will
        // no-op them until those hooks land.
        assert!(parse_rc_path("/config/rc/test/attach/S00-foo.md").is_ok());
        assert!(parse_rc_path("/config/rc/test/drift/S00-foo.kai").is_ok());
    }

    /// The path validator and the firing gate share one verb list
    /// (`lifecycle::RC_VERBS`). Every canonical verb MUST parse — a verb the
    /// scheduler fires but `parse_rc_path` rejects is a migration trap (the
    /// rotate regression: an rc verb refused a path the beat scheduler runs).
    /// This fails the moment a verb is added to one source but not the other.
    #[test]
    fn every_canonical_verb_parses() {
        for verb in crate::rc::RC_VERBS {
            let path = format!("/config/rc/musician/{verb}/S10-x.kai");
            let parts = parse_rc_path(&path)
                .unwrap_or_else(|e| panic!("canonical verb {verb} must parse ({path}): {e}"));
            assert_eq!(&parts.verb, verb, "round-trip verb for {path}");
        }
    }

    /// The page-turn verb specifically — the one that regressed. `kj rc
    /// reset`/`edit` on the shipped rotate script must validate.
    #[test]
    fn rotate_path_validates() {
        assert!(parse_rc_path("/config/rc/musician/rotate/S10-rotate.kai").is_ok());
    }

    /// `kj rc show <path>` round-trips content from an earlier `kj rc add`
    /// and surfaces the metadata fields (path, type, verb, ext, timeout).
    #[tokio::test]
    async fn rc_show_round_trips_content_and_metadata() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        let added = d.dispatch(
            &[
                s("rc"),
                s("add"),
                s("/config/rc/showtest/create/S00-hello.kai"),
                s("--content"),
                s("echo hi"),
            ],
            &c,
        )
        .await;
        assert!(added.message().contains("(dir=showtest, verb=create"), "{}", added.message());

        let result = d
            .dispatch(
                &[
                    s("rc"),
                    s("show"),
                    s("/config/rc/showtest/create/S00-hello.kai"),
                ],
                &c,
            )
            .await;
        match result {
            KjResult::Ok {
                message,
                data: Some(v),
                ..
            } => {
                let obj = v.as_object().expect("show emits an object");
                assert_eq!(obj["rc_dir"].as_str(), Some("showtest"));
                assert_eq!(obj["verb"].as_str(), Some("create"));
                assert_eq!(obj["sort_key"].as_str(), Some("S00"));
                assert_eq!(obj["name"].as_str(), Some("hello"));
                assert_eq!(obj["extension"].as_str(), Some("kai"));
                assert_eq!(obj["content"].as_str(), Some("echo hi"));
                assert!(message.contains("echo hi"), "fenced content in message: {message}");
                assert!(message.contains("```kai"), "extension-tagged fence: {message}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// `kj rc show <unknown>` is an error, not a silent empty result.
    #[tokio::test]
    async fn rc_show_missing_path_errors() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        let result = d
            .dispatch(
                &[s("rc"), s("show"), s("/config/rc/none/create/S00-noop.kai")],
                &c,
            )
            .await;
        match result {
            KjResult::Err(msg) => assert!(msg.contains("not found"), "msg: {msg}"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    /// A kaish `cat`/file-tool read after `kj rc add` sees the new body, not
    /// the copy cached before it.
    ///
    /// **This does not pin the invalidation hook, and measurement is why.**
    /// Dropping `RcCommand::Add` from the dispatcher's `write_path` match
    /// leaves this test passing: `/config/rc` is host files now, so the shadow
    /// self-heals from the file's changed stat. The hook is belt-and-braces
    /// on this path. `rc_rm_invalidates_the_file_cache_shadow` below is the
    /// one that fails when its arm is dropped, because a removed file has no
    /// stat left to disagree with the shadow.
    #[tokio::test]
    async fn an_rc_add_is_visible_to_a_later_kaish_read() {
        use crate::block_store::SharedBlockStore;
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;
        use kaijutsu_types::{BlockId, ContextId};

        fn block_content(blocks: &SharedBlockStore, ctx: ContextId, block: &BlockId) -> String {
            blocks
                .block_snapshots(ctx)
                .unwrap()
                .into_iter()
                .find(|s| s.id == *block)
                .expect("shadow block present")
                .content
        }

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let path = "/config/rc/cachetest/create/S00-foo.kai";

        // The kernel's own file cache, over the dispatcher's store + kernel VFS.
        let cache = d.kernel().file_cache().clone();

        // Create the script, then read it through the cache to populate a shadow.
        d.dispatch(&[s("rc"), s("add"), s(path), s("--content"), s("echo old")], &c)
            .await;
        let (sctx, sblock) = cache.try_get_or_load(path).await.unwrap();
        assert_eq!(block_content(d.block_store(), sctx, &sblock), "echo old");

        // Remove the file BEHIND kj, straight through the VFS, so no
        // invalidation runs and the stale shadow is still there when `add`
        // writes over the path.
        {
            use crate::vfs::VfsOps;
            d.kernel()
                .vfs()
                .unlink(std::path::Path::new(path))
                .await
                .expect("unlink behind kj");
        }

        let result = d
            .dispatch(&[s("rc"), s("add"), s(path), s("--content"), s("echo new")], &c)
            .await;
        assert!(matches!(result, KjResult::Ok { .. }), "add failed: {result:?}");

        // The next cache read must reflect the write, by whichever route.
        let (sctx2, sblock2) = cache.try_get_or_load(path).await.unwrap();
        assert_eq!(
            block_content(d.block_store(), sctx2, &sblock2),
            "echo new",
            "a kaish read sees the rc write"
        );
    }

    /// The other surviving write verb, isolated the same way: `kj rc rm`
    /// must drop the shadow too, or a kaish `cat` keeps serving the body of
    /// a script that is gone — the worst version of this staleness, because
    /// the file it describes no longer exists to contradict it.
    ///
    /// Falsified by dropping `RcCommand::Rm` from the dispatcher's
    /// `write_path` match: the reload then still resolves and the shadow
    /// still reads "echo old". Reverted afterward.
    #[tokio::test]
    async fn rc_rm_invalidates_the_file_cache_shadow() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let path = "/config/rc/cachetest/create/S01-gone.kai";
        let cache = d.kernel().file_cache().clone();

        d.dispatch(&[s("rc"), s("add"), s(path), s("--content"), s("echo old")], &c)
            .await;
        cache.try_get_or_load(path).await.expect("shadow populated");

        let removed = d.dispatch(&[s("rc"), s("rm"), s(path)], &c).await;
        assert!(matches!(removed, KjResult::Ok { .. }), "rm failed: {removed:?}");

        assert!(
            cache.try_get_or_load(path).await.is_err(),
            "a removed rc script must not keep resolving through a stale shadow"
        );
    }

    /// `kj rc add` and `kj rc rm` write only canonical rc script paths: never
    /// another `/config` tree, a stray file in an rc directory, or a
    /// host-only grant file at any depth or case. They are the sanctioned
    /// route past a character's read-only `/config`, so the path rule is
    /// their whole fence.
    ///
    /// Falsified by dropping the `parse_rc_path` check from `rc_rm`.
    #[tokio::test]
    async fn rc_add_and_rm_touch_only_rc_script_paths() {
        use crate::kj::test_helpers::*;
        use crate::vfs::VfsOps;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let held = [
            "/config/kernel/gate.toml",
            "/config/rc/kohai/held.txt",
            "/config/rc/kohai/authority.toml",
            "/config/rc/kohai/config-writes.toml",
        ];
        for path in held {
            d.kernel().vfs().write_all(std::path::Path::new(path), b"held").await.unwrap();
        }
        let refused = held.iter().map(|p| p.to_string()).chain([
            "/config/rc/kohai/create/config-writes.toml".to_string(),
            "/config/rc/kohai/create/CONFIG-WRITES.TOML".to_string(),
            "/config/rc/kohai/create/Authority.toml".to_string(),
            "/config/rc/kohai/create/../../kohai/config-writes.toml".to_string(),
            "/config/rc/kohai/create/../S01-up.kai".to_string(),
        ]);
        for path in refused {
            let rm = d.dispatch(&[s("rc"), s("rm"), path.clone()], &c).await;
            assert!(!rm.is_ok() && rm.message().contains("invalid rc path"), "rm {path}: {rm:?}");
            let add = d.dispatch(&[s("rc"), s("add"), path.clone(), s("--content"), s("echo no")], &c).await;
            assert!(!add.is_ok() && add.message().contains("invalid rc path"), "add {path}: {add:?}");
        }
        for path in held {
            assert_eq!(d.kernel().vfs().read_all(std::path::Path::new(path)).await.unwrap(), b"held", "{path} kept");
        }
    }

    /// `kj rc rm` on a path held by an editor session removes the host file but
    /// fails loudly naming the session when cache invalidation fails.
    #[tokio::test]
    async fn rc_rm_on_a_path_an_editor_session_holds_reports_the_stale_cache() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let held = "/config/rc/cachetest/create/S01-held.kai";
        let other = "/config/rc/cachetest/create/S02-other.kai";
        let hidden = "/config/rc/cachetest/create/S03-hidden.kai";
        for path in [held, other, hidden] {
            d.dispatch(&[s("rc"), s("add"), s(path), s("--content"), s("echo old")], &c).await;
        }

        // Held as the session's current file.
        let (id, _) = d.kernel().editor_open(held).await.unwrap();
        let refused = d.dispatch(&[s("rc"), s("rm"), s(held)], &c).await;
        let KjResult::Err(message) = refused else { panic!("a stale cache is not a clean success: {refused:?}") };
        assert!(message.contains("removed rc script"), "the file was removed: {message}");
        assert!(message.contains("not refreshed"), "{message}");
        assert!(message.contains(&format!("editor session {}", id.as_u64())), "names the session: {message}");
        assert!(message.contains("kj vi quit"), "says how to release it: {message}");
        assert!(!d.rc_exists(held).await, "the host file is gone");
        assert!(d.kernel().editor_state(id).is_ok(), "the session survives");
        d.kernel().editor_close(id, c.inv.actor_id).await.unwrap();

        // Held as a hidden file of an argument list: the session shows `other`.
        let (id, _) = d.kernel().editor_open_list(&[other.to_string(), hidden.to_string()], None).await.unwrap();
        d.kernel().editor_keys(id, ":n<CR>", c.inv.actor_id).await.unwrap();
        d.kernel().editor_keys(id, ":N<CR>", c.inv.actor_id).await.unwrap();
        d.kernel().editor_keys(id, ":n<CR>", c.inv.actor_id).await.unwrap();
        assert_eq!(d.kernel().editor_state(id).unwrap().path, hidden);
        let refused = d.dispatch(&[s("rc"), s("rm"), s(other)], &c).await;
        let KjResult::Err(message) = refused else { panic!("a hidden file also refuses: {refused:?}") };
        assert!(message.contains(&format!("editor session {}", id.as_u64())), "{message}");
        assert!(message.contains("hidden file"), "{message}");
    }

    /// `kj rc list` emits full absolute paths as iteration handles so
    /// `for s in $(kj rc list); do kj rc rm $s; done` works.
    #[tokio::test]
    async fn rc_list_emits_path_array() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        // Install two scripts via the dispatcher (round-trip through
        // `kj rc add` keeps the test honest about real path validation).
        d.dispatch(
            &[
                s("rc"),
                s("add"),
                s("/config/rc/test/create/S00-noop.kai"),
                s("--content"),
                s("true"),
            ],
            &c,
        )
        .await;
        d.dispatch(
            &[
                s("rc"),
                s("add"),
                s("/config/rc/test/create/S01-second.kai"),
                s("--content"),
                s("true"),
            ],
            &c,
        )
        .await;

        let result = d.dispatch(&[s("rc"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let paths: Vec<&str> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                assert!(
                    paths.contains(&"/config/rc/test/create/S00-noop.kai"),
                    "missing S00 in: {paths:?}"
                );
                assert!(
                    paths.contains(&"/config/rc/test/create/S01-second.kai"),
                    "missing S01 in: {paths:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// A composed (symlinked) rc script shows up in `kj rc list` with a
    /// `→ target` annotation, and `kj rc show` reports the link target plus the
    /// *followed* content. The link is created via `ln -s`-equivalent
    /// (`vfs().symlink`) — there is no `kj rc link`; the general VFS op is the
    /// surface.
    #[tokio::test]
    async fn rc_list_and_show_surface_symlinks() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;
        use crate::vfs::VfsOps;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        // The shared canonical body under a `lib` type.
        d.dispatch(
            &[
                s("rc"),
                s("add"),
                s("/config/rc/lib/create/S00-binding.kai"),
                s("--content"),
                s("kj binding allow drive"),
            ],
            &c,
        )
        .await;
        // Compose it into `kohai` by symlink (the init.d move). A real host
        // symlink target, same shape `reseed_rc_files` writes.
        d.kernel()
            .vfs()
            .symlink(
                std::path::Path::new("/config/rc/composed/create/S10-binding.kai"),
                std::path::Path::new("../../lib/create/S00-binding.kai"),
            )
            .await
            .expect("create rc symlink");

        // list: the link path appears in data (stable resolver key) and the
        // human message carries the `→ target` annotation.
        let listed = d.dispatch(&[s("rc"), s("list")], &c).await;
        match listed {
            KjResult::Ok { data: Some(v), message, .. } => {
                let paths: Vec<&str> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                assert!(
                    paths.contains(&"/config/rc/composed/create/S10-binding.kai"),
                    "symlink missing from list data: {paths:?}"
                );
                assert!(
                    message.contains(
                        "/config/rc/composed/create/S10-binding.kai → ../../lib/create/S00-binding.kai"
                    ),
                    "list message lacks arrow annotation: {message}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }

        // show: reports the link target and the followed content.
        let shown = d
            .dispatch(
                &[s("rc"), s("show"), s("/config/rc/composed/create/S10-binding.kai")],
                &c,
            )
            .await;
        match shown {
            KjResult::Ok { data: Some(v), .. } => {
                let obj = v.as_object().expect("object");
                assert_eq!(
                    obj["symlink"].as_str(),
                    Some("../../lib/create/S00-binding.kai"),
                    "show should report link target"
                );
                assert_eq!(
                    obj["content"].as_str(),
                    Some("kj binding allow drive"),
                    "show should follow the link to target content"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    // ── New: rc list seed-staleness indicator ──────────────────────────

    /// An untouched, freshly-seeded literal-content script (the coder stance)
    /// is marked in-sync — no divergence from its embedded default.
    #[tokio::test]
    async fn rc_list_marks_seeded_script_in_sync() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        let result = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("actor"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { message, .. } => assert!(
                message.contains("/config/rc/actor/create/S00-stance.kai [in-sync]"),
                "expected in-sync marker: {message}"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// Editing a seeded script's body away from its embedded default flips
    /// its `kj rc list` marker to "differs from seed" — an indicator only;
    /// nothing auto-restores it. This is the report `kj rc list` earns its
    /// keep with: the filesystem cannot tell you a file has drifted from the
    /// seed it shipped as.
    ///
    /// The edit is a plain file write, because that is how a player edits an
    /// rc script now — the editor, the file tools, or host `vim`.
    #[tokio::test]
    async fn rc_list_marks_edited_seeded_script_as_differs() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        d.write_rc_file("/config/rc/actor/create/S00-stance.kai", "# user override")
            .await
            .expect("writing an rc script is an ordinary file write");

        let result = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("actor"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { message, .. } => assert!(
                message.contains("/config/rc/actor/create/S00-stance.kai [differs from seed]"),
                "expected differs marker: {message}"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// A hook body under `/config/rc/lib/hooks` appears in `kj rc list`
    /// compared against its seed (even without a lifecycle verb/sort key).
    #[tokio::test]
    async fn rc_list_reports_a_hook_body_against_its_seed() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let path = "/config/rc/lib/hooks/shell-guard.kai";

        let listed = |result: KjResult| match result {
            KjResult::Ok { message, .. } => message,
            other => panic!("expected Ok, got {other:?}"),
        };

        let message = listed(d.dispatch(&[s("rc"), s("list")], &c).await);
        assert!(
            message.contains(&format!("{path} [in-sync]")),
            "an unfiltered listing includes the hook body: {message}"
        );

        d.write_rc_file(path, "# a hook body from an older build")
            .await
            .expect("a hook body is an ordinary rc file write");

        let message = listed(
            d.dispatch(
                &[s("rc"), s("list"), s("--dir"), s("lib"), s("--verb"), s("hooks")],
                &c,
            )
            .await,
        );
        assert!(
            message.contains(&format!("{path} [differs from seed]")),
            "a stale hook body is reported as differing: {message}"
        );
        assert!(
            !message.contains("/config/rc/actor/"),
            "the lib/hooks filter excludes lifecycle scripts: {message}"
        );
    }

    /// `kj rc show` reads a hook body too, with the metadata its path
    /// carries: the `lib` bucket, the `hooks` slot, and the name.
    #[tokio::test]
    async fn rc_show_reads_a_hook_body() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let path = "/config/rc/lib/hooks/shell-guard.kai";

        match d.dispatch(&[s("rc"), s("show"), s(path)], &c).await {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["path"], path);
                assert_eq!(v["rc_dir"], "lib");
                assert_eq!(v["verb"], "hooks");
                assert_eq!(v["name"], "shell-guard");
                assert_eq!(v["extension"], "kai");
                assert!(v["sort_key"].is_null(), "a hook body has no sort key: {v}");
                assert!(
                    v["content"].as_str().is_some_and(|c| !c.is_empty()),
                    "the body is the seed's content: {v}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// A live-only script with no embedded seed (a user-authored rc directory)
    /// is marked "no seed" — neither in-sync nor differing, since there's
    /// nothing to compare it against.
    #[tokio::test]
    async fn rc_list_marks_user_only_script_as_no_seed() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        d.dispatch(
            &[
                s("rc"),
                s("add"),
                s("/config/rc/mine/create/S00-custom.kai"),
                s("--content"),
                s("true"),
            ],
            &c,
        )
        .await;

        let result = d
            .dispatch(&[s("rc"), s("list"), s("--dir"), s("mine")], &c)
            .await;
        match result {
            KjResult::Ok { message, .. } => assert!(
                message.contains("/config/rc/mine/create/S00-custom.kai [no seed]"),
                "expected no-seed marker: {message}"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// An untouched seed *symlink* (the init.d-style composed cache script)
    /// is in-sync too — the comparison follows the link-target-vs-seed-body
    /// rule, not a literal-content diff.
    #[tokio::test]
    async fn rc_list_marks_seed_symlink_in_sync() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        let result = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("actor"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { message, .. } => assert!(
                message.contains(
                    "/config/rc/actor/create/S20-cache.kai → ../../lib/create/S20-cache.kai [in-sync]"
                ),
                "expected in-sync symlink marker: {message}"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// Replacing a seeded symlink with a literal file at the same path is a
    /// shape mismatch against the seed (which expects a link there) — marked
    /// "differs from seed", and it no longer carries the `→ target`
    /// annotation since it's a real file now.
    #[tokio::test]
    async fn rc_list_marks_symlink_replaced_by_real_file_as_differs() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        // Remove the seeded symlink itself, matching this test's scenario
        // (`kj rc rm` unlinks the link, not its target — see
        // `unlink_removes_the_link_not_its_target` in `vfs/backends/local.rs`).
        let removed = d
            .dispatch(
                &[s("rc"), s("rm"), s("/config/rc/actor/create/S20-cache.kai")],
                &c,
            )
            .await;
        assert!(
            removed.is_ok(),
            "removing the composed link is this test's premise: {}",
            removed.message()
        );
        d.dispatch(
            &[
                s("rc"),
                s("add"),
                s("/config/rc/actor/create/S20-cache.kai"),
                s("--content"),
                s("# diverged, no longer a link"),
            ],
            &c,
        )
        .await;

        let result = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("actor"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { message, .. } => {
                assert!(
                    message.contains("/config/rc/actor/create/S20-cache.kai [differs from seed]"),
                    "expected differs marker: {message}"
                );
                assert!(
                    !message.contains("/config/rc/actor/create/S20-cache.kai →"),
                    "should no longer show a symlink annotation: {message}"
                );
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// A seed that ships in this binary with nothing live at its path is
    /// reported as "not installed" rather than being silently absent from the
    /// listing. This is the state a kernel lands in whenever a script is added
    /// to the embedded set after that kernel was first seeded: the namespace
    /// seeds only when it is entirely empty, so the new path never arrives on
    /// its own, and a listing that walks live paths has no entry to show. `rm`
    /// is the reachable way to produce the same state in a test.
    #[tokio::test]
    async fn rc_list_marks_a_seed_with_nothing_live_as_not_installed() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let path = "/config/rc/actor/create/S00-stance.kai";

        d.dispatch(&[s("rc"), s("rm"), s(path)], &c).await;

        let result = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("actor"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { message, data: Some(v), .. } => {
                assert!(
                    message.contains(&format!("{path} [not installed]")),
                    "a seed with nothing live must be reported, not omitted: {message}"
                );
                // `data` stays the live-path array: it is the resolver key list
                // for `kj rc show`/`rm`, and a not-installed path resolves to
                // nothing — its path comes from the listing text.
                let paths: Vec<&str> = v
                    .as_array()
                    .expect("data stays an array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                assert!(
                    !paths.contains(&path),
                    "data must not offer a path with nothing live at it: {paths:?}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// Removing the target of a seed symlink leaves every link to it dangling.
    /// The link still matches its seed byte for byte, so a status that compares
    /// target strings reports it healthy; the marker resolves the link instead
    /// and says "dangling". This is the more urgent fact than any seed
    /// comparison — the lifecycle loader treats an unreadable entry as fatal,
    /// so one dangling link fails every run that reads it.
    #[tokio::test]
    async fn rc_list_reports_a_dangling_seed_symlink_as_dangling() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let target = "/config/rc/lib/create/S20-cache.kai";
        let link = "/config/rc/actor/create/S20-cache.kai";
        // The listing shows the real on-disk symlink target, which
        // `reseed_rc_files` writes host-relative — not the absolute
        // `target` path above (used below for the `rc rm` VFS call).
        let target_display = "../../lib/create/S20-cache.kai";

        // Precondition: the link is a real seed symlink onto the shared target.
        let before = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("actor"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match before {
            KjResult::Ok { message, .. } => assert!(
                message.contains(&format!("{link} → {target_display} [in-sync]")),
                "expected a healthy seed symlink first: {message}"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }

        d.dispatch(&[s("rc"), s("rm"), s(target)], &c).await;

        // The link now points at nothing. Reading through it fails...
        let show = d.dispatch(&[s("rc"), s("show"), s(link)], &c).await;
        assert!(
            matches!(show, KjResult::Err(_)),
            "reading through a dangling link must fail, got {show:?}"
        );

        // ...and the listing says so instead of calling it healthy.
        let after = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("actor"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match after {
            KjResult::Ok { message, .. } => assert!(
                message.contains(&format!("{link} → {target_display} [dangling — target missing]")),
                "a link resolving to nothing must not read in-sync: {message}"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// A dangling link that has no embedded seed at all still reports
    /// "dangling", not "no seed": the broken target is what fails the
    /// lifecycle, and it is the fact worth surfacing either way.
    #[tokio::test]
    async fn rc_list_reports_a_dangling_unseeded_symlink_as_dangling() {
        use crate::kj::test_helpers::*;
        use crate::kj::KjResult;

        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        // A fresh, unshipped rc directory — `kohai`/`musician`/etc. all ship
        // real seeded files under `create/` that would collide with this
        // test's "user-authored, no seed" setup.
        let target = "/config/rc/tmpuser/create/S05-chair.md";
        let link = "/config/rc/tmpuser/create/S00-stance.md";

        // Point a user-authored link at another user-authored path, then
        // remove the target out from under it.
        d.dispatch(&[s("rc"), s("add"), s(target), s("--content"), s("# chair")], &c)
            .await;
        d.dispatch(&[s("rc"), s("rm"), s(link)], &c).await;
        use crate::vfs::VfsOps;
        // A real host symlink target, same shape `reseed_rc_files` writes —
        // `link` and `target` share a directory, so the relative form is
        // just the bare filename.
        let made = d
            .kernel()
            .vfs()
            .symlink(std::path::Path::new(link), std::path::Path::new("S05-chair.md"))
            .await;
        assert!(made.is_ok(), "symlink setup failed: {made:?}");
        d.dispatch(&[s("rc"), s("rm"), s(target)], &c).await;

        let result = d
            .dispatch(
                &[s("rc"), s("list"), s("--dir"), s("tmpuser"), s("--verb"), s("create")],
                &c,
            )
            .await;
        match result {
            KjResult::Ok { message, .. } => assert!(
                message.contains(&format!("{link} → S05-chair.md [dangling — target missing]")),
                "an unseeded dangling link must report dangling, not no-seed: {message}"
            ),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    // ── known_rc_dirs ─────────────────────────────────────────────

    /// A kernel with `/config/rc` mounted over a tempdir holding `kohai/`
    /// and `mcp/` subdirectories — no full seed, just the two directories
    /// the listing reads.
    async fn kernel_with_two_rc_dirs() -> (crate::kernel::Kernel, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tmpdir");
        std::fs::create_dir_all(dir.path().join("kohai/create")).expect("kohai dir");
        std::fs::create_dir_all(dir.path().join("mcp/create")).expect("mcp dir");
        let kernel = crate::kernel::Kernel::new_ephemeral("test").await;
        kernel.mount(paths::RC_ROOT, crate::vfs::LocalBackend::new(dir.path())).await;
        (kernel, dir)
    }

    #[tokio::test]
    async fn known_rc_dirs_lists_the_rc_directories() {
        let (kernel, _dir) = kernel_with_two_rc_dirs().await;
        let dirs = known_rc_dirs(kernel.vfs()).await.expect("readdir ok");
        assert_eq!(dirs, vec!["kohai".to_string(), "mcp".to_string()]);
    }

    // ── kj rc plan ────────────────────────────────────────────────

    #[tokio::test]
    async fn rc_plan_orders_scripts_and_reports_symlink_and_source_delegations() {
        use crate::kj::readonly::is_read_only_kj;
        use crate::kj::test_helpers::*;

        let plan_cmd = kaish_kernel::ast::plan::plan_program("kj rc plan gemini create")
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .plan
            .commands
            .remove(0);
        assert!(is_read_only_kj(&plan_cmd), "kj rc plan must classify as Effect::Read");
        assert!(matches!(
            crate::kj::effect::classify(&["rc", "plan", "gemini"].map(String::from)),
            Ok(Effect::Read)
        ));

        let d = test_dispatcher_rc().await;
        let caller = test_caller();
        let help = d.dispatch(&["rc", "plan", "--help"].map(String::from), &caller).await;
        assert!(help.is_ok(), "{}", help.message());
        assert!(help.message().contains("Usage: plan"), "{}", help.message());
        assert!(help.message().contains("--dir"), "{}", help.message());
        let res = d.dispatch(&["rc", "plan", "gemini", "create"].map(String::from), &caller).await;
        assert!(res.is_ok(), "{}", res.message());

        let data = match &res {
            KjResult::Ok { data: Some(v), .. } => v,
            other => panic!("expected Ok with JSON data, got {other:?}"),
        };
        for phrase in ["best-effort", "one lexical hop", "candidates", "nested sources"] {
            assert!(help.message().contains(phrase), "{}", help.message());
            assert!(res.message().contains(phrase), "{}", res.message());
            assert!(data["notes"].to_string().contains(phrase));
        }
        assert_eq!(data["rc_dir"], "gemini");
        assert_eq!(data["session_placement"], "client");
        let verbs = data["verbs"].as_array().expect("verbs array");
        assert_eq!(verbs.len(), 1);
        assert_eq!(verbs[0]["verb"], "create");

        let scripts = verbs[0]["scripts"].as_array().expect("scripts array");
        let paths: Vec<&str> = scripts.iter().map(|s| s["path"].as_str().unwrap()).collect();
        // Exact lexical order, and .md data files are excluded.
        assert_eq!(paths[0], "/config/rc/gemini/create/S00-stance.kai");
        assert_eq!(paths[1], "/config/rc/gemini/create/S05-env.kai");
        assert_eq!(paths[2], "/config/rc/gemini/create/S10-binding.kai");
        assert_eq!(paths[3], "/config/rc/gemini/create/S11-person-input.kai");
        assert!(paths.iter().all(|p| p.ends_with(".kai")), "non-.kai data must not appear: {paths:?}");
        assert!(!res.message().contains("S00-stance.md"));

        // S11-person-input.kai conditionally sources /config/rc/lib/create/S11-person-input.kai.
        let s11 = &scripts[3];
        let s11_del = s11["delegations"].as_array().unwrap();
        assert!(
            s11_del.iter().any(|d| {
                d["kind"] == "source"
                    && d["path"] == "/config/rc/lib/create/S11-person-input.kai"
                    && d["conditional"] == true
                    && d["shared"] == true
                    && d["status"] == "ok"
            }),
            "expected conditional shared source on S11-person-input.kai: {s11}"
        );

        // S16-handoff.kai is a symlink to /config/rc/lib/create/S16-handoff.kai.
        let s16 = scripts
            .iter()
            .find(|s| s["path"] == "/config/rc/gemini/create/S16-handoff.kai")
            .expect("S16-handoff.kai");
        assert_eq!(s16["resolved_path"], "/config/rc/lib/create/S16-handoff.kai");
        let s16_del = s16["delegations"].as_array().unwrap();
        assert!(
            s16_del.iter().any(|d| {
                d["kind"] == "symlink"
                    && d["path"] == "/config/rc/lib/create/S16-handoff.kai"
                    && d["conditional"] == false
                    && d["shared"] == true
                    && d["status"] == "ok"
            }),
            "expected symlink delegation on S16-handoff.kai: {s16}"
        );
    }

    #[tokio::test]
    async fn rc_plan_resolves_character_and_dir_flag_overrides_and_reads_rc_toml() {
        use crate::kj::test_helpers::*;

        let d = test_dispatcher_rc().await;
        let caller = test_caller();

        // Seed a character whose name differs from its rc_dir, one that shadows a dir name,
        // one retired character, and one with no rc_dir.
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                principal_id: kaijutsu_types::PrincipalId::new(),
                name: "my-scout".into(),
                created_at: 1,
                retired_at: None,
                handoff_ctx: None,
                root: false,
                root_ctx: None,
                rc_dir: Some("actor".into()),
                console_ctx: None,
                mcp_hub_ctx: None,
            })
            .unwrap();
            db.insert_character(&crate::kernel_db::CharacterRow {
                principal_id: kaijutsu_types::PrincipalId::new(),
                name: "senpai".into(),
                created_at: 2,
                retired_at: None,
                handoff_ctx: None,
                root: false,
                root_ctx: None,
                rc_dir: Some("actor".into()),
                console_ctx: None,
                mcp_hub_ctx: None,
            })
            .unwrap();
            db.insert_character(&crate::kernel_db::CharacterRow {
                principal_id: kaijutsu_types::PrincipalId::new(),
                name: "old-scout".into(),
                created_at: 3,
                retired_at: Some(99),
                handoff_ctx: None,
                root: false,
                root_ctx: None,
                rc_dir: Some("actor".into()),
                console_ctx: None,
                mcp_hub_ctx: None,
            })
            .unwrap();
            db.insert_character(&crate::kernel_db::CharacterRow {
                principal_id: kaijutsu_types::PrincipalId::new(),
                name: "no-rc-char".into(),
                created_at: 4,
                retired_at: None,
                handoff_ctx: None,
                root: false,
                root_ctx: None,
                rc_dir: None,
                console_ctx: None,
                mcp_hub_ctx: None,
            })
            .unwrap();
        }

        let by_char = d.dispatch(&["rc", "plan", "my-scout", "create"].map(String::from), &caller).await;
        assert!(by_char.is_ok(), "{}", by_char.message());
        let KjResult::Ok { data: Some(char_data), .. } = &by_char else { panic!("expected data") };
        assert_eq!(char_data["resolved_as"], "character");
        assert_eq!(char_data["character"], "my-scout");
        assert_eq!(char_data["rc_dir"], "actor");

        // Without --dir, `senpai` resolves the character pointing to `actor`.
        let shadowed = d.dispatch(&["rc", "plan", "senpai", "create"].map(String::from), &caller).await;
        assert!(shadowed.is_ok(), "{}", shadowed.message());
        let KjResult::Ok { data: Some(shadow_data), .. } = &shadowed else { panic!("expected data") };
        assert_eq!(shadow_data["resolved_as"], "character");
        assert_eq!(shadow_data["rc_dir"], "actor");

        // With --dir, `supervisor` inspects `/config/rc/supervisor` directly.
        let forced_dir = d
            .dispatch(&["rc", "plan", "--dir", "supervisor", "create"].map(String::from), &caller)
            .await;
        assert!(forced_dir.is_ok(), "{}", forced_dir.message());
        let KjResult::Ok { data: Some(dir_data), .. } = &forced_dir else { panic!("expected data") };
        assert_eq!(dir_data["resolved_as"], "rc_dir");
        assert_eq!(dir_data["rc_dir"], "supervisor");

        // `claude` ships rc.toml with `[sessions] placement = "client"`.
        let claude = d.dispatch(&["rc", "plan", "claude", "create"].map(String::from), &caller).await;
        assert!(claude.is_ok(), "{}", claude.message());
        let KjResult::Ok { data: Some(claude_data), .. } = &claude else { panic!("expected data") };
        assert_eq!(claude_data["session_placement"], "client");

        // Retired character still plans and marks `retired: true`.
        let retired = d.dispatch(&["rc", "plan", "old-scout", "create"].map(String::from), &caller).await;
        assert!(retired.is_ok(), "{}", retired.message());
        let KjResult::Ok { data: Some(retired_data), .. } = &retired else { panic!("expected data") };
        assert_eq!(retired_data["retired"], true);

        // Character with no rc_dir fails loudly through performer_rc_dir.
        let no_rc = d.dispatch(&["rc", "plan", "no-rc-char"].map(String::from), &caller).await;
        assert!(matches!(no_rc, KjResult::Err(_)), "character without rc_dir must fail: {no_rc:?}");
    }

    #[tokio::test]
    async fn rc_plan_all_verbs_and_empty_single_verb_and_validation_refusals() {
        use crate::kj::test_helpers::*;
        use crate::vfs::VfsOps;

        let d = test_dispatcher_rc().await;
        let caller = test_caller();

        // All verbs for kohai: only non-empty verbs appear, in canonical RC_VERBS order.
        let all = d.dispatch(&["rc", "plan", "actor"].map(String::from), &caller).await;
        assert!(all.is_ok(), "{}", all.message());
        let KjResult::Ok { data: Some(all_data), .. } = &all else { panic!("expected data") };
        let verb_names: Vec<&str> = all_data["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["verb"].as_str().unwrap())
            .collect();
        assert_eq!(verb_names, vec!["create", "fork", "drift", "done"]);

        // Explicit empty verb succeeds and names 0 scripts.
        let empty = d.dispatch(&["rc", "plan", "actor", "archive"].map(String::from), &caller).await;
        assert!(empty.is_ok(), "{}", empty.message());
        let KjResult::Ok { data: Some(empty_data), .. } = &empty else { panic!("expected data") };
        assert_eq!(empty_data["verbs"][0]["verb"], "archive");
        assert!(empty_data["verbs"][0]["scripts"].as_array().unwrap().is_empty());

        // Refusals: unknown verb, reserved `lib`, traversal, missing dir.
        assert!(matches!(
            d.dispatch(&["rc", "plan", "actor", "bogus"].map(String::from), &caller).await,
            KjResult::Err(_)
        ));
        assert!(matches!(
            d.dispatch(&["rc", "plan", "lib"].map(String::from), &caller).await,
            KjResult::Err(_)
        ));
        assert!(matches!(
            d.dispatch(&["rc", "plan", "../kernel"].map(String::from), &caller).await,
            KjResult::Err(_)
        ));
        assert!(matches!(
            d.dispatch(&["rc", "plan", "no-such-dir"].map(String::from), &caller).await,
            KjResult::Err(_)
        ));

        // Invalid script filename fails loudly through the existing validated loader.
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new("/config/rc/actor/create/not-canonical.kai"), b"echo hi\n")
            .await
            .unwrap();
        let bad_name = d.dispatch(&["rc", "plan", "actor", "create"].map(String::from), &caller).await;
        assert!(matches!(bad_name, KjResult::Err(_)), "invalid .kai filename must fail: {bad_name:?}");
        d.kernel()
            .vfs()
            .unlink(std::path::Path::new("/config/rc/actor/create/not-canonical.kai"))
            .await
            .unwrap();

        // Dangling symlink fails loudly through the existing validated loader.
        d.dispatch(&["rc", "rm", "/config/rc/lib/create/S20-cache.kai"].map(String::from), &caller)
            .await;
        let dangling = d.dispatch(&["rc", "plan", "actor", "create"].map(String::from), &caller).await;
        assert!(matches!(dangling, KjResult::Err(_)), "dangling symlink must fail: {dangling:?}");

        assert!(bad_name.message().contains("not-canonical.kai"));
        assert_eq!(dangling.message(), "kj rc plan: cannot discover or read scripts in /config/rc/actor/create");

        // Malformed rc.toml fails loudly through rc_toml::session_placement.
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new("/config/rc/supervisor/rc.toml"), b"[sessions]\nplacement = 'PRIVATE_VALUE'\n")
            .await
            .unwrap();
        let bad_toml = d.dispatch(&["rc", "plan", "supervisor", "create"].map(String::from), &caller).await;
        assert!(matches!(bad_toml, KjResult::Err(_)), "malformed rc.toml must fail: {bad_toml:?}");
        assert!(bad_toml.message().contains("rc.toml"));
        assert!(!bad_toml.message().contains("PRIVATE_VALUE"));
    }

    #[tokio::test]
    async fn rc_compat_list_orders_live_and_missing_scripts_together() {
        use crate::kj::test_helpers::*;
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let missing = "/config/rc/gemini/create/S05-env.kai";
        let local = "/config/rc/gemini/create/07-local.kai";
        assert!(d.dispatch(&["rc", "rm", missing].map(String::from), &c).await.is_ok());
        assert!(d.dispatch(&["rc", "add", local, "--content", "true"].map(String::from), &c).await.is_ok());
        let list = d.dispatch(&["rc", "list"].map(String::from), &c).await;
        let KjResult::Ok { message, data: Some(rows), .. } = list else { panic!("{list:?}") };
        let live = "/config/rc/gemini/create/S00-stance.kai";
        assert!(message.find(live).unwrap() < message.find(missing).unwrap());
        assert!(message.find(missing).unwrap() < message.find(local).unwrap());
        let rows = rows.as_array().unwrap();
        assert!(rows.iter().position(|p| p == live).unwrap() < rows.iter().position(|p| p == local).unwrap());
        assert!(!rows.iter().any(|p| p == missing));
    }

    #[tokio::test]
    async fn rc_compat_admin_repairs_aliases_and_compares_the_live_spelling() {
        use crate::kj::test_helpers::*;
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let old = "/config/rc/gemini/create/S00-stance.kai";
        let new = "/config/rc/gemini/create/00-stance.kai";
        assert!(d.dispatch(&["rc", "rm", old].map(String::from), &c).await.is_ok());
        assert!(d.dispatch(&["rc", "add", new, "--content", "echo local"].map(String::from), &c).await.is_ok());
        assert!(d.dispatch(&["rc", "show", new].map(String::from), &c).await.message().contains("echo local"));
        let list = d.dispatch(&["rc", "list"].map(String::from), &c).await;
        assert!(list.message().contains(&format!("{new} [differs from seed]")));
        assert!(!list.message().contains(old));
        assert!(!d.dispatch(&["rc", "add", old, "--content", "echo other"].map(String::from), &c).await.is_ok());
        d.kernel().vfs().write_all(std::path::Path::new(old), b"echo duplicate").await.unwrap();
        let plan = d.dispatch(&["rc", "plan", "gemini", "create"].map(String::from), &c).await;
        assert!(!plan.is_ok() && plan.message().contains("duplicate"), "{}", plan.message());
        assert!(d.dispatch(&["rc", "rm", new].map(String::from), &c).await.is_ok());
        assert!(d.dispatch(&["rc", "show", old].map(String::from), &c).await.message().contains("echo duplicate"));
    }

    #[tokio::test]
    async fn rc_plan_hides_host_paths_in_candidate_and_loader_failures() {
        use crate::kj::test_helpers::*;
        use crate::vfs::VfsOps;
        use std::path::Path;

        let d = test_dispatcher_rc().await;
        let outside = tempfile::tempdir().unwrap();
        for (name, tail) in [("candidate", "create"), ("loader", "create/S00-link.kai")] {
            let path = format!("/config/rc/{name}/{tail}");
            d.kernel().vfs().symlink(Path::new(&path), outside.path()).await.unwrap();
            let res = d.dispatch(&["rc", "plan", name, "create", "--dir"].map(String::from), &test_caller()).await;
            assert!(matches!(res, KjResult::Err(_)));
            assert!(res.message().contains(&format!("/config/rc/{name}/create")));
            assert!(!res.message().contains(outside.path().to_str().unwrap()));
            assert!(!res.message().contains("kj-rc-test-"));
        }
    }

    #[tokio::test]
    async fn rc_plan_bounds_repeated_sources_across_scripts_and_skips_data() {
        use crate::kj::test_helpers::*;
        use crate::vfs::VfsOps;
        use std::path::Path;

        let d = test_dispatcher_rc().await;
        let vfs = d.kernel().vfs();
        vfs.write_all(Path::new("/config/rc/lib/data.md"), b"source /config/rc/lib/private.kai\n").await.unwrap();
        vfs.write_all(Path::new("/config/rc/lib/leaf.kai"), b"source \"$RUNTIME\"\n").await.unwrap();
        let repeated = "source /config/rc/lib/leaf.kai\n".repeat(300);
        vfs.write_all(Path::new("/config/rc/audit/create/S00-many.kai"),
            format!("source /config/rc/lib/data.md\n{repeated}").as_bytes()).await.unwrap();
        vfs.write_all(Path::new("/config/rc/audit/create/S01-more.kai"), repeated.as_bytes()).await.unwrap();
        let res = d.dispatch(&["rc", "plan", "audit", "create"].map(String::from), &test_caller()).await;
        let KjResult::Ok { message, data: Some(data), .. } = res else { panic!("{res:?}") };
        let scripts = &data["verbs"][0]["scripts"];
        assert_eq!(scripts[0]["delegations"][0]["status"], "uninspected");
        assert!(!data.to_string().contains("private.kai"));
        assert_eq!(scripts[0]["sources_truncated"], true);
        assert_eq!(scripts[1]["sources_truncated"], true);
        assert_eq!(scripts[1]["dynamic_sources"], 0);
        assert!(message.contains("truncated"));
    }

    #[tokio::test]
    async fn rc_plan_never_executes_mutates_claims_dynamic_outcomes_or_leaks_bodies() {
        use crate::kj::test_helpers::*;
        use crate::vfs::VfsOps;

        let d = test_dispatcher_rc().await;
        let caller = test_caller();
        let vfs = d.kernel().vfs();

        let body_secret = "SECRET_BODY_SENTINEL_9911";
        let parse_secret = "SECRET_PARSE_SENTINEL_8822";
        let lib_secret = "SECRET_LIB_SENTINEL_7733";

        // Shared cycle: a.kai -> b.kai -> a.kai (each containing a body secret).
        vfs.write_all(
            std::path::Path::new("/config/rc/lib/test-a.kai"),
            format!("# {lib_secret}\nsource /config/rc/lib/test-b.kai\n").as_bytes(),
        )
        .await
        .unwrap();
        vfs.write_all(
            std::path::Path::new("/config/rc/lib/test-b.kai"),
            b"source /config/rc/lib/test-a.kai\n",
        )
        .await
        .unwrap();

        let script0 = format!(
            "# {body_secret}\n\
             SECRET_VAR=\"{body_secret}\"\n\
             kj rc add /config/rc/audit/create/S99-mutated.kai --content '# mutated'\n\
             . /config/rc/lib/test-a.kai\n\
             if test \"$X\" = \"1\"; then\n\
               source /config/rc/lib/does-not-exist.kai\n\
               source /config/kernel/outside.kai\n\
               source ./relative.kai\n\
               source \"$SECRET_VAR\"\n\
             fi\n"
        );
        vfs.write_all(std::path::Path::new("/config/rc/audit/create/S00-sideeffect.kai"), script0.as_bytes())
            .await
            .unwrap();
        vfs.write_all(
            std::path::Path::new("/config/rc/audit/create/S10-broken.kai"),
            format!("if then fi # {parse_secret}\n").as_bytes(),
        )
        .await
        .unwrap();

        let runs_before: i64 = {
            let db = d.kernel_db().lock();
            db.conn_for_ledger()
                .query_row("SELECT COUNT(*) FROM rc_runs", [], |r| r.get(0))
                .unwrap()
        };

        let res = d.dispatch(&["rc", "plan", "audit", "create"].map(String::from), &caller).await;
        assert!(res.is_ok(), "{}", res.message());

        // No execution or mutation.
        assert!(
            !vfs.exists(std::path::Path::new("/config/rc/audit/create/S99-mutated.kai")).await,
            "rc plan must never execute scripts or mutate VFS"
        );
        let runs_after: i64 = {
            let db = d.kernel_db().lock();
            db.conn_for_ledger()
                .query_row("SELECT COUNT(*) FROM rc_runs", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(runs_before, runs_after, "rc plan must not record rc_runs");

        // Zero body leaks in text or JSON.
        let KjResult::Ok { message, data: Some(data), .. } = &res else {
            panic!("expected Ok with data");
        };
        let serialized = format!("{message}\n{data}");
        for secret in [body_secret, parse_secret, lib_secret, "SECRET_VAR"] {
            assert!(!serialized.contains(secret), "rc plan leaked body token {secret}: {serialized}");
        }

        let scripts = data["verbs"][0]["scripts"].as_array().unwrap();
        assert_eq!(scripts.len(), 2);

        let s0 = &scripts[0];
        assert_eq!(s0["dynamic_sources"], 1);
        assert_eq!(s0["parse_failed"], false);
        let dels = s0["delegations"].as_array().unwrap();
        assert!(dels.iter().any(|x| x["path"] == "/config/rc/lib/test-a.kai" && x["status"] == "ok" && x["conditional"] == false));
        assert!(dels.iter().any(|x| x["path"] == "/config/rc/lib/test-b.kai" && x["status"] == "ok" && x["via"] == "/config/rc/lib/test-a.kai"));
        assert!(dels.iter().any(|x| x["path"] == "/config/rc/lib/test-a.kai" && x["status"] == "cycle"));
        assert!(dels.iter().any(|x| x["path"] == "/config/rc/lib/does-not-exist.kai" && x["status"] == "missing" && x["conditional"] == true));
        assert!(dels.iter().any(|x| x["path"] == "/config/kernel/outside.kai" && x["status"] == "external" && x["conditional"] == true));
        assert!(dels.iter().any(|x| x["path"] == "./relative.kai" && x["status"] == "relative" && x["conditional"] == true));

        let s1 = &scripts[1];
        assert_eq!(s1["parse_failed"], true);
    }
}
